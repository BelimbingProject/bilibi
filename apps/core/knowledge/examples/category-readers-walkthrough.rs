//! Disposable-database proof that a limited category is closed on every read
//! path. One list of probes ([`Desk::sees`]) asks each staff path for the same
//! articles. Every reader sees them on every path while the category is open to
//! all staff; once it is limited, only the chosen role and company still do,
//! and the people outside, a knowledge manager among them, see them on none.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry as OperationRegistry,
};
use bilibi_authz::{
    grants::Grants, RoleDefinition, SystemAuthentication, SystemPrincipalDefinition, SystemScope,
    VocabularyContribution, VOCABULARY,
};
use bilibi_database::{Db, MutationBoundary};
use bilibi_knowledge::{
    CustomerQuery, Knowledge, Reference, APPROVE, AUTHOR, CUSTOMER_ASK, MANAGE, PUBLISH, SERVICE,
    VIEW,
};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::PersonId;
use bilibi_settings::{Settings, Target as SettingTarget};
use bilibi_tenancy::{Authentication, PortalScope, Scope};
use bilibi_ui::page::{PageRequest, PageService};
use bilibi_walkthrough_fixture::PASSWORD;
use bilibi_workflow::{
    ActionRequest, ApprovalMode, ApprovalPolicy, ApprovalQuery, ApprovalSeat, ApprovalSelector,
    ApprovalStage, Engine as WorkflowEngine,
};
use serde_json::{json, Value};
use std::{collections::HashMap, fs, os::unix::fs::PermissionsExt, sync::Arc};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const BOT: &str = "walkthrough-help-bot";
const TENANT: i64 = 1;
/// The company the limit names; only Lee Viewer has a desk there.
const COMPANY: i64 = 4;

inventory::submit! {
    Contribution::new(
        VOCABULARY,
        "core/knowledge.category-readers-walkthrough",
        Provenance { module: "core/knowledge", source: file!(), line: line!() },
        &VocabularyContribution {
            domains: &[],
            verbs: &[],
            capabilities: &[],
            roles: &[
                RoleDefinition::extension(
                    "manager",
                    &[VIEW, AUTHOR, PUBLISH, APPROVE, MANAGE, bilibi_records::VIEW, bilibi_search::SEARCH],
                ),
                RoleDefinition::extension(
                    "clerk",
                    &[VIEW, AUTHOR, PUBLISH, bilibi_records::VIEW, bilibi_search::SEARCH],
                ),
                RoleDefinition::extension(
                    "viewer",
                    &[VIEW, APPROVE, bilibi_records::VIEW, bilibi_search::SEARCH],
                ),
            ],
            system_principals: &[SystemPrincipalDefinition {
                name: BOT,
                capabilities: &[CUSTOMER_ASK],
            }],
        },
    )
}

type BoxError = Box<dyn std::error::Error>;

fn ensure(cond: bool, msg: impl Into<String>) -> Result<(), BoxError> {
    if cond {
        Ok(())
    } else {
        Err(msg.into().into())
    }
}

/// How many articles a saved category took from or gave to `people`.
fn count(saved: &Value, side: &str, people: &str) -> i64 {
    let groups = saved["effect"].as_array().into_iter().flatten();
    groups
        .filter(|group| {
            let listed = group[side].as_array().into_iter().flatten();
            listed.into_iter().any(|one| one == people)
        })
        .filter_map(|group| group["count"].as_i64())
        .sum()
}

/// One signed-in account.
struct Person {
    name: &'static str,
    scope: Scope,
    token: String,
}

struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: &'a str,
}

impl PlanAuthority for Browser<'_> {
    fn verify<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
    ) -> bilibi_tenancy::ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self.app.security.sessions.hold(tx, self.token).await?,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

/// The articles the probes look for. `word` is in every title, question and
/// body, and nowhere else.
struct Target {
    word: &'static str,
    category: i64,
    article: i64,
    /// Two published revisions and a draft, oldest first.
    revisions: [i64; 3],
    translation: i64,
    file: String,
    citation: String,
    gap: i64,
    person: i64,
}

/// What a read came back with. A refusal a reader may meet is not a sighting;
/// any other failure ends the walkthrough.
fn seen<T, E: std::fmt::Debug>(
    path: &str,
    result: Result<T, E>,
    found: impl FnOnce(&T) -> bool,
) -> Result<bool, BoxError> {
    match result {
        Ok(value) => Ok(found(&value)),
        Err(error) => {
            let text = format!("{error:?}");
            let refused = ["NotFound", "Forbidden", "not_found", "forbidden"];
            if refused.iter().any(|kind| text.contains(kind)) {
                Ok(false)
            } else {
                Err(format!("{path}: {text}").into())
            }
        }
    }
}

struct Desk {
    app: bilibi_web::App,
}

