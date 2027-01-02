//! Running-database proof that a page load asks each access question once
//! (Base Authz README, "One page load asks once"): every verdict is the one the
//! database gives, for each account, an impersonation, another tenant and each
//! company, with all of them asking in the same load; a permission removed
//! while a page loads counts from the next load; a write inside a load asks
//! again in its transaction; and a decision, allowed or denied, is logged once
//! in a load, and every time outside one. What a page shows (`ProvenViewer`) is
//! what each capability, operator and owner check says on its own, and the
//! company page and appearance settings place a contributed panel only for a
//! reader who qualifies, without logging a decision. Explicit disposable DB
//! with the walkthrough fixture only; exits non-zero when a check does not
//! hold. One person at two desks, seen by an operator, and through two AI
//! connections or one connection at two permissions shares no answer, and a
//! redraw after a write begins with none. The desks, the view-as and two
//! accounts are also asked through one browser session, so the session cannot
//! be what keeps their answers apart.
//!
//! BILIBI_PAGE_LOAD_ANSWERS=disposable cargo run -p bilibi-web --example page-load-answers
use bilibi_authz::grants::{Direct, Grants};
use bilibi_database::{page_load, Db, Error, MutationBoundary};
use bilibi_module_registry::{
    contributions::{Access, Contribution, Embed, EmbedContext, EMBEDS},
    Layer, Module, Provenance, Service,
};
use bilibi_tenancy::{AccessQuestion, AgentPermission, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, Page, PageFuture, PageRequest, PageService};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const KEY: &str = bilibi_company::VIEW;
const VIEWER: i64 = 2;
const ADMIN: i64 = 4;

/// Held by the administrator alone.
const SELDOM: &str = "admin.user.sso.manage";
const PANELS: &str = "extensions/page_load_reference";
const PANEL_PAGES: &str = "extensions/page_load_reference.pages";

/// Panels of every guarded access on the two pages. Only their anchors are
/// looked at, so nothing here is ever drawn.
struct Undrawn;
impl Page<Scope, Error> for Undrawn {
    fn render<'a>(&'a self, _: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async { Err(Error::NotFound) })
    }
}
inventory::submit! {
    Module {
        id: PANELS, layer: Layer::Extensions, dependencies: &["base/ui"], migrations: &[],
        services: &[Service {
            id: PANEL_PAGES,
            factory: |_| Ok(Arc::new(PageService::<Scope, Error>(Arc::new(Undrawn)))),
        }],
    }
}
macro_rules! panels {
    ($($page:literal, $slot:literal, $kind:literal;)*) => { $(
        panels!($page, "capability", $slot, $kind, Access::Capability(SELDOM));
        panels!($page, "any_of", $slot, $kind, Access::AnyOf(&[SELDOM]));
        panels!($page, "step_up", $slot, $kind, Access::StepUp { operation: "base.privacy.erasure.approve", inner: &Access::Capability(SELDOM) });
        panels!($page, "operator", $slot, $kind, Access::Operator);
        panels!($page, "operator_capability", $slot, $kind, Access::OperatorCapability(SELDOM));
        panels!($page, "owner", $slot, $kind, Access::Owner);
    )* };
    ($page:literal, $name:literal, $slot:literal, $kind:literal, $access:expr) => {
        inventory::submit! {
            Contribution::new(EMBEDS, concat!("extensions/page_load_reference.", $page, ".", $name), Provenance { module: PANELS, source: file!(), line: line!() }, &Embed {
                slot: $slot, context: EmbedContext::Record { kind: $kind }, service: PANEL_PAGES, operation: "panel", access: $access,
            })
        }
    };
}
panels! {
    "company", "company.page_load_reference", "core/company";
    "appearance", "settings.appearance", "settings.appearance";
}

type Failure = Box<dyn std::error::Error>;

fn prove(label: &str, passed: bool) -> Result<(), Failure> {
    if !passed {
        return Err(format!("FAIL: {label}").into());
    }
    println!("PASS: {label}");
    Ok(())
}

