//! Audit coverage of every document action, on a disposable migrated database.
//!
//! Performs each action through the real `Documents` facade, then fails unless
//! the action wrote at least one audited row (a `base/audit` mutation of a
//! `core.document.*` kind, or an Artifacts action for a file read) and the
//! per-document query in the module README finds every document row the action
//! wrote. No mocks and no test runner; prints one line per action.
//!
//! Files need private storage and a scanner, which a plain build carries
//! neither of: the example makes a private folder under
//! `BILIBI_DOCUMENT_AUDIT_ROOT`, points the settings at it, binds a scanner
//! that calls everything clean (it exists only in this executable) and runs
//! Queue's executor in process, as a deployed host would.
//!
//! On a migrated database that holds the walkthrough fixture and that
//! `bilibi-web seed-production` then seeded (the pick-lists a document is filed
//! under):
//!
//! `BILIBI_DOCUMENT_AUDIT=disposable BILIBI_DOCUMENT_AUDIT_ROOT=/an/empty/folder
//! DATABASE_URL=… cargo run -p bilibi-document --example audit-coverage --locked`
use bilibi_database::Db;
use bilibi_document::{
    CustomerShareInput, Documents, Draft, MarkPatch, MergeSource, Patch, Recipient, Reference,
    RevisionInput, ShareInput, Source, Upload, WriteError, SERVICE,
};
use bilibi_media::{Media, ScanFacts, ScanFuture, Scanner, Verdict};
use bilibi_queue::{Config, Executor};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::time::Duration;
use std::{os::unix::fs::PermissionsExt, sync::Arc};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Fixture scanner, not a production adapter.
struct Clean;
impl Scanner for Clean {
    fn name(&self) -> &str {
        "audit-coverage"
    }
    fn version(&self) -> String {
        "1.0 (example)".into()
    }
    fn scan<'a>(
        &'a self,
        _file: &'a mut (dyn tokio::io::AsyncRead + Send + Unpin),
        _facts: ScanFacts<'a>,
    ) -> ScanFuture<'a> {
        Box::pin(async { Verdict::Clean })
    }
}

/// The rows the per-document query in the README finds for `document`.
const FOR_DOCUMENT: &str = "SELECT id FROM base_audit_mutations
    WHERE tenant_id = $1 AND auditable_type LIKE 'core.document.%'
      AND ((auditable_type = 'core.document.document' AND auditable_id = $2::text)
        OR new_values ->> 'document_id' = $2::text OR old_values ->> 'document_id' = $2::text)";

/// What one action left behind, read from the audit tables.
struct Trail {
    tenant: i64,
    /// The highest audit ids before the action: `(mutation, action)`.
    mark: (i64, i64),
    gaps: Vec<String>,
}
impl Trail {
    async fn start(&mut self, db: &Db) -> Result<()> {
        let client = db.get().await?;
        let row = client
            .query_one(
                "SELECT coalesce((SELECT max(id) FROM base_audit_mutations), 0), coalesce((SELECT max(id) FROM base_audit_actions), 0)",
                &[],
            )
            .await?;
        self.mark = (row.get(0), row.get(1));
        Ok(())
    }

    async fn lineage(&self, db: &Db, document: i64, old: Value, new: Value) -> Result<()> {
        let found: bool = db
            .get()
            .await?
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM base_audit_mutations
                   WHERE tenant_id=$1 AND id>$2 AND auditable_type='core.document.document'
                     AND auditable_id=$3 AND event='updated' AND old_values @> $4 AND new_values @> $5)",
                &[&self.tenant, &self.mark.0, &document.to_string(), &old, &new],
            )
            .await?
            .get(0);
        if !found {
            return Err(
                format!("missing lineage audit for document {document}: {old} → {new}").into(),
            );
        }
        Ok(())
    }

    /// Reports one action. `documents` are the documents it touched; a
    /// `core.document.file` row (a ledger entry for bytes not yet attached)
    /// names no document and is not held to the query.
    async fn finish(&mut self, db: &Db, action: &str, documents: &[i64]) -> Result<()> {
        let client = db.get().await?;
        let mutations = client
            .query(
                "SELECT id, auditable_type, event FROM base_audit_mutations WHERE tenant_id = $1 AND id > $2 AND auditable_type LIKE 'core.document.%' ORDER BY id",
                &[&self.tenant, &self.mark.0],
            )
            .await?;
        let ids: Vec<String> = documents.iter().map(i64::to_string).collect();
        let actions: i64 = client
            .query_one(
                "SELECT count(*) FROM base_audit_actions WHERE tenant_id = $1 AND id > $2 AND ((event LIKE 'artifacts.%' AND payload ->> 'owner_id' = 'core.document') OR (event = 'core.document.download_refused' AND payload ->> 'document_id' = ANY($3)))",
                &[&self.tenant, &self.mark.1, &ids],
            )
            .await?
            .get(0);
        let mut found = std::collections::BTreeSet::new();
        for document in documents {
            for row in client
                .query(FOR_DOCUMENT, &[&self.tenant, &document.to_string()])
                .await?
            {
                found.insert(row.get::<_, i64>(0));
            }
        }
        let mut kinds = Vec::new();
        let mut missed = Vec::new();
        for row in &mutations {
            let (id, kind, event): (i64, String, String) = (row.get(0), row.get(1), row.get(2));
            kinds.push(format!(
                "{} {event}",
                kind.trim_start_matches("core.document.")
            ));
            if kind != "core.document.file" && !found.contains(&id) {
                missed.push(format!("{kind} {event} (#{id})"));
            }
        }
        let evidence = mutations.len() as i64 + actions;
        println!(
            "{action:<22} {} audited change(s), {actions} file action(s): {}",
            mutations.len(),
            kinds.join(", ")
        );
        if evidence == 0 {
            self.gaps
                .push(format!("{action}: left no audited change or event"));
        }
        if !missed.is_empty() {
            self.gaps.push(format!(
                "{action}: the per-document query misses {}",
                missed.join(", ")
            ));
        }
        Ok(())
    }
}

