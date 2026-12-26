//! `Unanswered` tab of `/knowledge` (`core_knowledge_gaps`) and shared tab
//! event dispatching for gaps, templates, and languages.
use super::{
    article_path, audience_label,
    list::KnowledgeTab,
    render,
    tabs_admin::{LanguageModal, TemplateModal},
    Clock, Pages,
};
use crate::GapQuery;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    flex_table::Cell, list_state::InvalidPageSize, params, status_badge, ActionLink, BadgeKind,
    BuiltinColumn, Button, Card, Choice, Cluster, EmptyState, Filter as ListFilter, FilterToolbar,
    FlexRow, FlexTable, Html, ListColumns, ListSpec, ListState, PageCounts, Pagination, StatusKind,
    TableEmpty, ToolbarControl,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "core/knowledge",
    static GAPS = bilibi_table_columns::TableColumns::new("core_knowledge_gaps")
        .viewed_by(&[crate::VIEW])
        .labels(&[
            ("sample_question", "Question"),
            ("ask_count", "Asked"),
            ("first_asked_at", "First asked"),
            ("last_asked_at", "Last asked"),
            ("resolved_at", "Resolved"),
            ("expires_at", "Retention ends"),
        ])
        .shown(&[
            ("sample_question", "question"),
            ("audience", "audience"),
            ("language", "language"),
            ("ask_count", "count"),
            ("status", "status"),
            ("last_asked_at", "asked"),
        ])
        .exclude(&[
            ("topic_hash", "An internal digest used to group similar questions"),
        ]);
}

static GAPS_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: vec![25, 50, 100],
        default_page_size: 25,
        page_size_param: "per_page".into(),
        invalid_page_size: InvalidPageSize::Default,
        filters: BTreeMap::from([
            ("tab".into(), ListFilter::string("unanswered")),
            ("status".into(), ListFilter::string("open")),
            ("audience".into(), ListFilter::string("all")),
        ]),
        omit_blank: vec!["search".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("knowledge gaps list spec")
});

#[derive(Clone)]
pub(crate) enum ConfirmTarget {
    Category { id: i64, version: i64, name: String },
    Template { id: i64, version: i64, name: String },
    Language { code: String, name: String },
}

pub(crate) struct TabsState {
    pub gap_list: ListState,
    pub gap_columns: ListColumns,
    pub template_columns: ListColumns,
    pub language_columns: ListColumns,
    pub template_modal: Option<TemplateModal>,
    pub language_modal: Option<LanguageModal>,
    pub confirm: Option<ConfirmTarget>,
}