/// Every verdict on `scope`, by question. A refusal is a verdict too.
async fn verdicts(db: &Db, scope: &Scope) -> Result<Vec<String>, Failure> {
    let client = &**db.get().await?;
    let mut found = Vec::new();
    for key in bilibi_authz::vocabulary()?.capabilities.keys() {
        let holds = bilibi_authz::holds(client, scope, key).await;
        let decided = bilibi_authz::decide(client, scope, key).await;
        let reach = bilibi_authz::reach_proof(client, scope, key).await;
        found.push(format!("{key}: {holds:?} {decided:?} {reach:?}"));
    }
    for company in [None, Some(1), Some(2)] {
        let held =
            bilibi_authz::effective_capabilities_in_company(client, scope, scope.user(), company)
                .await;
        found.push(format!("holds in {company:?}: {held:?}"));
    }
    // 2 is no desk of anyone here, 100 is another tenant's, 9999 is nobody's.
    for company in [1, 2, 100, 9999] {
        for key in [KEY, bilibi_company::UPDATE] {
            let decided = bilibi_authz::decide_company_proof(client, scope, key, Some(company));
            let decided = decided.await;
            let target = bilibi_company::authorize_work_target(client, scope, company, key).await;
            found.push(format!("{key} in {company}: {decided:?} {target:?}"));
        }
    }
    let companies = bilibi_company::work_companies(client, scope, &[KEY]).await;
    let companies = companies.map(|all| all.iter().map(|one| one.id.get()).collect::<Vec<_>>());
    let restricted = bilibi_authz::fields::restricted(client, scope).await;
    let restricted = restricted.map(|tables| {
        let sorted = |fields: std::collections::HashSet<String>| {
            fields
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
        };
        tables
            .into_iter()
            .map(|(table, fields)| (table, sorted(fields)))
            .collect::<Vec<_>>()
    });
    let own = bilibi_company::tenant_own(client, scope).await?;
    let operating = bilibi_company::operating_companies(client, scope).await?;
    let operating: Vec<_> = operating.iter().map(|one| one.id.get()).collect();
    found.push(format!("works in {companies:?}, withheld {restricted:?}"));
    found.push(format!("own {own:?}, operating {operating:?}"));
    Ok(found)
}

/// A retained desk protects a company record, but a deleted account cannot
/// make a trading partner an operating workplace. Ask both in either order,
/// then add a live desk inside the load and check its transaction and aftermath.
async fn company_answers(db: &mut Db, scope: &Scope) -> Result<(), Failure> {
    db.get().await?.batch_execute(
        "UPDATE users SET deleted_at=now() WHERE tenant_id=1 AND id=7; \
         INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id) \
         SELECT 1,1,2,id FROM company_relationship_roles WHERE tenant_id=1 AND code='customer'",
    ).await?;
    for own_first in [true, false] {
        page_load::during(true, async {
            let client = &**db.get().await?;
            let (own, operated) = if own_first {
                let own = bilibi_company::tenant_own(client, scope).await?;
                (
                    own,
                    bilibi_company::operating_companies(client, scope).await?,
                )
            } else {
                let operated = bilibi_company::operating_companies(client, scope).await?;
                (bilibi_company::tenant_own(client, scope).await?, operated)
            };
            prove(
                "retained and live desks stay distinct",
                own.contains(&2) && !operated.iter().any(|one| one.id.get() == 2),
            )
        })
        .await?;
    }
    page_load::during(true, async {
        let client = &**db.get().await?;
        let before = bilibi_company::operating_companies(client, scope).await?;
        prove(
            "partner is not an operating workplace before a write",
            !before.iter().any(|one| one.id.get() == 2),
        )?;
        let tx = db.get_mut().await?.transaction().await?;
        tx.execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,2,2)",
            &[],
        )
        .await?;
        let during = bilibi_company::operating_companies(&*tx, scope).await?;
        prove(
            "the write sees its newly staffed workplace",
            during.iter().any(|one| one.id.get() == 2),
        )?;
        tx.commit().await?;
        let after = bilibi_company::operating_companies(&**db.get().await?, scope).await?;
        prove(
            "the load forgets its answer after the write",
            after.iter().any(|one| one.id.get() == 2),
        )
    })
    .await?;
    let next = page_load::during(true, async {
        bilibi_company::operating_companies(&**db.get().await?, scope).await
    })
    .await?;
    prove(
        "the next load sees the committed desk",
        next.iter().any(|one| one.id.get() == 2),
    )?;
    db.get().await?.batch_execute(
        "DELETE FROM user_desks WHERE tenant_id=1 AND user_id=2 AND company_id=2; \
         DELETE FROM company_relationships WHERE tenant_id=1 AND source_organisation_id=1 AND target_organisation_id=2; \
         UPDATE users SET deleted_at=NULL WHERE tenant_id=1 AND id=7",
    ).await?;
    Ok(())
}

