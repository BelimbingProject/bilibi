//! The Company record page (`/companies/{id}`), organized into addressable tabs.
use super::detail_facts::{
    activities_fact, contributed_facts, custom_facts, restricted, text_fact, FactContext,
};
use super::detail_tabs::{
    administration_tab, departments_card, detail_modal, subsidiaries_card, AdminContext,
    AllowedPanel,
};
use super::fields;
use super::views::{
    back, badge, choice, custom_references, options, page, parent_pill, render, time_zone_fact,
    CustomPickers, MutedValue, ParentPicker, ZonePicker, PARENT_FORM,
};
use super::Pending;
use crate::Company;
use askama::Template;
use bilibi_database::{Db, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{page::PanelSpec, *};
use serde_json::Value;
use std::collections::HashMap;
use tokio_postgres::GenericClient;

pub(super) const DEFAULT_TAB: &str = "overview";

pub(super) fn parse_tab(values: &HashMap<String, String>) -> String {
    match values.get("tab").map(String::as_str) {
        Some("structure") => "structure".into(),
        Some("people") => "people".into(),
        Some("activity") => "activity".into(),
        Some("administration") => "administration".into(),
        _ => DEFAULT_TAB.into(),
    }
}

#[derive(Template)]
#[template(path = "detail.html")]
struct DetailBody {
    id: i64,
    header: Html,
    sections: Html,
    modal: Html,
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::stack(parts=parts, wide=true) %}{% endcall %}"#,
    ext = "html"
)]
struct WideStack<'a> {
    parts: &'a [Html],
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::narrowing(id="company-parent-chain", label="Parent hierarchy", lead="Part of", parts=parts) %}{% endcall %}"#,
    ext = "html"
)]
struct ParentHierarchy<'a> {
    parts: &'a [Html],
}

fn relationships_spec(id: i64) -> PanelSpec {
    PanelSpec {
        id: "company-relationships".into(),
        embed: "company.relationships".into(),
        path: [
            ("panel".into(), "company-relationships".into()),
            ("kind".into(), "organisation".into()),
            ("id".into(), id.to_string()),
        ]
        .into(),
        query: HashMap::new(),
    }
}

fn history_spec(id: i64) -> PanelSpec {
    PanelSpec {
        id: "company-record-history".into(),
        embed: "audit.record-history".into(),
        path: [
            ("panel".into(), "company-record-history".into()),
            ("kinds".into(), "company".into()),
            ("id".into(), id.to_string()),
        ]
        .into(),
        query: HashMap::new(),
    }
}

const KNOWN_SLOTS: [&str; 6] = [
    "company.addresses",
    "company.desks",
    "company.affiliations",
    "company.activities",
    "company.documents",
    "company.administration.sso",
];

fn find_panel(allowed: &[AllowedPanel], slot: &str) -> Option<PanelSpec> {
    allowed
        .iter()
        .find(|panel| panel.slot == slot)
        .map(|panel| panel.spec.clone())
}

async fn can_open_settings(
    service: &crate::CompanyService,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    id: i64,
    can_target: bool,
) -> Result<bool> {
    let Ok(org_id) = bilibi_party_ids::OrganisationId::new(id) else {
        return Ok(false);
    };
    if !bilibi_settings_editor::may_open_company(
        client,
        &service.settings,
        &service.proofs,
        scope,
        org_id,
    )
    .await?
    {
        return Ok(false);
    }
    if bilibi_authz::holds_proof(client, scope, bilibi_settings_editor::GLOBAL_MANAGE).await?
        && bilibi_tenancy::prove_operator(client, scope).await.is_ok()
    {
        return Ok(can_target);
    }
    Ok(true)
}

