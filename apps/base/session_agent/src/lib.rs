//! Operation contracts and page/widget wiring for `base/session`.
//! `base/session` sits below `base/agent_api`, so this module sits above both
//! and connects `/system/sessions`, `/settings/sessions`, and
//! `session.dashboard-stats` to `PageContracts`.
mod reads;
mod schemas;
mod writes;

use bilibi_agent_api::{
    page::{Call, PageContracts},
    Channels, Definitions, Guide, Handler, Operation, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Db, Error};
use bilibi_datetime::DisplayPolicy;
use bilibi_locale::Locales;
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Embed, EmbedContext, Method, PageWrites, Pending, Route, EMBEDS,
        PAGE_WRITES, ROUTES,
    },
    Contribution, Layer, Module, Provenance, RegistryError, Service,
};
use bilibi_principal_directory::PrincipalDirectory;
use bilibi_session::{
    SessionPages, SessionWrite, SessionWriter, Sessions, EMBED, LIST, MANAGE, OWN_PATH,
    OWN_SIGN_OUT, OWN_SIGN_OUT_OTHERS, PATH, SERVICE as SESSIONS_SERVICE, TERMINATE,
};
use bilibi_tenancy::Scope;
use bilibi_ui::page::PageService;
use serde_json::Value;
use std::sync::{Arc, OnceLock};

pub(crate) const ID: &str = "base/session_agent";
const PAGES: &str = "base/session_agent.pages";

pub const SESSION_LIST: &str = "base.session_agent.session.list";
pub const OWN_LIST: &str = "base.session_agent.own.list";

pub(crate) struct Bound {
    pub sessions: Arc<Sessions>,
    pub directory: Arc<PrincipalDirectory>,
}
static BOUND: OnceLock<Bound> = OnceLock::new();

pub(crate) fn bound() -> bilibi_agent_api::Result<&'static Bound> {
    BOUND.get().ok_or(Error::Internal.into())
}

macro_rules! provenance {
    () => {
        Provenance {
            module: ID,
            source: file!(),
            line: line!(),
        }
    };
}

struct PageWriter(Arc<PageContracts>);
impl SessionWriter for PageWriter {
    fn submit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        credential: &'a str,
        event: &'a str,
        contract: &'static str,
        input: Value,
    ) -> SessionWrite<'a> {
        Box::pin(async move {
            let call = Call {
                scope,
                credential,
                service: PAGES,
                event,
                contract,
            };
            self.0
                .submit(db, &call, input)
                .await
                .map(|envelope| envelope.get("result").cloned().unwrap_or(envelope))
                .map_err(writes::map_page_error)
        })
    }
}