fn proven(error: Option<Error>) -> Result<bool, Error> {
    match error {
        None => Ok(true),
        Some(Error::Forbidden) => Ok(false),
        Some(error) => Err(error),
    }
}

/// The two pages place each reference panel exactly for who qualifies by the
/// panel's own checks. `placed` gathers both answers for every panel.
async fn placed_panels(
    app: &bilibi_web::App,
    db: &mut Db,
    scopes: &[(&str, Scope)],
    stage: &str,
    placed: &mut BTreeSet<(String, bool)>,
) -> Result<(), Failure> {
    const LOGGED: &str = "SELECT count(*) FROM authz_decision_log";
    // Company 1 is another tenant's to `manager@other`.
    for (account, scope) in scopes.iter().filter(|one| one.0 != "manager@other") {
        let (holds, operator, owner) = {
            let client = &**db.get().await?;
            (
                bilibi_authz::holds(client, scope, SELDOM).await?,
                proven(bilibi_tenancy::prove_operator(client, scope).await.err())?,
                proven(bilibi_tenancy::prove_owner(client, scope).await.err())?,
            )
        };
        for (page, service, operation, id) in [
            ("company", "core/company.pages", "detail", Some("1")),
            ("appearance", "core/user.pages", "appearance", None),
        ] {
            let pages = app.services.get::<PageService<Scope, Error>>(service)?;
            let path: HashMap<String, String> = id
                .map(|id| ("id".to_owned(), id.to_owned()))
                .into_iter()
                .collect();
            let before: i64 = db.get().await?.query_one(LOGGED, &[]).await?.get(0);
            let mut state = pages
                .0
                .mount(PageRequest {
                    operation,
                    scope: Some(scope),
                    path: &path,
                    query: &HashMap::new(),
                    body: &[],
                    framed: false,
                    db: &mut *db,
                })
                .await?
                .ok_or("the page is live")?;
            state
                .update(LiveRequest {
                    scope,
                    credential: "",
                    input: LiveInput::Refresh,
                    db: &mut *db,
                })
                .await?;
            let after: i64 = db.get().await?.query_one(LOGGED, &[]).await?.get(0);
            let shown: BTreeSet<String> = state.panels().into_iter().map(|p| p.embed).collect();
            for (name, qualifies) in [
                ("capability", holds),
                ("any_of", holds),
                ("step_up", holds),
                ("operator", operator),
                ("operator_capability", operator && holds),
                ("owner", owner),
            ] {
                let panel = format!("{PANELS}.{page}.{name}");
                if shown.contains(&panel) != qualifies {
                    return Err(format!(
                        "FAIL: {stage}, {account}: {panel} is {}",
                        if qualifies { "hidden" } else { "shown" }
                    )
                    .into());
                }
                placed.insert((panel, qualifies));
            }
            if page == "appearance" && after != before {
                return Err(format!("FAIL: {stage}, {account}: {page} logged a decision").into());
            }
        }
        println!("PASS: {stage}, {account}: both pages place only the panels they qualify for");
    }
    Ok(())
}

