//! `Templates` and `Languages` tabs of `/knowledge`, including their modals
//! and the behind-source translation queue.
use super::{article_link, render, status_badge_for, tabs::TabsState, Clock, Pages};
use crate::{Language, Template};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    flex_table::Cell, status_badge, Alert, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card,
    Choice, Cluster, Combobox, EmptyState, Field, FlexRow, FlexTable, Form, Html, IconButton,
    InputKind, ListColumns, Modal, ModalWidth, SectionHeading, StatusKind, TableEmpty,
};

bilibi_table_columns::table_columns! { "core/knowledge",
    pub(crate) static TEMPLATES = bilibi_table_columns::TableColumns::new("core_knowledge_templates")
        .viewed_by(&[crate::VIEW])
        .references(&[("created_by", "users")])
        .shown(&[
            ("name", "name"),
            ("updated_at", "updated"),
        ])
        .exclude(&[
            ("body_markdown", "Edited inside the template dialog"),
        ]);
}

bilibi_table_columns::table_columns! { "core/knowledge",
    pub(crate) static LANGUAGES = bilibi_table_columns::TableColumns::new("core_knowledge_languages")
        .key(&["code"])
        .viewed_by(&[crate::VIEW])
        .labels(&[
            ("code", "Code"),
            ("name", "Language"),
            ("is_base", "Default"),
        ])
        .shown(&[
            ("name", "name"),
            ("code", "code"),
            ("is_base", "default"),
        ]);
}

#[derive(Clone, Default)]
pub(crate) struct TemplateModal {
    pub editing: Option<(i64, i64)>,
    pub name: String,
    pub body_markdown: String,
    pub error: Option<String>,
}

impl TemplateModal {
    pub fn render(state: &Self) -> Result<Html> {
        let mut body = Html::EMPTY;
        if let Some(err) = &state.error {
            body.push(&render(Alert {
                id: "knowledge-template-error",
                kind: StatusKind::Error,
                body: Html::text(err),
                ..Alert::default()
            })?);
        }
        body.push(&render(
            Field::in_form("template", "name")
                .id("knowledge-template-name")
                .label("Name")
                .value(&state.name)
                .required(),
        )?);
        body.push(&render(
            Field::in_form("template", "body_markdown")
                .id("knowledge-template-body")
                .kind(InputKind::Textarea)
                .label("Body")
                .value(&state.body_markdown)
                .required(),
        )?);
        let mut actions = render(Button {
            id: "knowledge-template-cancel",
            button_type: "button",
            event: "close_template",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "knowledge-template-save",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Saving…",
            body: Html::text("Save template"),
            ..Button::default()
        })?);
        let form = render(Form {
            id: "knowledge-template-form",
            event: "save_template",
            body,
            actions,
            ..Form::default()
        })?;
        render(Modal {
            id: "knowledge-template-modal",
            title: if state.editing.is_some() {
                "Edit template"
            } else {
                "New template"
            },
            cancel_event: "close_template",
            width: ModalWidth::Wide,
            body: form,
            ..Modal::default()
        })
    }
}

pub(crate) const COMMON_LANGUAGES: &[(&str, &str, &str)] = &[
    ("en", "English", "English (en)"),
    ("ms", "Bahasa Melayu", "Bahasa Melayu / Malay (ms)"),
    (
        "zh",
        "Chinese (Simplified)",
        "Chinese Simplified / Mandarin / 中文 (zh)",
    ),
    (
        "zh-TW",
        "Chinese (Traditional)",
        "Chinese Traditional / 繁體中文 (zh-TW)",
    ),
    ("ta", "Tamil", "Tamil / தமிழ் (ta)"),
    (
        "id",
        "Bahasa Indonesia",
        "Bahasa Indonesia / Indonesian (id)",
    ),
    ("ja", "Japanese", "Japanese / 日本語 (ja)"),
    ("ko", "Korean", "Korean / 한국어 (ko)"),
    ("th", "Thai", "Thai / ไทย (th)"),
    ("vi", "Vietnamese", "Vietnamese / Tiếng Việt (vi)"),
    ("tl", "Filipino", "Filipino / Tagalog (tl)"),
    ("hi", "Hindi", "Hindi / हिन्दी (hi)"),
    ("ar", "Arabic", "Arabic / العربية (ar)"),
    ("fr", "French", "French / Français (fr)"),
    ("de", "German", "German / Deutsch (de)"),
    ("es", "Spanish", "Spanish / Español (es)"),
    ("pt", "Portuguese", "Portuguese / Português (pt)"),
    ("nl", "Dutch", "Dutch / Nederlands (nl)"),
    ("it", "Italian", "Italian / Italiano (it)"),
    ("ru", "Russian", "Russian / Русский (ru)"),
    ("tr", "Turkish", "Turkish / Türkçe (tr)"),
    ("bn", "Bengali", "Bengali / বাংলা (bn)"),
    ("my", "Burmese", "Burmese / မြန်မာ (my)"),
    ("km", "Khmer", "Khmer / ខ្មែរ (km)"),
    ("lo", "Lao", "Lao / ລາວ (lo)"),
];

