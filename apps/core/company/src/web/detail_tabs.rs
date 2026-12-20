//! Structure and Administration tab cards and confirmation dialogs for `/companies/{id}`.
use super::detail_facts::Cluster;
use super::fields;
use super::views::{badge, render};
use super::{Pending, RecordPanel};
use crate::Company;
use bilibi_database::{Db, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{page::PanelSpec, *};
use serde_json::Value;
use std::collections::HashMap;
use tokio_postgres::GenericClient;

bilibi_table_columns::table_columns! { "core/company",
    static DEPARTMENTS = bilibi_table_columns::TableColumns::new("company_departments")
        .viewed_by(&[crate::VIEW, crate::LIST])
        .labels(&[("head_affiliation_id", "Head")])
        .references(&[("head_affiliation_id", "person_affiliations")])
        .shown(&[("department_type_id", "type"), ("head_affiliation_id", "head")])
        .exclude(&[("company_id", "Every row is of the company this page shows")]);
    static SUBSIDIARIES = bilibi_table_columns::TableColumns::new("companies")
        .viewed_by(&[crate::VIEW, crate::LIST])
        .shown(&[("legal_entity_type_id", "legal_entity_type")])
        .exclude(&[("parent_id", "Every row is of the company this page shows")]);
}

#[derive(Clone)]
pub(super) struct AllowedPanel {
    pub slot: &'static str,
    pub spec: PanelSpec,
}

pub(super) async fn allowed_panels(
    record_panels: &[RecordPanel],
    client: &impl GenericClient,
    scope: &Scope,
    id: i64,
) -> Result<Vec<AllowedPanel>> {
    use bilibi_module_registry::contributions::Access;
    let mut active = Vec::new();
    for panel in record_panels {
        let allowed = match panel.access {
            Access::Capability(key) => bilibi_authz::holds(client, scope, key).await?,
            Access::SignedIn => true,
            _ => false,
        };
        if allowed {
            active.push(AllowedPanel {
                slot: panel.slot,
                spec: PanelSpec {
                    id: panel.anchor.clone(),
                    embed: panel.embed.into(),
                    path: [
                        ("panel".into(), panel.anchor.clone()),
                        ("id".into(), id.to_string()),
                        ("company_id".into(), id.to_string()),
                        ("kinds".into(), "company".into()),
                    ]
                    .into(),
                    query: HashMap::new(),
                },
            });
        }
    }
    Ok(active)
}

fn operation_name(op: crate::lifecycle::Operation) -> (&'static str, &'static str) {
    use crate::lifecycle::Operation::*;
    match op {
        Activate => ("activate", "Activate"),
        Reactivate => ("reactivate", "Reactivate"),
        Suspend => ("suspend", "Suspend"),
        Archive => ("archive", "Archive"),
    }
}

pub(super) async fn subsidiaries_card(
    db: &mut Db,
    scope: &Scope,
    company: &Company,
    masked: &std::collections::HashSet<String>,
    can_add_subsidiary: bool,
    workspace: bool,
    children_columns: &mut ListColumns,
) -> Result<Html> {
    let children = db
        .get()
        .await?
        .query(
            "SELECT c.id,c.name,c.status,t.name AS legal_entity_type_name,CASE WHEN $3 THEN NULL ELSE c.jurisdiction END AS jurisdiction FROM companies c LEFT JOIN company_legal_entity_types t ON t.id=c.legal_entity_type_id WHERE c.tenant_id=$1 AND c.parent_id=$2 AND c.deleted_at IS NULL ORDER BY c.id LIMIT 301",
            &[&scope.tenant(), &company.id, &masked.contains("jurisdiction")],
        )
        .await?;
    let truncated = children.len() > 300;
    let mut rows = Vec::new();
    for child in children.into_iter().take(300) {
        let key = child.get::<_, i64>(0).to_string();
        let href = format!("/companies/{key}");
        let name = child.get::<_, String>(1);
        let status = child.get::<_, String>(2);
        rows.push(
            FlexRow::new(&key)
                .slot(
                    "name",
                    render(&RecordLink {
                        workspace,
                        kind: "core/company",
                        record_id: &key,
                        href: &href,
                        class: "font-medium text-ink-strong hover:underline",
                        body: Html::text(&name),
                    })?,
                )
                .slot("status", badge(&status)?)
                .slot(
                    "legal_entity_type",
                    Html::text(
                        child
                            .get::<_, Option<String>>("legal_entity_type_name")
                            .as_deref()
                            .unwrap_or("—"),
                    ),
                )
                .slot(
                    "jurisdiction",
                    if masked.contains("jurisdiction") {
                        render(&Restricted::new(format!("subsidiary-{key}-jurisdiction")))?
                    } else {
                        Html::text(
                            child
                                .get::<_, Option<String>>("jurisdiction")
                                .as_deref()
                                .unwrap_or("—"),
                        )
                    },
                ),
        );
    }
    let add_href = format!("/companies/create?parent_id={}", company.id);
    let actions = if can_add_subsidiary {
        render(&Button {
            id: "company-add-subsidiary",
            href: &add_href,
            body: Html::text("Add subsidiary"),
            ..Button::default()
        })?
    } else {
        Html::EMPTY
    };
    let mut body = render(&SectionHeading {
        id: "company-subsidiaries-heading",
        title: "Subsidiaries",
        count: Some(rows.len()),
        description: if truncated {
            "Showing the first 300 subsidiaries. Use Companies to search the full directory."
        } else {
            ""
        },
        actions,
        ..SectionHeading::default()
    })?;
    let empty = rows.is_empty();
    let ids: Vec<String> = rows.iter().map(|row| row.key.clone()).collect();
    SUBSIDIARIES.load(db, scope, children_columns, ids).await?;
    let mut table = FlexTable::new(&children_columns.id, children_columns.flex_columns(), rows);
    table.event = "children_grid";
    children_columns.apply_to(&mut table);
    table.framed = false;
    table.caption = "Subsidiaries";
    if empty {
        table.empty = Some(TableEmpty::State(EmptyState::missing(
            "No subsidiaries.",
            "Set this company as the parent on another company.",
        )));
    }
    body.push(&render(&table)?);
    render(&Card {
        id: "company-subsidiaries-card",
        role: "region",
        labelledby: "company-subsidiaries-heading",
        body,
        ..Card::default()
    })
}

pub(super) async fn departments_card(
    db: &mut Db,
    scope: &Scope,
    id: i64,
    columns: &mut ListColumns,
) -> Result<Html> {
    let connection = db.get().await?;
    let client = &**connection;
    let departments = crate::departments::list(
        client,
        scope,
        id,
        crate::departments::DepartmentSort::Name,
        crate::reference_types::Direction::Asc,
    )
    .await?;
    let heads = crate::departments::head_names(client, scope, &departments).await?;
    let href = format!("/companies/{id}/departments");
    let mut body = render(&SectionHeading {
        id: "company-departments-heading",
        title: "Departments",
        count: Some(departments.len()),
        actions: render(&ActionLink {
            id: "company-departments-manage",
            icon: "manage",
            title: "Manage departments",
            href: &href,
            body: Html::text("Manage"),
            ..ActionLink::default()
        })?,
        ..SectionHeading::default()
    })?;
    let mut rows = Vec::with_capacity(departments.len());
    for department in &departments {
        let key = department.id.to_string();
        let mut row = FlexRow::new(&key);
        row.dom_id = Some(format!("department-{key}"));
        let head = department
            .head_affiliation_id
            .and_then(|head| heads.get(&head))
            .map(String::as_str)
            .unwrap_or("—");
        rows.push(
            row.cell("type", Cell::text(&department.type_name))
                .cell("category", Cell::text(&department.type_category))
                .cell("head", Cell::text(head))
                .slot(
                    "status",
                    if department.is_restricted("status") {
                        render(&Restricted::new(format!("department-{key}-status")))?
                    } else {
                        render(&Badge::status(
                            if department.status == "active" {
                                BadgeKind::Success
                            } else {
                                BadgeKind::Warning
                            },
                            &department.status,
                        ))?
                    },
                ),
        );
    }
    let ids = departments.iter().map(|department| department.id);
    DEPARTMENTS.load(db, scope, columns, ids).await?;
    let mut table = FlexTable::new("company-departments-table", columns.flex_columns(), rows);
    table.event = "departments_grid";
    columns.apply_to(&mut table);
    table.caption = "Departments";
    table.framed = false;
    if departments.is_empty() {
        table.empty = Some(TableEmpty::Content(Html::text(
            "No departments configured.",
        )));
    }
    body.push(&render(&table)?);
    render(&Card {
        id: "company-departments-card",
        role: "region",
        labelledby: "company-departments-heading",
        body,
        ..Card::default()
    })
}

pub(super) struct AdminContext<'a> {
    pub company: &'a Company,
    pub primary: bool,
    pub editable: bool,
    pub settings_allowed: bool,
    pub sso_panel: Option<PanelSpec>,
    pub statuses: &'a CommitStates,
}

