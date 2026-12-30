//! The connections page as rendered.
use super::*;

impl ConnectionsPage {
    pub(in crate::web) async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        self.role_cap_columns.ready(db, scope).await?;
        let (rows, error) = match self.pages.access.list_connections(db, scope).await {
            Ok(rows) => (rows, None),
            Err(error) => {
                refusal(error)?;
                (
                    Vec::new(),
                    Some("Use your own account to manage connections."),
                )
            }
        };
        let (display, last_use, tenant_ai_enabled, can_manage_tenant_switch, role_caps_entries) = {
            let client = db.get().await?;
            let display = self.pages.display(&**client, scope).await?;
            let tenant_ai_enabled =
                crate::tenant_switch::is_enabled(&**client, &self.pages.settings, scope.tenant())
                    .await?;
            let last_use = if error.is_none() {
                self.pages
                    .integration
                    .own_agent_last_use(&**client, scope)
                    .await?
            } else {
                Default::default()
            };
            let can_manage_tenant_switch = error.is_none()
                && bilibi_authz::holds_proof(&**client, scope, crate::MANAGE_TENANT_SWITCH)
                    .await
                    .unwrap_or(false);
            let role_caps_entries = if error.is_none()
                && bilibi_authz::holds_proof(&**client, scope, crate::MANAGE_PERMISSION_CAPS)
                    .await
                    .unwrap_or(false)
            {
                Some(
                    crate::role_caps::list_role_caps(&**client, &self.pages.settings, scope)
                        .await?,
                )
            } else {
                None
            };
            (
                display,
                last_use,
                tenant_ai_enabled,
                can_manage_tenant_switch,
                role_caps_entries,
            )
        };
        // Ended connections stay under **Show earlier connections**, so the
        // table lists only the connections that can still act.
        let can_save = error.is_none()
            && tenant_ai_enabled
            && bilibi_authz::holds_proof(
                &**db.get().await?,
                scope,
                crate::contributions::CHAT_VIEW,
            )
            .await?;
        let company = scope.current_company().map(|id| id.get());
        let mut apps = Vec::new();
        let mut needs_sign_in = false;
        if can_save {
            let client = db.get().await?;
            for app in &rows {
                if crate::standing::can_run(&self.pages.access, &**client, app, company).await? {
                    apps.push(app);
                }
            }
            if apps.is_empty() {
                for app in &rows {
                    needs_sign_in |= crate::standing::needs_company_sign_in(
                        &self.pages.access,
                        &**client,
                        app,
                        company,
                    )
                    .await?;
                }
            }
        }
        let connected = !apps.is_empty();
        let needs_timer = apps.iter().any(|app| !app.chat_push_configured);
        let context = crate::standing::ui::job_context(db, scope).await?;
        let jobs = self
            .pages
            .registry
            .ready_jobs
            .iter()
            .enumerate()
            .map(|(index, (key, job))| {
                Ok((
                    job.title,
                    format!("{}\n{context}", job.prompt()),
                    crate::standing::ui::save_control(key, index, &apps)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let has_earlier = rows.iter().any(|row| row.revoked_at.is_some());
        let rows = rows
            .into_iter()
            .filter(|row| row.revoked_at.is_none() || self.show_earlier)
            .map(|row| {
                Ok(ConnectionRow {
                    last_used: last_use
                        .get(&row.id.to_string())
                        .map(|at| {
                            let instant =
                                instant(&display, format!("connection-{}-used", row.id), *at)?;
                            Html::render(&ConnectionInstant { instant })
                                .map_err(|_| Error::Internal)
                        })
                        .transpose()?
                        .unwrap_or_else(|| Html::text("Not used yet")),
                    latest_refusal: row
                        .last_refusal
                        .as_ref()
                        .filter(|refusal| {
                            refusal.tenant == Some(scope.tenant())
                                && last_use
                                    .get(&row.id.to_string())
                                    .is_none_or(|at| *at <= refusal.occurred_at)
                        })
                        .map(|refusal| {
                            let instant = instant(
                                &display,
                                format!("connection-{}-refusal", row.id),
                                refusal.occurred_at,
                            )?;
                            let reason = crate::refusal_reason(&refusal.code);
                            Html::render(&ConnectionRefusalCell { reason, instant })
                                .map_err(|_| Error::Internal)
                        })
                        .transpose()?
                        .unwrap_or(Html::EMPTY),
                    id: row.id.to_string(),
                    dom_id: format!("connections-{}", row.id),
                    toggle_id: format!("connection-toggle-{}", row.id),
                    revoke_id: format!("revoke-{}", row.id),
                    approved_client: row.approved_client,
                    enabled: row.enabled,
                    permission: if row.revoked_at.is_some() {
                        Html::EMPTY
                    } else {
                        let id_text = row.id.to_string();
                        let control = Html::render(&IconButton {
                            id: &format!("connection-permission-{}", row.id),
                            title: "Change permissions",
                            event: "permission",
                            name: "id",
                            value: &id_text,
                            ..IconButton::edit("Change permissions")
                        })
                        .map_err(|_| Error::Internal)?;
                        Html::render(&AutoSaveCell {
                            label: row.permission.label(),
                            control,
                        })
                        .map_err(|_| Error::Internal)?
                    },
                    chat_delivery: if row.revoked_at.is_some() {
                        Html::EMPTY
                    } else {
                        let id_text = row.id.to_string();
                        let control = Html::render(&IconButton {
                            id: &format!("connection-chat-push-{}", row.id),
                            title: "Configure chat delivery",
                            event: "chat_push",
                            name: "id",
                            value: &id_text,
                            ..IconButton::edit("Configure chat delivery")
                        })
                        .map_err(|_| Error::Internal)?;
                        Html::render(&AutoSaveCell {
                            label: if let Some(error) = row.chat_push_last_error.as_deref() {
                                error
                            } else if row.chat_push_configured {
                                "Push ready"
                            } else {
                                "Checks in"
                            },
                            control,
                        })
                        .map_err(|_| Error::Internal)?
                    },
                    status: if row.revoked_at.is_some() {
                        crate::end_reason_status(row.end_reason.as_deref())
                    } else {
                        // A connection moved by `core.agent.tenant.switch`
                        // still answers to this page's switch and Revoke.
                        if !row.working_available && row.enabled {
                            format!(
                                "Unavailable · {}",
                                crate::save_without_asking_ui::UNAVAILABLE
                            )
                        } else if let Some(tenant) = row.working_in.as_ref() {
                            if !row.working_tenant_ai_enabled {
                                format!("Working in {tenant} · AI Connect is off")
                            } else {
                                format!("Working in {tenant}")
                            }
                        } else {
                            // Whether the app has ever called is the Last used
                            // column's job; this page cannot know it is live now.
                            String::new()
                        }
                    },
                    seen: row
                        .seen_agent_ids
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", "),
                    client_identity: row
                        .observed_clients
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", "),
                    self_report: {
                        let mut reports: Vec<_> = row.self_reported_agents.into_iter().collect();
                        reports.sort_by(|a, b| (&b.1, &b.0).cmp(&(&a.1, &a.0)));
                        reports
                            .into_iter()
                            .map(|(report, _)| report)
                            .collect::<Vec<_>>()
                            .join(", ")
                    },
                    revoked: row.revoked_at.is_some(),
                    agent_id: row.label,
                    handle: row.handle,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let rows = rows
            .into_iter()
            .map(|row| {
                let name = if row.revoked {
                    Html::text(&row.agent_id)
                } else {
                    let field_id = format!("connection-label-{}", row.id);
                    let mut field = InlineField::new(&field_id, "label", "App name", &row.agent_id)
                        .status(self.rename_statuses.get(&field_id))
                        .allow_empty();
                    field.id_value = row.id.clone();
                    field.save_event = "rename_connection_label".into();
                    Html::render(&InlineEdit { field }).map_err(|_| Error::Internal)?
                };
                let handle = if row.revoked {
                    let trimmed = row.handle.trim();
                    if trimmed.is_empty() {
                        Html::EMPTY
                    } else {
                        Html::text(&format!("@{trimmed}"))
                    }
                } else {
                    let field_id = format!("connection-handle-{}", row.id);
                    let mut field = InlineField::new(&field_id, "handle", "Handle", &row.handle)
                        .status(self.rename_statuses.get(&field_id));
                    field.id_value = row.id.clone();
                    field.save_event = "rename_connection_handle".into();
                    Html::render(&InlineEdit { field }).map_err(|_| Error::Internal)?
                };
                let status = if row.revoked {
                    Html::text(&row.status)
                } else {
                    Html::render(&ConnectionStatus {
                        toggle: Html::render(&Toggle {
                            on: row.enabled,
                            label: &format!("{} connection", row.agent_id),
                            id: &row.toggle_id,
                            event: if row.enabled {
                                "switch_off"
                            } else {
                                "switch_on"
                            },
                            name: "id",
                            value: &row.id,
                            ..Toggle::default()
                        })
                        .map_err(|_| Error::Internal)?,
                        detail: &row.status,
                    })
                    .map_err(|_| Error::Internal)?
                };
                let mut rendered = FlexRow::new(&row.id)
                    .slot("agent", name)
                    .slot("handle", handle)
                    .slot("approved_client", Html::text(&row.approved_client))
                    .slot("last_used", row.last_used)
                    .slot("status", status)
                    .slot("latest_refusal", row.latest_refusal)
                    .slot("permission", row.permission)
                    .slot("chat_delivery", row.chat_delivery)
                    .slot(
                        "seen",
                        if row.seen.is_empty() {
                            Html::EMPTY
                        } else {
                            Html::render(&Badge::status(BadgeKind::Warning, &row.seen))
                                .map_err(|_| Error::Internal)?
                        },
                    )
                    .slot("self_report", Html::text(&row.self_report))
                    .slot("client_identity", Html::text(&row.client_identity));
                rendered.dom_id = Some(row.dom_id);
                if !row.revoked {
                    rendered.actions = Html::render(&IconButton {
                        id: &row.revoke_id,
                        event: "revoke",
                        name: "id",
                        value: &row.id,
                        ..IconButton::new("unlink", "Revoke connection")
                    })
                    .map_err(|_| Error::Internal)?;
                }
                Ok(rendered)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut rows = rows;
        if error.is_none() {
            let other = self
                .pages
                .access
                .connections_in_other_memberships(db, scope)
                .await
                .map_err(|error| match refusal(error) {
                    Err(error) => error,
                    Ok(_) => Error::Forbidden,
                })?;
            rows.extend(other.into_iter().map(|row| {
                let mut preview = FlexRow::new(format!("membership-{}", row.id))
                    .slot("agent", Html::text(&row.label))
                    .slot("handle", Html::EMPTY)
                    .slot("latest_refusal", Html::EMPTY)
                    .slot(
                        "status",
                        Html::text(&format!(
                            "Connected in {} only. Approve again to use here.",
                            row.tenant
                        )),
                    );
                preview.dom_id = Some(format!("membership-connection-{}", row.id));
                preview
            }));
        }
        // A connection held in another tenant has a key of its own and loads nothing.
        let ids: Vec<String> = rows
            .iter()
            .map(|row| row.key.clone())
            .filter(|key| key.parse::<i64>().is_ok())
            .collect();
        CONNECTIONS.load(db, scope, &mut self.columns, ids).await?;
        let mut table = FlexTable::new("agent-connections", self.columns.flex_columns(), rows)
            .phone_columns(&["agent", "status", "permission", "handle", "chat_delivery"]);
        self.columns.apply_to(&mut table);
        table.actions = true;
        table.empty = Some(TableEmpty::State(if let Some(error) = error {
            EmptyState::missing("Connections unavailable", error).id("connections-error")
        } else {
            EmptyState::missing("No AI bots connected", "").id("connections-empty")
        }));
        let render = |rendered: askama::Result<Html>| rendered.map_err(|_| Error::Internal);
        let auto_save_modal = match &self.pending_permission {
            Some(pending) => {
                crate::save_without_asking_ui::render_modal("connections-permission", pending)?
            }
            None => Html::EMPTY,
        };
        let chat_push_modal = match &self.pending_chat_push {
            Some(pending) => crate::chat_push_ui::render_modal(pending)?,
            None => Html::EMPTY,
        };
        let role_cap_modal = match &self.pending_role_cap {
            Some(pending) if role_caps_entries.is_some() => {
                crate::role_caps_ui::render_modal(pending)?
            }
            _ => Html::EMPTY,
        };
        let mut tenant_admin = Html::EMPTY;
        if can_manage_tenant_switch || role_caps_entries.is_some() {
            tenant_admin.push(&crate::tenant_switch_ui::render_heading(
                &scope.tenant_name,
            )?);
            if can_manage_tenant_switch {
                tenant_admin.push(&crate::tenant_switch_ui::render_control(tenant_ai_enabled)?);
            }
            if let Some(entries) = role_caps_entries.as_deref() {
                let codes = entries.iter().map(|entry| entry.code.clone());
                crate::role_caps_ui::ROLES
                    .load(db, scope, &mut self.role_cap_columns, codes)
                    .await?;
                tenant_admin.push(&crate::role_caps_ui::render_section(
                    &self.role_cap_columns,
                    entries,
                )?);
            }
        }
        let setup = self.setup(db, scope).await?;
        let show_ownership = {
            let client = db.get().await?;
            bilibi_tenancy::ownership_visible(&**client, scope).await?
        };
        let prompt = setup.as_ref().map(|setup| setup.prompt.clone());
        let show_setup = prompt.is_some();
        html(ConnectionsView {
            connected,
            needs_timer,
            needs_sign_in,
            jobs,
            flash: flash_map(self.flash.as_ref()),
            header: render(Html::render(&bilibi_ui::Header {
                title: Html::text("My settings"),
                ..bilibi_ui::Header::default()
            }))?,
            show_ownership,
            table: render(Html::render(&table))?,
            history: if has_earlier {
                render(Html::render(&Button {
                    class: "mt-2",
                    event: if self.show_earlier {
                        "hide_earlier"
                    } else {
                        "show_earlier"
                    },
                    body: Html::text(if self.show_earlier {
                        "Hide earlier connections"
                    } else {
                        "Show earlier connections"
                    }),
                    ..Button::default()
                }))?
            } else {
                Html::EMPTY
            },
            pending: self.pending,
            pending_tenant_ai_off: self.pending_tenant_ai_off && can_manage_tenant_switch,
            tenant_ai_enabled,
            auto_save_modal,
            chat_push_modal,
            role_cap_modal,
            tenant_admin,
            can_manage_tenant_switch,
            show_setup,
            prompt_text: prompt.unwrap_or_default(),
            local_help: setup.as_ref().is_some_and(|setup| setup.local_only),
            plugin: setup.as_ref().is_some_and(|setup| setup.plugin),
            plugin_href: crate::PLUGIN_DOWNLOAD,
            device_href: crate::DEVICE_PAGE,
            address: setup
                .as_ref()
                .map(|setup| setup.address.clone())
                .unwrap_or_default(),
            server_name: setup.map(|setup| setup.server_name).unwrap_or_default(),
        })
    }
}