pub(crate) fn canonical_language_name(code: &str) -> Option<&'static str> {
    COMMON_LANGUAGES
        .iter()
        .find(|(c, _, _)| *c == code)
        .map(|(_, name, _)| *name)
}

#[derive(Clone, Default)]
pub(crate) struct LanguageModal {
    pub code: String,
    pub name: String,
    pub is_base: bool,
    pub error: Option<String>,
}

impl LanguageModal {
    pub fn render(state: &Self) -> Result<Html> {
        let mut body = Html::EMPTY;
        if let Some(err) = &state.error {
            body.push(&render(Alert {
                id: "knowledge-language-error",
                kind: StatusKind::Error,
                body: Html::text(err),
                ..Alert::default()
            })?);
        }
        let choices: Vec<Choice> = COMMON_LANGUAGES
            .iter()
            .map(|(code, _, label)| Choice::new(*label, *code))
            .collect();
        body.push(&render(
            Combobox::new("knowledge-language-code", "language[code]")
                .label("Language")
                .placeholder("Search by name or code")
                .value(&state.code)
                .options(choices),
        )?);
        body.push(&render(
            Field::in_form("language", "name")
                .id("knowledge-language-name")
                .label("Display name (optional)")
                .value(&state.name),
        )?);
        body.push(&render(
            Field::in_form("language", "is_base")
                .id("knowledge-language-base")
                .kind(InputKind::Switch)
                .label("Default language")
                .value(state.is_base.to_string()),
        )?);
        let mut actions = render(Button {
            id: "knowledge-language-cancel",
            button_type: "button",
            event: "close_language",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "knowledge-language-save",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Saving…",
            body: Html::text("Save language"),
            ..Button::default()
        })?);
        let form = render(Form {
            id: "knowledge-language-form",
            event: "save_language",
            body,
            actions,
            ..Form::default()
        })?;
        render(Modal {
            id: "knowledge-language-modal",
            title: "Add language",
            cancel_event: "close_language",
            width: ModalWidth::Narrow,
            body: form,
            ..Modal::default()
        })
    }
}