impl TabsState {
    pub fn new(query: &HashMap<String, String>) -> Result<Self> {
        let gap_list = ListState::parse(query, GAPS_SPEC.clone()).unwrap_or_else(|_| {
            ListState::parse(&HashMap::new(), GAPS_SPEC.clone()).expect("default gaps list")
        });
        Ok(Self {
            gap_list,
            // columns: GAPS
            gap_columns: ListColumns::mount(
                "knowledge-gaps",
                vec![
                    BuiltinColumn::new("question", "Question"),
                    BuiltinColumn::new("audience", "Audience"),
                    BuiltinColumn::new("language", "Language"),
                    BuiltinColumn::new("count", "Asked"),
                    BuiltinColumn::new("status", "Status"),
                    BuiltinColumn::new("asked", "Last asked"),
                    BuiltinColumn::new("actions", "Actions"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            // columns: TEMPLATES
            template_columns: ListColumns::mount(
                "knowledge-templates",
                vec![
                    BuiltinColumn::new("name", "Name"),
                    BuiltinColumn::new("length", "Characters"),
                    BuiltinColumn::new("updated", "Updated"),
                    BuiltinColumn::new("actions", "Actions"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            // columns: LANGUAGES
            language_columns: ListColumns::mount(
                "knowledge-languages",
                vec![
                    BuiltinColumn::new("name", "Language"),
                    BuiltinColumn::new("code", "Code"),
                    BuiltinColumn::new("default", "Default"),
                    BuiltinColumn::new("actions", "Actions"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            template_modal: None,
            language_modal: None,
            confirm: None,
        })
    }

    pub fn apply_params(
        &mut self,
        tab: KnowledgeTab,
        query: &HashMap<String, String>,
    ) -> Result<()> {
        if tab == KnowledgeTab::Unanswered {
            self.gap_list =
                ListState::parse(query, GAPS_SPEC.clone()).map_err(|_| Error::Invalid)?;
        }
        Ok(())
    }

    pub async fn render_unanswered(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        clock: &Clock,
        can_author: bool,
        can_manage: bool,
    ) -> Result<(Html, usize)> {
        let status_filter = match self.gap_list.filters["status"].as_str() {
            "all" => None,
            other => Some(other.to_owned()),
        };
        let aud_filter = match self.gap_list.filters["audience"].as_str() {
            "all" | "" => None,
            other => Some(other.to_owned()),
        };
        let page = pages
            .knowledge
            .gaps(
                db,
                scope,
                &GapQuery {
                    status: status_filter,
                    audience: aud_filter,
                    language: None,
                    text: self.gap_list.search.chars().take(200).collect(),
                    page: i64::try_from(self.gap_list.page).unwrap_or(1).max(1),
                    page_size: i64::try_from(self.gap_list.page_size).unwrap_or(25),
                },
            )
            .await?;

        let filtered = !self.gap_list.search.trim().is_empty()
            || self.gap_list.filters["status"] != "open"
            || self.gap_list.filters["audience"] != "all";

        let toolbar = FilterToolbar::new(
            "knowledge-gaps-filters",
            vec![
                ToolbarControl::search(
                    "knowledge-gaps-search",
                    "search",
                    "Search unanswered questions",
                    &self.gap_list.search,
                    "Search unanswered questions",
                ),
                ToolbarControl::select(
                    "knowledge-gaps-status",
                    "status",
                    "Status",
                    &self.gap_list.filters["status"],
                    vec![
                        Choice::new("Open", "open"),
                        Choice::new("Resolved", "resolved"),
                        Choice::new("Dismissed", "dismissed"),
                        Choice::new("All statuses", "all"),
                    ],
                ),
                ToolbarControl::select(
                    "knowledge-gaps-audience",
                    "audience",
                    "Audience",
                    &self.gap_list.filters["audience"],
                    vec![
                        Choice::new("All audiences", "all"),
                        Choice::new("Internal", "internal"),
                        Choice::new("Partner", "partner"),
                        Choice::new("External", "external"),
                    ],
                ),
            ],
        );
        let mut out = render(toolbar)?;

        let mut rows = Vec::with_capacity(page.rows.len());
        for gap in &page.rows {
            let gap_badge = match gap.status.as_str() {
                "resolved" => status_badge(BadgeKind::Success, "Resolved"),
                "dismissed" => status_badge(BadgeKind::Neutral, "Dismissed"),
                _ => status_badge(BadgeKind::Warning, "Open"),
            };
            let mut action_parts = Vec::new();
            if let Some(art_id) = gap.article_id {
                action_parts.push(render(ActionLink {
                    id: &format!("knowledge-gap-article-{}", gap.id),
                    href: &article_path(art_id),
                    body: Html::text("Open article"),
                    ..ActionLink::default()
                })?);
            } else if can_author && gap.status == "open" {
                action_parts.push(render(Button {
                    id: &format!("knowledge-gap-write-{}", gap.id),
                    button_type: "button",
                    event: "write_for_gap",
                    name: "gap_id",
                    value: &gap.id.to_string(),
                    body: Html::text("Write article"),
                    ..Button::default()
                })?);
            }
            if can_manage {
                if gap.status == "open" {
                    action_parts.push(render(Button {
                        id: &format!("knowledge-gap-dismiss-{}", gap.id),
                        button_type: "button",
                        event: "dismiss_gap",
                        name: "gap",
                        value: &format!("{}:{}:dismissed", gap.id, gap.version),
                        working: "Dismissing…",
                        body: Html::text("Dismiss"),
                        ..Button::default()
                    })?);
                } else if gap.status == "dismissed" {
                    action_parts.push(render(Button {
                        id: &format!("knowledge-gap-reopen-{}", gap.id),
                        button_type: "button",
                        event: "dismiss_gap",
                        name: "gap",
                        value: &format!("{}:{}:open", gap.id, gap.version),
                        working: "Reopening…",
                        body: Html::text("Reopen"),
                        ..Button::default()
                    })?);
                }
            }
            rows.push(
                FlexRow::new(gap.id.to_string())
                    .cell("question", Cell::text(&gap.sample_question))
                    .cell("audience", Cell::text(audience_label(&gap.audience)))
                    .cell("language", Cell::text(&gap.language))
                    .cell("count", Cell::text(gap.ask_count.to_string()))
                    .slot("status", gap_badge)
                    .cell("asked", clock.instant_cell(&gap.last_asked_at))
                    .slot(
                        "actions",
                        render(Cluster {
                            parts: action_parts,
                        })?,
                    ),
            );
        }

        GAPS.load(
            db,
            scope,
            &mut self.gap_columns,
            page.rows.iter().map(|g| g.id),
        )
        .await?;
        let total = u64::try_from(page.total.max(0)).unwrap_or(0);
        let counts = PageCounts::new(self.gap_list.page, self.gap_list.page_size, total);
        let mut table = FlexTable::new(
            "knowledge-gaps-table",
            self.gap_columns.flex_columns(),
            rows,
        )
        .pagination(Pagination::new(
            "knowledge-gaps-pager",
            counts,
            &GAPS_SPEC.page_sizes,
        ));
        self.gap_columns.apply_to(&mut table);
        table.phone_columns = vec![
            "question", "status", "audience", "language", "count", "actions",
        ];
        table.event = "gaps_grid";
        table.caption = "Unanswered questions";
        table.framed = false;
        table.empty = Some(if filtered {
            TableEmpty::State(EmptyState::missing("No matching questions", ""))
        } else {
            TableEmpty::State(EmptyState::missing(
                "No unanswered questions",
                "Questions that had no matching article appear here.",
            ))
        });

        out.push(&render(Card {
            id: "knowledge-gaps-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok((out, page.rows.len()))
    }

    pub async fn handle_event(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        credential: &str,
        kind: &str,
        value: &Value,
    ) -> Result<Option<(StatusKind, String)>> {
        match kind {
            "gaps_grid" => {
                let vals = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.gap_columns.handle(&vals);
            }
            "templates_grid" => {
                let vals = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.template_columns.handle(&vals);
            }
            "languages_grid" => {
                let vals = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.language_columns.handle(&vals);
            }
            "cancel_confirm" => {
                self.confirm = None;
            }
            "dismiss_gap" => {
                let raw = value["gap"].as_str().ok_or(Error::Invalid)?;
                let mut parts = raw.splitn(3, ':');
                let gap_id: i64 = parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or(Error::Invalid)?;
                let version: i64 = parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or(Error::Invalid)?;
                let status = parts.next().unwrap_or("dismissed");
                return Ok(Some(
                    match pages
                        .submit(
                            db,
                            scope,
                            credential,
                            "dismiss_gap",
                            "core.knowledge.gap.dismiss",
                            json!({"gap_id": gap_id, "version": version, "status": status}),
                            "The question could not be updated.",
                        )
                        .await?
                    {
                        Ok(_) => (
                            StatusKind::Success,
                            if status == "open" {
                                "Question reopened.".into()
                            } else {
                                "Question dismissed.".into()
                            },
                        ),
                        Err(err) => (StatusKind::Error, err.text()),
                    },
                ));
            }
            "open_template" => {
                self.template_modal = Some(TemplateModal::default());
            }
            "close_template" => {
                self.template_modal = None;
            }
            "edit_template" => {
                let id = value["template_id"]
                    .as_str()
                    .and_then(|s| s.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let tpl = pages.knowledge.template(db, scope, id).await?;
                self.template_modal = Some(TemplateModal {
                    editing: Some((tpl.id, tpl.version)),
                    name: tpl.name,
                    body_markdown: tpl.body_markdown,
                    error: None,
                });
            }
            "save_template" => {
                let form =
                    params::form_values_checked(value, "template", crate::MAX_BODY_CHARS + 512)
                        .map_err(Error::refused)?;
                let name = form.get("name").cloned().unwrap_or_default();
                let body = form.get("body_markdown").cloned().unwrap_or_default();
                let mut payload = json!({
                    "name": name.trim(),
                    "body_markdown": body,
                });
                if let Some((id, ver)) = self.template_modal.as_ref().and_then(|m| m.editing) {
                    payload["template_id"] = json!(id);
                    payload["version"] = json!(ver);
                }
                match pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "save_template",
                        "core.knowledge.template.save",
                        payload,
                        "The template could not be saved.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.template_modal = None;
                        return Ok(Some((StatusKind::Success, "Template saved.".into())));
                    }
                    Err(err) => {
                        if let Some(m) = &mut self.template_modal {
                            m.name = name;
                            m.body_markdown = body;
                            m.error = Some(err.text());
                        }
                    }
                }
            }
            "ask_delete_template" => {
                let raw = value["template"].as_str().ok_or(Error::Invalid)?;
                let (id_s, ver_s) = raw.split_once(':').ok_or(Error::Invalid)?;
                let id: i64 = id_s.parse().map_err(|_| Error::Invalid)?;
                let version: i64 = ver_s.parse().map_err(|_| Error::Invalid)?;
                let tpl = pages.knowledge.template(db, scope, id).await?;
                self.confirm = Some(ConfirmTarget::Template {
                    id,
                    version,
                    name: tpl.name,
                });
            }
            "delete_template" => {
                if let Some(ConfirmTarget::Template { id, version, .. }) = self.confirm.take() {
                    return Ok(Some(
                        match pages
                            .submit(
                                db,
                                scope,
                                credential,
                                "delete_template",
                                "core.knowledge.template.delete",
                                json!({"template_id": id, "version": version}),
                                "The template could not be deleted.",
                            )
                            .await?
                        {
                            Ok(_) => (StatusKind::Success, "Template deleted.".into()),
                            Err(err) => (StatusKind::Error, err.text()),
                        },
                    ));
                }
            }
            "open_language" => {
                self.language_modal = Some(LanguageModal::default());
            }
            "close_language" => {
                self.language_modal = None;
            }
            "save_language" => {
                let form = params::form_values_checked(value, "language", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let code = form.get("code").cloned().unwrap_or_default();
                let raw_name = form.get("name").cloned().unwrap_or_default();
                let name = if raw_name.trim().is_empty() {
                    super::tabs_admin::canonical_language_name(code.trim())
                        .unwrap_or_default()
                        .to_owned()
                } else {
                    raw_name
                };
                let is_base = form
                    .get("is_base")
                    .is_some_and(|v| v == "true" || v == "on" || v == "1");
                match pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "save_language",
                        "core.knowledge.language.save",
                        json!({"code": code.trim(), "name": name.trim(), "is_base": is_base}),
                        "The language could not be saved.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.language_modal = None;
                        return Ok(Some((StatusKind::Success, "Language saved.".into())));
                    }
                    Err(err) => {
                        if let Some(m) = &mut self.language_modal {
                            m.code = code;
                            m.name = name;
                            m.is_base = is_base;
                            m.error = Some(err.text());
                        }
                    }
                }
            }
            "make_base_language" => {
                let raw = value["lang"].as_str().ok_or(Error::Invalid)?;
                let (code, name) = raw.split_once(':').ok_or(Error::Invalid)?;
                return Ok(Some(
                    match pages
                        .submit(
                            db,
                            scope,
                            credential,
                            "make_base_language",
                            "core.knowledge.language.save",
                            json!({"code": code, "name": name, "is_base": true}),
                            "The default language could not be updated.",
                        )
                        .await?
                    {
                        Ok(_) => (StatusKind::Success, "Default language updated.".into()),
                        Err(err) => (StatusKind::Error, err.text()),
                    },
                ));
            }
            "ask_remove_language" => {
                let code = value["code"].as_str().ok_or(Error::Invalid)?;
                let langs = pages.knowledge.languages(db, scope).await?;
                if let Some(found) = langs.into_iter().find(|l| l.code == code) {
                    self.confirm = Some(ConfirmTarget::Language {
                        code: found.code,
                        name: found.name,
                    });
                }
            }
            "remove_language" => {
                if let Some(ConfirmTarget::Language { code, .. }) = self.confirm.take() {
                    return Ok(Some(
                        match pages
                            .submit(
                                db,
                                scope,
                                credential,
                                "remove_language",
                                "core.knowledge.language.remove",
                                json!({"code": code}),
                                "The language could not be removed.",
                            )
                            .await?
                        {
                            Ok(_) => (StatusKind::Success, "Language removed.".into()),
                            Err(err) => (StatusKind::Error, err.text()),
                        },
                    ));
                }
            }
            "mark_current" => {
                let article_id = value["article_id"]
                    .as_str()
                    .and_then(|s| s.parse::<i64>().ok())
                    .filter(|n| *n > 0)
                    .ok_or(Error::Invalid)?;
                return Ok(Some(
                    match pages
                        .submit(
                            db,
                            scope,
                            credential,
                            "mark_current",
                            "core.knowledge.localization.mark_current",
                            json!({"article_id": article_id}),
                            "The translation could not be marked up to date.",
                        )
                        .await?
                    {
                        Ok(_) => (StatusKind::Success, "Translation marked up to date.".into()),
                        Err(err) => (StatusKind::Error, err.text()),
                    },
                ));
            }
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
}
