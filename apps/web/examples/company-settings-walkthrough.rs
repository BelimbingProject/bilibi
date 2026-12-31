//! Real delegated company-setting walkthrough on a disposable migrated database.
//!
//! Proves that:
//! (a) a customer-tenant company administrator without `base.settings.global.manage`
//!     or `base.settings.company.manage` who holds a module's declared
//!     `manage_capability` and a desk in Company 100 CAN view and update that
//!     module's company-scoped plain setting and encrypted secret on
//!     `/system/settings` and via `base.settings_editor.company.{list,set,restore}`
//!     (masked on read, write-only on save, `[REDACTED]` in `base_audit_mutations`),
//! (b) the same user is REFUSED on global settings, tenant settings,
//!     non-delegated company settings, other modules' delegated settings,
//!     withheld `editor.capability` fields, sibling companies without a
//!     desk/grant, cross-tenant companies, forged secret reveals, and writes
//!     into archived companies,
//! (c) desk or capability revocation immediately blocks further reads and writes,
//! (d) platform operators with `base.settings.global.manage` keep full access.
use bilibi_agent::{AgentAccess, Decision, CLIENT_ID};
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry, Reviews,
};
use bilibi_authz::{
    companies_holding_any, grants::Grants, CapabilityDefinition, RoleDefinition, Vocabulary,
    VocabularyContribution, VOCABULARY,
};
use bilibi_base::{
    party_ids::OrganisationId,
    settings::{Definition, Editor, ScopeKind, Setting, Target, ValueType, DEFINITIONS},
    settings_editor::{
        has_delegated_company, validate_image_delegation, ChoiceControl, ChoiceFuture,
        ChoiceSetting, ChoiceSource, ImageSetting, CHOICE_SETTINGS, IMAGE_SETTINGS,
    },
};
use bilibi_database::Error;
use bilibi_module_registry::{
    contributions::Catalog, Consumer, Contribution, Layer, Module, Provenance,
};
use bilibi_tenancy::{ProofFuture, ReadClient, Scope};
use bilibi_ui::{
    page::{LiveInput, LiveRequest, PageRequest, PageService},
    SECRET_MASK,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::Write,
    process::{Command, Stdio},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_postgres::Transaction;

#[path = "support/agent_authority.rs"]
mod agent_authority;
use agent_authority::AgentAuthority;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const ALPHA_MODULE: &str = "extensions/company_settings_alpha";
const BETA_MODULE: &str = "extensions/company_settings_beta";

const ALPHA_MANAGE: &str = "alpha.invoicing.settings.manage";
const ALPHA_EXTRA: &str = "alpha.invoicing.extra.manage";
const BETA_MANAGE: &str = "beta.fulfilment.settings.manage";
const GAMMA_MANAGE: &str = "beta.branch.settings.manage";

const ALPHA_ENDPOINT: &str = "walkthrough.alpha.endpoint";
const ALPHA_SECRET: &str = "walkthrough.alpha.client_secret";
const ALPHA_RESTRICTED: &str = "walkthrough.alpha.extra_limit";
const BETA_SETTING: &str = "walkthrough.beta.warehouse_code";
const GAMMA_SETTING: &str = "walkthrough.beta.branch_code";
const OPERATOR_COMPANY_ONLY: &str = "walkthrough.operator_only.company_flag";
const GLOBAL_SETTING: &str = "walkthrough.operator_only.global_banner";
const CODES_SETTING: &str = "walkthrough.operator_only.codes";
const UNLOADED_SETTING: &str = "walkthrough.operator_only.unloaded_codes";

const SUBMITTED_SECRET: &str = "delegated-company-secret-must-never-leak";

macro_rules! alpha_prov {
    () => {
        Provenance {
            module: ALPHA_MODULE,
            source: file!(),
            line: line!(),
        }
    };
}
macro_rules! beta_prov {
    () => {
        Provenance {
            module: BETA_MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! {
    Module {
        id: ALPHA_MODULE,
        layer: Layer::Extensions,
        dependencies: &["base/authz", "base/settings", "base/settings_editor"],
        migrations: &[],
        services: &[],
    }
}
inventory::submit! {
    Module {
        id: BETA_MODULE,
        layer: Layer::Extensions,
        dependencies: &["base/authz", "base/settings", "base/settings_editor"],
        migrations: &[],
        services: &[],
    }
}

inventory::submit! { Contribution::new(VOCABULARY, "company_settings_alpha.vocab", alpha_prov!(), &VocabularyContribution {
    domains: &["alpha"],
    verbs: &["manage"],
    capabilities: &[
        CapabilityDefinition::company(ALPHA_MANAGE),
        CapabilityDefinition::tenant(ALPHA_EXTRA),
    ],
    roles: &[RoleDefinition {
        code: "tenant_owner",
        name: "Tenant Owner",
        description: "Extension of Tenant Owner for walkthrough",
        grant_all: false,
        capabilities: &[ALPHA_MANAGE, ALPHA_EXTRA],
    }],
    system_principals: &[],
}) }

inventory::submit! { Contribution::new(VOCABULARY, "company_settings_beta.vocab", beta_prov!(), &VocabularyContribution {
    domains: &["beta"],
    verbs: &["manage"],
    capabilities: &[
        CapabilityDefinition::tenant(BETA_MANAGE),
        CapabilityDefinition::company(GAMMA_MANAGE),
    ],
    roles: &[],
    system_principals: &[],
}) }

inventory::submit! { Contribution::new(DEFINITIONS, ALPHA_ENDPOINT, alpha_prov!(), &Definition {
    value_type: ValueType::String,
    scopes: &[ScopeKind::Global, ScopeKind::Tenant, ScopeKind::Company],
    default: || json!("https://sandbox-einvoice.example.invalid"),
    nullable: false,
    encrypted: false,
    minimum: None,
    maximum: None,
    validator: None,
    editor: Some(Editor {
        group: "E-Invoicing",
        label: "Alpha gateway endpoint",
        help: "Submission endpoint for this company.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
}.manage_capability(ALPHA_MANAGE)) }

inventory::submit! { Contribution::new(DEFINITIONS, ALPHA_SECRET, alpha_prov!(), &Definition {
    value_type: ValueType::String,
    scopes: &[ScopeKind::Company],
    default: || Value::Null,
    nullable: true,
    encrypted: true,
    minimum: None,
    maximum: None,
    validator: None,
    editor: Some(Editor {
        group: "E-Invoicing",
        label: "Alpha client secret",
        help: "Write-only client credential for this company.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
}.manage_capability(ALPHA_MANAGE)) }

inventory::submit! { Contribution::new(DEFINITIONS, ALPHA_RESTRICTED, alpha_prov!(), &Definition {
    value_type: ValueType::Integer,
    scopes: &[ScopeKind::Company],
    default: || json!(25),
    nullable: false,
    encrypted: false,
    minimum: Some(1.0),
    maximum: Some(500.0),
    validator: None,
    editor: Some(Editor {
        group: "E-Invoicing",
        label: "Alpha extra batch limit",
        help: "Requires both the module manage capability and an extra field capability.",
        capability: Some(ALPHA_EXTRA),
        reveal_duration_ms: 5_000,
    }),
}.manage_capability(ALPHA_MANAGE)) }

inventory::submit! { Contribution::new(DEFINITIONS, BETA_SETTING, beta_prov!(), &Definition {
    value_type: ValueType::String,
    scopes: &[ScopeKind::Company],
    default: || json!("WH-DEFAULT"),
    nullable: false,
    encrypted: false,
    minimum: None,
    maximum: None,
    validator: None,
    editor: Some(Editor {
        group: "Fulfilment",
        label: "Beta warehouse code",
        help: "Belongs to another module.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
}.manage_capability(BETA_MANAGE)) }

inventory::submit! { Contribution::new(DEFINITIONS, GAMMA_SETTING, beta_prov!(), &Definition {
    value_type: ValueType::String,
    scopes: &[ScopeKind::Company],
    default: || json!("BR-DEFAULT"),
    nullable: false,
    encrypted: false,
    minimum: None,
    maximum: None,
    validator: None,
    editor: Some(Editor {
        group: "Fulfilment",
        label: "Beta branch code",
        help: "Company-scoped delegated setting in another module.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
}.manage_capability(GAMMA_MANAGE)) }

inventory::submit! { Contribution::new(DEFINITIONS, OPERATOR_COMPANY_ONLY, alpha_prov!(), &Setting::Definition(Definition {
    value_type: ValueType::String,
    scopes: &[ScopeKind::Company],
    default: || json!("operator-default"),
    nullable: false,
    encrypted: false,
    minimum: None,
    maximum: None,
    validator: None,
    editor: Some(Editor {
        group: "Platform",
        label: "Operator-only company flag",
        help: "Omits manage_capability, so it defaults to operator-only.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }

inventory::submit! { Contribution::new(DEFINITIONS, GLOBAL_SETTING, alpha_prov!(), &Setting::Definition(Definition {
    value_type: ValueType::String,
    scopes: &[ScopeKind::Global],
    default: || json!("global-default"),
    nullable: false,
    encrypted: false,
    minimum: None,
    maximum: None,
    validator: None,
    editor: Some(Editor {
        group: "Platform",
        label: "Global banner text",
        help: "Installation-wide operator setting.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }

/// A list kept as text, offered as choices and stored in the same form.
macro_rules! codes_setting {
    ($key:expr, $label:expr) => {
        inventory::submit! { Contribution::new(DEFINITIONS, $key, alpha_prov!(), &Setting::Definition(Definition {
            value_type: ValueType::String,
            scopes: &[ScopeKind::Company],
            default: || json!(""),
            nullable: false,
            encrypted: false,
            minimum: None,
            maximum: None,
            validator: None,
            editor: Some(Editor {
                group: "Platform",
                label: $label,
                help: "Codes kept as comma-separated text.",
                capability: None,
                reveal_duration_ms: 5_000,
            }),
        })) }
    };
}
codes_setting!(CODES_SETTING, "Walkthrough codes");
codes_setting!(UNLOADED_SETTING, "Walkthrough unloaded codes");

fn nothing_loaded<'a>(_: &'a dyn ReadClient, _: &'a Scope, _: Target) -> ChoiceFuture<'a> {
    Box::pin(async { Ok(Vec::new()) })
}

inventory::submit! { Contribution::new(CHOICE_SETTINGS, CODES_SETTING, alpha_prov!(), &ChoiceSetting {
    control: ChoiceControl::TextList {
        choices: ChoiceSource::Fixed(&[("First code", "AA"), ("Second code", "BB"), ("Third code", "CC")]),
        separators: &[','],
    },
}) }
inventory::submit! { Contribution::new(CHOICE_SETTINGS, UNLOADED_SETTING, alpha_prov!(), &ChoiceSetting {
    control: ChoiceControl::TextList {
        choices: ChoiceSource::Owner(nothing_loaded),
        separators: &[','],
    },
}) }

struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: &'a str,
}
impl PlanAuthority for Browser<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self.app.security.sessions.hold(tx, self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

fn company_set(company_id: Option<i64>, key: &str, value: &str) -> PlannedOperation {
    let mut input = json!({"key": key, "value": value});
    if let Some(id) = company_id {
        input["company_id"] = json!(id);
    }
    PlannedOperation {
        key: "base.settings_editor.company.set".into(),
        input,
    }
}

fn company_restore(company_id: Option<i64>, key: &str) -> PlannedOperation {
    let mut input = json!({"key": key});
    if let Some(id) = company_id {
        input["company_id"] = json!(id);
    }
    PlannedOperation {
        key: "base.settings_editor.company.restore".into(),
        input,
    }
}

async fn http_get(
    addr: &str,
    path: &str,
    cookie_token: &str,
) -> Result<(u16, String), Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect(addr).await?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nCookie: {}={cookie_token}\r\nConnection: close\r\n\r\n",
        bilibi_web::STAFF_COOKIE
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or("missing HTTP status")?
        .parse()?;
    Ok((status, body.to_owned()))
}

/// Synthetic contributions used by the boot-validation walkthrough cases.
static DELEGATED_IMAGE: Contribution = Contribution::new(
    IMAGE_SETTINGS,
    ALPHA_ENDPOINT,
    Provenance {
        module: ALPHA_MODULE,
        source: file!(),
        line: line!(),
    },
    &ImageSetting {
        directory: "alpha",
        max_bytes: 1024 * 1024,
    },
);

static STAFF_MANAGES_SETTINGS: Contribution = Contribution::new(
    VOCABULARY,
    "company_settings_alpha.bad_staff",
    Provenance {
        module: ALPHA_MODULE,
        source: file!(),
        line: line!(),
    },
    &VocabularyContribution {
        domains: &[],
        verbs: &[],
        capabilities: &[],
        roles: &[RoleDefinition::staff(&[ALPHA_MANAGE])],
        system_principals: &[],
    },
);

fn catalog_with(extra: &'static Contribution) -> bilibi_module_registry::Result<Catalog> {
    let modules = bilibi_web::modules()
        .map_err(|error| bilibi_module_registry::RegistryError::Contribution(error.to_string()))?;
    let consumers = inventory::iter::<Consumer>.into_iter().collect();
    let mut contributions: Vec<&Contribution> =
        inventory::iter::<Contribution>.into_iter().collect();
    contributions.push(extra);
    Catalog::build(&modules, consumers, contributions)
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut msg = data.to_vec();
    let bit_len = (msg.len() as u64) * 8;
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let mut h = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdcu32),
                _ => (b ^ c ^ d, 0xca62c1d6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn totp(key: &str, offset: i64) -> String {
    let mut bits = 0u32;
    let mut count = 0;
    let mut decoded = Vec::new();
    for c in key.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let n = match c {
            b'A'..=b'Z' => c - b'A',
            b'2'..=b'7' => c - b'2' + 26,
            _ => panic!("invalid base32"),
        };
        bits = (bits << 5) | u32::from(n);
        count += 5;
        if count >= 8 {
            count -= 8;
            decoded.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    let mut inner = vec![0x36; 64];
    let mut outer = vec![0x5c; 64];
    for (i, byte) in decoded.iter().enumerate() {
        inner[i] ^= byte;
        outer[i] ^= byte;
    }
    let step = (jiff::Timestamp::now().as_second() / 30 + offset) as u64;
    inner.extend_from_slice(&step.to_be_bytes());
    outer.extend_from_slice(&sha1(&inner));
    let digest = sha1(&outer);
    let i = usize::from(digest[19] & 15);
    let n = u32::from_be_bytes(digest[i..i + 4].try_into().unwrap()) & 0x7fffffff;
    format!("{:06}", n % 1_000_000)
}

fn ensure(condition: bool, message: &str) -> Result<(), Box<dyn std::error::Error>> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_COMPANY_SETTINGS_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_COMPANY_SETTINGS_DEMO=disposable and DATABASE_URL to a disposable migrated database".into());
    }
    let db_url = std::env::var("DATABASE_URL")?;
    let pool = bilibi_database_pool::pool(&db_url)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?.to_string();
    let origin = format!("http://{addr}");
    let app = bilibi_web::App::new(&pool, &origin)?;
    let router_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(router_app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let reviews = app.services.get::<Reviews>("base/agent_api.reviews")?;
    let step_up = app
        .services
        .get::<bilibi_step_up::StepUp>(bilibi_step_up::SERVICE)?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let pages = app
        .services
        .get::<PageService<Scope, Error>>("base/settings_editor.pages")?;
    grants.reconcile(db).await?;

    // Arrange customer Tenant 2:
    // - Company 100: active ("Private other-tenant company"), desk + company-scoped ALPHA_MANAGE grant
    // - Company 101: active sibling ("Sibling Branch"), NO desk and NO company-scoped grant
    // - Company 102: archived ("Archived Branch"), desk + company-scoped ALPHA_MANAGE grant
    let alpha_role_id: i64 = {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO companies(id,tenant_id,name,code,status,email,phone,tax_id,revenue) VALUES \
                 (101,2,'Sibling Branch','sibling_branch','active','sibling@example.test','+60 12 000 101','SIB-101',1000), \
                 (102,2,'Archived Branch','archived_branch','archived','archived@example.test','+60 12 000 102','ARC-102',1000) \
                 ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO persons(id,tenant_id,code,name,kind,email) VALUES(50,2,'other_manager','Other Manager','human','manager@other.example.test') ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO person_affiliations(id,tenant_id,person_id,organisation_id,title,work_email) VALUES(50,2,50,100,'Finance Admin','manager@other.example.test') ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        client
            .execute(
                "UPDATE users SET person_id=50 WHERE tenant_id=2 AND id=5",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,5,100),(2,5,102) ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        let role_id: i64 = client
            .query_one(
                "INSERT INTO roles(tenant_id,name,grant_all) VALUES(2,'Alpha E-Invoice Admin',false) RETURNING id",
                &[],
            )
            .await?
            .get(0);
        client
            .execute(
                "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(2,$1,$2)",
                &[&role_id, &ALPHA_MANAGE],
            )
            .await?;
        client
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) VALUES(2,5,$1,100),(2,5,$1,102)",
                &[&role_id],
            )
            .await?;
        role_id
    };

    let delegated_login = app
        .user
        .login(
            db,
            "manager@other.example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer_login = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let operator_login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;

    let delegated = app.security.guard(db, &delegated_login.token).await?;
    let operator = app.security.guard(db, &operator_login.token).await?;
    ensure(
        delegated.current_company() == Some(OrganisationId::new(100)?),
        "delegated company admin should have Company 100 as current workplace",
    )?;
    let delegated_browser = Browser {
        app: &app,
        token: &delegated_login.token,
    };

    // 1. Unauthorized user without GLOBAL_MANAGE or delegated capability gets 403.
    let (viewer_status, _) = http_get(&addr, "/system/settings", &viewer_login.token).await?;
    ensure(
        viewer_status == 403,
        "viewer without GLOBAL_MANAGE or delegated capability must receive HTTP 403",
    )?;
    println!("ok  viewer without delegated capability is refused /system/settings (HTTP 403)");

    // 2. Platform operator keeps full access across Global and Company scopes.
    let (op_status, op_html) = http_get(
        &addr,
        "/system/settings?search=Global%20banner%20text",
        &operator_login.token,
    )
    .await?;
    ensure(
        op_status == 200
            && op_html.contains("Global banner text")
            && op_html.contains("This tenant"),
        &format!("platform operator must retain Global and This tenant access on /system/settings (got HTTP {op_status})"),
    )?;
    let op_company_list = registry
        .read(
            db,
            &operator,
            "base.settings_editor.company.list",
            &json!({"company_id": 1}),
        )
        .await?;
    let op_keys: Vec<&str> = op_company_list["result"]["settings"]
        .as_array()
        .ok_or("missing operator company settings")?
        .iter()
        .filter_map(|s| s["key"].as_str())
        .collect();
    ensure(
        op_keys.contains(&OPERATOR_COMPANY_ONLY)
            && op_keys.contains(&ALPHA_ENDPOINT)
            && op_keys.contains(&ALPHA_SECRET)
            && op_keys.contains(&ALPHA_RESTRICTED)
            && op_keys.contains(&BETA_SETTING),
        "platform operator must still see all company settings including non-delegated ones",
    )?;
    println!("ok  platform operator keeps full access to Global, Tenant and non-delegated Company settings");

    // A list kept as text: the row offers choices, a save with the same
    // choices leaves the text as typed, and nothing stored is dropped.
    let company_one = HashMap::from([
        ("company".to_owned(), "1".to_owned()),
        ("module".to_owned(), ALPHA_MODULE.to_owned()),
    ]);
    let no_path = HashMap::new();
    let mut codes_page = pages
        .0
        .mount(PageRequest {
            db,
            operation: "global",
            scope: Some(&operator),
            path: &no_path,
            query: &company_one,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("expected live state on /system/settings")?;
    macro_rules! send {
        ($event:expr) => {
            codes_page
                .update(LiveRequest {
                    db,
                    scope: &operator,
                    credential: &operator_login.token,
                    input: LiveInput::Event(&$event),
                })
                .await?
        };
    }
    macro_rules! stored_codes {
        () => {
            registry
                .read(
                    db,
                    &operator,
                    "base.settings_editor.company.list",
                    &json!({"company_id": 1}),
                )
                .await?["result"]["settings"]
                .as_array()
                .ok_or("missing operator company settings")?
                .iter()
                .find(|setting| setting["key"] == CODES_SETTING)
                .ok_or("missing the codes setting")?["value"]
                .clone()
        };
    }
    let choices_field = format!("settings[{CODES_SETTING}][]");
    let editor = send!(json!({"type": "edit_setting", "key": CODES_SETTING}));
    ensure(
        editor.html.contains(&choices_field) && editor.html.contains("First code"),
        "a text list must open as a multi-select of its choices",
    )?;
    let saved = send!(json!({"type": "save_settings", choices_field.clone(): ["", "CC", "AA"]}));
    ensure(
        saved.notice == Some((bilibi_ui::StatusKind::Success, "1 setting updated.".into()))
            && stored_codes!() == "CC,AA",
        "ticked choices must be stored as comma-separated text",
    )?;
    send!(json!({"type": "clear-flash"}));
    let typed = PlannedOperation {
        key: "base.settings_editor.company.set".into(),
        input: json!({"company_id": 1, "key": CODES_SETTING, "value": "BB, ZZ"}),
    };
    let browser = Browser {
        app: &app,
        token: &operator_login.token,
    };
    plans
        .commit(db, &operator, &browser, std::slice::from_ref(&typed))
        .await?;
    let editor = send!(json!({"type": "edit_setting", "key": CODES_SETTING}));
    ensure(
        editor.html.contains("value=\"ZZ\""),
        "a stored code that is not a choice must stay ticked and visible",
    )?;
    send!(json!({"type": "save_settings", choices_field.clone(): ["", "ZZ", "BB"]}));
    ensure(
        stored_codes!() == "BB, ZZ",
        "saving the same choices must keep the stored text",
    )?;
    send!(json!({"type": "clear-flash"}));
    send!(json!({"type": "edit_setting", "key": CODES_SETTING}));
    send!(json!({"type": "save_settings", choices_field.clone(): ["", "AA", "BB", "ZZ"]}));
    ensure(
        stored_codes!() == "BB,ZZ,AA",
        "a new choice must follow the stored ones without dropping any",
    )?;
    send!(json!({"type": "clear-flash"}));
    send!(json!({"type": "edit_setting", "key": CODES_SETTING}));
    send!(json!({"type": "save_settings", choices_field.clone(): [""]}));
    ensure(
        stored_codes!() == "",
        "unticking every choice must clear the override",
    )?;
    send!(json!({"type": "clear-flash"}));
    let editor = send!(json!({"type": "edit_setting", "key": UNLOADED_SETTING}));
    ensure(
        editor
            .html
            .contains(&format!("name=\"settings[{UNLOADED_SETTING}]\""))
            && !editor
                .html
                .contains(&format!("settings[{UNLOADED_SETTING}][]")),
        "a text list with nothing to offer must keep the text field",
    )?;
    println!("ok  a list kept as text is chosen from choices and keeps its stored form");

    // 3. Delegated company admin opens /system/settings?company=100&module=... (HTTP 200)
    //    and sees ONLY their module's permitted company settings.
    let (status, html) = http_get(
        &addr,
        "/system/settings?company=100&module=extensions/company_settings_alpha",
        &delegated_login.token,
    )
    .await?;
    ensure(
        status == 200,
        "delegated company admin must receive HTTP 200 on /system/settings",
    )?;
    ensure(
        html.contains("Alpha gateway endpoint") && html.contains("Alpha client secret"),
        "delegated company admin must see their module's company settings",
    )?;
    ensure(
        !html.contains("Beta warehouse code")
            && !html.contains("Operator-only company flag")
            && !html.contains("Global banner text")
            && !html.contains("Alpha extra batch limit")
            && !html.contains("This tenant")
            && !html.contains("Sibling Branch")
            && !html.contains("Archived Branch")
            && !html.contains("company-settings-withheld")
            && !html.contains("Show stored value"),
        "delegated company admin HTML leaked unauthorized scopes, settings, or secret reveal",
    )?;
    println!(
        "ok  delegated company admin sees only permitted company settings on /system/settings"
    );

    // 4. Explicit URL attempts for Global, Tenant, Sibling Company 101, and Cross-Tenant Company 1 refuse cleanly.
    for (bad_query, expected_error) in [
        (
            "company=global",
            "You do not have permission to manage platform settings. Ask the server owner if you need access.",
        ),
        (
            "company=tenant",
            "You do not have permission to manage platform settings. Ask the server owner if you need access.",
        ),
        (
            "company=101",
            "You do not have permission to manage this company&#39;s settings. Ask your administrator if you need access.",
        ),
        (
            "company=1",
            "You do not have permission to manage this company&#39;s settings. Ask your administrator if you need access.",
        ),
        (
            "company=102",
            "This company is archived and read-only, so its settings were not changed.",
        ),
    ] {
        let (st, body) = http_get(
            &addr,
            &format!("/system/settings?{bad_query}"),
            &delegated_login.token,
        )
        .await?;
        ensure(
            st == 200
                && body.contains(expected_error)
                && !body.contains("Global banner text")
                && !body.contains("Sibling Branch"),
            &format!("query ?{bad_query} did not refuse with expected message"),
        )?;
    }
    println!(
        "ok  global, tenant, sibling, cross-tenant and archived URLs refuse on /system/settings"
    );

    // 5. LiveState edits on /system/settings: plain setting + write-only encrypted secret + forged reveal/writes.
    let empty_path = HashMap::new();
    let mount_query = HashMap::from([("company".to_owned(), "100".to_owned())]);
    let mut live = pages
        .0
        .mount(PageRequest {
            db,
            operation: "global",
            scope: Some(&delegated),
            path: &empty_path,
            query: &mount_query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("expected live state on /system/settings")?;

    live.update(LiveRequest {
        db,
        scope: &delegated,
        credential: &delegated_login.token,
        input: LiveInput::Event(&json!({"type": "edit_setting", "key": ALPHA_ENDPOINT})),
    })
    .await?;
    let saved_plain = live
        .update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({
                "type": "save_settings",
                format!("settings[{ALPHA_ENDPOINT}]"): "https://live-einvoice.example.invalid"
            })),
        })
        .await?;
    ensure(
        saved_plain.notice == Some((bilibi_ui::StatusKind::Success, "1 setting updated.".into()))
            && saved_plain
                .html
                .contains("https://live-einvoice.example.invalid"),
        "delegated company admin plain setting save failed on /system/settings",
    )?;

    live.update(LiveRequest {
        db,
        scope: &delegated,
        credential: &delegated_login.token,
        input: LiveInput::Event(&json!({"type": "clear-flash"})),
    })
    .await?;
    live.update(LiveRequest {
        db,
        scope: &delegated,
        credential: &delegated_login.token,
        input: LiveInput::Event(&json!({"type": "edit_setting", "key": ALPHA_SECRET})),
    })
    .await?;
    let saved_secret = live
        .update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({
                "type": "save_secret_setting",
                format!("settings[{ALPHA_SECRET}]"): SUBMITTED_SECRET
            })),
        })
        .await?;
    ensure(
        saved_secret.notice == Some((bilibi_ui::StatusKind::Success, "1 setting updated.".into()))
            && saved_secret.html.contains(SECRET_MASK)
            && !saved_secret.html.contains(SUBMITTED_SECRET)
            && !saved_secret.html.contains("Show stored value")
            && saved_secret.events.is_empty(),
        "saved company secret must render masked, write-only, and never echo plaintext",
    )?;

    // Forged secret reveal attempt must be refused and audited without plaintext.
    let forged_reveal = live
        .update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({
                "type": "request_secret_reveal",
                "key": ALPHA_SECRET
            })),
        })
        .await?;
    ensure(
        forged_reveal.notice
            == Some((
                bilibi_ui::StatusKind::Error,
                "Stored value cannot be shown.".into(),
            ))
            && forged_reveal.events.is_empty()
            && !forged_reveal.html.contains(SUBMITTED_SECRET),
        "forged secret reveal must be refused with no reveal event",
    )?;

    // Forged save attempts for another module's setting, non-delegated setting, or withheld field must do nothing.
    for forbidden_key in [
        BETA_SETTING,
        OPERATOR_COMPANY_ONLY,
        ALPHA_RESTRICTED,
        GLOBAL_SETTING,
    ] {
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({"type": "clear-flash"})),
        })
        .await?;
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({"type": "edit_setting", "key": forbidden_key})),
        })
        .await?;
        let attempt = live
            .update(LiveRequest {
                db,
                scope: &delegated,
                credential: &delegated_login.token,
                input: LiveInput::Event(&json!({
                    "type": "save_settings",
                    format!("settings[{forbidden_key}]"): "forged-value"
                })),
            })
            .await?;
        ensure(
            attempt.notice.is_none()
                || attempt.notice
                    == Some((bilibi_ui::StatusKind::Info, "No changes to save.".into())),
            "forged save of unauthorized setting key must not write",
        )?;
    }

    // Verify encrypted storage and redacted mutation audit + refused reveal action audit in DB.
    {
        let client = db.get().await?;
        let stored = client
            .query_one(
                "SELECT value::text, is_encrypted FROM base_settings WHERE tenant_id=2 AND scope_type='company' AND scope_id=100 AND key=$1",
                &[&ALPHA_SECRET],
            )
            .await?;
        let raw_cipher: String = stored.get(0);
        let is_encrypted: bool = stored.get(1);
        ensure(
            is_encrypted && !raw_cipher.contains(SUBMITTED_SECRET),
            "stored company secret must be encrypted in base_settings",
        )?;
        let audit_rows = client
            .query(
                "SELECT actor_type, actor_id, event, old_values::text, new_values::text, new_values->>'scope', new_values->>'scope_id' FROM base_audit_mutations WHERE tenant_id=2 AND auditable_type='base/settings' ORDER BY id",
                &[],
            )
            .await?;
        ensure(
            audit_rows.len() >= 2,
            "expected mutation audit rows for plain and secret saves",
        )?;
        for row in &audit_rows {
            let actor_type: String = row.get(0);
            let actor_id: i64 = row.get(1);
            let event: String = row.get(2);
            let old_text: Option<String> = row.get(3);
            let new_text: Option<String> = row.get(4);
            let scope_type: Option<String> = row.get(5);
            let scope_id: Option<String> = row.get(6);
            ensure(
                actor_type == "user"
                    && actor_id == 5
                    && event == "created"
                    && scope_type.as_deref() == Some("company")
                    && scope_id.as_deref() == Some("100"),
                "mutation audit row must record actor user:5 and company:100",
            )?;
            ensure(
                !old_text
                    .as_deref()
                    .unwrap_or_default()
                    .contains(SUBMITTED_SECRET)
                    && !new_text
                        .as_deref()
                        .unwrap_or_default()
                        .contains(SUBMITTED_SECRET),
                "mutation audit row leaked secret plaintext",
            )?;
        }
        ensure(
            audit_rows.iter().any(|row| {
                row.get::<_, Option<String>>(4)
                    .unwrap_or_default()
                    .contains("[REDACTED]")
            }),
            "secret mutation audit row must record [REDACTED]",
        )?;
        let reveal_audits: i64 = client
            .query_one(
                "SELECT count(*) FROM base_audit_actions WHERE tenant_id=2 AND actor_type='user' AND actor_id=5 AND event='settings.secret.reveal' AND payload->>'result'='refused' AND payload->>'scope_type'='company' AND payload->>'scope_id'='100'",
                &[],
            )
            .await?
            .get(0);
        ensure(
            reveal_audits == 1,
            "forged reveal attempt must record refused audit action",
        )?;
    }
    println!("ok  LiveState plain + secret updates persist encrypted and audit with [REDACTED]");

    // 6. Agent operation contracts (`base.settings_editor.company.{list,set,restore}`) + MCP review card probe.
    let listed = registry
        .read(
            db,
            &delegated,
            "base.settings_editor.company.list",
            &json!({"company_id": 100}),
        )
        .await?;
    ensure(
        !listed.to_string().contains(SUBMITTED_SECRET),
        "company.list leaked secret plaintext",
    )?;
    let listed_keys: Vec<&str> = listed["result"]["settings"]
        .as_array()
        .ok_or("missing settings array")?
        .iter()
        .filter_map(|s| s["key"].as_str())
        .collect();
    ensure(
        listed_keys == vec![ALPHA_SECRET, ALPHA_ENDPOINT]
            || listed_keys == vec![ALPHA_ENDPOINT, ALPHA_SECRET],
        "company.list must return only ALPHA_ENDPOINT and ALPHA_SECRET for delegated admin",
    )?;
    let secret_item = listed["result"]["settings"]
        .as_array()
        .and_then(|s| s.iter().find(|item| item["key"] == ALPHA_SECRET))
        .ok_or("missing ALPHA_SECRET in company.list")?;
    ensure(
        secret_item["value"].is_null()
            && secret_item["secret"] == true
            && secret_item["secret_is_set"] == true
            && secret_item["set_supported"] == false,
        "company.list must mask stored secret as null and mark set_supported=false",
    )?;

    // Encrypted Set over agent preview/commit/review_entries must refuse without echoing secret.
    let secret_ops = [company_set(None, ALPHA_SECRET, SUBMITTED_SECRET)];
    let secret_preview = plans.preview(db, &delegated_browser, &secret_ops).await?;
    ensure(
        secret_preview["valid"] == false
            && secret_preview["operations"][0]["input"] == json!({"key": ALPHA_SECRET})
            && !secret_preview.to_string().contains(SUBMITTED_SECRET)
            && secret_preview["results"][0]["error"]["fields"]["key"]
                .to_string()
                .contains("/system/settings"),
        "company.set preview must refuse encrypted setting while preserving key and omitting secret",
    )?;

    // MCP review_entries + Node review-card probe for base.settings_editor.company.set
    let agent_access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = agent_access
        .start_device(db, CLIENT_ID, "Company settings walkthrough")
        .await?;
    agent_access
        .decide(db, &delegated, &device.user_code, Decision::Approve)
        .await?;
    let connection = agent_access
        .list_connections(db, &delegated)
        .await?
        .into_iter()
        .next()
        .ok_or("device approval did not create connection")?;
    let claims = agent_access
        .review_claims(
            db,
            &delegated,
            connection.id,
            delegated.tenant(),
            delegated.user(),
        )
        .await?;
    let delegated_agent = AgentAuthority {
        access: &agent_access,
        claims: &claims,
        trace: "company-settings-walkthrough",
    };
    let agent_scope = agent_access
        .seal(db, &claims, delegated_agent.trace, None)
        .await?;
    let plain_draft = company_set(
        None,
        ALPHA_ENDPOINT,
        "https://agent-einvoice.example.invalid",
    );
    let Outcome::Reply(reply) = mcp::dispatch(
        db,
        &registry,
        &plans,
        Some(Session {
            scope: &agent_scope,
            authority: &delegated_agent,
            step_up: &step_up,
            reviews: &reviews,
            chat: None,
        }),
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "review_entries",
                "arguments": {"key": plain_draft.key, "entries": [plain_draft.input]}
            }
        }),
    )
    .await
    else {
        return Err("review_entries returned no reply".into());
    };
    ensure(
        reply["result"]["isError"] == false,
        "company.set review draft failed to open",
    )?;
    let card = &reply["result"]["structuredContent"];
    let enum_keys = card["operation"]["input"]["properties"]["key"]["enum"]
        .as_array()
        .ok_or("missing company.set enum keys")?;
    ensure(
        enum_keys == &[json!(ALPHA_ENDPOINT)],
        "company.set review enum must expose only non-secret permitted keys",
    )?;
    let mut probe = Command::new("node")
        .args([
            "--input-type=module",
            "-e",
            include_str!("tenant-settings-review-probe.mjs"),
        ])
        .stdin(Stdio::piped())
        .spawn()?;
    probe
        .stdin
        .take()
        .ok_or("missing review probe stdin")?
        .write_all(&serde_json::to_vec(&json!({
            "card": card,
            "html": registry.apps["review_entries"].definition.html,
            "plain": ALPHA_ENDPOINT,
            "secret": ALPHA_SECRET,
            "value": SUBMITTED_SECRET
        }))?)?;
    ensure(
        probe.wait()?.success(),
        "review card probe failed for company.set",
    )?;

    // Valid plain company.set + company.restore through Plans (with agent scope audit).
    let set_ops = [company_set(
        Some(100),
        ALPHA_ENDPOINT,
        "https://agent-einvoice.example.invalid",
    )];
    let preview = plans.preview(db, &delegated_browser, &set_ops).await?;
    ensure(
        preview["valid"] == true,
        "company.set preview for ALPHA_ENDPOINT must succeed",
    )?;
    plans
        .commit(db, &delegated, &delegated_browser, &set_ops)
        .await?;
    let after_agent_set = registry
        .read(
            db,
            &delegated,
            "base.settings_editor.company.list",
            &json!({"company_id": 100, "module": ALPHA_MODULE}),
        )
        .await?;
    let endpoint_json = after_agent_set["result"]["settings"]
        .as_array()
        .and_then(|s| s.iter().find(|item| item["key"] == ALPHA_ENDPOINT))
        .ok_or("missing ALPHA_ENDPOINT after agent set")?;
    ensure(
        endpoint_json["value"] == "https://agent-einvoice.example.invalid"
            && endpoint_json["set_for_company"] == true,
        "company.set commit did not update Company 100 override",
    )?;

    // Refusals over agent contracts: global settings, non-delegated, other module, withheld field, sibling company, cross-tenant company.
    for bad_key in [
        GLOBAL_SETTING,
        OPERATOR_COMPANY_ONLY,
        BETA_SETTING,
        ALPHA_RESTRICTED,
    ] {
        let bad_preview = plans
            .preview(
                db,
                &delegated_browser,
                &[company_set(Some(100), bad_key, "nope")],
            )
            .await?;
        ensure(
            bad_preview["valid"] == false,
            &format!("company.set must refuse unauthorized key {bad_key}"),
        )?;
    }
    for bad_company in [101_i64, 1_i64] {
        ensure(
            registry
                .read(
                    db,
                    &delegated,
                    "base.settings_editor.company.list",
                    &json!({"company_id": bad_company}),
                )
                .await
                .is_err(),
            &format!("company.list must refuse unauthorized company {bad_company}"),
        )?;
        let bad_write = plans
            .preview(
                db,
                &delegated_browser,
                &[company_set(Some(bad_company), ALPHA_ENDPOINT, "nope")],
            )
            .await?;
        ensure(
            bad_write["valid"] == false,
            &format!("company.set must refuse unauthorized company {bad_company}"),
        )?;
    }

    // Archived Company 102: readable via company.list (company_archived=true), refused on company.set/restore.
    let archived_list = registry
        .read(
            db,
            &delegated,
            "base.settings_editor.company.list",
            &json!({"company_id": 102}),
        )
        .await?;
    ensure(
        archived_list["result"]["company_archived"] == true,
        "archived company where admin kept a desk must report company_archived=true on list",
    )?;
    let archived_set = plans
        .preview(
            db,
            &delegated_browser,
            &[company_set(
                Some(102),
                ALPHA_ENDPOINT,
                "https://blocked.example.invalid",
            )],
        )
        .await?;
    ensure(
        archived_set["valid"] == false
            && archived_set.to_string().contains("archived and read-only"),
        "company.set on archived company must refuse with archived message",
    )?;

    // Case 6a (issue #1083 finding 1): IMAGE_SETTINGS excluded from company.{list,set,restore} and refused with manage_capability at boot.
    let identity_image_key = "company.identity_image_asset_id";
    ensure(
        !op_keys.contains(&identity_image_key),
        "company.list must exclude IMAGE_SETTINGS keys such as company.identity_image_asset_id",
    )?;
    let operator_browser = Browser {
        app: &app,
        token: &operator_login.token,
    };
    let image_set_ops = [company_set(Some(1), identity_image_key, "999999")];
    let image_set_preview = plans.preview(db, &operator_browser, &image_set_ops).await?;
    ensure(
        image_set_preview["valid"] == false
            && image_set_preview["results"][0]["error"]["fields"]["key"]
                .to_string()
                .contains("base.settings_editor.image.set"),
        &format!(
            "company.set must refuse IMAGE_SETTINGS keys and point to base.settings_editor.image.set, got: {image_set_preview}"
        ),
    )?;
    ensure(
        plans
            .commit(db, &operator, &operator_browser, &image_set_ops)
            .await
            .is_err(),
        "company.set commit must refuse IMAGE_SETTINGS keys",
    )?;
    let image_restore_preview = plans
        .preview(
            db,
            &operator_browser,
            &[company_restore(Some(1), identity_image_key)],
        )
        .await?;
    ensure(
        image_restore_preview["valid"] == false
            && image_restore_preview["results"][0]["error"]["fields"]["key"]
                .to_string()
                .contains("base.settings_editor.image.remove"),
        &format!(
            "company.restore must refuse IMAGE_SETTINGS keys and point to base.settings_editor.image.remove, got: {image_restore_preview}"
        ),
    )?;
    {
        let client = db.get().await?;
        let image_rows: i64 = client
            .query_one(
                "SELECT count(*) FROM base_settings WHERE tenant_id=1 AND scope_type='company' AND scope_id=1 AND key=$1",
                &[&identity_image_key],
            )
            .await?
            .get(0);
        ensure(
            image_rows == 0,
            "refused company.set on company.identity_image_asset_id must not write to base_settings",
        )?;
    }
    let bad_image_catalog = catalog_with(&DELEGATED_IMAGE)?;
    let image_boot_err = validate_image_delegation(&bad_image_catalog)
        .expect_err("boot validation must reject manage_capability on an IMAGE_SETTINGS key");
    ensure(
        image_boot_err.to_string().contains("manage_capability"),
        "image delegation boot error must name manage_capability",
    )?;
    println!(
        "ok  IMAGE_SETTINGS excluded from company.* and rejected with manage_capability at boot"
    );

    // Case 6b (issue #1083 finding 2): Vocabulary::validate_staff forbids setting manage_capability in Staff.
    let bad_staff_catalog = catalog_with(&STAFF_MANAGES_SETTINGS)?;
    let bad_staff_vocab = Vocabulary::from_catalog(&bad_staff_catalog)?;
    let staff_boot_err = bad_staff_vocab
        .validate_references(&bad_staff_catalog)
        .expect_err("validate_staff must reject setting manage_capability in Staff");
    let staff_boot_msg = staff_boot_err.to_string();
    ensure(
        staff_boot_msg.contains(ALPHA_MANAGE)
            && staff_boot_msg.contains("/system/settings")
            && staff_boot_msg.contains("under Administration"),
        &format!("unexpected validate_staff error for manage_capability: {staff_boot_msg}"),
    )?;
    println!("ok  Vocabulary::validate_staff refuses setting manage_capability in Staff");

    // Case 6c (issue #1083 finding 3): batched Authz helper evaluates multi-company access in one query.
    let settings_service = app
        .services
        .get::<bilibi_base::settings::Settings>("base/settings.store")?;
    let parties_service = app
        .services
        .get::<bilibi_tenancy::PartyProofs>("base/tenancy.parties")?;
    {
        let client = db.get_mut().await?;
        let extra_companies: Vec<i64> = (201..=212).collect();
        for &cid in &extra_companies {
            client
                .execute(
                    "INSERT INTO companies(id,tenant_id,name,code,status,email,phone,tax_id,revenue) VALUES($1,2,$2,$3,'active','branch@example.test','+60 12 000 200','BR',1000) ON CONFLICT DO NOTHING",
                    &[&cid, &format!("Branch {cid}"), &format!("branch_{cid}")],
                )
                .await?;
            client
                .execute(
                    "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,5,$1) ON CONFLICT DO NOTHING",
                    &[&cid],
                )
                .await?;
        }
        // Company-bounded role carrying tenant-only BETA_MANAGE on company 201 must NOT count.
        let beta_role_id: i64 = client
            .query_one(
                "INSERT INTO roles(tenant_id,name,grant_all) VALUES(2,'Beta Scoped Test',false) RETURNING id",
                &[],
            )
            .await?
            .get(0);
        client
            .execute(
                "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(2,$1,$2)",
                &[&beta_role_id, &BETA_MANAGE],
            )
            .await?;
        client
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) VALUES(2,5,$1,201)",
                &[&beta_role_id],
            )
            .await?;

        let mut all_ids = vec![100_i64, 101, 102];
        all_ids.extend_from_slice(&extra_companies);
        let held = companies_holding_any(
            &**client,
            &delegated,
            &all_ids,
            &[ALPHA_MANAGE, BETA_MANAGE],
        )
        .await?;
        ensure(
            held.len() == 2 && held.contains(&100) && held.contains(&102),
            &format!("batched companies_holding_any returned unexpected set: {held:?}"),
        )?;

        // Prove single-round-trip query count (tenants table scans <= 1 across 14 desks).
        let tx = client.transaction().await?;
        let scans_before: i64 = tx
            .query_one(
                "SELECT COALESCE(seq_scan + idx_scan, 0) FROM pg_stat_xact_user_tables WHERE relname='tenants'",
                &[],
            )
            .await?
            .get(0);
        let has_any =
            has_delegated_company(&*tx, &settings_service, &parties_service, &delegated).await?;
        let scans_after_has: i64 = tx
            .query_one(
                "SELECT COALESCE(seq_scan + idx_scan, 0) FROM pg_stat_xact_user_tables WHERE relname='tenants'",
                &[],
            )
            .await?
            .get(0);
        let _ =
            companies_holding_any(&*tx, &delegated, &all_ids, &[ALPHA_MANAGE, BETA_MANAGE]).await?;
        let scans_after_batch: i64 = tx
            .query_one(
                "SELECT COALESCE(seq_scan + idx_scan, 0) FROM pg_stat_xact_user_tables WHERE relname='tenants'",
                &[],
            )
            .await?
            .get(0);
        tx.rollback().await?;
        ensure(
            has_any
                && (scans_after_has - scans_before) <= 1
                && (scans_after_batch - scans_after_has) <= 1,
            &format!(
                "expected O(1) tenants scans across 14 desks, got has_any={} batch={}",
                scans_after_has - scans_before,
                scans_after_batch - scans_after_has
            ),
        )?;

        // Prove grant_all, direct deny override, and impersonator intersection.
        let grant_all_role: i64 = client
            .query_one(
                "INSERT INTO roles(tenant_id,name,grant_all) VALUES(2,'Temp Grant All',true) RETURNING id",
                &[],
            )
            .await?
            .get(0);
        client
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) VALUES(2,5,$1,NULL)",
                &[&grant_all_role],
            )
            .await?;
        let with_grant_all =
            companies_holding_any(&**client, &delegated, &all_ids, &[ALPHA_MANAGE]).await?;
        ensure(
            with_grant_all.len() == all_ids.len(),
            "tenant-wide grant_all role must cover all candidate companies",
        )?;
        client
            .execute(
                "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(2,5,$1,false)",
                &[&ALPHA_MANAGE],
            )
            .await?;
        let with_deny =
            companies_holding_any(&**client, &delegated, &all_ids, &[ALPHA_MANAGE]).await?;
        ensure(
            with_deny.is_empty(),
            "direct deny must override role grants and grant_all in companies_holding_any",
        )?;
        client
            .execute(
                "DELETE FROM principal_capabilities WHERE tenant_id=2 AND user_id=5 AND capability=$1",
                &[&ALPHA_MANAGE],
            )
            .await?;
        client
            .execute(
                "DELETE FROM principal_roles WHERE tenant_id=2 AND user_id=5 AND role_id=$1",
                &[&grant_all_role],
            )
            .await?;
        client
            .execute(
                "DELETE FROM roles WHERE tenant_id=2 AND id=$1",
                &[&grant_all_role],
            )
            .await?;
        // Impersonator without ALPHA_MANAGE intersects to empty.
        let imp_user: i64 = 950;
        client
            .execute(
                "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE VALUES($1,'staff','impersonator@other.example.test','unused',2)",
                &[&imp_user],
            )
            .await?;
        client
            .execute(
                "INSERT INTO users(id,tenant_id,identity_id,name) VALUES($1,2,$1,'Impersonator')",
                &[&imp_user],
            )
            .await?;
        client
            .execute(
                "INSERT INTO sessions(id,tenant_id,user_id,csrf,impersonator_id,expires_at,authentication_authority) VALUES(encode(sha256('walkthrough-imp-token'::bytea),'hex'),2,5,'csrf-imp',$1,now()+interval '1 hour','portable')",
                &[&imp_user],
            )
            .await?;
        let _ = client;
        let imp_scope = app.security.guard(db, "walkthrough-imp-token").await?;
        let imp_held = {
            let client = db.get().await?;
            companies_holding_any(&**client, &imp_scope, &all_ids, &[ALPHA_MANAGE]).await?
        };
        ensure(
            imp_held.is_empty(),
            "impersonator lacking ALPHA_MANAGE must intersect companies_holding_any to empty",
        )?;
        // Clean up temporary rows for finding 3.
        let client = db.get().await?;
        client
            .execute(
                "DELETE FROM sessions WHERE id=encode(sha256('walkthrough-imp-token'::bytea),'hex')",
                &[],
            )
            .await?;
        client
            .execute(
                "DELETE FROM users WHERE tenant_id=2 AND id=$1",
                &[&imp_user],
            )
            .await?;
        client
            .execute("DELETE FROM user_identities WHERE id=$1", &[&imp_user])
            .await?;
        client
            .execute(
                "DELETE FROM principal_roles WHERE tenant_id=2 AND user_id=5 AND role_id=$1",
                &[&beta_role_id],
            )
            .await?;
        client
            .execute(
                "DELETE FROM role_capabilities WHERE tenant_id=2 AND role_id=$1",
                &[&beta_role_id],
            )
            .await?;
        client
            .execute(
                "DELETE FROM roles WHERE tenant_id=2 AND id=$1",
                &[&beta_role_id],
            )
            .await?;
        client
            .execute(
                "DELETE FROM user_desks WHERE tenant_id=2 AND user_id=5 AND company_id>=201",
                &[],
            )
            .await?;
        client
            .execute("DELETE FROM companies WHERE tenant_id=2 AND id>=201", &[])
            .await?;
    }
    println!("ok  batched Authz helper evaluates multi-company access in one query with full rule parity");

    // Case 6d (issue #1083 finding 4): atomic delegated restore + protected_override includes COMPANY_SECRET_CHANGE.
    // Right now Company 100 has BOTH ALPHA_ENDPOINT (plain) and ALPHA_SECRET (encrypted) overridden, and user 5 has no 2FA.
    {
        let (st, html) = http_get(
            &addr,
            "/system/settings?company=100",
            &delegated_login.token,
        )
        .await?;
        ensure(
            st == 200
                && !html.contains("id=\"settings-restore\"")
                && html.contains("/settings/two-factor"),
            "unenrolled delegated admin with an encrypted company override must see 2FA setup prompt instead of Clear overrides",
        )?;
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({"type": "request_restore"})),
        })
        .await?;
        let refused_restore = live
            .update(LiveRequest {
                db,
                scope: &delegated,
                credential: &delegated_login.token,
                input: LiveInput::Event(&json!({"type": "restore_defaults"})),
            })
            .await?;
        ensure(
            refused_restore.html.contains("/settings/two-factor")
                && refused_restore.html.contains("Set up 2FA"),
            &format!(
                "unenrolled delegated restore must ask for 2FA setup, got notice {:?}",
                refused_restore.notice
            ),
        )?;
        let remaining_after_unenrolled: i64 = {
            let client = db.get().await?;
            client
                .query_one(
                    "SELECT count(*) FROM base_settings WHERE tenant_id=2 AND scope_type='company' AND scope_id=100 AND key IN ($1,$2)",
                    &[&ALPHA_ENDPOINT, &ALPHA_SECRET],
                )
                .await?
                .get(0)
        };
        ensure(
            remaining_after_unenrolled == 2,
            "failed unenrolled delegated restore must not half-clear plain overrides",
        )?;

        // Enroll 2FA on user 5, trigger restore -> 2FA prompt -> cancel: both overrides must stay intact.
        let enrollment = app
            .user
            .begin_two_factor(db, &delegated, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        app.user
            .confirm_two_factor(db, &delegated, &totp(&enrollment.key, -1))
            .await?;
        // Clear the fresh enrollment step-up timestamp so bulk restore must ask for a new 2FA code.
        {
            let client = db.get().await?;
            client
                .execute(
                    "UPDATE sessions SET stepped_up_at=NULL, step_up_used_at=NULL, step_up_spent_at=NULL WHERE tenant_id=2 AND user_id=5",
                    &[],
                )
                .await?;
        }
        let (st_enrolled, html_enrolled) = http_get(
            &addr,
            "/system/settings?company=100",
            &delegated_login.token,
        )
        .await?;
        ensure(
            st_enrolled == 200 && html_enrolled.contains("id=\"settings-restore\""),
            "enrolled delegated admin must see the Clear overrides button",
        )?;
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({"type": "request_restore"})),
        })
        .await?;
        let prompted = live
            .update(LiveRequest {
                db,
                scope: &delegated,
                credential: &delegated_login.token,
                input: LiveInput::Event(&json!({"type": "restore_defaults"})),
            })
            .await?;
        ensure(
            prompted.html.contains("name=\"step_up_code\"")
                && prompted.html.contains("2FA required"),
            "enrolled delegated restore with encrypted override must prompt for 2FA code",
        )?;
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({"type": "cancel_restore"})),
        })
        .await?;
        let remaining_after_cancel: i64 = {
            let client = db.get().await?;
            client
                .query_one(
                    "SELECT count(*) FROM base_settings WHERE tenant_id=2 AND scope_type='company' AND scope_id=100 AND key IN ($1,$2)",
                    &[&ALPHA_ENDPOINT, &ALPHA_SECRET],
                )
                .await?
                .get(0)
        };
        ensure(
            remaining_after_cancel == 2,
            "cancelling 2FA prompt on delegated bulk restore must roll back all overrides atomically",
        )?;

        // Complete the delegated bulk restore with a valid 2FA code: both overrides clear atomically and the notice reports 2 overrides cleared.
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({"type": "request_restore"})),
        })
        .await?;
        let prompted_again = live
            .update(LiveRequest {
                db,
                scope: &delegated,
                credential: &delegated_login.token,
                input: LiveInput::Event(&json!({"type": "restore_defaults"})),
            })
            .await?;
        ensure(
            prompted_again.html.contains("name=\"step_up_code\""),
            "second delegated bulk restore attempt must prompt for 2FA code",
        )?;
        let completed = live
            .update(LiveRequest {
                db,
                scope: &delegated,
                credential: &delegated_login.token,
                input: LiveInput::Event(&json!({
                    "type": "restore_defaults",
                    "step_up_code": totp(&enrollment.key, 0)
                })),
            })
            .await?;
        ensure(
            completed.notice
                == Some((
                    bilibi_ui::StatusKind::Success,
                    "2 overrides cleared. Values now come from what they inherit.".into(),
                )),
            &format!(
                "completed delegated bulk restore must report 2 overrides cleared, got notice={:?}",
                completed.notice
            ),
        )?;
        let remaining_after_restore: i64 = {
            let client = db.get().await?;
            client
                .query_one(
                    "SELECT count(*) FROM base_settings WHERE tenant_id=2 AND scope_type='company' AND scope_id=100 AND key IN ($1,$2)",
                    &[&ALPHA_ENDPOINT, &ALPHA_SECRET],
                )
                .await?
                .get(0)
        };
        ensure(
            remaining_after_restore == 0,
            "completed delegated bulk restore must clear both plain and encrypted overrides",
        )?;
    }
    println!("ok  delegated bulk restore is atomic on 2FA prompt/cancel/commit and protected_override guards COMPANY_SECRET_CHANGE");

    // Case 6e (issue #1083 finding 5): check_review_draft unions key.enum across multi-company entries and omitted company_id.
    {
        let gamma_role_id: i64 = {
            let client = db.get().await?;
            client
                .execute(
                    "INSERT INTO companies(id,tenant_id,name,code,status,email,phone,tax_id,revenue) VALUES(103,2,'Gamma Branch','gamma_branch','active','gamma@example.test','+60 12 000 103','GAM-103',1000) ON CONFLICT DO NOTHING",
                    &[],
                )
                .await?;
            client
                .execute(
                    "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,5,103) ON CONFLICT DO NOTHING",
                    &[],
                )
                .await?;
            let rid: i64 = client
                .query_one(
                    "INSERT INTO roles(tenant_id,name,grant_all) VALUES(2,'Gamma Branch Admin',false) RETURNING id",
                    &[],
                )
                .await?
                .get(0);
            client
                .execute(
                    "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(2,$1,$2)",
                    &[&rid, &GAMMA_MANAGE],
                )
                .await?;
            client
                .execute(
                    "INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) VALUES(2,5,$1,103)",
                    &[&rid],
                )
                .await?;
            rid
        };
        // Subcase 1: multi-company entries with different delegated modules (Company 100 ALPHA + Company 103 GAMMA).
        let Outcome::Reply(multi_reply) = mcp::dispatch(
            db,
            &registry,
            &plans,
            Some(Session {
                scope: &agent_scope,
                authority: &delegated_agent,
                step_up: &step_up,
                reviews: &reviews,
                chat: None,
            }),
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "review_entries",
                    "arguments": {
                        "key": "base.settings_editor.company.set",
                        "entries": [
                            {"company_id": 100, "key": ALPHA_ENDPOINT, "value": "https://multi-a.example.invalid"},
                            {"company_id": 103, "key": GAMMA_SETTING, "value": "BR-103"}
                        ]
                    }
                }
            }),
        )
        .await
        else {
            return Err("multi-company review_entries returned no reply".into());
        };
        ensure(
            multi_reply["result"]["isError"] == false,
            &format!("multi-company review_entries failed: {multi_reply}"),
        )?;
        let multi_enum = multi_reply["result"]["structuredContent"]["operation"]["input"]
            ["properties"]["key"]["enum"]
            .as_array()
            .ok_or("missing multi-company key enum")?;
        ensure(
            multi_enum.contains(&json!(ALPHA_ENDPOINT))
                && multi_enum.contains(&json!(GAMMA_SETTING))
                && !multi_enum.contains(&json!(ALPHA_SECRET)),
            &format!("multi-company review enum must union both companies' non-secret keys, got {multi_enum:?}"),
        )?;
        // Cross-company unauthorized key (ALPHA_ENDPOINT on Company 103) must still be refused.
        let Outcome::Reply(bad_cross_reply) = mcp::dispatch(
            db,
            &registry,
            &plans,
            Some(Session {
                scope: &agent_scope,
                authority: &delegated_agent,
                step_up: &step_up,
                reviews: &reviews,
                chat: None,
            }),
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "review_entries",
                    "arguments": {
                        "key": "base.settings_editor.company.set",
                        "entries": [
                            {"company_id": 100, "key": ALPHA_ENDPOINT, "value": "https://multi-a.example.invalid"},
                            {"company_id": 103, "key": ALPHA_ENDPOINT, "value": "https://wrong-company.example.invalid"}
                        ]
                    }
                }
            }),
        )
        .await
        else {
            return Err("cross-company refusal review_entries returned no reply".into());
        };
        ensure(
            bad_cross_reply["result"]["isError"] == true,
            "review_entries must still refuse a key unauthorized for its entry's company",
        )?;

        // Subcase 2: entry 1 omits company_id when scope.current_company() is None, entry 2 names company_id=1.
        let op_device = agent_access
            .start_device(db, CLIENT_ID, "Company settings operator walkthrough")
            .await?;
        agent_access
            .decide(db, &operator, &op_device.user_code, Decision::Approve)
            .await?;
        let op_connection = agent_access
            .list_connections(db, &operator)
            .await?
            .into_iter()
            .next()
            .ok_or("operator device approval did not create connection")?;
        let op_claims = agent_access
            .review_claims(
                db,
                &operator,
                op_connection.id,
                operator.tenant(),
                operator.user(),
            )
            .await?;
        let operator_agent = AgentAuthority {
            access: &agent_access,
            claims: &op_claims,
            trace: "company-settings-walkthrough-no-company",
        };
        let no_company_scope = agent_access
            .seal(db, &op_claims, operator_agent.trace, None)
            .await?;
        ensure(
            no_company_scope.current_company().is_none(),
            "operator without a workplace must seal agent scope with current_company() == None",
        )?;
        let Outcome::Reply(omit_first_reply) = mcp::dispatch(
            db,
            &registry,
            &plans,
            Some(Session {
                scope: &no_company_scope,
                authority: &operator_agent,
                step_up: &step_up,
                reviews: &reviews,
                chat: None,
            }),
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "review_entries",
                    "arguments": {
                        "key": "base.settings_editor.company.set",
                        "entries": [
                            {},
                            {"company_id": 1, "key": ALPHA_ENDPOINT, "value": "https://omit-first.example.invalid"}
                        ]
                    }
                }
            }),
        )
        .await
        else {
            return Err("omit-first review_entries returned no reply".into());
        };
        ensure(
            omit_first_reply["result"]["isError"] == false,
            &format!("omit-first review_entries failed: {omit_first_reply}"),
        )?;
        let omit_enum = omit_first_reply["result"]["structuredContent"]["operation"]["input"]
            ["properties"]["key"]["enum"]
            .as_array()
            .ok_or("missing omit-first key enum")?;
        ensure(
            omit_enum.contains(&json!(ALPHA_ENDPOINT)),
            &format!(
                "omit-first review enum must include later entry's allowed keys, got {omit_enum:?}"
            ),
        )?;

        // Clean up temporary Company 103 setup before revocation checks.
        let client = db.get().await?;
        client
            .execute(
                "DELETE FROM principal_roles WHERE tenant_id=2 AND user_id=5 AND role_id=$1",
                &[&gamma_role_id],
            )
            .await?;
        client
            .execute(
                "DELETE FROM role_capabilities WHERE tenant_id=2 AND role_id=$1",
                &[&gamma_role_id],
            )
            .await?;
        client
            .execute(
                "DELETE FROM roles WHERE tenant_id=2 AND id=$1",
                &[&gamma_role_id],
            )
            .await?;
        client
            .execute(
                "DELETE FROM user_desks WHERE tenant_id=2 AND user_id=5 AND company_id=103",
                &[],
            )
            .await?;
        client
            .execute("DELETE FROM companies WHERE tenant_id=2 AND id=103", &[])
            .await?;
    }
    println!("ok  check_review_draft unions multi-company keys and handles omitted company_id first entry");

    // Restore plain setting on Company 100.
    let restore_ops = [company_restore(Some(100), ALPHA_ENDPOINT)];
    ensure(
        plans.preview(db, &delegated_browser, &restore_ops).await?["valid"] == true,
        "company.restore preview must succeed",
    )?;
    plans
        .commit(db, &delegated, &delegated_browser, &restore_ops)
        .await?;
    println!(
        "ok  agent contracts list, set, restore and review-card probe passed with all refusals"
    );

    // 7. Desk is the access gate: removing desks immediately revokes access to
    //    those companies even while the capability grant remains.
    //    (a) Remove desks (100 and 102) while the capability grant remains.
    {
        let client = db.get().await?;
        client
            .execute(
                "DELETE FROM user_desks WHERE tenant_id=2 AND user_id=5",
                &[],
            )
            .await?;
    }
    let delegated = app.security.guard(db, &delegated_login.token).await?;
    ensure(
        delegated.current_company().is_none(),
        "removing every desk clears the current company",
    )?;
    let (after_desk_drop, _) = http_get(
        &addr,
        "/system/settings?company=100",
        &delegated_login.token,
    )
    .await?;
    ensure(
        after_desk_drop == 403,
        "removing every desk immediately blocks /system/settings with HTTP 403",
    )?;
    ensure(
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Refresh,
        })
        .await
        .is_err(),
        "removing every desk immediately blocks an open LiveState refresh",
    )?;
    ensure(
        registry
            .read(
                db,
                &delegated,
                "base.settings_editor.company.list",
                &json!({"company_id": 100}),
            )
            .await
            .is_err(),
        "removing every desk immediately blocks company.list",
    )?;
    ensure(
        plans
            .commit(db, &delegated, &delegated_browser, &set_ops)
            .await
            .is_err(),
        "removing every desk immediately blocks company.set",
    )?;

    //    (b) Restore desk in Company 100, confirm access returns, then revoke ALPHA_MANAGE capability -> immediate refusal.
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,5,100)",
                &[],
            )
            .await?;
    }
    let (restored_desk_status, _) = http_get(
        &addr,
        "/system/settings?company=100",
        &delegated_login.token,
    )
    .await?;
    ensure(
        restored_desk_status == 200,
        "restoring desk must restore /system/settings access",
    )?;

    {
        let client = db.get().await?;
        client
            .execute(
                "DELETE FROM principal_roles WHERE tenant_id=2 AND user_id=5 AND role_id=$1",
                &[&alpha_role_id],
            )
            .await?;
    }
    let (after_cap_revoke, _) = http_get(
        &addr,
        "/system/settings?company=100",
        &delegated_login.token,
    )
    .await?;
    ensure(
        after_cap_revoke == 403,
        "capability revocation must immediately block /system/settings with HTTP 403",
    )?;
    ensure(
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({
                "type": "save_settings",
                format!("settings[{ALPHA_ENDPOINT}]"): "https://after-revoke.example.invalid"
            })),
        })
        .await
        .is_err(),
        "capability revocation must immediately refuse open LiveState save_settings",
    )?;
    ensure(
        registry
            .read(
                db,
                &delegated,
                "base.settings_editor.company.list",
                &json!({"company_id": 100}),
            )
            .await
            .is_err(),
        "capability revocation must immediately block company.list",
    )?;
    ensure(
        plans
            .commit(db, &delegated, &delegated_browser, &set_ops)
            .await
            .is_err(),
        "capability revocation must immediately block company.set commit",
    )?;
    // An approval page with no reachable operating company must render, not panic.
    {
        let client = db.get().await?;
        client
            .execute(
                "UPDATE companies SET deleted_at=now() WHERE tenant_id=1",
                &[],
            )
            .await?;
    }
    let (no_company_status, no_company_body) =
        http_get(&addr, "/workflow/approval-rules", &operator_login.token).await?;
    {
        let client = db.get().await?;
        client
            .execute(
                "UPDATE companies SET deleted_at=NULL WHERE tenant_id=1",
                &[],
            )
            .await?;
    }
    ensure(
        no_company_status == 200 && no_company_body.contains("Approval rules"),
        &format!(
            "approval rules with zero reachable operating companies must render the page, got HTTP {no_company_status}: {no_company_body}"
        ),
    )?;
    println!("ok  approval rules with zero reachable operating companies renders without a panic");
    println!(
        "ok  a missing desk leaves company settings open, and capability revocation blocks them"
    );
    println!("walkthrough complete; no secret value was printed");
    Ok(())
}