inventory::submit! { Contribution::new(DEFINITIONS, ID, provenance!(), &Definitions {
    operations: &[
        Operation {
            key: SESSION_LIST,
            title: "List active sessions",
            summary: "List active platform sessions with user labels (cross-tenant masked), device, IP address, place, and idle seconds.",
            keywords: &["sessions", "list", "operator", "sign-ins", "security"],
            capability: LIST,
            input: schemas::session_list_schema,
            output: schemas::session_list_output,
            handler: Handler::Read(&reads::Read::SessionList),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: TERMINATE,
            title: "Terminate an active session",
            summary: "End one active session listed by base.session_agent.session.list, signing that device out at once.",
            keywords: &["session", "terminate", "sign out", "security", "operator"],
            capability: MANAGE,
            input: schemas::session_key_schema,
            output: schemas::session_terminate_output,
            handler: Handler::SafeWrite(&writes::Write::Terminate),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: OWN_LIST,
            title: "List my active sessions",
            summary: "List the signed-in user's own active staff sessions with device, IP address, place, and activity times.",
            keywords: &["my sessions", "own sessions", "devices", "sign-ins"],
            capability: SIGNED_IN,
            input: schemas::own_list_schema,
            output: schemas::own_list_output,
            handler: Handler::Read(&reads::Read::OwnList),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: OWN_SIGN_OUT,
            title: "Sign out one of my sessions",
            summary: "Sign out one active session owned by the signed-in user by its session_key from base.session_agent.own.list.",
            keywords: &["sign out", "own session", "device", "revoke"],
            capability: SIGNED_IN,
            input: schemas::session_key_schema,
            output: schemas::own_sign_out_output,
            handler: Handler::SafeWrite(&writes::Write::OwnSignOut),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: OWN_SIGN_OUT_OTHERS,
            title: "Sign out my other sessions",
            summary: "Sign out every other active session owned by the signed-in user, keeping the caller's browser session (including an AI connection's holder session).",
            keywords: &["sign out everywhere", "other sessions", "devices", "revoke"],
            capability: SIGNED_IN,
            input: schemas::empty_schema,
            output: schemas::own_sign_out_others_output,
            handler: Handler::SafeWrite(&writes::Write::OwnSignOutOthers),
            channels: Channels::Every,
            step_up: &[],
        },
    ],
    guides: &[
        Guide {
            key: "base.session_agent.sessions",
            title: "Managing active sessions (operator)",
            summary: "List and terminate active platform sessions as a Core Operator.",
            keywords: &["sessions", "terminate", "sign out", "devices", "operator"],
            capability: LIST,
            body: "Operators with admin.system.session.list / .manage use base.session_agent.session.list and .terminate (keyed by 24-character session_key, never cookies or session tokens). Non-operators and signed-in staff users inspect and end their own browser sessions with base.session_agent.own.list, .own.sign_out, and .own.sign_out_others.",
        },
    ],
}) }

inventory::submit! { Contribution::new(ROUTES, "session.index", provenance!(), &Route {
    company_scope: CompanyScope::Tenant,
    method: Method::Get,
    path: PATH,
    service: PAGES,
    operation: "index",
    access: Access::OperatorCapability(LIST),
    framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "session.own", provenance!(), &Route {
    company_scope: CompanyScope::Tenant,
    method: Method::Get,
    path: OWN_PATH,
    service: PAGES,
    operation: "own",
    access: Access::SignedIn,
    framed: true,
}) }
inventory::submit! { Contribution::new(EMBEDS, EMBED, provenance!(), &Embed {
    slot: "dashboard.sessions",
    context: EmbedContext::Dashboard,
    service: PAGES,
    operation: "dashboard-stats",
    access: Access::SignedIn,
}) }

inventory::submit! { Contribution::new(PAGE_WRITES, PAGES, provenance!(), &PageWrites {
    service: PAGES,
    contracts: &[
        ("terminate", TERMINATE),
        ("sign_out", OWN_SIGN_OUT),
        ("sign_out_others", OWN_SIGN_OUT_OTHERS),
    ],
    pending: Pending::None,
}) }

inventory::submit! {
    Module {
        id: ID,
        layer: Layer::Base,
        dependencies: &[
            "base/agent_api",
            "base/authz",
            "base/database",
            "base/datetime",
            "base/locale",
            "base/module_registry",
            "base/principal_directory",
            "base/session",
            "base/tenancy",
            "base/ui",
        ],
        migrations: &[],
        services: &[Service {
            id: PAGES,
            factory: |services| {
                Ok(Arc::new(PageService::<Scope, Error>(Arc::new(
                    SessionPages::new(
                        services.get(SESSIONS_SERVICE)?,
                        services.get("base/principal_directory.directory")?,
                        services.get::<DisplayPolicy>("base/datetime.display")?,
                        services.get::<Locales>("base/locale.locales")?,
                        Arc::new(PageWriter(services.get(bilibi_agent_api::page::SERVICE)?)),
                    ),
                ))))
            },
        }],
    }
}

inventory::submit! { bilibi_module_registry::Ready {
    module: ID,
    check: |services| BOUND
        .set(Bound {
            sessions: services.get(SESSIONS_SERVICE)?,
            directory: services.get("base/principal_directory.directory")?,
        })
        .map_err(|_| RegistryError::Service("duplicate session agent binding".into())),
} }
