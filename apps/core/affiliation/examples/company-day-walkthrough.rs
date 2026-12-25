//! A business date is the company's local day, whatever zone the database
//! server or the process runs in. Every check runs in a zone whose date
//! differs from the UTC date right now, so one that reads the UTC day fails:
//! the shared `company_today` and the dated rules that decide sign-in, role
//! access and trading relationships.
use bilibi_affiliation::{identity, AffiliationId, AffiliationService, OrganisationId};
use bilibi_datetime::{company_today, company_zone, TIMEZONE_KEY};
use bilibi_party::{PartyId, RelationshipRoleId};
use bilibi_person::ContactAddress;
use bilibi_search::Search;
use jiff::{civil::Date, tz::TimeZone, Timestamp, ToSpan};
use serde_json::json;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
type Failure = Box<dyn std::error::Error>;

fn check(ok: bool, what: &str) -> Result<(), Failure> {
    if !ok {
        return Err(format!("FAIL {what}").into());
    }
    println!("ok {what}");
    Ok(())
}

/// The zone row a settings page stores.
async fn set_zone(
    admin: &bilibi_walkthrough_fixture::Checking,
    (scope, id): (&str, i64),
    zone: &str,
) -> Result<(), Failure> {
    admin
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES($1,1,$2,$3,$4,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
            &[&TIMEZONE_KEY, &scope, &id, &json!(zone)],
        )
        .await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    let url = std::env::var("DATABASE_URL")?;
    let admin = bilibi_walkthrough_fixture::checking().await?;
    // The database server of a site set up in Malaysia.
    admin
        .batch_execute(
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET timezone TO ''Asia/Kuala_Lumpur''', current_database()); END $$",
        )
        .await?;
    let pool = bilibi_database_pool::pool(&url)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35582")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope = app.security.guard(db, &login.token).await?;

    // One of these is always on another date than UTC.
    let now = Timestamp::now();
    let utc = now.to_zoned(TimeZone::UTC).date();
    let away = if now.to_zoned(TimeZone::UTC).hour() >= 11 {
        "Pacific/Kiritimati"
    } else {
        "Pacific/Pago_Pago"
    };
    let day: Date = now.in_tz(away)?.date();
    check(
        day != utc,
        &format!("{away} is on {day} while UTC is on {utc}"),
    )?;

    let (first, second, third) = (
        OrganisationId::new(1)?,
        OrganisationId::new(2)?,
        OrganisationId::new(3)?,
    );
    set_zone(&admin, ("tenant", 1), away).await?;
    set_zone(&admin, ("company", 2), "Etc/UTC").await?;
    set_zone(&admin, ("company", 3), "Mars/Olympus_Mons").await?;
    {
        let client = db.get().await?;
        let client: &tokio_postgres::Client = client;
        check(
            company_today(client, &scope, Some(first)).await? == day
                && company_today(client, &scope, None).await? == day,
            "a company without a zone of its own is on its tenant's day",
        )?;
        check(
            company_today(client, &scope, Some(second)).await? == utc,
            "a company with its own zone is on its own day",
        )?;
        check(
            company_today(client, &scope, Some(third)).await? == day,
            "a zone the database does not know is passed over",
        )?;
        let zone = company_zone(client, &scope, Some(first)).await?;
        check(
            now.to_zoned(zone).date() == day,
            "an instant is dated in the company's zone",
        )?;
    }

    // Starts today or ended yesterday, by the company's calendar.
    let (today, yesterday, tomorrow) = (
        day.to_string(),
        day.checked_sub(1.day())?.to_string(),
        day.checked_add(1.day())?.to_string(),
    );
    let affiliation = async |from: Option<&str>,
                             to: Option<&str>|
           -> Result<AffiliationId, Failure> {
        let id: i64 = admin
            .query_one(
                "INSERT INTO person_affiliations(tenant_id,person_id,organisation_id,effective_from,effective_to) SELECT 1,id,4,$1::text::date,$2::text::date FROM persons WHERE tenant_id=1 ORDER BY id LIMIT 1 RETURNING id",
                &[&from, &to],
            )
            .await?
            .get(0);
        Ok(AffiliationId::new(id)?)
    };
    for (from, to, expected, what) in [
        (
            Some(&today),
            None,
            true,
            "a contact added from today can sign in today",
        ),
        (
            None,
            Some(&today),
            true,
            "a contact who ends today can still sign in",
        ),
        (
            None,
            Some(&yesterday),
            false,
            "a contact who ended yesterday cannot",
        ),
        (
            Some(&tomorrow),
            None,
            false,
            "a contact from tomorrow cannot yet",
        ),
    ] {
        let id = affiliation(from.map(String::as_str), to.map(String::as_str)).await?;
        let client = db.get().await?;
        check(identity::current(&**client, 1, id).await? == expected, what)?;
    }

    let holds = async |from: Option<&str>, until: Option<&str>| -> Result<bool, Failure> {
        admin
            .batch_execute(
                "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=7 AND role_id=3",
            )
            .await?;
        admin
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id,valid_from,valid_until) VALUES(1,7,3,1,$1::text::date,$2::text::date)",
                &[&from, &until],
            )
            .await?;
        Ok(admin
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM authz_roles_for(1,7,1) WHERE role_id=3)",
                &[],
            )
            .await?
            .get(0))
    };
    check(
        holds(Some(&today), None).await?,
        "a role given from today works today",
    )?;
    check(
        !holds(Some(&tomorrow), None).await?,
        "a role given from tomorrow does not work yet",
    )?;
    check(
        !holds(None, Some(&yesterday)).await?,
        "a role given until yesterday has ended",
    )?;

    let role: i64 = admin
        .query_one(
            "SELECT id FROM company_relationship_roles WHERE tenant_id=1 AND code='customer'",
            &[],
        )
        .await?
        .get(0);
    admin
        .execute(
            "INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id,effective_from) VALUES(1,1,5,$1,$2::text::date),(1,1,6,$1,$3::text::date)",
            &[&role, &today, &tomorrow],
        )
        .await?;
    let role = RelationshipRoleId::new(role)?;
    for (target, expected, what) in [
        (5, true, "a customer from today is a customer today"),
        (6, false, "a customer from tomorrow is not one yet"),
    ] {
        let client = db.get().await?;
        let found = bilibi_company::current_relationship(
            &**client,
            &scope,
            first,
            PartyId::Organisation(OrganisationId::new(target)?),
            role,
        )
        .await?;
        check(found.is_some() == expected, what)?;
    }
    // One day long, on the day of company 2, which its tenant is not on.
    let person: i64 = admin
        .query_one(
            "INSERT INTO persons(tenant_id,code,name,kind) VALUES(1,'company_day','Zephyrine Companyday','human') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    let id: i64 = admin
        .query_one(
            "INSERT INTO person_affiliations(tenant_id,person_id,organisation_id,title,work_email,effective_from,effective_to) VALUES(1,$1,2,'Company Day Lead','company.day@example.test',$2::text::date,$2::text::date) RETURNING id",
            &[&person, &utc.to_string()],
        )
        .await?
        .get(0);
    let id = AffiliationId::new(id)?;
    check(
        identity::current(&**db.get().await?, 1, id).await?,
        "a contact can sign in on the company's day, not the tenant's",
    )?;
    let login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin_scope = app.security.guard(db, &login.token).await?;
    let found = app
        .services
        .get::<AffiliationService>(bilibi_affiliation::SERVICE)?
        .match_contact_in(
            &**db.get().await?,
            &admin_scope,
            &ContactAddress::Email("company.day@example.test".into()),
            10,
        )
        .await?;
    check(
        found.entries.iter().any(|entry| entry.affiliation == id),
        "the work contact match reads the company's day",
    )?;
    let hits = app
        .services
        .get::<Search>(bilibi_search::SERVICE)?
        .find(db, &admin_scope, "Zephyrine", Some("persons"), 1, 20)
        .await?
        .hits;
    check(
        hits.iter().any(|hit| {
            hit.id == person.to_string() && hit.detail.iter().any(|d| d == "Company Day Lead")
        }),
        "contact search reads the company's day",
    )?;
    println!("company days hold on a server in another zone");
    Ok(())
}
