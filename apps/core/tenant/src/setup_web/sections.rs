//! The sections and dialogs of a tenant's setup page.
use super::*;

impl SetupPage {
    pub(super) fn member_row(
        entry: &bilibi_user::Entry,
        id: &str,
        actions: Html,
    ) -> Result<FlexRow> {
        let (status, kind) = match entry.membership {
            // As the tenant's own Users list words them.
            Membership::Active => ("Active", BadgeKind::Neutral),
            Membership::Disabled => ("Disabled", BadgeKind::Neutral),
            Membership::Invited => ("Invited", BadgeKind::Success),
        };
        let roles = entry
            .roles
            .iter()
            .map(|role| role.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let mut status_cell = render(Badge {
            kind,
            dot: true,
            class: "",
            body: Html::text(status),
        })?;
        if let Some((text, kind)) = match entry.invitation_delivery {
            Some(bilibi_user::InvitationDelivery::Pending) => {
                Some(("Email pending", BadgeKind::Warning))
            }
            Some(bilibi_user::InvitationDelivery::Failed) => {
                Some(("Email failed", BadgeKind::Danger))
            }
            Some(bilibi_user::InvitationDelivery::Sent) => Some(("Email sent", BadgeKind::Neutral)),
            None => None,
        } {
            status_cell.push(&Html::text(" "));
            status_cell.push(&render(Badge {
                kind,
                dot: true,
                class: "",
                body: Html::text(text),
            })?);
        }
        let mut row = FlexRow::new(entry.id.to_string())
            .slot("name", Html::text(&entry.name))
            .slot("email", Html::text(&entry.email))
            .slot("status", status_cell)
            .slot(
                "roles",
                Html::text(if roles.is_empty() { "—" } else { &roles }),
            );
        row.dom_id = Some(format!("{id}-{}", entry.id));
        row.actions = actions;
        Ok(row)
    }

    pub(super) fn section(
        id: &str,
        title: &str,
        count: Option<usize>,
        description: &str,
        actions: Html,
        body: Html,
    ) -> Result<Html> {
        let mut card = render(SectionHeading {
            id: &format!("{id}-heading"),
            title,
            count,
            description,
            actions,
            ..SectionHeading::default()
        })?;
        card.push(&body);
        render(Card {
            id: &format!("{id}-card"),
            body: card,
            ..Card::default()
        })
    }

    pub(super) fn table(
        id: &'static str,
        caption: &'static str,
        columns: &ListColumns,
        rows: Vec<FlexRow>,
        empty: Html,
        actions: bool,
        pagination: Option<Pagination<'_>>,
    ) -> Result<Html> {
        let mut table = FlexTable::new(id, columns.flex_columns(), rows).phone_columns(match id {
            "tenant-setup-members" => &["name", "email", "status", "roles"],
            "tenant-setup-companies" => &["name", "registration_number"],
            _ => &[],
        });
        if let Some(pagination) = pagination {
            table = table.pagination(pagination);
        }
        table.event = match id {
            "tenant-setup-owner" => "owner_grid",
            "tenant-setup-members" => "members_grid",
            "tenant-setup-roles" => "roles_grid",
            "tenant-setup-companies" => "companies_grid",
            _ => "companies_grid",
        };
        columns.apply_to(&mut table);
        table.caption = caption;
        table.framed = false;
        table.actions = actions;
        table.empty = Some(TableEmpty::Content(empty));
        render(table)
    }

    pub(super) async fn owner_section(&mut self, db: &mut Db, setup: &Scope) -> Result<Html> {
        const ID: &str = "tenant-setup-owner";
        let role = {
            let client = db.get().await?;
            self.roles(&**client, setup, OWNER_ROLE)
                .await?
                .into_iter()
                .find(|role| role.code.as_deref() == Some(OWNER_ROLE))
        };
        let entries = match &role {
            Some(role) => self.members(db, setup, vec![role.id], 1).await?.entries,
            None => Vec::new(),
        };
        let rows = entries
            .iter()
            .map(|entry| Ok(Self::member_row(entry, ID, Html::EMPTY)?.slot("roles", Html::EMPTY)))
            .collect::<Result<Vec<_>>>()?;
        self.owner_columns.load(&rows, |row| row.key.clone());
        let ids: Vec<String> = rows.iter().map(|row| row.key.clone()).collect();
        ACCOUNTS
            .load(db, setup, &mut self.owner_columns, ids)
            .await?;
        let action = if role.is_some() {
            render(Button {
                id: "tenant-setup-invite-owner",
                event: "show_invite",
                name: "role",
                value: OWNER_ROLE,
                body: Html::text("Invite owner"),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };
        let empty = render(
            EmptyState::missing(
                "No owner yet.",
                if role.is_some() {
                    "Invite the person who will own this tenant; they get the Tenant Owner role."
                } else {
                    "Invite the person who will own this tenant and give them its Tenant Owner role."
                },
            )
            .action(action),
        )?;
        let count = (!rows.is_empty()).then_some(rows.len());
        let table = Self::table(ID, "Owner", &self.owner_columns, rows, empty, false, None)?;
        Self::section(ID, "Tenant Owner", count, "", Html::EMPTY, table)
    }

    pub(super) async fn members_section(&mut self, db: &mut Db, setup: &Scope) -> Result<Html> {
        const ID: &str = "tenant-setup-members";
        const ABOUT: &str = "People who have joined this tenant or been invited to join.";
        let mut page = self
            .members(db, setup, Vec::new(), self.members.page)
            .await?;
        if self.members.clamp_total(page.total_entries) {
            page = self
                .members(db, setup, Vec::new(), self.members.page)
                .await?;
        }
        let mut rows = Vec::with_capacity(page.entries.len());
        for entry in &page.entries {
            let actions = match entry.invitation {
                Some(invitation) if entry.membership == Membership::Invited => {
                    let mut actions = render(IconButton {
                        id: &format!("{ID}-{}-resend", entry.id),
                        aria_label: &format!("Resend invitation for {}", entry.name),
                        title: "Send invitation again",
                        class: "ui-named-action",
                        event: "request_resend",
                        name: "id",
                        value: &invitation.to_string(),
                        ..IconButton::new("paper-airplane", "Resend")
                    })?;
                    actions.push(&render(IconButton {
                        id: &format!("{ID}-{}-revoke", entry.id),
                        aria_label: &format!("Revoke invitation for {}", entry.name),
                        title: "Revoke invitation",
                        class: "ui-named-action",
                        event: "request_revoke",
                        name: "id",
                        value: &invitation.to_string(),
                        ..IconButton::delete("Revoke")
                    })?);
                    actions
                }
                _ => Html::EMPTY,
            };
            rows.push(Self::member_row(entry, ID, actions)?);
        }
        self.member_columns.load(&rows, |row| row.key.clone());
        let ids: Vec<String> = rows.iter().map(|row| row.key.clone()).collect();
        ACCOUNTS
            .load(db, setup, &mut self.member_columns, ids)
            .await?;
        let counts = PageCounts::new(self.members.page, PAGE_SIZE, page.total_entries);
        let body = Self::table(
            ID,
            "Members",
            &self.member_columns,
            rows,
            Html::text("No members or invitations yet."),
            true,
            Some(Pagination {
                page_event: "members_page",
                ..Pagination::new("tenant-setup-members-pages", counts, PAGE_SIZES)
            }),
        )?;
        let invite = render(CreateButton {
            noun: "Invitation",
            id: "tenant-setup-invite",
            event: "show_invite",
            ..CreateButton::default()
        })?;
        Self::section(
            ID,
            "Members",
            Some(usize::try_from(page.total_entries).unwrap_or(usize::MAX)),
            ABOUT,
            invite,
            body,
        )
    }

    pub(super) async fn roles_section(
        &mut self,
        db: &mut Db,
        operator: &Scope,
        setup: &Scope,
        can_switch: bool,
    ) -> Result<Html> {
        const ID: &str = "tenant-setup-roles";
        let roles = {
            let client = db.get().await?;
            bilibi_authz::authorize_key(&**client, setup, bilibi_authz::roles::LIST).await?;
            self.roles(&**client, setup, "").await?
        };
        let mut rows = Vec::with_capacity(roles.len());
        for role in &roles {
            let name = if can_switch {
                render(bilibi_ui::TenantSwitchButton {
                    id: &format!("tenant-setup-open-role-{}", role.id),
                    csrf: &operator.csrf,
                    tenant: setup.tenant(),
                    destination: "/authz/roles",
                    role: Some(role.id),
                    label: &role.name,
                })?
            } else {
                Html::text(&role.name)
            };
            let mut row = FlexRow::new(role.id.to_string())
                .slot("name", name)
                .slot(
                    "capabilities",
                    Html::text(&if role.grant_all {
                        "—".to_owned()
                    } else {
                        role.capability_count.to_string()
                    }),
                )
                .slot("holders", Html::text(&role.principal_count.to_string()));
            row.dom_id = Some(format!("{ID}-{}", role.id));
            rows.push(row);
        }
        self.role_columns.load(&rows, |row| row.key.clone());
        let ids: Vec<String> = rows.iter().map(|row| row.key.clone()).collect();
        ROLE_ROWS
            .load(db, setup, &mut self.role_columns, ids)
            .await?;
        let count = Some(rows.len());
        let table = Self::table(
            ID,
            "Roles",
            &self.role_columns,
            rows,
            Html::text("This tenant has no roles."),
            false,
            None,
        )?;
        let action = switch_action(
            operator,
            setup,
            can_switch,
            "tenant-setup-add-role",
            "/authz/roles/create",
            "Switch tenant to add role",
        )?;
        Self::section(ID, "Roles", count, "", action, table)
    }

    pub(super) async fn companies_section(
        &mut self,
        db: &mut Db,
        operator: &Scope,
        setup: &Scope,
        can_switch: bool,
    ) -> Result<Html> {
        const ID: &str = "tenant-setup-companies";
        const ABOUT: &str = "People can work in a company once you give them a desk there.";
        let mut listed = self
            .pages
            .contracts
            .read(
                db,
                setup,
                COMPANY_LIST,
                &json!({"page":self.companies.page,"page_size":PAGE_SIZE}),
            )
            .await
            .map_err(crate::web::contract_error)?;
        let mut total = listed["meta"]["page"]["total"].as_u64().unwrap_or(0);
        if self.companies.clamp_total(total) {
            listed = self
                .pages
                .contracts
                .read(
                    db,
                    setup,
                    COMPANY_LIST,
                    &json!({"page":self.companies.page,"page_size":PAGE_SIZE}),
                )
                .await
                .map_err(crate::web::contract_error)?;
            total = listed["meta"]["page"]["total"].as_u64().unwrap_or(0);
        }
        let ids: Vec<i64> = listed["result"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|company| company["id"].as_i64())
            .collect();
        let mut companies = Vec::with_capacity(ids.len());
        {
            let client = db.get().await?;
            for id in ids {
                match bilibi_company::detail(&**client, setup, id).await {
                    Ok((company, masked)) => companies.push((company, masked)),
                    Err(Error::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        let mut rows = Vec::with_capacity(companies.len());
        for (company, masked) in &companies {
            let mut row = FlexRow::new(company.id.to_string())
                .slot("code", Html::text(&company.code))
                .slot(
                    "status",
                    render(Badge {
                        kind: if company.archived() {
                            BadgeKind::Neutral
                        } else {
                            BadgeKind::Success
                        },
                        dot: true,
                        class: "",
                        body: Html::text(&status_label(&company.status)),
                    })?,
                );
            for (field, label) in COMPANY_FIELDS {
                let value = match field {
                    "name" => company.name.clone(),
                    "legal_name" => company.legal_name.clone().unwrap_or_default(),
                    "registration_number" => {
                        company.registration_number.clone().unwrap_or_default()
                    }
                    _ => company.tax_id.clone(),
                };
                let key = format!("company-{}-{field}", company.id);
                if masked.contains(field) {
                    row = row.slot(
                        field,
                        render(
                            Restricted::new(key.replace('_', "-"))
                                .reason("Restricted by this tenant"),
                        )?,
                    );
                    continue;
                }
                let mut inline = InlineField::new(key.replace('_', "-"), field, label, value)
                    .version(company.version)
                    .status(self.statuses.get(&key));
                inline.id_value = company.id.to_string();
                inline.save_event = "save_company".into();
                if field != "name" {
                    inline = inline.allow_empty();
                }
                if company.archived() {
                    inline = inline.readonly();
                }
                row = row.slot(field, render(InlineEdit { field: inline })?);
            }
            row.dom_id = Some(format!("{ID}-{}", company.id));
            rows.push(row);
        }
        self.company_columns.load(&rows, |row| row.key.clone());
        let ids: Vec<String> = rows.iter().map(|row| row.key.clone()).collect();
        COMPANY_ROWS
            .load(db, setup, &mut self.company_columns, ids)
            .await?;
        let counts = PageCounts::new(self.companies.page, PAGE_SIZE, total);
        let body = Self::table(
            ID,
            "Companies",
            &self.company_columns,
            rows,
            Html::text("This tenant has no companies."),
            false,
            Some(Pagination {
                page_event: "companies_page",
                ..Pagination::new("tenant-setup-companies-pages", counts, PAGE_SIZES)
            }),
        )?;
        let action = switch_action(
            operator,
            setup,
            can_switch,
            "tenant-setup-add-company",
            "/companies/create",
            "Switch tenant to add company",
        )?;
        Self::section(
            ID,
            "Companies",
            Some(usize::try_from(total).unwrap_or(usize::MAX)),
            ABOUT,
            action,
            body,
        )
    }

    pub(super) async fn settings_section(&mut self, db: &mut Db, setup: &Scope) -> Result<Html> {
        const ID: &str = "tenant-setup-settings";
        let listed = self
            .pages
            .contracts
            .read(db, setup, SETTINGS_LIST, &json!({}))
            .await
            .map_err(crate::web::contract_error)?;
        let settings = listed["result"]["settings"]
            .as_array()
            .ok_or(Error::Internal)?;
        let sender = if settings
            .iter()
            .any(|setting| setting["key"] == "mail.sender_name")
        {
            let client = db.get().await?;
            self.pages.mailer.installation_sender_name(client).await
        } else {
            None
        };
        let mut groups: std::collections::BTreeMap<&str, Vec<bilibi_ui::Fact>> =
            std::collections::BTreeMap::new();
        for setting in settings {
            let key = setting["key"].as_str().ok_or(Error::Internal)?;
            let dom = format!("setting-{}", key.replace(['.', '_'], "-"));
            let label = match key {
                "mail.sender_name" => "Email sender name",
                "templates.language" => "Language for business emails and portal notices",
                "workflow.approvals.email_notifications" => {
                    "Email people when they need to approve something"
                }
                _ => setting["label"].as_str().unwrap_or(key),
            };
            let group = match key {
                "mail.sender_name" | "workflow.approvals.email_notifications" => "Email",
                "templates.language" => "Customer messages",
                "public.challenge" => "Public forms",
                _ => setting["group"].as_str().unwrap_or("Other"),
            };
            let secret = setting["secret"] == true;
            let editable = !secret && setting["set_supported"] == true;
            let description = setting["help"].as_str().unwrap_or_default();
            let default = setting_value(key, &setting["default_value"], sender.as_deref());
            let hint = if secret {
                description.to_owned()
            } else {
                format!("Default: {default}. {description}")
            };
            let current = &setting["value"];
            let value = setting_value(key, current, sender.as_deref());
            let mut controls = if secret {
                Html::text(if setting["secret_is_set"] == true {
                    "Set"
                } else {
                    "Not set"
                })
            } else if let Some(on) = current.as_bool() {
                let status = self.statuses.get(&dom);
                let toggle = render(bilibi_ui::Toggle {
                    on,
                    label,
                    id: &dom,
                    event: if on {
                        "turn_off_setting"
                    } else {
                        "turn_on_setting"
                    },
                    name: "id",
                    value: key,
                    disabled: !editable,
                })?;
                render(bilibi_ui::Cluster {
                    parts: vec![
                        toggle,
                        Html::text(&hint),
                        render(bilibi_ui::CommitOutcome {
                            id: format!("{dom}-status"),
                            status,
                        })?,
                    ],
                })?
            } else {
                let raw = match current {
                    Value::Null => String::new(),
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                let mut inline = InlineField::new(&dom, "value", label, raw)
                    .display_value(value)
                    .hint(&hint)
                    .allow_empty()
                    .status(self.statuses.get(&dom));
                inline.id_value = key.to_owned();
                inline.save_event = "save_setting".into();
                if !editable {
                    inline = inline.readonly();
                }
                if key == "templates.language" && editable {
                    let selected = current.as_str().unwrap_or_default();
                    let mut options = vec![Choice::new("Use default", "")];
                    if !selected.is_empty() && !bilibi_locale::supports(selected) {
                        options.push(Choice::new(selected, selected));
                    }
                    options.extend(
                        bilibi_locale::SUPPORTED
                            .iter()
                            .map(|entry| Choice::new(entry.label, entry.code)),
                    );
                    let editor = render(
                        Field::named("value")
                            .id(format!("{dom}-language"))
                            .label(label)
                            .label_class("sr-only")
                            .kind(InputKind::Select)
                            .value(selected)
                            .options(options),
                    )?;
                    render(bilibi_ui::InlineChoice {
                        display: Html::text(&setting_value(key, current, sender.as_deref())),
                        field: inline,
                        editor,
                    })?
                } else {
                    render(InlineEdit { field: inline })?
                }
            };
            if editable && setting["set_for_tenant"] == true {
                controls = render(bilibi_ui::Cluster {
                    parts: vec![
                        controls,
                        render(Button {
                            id: &format!("{dom}-restore"),
                            event: "restore_setting",
                            working: "Resetting…",
                            name: "key",
                            value: key,
                            body: Html::text("Reset to default"),
                            ..Button::default()
                        })?,
                    ],
                })?;
            }
            groups.entry(group).or_default().push(bilibi_ui::Fact {
                title: label,
                id: "",
                value: controls,
            });
        }
        let mut body = Html::EMPTY;
        for (index, (group, items)) in groups.into_iter().enumerate() {
            body.push(&render(SectionHeading {
                id: &format!("{ID}-group-{index}"),
                title: group,
                ..SectionHeading::default()
            })?);
            body.push(&render(bilibi_ui::Facts {
                id: &format!("{ID}-values-{index}"),
                items,
            })?);
        }
        if body.is_empty() {
            body = Html::text("No settings are available for this tenant.");
        }
        Self::section(ID, "Settings", Some(settings.len()), "", Html::EMPTY, body)
    }

    pub(super) async fn invite_dialog(&self, db: &Db, setup: &Scope) -> Result<Html> {
        let Some(draft) = &self.inviting else {
            return Ok(Html::EMPTY);
        };
        let field = |key: &str, label: &str| {
            Field::in_form("invitation", key)
                .id(format!("tenant-setup-invitation-{key}"))
                .label(label)
                .errors(
                    draft
                        .errors
                        .get(key)
                        .into_iter()
                        .flatten()
                        .map(|error| bilibi_ui::error_sentence(label, error))
                        .collect(),
                )
        };
        let mut body = render(
            field("name", "Name")
                .value(&draft.name)
                .autocomplete("off")
                .placeholder("e.g. Alex Lee")
                .required(),
        )?;
        body.push(&render(
            field("email", "Email")
                .kind(InputKind::Email)
                .value(&draft.email)
                .autocomplete("off")
                .placeholder("e.g. alex@example.com")
                .required(),
        )?);
        {
            let roles = {
                let client = db.get().await?;
                self.staff_roles(&**client, setup).await?
            };
            body.push(&render(
                MultiSelect::in_form("invitation", "roles")
                    .id("tenant-setup-invitation-roles")
                    .label("Roles")
                    .placeholder("No roles")
                    .selection_label(":count role selected|:count roles selected")
                    .hint("The access starts when they accept the invitation.")
                    .options(
                        roles
                            .iter()
                            .map(|role| Choice::new(&role.name, role.id.to_string()))
                            .collect(),
                    )
                    .values(draft.roles.iter().map(ToString::to_string).collect())
                    .errors(
                        draft
                            .errors
                            .get("roles")
                            .into_iter()
                            .flatten()
                            .map(|error| bilibi_ui::error_sentence("Roles", error))
                            .collect(),
                    ),
            )?);
        }
        let mut actions = render(Button {
            id: "tenant-setup-invitation-send",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Sending…",
            body: Html::text("Send invitation"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "tenant-setup-invitation-cancel",
            event: "cancel_invite",
            body: Html::text("Cancel"),
            ..Button::default()
        })?);
        let form = Form {
            id: "tenant-setup-invitation-form",
            event: "invite",
            body,
            actions,
            ..Form::default()
        }
        .submit_event_keeping_draft("")
        .map_err(|_| Error::Internal)?;
        let title = format!("Invite to {}", setup.tenant_name);
        render(Modal {
            id: "tenant-setup-invitation",
            title: &title,
            cancel_event: "cancel_invite",
            description: "They get an email with a link to join this tenant.",
            flash: (!draft.error.is_empty()).then(|| FlashMap {
                error: &draft.error,
                ..NO_FLASH
            }),
            body: form,
            ..Modal::default()
        })
    }

    pub(super) fn revoke_dialog(&self) -> Result<Html> {
        let Some(revoking) = &self.revoking else {
            return Ok(Html::EMPTY);
        };
        render(ConfirmDialog{ id: "tenant-setup-revoke",
            consequence: &format!("{}'s invitation will be revoked.", revoking.name),
            detail:
                "The invitation link will stop working and the pending membership will be removed.",
            confirm: "Revoke",
            working: "Revoking…",
            confirm_event: "confirm_revoke",
            cancel_event: "cancel_revoke",
        }.destructive())
    }

    pub(super) fn resend_dialog(&self) -> Result<Html> {
        let Some(resending) = &self.resending else {
            return Ok(Html::EMPTY);
        };
        render(ConfirmDialog {
            id: "tenant-setup-resend",
            consequence: &format!("{} gets a new invitation link.", resending.name),
            detail: "The earlier link stops working. If mail is not set up, this fails again and the Members list says so.",
            confirm: "Send again",
            working: "Sending…",
            confirm_event: "confirm_resend",
            cancel_event: "cancel_resend",
        })
    }
}

/// Use the effective terms a tenant administrator can act on, not JSON literals.
fn setting_value(key: &str, value: &Value, installation_sender: Option<&str>) -> String {
    match value {
        Value::Bool(true) => "On".to_owned(),
        Value::Bool(false) => "Off".to_owned(),
        Value::String(text) if !text.trim().is_empty() => text.clone(),
        Value::String(_) | Value::Null => match key {
            "mail.sender_name" => installation_sender
                .unwrap_or("Use the installation sender")
                .to_owned(),
            "templates.language" => "No tenant language preference".to_owned(),
            _ => "Not set".to_owned(),
        },
        other => other.to_string(),
    }
}

fn switch_action(
    operator: &Scope,
    setup: &Scope,
    visible: bool,
    id: &str,
    destination: &str,
    label: &str,
) -> Result<Html> {
    if !visible {
        return Ok(Html::EMPTY);
    }
    render(bilibi_ui::TenantSwitchButton {
        id,
        csrf: &operator.csrf,
        tenant: setup.tenant(),
        destination,
        role: None,
        label,
    })
}