impl Desk {
    fn get<T: Send + Sync + 'static>(&self, id: &'static str) -> Result<Arc<T>, BoxError> {
        Ok(self.app.services.get::<T>(id)?)
    }

    async fn sign_in(
        &self,
        db: &mut Db,
        name: &'static str,
        email: &str,
    ) -> Result<Person, BoxError> {
        let signed = self.app.user.login(db, email, PASSWORD).await?;
        let scope = self.app.security.guard(db, &signed.token).await?;
        Ok(Person {
            name,
            scope,
            token: signed.token,
        })
    }

    async fn write(
        &self,
        db: &mut Db,
        who: &Person,
        key: &str,
        input: Value,
    ) -> Result<Value, BoxError> {
        let out = self
            .get::<Plans>("base/agent_api.plans")?
            .submit(
                db,
                &who.scope,
                &Browser {
                    app: &self.app,
                    token: &who.token,
                },
                &PlannedOperation {
                    key: key.into(),
                    input,
                },
            )
            .await
            .map_err(|e| format!("{} {key}: {e:?}", who.name))?;
        Ok(out["result"].clone())
    }

    async fn read(
        &self,
        db: &mut Db,
        scope: &Scope,
        key: &str,
        input: Value,
    ) -> Result<Value, bilibi_agent_api::Error> {
        let registry = self
            .app
            .services
            .get::<OperationRegistry>("base/agent_api.registry")
            .expect("operation registry");
        Ok(registry.read(db, scope, key, &input).await?["result"].clone())
    }

    async fn page(
        &self,
        db: &mut Db,
        who: &Person,
        operation: &'static str,
        path: &[(&str, String)],
        query: &[(&str, String)],
    ) -> Result<String, bilibi_database::Error> {
        let pages = self
            .app
            .services
            .get::<PageService<Scope, bilibi_database::Error>>("core/knowledge.pages")
            .expect("knowledge pages");
        let owned = |pairs: &[(&str, String)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect()
        };
        let request = PageRequest {
            db,
            scope: Some(&who.scope),
            operation,
            path: &owned(path),
            query: &owned(query),
            body: &[],
            framed: false,
        };
        Ok(pages.0.render(request).await?.html.to_string())
    }

    /// Every staff read path, and whether `who` finds the target there.
    async fn sees(
        &self,
        db: &mut Db,
        who: &Person,
        at: &Target,
    ) -> Result<Vec<(&'static str, bool)>, BoxError> {
        let word = at.word;
        let scope = &who.scope;
        let has = |value: &Value| value.to_string().contains(word);
        let mut found = Vec::new();

        // Operations, which people's AI connections call with the same scope.
        let article = json!({"article_id": at.article});
        let [first, second, draft] = at.revisions;
        for (path, key, input) in [
            ("article list", "core.knowledge.article.list", json!({})),
            (
                "drafts",
                "core.knowledge.article.list",
                json!({"status": "draft"}),
            ),
            (
                "search",
                "core.knowledge.article.search",
                json!({"text": word}),
            ),
            ("discover", "core.knowledge.discover", json!({"text": word})),
            ("article", "core.knowledge.article.get", article.clone()),
            (
                "one section",
                "core.knowledge.article.get",
                json!({"article_id": at.article, "sections": ["bands"]}),
            ),
            (
                "older revision",
                "core.knowledge.article.get",
                json!({"article_id": at.article, "number": 1}),
            ),
            (
                "revisions",
                "core.knowledge.article.revisions",
                article.clone(),
            ),
            (
                "translations",
                "core.knowledge.localization.list",
                article.clone(),
            ),
            (
                "translation",
                "core.knowledge.article.get",
                json!({"article_id": at.translation}),
            ),
            (
                "citation check",
                "core.knowledge.citations.check",
                json!({"citations": [at.citation]}),
            ),
            (
                "unanswered questions",
                "core.knowledge.gap.list",
                json!({"status": "all"}),
            ),
            (
                "unanswered search",
                "core.knowledge.gap.list",
                json!({"status": "all", "text": word}),
            ),
        ] {
            let out = self.read(db, scope, key, input).await;
            found.push((path, seen(path, out, has)?));
        }
        // A miss repeats the question, so only the passages count.
        let question = json!({"text": format!("What are the {word} bands?")});
        let answer = self.read(db, scope, "core.knowledge.ask", question).await;
        found.push(("ask", seen("ask", answer, |out| has(&out["passages"]))?));
        for (path, key) in [
            ("links of the article", "core.knowledge.article.links"),
            ("votes", "core.knowledge.article.rating"),
        ] {
            let out = self.read(db, scope, key, article.clone()).await;
            found.push((path, seen(path, out, |_| true)?));
        }
        for (path, revision) in [("attachment", second), ("attachment of a draft", draft)] {
            let input = json!({"revision_id": revision, "public_id": at.file});
            let out = self
                .read(db, scope, "core.knowledge.file.read", input)
                .await;
            found.push((path, seen(path, out, has)?));
        }
        let listed = self
            .read(db, scope, "core.knowledge.category.list", json!({}))
            .await;
        // A manager keeps the category in the list, marked as not readable.
        found.push((
            "category",
            seen("category", listed, |out| {
                out["categories"].as_array().is_some_and(|all| {
                    all.iter()
                        .any(|c| c["id"] == at.category && c["readable"] != json!(false))
                })
            })?,
        ));

        // Files asked of Media itself, past Knowledge.
        let media = self.get::<bilibi_media::Media>(bilibi_media::SERVICE)?;
        let opened = media.open_attachment(db, scope, &at.file).await;
        found.push(("file through Media", seen("Media", opened, |_| true)?));

        // What other modules ask.
        let knowledge = self.get::<Knowledge>(SERVICE)?;
        let suggested = knowledge.suggest_for_text(db, scope, word, 10).await;
        found.push((
            "suggestions",
            seen("suggestions", suggested, |all| !all.is_empty())?,
        ));
        let record = Reference::new("person", at.person.to_string());
        let linked = knowledge.articles_for_record(db, scope, &record).await;
        found.push((
            "articles for a record",
            seen("articles for a record", linked, |all| !all.is_empty())?,
        ));
        let search = self.get::<bilibi_search::Search>(bilibi_search::SERVICE)?;
        let hits = search.suggest(db, scope, word).await;
        let href = format!("/knowledge/articles/{}", at.article);
        found.push((
            "global search",
            seen("global search", hits, |found| {
                found.hits.iter().any(|hit| hit.href == href)
            })?,
        ));
        let rows = bilibi_grid::project(
            db,
            scope,
            "core_knowledge_articles",
            &[json!(at.article)],
            &["title"],
        )
        .await;
        found.push((
            "lists and reports",
            seen("lists and reports", rows, |found| !found.rows.is_empty())?,
        ));
        let resolved = self
            .read(
                db,
                scope,
                "base.records.resolve",
                json!({"references": [{"kind": bilibi_knowledge::ARTICLE_RECORD, "id": at.article.to_string()}]}),
            )
            .await;
        found.push(("record link", seen("record link", resolved, has)?));

        // Pages and the panel on a linked record.
        let id = ("id", at.article.to_string());
        let old = ("revision", first.to_string());
        let person = [
            ("person_id", at.person.to_string()),
            ("panel", "person-knowledge".to_owned()),
        ];
        let citation = [
            ("article", at.article.to_string()),
            ("revision", second.to_string()),
            ("start", "0".to_owned()),
            ("end", "40".to_owned()),
        ];
        let answered = [
            ("tab", "unanswered".to_owned()),
            ("status", "resolved".to_owned()),
        ];
        let languages = [("tab", "languages".to_owned())];
        for (path, operation, place, query) in [
            ("articles page", "list", &[][..], &[][..]),
            ("unanswered page", "list", &[], &answered),
            ("languages page", "list", &[], &languages),
            ("article page", "article", std::slice::from_ref(&id), &[]),
            (
                "older revision page",
                "article",
                std::slice::from_ref(&id),
                &[old],
            ),
            ("citation page", "citation", &citation, &[]),
            ("record panel", "person_panel", &person, &[]),
        ] {
            let html = self.page(db, who, operation, place, query).await;
            found.push((path, seen(path, html, |html| html.contains(word))?));
        }
        Ok(found)
    }

    /// Every path answers `who` the same: all find the target, or none does.
    async fn expect(
        &self,
        db: &mut Db,
        who: &Person,
        at: &Target,
        visible: bool,
        why: &str,
    ) -> Result<(), BoxError> {
        let found = self.sees(db, who, at).await?;
        let wrong: Vec<&str> = found
            .iter()
            .filter(|(_, sees)| *sees != visible)
            .map(|(path, _)| *path)
            .collect();
        ensure(
            wrong.is_empty(),
            format!(
                "{} {} ({why}), but not on: {}",
                who.name,
                if visible { "reads it" } else { "is kept out" },
                wrong.join(", ")
            ),
        )?;
        println!(
            "   {}: {} on {} paths ({why})",
            who.name,
            if visible { "reads it" } else { "kept out" },
            found.len()
        );
        Ok(())
    }

    /// How many articles `who` can list.
    async fn listed(&self, db: &mut Db, who: &Person) -> Result<i64, BoxError> {
        let found = self
            .read(db, &who.scope, "core.knowledge.article.list", json!({}))
            .await?;
        let rows = found.as_array().ok_or("the list is not a list")?;
        Ok(i64::try_from(rows.len())?)
    }

    /// Who can read a category, as its managers are told.
    async fn rule(&self, db: &mut Db, who: &Person, category: i64) -> Result<String, BoxError> {
        let all = self
            .read(db, &who.scope, "core.knowledge.category.list", json!({}))
            .await?;
        let mut rows = all["categories"].as_array().into_iter().flatten();
        let found = rows.find(|one| one["id"] == category).ok_or("category")?;
        Ok(found["who_can_read"].as_str().ok_or("rule")?.to_owned())
    }

    /// Set who can read a category, from its current version.
    async fn limit(
        &self,
        db: &mut Db,
        manager: &Person,
        category: i64,
        readers: Value,
    ) -> Result<Value, BoxError> {
        let all = self
            .read(
                db,
                &manager.scope,
                "core.knowledge.category.list",
                json!({}),
            )
            .await?;
        let now = all["categories"]
            .as_array()
            .and_then(|list| list.iter().find(|c| c["id"] == category))
            .ok_or("managers list every category")?
            .clone();
        self.write(
            db,
            manager,
            "core.knowledge.category.save",
            json!({
                "category_id": category, "version": now["version"], "name": now["name"],
                "parent_id": now["parent_id"], "position": now["position"], "readers": readers
            }),
        )
        .await
    }
}