pub(super) async fn administration_tab(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    ctx: AdminContext<'_>,
    sections: &mut Vec<Html>,
    mounted_panels: &mut Vec<PanelSpec>,
) -> Result<()> {
    let AdminContext {
        company,
        primary,
        editable,
        settings_allowed,
        sso_panel,
        statuses,
    } = ctx;
    let id = company.id;
    if settings_allowed {
        let href = format!("/system/settings?company={id}");
        let body = render(&SectionHeading {
            id: "company-settings-heading",
            title: "Settings",
            actions: render(&Button {
                id: "company-open-settings",
                href: &href,
                body: Html::text("Open settings"),
                ..Button::default()
            })?,
            ..SectionHeading::default()
        })?;
        sections.push(render(&Card {
            id: "company-settings-card",
            role: "region",
            labelledby: "company-settings-heading",
            body,
            ..Card::default()
        })?);
    }
    if let Some(panel) = sso_panel {
        sections.push(render(&LivePanelAnchor { id: &panel.id })?);
        mounted_panels.push(panel);
    }
    let words = bilibi_grid::RecordWords::load(client, scope, "companies").await?;
    let row = client
        .query_one(
            "SELECT metadata FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&scope.tenant(), &id],
        )
        .await?;
    let metadata: Option<Value> = row.get(0);
    let mut field = InlineField::new(
        "company-metadata",
        "metadata",
        format!("Edit {}", words.get(&fields::METADATA)),
        metadata
            .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
            .unwrap_or_default(),
    )
    .version(company.version)
    .allow_empty()
    .status(statuses.get("metadata"));
    field.id_value = id.to_string();
    field.save_event = "save_structured_field".into();
    field.editable = editable;
    if editable {
        field.hint = "JSON object. Click outside to save, or press Escape to cancel.".into();
    }
    field.class = "font-mono text-xs".into();
    field.input_class = "font-mono text-xs".into();
    let mut meta_body = render(&SectionHeading {
        id: "company-metadata-heading",
        title: "Metadata",
        ..SectionHeading::default()
    })?;
    meta_body.push(&render(&Facts {
        id: "company-metadata-facts",
        items: vec![Fact {
            title: words.get(&fields::METADATA),
            id: "detail-metadata",
            value: render(&InlineLongText { field, rows: 5 })?,
        }],
    })?);
    sections.push(render(&Card {
        id: "company-metadata-card",
        role: "region",
        labelledby: "company-metadata-heading",
        body: meta_body,
        ..Card::default()
    })?);

    if editable {
        let ops = crate::lifecycle::operations_from(&company.status);
        if !ops.is_empty() {
            let current_workplace = scope.current_company().is_some_and(|c| c.get() == id);
            let has_restricted = ops.iter().any(|op| {
                matches!(
                    op,
                    crate::lifecycle::Operation::Suspend | crate::lifecycle::Operation::Archive
                )
            });
            let description = if primary && has_restricted {
                "You cannot suspend or archive the primary company."
            } else if current_workplace && has_restricted {
                "Switch to another company in the top bar before suspending or archiving this one."
            } else {
                "Suspending can be undone, but archiving cannot."
            };
            let mut buttons = Vec::new();
            for op in ops {
                let (code, label) = operation_name(op);
                let blocked = matches!(
                    op,
                    crate::lifecycle::Operation::Suspend | crate::lifecycle::Operation::Archive
                ) && (primary || current_workplace);
                let variant = match op {
                    crate::lifecycle::Operation::Archive => ButtonVariant::Danger,
                    crate::lifecycle::Operation::Activate
                    | crate::lifecycle::Operation::Reactivate => ButtonVariant::Primary,
                    crate::lifecycle::Operation::Suspend => ButtonVariant::Secondary,
                };
                buttons.push(render(&Button {
                    id: &format!("company-lifecycle-{code}"),
                    button_type: "button",
                    variant,
                    disabled: blocked,
                    event: "request_lifecycle",
                    name: "operation",
                    value: code,
                    body: Html::text(label),
                    ..Button::default()
                })?);
            }
            let mut status_body = render(&SectionHeading {
                id: "company-lifecycle-heading",
                title: "Status",
                title_actions: badge(&company.status)?,
                description,
                ..SectionHeading::default()
            })?;
            status_body.push(&render(&Cluster { parts: &buttons })?);
            sections.push(render(&Card {
                id: "company-lifecycle-card",
                role: "region",
                labelledby: "company-lifecycle-heading",
                body: status_body,
                ..Card::default()
            })?);
        }
    }
    Ok(())
}

