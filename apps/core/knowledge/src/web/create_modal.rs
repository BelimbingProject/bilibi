//! Shared one-step `+ Article` modal (`core.knowledge.article.create`), reused
//! by `/knowledge`, the `Unanswered` tab, and `record.knowledge` panels.
use super::{render, Pages, Refusal, UPLOAD_FILES};
use crate::{Category, Gap, Language, Reference, Template};
use askama::Template as AskamaTemplate;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    params, Alert, Button, ButtonVariant, Choice, Combobox, ErrorSummary, Field, Form, Html,
    InputKind, Modal, ModalWidth, StatusKind, Uploads,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(AskamaTemplate)]
#[template(
    source = r#"{% import "forms.html" as forms %}{% call forms::field_row(fields=fields, columns=3) %}{% endcall %}"#,
    ext = "html"
)]
struct CreateFields {
    fields: Vec<Html>,
}

#[derive(Clone, Debug)]
pub(crate) struct NewArticleModal {
    pub title: String,
    pub template_id: String,
    pub audience: String,
    pub for_support: bool,
    pub category_id: String,
    pub language: String,
    pub summary: String,
    pub body_markdown: String,
    pub body_edited: bool,
    pub questions: Vec<String>,
    pub source: Option<Reference>,
    pub links: Vec<Reference>,
    pub closes_gap_id: Option<i64>,
    pub errors: BTreeMap<String, Vec<String>>,
    pub notice: Option<String>,
}

impl NewArticleModal {
    pub fn new(base_language: String) -> Self {
        Self {
            title: String::new(),
            template_id: String::new(),
            audience: "internal".into(),
            for_support: false,
            category_id: String::new(),
            language: base_language,
            summary: String::new(),
            body_markdown: String::new(),
            body_edited: false,
            questions: Vec::new(),
            source: None,
            links: Vec::new(),
            closes_gap_id: None,
            errors: BTreeMap::new(),
            notice: None,
        }
    }

    pub fn for_gap(gap: &Gap) -> Self {
        let mut modal = Self::new(gap.language.clone());
        modal.title = gap.sample_question.clone();
        modal.audience = gap.audience.clone();
        modal.for_support = gap.audience != "external";
        modal.questions = vec![gap.sample_question.clone()];
        modal.closes_gap_id = Some(gap.id);
        modal
    }

    pub fn for_record(record: Reference, base_language: String) -> Self {
        let mut modal = Self::new(base_language);
        modal.for_support = true;
        modal.source = Some(record.clone());
        modal.links = vec![record];
        modal
    }

    pub async fn apply_change(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        value: &Value,
    ) -> Result<()> {
        let prev_template = self.template_id.clone();
        self.read_fields(value)?;
        if self.template_id != prev_template && !self.body_edited {
            if self.template_id.is_empty() {
                self.body_markdown.clear();
            }
            if let Ok(tpl_id) = self.template_id.parse::<i64>() {
                if tpl_id > 0 {
                    if let Ok(tpl) = pages.knowledge.template(db, scope, tpl_id).await {
                        self.body_markdown = tpl.body_markdown;
                    }
                }
            }
        }
        Ok(())
    }

    fn read_fields(&mut self, value: &Value) -> Result<()> {
        let form = params::form_values_checked(value, "article", crate::MAX_BODY_CHARS + 1024)
            .map_err(Error::refused)?;
        if let Some(v) = form.get("title") {
            self.title = v.clone();
        }
        if let Some(v) = form.get("template_id") {
            self.template_id = v.clone();
        }
        if let Some(v) = form.get("audience") {
            if crate::AUDIENCES.contains(&v.as_str()) {
                self.audience = v.clone();
            }
        }
        if self.audience == "external" {
            self.for_support = false;
        } else if let Some(v) = form.get("for_support") {
            self.for_support = v == "true" || v == "on" || v == "1";
        }
        if let Some(v) = form.get("category_id") {
            self.category_id = v.clone();
        }
        if let Some(v) = form.get("language") {
            if !v.trim().is_empty() {
                self.language = v.trim().to_owned();
            }
        }
        if let Some(v) = form.get("summary") {
            self.summary = v.clone();
        }
        if let Some(v) = form.get("body_markdown") {
            self.body_edited |= !v.is_empty() && *v != self.body_markdown;
            self.body_markdown.clone_from(v);
            if v.is_empty() {
                self.body_edited = false;
            }
        }
        Ok(())
    }

