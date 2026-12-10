//! Deterministic inspectable contract specimen, not a persisted fixture or test.
//! It holds both of the module's database-free contracts: the contact specimen
//! printed below, and the default-code cases (from the former
//! `default-code-contract` example), which assert and print nothing.
use bilibi_party::{
    default_code, Affiliation, AffiliationId, AffiliationInput, CodeKind, EffectiveDates,
    OrganisationId, PartyId, Person, PersonId, PersonInput, PersonKind, Relationship,
    RelationshipId, RelationshipInput, RelationshipRoleId, OWNERSHIP,
};
use serde_json::json;

fn default_codes() {
    let cases = [
        ("Person (M)", CodeKind::Person, "person_m"),
        ("Al Pacino", CodeKind::Person, "al_pacino"),
        ("So Ji Sub", CodeKind::Person, "so_ji_sub"),
        ("Muhammad Hafiz bin Ismail", CodeKind::Person, "muhammad"),
        ("Kamala a/p Muthu", CodeKind::Person, "kamala_muthu"),
        (
            "PONG CODAN RUBBER (M) SDN. BHD.",
            CodeKind::Company,
            "pong_codan",
        ),
        ("Scicom (MSC) Berhad", CodeKind::Company, "scicom_msc"),
        (
            "The Co-operative Group Limited",
            CodeKind::Company,
            "the_co",
        ),
        ("ACME(M) SDN.BHD.", CodeKind::Company, "acme"),
        ("ACME SDN-BHD", CodeKind::Company, "acme"),
        ("Acme GmbH", CodeKind::Company, "acme"),
        ("PricewaterhouseCoopers", CodeKind::Company, "pricewaterho"),
        ("PricewaterhouseCoopers", CodeKind::Person, "pricewaterho"),
    ];

    for (name, kind, expected) in cases {
        assert_eq!(default_code(name, kind, 1), expected, "{name}");
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    default_codes();
    let person_id = PersonId::new(701)?;
    let own = OrganisationId::new(1)?;
    let vendor = OrganisationId::new(2)?;
    let other = OrganisationId::new(3)?;
    let dates = EffectiveDates::new(Some("2026-10-14".to_owned().try_into()?), None)?;
    let person = Person {
        code: "morgan_contact".into(),
        id: person_id,
        version: 1,
        identity: PersonInput {
            name: "Morgan Contact".into(),
            kind: PersonKind::Human,
            email: None,
            phone: None,
        },
    };
    let affiliations = [(801, vendor, "Sales director"), (802, other, "Adviser")]
        .into_iter()
        .map(|(id, organisation_id, title)| {
            Ok(Affiliation {
                id: AffiliationId::new(id)?,
                version: 1,
                affiliation: AffiliationInput {
                    person_id,
                    organisation_id,
                    title: Some(title.into()),
                    work_email: Some("morgan@example.test".into()),
                    work_phone: Some("+60 12 345 6789".into()),
                    dates: dates.clone(),
                },
            })
        })
        .collect::<Result<Vec<_>, bilibi_party_ids::InvalidId>>()?;
    let relationships = [(901, 501), (902, 502)]
        .into_iter()
        .map(|(id, role_id)| {
            Ok(Relationship {
                id: RelationshipId::new(id)?,
                version: 1,
                relationship: RelationshipInput {
                    source_organisation_id: own,
                    target: PartyId::Organisation(vendor),
                    role_id: RelationshipRoleId::new(role_id)?,
                    dates: dates.clone(),
                },
            })
        })
        .collect::<Result<Vec<_>, bilibi_party_ids::InvalidId>>()?;
    let owners: Vec<_> = OWNERSHIP
        .iter()
        .map(|owner| {
            json!({
                "entity": owner.entity, "module": owner.module,
                "table": owner.table, "operation_prefix": owner.operation_prefix,
            })
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "specimen_only": true,
            "people_installed": false,
            "person": person,
            "affiliations": affiliations,
            "roles": [
                {"id": 501, "code": "vendor", "name": "Vendor", "inverse_name": "Customer"},
                {"id": 502, "code": "customer", "name": "Customer", "inverse_name": "Vendor"}
            ],
            "relationships": relationships,
            "person_relationship_target": PartyId::Person(person_id),
            "owners": owners,
        }))?
    );
    Ok(())
}