impl TabsState {
    pub async fn render_templates(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        templates: &[Template],
        clock: &Clock,
        can_manage: bool,
    ) -> Result<Html> {
        let mut rows = Vec::with_capacity(templates.len());
        for tpl in templates {
            let mut actions = Vec::new();
            if can_manage {
                actions.push(render(IconButton {
                    id: &format!("knowledge-tpl-edit-{}", tpl.id),
                    event: "edit_template",
                    name: "template_id",
                    value: &tpl.id.to_string(),
                    aria_label: &format!("Edit {}", tpl.name),
                    ..IconButton::edit("Edit")
                })?);
                actions.push(render(IconButton {
                    id: &format!("knowledge-tpl-delete-{}", tpl.id),
                    event: "ask_delete_template",
                    name: "template",
                    value: &format!("{}:{}", tpl.id, tpl.version),
                    aria_label: &format!("Delete {}", tpl.name),
                    ..IconButton::delete("Delete")
                })?);
            }
            rows.push(
                FlexRow::new(tpl.id.to_string())
                    .cell("name", Cell::text(&tpl.name))
                    .cell(
                        "length",
                        Cell::text(tpl.body_markdown.chars().count().to_string()),
                    )
                    .cell("updated", clock.instant_cell(&tpl.updated_at))
                    .slot("actions", render(Cluster { parts: actions })?),
            );
        }
        TEMPLATES
            .load(
                db,
                scope,
                &mut self.template_columns,
                templates.iter().map(|t| t.id),
            )
            .await?;
        let mut table = FlexTable::new(
            "knowledge-templates-table",
            self.template_columns.flex_columns(),
            rows,
        );
        self.template_columns.apply_to(&mut table);
        table.phone_columns = vec!["name", "updated", "actions"];
        table.event = "templates_grid";
        table.caption = "Article templates";
        table.framed = false;
        table.empty = Some(TableEmpty::State(EmptyState::missing(
            "No templates yet",
            "Create reusable Markdown outlines for guides and policies.",
        )));
        render(Card {
            id: "knowledge-templates-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })
    }

    pub async fn render_languages(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        languages: &[Language],
        can_author: bool,
        can_manage: bool,
        framed: bool,
    ) -> Result<Html> {
        let mut rows = Vec::with_capacity(languages.len());
        for lang in languages {
            let mut actions = Vec::new();
            if can_manage && !lang.is_base {
                actions.push(render(Button {
                    id: &format!("knowledge-lang-base-{}", lang.code),
                    button_type: "button",
                    event: "make_base_language",
                    name: "lang",
                    value: &format!("{}:{}", lang.code, lang.name),
                    working: "Updating…",
                    body: Html::text("Make default"),
                    ..Button::default()
                })?);
                if lang.id > 0 {
                    actions.push(render(IconButton {
                        id: &format!("knowledge-lang-del-{}", lang.code),
                        event: "ask_remove_language",
                        name: "code",
                        value: &lang.code,
                        aria_label: &format!("Remove {}", lang.name),
                        ..IconButton::delete("Remove")
                    })?);
                }
            }
            let badge = if lang.is_base {
                status_badge(BadgeKind::Success, "Default")
            } else {
                Html::text("—")
            };
            rows.push(
                FlexRow::new(&lang.code)
                    .cell("name", Cell::text(&lang.name))
                    .cell("code", Cell::text(&lang.code))
                    .slot("default", badge)
                    .slot("actions", render(Cluster { parts: actions })?),
            );
        }

        LANGUAGES
            .load(
                db,
                scope,
                &mut self.language_columns,
                languages.iter().map(|l| l.code.as_str()),
            )
            .await?;
        let mut table = FlexTable::new(
            "knowledge-languages-table",
            self.language_columns.flex_columns(),
            rows,
        );
        self.language_columns.apply_to(&mut table);
        table.event = "languages_grid";
        table.caption = "Article languages";
        table.framed = false;
        let mut out = render(Card {
            id: "knowledge-languages-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;

        let outdated = pages.knowledge.outdated_translations(db, scope, 50).await?;
        if !outdated.is_empty() {
            let mut body = render(SectionHeading {
                id: "knowledge-outdated-heading",
                title: "Translations due for review",
                count: Some(outdated.len()),
                ..SectionHeading::default()
            })?;
            // no table: joins child translation revisions with their parent source article
            let cols = ListColumns::mount(
                "knowledge-outdated-translations",
                vec![
                    BuiltinColumn::new("title", "Translation"),
                    BuiltinColumn::new("language", "Language"),
                    BuiltinColumn::new("source", "Source revision"),
                    BuiltinColumn::new("status", "Status"),
                    BuiltinColumn::new("actions", "Actions"),
                ],
            )
            .map_err(|_| Error::Internal)?;
            let mut t_rows = Vec::with_capacity(outdated.len());
            for item in &outdated {
                let mut acts = Vec::new();
                if can_author {
                    acts.push(render(Button {
                        id: &format!("knowledge-outdated-mark-{}", item.article_id),
                        button_type: "button",
                        event: "mark_current",
                        name: "article_id",
                        value: &item.article_id.to_string(),
                        working: "Saving…",
                        body: Html::text("Mark up to date"),
                        ..Button::default()
                    })?);
                }
                t_rows.push(
                    FlexRow::new(item.article_id.to_string())
                        .slot("title", article_link(item.article_id, &item.title, framed)?)
                        .cell("language", Cell::text(&item.language))
                        .slot(
                            "source",
                            article_link(
                                item.parent_article_id,
                                &format!(
                                    "{} (#{} → #{})",
                                    item.parent_title,
                                    item.parent_number,
                                    item.current_parent_number
                                ),
                                framed,
                            )?,
                        )
                        .slot("status", status_badge_for(&item.status))
                        .slot("actions", render(Cluster { parts: acts })?),
                );
            }
            let mut out_table =
                FlexTable::new("knowledge-outdated-table", cols.flex_columns(), t_rows);
            out_table.phone_columns = vec!["title", "status", "language", "source", "actions"];
            out_table.framed = false;
            out_table.class = "ui-before";
            out_table.caption = "Translations due for review";
            body.push(&render(out_table)?);
            out.push(&render(Card {
                id: "knowledge-outdated-card",
                role: "region",
                labelledby: "knowledge-outdated-heading",
                body,
                ..Card::default()
            })?);
        }
        Ok(out)
    }
}