    pub async fn submit(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        credential: &str,
        uploads: &mut Uploads,
        value: &Value,
    ) -> Result<Option<i64>> {
        self.errors.clear();
        self.notice = None;
        self.read_fields(value)?;
        let form = params::form_values_checked(value, "article", crate::MAX_BODY_CHARS + 1024)
            .map_err(Error::refused)?;
        let publish = form.get("mode").is_some_and(|m| m == "publish");

        let mut payload = json!({
            "title": self.title.trim(),
            "summary": self.summary.trim(),
            "body_markdown": self.body_markdown,
            "audience": self.audience,
            "for_support": self.audience != "external" && self.for_support,
            "language": self.language,
            "publish": publish,
        });
        if !self.questions.is_empty() {
            payload["questions"] = json!(self.questions);
        }
        if let Some(cat_id) = self.category_id.parse::<i64>().ok().filter(|n| *n > 0) {
            payload["category_id"] = json!(cat_id);
        }
        if self.body_markdown.trim().is_empty() {
            if let Some(tpl_id) = self.template_id.parse::<i64>().ok().filter(|n| *n > 0) {
                payload["template_id"] = json!(tpl_id);
            }
        }
        if let Some(gap_id) = self.closes_gap_id {
            payload["closes_gap_id"] = json!(gap_id);
        }
        if let Some(src) = &self.source {
            payload["source"] = json!(src);
        }
        if !self.links.is_empty() {
            payload["links"] = json!(self.links);
        }

        match pages
            .submit_with_uploads(
                db,
                scope,
                credential,
                "create_article",
                "core.knowledge.article.create",
                payload,
                uploads,
                "The article could not be created.",
            )
            .await?
        {
            Ok(out) => {
                let id = out["result"]["article_id"]
                    .as_i64()
                    .or_else(|| out["result"]["id"].as_i64())
                    .or_else(|| out["article_id"].as_i64())
                    .or_else(|| out["id"].as_i64())
                    .unwrap_or(0);
                Ok((id > 0).then_some(id))
            }
            Err(Refusal::Fields(fields)) => {
                self.errors = fields;
                Ok(None)
            }
            Err(Refusal::Message(msg)) => {
                self.notice = Some(msg);
                Ok(None)
            }
        }
    }

    fn field_errors(&self, key: &str) -> Vec<String> {
        self.errors.get(key).cloned().unwrap_or_default()
    }