/// What a page may show each account is what every check says on its own.
async fn shown(
    db: &Db,
    scopes: &[(&str, Scope)],
    stage: &str,
    operators: &[&str],
    owners: &[&str],
) -> Result<(), Failure> {
    use bilibi_authz::ProvenViewer;
    let client = &**db.get().await?;
    let mut standings = Vec::new();
    for (account, scope) in scopes {
        let viewer = ProvenViewer::prove(client, scope).await?;
        let operator = proven(bilibi_tenancy::prove_operator(client, scope).await.err())?;
        let owner = proven(bilibi_tenancy::prove_owner(client, scope).await.err())?;
        let (mut seen, mut hidden) = (0, 0);
        for key in bilibi_authz::vocabulary()?.capabilities.keys() {
            let holds = bilibi_authz::holds(client, scope, key).await?;
            if viewer.admits(Access::Capability(key)) != holds
                || viewer.admits(Access::OperatorCapability(key)) != (operator && holds)
            {
                return Err(format!("FAIL: {stage}, {account}: {key} shows wrongly").into());
            }
            *if holds { &mut seen } else { &mut hidden } += 1;
        }
        prove(
            &format!("{stage}, {account}: {seen} capabilities show and {hidden} do not"),
            seen > 0
                && hidden > 0
                && viewer.admits(Access::SignedIn)
                && viewer.admits(Access::Operator) == operator
                && viewer.admits(Access::Owner) == owner,
        )?;
        for kind in ["core/company", "core/person", "core/product"] {
            let panels = bilibi_authz::record_panels(kind, "panel")?;
            let admitted = bilibi_authz::admitted_panels(client, scope, &panels).await?;
            let admitted: Vec<_> = admitted.into_iter().map(|panel| panel.embed).collect();
            let expected: Vec<_> = panels
                .iter()
                .filter(|panel| viewer.admits(panel.access))
                .map(|panel| panel.embed)
                .collect();
            if admitted != expected {
                return Err(format!("FAIL: {stage}, {account}: panels of {kind}").into());
            }
        }
        standings.push((*account, operator, owner));
    }
    let named = |test: fn(&(&str, bool, bool)) -> bool| -> Vec<&str> {
        standings
            .iter()
            .filter(|one| test(one))
            .map(|one| one.0)
            .collect()
    };
    prove(
        &format!("{stage}: operator {operators:?}, owner {owners:?}"),
        named(|one| one.1) == operators && named(|one| one.2) == owners,
    )
}

/// A question every scope answers with its own name.
#[derive(Eq, Hash, PartialEq)]
struct Asker;
impl AccessQuestion for Asker {
    type Answer = String;
}
async fn asker(scope: &Scope, name: &str) -> Result<String, Error> {
    scope.remembered(Asker, async { Ok(name.to_owned()) }).await
}

/// The desk, the view-as and the account, each changed on one browser session
/// and on nothing else.
async fn one_session(app: &bilibi_web::App, db: &mut Db) -> Result<Vec<(String, Scope)>, Failure> {
    // Two accounts alike in all but their number.
    db.get().await?.batch_execute(
        "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
             SELECT n,'staff','account' || n || '@example.test',password_hash,1 FROM user_identities, (VALUES(101),(102)) AS added(n) WHERE id=4; \
         INSERT INTO users(id,tenant_id,identity_id,name) OVERRIDING SYSTEM VALUE VALUES(101,1,101,'First Account'),(102,1,102,'Second Account'); \
         INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,101,1),(1,102,1),(1,4,2) ON CONFLICT DO NOTHING;",
    ).await?;
    let login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let session = bilibi_base::session::session_id(&login.token);
    let mut found = Vec::new();
    let mut fingerprints = BTreeSet::new();
    for (name, user, operator, company) in [
        ("one session, admin at the first desk", ADMIN, None, 1),
        ("one session, admin at the second desk", ADMIN, None, 2),
        ("one session, the viewer", VIEWER, None, 1),
        (
            "one session, admin looking as the viewer",
            VIEWER,
            Some(ADMIN),
            1,
        ),
        ("one session, the first account", 101, None, 1),
        ("one session, the second account", 102, None, 1),
    ] {
        db.get()
            .await?
            .execute(
                "UPDATE sessions SET user_id=$2, impersonator_id=$3, company_id=$4 WHERE id=$1",
                &[&session, &user, &operator, &company],
            )
            .await?;
        let scope = app.security.guard(db, &login.token).await?;
        fingerprints.insert(
            scope
                .browser_session_fingerprint()
                .map(|hash| hash.to_vec()),
        );
        prove(
            &format!("{name}: the scope is that account at that desk"),
            scope.user() == user
                && scope.impersonator().map(|one| one.user()) == operator
                && scope.current_company().map(|id| id.get()) == Some(company),
        )?;
        found.push((name.to_owned(), scope));
    }
    prove(
        "all of them signed in with one browser session",
        fingerprints.len() == 1,
    )?;
    Ok(found)
}

