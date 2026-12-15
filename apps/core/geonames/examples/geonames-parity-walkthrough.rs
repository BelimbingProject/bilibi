//! The mounted browser events and a reviewed AI connection share these corrections.
#[path = "support/refresh_parity.rs"]
mod refresh_parity;

use bilibi_agent_api::{
    page::PageContracts,
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Error as AgentError, Registry,
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{page_write, Db, Error};
use bilibi_geonames::{
    Admin1Index, CountryIndex, Geonames, IndexQuery, NameWriteError, PostcodeDraft, PostcodeIndex,
    PostcodeWriteError, PAGES_SERVICE, SERVICE, UPDATE,
};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const COUNTRY: &str = "core.geonames.country.rename";
const ADMIN1: &str = "core.geonames.admin1.rename";
const CREATE: &str = "core.geonames.postcode.create";
const UPDATE_POSTCODE: &str = "core.geonames.postcode.update";

struct Connection<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl PlanAuthority for Connection<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, "geonames-parity", None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}

struct Doors<'a> {
    browser: &'a Scope,
    credential: &'a str,
    page: &'a PageService<Scope, Error>,
    pages: &'a PageContracts,
    plans: &'a Plans,
    agent: &'a Scope,
    connection: &'a Connection<'a>,
}

impl Doors<'_> {
    async fn mount(
        &self,
        db: &mut Db,
        operation: &'static str,
    ) -> Result<Box<dyn LiveState<Scope, Error>>> {
        let empty = HashMap::new();
        Ok(self
            .page
            .0
            .mount(PageRequest {
                db,
                operation,
                scope: Some(self.browser),
                path: &empty,
                query: &empty,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("missing GeoNames page")?)
    }

    async fn browser_event(
        &self,
        db: &mut Db,
        mounted: &mut dyn LiveState<Scope, Error>,
        event: &Value,
    ) -> Result<String> {
        let event_type = event["type"].as_str().ok_or("missing event type")?;
        let permit = self.pages.permit(PAGES_SERVICE, event_type);
        Ok(page_write::during(
            page_write::Event {
                service: PAGES_SERVICE,
                name: event_type.into(),
                permit,
            },
            mounted.update(LiveRequest {
                db,
                scope: self.browser,
                credential: self.credential,
                input: LiveInput::Event(event),
            }),
        )
        .await?
        .html)
    }

    async fn browser(
        &self,
        db: &mut Db,
        operation: &'static str,
        events: &[Value],
    ) -> Result<String> {
        let mut mounted = self.mount(db, operation).await?;
        let mut html = mounted
            .update(LiveRequest {
                db,
                scope: self.browser,
                credential: self.credential,
                input: LiveInput::Refresh,
            })
            .await?
            .html;
        for event in events {
            html = self.browser_event(db, &mut *mounted, event).await?;
        }
        Ok(html)
    }

    async fn propose(&self, db: &mut Db, key: &str, input: Value) -> Result<PlannedOperation> {
        let operation = PlannedOperation {
            key: key.into(),
            input,
        };
        let preview = self
            .plans
            .preview(db, self.connection, std::slice::from_ref(&operation))
            .await?;
        assert_eq!(preview["valid"], true, "{preview}");
        Ok(operation)
    }

    async fn commit(
        &self,
        db: &mut Db,
        operation: PlannedOperation,
    ) -> std::result::Result<Value, AgentError> {
        let receipt = self
            .plans
            .commit(db, self.agent, self.connection, &[operation])
            .await?;
        Ok(receipt["results"][0]["result"]["result"].clone())
    }

    async fn agent(&self, db: &mut Db, key: &str, input: Value) -> Result<Value> {
        let reviewed = self.propose(db, key, input).await?;
        Ok(self.commit(db, reviewed).await?)
    }
}

fn inline(event: &str, field: &str, id: i64, reviewed: &str, value: &str) -> Value {
    let reference = if event == "save-postcode-place" {
        format!("{id}|{reviewed}")
    } else {
        id.to_string()
    };
    json!({"type": event, "field": field, "id": reference, "original": reviewed, "value": value})
}

async fn history(
    db: &Db,
    scope: &Scope,
    row: &PostcodeIndex,
) -> Result<Vec<(String, Value, Value)>> {
    let rows = db.get().await?.query(
        "SELECT m.actor_id,m.event,m.old_values,m.new_values FROM base_audit_mutations m
         JOIN geonames_postcode_overrides o ON o.id::text=m.auditable_id
         WHERE m.tenant_id=$1 AND m.auditable_type='geonames_postcode_override' AND o.applied_postcode_id=$2 ORDER BY m.id",
        &[&scope.tenant(), &row.id],
    ).await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            assert_eq!(row.get::<_, Option<i64>>(0), Some(scope.user()));
            (row.get(1), row.get(2), row.get(3))
        })
        .collect())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_GEONAMES_DEMO").as_deref() != Ok("yes") {
        return Err("use a disposable migrated database".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let db = &mut pool.open();
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let app = bilibi_web::App::new(&pool, &std::env::var("APP_ORIGIN")?)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let browser = app.security.guard(db, &login.token).await?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = access
        .start_device(db, CLIENT_ID, "GeoNames parity walkthrough")
        .await?;
    access
        .decide(db, &browser, &device.user_code, Decision::Approve)
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
    let claims = access.authenticate(db, &tokens.access_token, None).await?;
    let agent = access.seal(db, &claims, "geonames-parity", None).await?;
    let connection = Connection {
        access: &access,
        claims,
    };
    let pages = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let page = app
        .services
        .get::<PageService<Scope, Error>>(PAGES_SERVICE)?;
    let geo = app.services.get::<Geonames>(SERVICE)?;
    let doors = Doors {
        page: &page,
        pages: &pages,
        plans: &plans,
        browser: &browser,
        credential: &login.token,
        agent: &agent,
        connection: &connection,
    };

    let refreshes = refresh_parity::run(db, &doors).await?;
    let dialog = doors
        .browser(db, "postcodes", &[json!({"type":"new-postcode"})])
        .await?;
    assert!(
        !dialog.contains("Zabul"),
        "new postcode dialog should not pre-select an arbitrary default country"
    );
    let selected = doors
        .browser(
            db,
            "postcodes",
            &[
                json!({"type":"new-postcode"}),
                json!({"type":"validate-postcode","postcode[country_iso]":"AF"}),
            ],
        )
        .await?;
    assert!(
        selected.contains("Zabul"),
        "selected country divisions are missing"
    );
    let html = doors.browser(db, "postcodes", &[
        json!({"type":"new-postcode"}),
        json!({"type":"save-postcode","postcode[country_iso]":"AF","postcode[postcode]":"10479","postcode[place_name]":"Selected country","postcode[admin1_code]":"AF.28","postcode[expected_admin1_name]":"Zabul"}),
    ]).await?;
    assert!(html.contains("Postcode 10479 created."));
    let default_postcode = geo
        .page_postcodes(
            db,
            &IndexQuery {
                search: Some("10479".into()),
                ..IndexQuery::default()
            },
        )
        .await?
        .entries
        .remove(0);
    assert_eq!(default_postcode.country_iso, "AF");
    assert_eq!(default_postcode.admin1_code.as_deref(), Some("28"));

    let country = geo
        .page_countries(db, &IndexQuery::default())
        .await?
        .entries
        .remove(0);
    let division = geo
        .page_admin1(db, &IndexQuery::default())
        .await?
        .entries
        .remove(0);
    let mut refused = Vec::new();
    for (page, event, key, field, id, initial) in [
        (
            "countries",
            "save-country-name",
            COUNTRY,
            "country",
            country.id,
            country.country.as_str(),
        ),
        (
            "admin1",
            "save-admin1-name",
            ADMIN1,
            "name",
            division.id,
            division.name.as_str(),
        ),
    ] {
        let corrected = "GeoNames parity correction";
        let proposed =
            |before: &str, name: &str| json!({"id": id, "expected_name": before, "name": name});
        let unchanged = format!(" {initial} ");
        for name in [unchanged.as_str(), "North\rHarbor", "North\0Harbor"] {
            let operation = PlannedOperation {
                key: key.into(),
                input: proposed(initial, name),
            };
            let preview = plans.preview(db, &connection, &[operation]).await?;
            assert_eq!(preview["valid"], false, "{preview}");
            assert!(
                preview["results"][0]["error"]["fields"]["name"].is_array(),
                "{preview}"
            );
        }
        let error = if key == COUNTRY {
            geo.update_country_name(db, &browser, id, &unchanged)
                .await
                .unwrap_err()
        } else {
            geo.update_admin1_name(db, &browser, id, &unchanged)
                .await
                .unwrap_err()
        };
        assert!(matches!(error, NameWriteError::Unchanged));
        let reviewed = doors.propose(db, key, proposed(initial, corrected)).await?;
        let html = doors
            .browser(db, page, &[inline(event, field, id, initial, corrected)])
            .await?;
        assert!(html.contains(corrected), "{page} did not update");
        assert!(matches!(
            doors.commit(db, reviewed).await,
            Err(AgentError::PlanRejected(_))
        ));
        doors.agent(db, key, proposed(corrected, initial)).await?;
        let receipt = doors.agent(db, key, proposed(initial, corrected)).await?;
        let name = if key == COUNTRY {
            serde_json::from_value::<CountryIndex>(receipt)?.country
        } else {
            serde_json::from_value::<Admin1Index>(receipt)?.name
        };
        assert_eq!(name, corrected);
        let read = registry
            .read(
                db,
                &agent,
                "core.geonames.index",
                &json!({"dataset": page, "search": corrected}),
            )
            .await?;
        assert!(read.to_string().contains(corrected));
        refused.push((
            page,
            inline(event, field, id, corrected, "Denied name"),
            doors
                .propose(db, key, proposed(corrected, "Denied name"))
                .await?,
        ));
    }

    let postcode = "10475";
    let place = "GeoNames parity original";
    let browser_form = json!({"type":"save-postcode","postcode[country_iso]":"MY","postcode[postcode]":postcode,"postcode[place_name]":place});
    let draft = json!({"country_iso":"MY","postcode":postcode,"place_name":place});
    let query = IndexQuery {
        search: Some(postcode.into()),
        ..IndexQuery::default()
    };
    let html = doors
        .browser(
            db,
            "postcodes",
            &[json!({"type":"new-postcode"}), browser_form.clone()],
        )
        .await?;
    assert!(html.contains("Postcode 10475 created."));
    let browser_row = geo.page_postcodes(db, &query).await?.entries.remove(0);
    let agent_row: PostcodeIndex =
        serde_json::from_value(doors.agent(db, CREATE, draft.clone()).await?)?;

    assert_eq!(browser_row.accuracy, Some(4));
    assert_eq!(agent_row.accuracy, Some(4));
    for dataset in ["countries", "admin1", "postcodes"] {
        assert!(matches!(
            registry
                .read(db, &agent, "core.geonames.index", &json!({"dataset":dataset,"search":"North\0Harbor"}))
                .await,
            Err(AgentError::InvalidInput(fields)) if fields.contains_key("search")
        ));
    }
    let summaries = geo
        .list_postcode_country_summaries(db, &IndexQuery::default())
        .await?;
    assert_eq!(
        geo.list_postcode_country_summaries(
            db,
            &IndexQuery {
                search: Some("North\0Harbor".into()),
                ..IndexQuery::default()
            },
        )
        .await?,
        summaries
    );
    for (field, text) in [
        ("postcode", "abc!!"),
        ("postcode", "104\r75"),
        ("postcode", "104\0"),
        ("place_name", "North\nHarbor"),
        ("place_name", "North\0Harbor"),
        ("admin1_code", "MY.1\0"),
    ] {
        let mut create = draft.clone();
        create[field] = text.into();
        let mut edit = json!({"id": agent_row.id, "revision": agent_row.revision});
        edit[field] = text.into();
        for (key, input) in [(CREATE, create), (UPDATE_POSTCODE, edit)] {
            let operation = PlannedOperation {
                key: key.into(),
                input,
            };
            let preview = plans.preview(db, &connection, &[operation]).await?;
            assert_eq!(preview["valid"], false, "{preview}");
            assert!(
                preview["results"][0]["error"]["fields"][field].is_array(),
                "{preview}"
            );
        }
    }
    let unknown: PostcodeIndex = serde_json::from_value(
        doors
            .agent(
                db,
                CREATE,
                json!({
                    "country_iso": "MY", "postcode": "10476", "place_name": place, "accuracy": ""
                }),
            )
            .await?,
    )?;
    assert_eq!(unknown.accuracy, None);
    let facade_row = geo
        .create_postcode(
            db,
            &browser,
            &PostcodeDraft {
                country_iso: Some("MY".into()),
                postcode: Some("10477".into()),
                place_name: Some(place.into()),
                ..PostcodeDraft::default()
            },
        )
        .await?;
    assert_eq!(facade_row.accuracy, None);

    let corrected = "GeoNames parity edited";
    let update = |row: &PostcodeIndex, name: &str| json!({"id":row.id,"revision":row.revision,"place_name":name});
    let html = doors
        .browser(
            db,
            "postcodes",
            &[
                json!({"type":"edit-postcode","id":browser_row.id.to_string()}),
                json!({"type":"save-postcode","postcode[place_name]":corrected}),
            ],
        )
        .await?;
    assert!(html.contains("Postcode 10475 updated."));
    let agent_row: PostcodeIndex = serde_json::from_value(
        doors
            .agent(db, UPDATE_POSTCODE, update(&agent_row, corrected))
            .await?,
    )?;
    let browser_row = geo
        .page_postcodes(db, &query)
        .await?
        .entries
        .into_iter()
        .find(|row| row.id == browser_row.id)
        .ok_or("missing browser row")?;
    assert_eq!(browser_row.place_name, agent_row.place_name);
    let stale = doors
        .propose(db, UPDATE_POSTCODE, update(&browser_row, "Stale name"))
        .await?;
    let final_name = "GeoNames parity inline place";
    let html = doors
        .browser(
            db,
            "postcodes",
            &[inline(
                "save-postcode-place",
                "place_name",
                browser_row.id,
                &browser_row.revision,
                final_name,
            )],
        )
        .await?;
    assert!(html.contains(final_name));
    assert!(matches!(
        doors.commit(db, stale).await,
        Err(AgentError::PlanRejected(_))
    ));
    let agent_row: PostcodeIndex = serde_json::from_value(
        doors
            .agent(db, UPDATE_POSTCODE, update(&agent_row, final_name))
            .await?,
    )?;
    let browser_history = history(db, &browser, &browser_row).await?;
    assert_eq!(browser_history, history(db, &browser, &agent_row).await?);
    assert_eq!(browser_history.len(), 3);
    assert_eq!(
        browser_history
            .iter()
            .map(|event| event.0.as_str())
            .collect::<Vec<_>>(),
        ["created", "updated", "updated"],
    );
    assert_eq!(browser_history[0].1, json!({}));
    assert_eq!(browser_history[0].2["place_name"], place);
    assert_eq!(browser_history[1].1["place_name"], place);
    assert_eq!(browser_history[1].2["place_name"], corrected);
    assert_eq!(browser_history[2].1["place_name"], corrected);
    assert_eq!(browser_history[2].2["place_name"], final_name);

    let source_id: i64 = db.get().await?.query_one(
        "INSERT INTO geonames_postcodes (country_iso,postcode,place_name,admin1_code,admin_name1,latitude,longitude)
         VALUES ('MY','10478','Imported place','UNLISTED','Imported division',3.139,101.6869) RETURNING id",
        &[],
    ).await?.get(0);
    let source_query = IndexQuery {
        search: Some("10478".into()),
        ..IndexQuery::default()
    };
    let source = geo
        .page_postcodes(db, &source_query)
        .await?
        .entries
        .remove(0);
    assert_eq!(source.id, source_id);
    for row in [&source, &agent_row] {
        let unchanged = PlannedOperation {
            key: UPDATE_POSTCODE.into(),
            input: json!({"id": row.id, "revision": row.revision}),
        };
        let preview = plans.preview(db, &connection, &[unchanged]).await?;
        assert_eq!(preview["valid"], false, "{preview}");
        assert!(matches!(
            geo.update_postcode(
                db,
                &browser,
                row.id,
                &row.revision,
                &PostcodeDraft {
                    place_name: Some(format!("  {}  ", row.place_name)),
                    latitude: row.latitude.map(|_| "3.13900001".into()),
                    ..PostcodeDraft::default()
                },
            )
            .await,
            Err(PostcodeWriteError::Invalid(_))
        ));
    }
    assert_eq!(
        geo.page_postcodes(db, &source_query).await?.entries[0].revision,
        source.revision
    );
    assert_eq!(history(db, &browser, &agent_row).await?, browser_history);

    let open_source = json!({"type":"edit-postcode","id":source_id.to_string()});
    let html = doors.browser(db, "postcodes", &[
        open_source.clone(),
        json!({"type":"filters","filters[search]":"No postcode has this name"}),
        json!({"type":"validate-postcode","postcode[admin1_code]":"MY.UNLISTED","postcode[place_name]":"Corrected import"}),
        json!({"type":"save-postcode","postcode[admin1_code]":"MY.UNLISTED","postcode[place_name]":"Corrected import"}),
    ]).await?;
    assert!(html.contains("Postcode 10478 updated."));
    let corrected_source = geo
        .page_postcodes(db, &source_query)
        .await?
        .entries
        .remove(0);
    assert_eq!(corrected_source.place_name, "Corrected import");
    assert_eq!(corrected_source.admin1_code.as_deref(), Some("UNLISTED"));
    assert_eq!(
        corrected_source.admin1_name.as_deref(),
        Some("Imported division")
    );
    let html = doors.browser(db, "postcodes", &[
        open_source.clone(),
        json!({"type":"validate-postcode","postcode[country_iso]":"SG","postcode[admin1_code]":""}),
        json!({"type":"validate-postcode","postcode[country_iso]":"MY","postcode[admin1_code]":""}),
    ]).await?;
    assert!(html.contains(
        "id=\"postcode-admin1-value\" name=\"postcode[admin1_code]\" value=\"MY.UNLISTED\""
    ));
    let html = doors
        .browser(
            db,
            "postcodes",
            &[
                open_source,
                json!({"type":"save-postcode","postcode[country_iso]":"SG"}),
            ],
        )
        .await?;
    assert!(html.contains("Postcode 10478 updated."));
    let moved = geo
        .page_postcodes(db, &source_query)
        .await?
        .entries
        .remove(0);
    assert_eq!(moved.country_iso, "SG");
    assert_eq!(moved.admin1_code, None);
    assert_eq!(moved.admin1_name, None);

    let uncoded_id: i64 = db.get().await?.query_one(
        "INSERT INTO geonames_postcodes (country_iso,postcode,place_name,admin_name1,admin_name2,admin_code2)
         VALUES ('MY','10481','Uncoded import','Imported region','Imported district','D') RETURNING id",
        &[],
    ).await?.get(0);
    let edit_uncoded = json!({"type":"edit-postcode","id":uncoded_id.to_string()});
    let html = doors.browser(db, "postcodes", &[
        edit_uncoded.clone(),
        json!({"type":"validate-postcode","postcode[place_name]":"Preserve uncoded region","postcode[admin1_code]":""}),
        json!({"type":"save-postcode","postcode[place_name]":"Preserve uncoded region","postcode[admin1_code]":""}),
    ]).await?;
    assert!(html.contains("Postcode 10481 updated."));
    let uncoded = geo
        .page_postcodes(
            db,
            &IndexQuery {
                search: Some("10481".into()),
                ..IndexQuery::default()
            },
        )
        .await?
        .entries
        .remove(0);
    assert_eq!(uncoded.admin1_name.as_deref(), Some("Imported region"));
    let html = doors
        .browser(db, "postcodes", std::slice::from_ref(&edit_uncoded))
        .await?;
    assert!(html.contains("id=\"postcode-admin1-clear\""));
    let clear = PlannedOperation {
        key: UPDATE_POSTCODE.into(),
        input: json!({"id": uncoded.id, "revision": uncoded.revision, "admin1_code": ""}),
    };
    let plan = plans.preview(db, &connection, &[clear]).await?;
    assert_eq!(plan["valid"], true, "{plan}");
    assert_eq!(
        plan["results"][0]["preview"]["result"]["target"],
        format!("Postcode MY 10481 · Preserve uncoded region (#{uncoded_id})")
    );
    let html = doors.browser(db, "postcodes", &[
        edit_uncoded,
        json!({"type":"save-postcode","postcode_admin1_cleared":"true","postcode[admin1_code]":""}),
    ]).await?;
    assert!(html.contains("Postcode 10481 updated."));
    let uncoded_history = history(db, &browser, &uncoded).await?;
    let (_, before, after) = uncoded_history.last().ok_or("missing division clear")?;
    assert_eq!(before["admin_name2"], "Imported district");
    assert_eq!(after["admin_name1"], Value::Null);
    assert_eq!(after["admin_name2"], Value::Null);
    assert_eq!(after["admin_code2"], Value::Null);

    let division_id: i64 = db
        .get()
        .await?
        .query_one("SELECT id FROM geonames_admin1 WHERE code='MY.14'", &[])
        .await?
        .get(0);
    let division_create = json!({
        "country_iso": "MY", "postcode": "10480", "place_name": place,
        "admin1_code": "MY.14", "expected_admin1_name": "Kuala Lumpur",
    });
    let division_edit = json!({
        "id": moved.id, "revision": moved.revision, "country_iso": "MY",
        "admin1_code": "MY.14", "expected_admin1_name": "Kuala Lumpur",
    });
    let create_review = doors.propose(db, CREATE, division_create.clone()).await?;
    let edit_review = doors
        .propose(db, UPDATE_POSTCODE, division_edit.clone())
        .await?;
    let mut stale_dialog = doors.mount(db, "postcodes").await?;
    doors
        .browser_event(db, &mut *stale_dialog, &json!({"type":"new-postcode"}))
        .await?;
    doors
        .browser_event(
            db,
            &mut *stale_dialog,
            &json!({"type":"validate-postcode","postcode[country_iso]":"MY"}),
        )
        .await?;
    geo.update_admin1_name(db, &browser, division_id, "Kuala Lumpur (renamed)")
        .await?;
    let mut stale_form = json!({
        "type": "validate-postcode", "postcode[country_iso]": "MY",
        "postcode[postcode]": "10482", "postcode[place_name]": "Keep the draft",
        "postcode[admin1_code]": "MY.14", "postcode[expected_admin1_name]": "Kuala Lumpur",
    });
    let html = doors
        .browser_event(db, &mut *stale_dialog, &stale_form)
        .await?;
    assert!(html.contains("Select the division again to confirm its current name."));
    assert!(html.contains("Kuala Lumpur (renamed)"));
    stale_form["type"] = "save-postcode".into();
    let html = doors
        .browser_event(db, &mut *stale_dialog, &stale_form)
        .await?;
    assert!(!html.contains("Postcode 10482 created."));
    let html = doors.browser_event(db, &mut *stale_dialog, &json!({"type":"save-postcode","postcode[admin1_code]":"MY.14","postcode[expected_admin1_name]":"Kuala Lumpur (renamed)"})).await?;
    assert!(html.contains("Postcode 10482 created."));
    for review in [create_review, edit_review] {
        assert!(matches!(
            doors.commit(db, review).await,
            Err(AgentError::PlanRejected(_))
        ));
    }
    let long_name = "é".repeat(101);
    geo.update_admin1_name(db, &browser, division_id, &long_name)
        .await?;
    for (key, mut input) in [
        (CREATE, division_create.clone()),
        (UPDATE_POSTCODE, division_edit),
    ] {
        input["expected_admin1_name"] = json!(long_name);
        let review = PlannedOperation {
            key: key.into(),
            input,
        };
        let plan = plans.preview(db, &connection, &[review]).await?;
        assert_eq!(plan["valid"], false, "{plan}");
        assert!(
            plan["results"][0]["error"]["fields"]["admin1_code"].is_array(),
            "{plan}"
        );
    }
    geo.update_admin1_name(db, &browser, division_id, "Kuala Lumpur")
        .await?;

    let johor: PostcodeIndex = serde_json::from_value(
        doors
            .agent(
                db,
                CREATE,
                json!({
                    "country_iso": "MY", "postcode": "10480", "place_name": place,
                    "admin1_code": "MY.01", "expected_admin1_name": "Johor",
                }),
            )
            .await?,
    )?;
    let thailand: PostcodeIndex = serde_json::from_value(
        doors
            .agent(
                db,
                UPDATE_POSTCODE,
                json!({
                    "id": johor.id, "revision": johor.revision, "country_iso": "TH",
                }),
            )
            .await?,
    )?;
    assert_eq!(thailand.country_iso, "TH");
    assert_eq!(thailand.admin1_code, None);
    assert_eq!(thailand.admin1_name, None);
    let reference_history: i64 = db.get().await?.query_one(
        "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type IN ('geonames_countries','geonames_admin1')",
        &[&browser.tenant()],
    ).await?.get(0);
    assert_eq!(reference_history, 0, "global names remain reference data");

    let denied_import = refresh_parity::pick(db, &doors, "FR").await?;
    let denied_create = doors.propose(db, CREATE, draft).await?;
    let denied_update = doors
        .propose(db, UPDATE_POSTCODE, update(&agent_row, "Denied place"))
        .await?;
    let mut mounted = doors.mount(db, "postcodes").await?;
    let html = doors
        .browser_event(db, &mut *mounted, &json!({"type":"new-postcode"}))
        .await?;
    assert!(html.contains("id=\"postcode-form\""));
    db.get().await?.execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,$3,false)
         ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
        &[&browser.tenant(), &browser.user(), &UPDATE],
    ).await?;
    refresh_parity::refused(db, &doors, refreshes, denied_import).await?;
    let html = doors
        .browser_event(
            db,
            &mut *mounted,
            &json!({"type":"validate-postcode","postcode[place_name]":"Denied place"}),
        )
        .await?;
    assert!(html.contains("do not have permission"));
    assert!(html.contains(">Postcodes<"));
    assert!(!html.contains("id=\"postcode-form\""));
    for (page, event, plan) in refused {
        let html = doors.browser(db, page, &[event]).await?;
        assert!(
            html.contains("do not have permission"),
            "{page} did not report denial"
        );
        assert!(matches!(
            doors.commit(db, plan).await,
            Err(AgentError::PlanRejected(_))
        ));
    }
    assert!(matches!(
        doors.commit(db, denied_create).await,
        Err(AgentError::PlanRejected(_))
    ));
    assert!(matches!(
        doors.commit(db, denied_update).await,
        Err(AgentError::PlanRejected(_))
    ));
    let html = doors
        .browser(
            db,
            "postcodes",
            &[inline(
                "save-postcode-place",
                "place_name",
                agent_row.id,
                &agent_row.revision,
                "Denied place",
            )],
        )
        .await?;
    assert!(html.contains("do not have permission"));
    let html = doors
        .browser(
            db,
            "postcodes",
            &[json!({"type":"new-postcode"}), browser_form],
        )
        .await?;
    assert!(!html.contains("Postcode 10475 created."));
    assert_eq!(geo.page_postcodes(db, &query).await?.total_entries, 2);
    assert_eq!(browser_history, history(db, &browser, &agent_row).await?);
    println!(
        "PASS: browser and AI Connect correct country, division and postcode names, create postcodes with matching operator history, and refuse stale or denied changes"
    );
    Ok(())
}
