//! See "Runtime check" in `apps/core/currency/README.md` for setup and usage.
//! The walkthrough installs fixtures and changes company and currency data
//! in tenant 1. Use a disposable database.
use bilibi_agent_api::page::{Call, PageContracts, SERVICE as PAGE_CONTRACTS};
use bilibi_currency::{
    Currencies, Date, Decimal, Places, Quote, RateInput, Refusal, Request, Share, DISPLAY_READ,
    DISPLAY_SET, SERVICE,
};
use bilibi_database::Db;
use bilibi_database::MutationBoundary;
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::Scope;
use serde_json::json;
use std::str::FromStr;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;

fn show(label: &str, value: impl std::fmt::Debug) {
    println!("{label}: {value:?}");
}
fn day(text: &str) -> Date {
    text.parse().expect("a date")
}
fn money(text: &str) -> Decimal {
    Decimal::from_str(text).expect("a number")
}
/// One conversion, printed with the rate, its date and how it was found.
async fn convert(
    currencies: &Currencies,
    client: &tokio_postgres::Client,
    scope: &Scope,
    label: &str,
    request: Request<'_>,
) -> Result<(), Error> {
    match currencies.convert(client, scope, &request).await? {
        Ok(done) => println!(
            "{label}: {} {} (rate {} on {}, {:?}, rows {:?})",
            done.amount,
            done.to,
            done.quote.rate,
            done.quote.rate_date,
            done.quote.path,
            done.quote.rate_ids
        ),
        Err(refusal) => println!(
            "{label}: refused ({}): {}",
            refusal.code(),
            refusal.message()
        ),
    }
    Ok(())
}