/// Every way one account can ask, and every way one browser session can, in one
/// load: each keeps its own answer.
async fn askers_apart(
    app: &bilibi_web::App,
    db: &mut Db,
    scopes: &[(&str, Scope)],
) -> Result<(), Failure> {
    let mut askers: Vec<(String, Scope)> = scopes
        .iter()
        .map(|(name, scope)| ((*name).to_owned(), scope.clone()))
        .collect();
    askers.extend(one_session(app, db).await?);
    let person = &scopes[0].1;
    for (connection, permission) in [
        (1, AgentPermission::Review),
        (2, AgentPermission::Review),
        (1, AgentPermission::Full),
    ] {
        askers.push((
            format!(
                "admin's AI connection {connection} at {}",
                permission.code()
            ),
            person
                .clone()
                .for_agent(connection, None, "walkthrough".into(), None)
                .with_agent_permission(permission),
        ));
    }
    page_load::redraw(async {
        for (name, scope) in &askers {
            let own = asker(scope, name).await?;
            prove(&format!("{name} gets an answer of its own"), own == *name)?;
        }
        for (name, scope) in &askers {
            let kept = asker(scope, "asked again").await?;
            if kept != *name {
                return Err(format!("FAIL: {name} was given {kept}").into());
            }
        }
        Ok::<_, Failure>(())
    })
    .await
}