pub(super) fn detail_modal(
    company: &Company,
    pending_activity: Option<&(String, i64)>,
    pending: Option<&Pending>,
) -> Result<Html> {
    if let Some((activity, _)) = pending_activity {
        return render(
            &(ConfirmDialog {
                id: "company-remove-activity-dialog",
                consequence: &format!(
                    "Business activity “{activity}” will be removed from this company."
                ),
                detail: "",
                confirm: "Remove",
                working: "Removing…",
                confirm_event: "remove_activity",
                cancel_event: "cancel_remove_activity",
            }
            .destructive()),
        );
    }
    let Some(pending) = pending else {
        return Ok(Html::EMPTY);
    };
    let (_, verb) = operation_name(pending.operation);
    let consequence = format!(
        "{} will be {}.",
        company.name,
        match pending.operation {
            crate::lifecycle::Operation::Activate => "activated",
            crate::lifecycle::Operation::Reactivate => "reactivated",
            crate::lifecycle::Operation::Suspend => "suspended",
            crate::lifecycle::Operation::Archive => "archived",
        }
    );
    let detail = match pending.operation {
        crate::lifecycle::Operation::Archive => {
            "The company stays readable but can never be edited or reactivated."
        }
        crate::lifecycle::Operation::Suspend => {
            "You can still edit the company and reactivate it later."
        }
        crate::lifecycle::Operation::Activate => {
            "The company becomes active. It can be suspended later."
        }
        crate::lifecycle::Operation::Reactivate => {
            "The suspension is lifted and the company is active again."
        }
    };
    let mut reason = Field::named("reason")
        .id("company-lifecycle-reason")
        .label("Reason")
        .hint("Optional. Recorded with this change in the audit trail.")
        .kind(InputKind::Textarea)
        .value(&pending.reason)
        .errors(if pending.error.is_empty() {
            vec![]
        } else {
            vec![pending.error.clone()]
        });
    reason.attrs.autofocus = true;
    let mut actions = render(&Button {
        id: "company-lifecycle-cancel",
        event: "cancel_lifecycle",
        button_type: "button",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    actions.push(&render(&Button {
        id: "company-lifecycle-confirm",
        button_type: "submit",
        working: match pending.operation {
            crate::lifecycle::Operation::Activate => "Activating…",
            crate::lifecycle::Operation::Reactivate => "Reactivating…",
            crate::lifecycle::Operation::Suspend => "Suspending…",
            crate::lifecycle::Operation::Archive => "Archiving…",
        },
        variant: if pending.operation == crate::lifecycle::Operation::Archive {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Primary
        },
        body: Html::text(verb),
        ..Button::default()
    })?);
    let body = render(&Form {
        id: "company-lifecycle-form",
        event: "apply_lifecycle",
        body: render(&reason)?,
        actions,
        ..Form::default()
    })?;
    render(&Modal {
        id: "company-lifecycle-modal",
        title: &consequence,
        description: detail,
        cancel_event: "cancel_lifecycle",
        body,
        ..Modal::default()
    })
}