/// The transaction every action runs in, as a page or an agent would.
macro_rules! write {
    ($db:expr, $app:expr, $scope:expr, $event:expr, |$tx:ident| $body:expr) => {{
        let client = $db.get_mut().await?;
        let mut $tx = $app
            .mutations
            .begin(client, $scope.mutation_context($event))
            .await?;
        let out = $body;
        $tx.commit().await?;
        out
    }};
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DOCUMENT_AUDIT").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_DOCUMENT_AUDIT=disposable and DATABASE_URL to a disposable migrated database"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let root = std::path::PathBuf::from(std::env::var("BILIBI_DOCUMENT_AUDIT_ROOT")?);
    bilibi_walkthrough_fixture::install(db).await?;
    // A workplace for the administrator: files can only be kept by someone
    // signed in to a company.
    db.get().await?.batch_execute(
        "WITH p AS (INSERT INTO persons(tenant_id,code,name,kind) SELECT 1,'audit_coverage_admin','Audit Coverage Admin','human' WHERE NOT EXISTS (SELECT 1 FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=1 AND i.email='admin@example.test' AND u.person_id IS NOT NULL) RETURNING id),
              u AS (UPDATE users SET person_id=p.id FROM p, user_identities i WHERE users.identity_id=i.id AND users.tenant_id=1 AND i.email='admin@example.test' RETURNING users.person_id)
         INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 1,person_id,1 FROM u ON CONFLICT DO NOTHING",
    ).await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35563")?;
    for (key, folder) in [
        ("artifacts.storage_root", "artifacts"),
        ("media.disks", "media"),
    ] {
        let path = root.join(folder);
        std::fs::DirBuilder::new().recursive(true).create(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        let value = if key == "media.disks" {
            json!({"local": path})
        } else {
            json!(path)
        };
        db.get().await?.execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES($1,0,'global',0,$2,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value = excluded.value",
            &[&key, &value],
        ).await?;
    }
    app.services
        .get::<Media>("base/media.store")?
        .bind_scanner(Arc::new(Clean))?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(
        Executor::from_services(
            &app.services,
            &pool,
            Config {
                concurrency: 2,
                poll_interval: std::time::Duration::from_millis(200),
                ..Config::default()
            },
        )?
        .run(stopped),
    );
    let documents = app.services.get::<Documents>(SERVICE)?;
    let login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope: Scope = app.security.guard(db, &login.token).await?;
    let viewer = db
        .get()
        .await?
        .query_one(
            "SELECT u.id FROM users u JOIN user_identities i ON i.id = u.identity_id WHERE u.tenant_id = $1 AND i.email = 'viewer@example.test'",
            &[&scope.tenant()],
        )
        .await?
        .get::<_, i64>(0);
    let mut trail = Trail {
        tenant: scope.tenant(),
        mark: (0, 0),
        gaps: Vec::new(),
    };
    let link = |name: &str, url: &str| Draft {
        name: Some(name.into()),
        source: Source::External,
        external_url: Some(url.into()),
        related: vec![Reference::new("company", "1")],
        ..Draft::default()
    };

    // Create, which Add document and Copy also call.
    trail.start(db).await?;
    let a = write!(db, app, scope, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope,
            &link("Audit coverage A", "https://example.test/a")
        )
        .await?);
    trail.finish(db, "create / quick add", &[a.id]).await?;

    trail.start(db).await?;
    let a = write!(db, app, scope, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope,
            a.id,
            a.version,
            &Patch {
                name: Some("Audit coverage A, renamed".into()),
                ..Patch::default()
            },
        )
        .await?);
    trail.finish(db, "update", &[a.id]).await?;

    trail.start(db).await?;
    write!(db, app, scope, "core.document.add_revision", |tx| documents
        .add_revision(
            &mut tx,
            &scope,
            a.id,
            a.version,
            &RevisionInput {
                external_url: Some("https://example.test/a2".into()),
                change_log: "Second link".into(),
                ..RevisionInput::default()
            },
        )
        .await?);
    trail.finish(db, "add revision", &[a.id]).await?;
    let a = documents.get(db, &scope, a.id).await?;

    let other = Reference::new("company", "2");
    trail.start(db).await?;
    write!(db, app, scope, "core.document.link", |tx| documents
        .link(&mut tx, &scope, a.id, &other)
        .await?);
    trail.finish(db, "link", &[a.id]).await?;
    trail.start(db).await?;
    write!(db, app, scope, "core.document.unlink", |tx| documents
        .unlink(&mut tx, &scope, a.id, &other)
        .await?);
    trail.finish(db, "unlink", &[a.id]).await?;

    // A record's signed evidence pins the exact linked revision. Delete and
    // source merge refuse; a survivor merge leaves the pin at its same number.
    let owner = documents
        .links(db, &scope, a.id)
        .await?
        .into_iter()
        .find(|link| link.record.id == "1")
        .map(|link| link.record)
        .ok_or("the document lost its company link")?;
    trail.start(db).await?;
    write!(db, app, scope, "core.document.protect_revision", |tx| {
        documents
            .protect_revision(
                &mut tx,
                &scope,
                a.id,
                1,
                &owner,
                "Audit coverage protected revision",
            )
            .await?
    });
    trail.finish(db, "protect revision", &[a.id]).await?;
    let pinned = MergeSource {
        id: a.id,
        version: a.version,
    };
    let read = db.get().await?;
    let delete_preview = documents
        .preview_delete(&**read, &scope, a.id, a.version)
        .await;
    db.release();
    if !matches!(delete_preview, Err(WriteError::Protected)) {
        return Err("delete preview did not refuse the protected document".into());
    }
    let unlink_attempt = write!(db, app, scope, "core.document.unlink", |tx| documents
        .unlink(&mut tx, &scope, a.id, &owner)
        .await);
    if !matches!(unlink_attempt, Err(WriteError::Protected)) {
        return Err("unlink removed the protected evidence reference".into());
    }
    let delete_attempt = write!(db, app, scope, "core.document.delete", |tx| documents
        .delete(&mut tx, &scope, a.id, a.version)
        .await);
    if !matches!(delete_attempt, Err(WriteError::Protected))
        || documents.get(db, &scope, a.id).await.is_err()
    {
        return Err("delete removed a protected revision".into());
    }
    let merge_target = write!(db, app, scope, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope,
            &link(
                "Audit merge receiver",
                "https://example.test/merge-receiver"
            )
        )
        .await?);
    let merge_target = MergeSource {
        id: merge_target.id,
        version: merge_target.version,
    };
    let read = db.get().await?;
    let merge_preview = documents
        .preview_merge(&**read, &scope, merge_target, &[pinned])
        .await;
    db.release();
    if !matches!(merge_preview, Err(WriteError::MergeRefused(_))) {
        return Err("source merge preview did not refuse the protected document".into());
    }
    let merge_attempt = write!(db, app, scope, "core.document.merge", |tx| documents
        .merge(&mut tx, &scope, merge_target, &[pinned])
        .await);
    if !matches!(merge_attempt, Err(WriteError::MergeRefused(_))) {
        return Err("source merge committed a protected document".into());
    }
    let survivor_source = write!(db, app, scope, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope,
            &link(
                "Audit survivor merge source",
                "https://example.test/survivor-source"
            )
        )
        .await?);
    let survivor_source = MergeSource {
        id: survivor_source.id,
        version: survivor_source.version,
    };
    let current = documents.get(db, &scope, a.id).await?;
    trail.start(db).await?;
    write!(db, app, scope, "core.document.merge", |tx| documents
        .merge(
            &mut tx,
            &scope,
            MergeSource {
                id: a.id,
                version: current.version
            },
            &[survivor_source],
        )
        .await?);
    trail
        .finish(
            db,
            "merge into protected survivor",
            &[a.id, survivor_source.id],
        )
        .await?;
    let retained_revision = documents
        .revisions(db, &scope, a.id)
        .await?
        .into_iter()
        .find(|revision| revision.revision == 1)
        .ok_or("the protected revision became unreachable")?;
    if retained_revision.external_url.as_deref() != Some("https://example.test/a") {
        return Err("the survivor merge changed the protected revision URL".into());
    }

    trail.start(db).await?;
    write!(db, app, scope, "core.document.share", |tx| documents
        .share(
            &mut tx,
            &scope,
            a.id,
            &ShareInput {
                user_id: viewer,
                can_download: true,
                can_manage: false,
                can_share: false,
                until: None,
                email: true,
            },
        )
        .await?);
    trail.finish(db, "share, email a link", &[a.id]).await?;
    // The queued delivery settles in the background (sent, failed or
    // suppressed) and is audited on its own.
    trail.start(db).await?;
    for _ in 0..100 {
        let queued: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM core_document_emails WHERE tenant_id = $1 AND state = 'queued'",
                &[&scope.tenant()],
            )
            .await?
            .get(0);
        if queued == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    trail.finish(db, "email delivery", &[a.id]).await?;
    let grant = documents
        .access(db, &scope, a.id)
        .await?
        .into_iter()
        .find(|grant| grant.user_id == viewer)
        .ok_or("the grant was not saved")?;
    trail.start(db).await?;
    write!(db, app, scope, "core.document.unshare", |tx| documents
        .unshare(&mut tx, &scope, a.id, grant.id)
        .await?);
    trail.finish(db, "unshare", &[a.id]).await?;

    // #584: a delegated sharer gives at most what their own grant holds,
    // never changes their own grant, and leaves the creator's grant alone.
    // The manager gets the document capabilities and, from the creator,
    // view, manage and share until a last day, without download.
    let manager = db
        .get()
        .await?
        .query_one(
            "SELECT u.id FROM users u JOIN user_identities i ON i.id = u.identity_id WHERE u.tenant_id = $1 AND i.email = 'manager@example.test'",
            &[&scope.tenant()],
        )
        .await?
        .get::<_, i64>(0);
    let capabilities = vec!["core.document.view", "core.document.manage"];
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) SELECT $1,$2,c,true FROM unnest($3::text[]) c ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
            &[&scope.tenant(), &manager, &capabilities],
        )
        .await?;
    let today =
        bilibi_datetime::company_today(&**db.get().await?, &scope, scope.current_company()).await?;
    let last_day = today.checked_add(jiff::Span::new().days(3))?;
    let later = today.checked_add(jiff::Span::new().days(30))?;
    let bounded = |user_id: i64, can_download: bool, until: Option<jiff::civil::Date>| ShareInput {
        user_id,
        can_download,
        can_manage: false,
        can_share: true,
        until,
        email: false,
    };
    write!(db, app, scope, "core.document.share", |tx| documents
        .share(
            &mut tx,
            &scope,
            a.id,
            &ShareInput {
                can_manage: true,
                ..bounded(manager, false, Some(last_day))
            },
        )
        .await?);
    let delegate = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let delegate: Scope = app.security.guard(db, &delegate.token).await?;
    let refusals = [
        (
            "their own grant, made permanent with download",
            bounded(manager, true, None),
        ),
        (
            "their own grant, even within its bounds",
            bounded(manager, false, Some(last_day)),
        ),
        (
            "the creator's grant",
            bounded(scope.user(), false, Some(last_day)),
        ),
        (
            "download they do not hold",
            bounded(viewer, true, Some(last_day)),
        ),
        (
            "no end date while theirs ends",
            bounded(viewer, false, None),
        ),
        ("an end after theirs", bounded(viewer, false, Some(later))),
        (
            "manage they hold, with download they do not",
            ShareInput {
                can_manage: true,
                ..bounded(viewer, true, Some(last_day))
            },
        ),
    ];
    for (label, input) in &refusals {
        let client = bilibi_walkthrough_fixture::checking().await?;
        if let Ok(grant) = documents
            .preview_share(&**client, &delegate, a.id, input)
            .await
        {
            return Err(format!("a delegated sharer could give {label}: {grant:?}").into());
        }
        // The commit path checks the same rules under its locks.
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(client, delegate.mutation_context("core.document.share"))
            .await?;
        let committed = documents.share(&mut tx, &delegate, a.id, input).await;
        tx.rollback().await?;
        match committed {
            Ok(_) => return Err(format!("a delegated sharer committed {label}").into()),
            Err(error) => println!("delegated share refused, {label}: {error}"),
        }
    }
    write!(db, app, delegate, "core.document.share", |tx| documents
        .share(
            &mut tx,
            &delegate,
            a.id,
            &bounded(viewer, false, Some(last_day))
        )
        .await?);
    let grants = documents.access(db, &delegate, a.id).await?;
    let creator = grants
        .iter()
        .find(|grant| grant.user_id == scope.user())
        .ok_or("the creator's grant is gone")?;
    let client = bilibi_walkthrough_fixture::checking().await?;
    if documents
        .preview_unshare(&**client, &delegate, a.id, creator.id)
        .await
        .is_ok()
    {
        return Err("a delegated sharer could remove the creator's grant".into());
    }
    let mut owned = bilibi_walkthrough_fixture::checking().await?;
    let mut tx = app
        .mutations
        .begin(
            &mut owned,
            delegate.mutation_context("core.document.unshare"),
        )
        .await?;
    let removed = documents
        .unshare(&mut tx, &delegate, a.id, creator.id)
        .await;
    tx.rollback().await?;
    if removed.is_ok() {
        return Err("a delegated sharer committed removing the creator's grant".into());
    }
    let bounds_kept: bool = client
        .query_one(
            "SELECT (SELECT can_download AND can_manage AND can_share AND expires_at IS NULL FROM core_document_access WHERE tenant_id=$1 AND document_id=$2 AND user_id=$3) \
             AND (SELECT NOT can_download AND can_manage AND can_share AND expires_at IS NOT NULL FROM core_document_access WHERE tenant_id=$1 AND document_id=$2 AND user_id=$4) \
             AND (SELECT NOT can_download AND NOT can_manage AND can_share AND expires_at = (SELECT expires_at FROM core_document_access WHERE tenant_id=$1 AND document_id=$2 AND user_id=$4) FROM core_document_access WHERE tenant_id=$1 AND document_id=$2 AND user_id=$5)",
            &[&scope.tenant(), &a.id, &scope.user(), &manager, &viewer],
        )
        .await?
        .get(0);
    if !bounds_kept {
        return Err("a grant outgrew its sharer's or the creator's grant changed".into());
    }
    println!(
        "delegated share: within the sharer's own bounds only; own and creator's grants unchanged"
    );

    // A merge unites who may read, and the survivor's creator holds a full
    // grant with no end: a delegate who merges a document they hold less on
    // into one they created would download what their own grant forbids.
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,'core.document.merge',true) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
            &[&scope.tenant(), &manager],
        )
        .await?;
    let own = write!(db, app, delegate, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &delegate,
            &link("Audit coverage delegate's own", "https://example.test/own")
        )
        .await?);
    let shared = documents.get(db, &delegate, a.id).await?;
    let (survivor, source) = (
        MergeSource {
            id: own.id,
            version: own.version,
        },
        [MergeSource {
            id: shared.id,
            version: shared.version,
        }],
    );
    let client = bilibi_walkthrough_fixture::checking().await?;
    if documents
        .preview_merge(&**client, &delegate, survivor, &source)
        .await
        .is_ok()
        || documents.may_merge(db, &delegate, &shared).await?
    {
        return Err("a delegate could merge a document they hold less on into their own".into());
    }
    let mut owned = bilibi_walkthrough_fixture::checking().await?;
    let mut tx = app
        .mutations
        .begin(&mut owned, delegate.mutation_context("core.document.merge"))
        .await?;
    let merged = documents.merge(&mut tx, &delegate, survivor, &source).await;
    tx.rollback().await?;
    match merged {
        Ok(_) => return Err("a delegate committed a merge past their own bounds".into()),
        Err(error) => println!("delegated merge refused: {error}"),
    }
    if !documents.may_merge(db, &delegate, &own).await? {
        return Err("the creator of a document could not merge it".into());
    }
    let still_there: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM core_documents WHERE tenant_id=$1 AND id=$2)",
            &[&scope.tenant(), &a.id],
        )
        .await?
        .get(0);
    if !still_there {
        return Err("the refused merge still removed the source".into());
    }

    trail.start(db).await?;
    write!(db, app, scope, "core.document.mark", |tx| documents
        .mark(
            &mut tx,
            &scope,
            a.id,
            MarkPatch {
                favourite: Some(true),
                following: Some(true),
            },
        )
        .await?);
    trail.finish(db, "favourite, follow", &[a.id]).await?;

    trail.start(db).await?;
    let copy = write!(db, app, scope, "core.document.copy", |tx| documents
        .copy(&mut tx, &scope, a.id, None)
        .await?);
    trail.finish(db, "copy", &[copy.id]).await?;

    let b = write!(db, app, scope, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope,
            &link("Audit coverage B", "https://example.test/b")
        )
        .await?);
    let a_revs = documents.revisions(db, &scope, a.id).await?;
    let b_revs = documents.revisions(db, &scope, b.id).await?;
    let b_rev1 = b_revs[0].id;
    let missing_doc_err = write!(db, app, scope, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope,
            &Draft {
                related_revision_id: Some(b_rev1),
                ..link("Orphan rev ref", "https://example.test/orphan")
            },
        )
        .await);
    if !matches!(missing_doc_err, Err(WriteError::Invalid(ref errs)) if errs.iter().any(|e| e.field == "related_revision_id"))
    {
        return Err(format!(
            "expected related_revision_id refusal without document: {missing_doc_err:?}"
        )
        .into());
    }
    let wrong_doc_err = write!(db, app, scope, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope,
            &Draft {
                related_document_id: Some(b.id),
                related_revision_id: Some(a_revs[0].id),
                relation: Some("replaces".into()),
                ..link("Wrong rev ref", "https://example.test/wrong-rev")
            },
        )
        .await);
    if !matches!(wrong_doc_err, Err(WriteError::Invalid(ref errs)) if errs.iter().any(|e| e.field == "related_revision_id"))
    {
        return Err(format!("expected related_revision_id refusal for another document's revision: {wrong_doc_err:?}").into());
    }

    let obs = write!(db, app, scope, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope,
            &Draft {
                related_document_id: Some(b.id),
                related_revision_id: Some(b_rev1),
                relation: Some("replaces".into()),
                ..link("Observer of B", "https://example.test/obs")
            },
        )
        .await?);
    if obs.related_document_id != Some(b.id) || obs.related_revision_id != Some(b_rev1) {
        return Err("create did not store related_revision_id".into());
    }
    write!(db, app, scope, "core.document.share", |tx| documents
        .share(
            &mut tx,
            &scope,
            obs.id,
            &ShareInput {
                user_id: manager,
                can_download: true,
                can_manage: true,
                can_share: false,
                until: None,
                email: false,
            },
        )
        .await?);
    // Changing related_document_id without specifying related_revision_id auto-clears it.
    let obs = write!(db, app, scope, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope,
            obs.id,
            obs.version,
            &Patch {
                related_document_id: Some(Some(a.id)),
                ..Patch::default()
            },
        )
        .await?);
    if obs.related_revision_id.is_some() {
        return Err(
            "changing related_document_id without a revision did not clear related_revision_id"
                .into(),
        );
    }
    let obs = write!(db, app, scope, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope,
            obs.id,
            obs.version,
            &Patch {
                related_document_id: Some(Some(b.id)),
                ..Patch::default()
            },
        )
        .await?);
    let hidden_rev_err = write!(db, app, delegate, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &delegate,
            obs.id,
            obs.version,
            &Patch {
                related_revision_id: Some(Some(b_rev1)),
                ..Patch::default()
            },
        )
        .await);
    if !matches!(hidden_rev_err, Err(WriteError::Invalid(ref errs)) if errs.iter().any(|e| e.field == "related_revision_id"))
    {
        return Err(format!(
            "expected view-access refusal on related_revision_id: {hidden_rev_err:?}"
        )
        .into());
    }
    let obs = write!(db, app, scope, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope,
            obs.id,
            obs.version,
            &Patch {
                related_revision_id: Some(Some(b_rev1)),
                ..Patch::default()
            },
        )
        .await?);
    let hidden_clear_err = write!(db, app, delegate, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &delegate,
            obs.id,
            obs.version,
            &Patch {
                related_revision_id: Some(None),
                ..Patch::default()
            },
        )
        .await);
    if !matches!(hidden_clear_err, Err(WriteError::Invalid(ref errs)) if errs.iter().any(|e| e.field == "related_revision_id"))
    {
        return Err(format!(
            "expected view-access refusal when clearing a revision: {hidden_clear_err:?}"
        )
        .into());
    }
    let mut obs = obs;
    for patch in [
        Patch {
            related_document_id: Some(None),
            ..Patch::default()
        },
        Patch {
            relation: Some(Some(" ".into())),
            ..Patch::default()
        },
    ] {
        let cleared = write!(db, app, scope, "core.document.update", |tx| documents
            .update(&mut tx, &scope, obs.id, obs.version, &patch)
            .await?);
        if cleared.related_document_id.is_some()
            || cleared.related_revision_id.is_some()
            || cleared.relation.is_some()
        {
            return Err("clearing a relation field did not clear the whole relation".into());
        }
        obs = write!(db, app, scope, "core.document.update", |tx| documents
            .update(
                &mut tx,
                &scope,
                cleared.id,
                cleared.version,
                &Patch {
                    related_document_id: Some(Some(b.id)),
                    related_revision_id: Some(Some(b_rev1)),
                    relation: Some(Some("replaces".into())),
                    ..Patch::default()
                },
            )
            .await?);
    }
    let a = documents.get(db, &scope, a.id).await?;
    let missing_kind = Patch {
        related_document_id: Some(Some(b.id)),
        related_revision_id: Some(Some(b_rev1)),
        ..Patch::default()
    };
    let missing_kind_err = write!(db, app, scope, "core.document.update", |tx| documents
        .update(&mut tx, &scope, a.id, a.version, &missing_kind)
        .await);
    if !matches!(missing_kind_err, Err(WriteError::Invalid(ref errs)) if errs.iter().any(|e| e.field == "relation"))
    {
        return Err(
            format!("expected a relation kind to be required: {missing_kind_err:?}").into(),
        );
    }
    let a = write!(db, app, scope, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope,
            a.id,
            a.version,
            &Patch {
                relation: Some(Some("supersedes".into())),
                ..missing_kind
            },
        )
        .await?);
    trail.start(db).await?;
    let merged_doc = write!(db, app, scope, "core.document.merge", |tx| documents
        .merge(
            &mut tx,
            &scope,
            MergeSource {
                id: a.id,
                version: a.version,
            },
            &[MergeSource {
                id: b.id,
                version: b.version,
            }],
        )
        .await?);
    trail.finish(db, "merge", &[a.id, b.id, obs.id]).await?;
    trail
        .lineage(
            db,
            obs.id,
            json!({"related_document_id":b.id,"related_revision_id":b_rev1,"relation":"replaces"}),
            json!({"related_document_id":a.id,"related_revision_id":b_rev1,"relation":"replaces"}),
        )
        .await?;
    let obs_after_merge = documents.get(db, &scope, obs.id).await?;
    if merged_doc.survivor.related_document_id.is_some()
        || merged_doc.survivor.related_revision_id.is_some()
        || merged_doc.survivor.relation.is_some()
    {
        return Err("merge did not clear survivor self-relation".into());
    }
    if obs_after_merge.related_document_id != Some(a.id)
        || obs_after_merge.related_revision_id != Some(b_rev1)
    {
        return Err(
            "merge did not preserve related_revision_id when repointing to survivor".into(),
        );
    }

    // A file: store, create, download (which Preview also is), then delete.
    trail.start(db).await?;
    let stored = documents
        .store_file(
            db,
            &scope,
            Upload {
                bytes: b"Audit coverage file\n",
                file_name: "audit-coverage.txt",
            },
        )
        .await?;
    trail.finish(db, "upload", &[]).await?;
    trail.start(db).await?;
    let filed = write!(db, app, scope, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope,
            &Draft {
                artifact_id: Some(stored.artifact_id.clone()),
                ..Draft::default()
            },
        )
        .await?);
    trail.finish(db, "create with a file", &[filed.id]).await?;
    trail.start(db).await?;
    documents.read_file(db, &scope, filed.id, 1).await?;
    trail.finish(db, "download / preview", &[filed.id]).await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
             VALUES($1,$2,'core.document.download',false)
             ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[&scope.tenant(), &viewer],
        )
        .await?;
    let viewer_before = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer_before: Scope = app.security.guard(db, &viewer_before.token).await?;
    if documents.may_download(db, &viewer_before).await? {
        return Err("may_download allowed explicitly denied viewer download".into());
    }
    {
        let held = db.get().await?;
        if documents.may_download_on(&**held, &viewer_before).await? {
            return Err("may_download_on allowed explicitly denied viewer download".into());
        }
    }
    db.release();
    // Isolate the document-grant check from capabilities and desks.
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
         SELECT $1,$2,c,true FROM unnest(ARRAY['core.document.view','core.document.download']) c
         ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
            &[&scope.tenant(), &viewer],
        )
        .await?;
    let outsider = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let outsider: Scope = app.security.guard(db, &outsider.token).await?;
    // Caller-client variants (`get_on`, `revisions_on`, `may_download_on`) must
    // run on an already-held connection or open MutationTransaction without
    // acquiring a second pooled connection (ADR 38).
    {
        let held = db.get().await?;
        let doc_on = documents.get_on(&**held, &scope, filed.id).await?;
        if doc_on.id != filed.id || doc_on.name != filed.name {
            return Err("get_on returned mismatched document metadata".into());
        }
        let revs_on = documents.revisions_on(&**held, &scope, filed.id).await?;
        if revs_on.len() != 1 || revs_on[0].revision != 1 {
            return Err("revisions_on returned unexpected revisions".into());
        }
        if !documents.may_download_on(&**held, &scope).await? {
            return Err("may_download_on refused admin download".into());
        }
        if !documents.may_download_on(&**held, &outsider).await? {
            return Err("may_download_on refused granted viewer download".into());
        }
        if !matches!(
            documents.get_on(&**held, &outsider, filed.id).await,
            Err(bilibi_database::Error::Forbidden)
        ) {
            return Err("get_on exposed ungranted document to outsider".into());
        }
        if !matches!(
            documents.revisions_on(&**held, &outsider, filed.id).await,
            Err(bilibi_database::Error::Forbidden)
        ) {
            return Err("revisions_on exposed ungranted revisions to outsider".into());
        }
    }
    db.release();
    {
        let client = db.get_mut().await?;
        let tx = app
            .mutations
            .begin(client, scope.mutation_context("core.document.read_on"))
            .await?;
        let doc_tx = documents.get_on(tx.sql(), &scope, filed.id).await?;
        let revs_tx = documents.revisions_on(tx.sql(), &scope, filed.id).await?;
        if doc_tx.id != filed.id
            || revs_tx.len() != 1
            || !documents.may_download_on(tx.sql(), &scope).await?
        {
            return Err("caller-client variants failed on open MutationTransaction".into());
        }
        tx.commit().await?;
    }
    db.release();
    trail.start(db).await?;
    if documents
        .read_file(db, &outsider, filed.id, 1)
        .await
        .is_ok()
    {
        return Err("a reader with no grant got the file".into());
    }
    trail.finish(db, "refused download", &[filed.id]).await?;

    if outsider.current_company().is_some() || outsider.actor().person().is_some() {
        return Err("the cross-desk reader unexpectedly holds a workplace".into());
    }
    for (label, can_download, ended) in [
        ("view-only download", false, false),
        ("granted download without a desk", true, false),
        ("ended download", true, true),
    ] {
        write!(db, app, scope, "core.document.share", |tx| documents
            .share(
                &mut tx,
                &scope,
                filed.id,
                &ShareInput {
                    user_id: viewer,
                    can_download,
                    ..ShareInput::default()
                },
            )
            .await?);
        if ended {
            // Move only the disposable fixture clock; Share refuses past dates.
            db.get()
                .await?
                .execute(
                    "UPDATE core_document_access SET expires_at=now()-interval '2 days'
                 WHERE tenant_id=$1 AND document_id=$2 AND user_id=$3",
                    &[&scope.tenant(), &filed.id, &viewer],
                )
                .await?;
        }
        if documents.get(db, &outsider, filed.id).await.is_ok() == ended {
            return Err(format!("wrong metadata visibility: {label}").into());
        }
        trail.start(db).await?;
        let downloaded = documents.read_file(db, &outsider, filed.id, 1).await;
        if can_download && !ended {
            if downloaded?.bytes != b"Audit coverage file\n" {
                return Err("a granted cross-desk download returned the wrong bytes".into());
            }
        } else {
            if downloaded.is_ok() {
                return Err(format!("{label} returned bytes").into());
            }
            let reason: String = db
                .get()
                .await?
                .query_one(
                    "SELECT payload->>'reason' FROM base_audit_actions
                 WHERE tenant_id=$1 AND actor_id=$2 AND event='core.document.download_refused'
                   AND payload->>'document_id'=$3 ORDER BY id DESC LIMIT 1",
                    &[&scope.tenant(), &viewer, &filed.id.to_string()],
                )
                .await?
                .get(0);
            if reason
                != if ended {
                    "grant_ended"
                } else {
                    "no_download_permission"
                }
            {
                return Err(format!("wrong refusal audit: {label}: {reason}").into());
            }
        }
        trail.finish(db, label, &[filed.id]).await?;
    }

    // Sharing with a portal customer (a company's business customers). The
    // customer's own download and refusals are proved, with their audit, by
    // `customer-share-walkthrough`; the share kept here goes with the delete.
    let company = CustomerShareInput {
        recipient: Recipient::Company(2),
        until: None,
    };
    trail.start(db).await?;
    let shared = write!(db, app, scope, "core.document.customer_share", |tx| {
        documents
            .share_customer(&mut tx, &scope, filed.id, &company)
            .await?
    });
    trail
        .finish(db, "share with a customer", &[filed.id])
        .await?;
    trail.start(db).await?;
    write!(db, app, scope, "core.document.customer_unshare", |tx| {
        documents
            .unshare_customer(&mut tx, &scope, filed.id, shared.id)
            .await?
    });
    trail.finish(db, "stop sharing", &[filed.id]).await?;
    write!(db, app, scope, "core.document.customer_share", |tx| {
        documents
            .share_customer(&mut tx, &scope, filed.id, &company)
            .await?
    });

    let copy_rev1 = documents.revisions(db, &scope, copy.id).await?[0].id;
    let obs_before_del = documents.get(db, &scope, obs.id).await?;
    write!(db, app, scope, "core.document.update", |tx| documents
        .update(
            &mut tx,
            &scope,
            obs_before_del.id,
            obs_before_del.version,
            &Patch {
                related_document_id: Some(Some(copy.id)),
                related_revision_id: Some(Some(copy_rev1)),
                relation: Some(Some("supersedes".into())),
                ..Patch::default()
            },
        )
        .await?);

    for (action, id, audited_ids) in [
        ("delete (link)", copy.id, vec![copy.id, obs.id]),
        ("delete (file)", filed.id, vec![filed.id]),
    ] {
        let document = documents.get(db, &scope, id).await?;
        trail.start(db).await?;
        write!(db, app, scope, "core.document.delete", |tx| documents
            .delete(&mut tx, &scope, id, document.version)
            .await?);
        // A deleting document is already unreadable; its metadata goes once
        // the files are, so wait for the row itself.
        for _ in 0..100 {
            let left: i64 = db
                .get()
                .await?
                .query_one(
                    "SELECT count(*) FROM core_documents WHERE tenant_id = $1 AND id = $2",
                    &[&scope.tenant(), &id],
                )
                .await?
                .get(0);
            if left == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        trail.finish(db, action, &audited_ids).await?;
        if id == copy.id {
            trail
                .lineage(
                    db,
                    obs.id,
                    json!({"related_document_id":copy.id,"related_revision_id":copy_rev1,"relation":"supersedes"}),
                    json!({"related_document_id":null,"related_revision_id":null,"relation":null}),
                )
                .await?;
        }
    }
    let obs_after_del = documents.get(db, &scope, obs.id).await?;
    if obs_after_del.related_document_id.is_some()
        || obs_after_del.related_revision_id.is_some()
        || obs_after_del.relation.is_some()
    {
        return Err("deleting referenced document did not clear related_revision_id".into());
    }

    let _ = stop.send(true);
    let _ = worker.await;
    if trail.gaps.is_empty() {
        println!("\nevery document action left audited evidence the per-document query finds");
        Ok(())
    } else {
        for gap in &trail.gaps {
            eprintln!("GAP {gap}");
        }
        Err(format!("{} audit gap(s)", trail.gaps.len()).into())
    }
}