struct Proof<'a> {
    /// The page's own unit of work.
    db: Db,
    /// Opens another request's.
    pool: bilibi_database_pool::Pool,
    grants: Arc<Grants>,
    admin: &'a Scope,
    viewer: &'a Scope,
}
impl Proof<'_> {
    /// An administrator changes the viewer's access in a request of their own,
    /// which is a task of its own, as the web host runs it.
    async fn rule(&self, rule: Option<Direct>) -> Result<(), Failure> {
        let mut unit = self.pool.open();
        let (grants, admin) = (self.grants.clone(), self.admin.clone());
        let change = async move {
            grants
                .set_direct(&mut unit, &admin, VIEWER, KEY, rule)
                .await
        };
        Ok(tokio::spawn(change).await??)
    }
    async fn holds(&self) -> Result<bool, Failure> {
        let client = self.db.get().await?;
        Ok(bilibi_authz::holds(&**client, self.viewer, KEY).await?)
    }
    async fn decide(&self, times: usize) -> Result<(), Failure> {
        for _ in 0..times {
            let client = self.db.get().await?;
            bilibi_authz::decide(&**client, self.viewer, KEY).await?;
        }
        Ok(())
    }
    async fn logged(&self, allowed: bool) -> Result<i64, Failure> {
        let client = self.db.get().await?;
        let row = client
            .query_one(
                "SELECT count(*) FROM authz_decision_log WHERE tenant_id=1 AND user_id=$1 AND capability=$2 AND allowed=$3",
                &[&VIEWER, &KEY, &allowed],
            )
            .await?;
        Ok(row.get(0))
    }

    async fn revoked_while_loading(&mut self) -> Result<(), Failure> {
        prove("the viewer holds the capability", self.holds().await?)?;
        page_load::during(true, async {
            prove("a page load asks", self.holds().await?)?;
            self.rule(Some(Direct::Deny)).await?;
            prove(
                "a permission removed while the page loads still answers this load",
                self.holds().await?,
            )
        })
        .await?;
        prove("it is gone outside a load", !self.holds().await?)?;
        let next = page_load::during(true, self.holds()).await?;
        prove("it is gone in the next load", !next)?;
        self.rule(None).await?;
        let next = page_load::during(true, self.holds()).await?;
        prove("given back, it answers the next load", next)
    }

    async fn write_asks_again(&mut self, boundary: &MutationBoundary) -> Result<(), Failure> {
        page_load::during(true, async {
            prove("a page load asks before a write", self.holds().await?)?;
            self.rule(Some(Direct::Deny)).await?;
            let context = self.viewer.mutation_context("walkthrough.page-load");
            let client = self.db.get_mut().await?;
            let tx = boundary.begin(client, context).await?;
            let refused = bilibi_authz::authorize_key(tx.sql(), self.viewer, KEY).await;
            prove(
                "a write in the same load asks again in its transaction and is refused",
                matches!(refused, Err(Error::Forbidden)),
            )?;
            tx.rollback().await?;
            prove(
                "after the write the load asks again too",
                !self.holds().await?,
            )
        })
        .await?;
        self.rule(None).await?;

        page_load::during(true, async {
            prove("a page load asks before a plain write", self.holds().await?)?;
            self.rule(Some(Direct::Deny)).await?;
            let tx = self.db.get_mut().await?.transaction().await?;
            let holds = bilibi_authz::holds(&*tx, self.viewer, KEY).await?;
            tx.rollback().await?;
            prove("a transaction that may write asks again", !holds)
        })
        .await?;
        self.rule(None).await?;
        Ok(())
    }

    /// A live save: drawn, written outside any load, drawn again.
    async fn redraw_asks_again(&mut self) -> Result<(), Failure> {
        prove(
            "the drawing before a save asks",
            page_load::redraw(self.holds()).await?,
        )?;
        self.rule(Some(Direct::Deny)).await?;
        prove("the save asks again", !self.holds().await?)?;
        prove(
            "the drawing after it asks again",
            !page_load::redraw(self.holds()).await?,
        )?;
        self.rule(None).await?;
        page_load::during(true, async {
            prove("a load asks", self.holds().await?)?;
            self.rule(Some(Direct::Deny)).await?;
            prove(
                "a drawing inside a load is part of it",
                page_load::redraw(self.holds()).await?,
            )?;
            self.db.get_mut().await?;
            prove(
                "and forgets with it after a write",
                !page_load::redraw(self.holds()).await?,
            )
        })
        .await?;
        self.rule(None).await
    }

    async fn logs(&mut self, boundary: &MutationBoundary) -> Result<(), Failure> {
        let before = self.logged(true).await?;
        self.decide(3).await?;
        prove(
            "outside a load every decision is logged",
            self.logged(true).await? == before + 3,
        )?;

        let before = self.logged(true).await?;
        page_load::during(true, self.decide(3)).await?;
        prove(
            "a load logs one decision once",
            self.logged(true).await? == before + 1,
        )?;
        page_load::during(true, self.decide(3)).await?;
        prove(
            "the next load logs it again",
            self.logged(true).await? == before + 2,
        )?;

        let before = self.logged(true).await?;
        page_load::during(true, async {
            self.decide(1).await?;
            let context = self.viewer.mutation_context("walkthrough.page-load");
            let client = self.db.get_mut().await?;
            let tx = boundary.begin(client, context).await?;
            bilibi_authz::authorize_key(tx.sql(), self.viewer, KEY).await?;
            bilibi_authz::authorize_key(tx.sql(), self.viewer, KEY).await?;
            tx.commit().await?;
            Ok::<_, Failure>(())
        })
        .await?;
        prove(
            "a write in a load logs each of its checks",
            self.logged(true).await? == before + 3,
        )?;

        let before = self.logged(true).await?;
        page_load::during(true, async {
            let tx = self.db.get_mut_to_read().await?.transaction().await?;
            bilibi_authz::decide(&*tx, self.viewer, KEY).await?;
            tx.rollback().await?;
            self.decide(2).await
        })
        .await?;
        prove(
            "a decision whose log row was rolled back is logged again",
            self.logged(true).await? == before + 1,
        )
    }
    async fn denials(&mut self, boundary: &MutationBoundary) -> Result<(), Failure> {
        self.rule(Some(Direct::Deny)).await?;
        let before = self.logged(false).await?;
        self.decide(3).await?;
        prove(
            "outside a load every denial is logged",
            self.logged(false).await? == before + 3,
        )?;

        let before = self.logged(false).await?;
        page_load::during(true, self.decide(3)).await?;
        prove(
            "a load logs one denial once",
            self.logged(false).await? == before + 1,
        )?;
        page_load::during(true, self.decide(3)).await?;
        prove(
            "the next load logs the denial again",
            self.logged(false).await? == before + 2,
        )?;

        let before = self.logged(false).await?;
        page_load::during(true, async {
            self.decide(1).await?;
            let context = self.viewer.mutation_context("walkthrough.page-load");
            let client = self.db.get_mut().await?;
            let tx = boundary.begin(client, context).await?;
            for _ in 0..2 {
                let refused = bilibi_authz::authorize_key(tx.sql(), self.viewer, KEY).await;
                prove(
                    "a write in a load is refused",
                    matches!(refused, Err(Error::Forbidden)),
                )?;
            }
            tx.commit().await?;
            Ok::<_, Failure>(())
        })
        .await?;
        prove(
            "a write in a load logs each of its denials",
            self.logged(false).await? == before + 3,
        )?;
        self.rule(None).await
    }
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_PAGE_LOAD_ANSWERS").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_PAGE_LOAD_ANSWERS=disposable on a freshly migrated disposable DB".into(),
        );
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db).await?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "development").await?;
    // The viewer, the clerk and the administrator each have a desk in company 1.
    db.get().await?.batch_execute(
        "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human'),(10,1,'sam_staff','Sam Staff','human'),(11,1,'lee_viewer','Lee Viewer','human') ON CONFLICT DO NOTHING; \
         UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; UPDATE users SET person_id=10 WHERE tenant_id=1 AND id=3; UPDATE users SET person_id=11 WHERE tenant_id=1 AND id=2; \
         INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,4,1),(1,3,1),(1,2,1) ON CONFLICT DO NOTHING; \
         SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons));",
    ).await?;
    let app = bilibi_web::App::new(&pool, "http://127.0.0.1:43237")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    grants.reconcile(&mut db).await?;
    // Every way to hold a key: the clerk has a role through a group, one key of
    // it denied and another allowed directly at a narrower reach; the manager
    // has a role bound to company 1 and another bound to a second company.
    db.get().await?.batch_execute(
        "INSERT INTO authz_groups(tenant_id,source,group_id,label,company_id) VALUES(1,'walkthrough',1,'Night shift',NULL); \
         INSERT INTO authz_group_roles(tenant_id,source,group_id,role_id) SELECT 1,'walkthrough',1,id FROM roles WHERE tenant_id=1 AND code='hr'; \
         INSERT INTO authz_group_members(tenant_id,source,group_id,user_id) VALUES(1,'walkthrough',1,3); \
         INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) \
             SELECT 1,3,k.capability,k.nth>1,CASE k.nth WHEN 2 THEN 'own' WHEN 3 THEN 'team' ELSE 'all' END \
             FROM (SELECT c.capability,row_number() OVER (ORDER BY c.capability) AS nth FROM role_capabilities c JOIN roles r ON r.id=c.role_id AND r.tenant_id=c.tenant_id WHERE r.tenant_id=1 AND r.code='hr') k WHERE k.nth<=3 \
             ON CONFLICT DO NOTHING; \
         INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) SELECT 1,1,id,CASE code WHEN 'sales' THEN 1 ELSE 2 END FROM roles WHERE tenant_id=1 AND code IN ('sales','user_viewer');",
    ).await?;

    let mut scopes = Vec::new();
    for account in ["admin", "manager", "viewer", "staff", "manager@other"] {
        let email = match account.split_once('@') {
            Some((name, site)) => format!("{name}@{site}.example.test"),
            None => format!("{account}@example.test"),
        };
        let login = app
            .user
            .login(&mut db, &email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        scopes.push((account, app.security.guard(&db, &login.token).await?));
    }
    // The administrator again, in another browser, looking as the viewer.
    let login = app
        .user
        .login(
            &mut db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let browser = app.security.guard(&db, &login.token).await?;
    let request = bilibi_base::audit::RequestInfo::default();
    app.user
        .impersonate(&mut db, &login.token, &browser.csrf, VIEWER, &request)
        .await
        .map_err(|refusal| format!("impersonate: {refusal:?}"))?;
    let viewed = app.security.guard(&db, &login.token).await?;
    prove("the scope is impersonated", viewed.impersonator().is_some())?;
    scopes.push(("admin as viewer", viewed));

    let mut asked = Vec::new();
    for (_, scope) in &scopes {
        asked.push(verdicts(&db, scope).await?);
    }
    prove(
        "the accounts' verdicts differ, so a mixed-up answer would show",
        asked[0] != asked[1] && asked[1] != asked[2] && asked[2] != asked[4],
    )?;
    // Everyone in one load, twice: each answer is asked for, then remembered.
    page_load::during(true, async {
        for round in ["asked", "remembered"] {
            for ((account, scope), expected) in scopes.iter().zip(&asked) {
                let found = verdicts(&db, scope).await?;
                for (found, expected) in found.iter().zip(expected) {
                    if found != expected {
                        return Err(
                            format!("FAIL: {account}, {round}: {found}, not {expected}").into()
                        );
                    }
                }
                prove(
                    &format!("{account}: {} verdicts match, {round}", expected.len()),
                    found.len() == expected.len(),
                )?;
            }
        }
        Ok::<_, Failure>(())
    })
    .await?;

    let operators = ["admin", "manager", "viewer", "staff", "admin as viewer"];
    let mut placed = BTreeSet::new();
    shown(&db, &scopes, "operator tenant", &operators, &[]).await?;
    placed_panels(&app, &mut db, &scopes, "operator tenant", &mut placed).await?;
    db.get().await?.batch_execute(
        "INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id) VALUES(1,'Tenant','Company','COMPANY','admin@example.test',1,4,1);",
    ).await?;
    shown(&db, &scopes, "with an owner", &operators, &["admin"]).await?;
    placed_panels(&app, &mut db, &scopes, "with an owner", &mut placed).await?;
    db.get()
        .await?
        .batch_execute("DELETE FROM platform_operator;")
        .await?;
    shown(&db, &scopes, "customer tenant", &[], &[]).await?;
    placed_panels(&app, &mut db, &scopes, "customer tenant", &mut placed).await?;
    prove(
        "each of the 12 panels was shown to one reader and hidden from another",
        placed.len() == 24,
    )?;
    db.get()
        .await?
        .batch_execute(
            "DELETE FROM user_bootstrap; INSERT INTO platform_operator(tenant_id) VALUES(1);",
        )
        .await?;

    company_answers(&mut db, &scopes[1].1).await?;
    askers_apart(&app, &mut db, &scopes).await?;
    let mut proof = Proof {
        db,
        pool: pool.clone(),
        grants: grants.clone(),
        admin: &scopes[0].1,
        viewer: &scopes[2].1,
    };
    proof.revoked_while_loading().await?;
    proof.write_asks_again(&boundary).await?;
    proof.redraw_asks_again().await?;
    proof.logs(&boundary).await?;
    proof.denials(&boundary).await?;
    println!("page load answers: all checks hold");
    Ok(())
}
