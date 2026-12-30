//! The relationship-role catalog page.
use super::*;

pub(super) fn role_columns() -> Result<ListColumns> {
    // columns: ROLES
    ListColumns::mount(
        "relationship-types",
        vec![
            BuiltinColumn::new("code", "Code"),
            BuiltinColumn::new("name", "Label"),
            BuiltinColumn::new("inverse_name", "Inverse label"),
            BuiltinColumn::new("status", "Status"),
        ],
    )
    .map_err(|_| Error::Internal)
}
pub(super) struct RoleModal {
    pub(super) editing: Option<RelationshipRole>,
    pub(super) values: HashMap<String, String>,
    pub(super) errors: Vec<FieldError>,
}
pub(super) struct RolesPage {
    pub(super) shared: Arc<Shared>,
    pub(super) columns: KeptColumns,
    pub(super) include_retired: bool,
    pub(super) modal: Option<RoleModal>,
    pub(super) pending_retire: Option<RelationshipRole>,
    pub(super) flash: Flash,
}
#[derive(Template)]
#[template(
    source = r#"{{ badge }}{% if let Some(since) = since %}<span class="block text-xs text-ink-subtle">since {{ since }}</span>{% endif %}"#,
    ext = "html"
)]
struct RoleStatus<'a> {
    badge: Html,
    since: Option<&'a str>,
}
fn role_row(role: &RelationshipRole, mode: RowMode, can_update: bool) -> Result<FlexRow> {
    let id = role.id.get();
    let mut row = FlexRow::new(id.to_string());
    row.dom_id = Some(format!("relationship-role-{id}"));
    let since = role
        .retired_on
        .as_ref()
        .filter(|_| mode == RowMode::Normal)
        .map(format_date)
        .transpose()?;
    row = row
        .slot("code", render(&CodeCell { text: &role.code })?)
        .slot(
            "name",
            render(&TextCell {
                class: "font-medium text-ink-strong",
                text: &role.name,
            })?,
        )
        .slot(
            "inverse_name",
            render(&TextCell {
                class: "text-sm text-ink",
                text: &role.inverse_name,
            })?,
        )
        .slot(
            "status",
            render(&RoleStatus {
                badge: if role.retired() {
                    status(BadgeKind::Neutral, "retired")?
                } else {
                    status(BadgeKind::Success, "active")?
                },
                since: since.as_deref(),
            })?,
        );
    if can_update {
        let mut actions = Html::EMPTY;
        if !role.retired() {
            actions.push(&render(&TextAction {
                id: format!("retire-relationship-role-{id}"),
                event: "request_retire",
                record: id,
                label: "Retire",
            })?);
        }
        let label = format!("Edit {}", role.name);
        let dom = format!("edit-relationship-role-{id}");
        let value = id.to_string();
        let mut edit = IconButton::edit(&label);
        edit.id = &dom;
        edit.event = "edit";
        edit.name = "id";
        edit.value = &value;
        actions.push(&render(&edit)?);
        row.actions = render(&Actions { body: actions })?;
    }
    Ok(row)
}
impl RolesPage {
    async fn draw(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.ready(db, scope).await?;
        let client = db.get().await?;
        let can_create = bilibi_authz::holds(&**client, scope, CREATE).await?;
        let can_update = bilibi_authz::holds(&**client, scope, UPDATE).await?;
        let roles = self
            .shared
            .company
            .relationship_roles(db, scope, self.include_retired)
            .await?;
        let mut html = self.flash.render()?;
        let mut actions = render(&BackLink {
            id: "relationship-types-back",
            href: "/companies",
            title: "Back to companies",
            ..BackLink::default()
        })?;
        if can_create {
            actions.push(&render(&CreateButton {
                noun: "Relationship Role",
                id: "new-relationship-role-btn",
                event: "new",
                button_type: "button",
                ..CreateButton::default()
            })?);
        }
        html.push(&render(&Header {
            title: Html::text("Relationship roles"),
            subtitle: ROLES_DESCRIPTION,
            actions: render(&Wrap {
                class: "flex flex-wrap items-center gap-2 sm:gap-3",
                body: actions,
            })?,
            ..Header::default()
        })?);
        html.push(&render(&FilterToolbar {
            event: "filter_roles",
            ..FilterToolbar::new(
                "relationship-types-filters",
                vec![ToolbarControl::select(
                    "relationship-types-retired",
                    "retired",
                    "Status",
                    if self.include_retired { "yes" } else { "" },
                    vec![
                        Choice::new("Active roles", ""),
                        Choice::new("Active and retired", "yes"),
                    ],
                )],
            )
        })?);
        let rows = roles
            .iter()
            .map(|role| role_row(role, self.columns.mode(), can_update))
            .collect::<Result<Vec<_>>>()?;
        ROLES
            .load(
                db,
                scope,
                &mut self.columns,
                roles.iter().map(|role| role.id.get()),
            )
            .await?;
        let mut table = FlexTable::new("relationship-types", self.columns.flex_columns(), rows);
        self.columns.apply_to(&mut table);
        table.caption = "Relationship roles";
        table.framed = false;
        table.actions = can_update;
        if roles.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(if self.include_retired {
                "No relationship roles defined yet."
            } else {
                "No active relationship roles. Choose Active and retired to see retired ones."
            })));
        }
        html.push(&render(&Card {
            id: "relationship-types-card",
            inner_class: "p-0",
            body: render(&table)?,
            ..Card::default()
        })?);
        if let Some(modal) = &self.modal {
            html.push(&self.role_modal(modal)?);
        } else if let Some(role) = &self.pending_retire {
            let consequence = format!(
                "Relationship role “{}” will be permanently retired.",
                role.name
            );
            let detail = format!(
                "This cannot be undone, and the code “{}” cannot be reused. New relationships cannot use this role; existing relationships keep it in their history.",
                role.code
            );
            html.push(&render(
                &(ConfirmDialog {
                    id: "retire-relationship-role-confirm",
                    consequence: &consequence,
                    detail: &detail,
                    confirm: "Retire",
                    working: "Retiring…",
                    confirm_event: "retire",
                    cancel_event: "cancel_retire",
                }
                .destructive()),
            )?);
        }
        Ok(LiveBody {
            html: page("relationship-types-index", PageVariant::List, html)?,
            rows: 1,
            ..LiveBody::default()
        })
    }
    fn role_modal(&self, modal: &RoleModal) -> Result<Html> {
        modals::role_modal(self.flash.map(), modal)
    }
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let kind = get(value, "type");
        if kind != "grid" {
            self.flash.clear();
        }
        match kind {
            "grid" => {
                self.columns.handle(db, scope, &values_of(value)?).await;
            }
            "filter_roles" => {
                let posted = params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.include_retired = posted.get("retired").is_some_and(|v| v == "yes");
            }
            "new" => {
                let client = db.get().await?;
                if !allowed(&**client, scope, CREATE).await? {
                    return access(Error::Forbidden, &mut self.flash);
                }
                self.modal = Some(RoleModal {
                    editing: None,
                    values: HashMap::new(),
                    errors: Vec::new(),
                });
            }
            "edit" => {
                let client = db.get().await?;
                if !allowed(&**client, scope, UPDATE).await? {
                    return access(Error::Forbidden, &mut self.flash);
                }
                db.release();
                match self
                    .shared
                    .company
                    .relationship_role(db, scope, role_id(value)?)
                    .await
                {
                    Ok(role) => {
                        self.modal = Some(RoleModal {
                            editing: Some(role),
                            values: HashMap::new(),
                            errors: Vec::new(),
                        })
                    }
                    Err(Error::NotFound) => self.flash.error("Relationship role not found."),
                    Err(e) => return access(e, &mut self.flash),
                }
            }
            "close_modal" => self.modal = None,
            "save_role" => {
                let Some(modal) = self.modal.as_mut() else {
                    return Ok(());
                };
                modal.values = values_of(value)?;
                let text = |key: &str| modal.values.get(key).cloned().unwrap_or_default();
                match &modal.editing {
                    Some(role) => {
                        let input = json!({"role_id": role.id.get(), "version": role.version, "name": text("name"), "inverse_name": text("inverse_name")});
                        let op = "core.company.relationship_role.update";
                        match self
                            .shared
                            .write(db, scope, credential, "save_role", op, input)
                            .await?
                        {
                            Ok(()) => {
                                self.modal = None;
                                self.flash.success("Relationship role updated.");
                            }
                            Err(WriteError::Stale) => self.flash.error(bilibi_ui::stale_record()),
                            Err(WriteError::NotFound) => {
                                self.modal = None;
                                self.flash.error("Relationship role not found.");
                            }
                            Err(WriteError::Invalid(errors)) => modal.errors = errors,
                            Err(WriteError::Access(e)) => return access(e, &mut self.flash),
                            Err(_) => self.flash.error("Could not update the relationship role."),
                        }
                    }
                    None => {
                        let input = json!({"code": text("code"), "name": text("name"), "inverse_name": text("inverse_name")});
                        match self
                            .shared
                            .write(
                                db,
                                scope,
                                credential,
                                "save_role",
                                "core.company.relationship_role.create",
                                input,
                            )
                            .await?
                        {
                            Ok(()) => {
                                self.modal = None;
                                self.flash.success("Relationship role created.");
                            }
                            Err(WriteError::Invalid(errors)) => modal.errors = errors,
                            Err(WriteError::Access(e)) => return access(e, &mut self.flash),
                            Err(_) => self.flash.error("Could not create the relationship role."),
                        }
                    }
                }
            }
            "request_retire" => {
                let client = db.get().await?;
                if !allowed(&**client, scope, UPDATE).await? {
                    return access(Error::Forbidden, &mut self.flash);
                }
                db.release();
                match self
                    .shared
                    .company
                    .relationship_role(db, scope, role_id(value)?)
                    .await
                {
                    Ok(role) if role.retired() => self
                        .flash
                        .error("That relationship role is already retired."),
                    Ok(role) => self.pending_retire = Some(role),
                    Err(Error::NotFound) => self.flash.error("Relationship role not found."),
                    Err(e) => return access(e, &mut self.flash),
                }
            }
            "cancel_retire" => self.pending_retire = None,
            "retire" => {
                let Some(role) = self.pending_retire.take() else {
                    return Ok(());
                };
                let input = json!({"role_id": role.id.get(), "version": role.version});
                match self
                    .shared
                    .write(
                        db,
                        scope,
                        credential,
                        "retire",
                        "core.company.relationship_role.retire",
                        input,
                    )
                    .await?
                {
                    Ok(()) => self.flash.success(
                        "Relationship role retired. Existing relationships keep it as history.",
                    ),
                    Err(WriteError::Stale) => self.flash.error(bilibi_ui::stale_record()),
                    Err(WriteError::NotFound) => self.flash.error("Relationship role not found."),
                    Err(WriteError::Invalid(_)) => self
                        .flash
                        .error("That relationship role is already retired."),
                    Err(WriteError::Access(e)) => return access(e, &mut self.flash),
                    Err(_) => self.flash.error("Could not retire the relationship role."),
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
}
fn role_id(value: &Value) -> Result<RelationshipRoleId> {
    RelationshipRoleId::new(get(value, "id").parse().map_err(|_| Error::Invalid)?)
        .map_err(|_| Error::Invalid)
}
impl LiveState<Scope, Error> for RolesPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                self.event(request.db, request.scope, request.credential, value)
                    .await?;
            }
            self.draw(request.db, request.scope).await
        })
    }
}