/// The one arithmetic every module works out money with (ADR 48), on the
/// figures that modules used to disagree about.
fn arithmetic() {
    let (ringgit, yen, dinar) = (Places::new(2), Places::new(0), Places::new(3));
    let all = |texts: &[&str]| texts.iter().map(|t| money(t)).collect::<Vec<_>>();
    println!("== money arithmetic");
    for (what, worked_out, expected) in [
        (
            "67 x 0.015",
            ringgit.line(money("67"), money("0.015")),
            "1.01",
        ),
        (
            "-67 x 0.015",
            ringgit.line(money("-67"), money("0.015")),
            "-1.01",
        ),
        ("1 x 0.5 yen", yen.line(money("1"), money("0.5")), "1"),
        (
            "1 x 1.0005 dinar",
            dinar.line(money("1"), money("1.0005")),
            "1.001",
        ),
        (
            "6 % of 1.75",
            ringgit.tax(money("1.75"), money("6")),
            "0.11",
        ),
        (
            "the last 1 of 3 returned from 10.00 after 6.67",
            ringgit.rest(
                money("10"),
                money("6.67"),
                Share {
                    done: money("3"),
                    of: money("3"),
                },
            ),
            "3.33",
        ),
        (
            "the second 1 of 3 returned from 10.00 after 3.33",
            ringgit.rest(
                money("10"),
                money("3.33"),
                Share {
                    done: money("2"),
                    of: money("3"),
                },
            ),
            "3.34",
        ),
        (
            "the first half of a -100.00 credit",
            ringgit.rest(
                money("-100"),
                money("0"),
                Share {
                    done: money("-50"),
                    of: money("-100"),
                },
            ),
            "-50.00",
        ),
        (
            "the rest of a -100.00 credit",
            ringgit.rest(
                money("-100"),
                money("-50"),
                Share {
                    done: money("-100"),
                    of: money("-100"),
                },
            ),
            "-50.00",
        ),
        (
            "1.25 at an entered rate of 4.42",
            ringgit.convert(
                money("1.25"),
                &Quote::entered(money("4.42"), day("2026-01-01")),
            ),
            "5.53",
        ),
    ] {
        assert_eq!(worked_out, Some(money(expected)), "{what}");
        println!("{what} = {expected}");
    }
    for (what, places, gross, rate, expected_net, expected_tax) in [
        ("12.00 incl. 6 %", ringgit, "12.00", "6", "11.32", "0.68"),
        ("24.50 incl. 8 %", ringgit, "24.50", "8", "22.69", "1.81"),
        ("15.00 incl. 0 %", ringgit, "15.00", "0", "15.00", "0.00"),
        ("1650 yen incl. 10 %", yen, "1650", "10", "1500", "150"),
        (
            "1.050 dinar incl. 5 %",
            dinar,
            "1.050",
            "5",
            "1.000",
            "0.050",
        ),
        (
            "-12.00 incl. 6 %",
            ringgit,
            "-12.00",
            "6",
            "-11.32",
            "-0.68",
        ),
    ] {
        let (net, tax) = places.tax_inclusive(money(gross), money(rate)).expect(what);
        assert_eq!(net, money(expected_net), "{what} net");
        assert_eq!(tax, money(expected_tax), "{what} tax");
        assert_eq!(net + tax, money(gross), "{what} sum");
        println!("{what} = {net} + {tax}");
    }
    // How the same figures are shown and typed figures are read.
    for (shown, expected) in [
        (bilibi_locale::money(money("-1234.565"), 2), "-1,234.57"),
        (bilibi_locale::money(money("-0.001"), 2), "0.00"),
        (bilibi_locale::quantity(money("1250.5000")), "1,250.5"),
        (bilibi_locale::quantity(money("-0.0000")), "0"),
        (
            bilibi_locale::grouped_decimal("-123456789012345678901234567890.5000"),
            "-123,456,789,012,345,678,901,234,567,890.5000",
        ),
        (bilibi_locale::grouped_decimal("—"), "—"),
    ] {
        assert_eq!(shown, expected);
    }
    for (typed, expected) in [
        ("1,250.00", Some("1250.00")),
        (" -12,345 ", Some("-12345")),
        ("1,25", None),
        ("12,3456", None),
        ("1.5,000", None),
    ] {
        assert_eq!(
            bilibi_locale::ungrouped(typed).as_deref(),
            expected,
            "{typed}"
        );
    }
    assert_eq!(ringgit.tax_inclusive(money("12.005"), money("6")), None);
    assert_eq!(ringgit.tax_inclusive(money("12.00"), money("-6")), None);
    for (total, weights, expected) in [
        ("100", vec!["1", "1", "1"], vec!["33.34", "33.33", "33.33"]),
        ("0.05", vec!["1", "1", "3"], vec!["0.01", "0.01", "0.03"]),
        ("-10", vec!["0", "2.5", "5"], vec!["0", "-3.33", "-6.67"]),
        // The unit left over goes to the largest remainder, not the last line.
        ("1", vec!["0.5", "1", "2"], vec!["0.14", "0.29", "0.57"]),
    ] {
        let parts = ringgit.split(money(total), &all(&weights)).expect(total);
        assert_eq!(parts, all(&expected), "{total} over {weights:?}");
        assert_eq!(parts.iter().sum::<Decimal>(), money(total));
        println!("{total} over {weights:?} = {parts:?}");
    }
    assert_eq!(ringgit.split(money("1"), &all(&["0", "0"])), None);
    assert_eq!(ringgit.split(money("1"), &[]), None);
    assert_eq!(ringgit.split(money("1.001"), &all(&["1"])), None);
    let long = Decimal::ONE / Decimal::from(3);
    let parts = ringgit.split(money("900000000000.01"), &[long, long, long]);
    assert_eq!(
        parts.map(|parts| parts.iter().sum()),
        Some(money("900000000000.01"))
    );
    assert_eq!(
        Places::UNIT_PRICE.check(money("0.0125")),
        Ok(money("0.0125"))
    );
    assert_eq!(ringgit.check(money("1.500")), Ok(money("1.50")));
    for (places, amount) in [
        (ringgit, "1.005"),
        (yen, "1.5"),
        (Places::UNIT_PRICE, "0.01255"),
    ] {
        let refused = places.check(money(amount)).expect_err(amount);
        println!("{amount}: {refused}");
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_CURRENCY_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_CURRENCY_DEMO=disposable for this walkthrough".into());
    }
    arithmetic();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35574")?;
    let currencies = app.services.get::<Currencies>(SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let grants = app
        .services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?;
    async fn login(
        db: &mut Db,
        app: &bilibi_web::App,
        email: &str,
    ) -> Result<(Scope, String), Error> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        Ok((app.security.guard(db, &login.token).await?, login.token))
    }
    let (admin, _admin_token) = login(db, &app, "admin@example.test").await?;
    let (viewer, viewer_token) = login(db, &app, "viewer@example.test").await?;
    let (other, _other_token) = login(db, &app, "manager@other.example.test").await?;
    let contracts = app.services.get::<PageContracts>(PAGE_CONTRACTS)?;
    grants.reconcile(db).await?;
    let client = db.get_mut().await?;
    // Re-runs start from the seeded list.
    client
        .batch_execute("DELETE FROM currency_rates; DELETE FROM currency_tenant_used; DELETE FROM base_settings WHERE key IN ('currency.base','currency.display')")
        .await?;
    let listed: i64 = client
        .query_one("SELECT count(*) FROM currencies", &[])
        .await?
        .get(0);
    show("ISO currencies seeded", listed);

    println!("== a person without the capability");
    {
        let mut tx = boundary
            .begin(client, viewer.mutation_context("currency.base"))
            .await?;
        show(
            "viewer sets the base MYR",
            currencies
                .set_base(&mut tx, &viewer, Some("MYR"), None)
                .await
                .map(|_| ()),
        );
        tx.rollback().await?;
    }
    {
        let mut tx = boundary
            .begin(client, viewer.mutation_context("currency.rate"))
            .await?;
        let input = RateInput {
            from: "USD".into(),
            to: "MYR".into(),
            effective_on: day("2026-10-28"),
            rate: money("4.2"),
            source_note: None,
            version: None,
        };
        show(
            "viewer adds a rate",
            currencies
                .set_rate(&mut tx, &viewer, &input)
                .await
                .map(|_| ()),
        );
        tx.rollback().await?;
    }

    println!(
        "== the administrator sets the base and enters rates; each first use marks a currency used"
    );
    {
        let mut tx = boundary
            .begin(client, admin.mutation_context("currency.setup"))
            .await?;
        show(
            "base MYR (tenant)",
            currencies
                .set_base(&mut tx, &admin, Some("MYR"), None)
                .await?
                .map(|c| c.map(|c| c.code)),
        );
        show(
            "company 2 base GBP (not used yet: the same write marks it used)",
            currencies
                .set_base(&mut tx, &admin, Some("GBP"), Some(OrganisationId::new(2)?))
                .await?
                .map(|c| c.map(|c| (c.code, c.used))),
        );
        show(
            "GBP is now used",
            currencies
                .get(tx.sql(), &admin, "GBP")
                .await?
                .map(|c| c.used),
        );
        show(
            "base HRK (withdrawn)",
            currencies
                .set_base(&mut tx, &admin, Some("HRK"), None)
                .await?
                .map(|c| c.map(|c| c.code)),
        );
        show(
            "company 2 base SGD",
            currencies
                .set_base(&mut tx, &admin, Some("SGD"), Some(OrganisationId::new(2)?))
                .await?
                .map(|c| c.map(|c| c.code)),
        );
        for (from, to, rate) in [
            ("USD", "MYR", "4.23"),
            ("SGD", "MYR", "3.31"),
            ("MYR", "JPY", "33.335"),
            ("USD", "KWD", "0.3065"),
        ] {
            let input = RateInput {
                from: from.into(),
                to: to.into(),
                effective_on: day("2026-10-28"),
                rate: money(rate),
                source_note: Some("walkthrough".into()),
                version: None,
            };
            show(
                &format!("rate {from}->{to}"),
                currencies
                    .set_rate(&mut tx, &admin, &input)
                    .await?
                    .map(|r| (r.id, r.rate.to_string())),
            );
        }
        let again = RateInput {
            from: "USD".into(),
            to: "MYR".into(),
            effective_on: day("2026-10-28"),
            rate: money("4.25"),
            source_note: None,
            version: None,
        };
        show(
            "rate USD->MYR again without a version",
            currencies
                .set_rate(&mut tx, &admin, &again)
                .await?
                .map(|r| r.id),
        );
        let zero = RateInput {
            rate: money("0"),
            ..again.clone()
        };
        show(
            "rate of zero",
            currencies
                .set_rate(&mut tx, &admin, &zero)
                .await?
                .map(|r| r.id),
        );
        tx.commit().await?;
    }
    let sql: &tokio_postgres::Client = client;
    show(
        "base (tenant)",
        currencies.base(sql, &admin, None).await?.map(|c| c.code),
    );
    show(
        "base (company 2)",
        currencies
            .base(sql, &admin, Some(OrganisationId::new(2)?))
            .await?
            .map(|c| c.code),
    );
    show(
        "base (company 3, follows the tenant)",
        currencies
            .base(sql, &admin, Some(OrganisationId::new(3)?))
            .await?
            .map(|c| c.code),
    );
    show(
        "used (listed first in every currency control)",
        currencies
            .current(sql, &admin)
            .await?
            .iter()
            .filter(|c| c.used)
            .map(|c| c.code.clone())
            .collect::<Vec<_>>(),
    );

    println!("== conversions");
    convert(
        &currencies,
        sql,
        &admin,
        "100 USD -> MYR (direct)",
        Request::new(money("100"), "USD", "MYR", day("2026-10-28")),
    )
    .await?;
    convert(
        &currencies,
        sql,
        &admin,
        "423 MYR -> USD (inverse)",
        Request::new(money("423"), "MYR", "USD", day("2026-10-28")),
    )
    .await?;
    convert(
        &currencies,
        sql,
        &admin,
        "100 SGD -> USD (via the base)",
        Request::new(money("100"), "SGD", "USD", day("2026-10-28")),
    )
    .await?;
    convert(
        &currencies,
        sql,
        &admin,
        "100 MYR -> JPY (0 places, half away from zero)",
        Request::new(money("100"), "MYR", "JPY", day("2026-10-28")),
    )
    .await?;
    convert(
        &currencies,
        sql,
        &admin,
        "10 USD -> KWD (3 places)",
        Request::new(money("10"), "USD", "KWD", day("2026-10-28")),
    )
    .await?;
    convert(
        &currencies,
        sql,
        &admin,
        "10.45 USD -> KWD unrounded",
        Request::new(money("10.45"), "USD", "KWD", day("2026-10-28")).unrounded(),
    )
    .await?;
    convert(
        &currencies,
        sql,
        &admin,
        "10.555 USD -> MYR (too many places)",
        Request::new(money("10.555"), "USD", "MYR", day("2026-10-28")),
    )
    .await?;
    convert(
        &currencies,
        sql,
        &admin,
        "100 USD -> MYR the day before the rate",
        Request::new(money("100"), "USD", "MYR", day("2026-10-27")),
    )
    .await?;
    convert(
        &currencies,
        sql,
        &admin,
        "100 USD -> MYR 13 days later (older than 7 days)",
        Request::new(money("100"), "USD", "MYR", day("2026-11-10")),
    )
    .await?;
    convert(
        &currencies,
        sql,
        &admin,
        "100 MYR -> ZZZ",
        Request::new(money("100"), "MYR", "ZZZ", day("2026-10-28")),
    )
    .await?;
    convert(
        &currencies,
        sql,
        &admin,
        "100 USD -> USD",
        Request::new(money("100"), "USD", "USD", day("2026-10-28")),
    )
    .await?;
    show(
        "100 USD to the base",
        currencies
            .convert_to_base(sql, &admin, money("100"), "USD", day("2026-10-28"))
            .await?
            .map(|c| c.amount.to_string()),
    );

    println!("== a second tenant keeps its own");
    show(
        "other tenant: used",
        currencies
            .current(sql, &other)
            .await?
            .iter()
            .filter(|c| c.used)
            .count(),
    );
    convert(
        &currencies,
        sql,
        &other,
        "other tenant: 100 USD -> MYR",
        Request::new(money("100"), "USD", "MYR", day("2026-10-28")),
    )
    .await?;
    show(
        "other tenant: 100 USD to the base",
        currencies
            .convert_to_base(sql, &other, money("100"), "USD", day("2026-10-28"))
            .await?
            .map(|c| c.amount.to_string()),
    );

    println!("== a new record checks its currency");
    {
        let mut tx = boundary
            .begin(client, admin.mutation_context("currency.check"))
            .await?;
        show(
            "check USD (used) for a new record",
            currencies
                .check(&mut tx, &admin, "USD")
                .await?
                .map(|c| (c.code, c.used)),
        );
        show(
            "check CHF (not used yet) for a new record",
            currencies
                .check(&mut tx, &admin, "CHF")
                .await?
                .map(|c| (c.code, c.used)),
        );
        show(
            "check HRK (withdrawn) for a new record",
            currencies
                .check(&mut tx, &admin, "HRK")
                .await?
                .map(|c| c.code),
        );
        show(
            "check XYZ for a new record",
            currencies
                .check(&mut tx, &admin, "XYZ")
                .await?
                .map(|c| c.code),
        );
        tx.commit().await?;
    }
    let sql: &tokio_postgres::Client = client;
    show(
        "CHF is used after the check committed",
        currencies.get(sql, &admin, "CHF").await?.map(|c| c.used),
    );

    println!("== codes a preview or a saved record holds");
    assert!(currencies.is_installed(sql).await?);
    assert_eq!(currencies.minor_units(sql, "jpy").await?, Some(0));
    assert_eq!(currencies.minor_units(sql, "HRK").await?, Some(2));
    assert_eq!(currencies.minor_units(sql, "XYZ").await?, None);
    let previewed = currencies.preview_check(sql, &admin, "nok").await?;
    assert_eq!(
        previewed.map(|c| (c.code, c.used)),
        Ok(("NOK".into(), false))
    );
    for code in ["HRK", "XYZ"] {
        assert!(currencies.preview_check(sql, &admin, code).await?.is_err());
    }
    let marked = currencies.get(sql, &admin, "NOK").await?.map(|c| c.used);
    assert_eq!(marked, Some(false), "a preview marks nothing");
    let offered = currencies.choices(sql, &admin).await?.len();
    let saved = ["MYR", "HRK", "XYZ", "HRK"].map(String::from);
    let kept = currencies
        .choices_with_saved(sql, &admin, &saved)
        .await?
        .split_off(offered)
        .into_iter()
        .map(|choice| (choice.value, choice.label))
        .collect::<Vec<_>>();
    show("kept beside the current currencies", &kept);
    assert_eq!(kept.len(), 2);
    assert_eq!(kept[0].0, "HRK");
    assert!(kept[0].1.ends_with("(Withdrawn)"));
    assert_eq!(kept[1], ("XYZ".into(), "XYZ".into()));
    convert(
        &currencies,
        sql,
        &admin,
        "100 USD -> MYR after the checks",
        Request::new(money("100"), "USD", "MYR", day("2026-10-28")),
    )
    .await?;

    println!("== per-account preferred display currency");
    // Unset by default for every account.
    if currencies.display_currency(sql, &viewer).await?.is_some() {
        return Err("expected viewer preferred display currency to start unset".into());
    }
    if currencies
        .convert_to_display(sql, &viewer, money("100"), "USD", day("2026-10-28"))
        .await?
        .is_some()
    {
        return Err("expected convert_to_display to return None when unset".into());
    }
    db.release();
    let initial = contracts
        .read(db, &viewer, DISPLAY_READ, &json!({}))
        .await?;
    if !initial["result"]["code"].is_null() {
        return Err(format!("expected null code from DISPLAY_READ, got {initial}").into());
    }
    let initial_version = initial["result"]["version"]
        .as_str()
        .ok_or("missing version from DISPLAY_READ")?
        .to_owned();
    let display_call = Call {
        scope: &viewer,
        credential: &viewer_token,
        service: "core/currency.pages",
        event: "save_display_currency",
        contract: DISPLAY_SET,
    };
    // Withdrawn and unknown codes are refused.
    if contracts
        .submit(db, &display_call, json!({"code": "HRK"}))
        .await
        .is_ok()
    {
        return Err("expected withdrawn HRK display currency to be refused".into());
    }
    if contracts
        .submit(db, &display_call, json!({"code": "ZZZ"}))
        .await
        .is_ok()
    {
        return Err("expected unknown ZZZ display currency to be refused".into());
    }
    // Any signed-in viewer (without admin.currency.view) sets their own display currency.
    let saved_eur = contracts
        .submit(
            db,
            &display_call,
            json!({"code": "EUR", "version": initial_version}),
        )
        .await?;
    if saved_eur["result"]["code"] != "EUR" {
        return Err(format!("expected EUR saved, got {saved_eur}").into());
    }
    // Stale version is refused.
    if contracts
        .submit(
            db,
            &display_call,
            json!({"code": "MYR", "version": initial_version}),
        )
        .await
        .is_ok()
    {
        return Err("expected stale version to conflict".into());
    }
    {
        let sql = db.get().await?;
        // Setting a personal display currency does not mark it used by the tenant.
        let eur = currencies
            .get(&**sql, &viewer, "EUR")
            .await?
            .ok_or("EUR missing from catalog")?;
        if eur.used {
            return Err("personal display currency must not mark EUR used by tenant".into());
        }
        // Admin's preference remains unset (per-account isolation).
        if currencies.display_currency(&**sql, &admin).await?.is_some() {
            return Err("viewer display currency leaked to admin".into());
        }
        // No EUR rate exists: convert_to_display falls back cleanly with Refusal::NoRate.
        match currencies
            .convert_to_display(&**sql, &viewer, money("100"), "USD", day("2026-10-28"))
            .await?
        {
            Some(Err(Refusal::NoRate { from, to, .. })) if from == "USD" && to == "EUR" => {}
            other => {
                return Err(format!("expected NoRate for USD->EUR, got {other:?}").into());
            }
        }
    }
    // Switch viewer to MYR where a rate exists, then verify live-rate conversion.
    let saved_myr = contracts
        .submit(db, &display_call, json!({"code": "MYR"}))
        .await?;
    let myr_version = saved_myr["result"]["version"]
        .as_str()
        .ok_or("missing version after setting MYR")?
        .to_owned();
    {
        let sql = db.get().await?;
        let converted = currencies
            .convert_to_display(&**sql, &viewer, money("100"), "USD", day("2026-10-28"))
            .await?
            .ok_or("expected Some conversion for viewer")?
            .map_err(|refusal| format!("unexpected refusal: {}", refusal.message()))?;
        show(
            "viewer display conversion (100 USD -> preferred MYR)",
            (&converted.amount, &converted.to, converted.quote.path),
        );
        if converted.to != "MYR" || converted.amount != money("423.00") {
            return Err(format!("unexpected conversion result: {converted:?}").into());
        }
    }
    // Clear preference with version (same path as My settings -> Customisations restore).
    let cleared = contracts
        .submit(db, &display_call, json!({"version": myr_version}))
        .await?;
    if !cleared["result"]["code"].is_null() {
        return Err(format!("expected null code after clearing, got {cleared}").into());
    }
    {
        let sql = db.get().await?;
        if currencies
            .display_currency(&**sql, &viewer)
            .await?
            .is_some()
        {
            return Err("expected viewer display currency to be None after clear".into());
        }
    }
    // Exercise the page with repeated, inherited and archived bases. The
    // last company is outside the page: its bad setting must not be decoded.
    let pages = app
        .services
        .get::<bilibi_ui::page::PageService<Scope, bilibi_database::Error>>(
            "core/currency.pages",
        )?;
    db.get().await?.batch_execute(
        "INSERT INTO companies(id,tenant_id,name,code,status)
         SELECT n,1,'Extra '||n,'extra_'||n,'active' FROM generate_series(101,139) n ON CONFLICT DO NOTHING;
         UPDATE companies SET status='archived' WHERE tenant_id=1 AND id=3;
         UPDATE companies SET legal_name='Invisible Holdings', email='hidden-mail@example.test',
                              jurisdiction='ZZ' WHERE tenant_id=1 AND id=139;
         INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted)
         VALUES ('currency.base',1,'company',1,to_jsonb('SGD'::text),false),
                ('currency.base',1,'company',3,to_jsonb('HRK'::text),false),
                ('currency.base',1,'company',100,'123',false),
                ('currency.base',1,'company',999,'123',false),
                ('currency.base',1,'company',139,'123',false);"
    ).await?;
    let settings = app
        .services
        .get::<bilibi_settings::Settings>("base/settings.store")?;
    let ids = [
        OrganisationId::new(2)?,
        OrganisationId::new(100)?,
        OrganisationId::new(999)?,
    ];
    let values = settings
        .company_values_for(&**db.get().await?, &admin, bilibi_currency::BASE_KEY, &ids)
        .await?;
    if values != vec![(2, json!("SGD"))] {
        return Err("a missing or foreign company supplied a base".into());
    }
    let empty = Default::default();
    let first = std::collections::HashMap::from([("company_per_page".into(), "100".into())]);
    let html = pages
        .0
        .render(bilibi_ui::page::PageRequest {
            operation: "currencies",
            scope: Some(&admin),
            path: &empty,
            query: &first,
            body: &[],
            framed: false,
            db,
        })
        .await?
        .html;
    for (id, code, editable) in [
        (1, "SGD", true),
        (2, "SGD", true),
        (3, "HRK", false),
        (4, "", true),
    ] {
        let field = html
            .split_once(&format!("id=\"currency-company-{id}\""))
            .and_then(|(_, rest)| rest.split_once('>'))
            .ok_or("missing company currency")?
            .0;
        if !field.contains(&format!("data-value=\"{code}\""))
            || !field.contains(&format!("data-editable=\"{editable}\""))
        {
            return Err(format!("wrong currency or edit permission for company {id}").into());
        }
    }
    if html.matches("id=\"currency-company-fact-").count() != 100
        || html.contains("Private other-tenant company")
    {
        return Err("unexpected company currency list".into());
    }
    // Give the 101st company a valid override before visiting its page.
    db.get()
        .await?
        .execute(
            "UPDATE base_settings SET value=to_jsonb('USD'::text)
         WHERE tenant_id=1 AND scope_type='company' AND scope_id=139 AND key='currency.base'",
            &[],
        )
        .await?;
    for (key, value, expected_rows) in [
        ("company_page", "5", 1),
        ("company_search", "Extra 139", 1),
        ("company_search", "extra_139", 0),
        ("company_search", "Invisible Holdings", 0),
        ("company_search", "hidden-mail@example.test", 0),
        ("company_search", "ZZ", 0),
    ] {
        let query = std::collections::HashMap::from([(key.to_owned(), value.to_owned())]);
        let html = pages
            .0
            .render(bilibi_ui::page::PageRequest {
                operation: "currencies",
                scope: Some(&admin),
                path: &empty,
                query: &query,
                body: &[],
                framed: false,
                db,
            })
            .await?
            .html;
        if html.matches("id=\"currency-company-fact-").count() != expected_rows {
            return Err(format!("wrong company row count for {key}={value}").into());
        }
        if expected_rows == 0 {
            if !html.contains("No matching companies") {
                return Err(format!("missing empty state for {key}={value}").into());
            }
            continue;
        }
        let field = html
            .split_once("id=\"currency-company-139\"")
            .and_then(|(_, rest)| rest.split_once('>'))
            .ok_or("company 101 is unreachable")?
            .0;
        if !field.contains("data-value=\"USD\"") || !field.contains("data-editable=\"true\"") {
            return Err(format!("wrong company currency for {key}").into());
        }
    }
    Ok(())
}
