//! `/knowledge`: one-door knowledge list with four addressable tabs
//! (`Articles`, `Unanswered`, `Templates`, `Languages`), `+ Article` one-step
//! creation, and category management.
use super::{
    article_path, audience_badge_for,
    categories_modal::{render_category_modal, render_confirm, CategoryModal},
    create_modal::NewArticleModal,
    event, render, status_badge_for,
    tabs::TabsState,
    tabs_admin::{LanguageModal, TemplateModal},
    uploads, Pages, INDEX, REVISIONS,
};
use crate::{readers::OpenCategories, Search};
use bilibi_database::{Db, Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    flex_table::Cell,
    list_state::{InvalidPageSize, FILTERS_FORM},
    page::*,
    params, BuiltinColumn, Button, Card, Choice, CreateButton, EmptyState, Filter as ListFilter,
    FilterToolbar, FlexRow, FlexTable, Header, Html, ListColumns, ListSpec, ListState, PageCounts,
    PageVariant, Pagination, StatusKind, Tab, TableEmpty, Tabs, ToolbarControl, Uploads,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum KnowledgeTab {
    Articles,
    Unanswered,
    Templates,
    Languages,
}

impl KnowledgeTab {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.unwrap_or("articles") {
            "unanswered" => Self::Unanswered,
            "templates" => Self::Templates,
            "languages" => Self::Languages,
            _ => Self::Articles,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Articles => "articles",
            Self::Unanswered => "unanswered",
            Self::Templates => "templates",
            Self::Languages => "languages",
        }
    }
}

static ARTICLES_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: vec![25, 50, 100],
        default_page_size: 25,
        page_size_param: "per_page".into(),
        invalid_page_size: InvalidPageSize::Default,
        filters: BTreeMap::from([
            ("tab".into(), ListFilter::string("articles")),
            ("audience".into(), ListFilter::string("all")),
            ("status".into(), ListFilter::string("all")),
            ("category".into(), ListFilter::string("all")),
            ("language".into(), ListFilter::string("")),
            ("support".into(), ListFilter::one_of(&["all", "yes"], "all")),
        ]),
        omit_blank: vec!["search".into(), "language".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("knowledge articles list spec")
});

pub(crate) struct KnowledgeIndex {
    pub(crate) pages: Pages,
    pub(crate) tab: KnowledgeTab,
    pub(crate) list: ListState,
    pub(crate) columns: KeptColumns,
    pub(crate) tabs_state: TabsState,
    pub(crate) framed: bool,
    pub(crate) uploads: Uploads,
    pub(crate) create_modal: Option<NewArticleModal>,
    pub(crate) category_modal: Option<CategoryModal>,
    pub(crate) notice: Option<(StatusKind, String)>,
}

