//! Reading and drawing the company pages.
use super::*;

impl CompanyPage {
    pub(super) async fn draw(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.refresh_views(db, scope).await?;
        if self.operation != "list" {
            self.departments_columns.ready(db, scope).await?;
            self.children_columns.ready(db, scope).await?;
            self.duplicate_columns.ready(db, scope).await?;
            let definitions = {
                let client = db.get().await?;
                crate::field_contributions::custom_fields()?
                    .active(
                        &**client,
                        scope,
                        crate::field_contributions::CUSTOM_RECORD_TYPE,
                    )
                    .await?
            };
            if self.operation == "create" {
                self.reconcile_custom(&definitions);
            }
            self.custom_pickers.hits.clear();
            for definition in definitions
                .iter()
                .filter(|d| d.kind == bilibi_custom_fields::Kind::Reference)
            {
                let name = format!("cf_{}", definition.key);
                if let Some(query) = self
                    .custom_pickers
                    .queries
                    .get(&name)
                    .filter(|q| !q.trim().is_empty())
                {
                    let hits = crate::field_contributions::custom_fields()?
                        .reference_hits(db, scope, definition, query)
                        .await?;
                    self.custom_pickers.hits.insert(name, hits);
                }
            }
            self.search_parents(db, scope).await?;
        }
        let mut chosen: Vec<_> = self.custom_pickers.chosen.values_mut().collect();
        for chunk in chosen.chunks_mut(100) {
            let references: Vec<_> = chunk.iter().map(|held| held.reference.clone()).collect();
            let current = self.records.resolve(db, scope, &references).await?;
            for (held, resolved) in chunk.iter_mut().zip(current) {
                **held = resolved;
            }
        }
        if let Some((id, label)) = self.parent_chosen.clone() {
            let current = self
                .records
                .resolve(
                    db,
                    scope,
                    &[bilibi_records::Reference::new("company", id.to_string())],
                )
                .await?;
            match current.into_iter().next().and_then(|r| r.label) {
                Some(resolved) => self.parent_chosen = Some((id, resolved)),
                None if label.is_empty() => self.parent_chosen = None,
                None => self.parent_chosen = Some((id, "Restricted".into())),
            }
        }
        let client = db.get_mut_to_read().await?;
        let masked = list_masked(client, scope).await?;
        let html = match self.operation {
            "list" => {
                // Whoever may not see how companies relate gets neither the
                // filters nor the column, even from an old link.
                let reach = crate::standing::reach(&**client, scope).await?;
                if reach.is_none() {
                    self.params.filters.remove("own");
                }
                let roles = crate::standing::role_choices(&**client, scope, &reach).await?;
                if self
                    .params
                    .filters
                    .get("relationship")
                    .is_some_and(|code| !roles.iter().any(|role| role.code == *code))
                {
                    self.params.filters.remove("relationship");
                }
                let offers_own = reach.is_some();
                let mut query = query_params(&self.params);
                query.field_filters = self.field_filters.clone();
                let mut listed =
                    crate::list_fields::list(&mut *client, scope, &query, SearchFields::All)
                        .await?;
                let page = &listed.page;
                if !page.sort.is_empty() && page.sort != query.sort {
                    self.params.sort_by = Some(page.sort.clone());
                    self.params.sort_dir = Some(SortDir::Asc);
                    query.sort = page.sort.clone();
                    query.dir = "asc".into();
                }
                let last = ((page.total + self.params.page_size as i64 - 1)
                    / self.params.page_size as i64) as u64;
                if !page.limited && self.params.clamp_to_last_page(last, true) {
                    query.page = self.params.page as i64;
                    listed =
                        crate::list_fields::list(&mut *client, scope, &query, SearchFields::All)
                            .await?;
                }
                let crate::list_fields::Listed { page, offers } = listed;
                let (catalog, available) = match offers {
                    Some(offers) => offers,
                    None => {
                        let catalog = bilibi_grid::Catalog::for_scope(&**client, scope).await?;
                        let available =
                            crate::list_fields::available(&**client, scope, &catalog, &masked)
                                .await?;
                        (catalog, available)
                    }
                };
                self.custom_sorts = available
                    .iter()
                    .filter(|field| field.custom.is_some() && field.kind.sortable())
                    .map(|field| field.id.clone())
                    .collect();
                let custom = if masked != self.masked {
                    Some(
                        crate::field_contributions::custom_fields()?
                            .active(
                                &**client,
                                scope,
                                crate::field_contributions::CUSTOM_RECORD_TYPE,
                            )
                            .await?,
                    )
                } else {
                    None
                };
                let locale = self.locales.resolve(&**client, scope, None).await?;
                let display = self
                    .datetime
                    .display(&**client, scope, None, locale.locale)
                    .await?;
                let company_ids = page
                    .rows
                    .iter()
                    .map(|company| company.id)
                    .collect::<Vec<_>>();
                let extension_values =
                    crate::field_contributions::read(&**client, scope, &company_ids).await?;
                let custom_values =
                    crate::field_contributions::custom_read(&**client, scope, &company_ids).await?;
                db.release();
                if let Some(custom) = custom {
                    let query = self.columns.params();
                    self.columns = views::columns(self.views.clone(), &masked, &custom)?;
                    self.columns.from_params(db, scope, &query).await?;
                    self.masked = masked.clone();
                }
                self.columns
                    .load_in(
                        db,
                        scope,
                        catalog,
                        &page
                            .rows
                            .iter()
                            .map(|row| serde_json::json!(row.id))
                            .collect::<Vec<_>>(),
                        &display,
                    )
                    .await?;
                let loaded_columns = std::mem::replace(
                    &mut self.columns,
                    views::columns(self.views.clone(), &masked, &[])?,
                );
                self.columns = loaded_columns
                    .with_record_slots(&views::record_slots(&masked)?)
                    .map_err(|_| Error::Internal)?;
                let add_to = self.records.add_to(db, scope, "company").await?;
                views::list(
                    db,
                    scope,
                    &page,
                    &query,
                    &self.columns,
                    self.framed,
                    views::ExtensionListFields {
                        masked: &masked,
                        values: &extension_values,
                        custom_values: &custom_values,
                        display: &display,
                        picklists: &self.picklists,
                        filters: &self.field_filters,
                        available: &available,
                        filter_notice: &self.filter_notice,
                        roles: &roles,
                        offers_own,
                    },
                    &add_to,
                )
                .await?
            }
            "detail" => {
                let id = self.id.ok_or(Error::Invalid)?;
                let locale = self.locales.resolve(&**client, scope, None).await?;
                let display = self
                    .datetime
                    .display(&**client, scope, None, locale.locale)
                    .await?;
                let time_zone = self.company.time_zone(&**client, scope, id).await?;
                let zone_hits = if self.zone_changing {
                    bilibi_datetime::timezone_hits(&self.zone_query, Some(&time_zone.effective))
                } else {
                    Vec::new()
                };
                let allowed_panels =
                    detail_tabs::allowed_panels(&self.record_panels, &**client, scope, id).await?;
                db.release();
                let facts = self
                    .facts
                    .record_facts(db, scope, "core/company", &id.to_string())
                    .await;
                let out = detail::detail(
                    db,
                    scope,
                    id,
                    &self.picklists,
                    detail::DetailState {
                        service: &self.company,
                        tab: &self.tab,
                        allowed_panels: &allowed_panels,
                        facts: &facts,
                        statuses: &self.statuses,
                        pending: self.pending.as_ref(),
                        notice: self.notice.as_ref(),
                        pending_activity: self.pending_activity.as_ref(),
                        departments_columns: &mut self.departments_columns,
                        children_columns: &mut self.children_columns,
                        workspace: self.framed,
                        display: &display,
                        zone: views::ZonePicker {
                            zone: &time_zone,
                            query: &self.zone_query,
                            hits: &zone_hits,
                            changing: self.zone_changing,
                        },
                        parent: views::ParentPicker {
                            query: &self.parent_query,
                            hits: self.records.picker_hits(&self.parent_hits),
                            chosen: None,
                            changing: self.parent_changing,
                        },
                        custom: &self.custom_pickers,
                    },
                )
                .await?;
                self.tab = out.active_tab;
                self.mounted_panels = out.mounted_panels;
                out.html
            }
            "create" => {
                if self.duplicate_likely {
                    let (new, ..) = create::new_company(&self.form);
                    if crate::DuplicateQuery::from(&new).uses_restricted_field(&masked) {
                        self.clear_duplicate_review();
                    } else if !self.duplicate_candidates.is_empty()
                        && !crate::duplicates::can_list(&**client, scope).await?
                    {
                        self.duplicate_candidates.clear();
                        self.duplicate_review_revision += 1;
                    }
                }
                if !self.duplicate_candidates.is_empty() {
                    let ids = self.duplicate_candidates.iter().map(|found| found.id);
                    create::DUPLICATES
                        .load(db, scope, &mut self.duplicate_columns, ids)
                        .await?;
                }
                let client = db.get().await?;
                create::create(
                    &**client,
                    scope,
                    &self.picklists,
                    create::CreateState {
                        values: &self.form,
                        errors: &self.errors,
                        candidates: &self.duplicate_candidates,
                        columns: &self.duplicate_columns,
                        confirming: self.confirming_duplicate,
                        confirm_key: &self.duplicate_review_revision.to_string(),
                        likely: self.duplicate_likely,
                        reason: &self.duplicate_reason,
                        parent: self.parent_picker(),
                        custom: &self.custom_pickers,
                    },
                )
                .await?
            }
            _ => return Err(Error::NotFound),
        };
        Ok(LiveBody {
            html,
            query: match self.operation {
                "list" => self.query(),
                "detail" if self.tab != detail::DEFAULT_TAB => {
                    HashMap::from([("tab".into(), self.tab.clone())])
                }
                _ => HashMap::new(),
            },
            notice: self.live_notice.take(),
            rows: 1,
            ..LiveBody::default()
        })
    }
    /// Takes the field conditions the toolbar posted: a condition whose field
    /// is cleared goes, a changed field starts again on its first comparison,
    /// and a field picked in the "add" box becomes one more condition.
    pub(super) fn apply_field_filters(&mut self, posted: &Value) {
        let get = |key: String| posted.get(&key).and_then(Value::as_str);
        let mut too_long = false;
        let mut changed = false;
        let mut index = 0;
        self.field_filters.retain_mut(|filter| {
            let row = index;
            let part = |name: &str| get(format!("filters[c{row}_{name}]"));
            index += 1;
            let Some(field) = part("field") else {
                return true;
            };
            let operator = part("operator").unwrap_or_default();
            let value = part("value").unwrap_or_default();
            too_long |= value.len() > crate::list_fields::MAX_FILTER_DRAFT_BYTES
                || field.len() > 160
                || operator.len() > 20;
            let field = bounded_filter(field, 160);
            if field != filter.field {
                filter.value.clear();
                filter.operator = "eq".into();
                filter.field = field;
                changed = true;
            } else {
                let operator = bounded_filter(operator, 20);
                let value = bounded_filter(value, crate::list_fields::MAX_FILTER_DRAFT_BYTES);
                changed |= operator != filter.operator || value != filter.value;
                filter.operator = operator;
                filter.value = value;
            }
            !filter.field.is_empty()
        });
        let added = get("filters[add_field]".into()).unwrap_or_default();
        if !added.is_empty() && self.field_filters.len() < crate::list_fields::MAX_FILTERS {
            self.field_filters.push(crate::FieldFilter {
                field: bounded_filter(added, 160),
                operator: "eq".into(),
                value: String::new(),
            });
            changed = true;
        }
        self.filter_notice = if too_long {
            "This filter draft is too long and was shortened; it was not applied.".into()
        } else {
            String::new()
        };
        if changed {
            self.params.page = 1;
        }
    }
    pub(super) fn sort(&mut self, field: &str) -> Result<()> {
        if self.operation != "list" || !self.params.next_sort(field) {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
