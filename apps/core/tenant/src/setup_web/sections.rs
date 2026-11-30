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
        let mut row = FlexRow::new(entry.id.to_string())
            .slot("name", Html::text(&entry.name))
            .slot("email", Html::text(&entry.email))
            .slot(
                "status",
                render(Badge {
                    kind,
                    dot: true,
                    class: "",
                    body: Html::text(status),
                })?,
            )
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
    ) -> Result<Html> {
        let mut table = FlexTable::new(id, columns.flex_columns(), rows).phone_columns(match id {
            "tenant-setup-members" => &["name", "status", "roles"],
            "tenant-setup-companies" => &["name", "registration_number"],
            _ => &[],
        });
        table.event = match id {
            "tenant-setup-owner" => "owner_grid",
            "tenant-setup-members" => "members_grid",
            "tenant-setup-roles" => "roles_grid",
            "tenant-setup-companies" => "companies_grid",
            _ => "settings_grid",
        };
        table.zoom = columns.zoom;
        table.suggestions = columns.flex_suggestions();
        table.add_query = &columns.add_query;
        table.caption = caption;
        table.framed = false;
        table.actions = actions;
        table.empty = Some(TableEmpty::Content(empty));
        render(table)
    }

    pub(super) async fn owner_section(&mut self, db: &Db, setup: &Scope) -> Result<Html> {
        const ID: &str = "tenant-setup-owner";
        const ABOUT: &str = "Who holds this tenant's Tenant Owner role.";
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
        let table = Self::table(ID, "Owner", &self.owner_columns, rows, empty, false)?;
        Self::section(ID, "Owner", count, ABOUT, Html::EMPTY, table)
    }

    pub(super) async fn members_section(&mut self, db: &Db, setup: &Scope) -> Result<Html> {
        const ID: &str = "tenant-setup-members";
        const ABOUT: &str =
            "Everyone with an account in this tenant, and invitations not yet accepted.";
        let page = self
            .members(db, setup, Vec::new(), self.members.page)
            .await?;
        let mut rows = Vec::with_capacity(page.entries.len());
        for entry in &page.entries {
            let actions = match entry.invitation {
                Some(invitation) if entry.membership == Membership::Invited => {
                    render(IconButton {
                        id: &format!("{ID}-{}-revoke", entry.id),
                        kind: IconKind::Danger,
                        title: "Revoke invitation",
                        event: "request_revoke",
                        name: "id",
                        value: &invitation.to_string(),
                        ..IconButton::new("delete", &format!("Revoke {}'s invitation", entry.name))
                    })?
                }
                _ => Html::EMPTY,
            };
            rows.push(Self::member_row(entry, ID, actions)?);
        }
        self.member_columns.load(&rows, |row| row.key.clone());
        let counts = PageCounts::new(self.members.page, PAGE_SIZE, page.total_entries);
        let mut body = Self::table(
            ID,
            "Members",
            &self.member_columns,
            rows,
            Html::text("No members or invitations yet."),
            true,
        )?;
        body.push(&render(Pagination {
            page_event: "members_page",
            ..Pagination::new("tenant-setup-members-pages", counts, PAGE_SIZES)
        })?);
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

    pub(super) async fn roles_section(&mut self, db: &Db, setup: &Scope) -> Result<Html> {
        const ID: &str = "tenant-setup-roles";
        const ABOUT: &str = "The roles members can hold here, and how many hold each.";
        let roles = {
            let client = db.get().await?;
            bilibi_authz::authorize_key(&**client, setup, bilibi_authz::roles::LIST).await?;
            self.roles(&**client, setup, "").await?
        };
        let mut rows = Vec::with_capacity(roles.len());
        for role in &roles {
            let mut row = FlexRow::new(role.id.to_string())
                .slot("name", Html::text(&role.name))
                .slot(
                    "access",
                    Html::text(if role.grant_all {
                        "Full access"
                    } else {
                        "Chosen permissions"
                    }),
                )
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
        let count = Some(rows.len());
        let table = Self::table(
            ID,
            "Roles",
            &self.role_columns,
            rows,
            Html::text("This tenant has no roles."),
            false,
        )?;
        Self::section(ID, "Roles", count, ABOUT, Html::EMPTY, table)
    }

    pub(super) async fn companies_section(&mut self, db: &mut Db, setup: &Scope) -> Result<Html> {
        const ID: &str = "tenant-setup-companies";
        const ABOUT: &str =
            "The companies of this tenant and their own facts. Click a value to change it.";
        let listed = self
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
        let total = listed["meta"]["page"]["total"].as_u64().unwrap_or(0);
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
        let counts = PageCounts::new(self.companies.page, PAGE_SIZE, total);
        let mut body = Self::table(
            ID,
            "Companies",
            &self.company_columns,
            rows,
            Html::text("This tenant has no companies."),
            false,
        )?;
        body.push(&render(Pagination {
            page_event: "companies_page",
            ..Pagination::new("tenant-setup-companies-pages", counts, PAGE_SIZES)
        })?);
        Self::section(
            ID,
            "Companies",
            Some(usize::try_from(total).unwrap_or(usize::MAX)),
            ABOUT,
            Html::EMPTY,
            body,
        )
    }

    pub(super) async fn settings_section(&mut self, db: &mut Db, setup: &Scope) -> Result<Html> {
        const ID: &str = "tenant-setup-settings";
        const ABOUT: &str =
            "Settings this tenant's administrators manage. Click a value to change it.";
        let listed = self
            .pages
            .contracts
            .read(db, setup, SETTINGS_LIST, &json!({}))
            .await
            .map_err(crate::web::contract_error)?;
        let mut rows = Vec::new();
        for setting in listed["result"]["settings"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let key = setting["key"].as_str().ok_or(Error::Internal)?;
            let dom = format!("setting-{}", key.replace(['.', '_'], "-"));
            let value = if setting["secret"] == true {
                if setting["secret_is_set"] == true {
                    "Set".to_owned()
                } else {
                    "Not set".to_owned()
                }
            } else {
                match &setting["value"] {
                    Value::Null => String::new(),
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                }
            };
            let label = setting["label"].as_str().unwrap_or(key);
            let mut inline = InlineField::new(&dom, "value", label, value)
                .allow_empty()
                .status(self.statuses.get(&dom));
            inline.id_value = key.to_owned();
            inline.save_event = "save_setting".into();
            if setting["secret"] == true || setting["set_supported"] != true {
                inline = inline.readonly();
            }
            let source = match setting["source"].as_str() {
                Some("tenant") => "This tenant",
                Some("global") => "The installation",
                _ => "The default",
            };
            let mut row = FlexRow::new(key)
                .slot("label", Html::text(label))
                .slot("value", render(InlineEdit { field: inline })?)
                .slot("source", Html::text(source));
            if setting["set_for_tenant"] == true && setting["secret"] != true {
                row.actions = render(IconButton {
                    id: &format!("{dom}-restore"),
                    title: "Use the inherited value",
                    event: "restore_setting",
                    name: "key",
                    value: key,
                    ..IconButton::new("arrow-uturn-left", &format!("Use the inherited {label}"))
                })?;
            }
            row.dom_id = Some(dom);
            rows.push(row);
        }
        self.setting_columns.load(&rows, |row| row.key.clone());
        let count = Some(rows.len());
        let table = Self::table(
            ID,
            "Settings",
            &self.setting_columns,
            rows,
            Html::text("This tenant has no settings its administrators manage."),
            true,
        )?;
        Self::section(ID, "Settings", count, ABOUT, Html::EMPTY, table)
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
            id: "tenant-setup-invitation-cancel",
            event: "cancel_invite",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "tenant-setup-invitation-send",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Sending…",
            body: Html::text("Send invitation"),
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
        render(ConfirmDialog {
            id: "tenant-setup-revoke",
            consequence: &format!("{}'s invitation will be revoked.", revoking.name),
            detail:
                "The invitation link will stop working and the pending membership will be removed.",
            confirm: "Revoke",
            working: "Revoking…",
            confirm_event: "confirm_revoke",
            cancel_event: "cancel_revoke",
        })
    }
}