fn id(value: &Value, key: &str) -> Result<i64, BoxError> {
    value[key]
        .as_i64()
        .ok_or_else(|| format!("{key} in {value}").into())
}

/// An article with two published revisions, a draft, an attachment, a German
/// translation, a linked person and an answered question, in one category.
async fn publish_target(
    desk: &Desk,
    db: &mut Db,
    author: &Person,
    word: &'static str,
    category: i64,
    person: i64,
) -> Result<Target, BoxError> {
    let gap = desk
        .write(
            db,
            author,
            "core.knowledge.gap.record",
            json!({"question": format!("Who decides the {word} bands?")}),
        )
        .await?;
    let gap = id(&gap, "id")?;
    let first = desk
        .write(
            db,
            author,
            "core.knowledge.article.create",
            json!({
                "title": format!("The {word} bands"),
                "summary": format!("How {word} bands are set."),
                "questions": [format!("What are the {word} bands?")],
                "body_markdown": format!("## Bands\n\nThe {word} bands run from A to F.\n"),
                "for_support": true,
                "category_id": category,
                "closes_gap_id": gap,
                "links": [{"kind": "person", "id": person.to_string()}],
                "files": [{
                    "file_name": format!("{word}.txt"),
                    "content": STANDARD.encode(format!("{word} band table\n"))
                }],
                "publish": true
            }),
        )
        .await?;
    let article = id(&first, "article_id")?;
    desk.write(
        db,
        author,
        "core.knowledge.article.rate",
        json!({"article_id": article, "useful": true}),
    )
    .await?;
    // Made from the first revision, so the second puts it on the list of those due.
    let translation = desk
        .write(
            db,
            author,
            "core.knowledge.article.localize",
            json!({"article_id": article, "language": "de", "title": format!("Die {word} Stufen")}),
        )
        .await?;
    let second = desk
        .write(
            db,
            author,
            "core.knowledge.article.save",
            json!({
                "article_id": article, "revision_id": first["revision_id"], "version": first["version"],
                "body_markdown": format!("## Bands\n\nThe {word} bands run from A to G.\n"),
                "publish": true
            }),
        )
        .await?;
    let draft = desk
        .write(
            db,
            author,
            "core.knowledge.article.save",
            json!({
                "article_id": article, "revision_id": second["revision_id"], "version": second["version"],
                "body_markdown": format!("## Bands\n\nThe {word} bands may run from A to H.\n")
            }),
        )
        .await?;
    let got = desk
        .read(
            db,
            &author.scope,
            "core.knowledge.article.get",
            json!({"article_id": article}),
        )
        .await?;
    let file = got["files"][0]["public_id"]
        .as_str()
        .ok_or("attachment")?
        .to_owned();
    let asked = desk
        .read(
            db,
            &author.scope,
            "core.knowledge.ask",
            json!({"text": format!("What are the {word} bands?")}),
        )
        .await?;
    let citation = asked["passages"][0]["citation_key"]
        .as_str()
        .ok_or("citation")?
        .to_owned();
    Ok(Target {
        word,
        category,
        article,
        revisions: [
            id(&first, "revision_id")?,
            id(&second, "revision_id")?,
            id(&draft, "revision_id")?,
        ],
        translation: id(&translation, "article_id")?,
        file,
        citation,
        gap,
        person,
    })
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    if std::env::var("BILIBI_CATEGORY_READERS_WALKTHROUGH").as_deref() != Ok("disposable") {
        return Err(
            "Set BILIBI_CATEGORY_READERS_WALKTHROUGH=disposable on a disposable database.".into(),
        );
    }
    let root = std::env::var("BILIBI_CATEGORY_READERS_WALKTHROUGH_ROOT")
        .map_err(|_| "Set BILIBI_CATEGORY_READERS_WALKTHROUGH_ROOT to a disposable directory.")?;
    fs::create_dir_all(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    let root = fs::canonicalize(&root)?.to_string_lossy().into_owned();
    bilibi_base::link();
    bilibi_core::link();

    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_module_registry::discover()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    if std::env::args().nth(1).as_deref() == Some("seed") {
        db.release();
        bilibi_web::seed::production(&pool).await?;
        return Ok(());
    }

    // Sam Staff holds the Payroll role, Lee Viewer has a desk at the company,
    // Kim Contractor and Ada Manager have neither.
    db.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) \
             VALUES(1,1,1),(1,2,1),(1,2,{COMPANY}),(1,3,1),(1,4,1),(1,7,1) ON CONFLICT DO NOTHING; \
             INSERT INTO roles(tenant_id,name,code,is_system,grant_all) \
             VALUES(1,'Payroll team','payroll_team',false,false),(1,'Bonus team','bonus_team',false,false); \
             INSERT INTO principal_roles(tenant_id,user_id,role_id) \
             SELECT 1,3,id FROM roles WHERE tenant_id=1 AND code='payroll_team';"
        ))
        .await?;
    let desk = Desk {
        app: bilibi_web::App::new(&pool, "https://core-knowledge.localhost")?,
    };
    let grants = desk.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let boundary = desk.get::<MutationBoundary>("base/database.mutations")?;

    let admin = desk.sign_in(db, "Alex Admin", "admin@example.test").await?;
    {
        let settings = desk.get::<Settings>("base/settings.store")?;
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, admin.scope.mutation_context("walkthrough.storage"))
            .await?;
        for (key, value) in [
            ("media.disks", json!({"local": root})),
            ("media.attachment_disk", json!("local")),
        ] {
            settings
                .put(&mut tx, &admin.scope, SettingTarget::Global, key, value)
                .await?;
        }
        tx.commit().await?;
    }
    let manager = desk
        .sign_in(db, "Ada Manager", "manager@example.test")
        .await?;
    let payroll = desk.sign_in(db, "Sam Staff", "staff@example.test").await?;
    let local = desk
        .sign_in(db, "Lee Viewer", "viewer@example.test")
        .await?;
    let outsider = desk
        .sign_in(db, "Kim Contractor", "contractor@example.test")
        .await?;
    let everyone = [&manager, &payroll, &local, &outsider];
    let role: i64 = db
        .get()
        .await?
        .query_one("SELECT id FROM roles WHERE code='payroll_team'", &[])
        .await?
        .get(0);
    let other_role: i64 = db
        .get()
        .await?
        .query_one("SELECT id FROM roles WHERE code='bonus_team'", &[])
        .await?
        .get(0);
    let person: i64 = db
        .get()
        .await?
        .query_one(
            "INSERT INTO persons(tenant_id, code, name, kind) \
             VALUES (1, 'help_reader', 'Help Reader', 'human') RETURNING id",
            &[],
        )
        .await?
        .get(0);

    println!("== 1. a category nobody limited is open to all staff");
    for (code, name) in [("en", "English"), ("de", "German")] {
        desk.write(
            db,
            &manager,
            "core.knowledge.language.save",
            json!({"code": code, "name": name}),
        )
        .await?;
    }
    let pay = desk
        .write(
            db,
            &manager,
            "core.knowledge.category.save",
            json!({"name": "Pay"}),
        )
        .await?;
    ensure(pay["readers"].is_null(), "a new category is for all staff")?;
    let pay = id(&pay, "id")?;
    let bonus = desk
        .write(
            db,
            &manager,
            "core.knowledge.category.save",
            json!({"name": "Bonus", "parent_id": pay}),
        )
        .await?;
    let bonus = id(&bonus, "id")?;
    let top = publish_target(&desk, db, &manager, "quokka", pay, person).await?;
    let person_below: i64 = db
        .get()
        .await?
        .query_one(
            "INSERT INTO persons(tenant_id, code, name, kind) \
             VALUES (1, 'bonus_reader', 'Bonus Reader', 'human') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    let below = publish_target(&desk, db, &manager, "numbat", bonus, person_below).await?;
    for who in everyone {
        desk.expect(db, who, &top, true, "no limit").await?;
        desk.expect(db, who, &below, true, "no limit").await?;
    }

    println!("== 2. only a knowledge manager sets the limit");
    let only = json!({"companies": [COMPANY], "roles": [role]});
    for who in [&payroll, &local, &outsider] {
        let tried = desk
            .write(
                db,
                who,
                "core.knowledge.category.save",
                json!({"category_id": pay, "version": 1, "name": "Pay", "readers": only}),
            )
            .await;
        ensure(tried.is_err(), format!("{} may not limit Pay", who.name))?;
    }
    for wrong in [
        json!({"companies": [100]}),
        json!({"roles": [5]}),
        json!({"companies": [], "roles": []}),
    ] {
        ensure(
            desk.limit(db, &manager, pay, wrong.clone()).await.is_err(),
            format!("another tenant's or no reader is refused: {wrong}"),
        )?;
    }

    println!("== 3. limited to one role and one company");
    let before = desk.listed(db, &manager).await?;
    let saved = desk.limit(db, &manager, pay, only.clone()).await?;
    let lost = before - desk.listed(db, &manager).await?;
    ensure(
        saved["readable"] == json!(false) && saved["readers"]["roles"][0]["name"] == "Payroll team",
        "the manager is told that they are not among the readers",
    )?;
    ensure(
        lost >= 2
            && count(&saved, "hidden_from", "you") == lost
            && count(&saved, "hidden_from", "some_staff") == lost
            && count(&saved, "opened_to", "more_staff") == 0
            && saved["effect"].as_array().is_some_and(|all| all.len() == 1)
            && saved["effect"][0]["titles"][0].is_string(),
        format!("the manager is told of the {lost} articles they lose, by name and once: {saved}"),
    )?;
    desk.expect(db, &payroll, &top, true, "holds the role")
        .await?;
    desk.expect(db, &local, &top, true, "works in the company")
        .await?;
    desk.expect(db, &outsider, &top, false, "neither").await?;
    desk.expect(db, &manager, &top, false, "manages, but is not a reader")
        .await?;
    // The category below follows the one above.
    desk.expect(db, &payroll, &below, true, "holds the role")
        .await?;
    desk.expect(db, &local, &below, true, "works in the company")
        .await?;
    desk.expect(db, &outsider, &below, false, "the limit above")
        .await?;
    desk.expect(db, &manager, &below, false, "the limit above")
        .await?;

    println!("== 4. an outsider cannot write there either");
    let now = desk
        .read(
            db,
            &payroll.scope,
            "core.knowledge.article.get",
            json!({"article_id": top.article}),
        )
        .await?;
    let (revision, version) = (now["revision_id"].clone(), now["version"].clone());
    let open = desk
        .write(
            db,
            &outsider,
            "core.knowledge.article.create",
            json!({"title": "Parking", "body_markdown": "Use level 2.", "publish": true}),
        )
        .await?;
    let gap_version: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT version FROM core_knowledge_gaps WHERE id=$1",
            &[&top.gap],
        )
        .await?
        .get(0);
    for who in [&manager, &outsider] {
        for (key, input) in [
            (
                "core.knowledge.article.create",
                json!({"title": "Planted", "category_id": pay}),
            ),
            (
                "core.knowledge.article.save",
                json!({"article_id": top.article, "revision_id": revision, "version": version, "title": "Changed"}),
            ),
            (
                "core.knowledge.article.save",
                json!({"article_id": open["article_id"], "revision_id": open["revision_id"], "version": open["version"], "category_id": pay}),
            ),
            (
                "core.knowledge.article.transition",
                json!({"article_id": top.article, "revision_id": revision, "version": version, "to": "publish"}),
            ),
            (
                "core.knowledge.article.delete",
                json!({"article_id": top.article, "revision_id": revision, "version": version}),
            ),
            (
                "core.knowledge.article.rate",
                json!({"article_id": top.article, "useful": false}),
            ),
            (
                "core.knowledge.article.link",
                json!({"article_id": top.article, "record": {"kind": "person", "id": person.to_string()}}),
            ),
            (
                "core.knowledge.article.localize",
                json!({"article_id": top.article, "language": "en"}),
            ),
            (
                "core.knowledge.gap.dismiss",
                json!({"gap_id": top.gap, "version": gap_version}),
            ),
        ] {
            let tried = desk.write(db, who, key, input).await;
            let Err(error) = tried else {
                return Err(format!("{} must not {key} in a closed category", who.name).into());
            };
            ensure(
                !error.to_string().contains(top.word),
                format!("the refusal of {key} gives nothing away: {error}"),
            )?;
        }
    }

    println!("== 5. a draft moved into the closed category stays out of sight");
    let moved = desk
        .write(
            db,
            &payroll,
            "core.knowledge.article.save",
            json!({
                "article_id": open["article_id"], "revision_id": open["revision_id"],
                "version": open["version"], "title": "Parking wombat", "category_id": pay
            }),
        )
        .await?;
    let parking = json!({"article_id": open["article_id"]});
    let still = desk
        .read(
            db,
            &outsider.scope,
            "core.knowledge.article.get",
            parking.clone(),
        )
        .await?;
    ensure(
        still["title"] == "Parking" && !still.to_string().contains("wombat"),
        "the outsider keeps the published text",
    )?;
    let list = desk
        .read(
            db,
            &outsider.scope,
            "core.knowledge.article.revisions",
            parking,
        )
        .await?;
    ensure(
        !list.to_string().contains("wombat"),
        "the draft is not among the revisions",
    )?;
    let over = desk
        .write(
            db,
            &outsider,
            "core.knowledge.article.save",
            json!({
                "article_id": open["article_id"], "revision_id": still["revision_id"],
                "version": still["version"], "title": "Parking again"
            }),
        )
        .await;
    ensure(
        over.is_err_and(|e| e.to_string().contains("already changing this article")),
        "an edit does not replace a draft its author cannot see",
    )?;
    // A manager who cannot read it may still clear it out of the way.
    let bikes = desk
        .write(
            db,
            &outsider,
            "core.knowledge.article.create",
            json!({"title": "Bike shed", "body_markdown": "Use the code.", "publish": true}),
        )
        .await?;
    desk.write(
        db,
        &payroll,
        "core.knowledge.article.save",
        json!({
            "article_id": bikes["article_id"], "revision_id": bikes["revision_id"],
            "version": bikes["version"], "title": "Bike wombat", "category_id": pay
        }),
    )
    .await?;
    let shed = json!({"article_id": bikes["article_id"]});
    let theirs = desk
        .read(
            db,
            &outsider.scope,
            "core.knowledge.article.get",
            shed.clone(),
        )
        .await?;
    ensure(
        theirs["hidden_draft"].is_null(),
        "only a manager is told of the draft",
    )?;
    let managed = desk
        .read(db, &manager.scope, "core.knowledge.article.get", shed)
        .await?;
    ensure(
        !managed.to_string().contains("wombat"),
        "the manager is not shown the draft",
    )?;
    let clear = json!({
        "article_id": bikes["article_id"],
        "revision_id": managed["hidden_draft"]["revision_id"],
        "version": managed["hidden_draft"]["version"]
    });
    let tried = desk
        .write(
            db,
            &outsider,
            "core.knowledge.article.delete",
            clear.clone(),
        )
        .await;
    ensure(tried.is_err(), "only a manager clears a hidden draft")?;
    let cleared = desk
        .write(db, &manager, "core.knowledge.article.delete", clear)
        .await?;
    ensure(
        cleared["article_deleted"] == json!(false) && !cleared.to_string().contains("wombat"),
        "the draft goes, the published article stays",
    )?;
    desk.write(
        db,
        &outsider,
        "core.knowledge.article.save",
        json!({
            "article_id": bikes["article_id"], "revision_id": bikes["revision_id"],
            "version": bikes["version"], "title": "Bike store"
        }),
    )
    .await?;

    // Taking the published text down works, and does not show the draft.
    let down = desk
        .write(
            db,
            &outsider,
            "core.knowledge.article.transition",
            json!({"article_id": open["article_id"], "revision_id": still["revision_id"], "version": still["version"], "to": "unpublish"}),
        )
        .await?;
    ensure(
        down["revision_id"] == still["revision_id"] && !down.to_string().contains("wombat"),
        "unpublishing answers with the text that was taken down",
    )?;
    // The waiting draft does not take the article away from those outside.
    for who in [&outsider, &manager] {
        let after = desk
            .read(
                db,
                &who.scope,
                "core.knowledge.article.get",
                json!({"article_id": open["article_id"]}),
            )
            .await?;
        ensure(
            after["revision_id"] == still["revision_id"] && !after.to_string().contains("wombat"),
            format!("{} still opens the article taken down", who.name),
        )?;
    }
    desk.write(
        db,
        &payroll,
        "core.knowledge.article.delete",
        json!({"article_id": open["article_id"], "revision_id": moved["revision_id"], "version": moved["version"]}),
    )
    .await
    .map(|_| ())
    .or_else(|e| {
        // Only its author or a manager deletes a draft; either way it is refused
        // without showing it.
        ensure(!e.to_string().contains("wombat"), "no title in the refusal")
    })?;
    desk.read(
        db,
        &outsider.scope,
        "core.knowledge.article.get",
        json!({"article_id": open["article_id"]}),
    )
    .await?;

    // An article moved into the closed category stays there when its latest
    // revision is taken down and deleted.
    let first = desk
        .write(
            db,
            &payroll,
            "core.knowledge.article.create",
            json!({"title": "Dingo rates", "body_markdown": "Old dingo rates.", "publish": true}),
        )
        .await?;
    let moved = desk
        .write(
            db,
            &payroll,
            "core.knowledge.article.save",
            json!({
                "article_id": first["article_id"], "revision_id": first["revision_id"],
                "version": first["version"], "category_id": pay, "publish": true
            }),
        )
        .await?;
    let down = desk
        .write(
            db,
            &payroll,
            "core.knowledge.article.transition",
            json!({"article_id": first["article_id"], "revision_id": moved["revision_id"], "version": moved["version"], "to": "unpublish"}),
        )
        .await?;
    desk.write(
        db,
        &payroll,
        "core.knowledge.article.delete",
        json!({"article_id": first["article_id"], "revision_id": down["revision_id"], "version": down["version"]}),
    )
    .await?;
    let dingo = json!({"article_id": first["article_id"]});
    let kept = desk
        .read(
            db,
            &payroll.scope,
            "core.knowledge.article.get",
            dingo.clone(),
        )
        .await?;
    ensure(
        kept["revision_id"] == first["revision_id"] && kept["category_id"] == json!(pay),
        "the older revision took the limited category over",
    )?;
    let tried = desk
        .read(db, &outsider.scope, "core.knowledge.article.get", dingo)
        .await;
    ensure(
        tried.is_err(),
        "deleting a revision does not open an older one",
    )?;

    // Asking again a question that a hidden draft answers.
    let question = "When do quokka allowances start?";
    let asked = desk
        .write(
            db,
            &payroll,
            "core.knowledge.gap.record",
            json!({"question": question}),
        )
        .await?;
    desk.write(
        db,
        &payroll,
        "core.knowledge.article.create",
        json!({"title": "Allowances", "body_markdown": "In May.", "category_id": pay, "closes_gap_id": asked["id"]}),
    )
    .await?;
    let again = desk
        .write(
            db,
            &outsider,
            "core.knowledge.gap.record",
            json!({"question": question}),
        )
        .await?;
    ensure(
        again["ask_count"] == 1 && again["article_id"].is_null(),
        "the asker is not told that somebody is answering it",
    )?;

    // A translation the author may not read.
    let source = desk
        .write(
            db,
            &outsider,
            "core.knowledge.article.create",
            json!({"title": "Lockers", "body_markdown": "Use the blue ones.", "publish": true}),
        )
        .await?;
    let german = desk
        .write(
            db,
            &payroll,
            "core.knowledge.article.localize",
            json!({"article_id": source["article_id"], "language": "de"}),
        )
        .await?;
    desk.write(
        db,
        &payroll,
        "core.knowledge.article.save",
        json!({
            "article_id": german["article_id"], "revision_id": german["revision_id"],
            "version": german["version"], "category_id": pay
        }),
    )
    .await?;
    let refused = desk
        .write(
            db,
            &outsider,
            "core.knowledge.article.localize",
            json!({"article_id": source["article_id"], "language": "de"}),
        )
        .await;
    ensure(
        refused.is_err_and(|e| !e.to_string().contains("already exists")),
        "a translation the author may not read is not given away",
    )?;

    // Who gains is counted while the category stays limited, too.
    let narrower = desk
        .limit(db, &manager, bonus, json!({"roles": [role]}))
        .await?;
    ensure(
        count(&narrower, "opened_to", "more_staff") == 0,
        "a narrower limit opens nothing",
    )?;
    let rule = desk.rule(db, &manager, bonus).await?;
    ensure(
        rule == "Staff with the Payroll team role",
        format!("the narrower limit says it all: {rule}"),
    )?;
    desk.limit(db, &manager, bonus, json!({"roles": [other_role]}))
        .await?;
    let rule = desk.rule(db, &manager, bonus).await?;
    ensure(
        rule == "Staff with the Bonus team role who are also in Company 004 or have the Payroll team role",
        format!("both limits are told: {rule}"),
    )?;
    let wider = desk.limit(db, &manager, bonus, Value::Null).await?;
    ensure(
        count(&wider, "opened_to", "more_staff") >= 1
            && count(&wider, "opened_to", "all_staff") == 0
            && wider["effect"][0]["titles"] == json!([]),
        format!("back to the wider limit above, the gain is counted without names: {wider}"),
    )?;
    ensure(
        desk.rule(db, &manager, bonus).await? == desk.rule(db, &manager, pay).await?,
        "a category with no limit of its own says the one above it",
    )?;

    println!("== 6. customers and partners read no limited category");
    desk.write(
        db,
        &payroll,
        "core.knowledge.article.create",
        json!({
            "title": "Reseller pangolin fees", "body_markdown": "## Fees\n\nThe pangolin fee is 4%.",
            "audience": "partner", "category_id": pay, "publish": true
        }),
    )
    .await?;
    for (audience, found) in [("internal", true), ("partner", false)] {
        let answer = desk
            .read(
                db,
                &payroll.scope,
                "core.knowledge.ask",
                json!({"text": "What is the pangolin fee?", "audience": audience}),
            )
            .await?;
        ensure(
            answer["passages"].to_string().contains("pangolin") == found,
            format!("an answer for {audience}: limited text there is {found}"),
        )?;
    }
    let external = desk
        .write(
            db,
            &payroll,
            "core.knowledge.article.create",
            json!({
                "title": "Payslip portal bilby", "summary": "Open your bilby payslip.",
                "questions": ["Where is my bilby payslip?"],
                "body_markdown": "## Payslips\n\nOpen the bilby payslip page.",
                "audience": "external", "publish": true,
                "files": [{"file_name": "bilby.txt", "content": STANDARD.encode("bilby steps\n")}]
            }),
        )
        .await?;
    let help = id(&external, "article_id")?;
    let auth = desk.get::<Authentication>("base/tenancy.authentication")?;
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                manager.scope.mutation_context("walkthrough.customer"),
            )
            .await?;
        let user = desk
            .app
            .user
            .create_customer_in(
                &mut tx,
                &bilibi_core::user::NewCustomer {
                    name: "Help Reader",
                    email: "help-reader@example.test",
                    password: PASSWORD,
                    person: PersonId::new(person).map_err(|_| "person id")?,
                    affiliation: None,
                },
            )
            .await
            .map_err(|e| format!("create customer: {e:?}"))?;
        let sealed = PortalScope::seal(
            auth.authenticate(tx.sql(), TENANT, user, String::new())
                .await?,
        )?;
        grants
            .assign_portal_role_in(&mut tx, &sealed, bilibi_portal::PORTAL_ROLE)
            .await?;
        tx.commit().await?;
    }
    let signed = desk
        .app
        .user
        .portal_login(db, TENANT, "help-reader@example.test", PASSWORD)
        .await
        .map_err(|e| format!("portal login: {e:?}"))?;
    let customer = desk.app.security.guard_portal(db, &signed.token).await?;
    let bot = {
        let client = db.get().await?;
        let system = SystemScope::rehydrate(&**client, TENANT, Some(BOT)).await?;
        auth.for_system(&**client, &system).await?
    };
    let shared = desk
        .write(
            db,
            &manager,
            "core.knowledge.category.save",
            json!({"name": "Payslips"}),
        )
        .await?;
    let shared = id(&shared, "id")?;
    let put = desk
        .write(
            db,
            &payroll,
            "core.knowledge.article.save",
            json!({"article_id": help, "revision_id": external["revision_id"], "version": external["version"], "category_id": shared, "publish": true}),
        )
        .await?;
    let help_file = desk
        .read(
            db,
            &payroll.scope,
            "core.knowledge.article.get",
            json!({"article_id": help}),
        )
        .await?["files"][0]["public_id"]
        .as_str()
        .ok_or("help file")?
        .to_owned();
    ensure(put["status"] == "published", "the help article is live")?;
    let knowledge = desk.get::<Knowledge>(SERVICE)?;
    for visible in [true, false, true] {
        if !visible {
            let saved = desk.limit(db, &manager, shared, only.clone()).await?;
            ensure(
                count(&saved, "hidden_from", "customers") == 1,
                "the save counts the help article customers lose",
            )?;
        }
        let mut paths = Vec::new();
        let article = knowledge.portal_article(db, &customer, help).await;
        paths.push(("help article", seen("help article", article, |_| true)?));
        let query = CustomerQuery {
            text: "bilby".into(),
            ..CustomerQuery::default()
        };
        let found = knowledge.portal_search(db, &customer, &query).await;
        paths.push((
            "help search",
            seen("help search", found, |found| found.total > 0)?,
        ));
        let file = knowledge
            .open_portal_file(db, &customer, help, &help_file)
            .await;
        paths.push(("help file", seen("help file", file, |_| true)?));
        let question = json!({"text": "Where is my bilby payslip?"});
        let answer = desk
            .read(db, &bot, "core.knowledge.customer.ask", question.clone())
            .await;
        paths.push((
            "answer for a customer",
            seen("customer.ask", answer, |out| {
                out.to_string().contains("bilby payslip page")
            })?,
        ));
        // Staff who may read it themselves still do not quote it to customers.
        let quoted = desk
            .read(
                db,
                &payroll.scope,
                "core.knowledge.ask",
                json!({"text": "Where is my bilby payslip?", "audience": "external"}),
            )
            .await;
        paths.push((
            "staff answer for a customer",
            seen("external ask", quoted, |out| {
                out.to_string().contains("bilby payslip page")
            })?,
        ));
        let wrong: Vec<&str> = paths
            .iter()
            .filter(|(_, sees)| *sees != visible)
            .map(|(path, _)| *path)
            .collect();
        ensure(
            wrong.is_empty(),
            format!("customers, readable {visible}: wrong on {wrong:?}"),
        )?;
        if !visible {
            let saved = desk.limit(db, &manager, shared, Value::Null).await?;
            ensure(
                count(&saved, "opened_to", "all_staff") == 1
                    && count(&saved, "opened_to", "customers") == 1,
                "the save counts the article all staff and customers gain",
            )?;
        }
    }

    println!("== 7. reviews reach only reviewers who can read the article");
    let rules = ApprovalPolicy {
        stages: vec![ApprovalStage {
            key: "review".into(),
            label: "Editorial review".into(),
            mode: ApprovalMode::Any,
            seats: vec![ApprovalSeat {
                key: "reviewer".into(),
                label: "Reviewer".into(),
                capability: APPROVE.into(),
                selector: ApprovalSelector::Capability,
                delegation: false,
                reminder_hours: None,
                escalation_hours: None,
                escalation: None,
            }],
        }],
        rules: vec![],
        distinct_stages: false,
        approval_reason: false,
        allow_preparer: true,
    };
    desk.write(
        db,
        &manager,
        "core.knowledge.review.rules",
        json!({"company": 1, "expected": 0, "reason": "Review first", "policy": serde_json::to_string(&rules)?}),
    )
    .await?;
    let sent = desk
        .write(
            db,
            &payroll,
            "core.knowledge.article.create",
            json!({"title": "Overtime dunnart", "body_markdown": "Paid at 1.5.", "category_id": pay, "publish": true}),
        )
        .await?;
    ensure(sent["status"] == "in_review", "the rule asks for a review")?;
    let request: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT request_id FROM core_knowledge_reviews WHERE revision_id=$1 AND status='awaiting'",
            &[&id(&sent, "revision_id")?],
        )
        .await?
        .get(0);
    let workflow = desk.get::<WorkflowEngine>(bilibi_workflow::SERVICE)?;
    for (who, visible) in [(&local, true), (&manager, false), (&outsider, false)] {
        let query = ApprovalQuery {
            limit: 50,
            after: None,
            company: None,
            case: None,
            overdue: false,
        };
        let inbox = workflow.my_approvals(db, &who.scope, &query).await;
        let inbox = seen("approvals", inbox, |page| {
            format!("{:?}", page.entries).contains("dunnart")
        })?;
        let detail = workflow.approval_detail(db, &who.scope, request).await;
        let detail = seen("approval", detail, |_| true)?;
        let history = workflow
            .approval_history(db, &who.scope, request, 0, 10)
            .await;
        let history = seen("approval history", history, |_| true)?;
        ensure(
            [inbox, detail, history] == [visible; 3],
            format!(
                "{} on the review: list {inbox}, detail {detail}, history {history}",
                who.name
            ),
        )?;
    }

    println!("== 8. a limit never opens by accident");
    // The role goes away with its last holder; the company stays.
    db.get()
        .await?
        .batch_execute(
            "DELETE FROM principal_roles WHERE role_id=(SELECT id FROM roles WHERE code='payroll_team'); \
             DELETE FROM roles WHERE code='payroll_team';",
        )
        .await?;
    desk.expect(db, &payroll, &top, false, "the role is gone")
        .await?;
    // The review is decided after its author lost access.
    let detail = workflow.approval_detail(db, &local.scope, request).await?;
    let round: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM core_knowledge_reviews WHERE request_id=$1",
            &[&request],
        )
        .await?
        .get(0);
    let mut vote = ActionRequest::new(
        "core.knowledge.review.decide",
        "category-readers:decide:1",
        detail.subject_version,
    );
    vote.payload = json!({
        "request": request, "stage": "review", "seat": "reviewer",
        "version": detail.request.version, "routing_version": detail.request.routing_version,
        "approve": true, "reason": "Checked", "input": {}
    });
    let decided = workflow
        .execute_action(db, &local.scope, "core.knowledge.review", round, vote)
        .await?;
    ensure(decided.outcome == "approved", "the review is decided")?;
    let told: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM notifications WHERE user_id=$1 \
             AND (title LIKE '%dunnart%' OR url LIKE '/knowledge/articles/' || $2::text || '%')",
            &[&payroll.scope.user(), &id(&sent, "article_id")?.to_string()],
        )
        .await?
        .get(0);
    ensure(told == 0, "an author who lost access hears nothing more")?;
    desk.expect(db, &local, &top, true, "works in the company")
        .await?;
    db.get()
        .await?
        .execute("DELETE FROM core_knowledge_category_readers", &[])
        .await?;
    for who in everyone {
        desk.expect(db, who, &top, false, "nobody is left").await?;
    }
    let renamed = desk
        .write(
            db,
            &manager,
            "core.knowledge.category.save",
            json!({"category_id": pay, "version": version_of(db, pay).await?, "name": "Pay and bonus"}),
        )
        .await?;
    ensure(
        renamed["readers"] == json!({"companies": [], "roles": []}),
        "renaming a category keeps its limit",
    )?;
    desk.expect(db, &outsider, &top, false, "still nobody")
        .await?;
    desk.write(
        db,
        &manager,
        "core.knowledge.category.save",
        json!({"category_id": bonus, "version": version_of(db, bonus).await?, "name": "Yearly bonus"}),
    )
    .await?;
    desk.expect(db, &outsider, &below, false, "renamed, still below it")
        .await?;
    // Deleting the category below keeps its articles under the limit above.
    desk.write(
        db,
        &manager,
        "core.knowledge.category.delete",
        json!({"category_id": bonus, "version": version_of(db, bonus).await?}),
    )
    .await?;
    desk.expect(db, &outsider, &below, false, "moved up, still limited")
        .await?;

    println!("== 9. opened again, every path answers everyone");
    let opened = desk.limit(db, &manager, pay, Value::Null).await?;
    ensure(
        count(&opened, "opened_to", "all_staff") >= 2,
        "the save counts the articles all staff gain",
    )?;
    for who in everyone {
        desk.expect(db, who, &top, true, "no limit").await?;
    }
    println!("category readers walkthrough passed");
    Ok(())
}

async fn version_of(db: &Db, category: i64) -> Result<i64, BoxError> {
    Ok(db
        .get()
        .await?
        .query_one(
            "SELECT version FROM core_knowledge_categories WHERE id=$1",
            &[&category],
        )
        .await?
        .get(0))
}