impl KnowledgeIndex {
    pub async fn new(
        _db: &mut Db,
        pages: Pages,
        _scope: &Scope,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        let tab = KnowledgeTab::parse(query.get("tab").map(String::as_str));
        let list = ListState::parse(query, ARTICLES_SPEC.clone()).unwrap_or_else(|_| {
            ListState::parse(&HashMap::new(), ARTICLES_SPEC.clone()).expect("default list state")
        });
        let tabs_state = TabsState::new(&pages.views, query)?;
        // columns: REVISIONS
        let columns = KeptColumns::later(
            pages.views.clone(),
            "core-knowledge-articles",
            ListColumns::mount(
                "knowledge-articles",
                vec![
                    BuiltinColumn::new("title", "Title")
                        .grid_field("core_knowledge_articles.title"),
                    BuiltinColumn::new("audience", "Audience")
                        .grid_field("core_knowledge_articles.audience"),
                    BuiltinColumn::new("category", "Category"),
                    BuiltinColumn::new("readers", "Who can read"),
                    BuiltinColumn::new("language", "Language")
                        .grid_field("core_knowledge_articles.language"),
                    BuiltinColumn::new("status", "Status")
                        .grid_field("core_knowledge_articles.status"),
                    BuiltinColumn::new("useful", "Useful")
                        .grid_field("core_knowledge_articles.useful_count"),
                    BuiltinColumn::new("updated", "Updated")
                        .grid_field("core_knowledge_articles.updated_at"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            query,
        );
        Ok(Self {
            pages,
            tab,
            list,
            columns,
            tabs_state,
            framed,
            uploads: uploads(),
            create_modal: None,
            category_modal: None,
            notice: None,
        })
    }

    fn apply_params(&mut self, query: &HashMap<String, String>) -> Result<()> {
        self.tab = KnowledgeTab::parse(query.get("tab").map(String::as_str));
        if self.tab == KnowledgeTab::Articles {
            self.columns.at_address(query);
            self.list =
                ListState::parse(query, ARTICLES_SPEC.clone()).map_err(|_| Error::Invalid)?;
        }
        self.tabs_state.apply_params(self.tab, query)
    }

    fn current_params(&self) -> HashMap<String, String> {
        match self.tab {
            KnowledgeTab::Articles => self.columns.query(self.list.to_params()),
            KnowledgeTab::Unanswered => {
                let mut p = self.tabs_state.gap_list.to_params();
                p.insert("tab".into(), "unanswered".into());
                p
            }
            other => HashMap::from([("tab".into(), other.code().into())]),
        }
    }

    fn search_query(&self) -> Search {
        let opt = |key: &str| {
            self.list
                .filters
                .get(key)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && (key == "language" || *s != "all"))
                .map(str::to_owned)
        };
        let category_id = opt("category").and_then(|v| v.parse::<i64>().ok().filter(|n| *n > 0));
        let for_support = (opt("support").as_deref() == Some("yes")).then_some(true);
        Search {
            text: self.list.search.chars().take(200).collect(),
            exact_audience: opt("audience"),
            for_support,
            status: opt("status"),
            category_id,
            language: opt("language"),
            page: i64::try_from(self.list.page).unwrap_or(1).max(1),
            page_size: i64::try_from(self.list.page_size).unwrap_or(25),
            ..Search::default()
        }
    }

    async fn render_page(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.ready(db, scope).await?;
        let (can_author, can_publish, can_approve, can_manage) =
            self.pages.capabilities(db, scope).await?;
        let governed = self
            .pages
            .knowledge
            .has_active_approval_rule(db, scope)
            .await?;
        let languages = self.pages.knowledge.languages(db, scope).await?;
        let templates = self.pages.knowledge.templates(db, scope).await?;
        let categories = {
            let client = db.get().await?;
            let fresh = self
                .pages
                .knowledge
                .fresh(&**client, scope, crate::VIEW)
                .await?;
            OpenCategories::on(&**client, &fresh).await?
        };
        let clock = self.pages.clock(db, scope).await?;

        let mut actions = Html::EMPTY;
        match self.tab {
            KnowledgeTab::Articles | KnowledgeTab::Unanswered => {
                if self.tab == KnowledgeTab::Articles && can_manage {
                    actions.push(&render(Button {
                        id: "knowledge-manage-categories",
                        button_type: "button",
                        event: "open_categories",
                        body: Html::text("Categories"),
                        ..Button::default()
                    })?);
                }
                if can_author {
                    actions.push(&render(CreateButton {
                        noun: "Article",
                        id: "knowledge-new-article",
                        event: "open_create",
                        button_type: "button",
                        ..CreateButton::default()
                    })?);
                }
            }
            KnowledgeTab::Templates if can_manage => {
                actions.push(&render(CreateButton {
                    noun: "Template",
                    id: "knowledge-new-template",
                    event: "open_template",
                    button_type: "button",
                    ..CreateButton::default()
                })?);
            }
            KnowledgeTab::Languages if can_manage => {
                actions.push(&render(CreateButton {
                    noun: "Language",
                    id: "knowledge-new-language",
                    event: "open_language",
                    button_type: "button",
                    ..CreateButton::default()
                })?);
            }
            _ => {}
        }

        let mut body = render(Header {
            title: Html::text("Knowledge"),
            actions,
            ..Header::default()
        })?;

        let tabs = Tabs {
            id: "knowledge-tabs",
            label: "Knowledge sections",
            tabs: vec![
                Tab {
                    id: "knowledge-tab-articles",
                    ..Tab::patch(INDEX, "Articles", self.tab == KnowledgeTab::Articles)
                },
                Tab {
                    id: "knowledge-tab-unanswered",
                    ..Tab::patch(
                        "/knowledge?tab=unanswered",
                        "Unanswered",
                        self.tab == KnowledgeTab::Unanswered,
                    )
                },
                Tab {
                    id: "knowledge-tab-templates",
                    ..Tab::patch(
                        "/knowledge?tab=templates",
                        "Templates",
                        self.tab == KnowledgeTab::Templates,
                    )
                },
                Tab {
                    id: "knowledge-tab-languages",
                    ..Tab::patch(
                        "/knowledge?tab=languages",
                        "Languages",
                        self.tab == KnowledgeTab::Languages,
                    )
                },
            ],
            ..Tabs::default()
        };
        body.push(&render(tabs)?);

        let rows_count = match self.tab {
            KnowledgeTab::Articles => {
                let (html, count) = self
                    .render_articles_tab(db, scope, &categories, &languages, &clock, can_author)
                    .await?;
                body.push(&html);
                count
            }
            KnowledgeTab::Unanswered => {
                let (html, count) = self
                    .tabs_state
                    .render_unanswered(db, &self.pages, scope, &clock, can_author, can_manage)
                    .await?;
                body.push(&html);
                count
            }
            KnowledgeTab::Templates => {
                let html = self
                    .tabs_state
                    .render_templates(db, scope, &templates, &clock, can_manage)
                    .await?;
                body.push(&html);
                templates.len()
            }
            KnowledgeTab::Languages => {
                let html = self
                    .tabs_state
                    .render_languages(
                        db,
                        &self.pages,
                        scope,
                        &languages,
                        can_approve,
                        can_manage,
                        self.framed,
                    )
                    .await?;
                body.push(&html);
                languages.len()
            }
        };

        if let Some(modal) = &self.create_modal {
            body.push(&modal.render(
                "knowledge",
                &categories,
                &languages,
                &templates,
                &self.uploads,
                governed,
                can_publish,
            )?);
        }
        if let Some(cat_modal) = self.category_modal.as_ref().filter(|_| can_manage) {
            let client = db.get().await?;
            let knowledge = &self.pages.knowledge;
            let checked = cat_modal.check(knowledge, &**client, scope).await?;
            body.push(&render_category_modal(
                cat_modal,
                &knowledge.managed_categories(&**client, scope).await?,
                &knowledge.reader_choices(&**client, scope).await?,
                checked.as_ref(),
            )?);
        }
        if let Some(tpl_modal) = &self.tabs_state.template_modal {
            body.push(&TemplateModal::render(tpl_modal)?);
        }
        if let Some(lang_modal) = &self.tabs_state.language_modal {
            body.push(&LanguageModal::render(lang_modal)?);
        }
        if let Some(confirm) = &self.tabs_state.confirm {
            body.push(&render_confirm(confirm)?);
        }

        let html = render(bilibi_ui::Page {
            id: "knowledge-page",
            variant: PageVariant::List,
            body,
            ..bilibi_ui::Page::default()
        })?
        .to_string();

        Ok(LiveBody {
            html,
            query: self.current_params(),
            notice: self.notice.take(),
            rows: rows_count,
            ..LiveBody::default()
        })
    }

    async fn render_articles_tab(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        categories: &OpenCategories,
        languages: &[crate::Language],
        clock: &super::Clock,
        can_author: bool,
    ) -> Result<(Html, usize)> {
        let mut found = self
            .pages
            .knowledge
            .discover(db, scope, &self.search_query())
            .await?;
        if found.rows.is_empty() && self.list.page > 1 {
            let mut first = self.search_query();
            first.page = 1;
            found = self.pages.knowledge.discover(db, scope, &first).await?;
            let pages = found.total.unsigned_abs().div_ceil(self.list.page_size);
            self.list.clamp_to_last_page(pages, true);
            if self.list.page > 1 {
                found = self
                    .pages
                    .knowledge
                    .discover(db, scope, &self.search_query())
                    .await?;
            }
        }
        let cat_names: HashMap<i64, &str> =
            (categories.list.iter().map(|c| (c.id, c.name.as_str()))).collect();

        let mut controls = vec![
            ToolbarControl::search(
                "knowledge-articles-search",
                "search",
                "Search articles",
                &self.list.search,
                "Search articles",
            ),
            ToolbarControl::select(
                "knowledge-filter-audience",
                "audience",
                "Audience",
                &self.list.filters["audience"],
                vec![
                    Choice::new("All audiences", "all"),
                    Choice::new("Internal", "internal"),
                    Choice::new("Partner", "partner"),
                    Choice::new("External", "external"),
                ],
            ),
            ToolbarControl::select(
                "knowledge-filter-status",
                "status",
                "Status",
                &self.list.filters["status"],
                vec![
                    Choice::new("All statuses", "all"),
                    Choice::new("Published", "published"),
                    Choice::new("Draft", "draft"),
                    Choice::new("In review", "in_review"),
                    Choice::new("Approved", "approved"),
                    Choice::new("Expired", "expired"),
                ],
            ),
            ToolbarControl::select(
                "knowledge-filter-support",
                "support",
                "Support playbook",
                &self.list.filters["support"],
                vec![
                    Choice::new("All guides", "all"),
                    Choice::new("Support playbooks", "yes"),
                ],
            ),
        ];
        if !categories.list.is_empty() {
            let mut opts = vec![Choice::new("All categories", "all")];
            for c in &categories.list {
                opts.push(Choice::new(&c.name, c.id.to_string()));
            }
            controls.push(ToolbarControl::select(
                "knowledge-filter-category",
                "category",
                "Category",
                &self.list.filters["category"],
                opts,
            ));
        }
        if languages.len() > 1 || !self.list.filters["language"].is_empty() {
            let mut opts = vec![Choice::new("All languages", "")];
            for l in languages {
                opts.push(Choice::new(format!("{} ({})", l.name, l.code), &l.code));
            }
            controls.push(ToolbarControl::select(
                "knowledge-filter-language",
                "language",
                "Language",
                &self.list.filters["language"],
                opts,
            ));
        }

        let filtered = !self.list.search.trim().is_empty()
            || !self.list.filters["language"].is_empty()
            || ["audience", "status", "category", "support"]
                .iter()
                .any(|k| self.list.filters[*k] != "all");

        let lang_names: HashMap<&str, &str> = languages
            .iter()
            .map(|l| (l.code.as_str(), l.name.as_str()))
            .collect();
        let toolbar = FilterToolbar::new("knowledge-articles-filters", controls);
        let mut out = render(toolbar)?;

        let mut rows = Vec::with_capacity(found.rows.len());
        for rev in &found.rows {
            let cat_text = rev
                .category_id
                .and_then(|id| cat_names.get(&id).copied())
                .unwrap_or("—");
            let votes = if rev.useful_count > 0 || rev.not_useful_count > 0 {
                format!(
                    "{} / {}",
                    rev.useful_count,
                    rev.useful_count + rev.not_useful_count
                )
            } else {
                "—".into()
            };
            rows.push(
                FlexRow::new(rev.id.to_string())
                    .slot("title", super::active_link(rev, self.framed)?)
                    .slot(
                        "audience",
                        audience_badge_for(&rev.audience, rev.for_support),
                    )
                    .cell("category", Cell::text(cat_text))
                    .slot(
                        "readers",
                        Html::text(&categories.who(rev.category_id, &rev.audience, &rev.status)),
                    )
                    .cell(
                        "language",
                        Cell::text(
                            lang_names
                                .get(rev.language.as_str())
                                .copied()
                                .unwrap_or(&rev.language),
                        ),
                    )
                    .slot("status", status_badge_for(&rev.status))
                    .cell("useful", Cell::text(votes))
                    .cell("updated", clock.instant_cell(&rev.updated_at)),
            );
        }

        REVISIONS
            .load(
                db,
                scope,
                &mut self.columns,
                found.rows.iter().map(|r| r.id),
            )
            .await?;
        let total = u64::try_from(found.total.max(0)).unwrap_or(0);
        let counts = PageCounts::new(self.list.page, self.list.page_size, total);
        let mut table = FlexTable::new(
            "knowledge-articles-table",
            self.columns.flex_columns(),
            rows,
        )
        .pagination(Pagination::new(
            "knowledge-articles-pager",
            counts,
            &ARTICLES_SPEC.page_sizes,
        ))
        .phone_columns(&["title", "status", "audience", "category", "readers"]);
        self.columns.apply_to(&mut table);
        table.event = "articles_grid";
        table.caption = "Knowledge articles";
        table.framed = false;
        table.empty = Some(if filtered {
            TableEmpty::State(EmptyState::missing("No matching articles", ""))
        } else if can_author {
            TableEmpty::State(
                EmptyState::missing(
                    "No knowledge articles yet",
                    "Add a guide, policy or answer.",
                )
                .action(render(CreateButton {
                    noun: "Article",
                    id: "knowledge-empty-create",
                    event: "open_create",
                    button_type: "button",
                    ..CreateButton::default()
                })?),
            )
        } else {
            TableEmpty::State(EmptyState::missing(
                "No knowledge articles yet",
                "Published articles will appear here.",
            ))
        });

        out.push(&render(Card {
            id: "knowledge-articles-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok((out, found.rows.len()))
    }

    async fn handle_event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<LiveBody>> {
        let kind = event(value)?;
        match kind {
            "clear-flash" => {
                self.notice = None;
            }
            "filters" => {
                let form = params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if self.tab == KnowledgeTab::Unanswered {
                    self.tabs_state.gap_list.apply_filters(&form);
                } else {
                    self.list.apply_filters(&form);
                }
            }
            "page" => {
                let p = value.get("page").and_then(Value::as_str);
                if self.tab == KnowledgeTab::Unanswered {
                    self.tabs_state.gap_list.put_page(p);
                } else {
                    self.list.put_page(p);
                }
            }
            "articles_grid" => {
                let vals = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.columns.handle(db, scope, &vals).await;
            }
            "open_create" => {
                let langs = self.pages.knowledge.languages(db, scope).await?;
                let base = langs
                    .iter()
                    .find(|l| l.is_base)
                    .map_or_else(|| "en".into(), |l| l.code.clone());
                self.uploads.clear(super::UPLOAD_FILES);
                self.create_modal = Some(NewArticleModal::new(base));
            }
            "write_for_gap" => {
                let gap_id = value["gap_id"]
                    .as_str()
                    .and_then(|s| s.parse::<i64>().ok())
                    .filter(|n| *n > 0)
                    .ok_or(Error::Invalid)?;
                let client = db.get().await?;
                let fresh = self
                    .pages
                    .knowledge
                    .fresh(&**client, scope, crate::AUTHOR)
                    .await?;
                match crate::gaps::check_closes_gap(&**client, &fresh, gap_id).await {
                    Ok(gap) => {
                        self.uploads.clear(super::UPLOAD_FILES);
                        self.create_modal = Some(NewArticleModal::for_gap(&gap));
                    }
                    Err(Error::Refused(message)) => {
                        self.notice = Some((StatusKind::Error, message.to_string()))
                    }
                    Err(err) => return Err(err),
                }
            }
            "close_create" => {
                self.uploads.clear(super::UPLOAD_FILES);
                self.create_modal = None;
            }
            "draft_article_change" => {
                if let Some(modal) = &mut self.create_modal {
                    modal.apply_change(db, &self.pages, scope, value).await?;
                }
            }
            "create_article" => {
                if let Some(modal) = &mut self.create_modal {
                    if let Some(article_id) = modal
                        .submit(db, &self.pages, scope, credential, &mut self.uploads, value)
                        .await?
                    {
                        self.create_modal = None;
                        return Ok(Some(LiveBody {
                            redirect: Some(article_path(article_id)),
                            flash: Some((StatusKind::Success, "Article saved.".into())),
                            ..LiveBody::default()
                        }));
                    }
                }
            }
            other => {
                if !self
                    .handle_category_event(db, scope, credential, other, value)
                    .await?
                {
                    let outcome = self
                        .tabs_state
                        .handle_event(db, &self.pages, scope, credential, other, value)
                        .await?;
                    if let Some(msg) = outcome {
                        self.notice = Some(msg);
                    }
                }
            }
        }
        Ok(None)
    }
}

impl LiveState<Scope, Error> for KnowledgeIndex {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Params(query) => self.apply_params(query)?,
                LiveInput::Event(value) => {
                    if let Some(redirect_body) = self
                        .handle_event(request.db, request.scope, request.credential, value)
                        .await?
                    {
                        return Ok(redirect_body);
                    }
                }
                LiveInput::Refresh => {}
            }
            self.render_page(request.db, request.scope).await
        })
    }

    fn uploads(&mut self) -> Option<&mut Uploads> {
        Some(&mut self.uploads)
    }
}