    pub fn render(
        &self,
        prefix: &str,
        categories: &[Category],
        languages: &[Language],
        templates: &[Template],
        uploads: &Uploads,
        governed: bool,
        can_publish: bool,
    ) -> Result<Html> {
        let mut body = Html::EMPTY;
        if let Some(msg) = &self.notice {
            body.push(&render(Alert {
                id: &format!("{prefix}-create-alert"),
                kind: StatusKind::Error,
                body: Html::text(msg),
                ..Alert::default()
            })?);
        }

        let mut summary = ErrorSummary::new(format!("{prefix}-create-errors"));
        for (field, msgs) in &self.errors {
            let target = match field.as_str() {
                "title" => format!("{prefix}-article-title"),
                "summary" => format!("{prefix}-article-summary"),
                "body_markdown" => format!("{prefix}-article-body"),
                "audience" => format!("{prefix}-article-audience"),
                "category_id" => format!("{prefix}-article-category"),
                "language" => format!("{prefix}-article-language"),
                _ => format!("{prefix}-article-title"),
            };
            for m in msgs {
                summary.push(&target, m);
            }
        }
        body.push(&render(&summary)?);

        body.push(&render(
            Field::in_form("article", "title")
                .id(format!("{prefix}-article-title"))
                .label("Title")
                .value(&self.title)
                .required()
                .errors(self.field_errors("title")),
        )?);

        if !templates.is_empty() {
            let mut tpl_choices = vec![Choice::new("Blank article", "")];
            for tpl in templates {
                tpl_choices.push(Choice::new(&tpl.name, tpl.id.to_string()));
            }
            body.push(&render(
                Combobox::new(format!("{prefix}-article-template"), "article[template_id]")
                    .label("Template")
                    .value(&self.template_id)
                    .options(tpl_choices),
            )?);
        }

        let aud_field = Combobox::new(format!("{prefix}-article-audience"), "article[audience]")
            .label("Audience")
            .value(&self.audience)
            .options(vec![
                Choice::new("Internal", "internal"),
                Choice::new("Partner (staff only)", "partner"),
                Choice::new("External", "external"),
            ])
            .errors(self.field_errors("audience"));

        let mut cat_choices = vec![Choice::new("No category", "")];
        for c in categories {
            cat_choices.push(Choice::new(&c.name, c.id.to_string()));
        }
        let cat_combo = Combobox::new(format!("{prefix}-article-category"), "article[category_id]")
            .label("Category")
            .value(&self.category_id)
            .options(cat_choices)
            .errors(self.field_errors("category_id"));

        let lang_choices: Vec<Choice> = languages
            .iter()
            .map(|l| Choice::new(format!("{} ({})", l.name, l.code), &l.code))
            .collect();
        let lang_combo = Combobox::new(format!("{prefix}-article-language"), "article[language]")
            .label("Language")
            .value(&self.language)
            .options(lang_choices)
            .errors(self.field_errors("language"));

        let support_box = if self.audience != "external" {
            Some(render(
                Field::in_form("article", "for_support")
                    .id(format!("{prefix}-article-support"))
                    .kind(InputKind::Switch)
                    .label("Support playbook")
                    .value(self.for_support.to_string()),
            )?)
        } else {
            None
        };

        let file_input = uploads
            .input(UPLOAD_FILES, format!("{prefix}-article-files"))
            .label("Attachments");

        body.push(&render(CreateFields {
            fields: vec![render(aud_field)?, render(cat_combo)?, render(lang_combo)?],
        })?);
        if let Some(support) = support_box {
            body.push(&support);
        }

        body.push(&render(
            Field::in_form("article", "summary")
                .id(format!("{prefix}-article-summary"))
                .label("Summary")
                .value(&self.summary)
                .errors(self.field_errors("summary")),
        )?);

        body.push(&render(
            Field::in_form("article", "body_markdown")
                .id(format!("{prefix}-article-body"))
                .kind(InputKind::Textarea)
                .label("Body")
                .value(&self.body_markdown)
                .errors(self.field_errors("body_markdown")),
        )?);

        body.push(&render(file_input)?);
        let mut actions = render(Button {
            id: &format!("{prefix}-create-cancel"),
            button_type: "button",
            event: "close_create",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: &format!("{prefix}-create-draft"),
            button_type: "submit",
            name: "article[mode]",
            value: "draft",
            working: "Saving…",
            body: Html::text("Save draft"),
            ..Button::default()
        })?);
        if can_publish || governed {
            let (label, working) = if governed {
                ("Submit for review", "Submitting…")
            } else {
                ("Publish", "Publishing…")
            };
            actions.push(&render(Button {
                id: &format!("{prefix}-create-publish"),
                button_type: "submit",
                variant: ButtonVariant::Primary,
                name: "article[mode]",
                value: "publish",
                working,
                body: Html::text(label),
                ..Button::default()
            })?);
        }

        let form = Form {
            id: &format!("{prefix}-create-form"),
            event: "draft_article_change",
            change: true,
            body,
            actions,
            ..Form::default()
        }
        .submit_event("create_article")
        .map_err(|_| Error::Internal)?;

        render(Modal {
            id: &format!("{prefix}-create-modal"),
            title: "New article",
            cancel_event: "close_create",
            width: ModalWidth::Wide,
            body: form,
            ..Modal::default()
        })
    }
}