pub(super) struct DetailState<'a> {
    pub service: &'a crate::CompanyService,
    pub tab: &'a str,
    pub history: bool,
    pub allowed_panels: &'a [AllowedPanel],
    pub facts: &'a [bilibi_ports::RecordFactValue],
    pub statuses: &'a CommitStates,
    pub pending: Option<&'a Pending>,
    pub notice: Option<&'a (StatusKind, String)>,
    pub pending_activity: Option<&'a (String, i64)>,
    pub departments_columns: &'a mut ListColumns,
    pub children_columns: &'a mut ListColumns,
    pub workspace: bool,
    pub display: &'a bilibi_datetime::DisplayContext,
    pub zone: ZonePicker<'a>,
    pub parent: ParentPicker<'a>,
    pub custom: &'a CustomPickers,
}

pub(super) struct DetailOutput {
    pub html: String,
    pub active_tab: String,
    pub mounted_panels: Vec<PanelSpec>,
}

pub(super) async fn detail(
    db: &mut Db,
    scope: &Scope,
    id: i64,
    picklists: &bilibi_picklists::PickLists,
    state: DetailState<'_>,
) -> Result<DetailOutput> {
    let DetailState {
        service,
        tab: requested_tab,
        history,
        allowed_panels,
        facts: key_facts,
        statuses,
        pending,
        notice,
        pending_activity,
        departments_columns,
        children_columns,
        workspace,
        display,
        zone,
        parent,
        custom,
    } = state;
    let (company, masked) = {
        let connection = db.get().await?;
        crate::detail(&**connection, scope, id).await?
    };
    let (
        hierarchy,
        primary,
        refusal,
        editable,
        can_create,
        settings_allowed,
        can_target,
        can_change_parent,
        can_add_subsidiary,
    ) = {
        let connection = db.get().await?;
        let client = &**connection;
        let can_tenant_wide = crate::organisation::reaches_tenant(client, scope).await?;
        let can_target =
            crate::organisation::reaches_without_tenant_wide(scope, id) || can_tenant_wide;
        let can_update = bilibi_authz::holds_proof(client, scope, crate::UPDATE).await?;
        let editable = can_update
            && !company.archived()
            && crate::may_change_record(client, scope, id).await?;
        let own = crate::setup::tenant_own(client, scope).await?;
        let in_tenant_own = own.contains(&id);
        let parent_in_tenant_own = company
            .parent_id
            .is_some_and(|parent| own.contains(&parent));
        let can_change_parent = (!in_tenant_own && !parent_in_tenant_own) || can_tenant_wide;
        let can_add_subsidiary = !in_tenant_own || can_tenant_wide;
        let can_create = bilibi_authz::holds(client, scope, crate::CREATE).await?;
        let hierarchy = crate::hierarchy::hierarchy(client, scope, id).await?;
        let primary = crate::primary::is_primary(client, scope, id).await?;
        let settings_allowed = can_open_settings(service, client, scope, id, can_target).await?;
        // Someone who edits companies is told why this one is read-only.
        let refusal = if can_update && !editable && !company.archived() {
            Some(crate::record_refusal(client, scope, id).await?)
        } else {
            None
        };
        (
            hierarchy,
            primary,
            refusal,
            editable,
            can_create,
            settings_allowed,
            can_target,
            can_change_parent,
            can_add_subsidiary,
        )
    };

    let has_people = find_panel(allowed_panels, "company.desks").is_some();
    let has_activity = find_panel(allowed_panels, "company.activities").is_some()
        || find_panel(allowed_panels, "company.documents").is_some();
    let sso_panel = (!company.archived() && can_target)
        .then(|| find_panel(allowed_panels, "company.administration.sso"))
        .flatten();

    let mut available_tabs: Vec<(&str, &str)> =
        vec![("overview", "Overview"), ("structure", "Structure")];
    if has_people {
        available_tabs.push(("people", "Access"));
    }
    if has_activity {
        available_tabs.push(("activity", "Activity and documents"));
    }
    available_tabs.push(("administration", "Administration"));
    let active_tab = if available_tabs.iter().any(|(key, _)| *key == requested_tab) {
        requested_tab.to_owned()
    } else {
        DEFAULT_TAB.to_owned()
    };

    let mut title_actions = badge(&company.status)?;
    if primary {
        title_actions.push(&render(&Badge {
            kind: BadgeKind::Neutral,
            dot: false,
            class: "",
            body: Html::text("Primary"),
        })?);
    }
    // A customer is named by what it is or where it is, never its code.
    let legal_type_name = match company.legal_entity_type_id {
        Some(type_id) => {
            let connection = db.get().await?;
            connection
                .query_opt(
                    "SELECT name FROM company_legal_entity_types WHERE id=$1",
                    &[&type_id],
                )
                .await?
                .map(|row| row.get::<_, String>(0))
        }
        None => None,
    };
    let subtitle = legal_type_name.unwrap_or_default();
    let mut header_actions = Html::EMPTY;
    let mut mounted_panels = Vec::new();
    if history {
        header_actions.push(&render(&LivePanelAnchor {
            id: "company-record-history",
        })?);
        mounted_panels.push(history_spec(id));
    }
    header_actions.push(&back("company-back")?);
    let header = render(&Header {
        title_actions,
        title: Html::text(&company.name),
        subtitle: &subtitle,
        actions: header_actions,
    })?;

    let mut sections = Vec::new();
    if let Some((kind, text)) = notice {
        let mut flash = NO_FLASH;
        match kind {
            StatusKind::Success => flash.success = text,
            StatusKind::Warning => flash.warning = text,
            StatusKind::Info => flash.info = text,
            StatusKind::Error => flash.error = text,
        }
        sections.push(render(&FlashGroup {
            id: "company-detail-flash",
            flash,
        })?);
    }
    if company.archived() {
        sections.push(render(&Alert {
            kind: StatusKind::Warning,
            id: "company-archive-notice",
            class: "",
            body: Html::text("This company is archived and read-only. Archiving is final."),
        })?);
    }
    if let Some(refusal) = refusal {
        sections.push(render(&Alert {
            kind: StatusKind::Info,
            id: "company-read-only-notice",
            class: "",
            body: Html::text(refusal),
        })?);
    }
    if !hierarchy.ancestors.is_empty() {
        sections.push(parent_chain(&hierarchy)?);
    }
    // Our own structure counts already appear on the Subsidiaries and Departments
    // headings under Structure; keep the page's Key facts strip focused on the
    // company's contact details and contributed record facts.
    let overview_facts: Vec<_> = key_facts
        .iter()
        .filter(|fact| !matches!(fact.label.as_str(), "Sub-companies" | "Departments"))
        .collect();
    let mut overview_items = Vec::new();
    // A phone saved before the phone rule may not be one: shown, not dialled.
    if !masked.contains("phone") && !company.phone.trim().is_empty() {
        overview_items.push(if bilibi_person::phone_shaped(&company.phone) {
            StatItem::link(
                "Phone",
                &company.phone,
                format!("tel:{}", company.phone.replace(' ', "")),
            )
        } else {
            StatItem::text("Phone", &company.phone)
        });
    }
    if !masked.contains("email") && !company.email.trim().is_empty() {
        overview_items.push(StatItem::link(
            "Email",
            &company.email,
            format!("mailto:{}", company.email),
        ));
    }
    overview_items.extend(
        overview_facts
            .iter()
            .map(|fact| StatItem::text(&fact.label, &fact.value)),
    );
    if !overview_items.is_empty() {
        sections.push(render(&RecordFacts {
            id: "company-key-facts",
            items: overview_items,
        })?);
    }

    let base_path = format!("/companies/{id}");
    let tab_links: Vec<(String, String, &str, &str)> = available_tabs
        .iter()
        .map(|(key, label)| {
            let mut query = HashMap::new();
            if *key != DEFAULT_TAB {
                query.insert("tab".into(), (*key).into());
            }
            (
                format!("company-tab-{key}"),
                params::address(&base_path, &query),
                *key,
                *label,
            )
        })
        .collect();
    sections.push(render(&Tabs {
        id: "company-tabs",
        label: "Company sections",
        class: "",
        tabs: tab_links
            .iter()
            .map(|(dom, href, key, label)| Tab {
                id: dom,
                ..Tab::patch(href, label, active_tab == *key)
            })
            .collect(),
    })?);

    match active_tab.as_str() {
        "overview" => {
            // Who to talk to comes first, before our own record keeping.
            if let Some(panel) = find_panel(allowed_panels, "company.affiliations") {
                sections.push(render(&LivePanelAnchor { id: &panel.id })?);
                mounted_panels.push(panel);
            }
            overview_tab(
                db,
                scope,
                OverviewContext {
                    service,
                    company: &company,
                    masked: &masked,
                    picklists,
                    editable,
                    parent_editable: editable && can_change_parent,
                    zone_editable: editable && can_target,
                    workspace,
                    display,
                    statuses,
                    zone: &zone,
                    parent,
                    custom,
                    allowed_panels,
                },
                &mut sections,
                &mut mounted_panels,
            )
            .await?;
        }
        "structure" => {
            sections.push(
                subsidiaries_card(
                    db,
                    scope,
                    &company,
                    &masked,
                    can_create && editable && can_add_subsidiary,
                    workspace,
                    children_columns,
                )
                .await?,
            );
            sections.push(departments_card(db, scope, id, editable, departments_columns).await?);
            let rel = relationships_spec(id);
            sections.push(render(&LivePanelAnchor { id: &rel.id })?);
            mounted_panels.push(rel);
        }
        "people" => {
            if let Some(panel) = find_panel(allowed_panels, "company.desks") {
                sections.push(render(&LivePanelAnchor { id: &panel.id })?);
                mounted_panels.push(panel);
            }
        }
        "activity" => {
            for slot in ["company.activities", "company.documents"] {
                if let Some(panel) = find_panel(allowed_panels, slot) {
                    sections.push(render(&LivePanelAnchor { id: &panel.id })?);
                    mounted_panels.push(panel);
                }
            }
        }
        "administration" => {
            administration_tab(
                scope,
                AdminContext {
                    company: &company,
                    primary,
                    editable,
                    settings_allowed,
                    sso_panel,
                },
                &mut sections,
                &mut mounted_panels,
            )?;
        }
        _ => {}
    }

    let modal = detail_modal(&company, pending_activity, pending)?;
    let html = page(
        "company-detail-page",
        PageVariant::Detail,
        render(&DetailBody {
            id,
            header,
            sections: render(&WideStack { parts: &sections })?,
            modal,
        })?,
    )?;
    Ok(DetailOutput {
        html,
        active_tab,
        mounted_panels,
    })
}

fn parent_chain(hierarchy: &crate::Hierarchy) -> Result<Html> {
    let mut parts = Vec::new();
    if let Some(higher) = hierarchy.ancestors.first().map(|node| node.level - 1) {
        if higher > 0 {
            parts.push(render(&MutedValue {
                text: &format!(
                    "… {higher} higher level{} /",
                    if higher == 1 { "" } else { "s" }
                ),
            })?);
        }
    }
    for (index, node) in hierarchy.ancestors.iter().enumerate() {
        if index > 0 {
            parts.push(render(&MutedValue { text: "/" })?);
        }
        parts.push(render(&ActionLink {
            id: &format!("company-ancestor-{}", node.id),
            href: &format!("/companies/{}", node.id),
            title: &node.name,
            body: Html::text(&node.name),
            ..ActionLink::default()
        })?);
    }
    render(&ParentHierarchy { parts: &parts })
}

struct OverviewContext<'a> {
    service: &'a crate::CompanyService,
    company: &'a Company,
    masked: &'a std::collections::HashSet<String>,
    picklists: &'a bilibi_picklists::PickLists,
    editable: bool,
    parent_editable: bool,
    zone_editable: bool,
    workspace: bool,
    display: &'a bilibi_datetime::DisplayContext,
    statuses: &'a CommitStates,
    zone: &'a ZonePicker<'a>,
    parent: ParentPicker<'a>,
    custom: &'a CustomPickers,
    allowed_panels: &'a [AllowedPanel],
}

async fn overview_tab(
    db: &mut Db,
    scope: &Scope,
    ctx: OverviewContext<'_>,
    sections: &mut Vec<Html>,
    mounted_panels: &mut Vec<PanelSpec>,
) -> Result<()> {
    let OverviewContext {
        service,
        company,
        masked,
        picklists,
        editable,
        parent_editable,
        zone_editable,
        workspace,
        display,
        statuses,
        zone,
        parent,
        custom,
        allowed_panels,
    } = ctx;
    let id = company.id;
    let (custom_defs, held) = {
        let connection = db.get().await?;
        let client = &**connection;
        let defs = crate::field_contributions::custom_fields()?
            .active(
                client,
                scope,
                crate::field_contributions::CUSTOM_RECORD_TYPE,
            )
            .await?;
        let held = crate::field_contributions::custom_read(client, scope, &[id])
            .await?
            .remove(&id)
            .unwrap_or_default();
        (defs, held)
    };
    let named =
        custom_references(db, scope, &custom_defs.iter().collect::<Vec<_>>(), &[&held]).await?;
    let connection = db.get().await?;
    let client = &**connection;
    let words = bilibi_grid::RecordWords::load(client, scope, "companies").await?;
    let opts = options(client, false).await?;
    let logo_url = service
        .identity_image_urls(client, scope, &[id])
        .await
        .remove(&id);

    let mut identity_facts = Vec::new();
    for (name, value) in [
        ("name", company.name.as_str()),
        ("code", company.code.as_str()),
        ("legal_name", company.legal_name.as_deref().unwrap_or("")),
    ] {
        identity_facts.push(Fact {
            title: words.get(&fields::get(name)),
            id: "",
            value: text_fact(
                &words,
                company,
                name,
                value,
                editable,
                false,
                statuses.get(name),
            )?,
        });
    }
    let current_parent = match company.parent_id {
        Some(parent_id) => client
            .query_opt(
                "SELECT COALESCE(NULLIF(btrim(name),''),COALESCE(legal_name,'')) FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                &[&scope.tenant(), &parent_id],
            )
            .await?
            .map(|row| (parent_id, row.get::<_, String>(0))),
        None => None,
    };
    let parent_label = words.get(&fields::PARENT_ID);
    let parent_display = match &current_parent {
        Some((_, name)) if parent_editable => Html::text(name),
        Some((parent_id, name)) => render(&parent_pill(*parent_id, name, true, workspace))?,
        None => render(&MutedValue { text: "—" })?,
    };
    identity_facts.push(Fact {
        title: parent_label,
        id: "detail-parent",
        value: render(&InlinePicker {
            id: "company-parent".into(),
            label: parent_label.into(),
            form_id: "company-parent-form".into(),
            search_name: format!("{PARENT_FORM}[parent_search]"),
            display: parent_display,
            editable: parent_editable,
            editing: parent.changing,
            query: parent.query.into(),
            placeholder: current_parent
                .as_ref()
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| "None".into()),
            selected: current_parent
                .as_ref()
                .map(|(parent_id, _)| format!("company:{parent_id}"))
                .unwrap_or_default(),
            hits: parent.hits,
            open_event: "change_parent".into(),
            search_event: "parent_search".into(),
            pick_event: "pick_parent".into(),
            clear_event: if current_parent.is_some() {
                "remove_parent".into()
            } else {
                String::new()
            },
            clear_label: format!("Remove {parent_label}"),
            cancel_event: "keep_parent".into(),
            key: String::new(),
            status: statuses.get("parent_id"),
        })?,
    });
    identity_facts.push(Fact {
        title: words.get(&fields::LEGAL_ENTITY_TYPE_ID),
        id: "detail-legal-entity-type",
        value: choice(
            &words,
            "company-legal-entity-type",
            "legal_entity_type_id",
            company
                .legal_entity_type_id
                .map(|v| v.to_string())
                .unwrap_or_default(),
            opts.types,
            statuses.get("legal_entity_type_id"),
            company,
            editable,
        )?,
    });
    identity_facts.push(Fact {
        title: words.get(&fields::JURISDICTION),
        id: "detail-jurisdiction",
        value: if masked.contains("jurisdiction") {
            restricted("company-jurisdiction-restricted")?
        } else {
            choice(
                &words,
                "company-jurisdiction",
                "jurisdiction",
                company.jurisdiction.clone().unwrap_or_default(),
                opts.countries,
                statuses.get("jurisdiction"),
                company,
                editable,
            )?
        },
    });

    let mut contact_facts = Vec::new();
    for (name, value) in [
        (
            "registration_number",
            company.registration_number.as_deref().unwrap_or(""),
        ),
        ("tax_id", company.tax_id.as_str()),
    ] {
        contact_facts.push(Fact {
            title: words.get(&fields::get(name)),
            id: "",
            value: text_fact(
                &words,
                company,
                name,
                value,
                editable,
                masked.contains(name),
                statuses.get(name),
            )?,
        });
    }
    contact_facts.push(Fact {
        title: "Time zone",
        id: "detail-time-zone",
        value: time_zone_fact(zone, zone_editable, statuses.get("time_zone"))?,
    });
    for (name, value) in [
        ("email", company.email.as_str()),
        ("phone", company.phone.as_str()),
        ("website", company.website.as_deref().unwrap_or("")),
    ] {
        contact_facts.push(Fact {
            title: words.get(&fields::get(name)),
            id: "",
            value: text_fact(
                &words,
                company,
                name,
                value,
                editable,
                masked.contains(name),
                statuses.get(name),
            )?,
        });
    }

    let fact_ctx = FactContext {
        company,
        masked,
        editable,
        workspace,
        display,
        statuses,
    };
    let mut extended_facts = contributed_facts(client, scope, &fact_ctx, picklists, &words).await?;
    let activities_row = client
        .query_one(
            "SELECT scope_activities FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&scope.tenant(), &id],
        )
        .await?;
    let activities_val: Option<Value> = activities_row.get(0);
    extended_facts.push(activities_fact(
        company,
        &words,
        activities_val,
        editable,
        statuses.get("scope_activities"),
    )?);

    let title_actions = match logo_url.as_deref() {
        Some(src) => render(&IdentityImage {
            id: "company-identity-image",
            ..IdentityImage::company(Some(src)).preview()
        })?,
        None => Html::EMPTY,
    };
    let mut details_body = render(&SectionHeading {
        id: "company-details-heading",
        title: "Details",
        title_actions,
        ..SectionHeading::default()
    })?;
    details_body.push(&render(&Facts {
        id: "company-details",
        items: identity_facts,
    })?);
    details_body.push(&render(&Facts {
        id: "company-contact-details",
        items: contact_facts,
    })?);
    if !extended_facts.is_empty() {
        details_body.push(&render(&Facts {
            id: "company-extended-details",
            items: extended_facts,
        })?);
    }
    sections.push(render(&Card {
        id: "company-details-card",
        role: "region",
        labelledby: "company-details-heading",
        body: details_body,
        ..Card::default()
    })?);

    if !custom_defs.is_empty() {
        let custom_items = custom_facts(
            client,
            scope,
            &fact_ctx,
            &custom_defs,
            &held,
            &named,
            custom,
        )
        .await?;
        let mut custom_body = render(&SectionHeading {
            id: "company-custom-fields-heading",
            title: "Custom fields",
            ..SectionHeading::default()
        })?;
        custom_body.push(&render(&Facts {
            id: "company-custom-fields",
            items: custom_items,
        })?);
        sections.push(render(&Card {
            id: "company-custom-fields-card",
            role: "region",
            labelledby: "company-custom-fields-heading",
            body: custom_body,
            ..Card::default()
        })?);
    }

    if let Some(addresses) = find_panel(allowed_panels, "company.addresses") {
        sections.push(render(&LivePanelAnchor { id: &addresses.id })?);
        mounted_panels.push(addresses);
    }
    for extra in allowed_panels
        .iter()
        .filter(|panel| !KNOWN_SLOTS.contains(&panel.slot))
    {
        sections.push(render(&LivePanelAnchor { id: &extra.spec.id })?);
        mounted_panels.push(extra.spec.clone());
    }
    Ok(())
}
