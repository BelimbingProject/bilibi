//! The Tags fact of an article: tags picked from those already in use, or
//! typed as new ones, then saved through `core.knowledge.article.save`.
use super::{article::ArticlePage, event, event_revision, render};
use crate::{Revision, MAX_TAGS, MAX_TAG_CHARS};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    Attrs, Button, ButtonVariant, Choice, CommitStatus, Form, Html, InlineForm, MultiSelect,
};
use serde_json::{json, Value};

/// The open editor. The choice stays here until Save, across searches.
#[derive(Default)]
pub(crate) struct TagsEdit {
    /// The tags when the editor opened, so a save never replaces someone else's change.
    original: Vec<String>,
    chosen: Vec<String>,
    /// The search text. It stays in the box after a pick, as in every server search.
    query: String,
    /// That text was neither picked nor added yet, so Save must not drop it.
    unsent: bool,
    hits: Vec<String>,
    error: Option<String>,
}

impl TagsEdit {
    /// Adds one tag, spelled as the owner stores it.
    fn add(&mut self, typed: &str) {
        let tag = typed.trim().to_lowercase();
        if !tag.is_empty() && !self.chosen.contains(&tag) {
            if self.chosen.len() >= MAX_TAGS {
                self.error = Some(format!("Add at most {MAX_TAGS} tags to an article."));
                return;
            }
            if tag.chars().count() > MAX_TAG_CHARS {
                self.error = Some(format!("Keep each tag within {MAX_TAG_CHARS} characters."));
                return;
            }
            self.chosen.push(tag);
        }
        self.unsent = false;
    }

    fn control(&self) -> MultiSelect {
        let choices = |tags: &[String]| tags.iter().map(|tag| Choice::new(tag, tag)).collect();
        MultiSelect::new("knowledge-edit-tags", "tags")
            .label("Tags")
            .placeholder("Search or add a tag")
            .server_search("tag_search", "tag_pick", "tag_remove")
            .create("Add tag", "tag_create")
            .query(&self.query)
            .selected(choices(&self.chosen))
            .results(choices(&self.hits))
            .errors(self.error.iter().cloned().collect())
            .in_fact()
            .wrap_chips()
            .wrapper_class("mb-0")
            .attrs(Attrs {
                autofocus: true,
                ..Attrs::default()
            })
    }
}

impl ArticlePage {
    pub(super) async fn handle_tags(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let kind = event(value)?;
        if kind == "edit_tags" {
            let base = event_revision(value)?;
            if let Some(rev) = self.open_revision(db, scope, base).await? {
                self.tags_edit = Some(TagsEdit {
                    original: rev.tags.clone(),
                    chosen: rev.tags.clone(),
                    hits: self.pages.knowledge.search_tags(db, scope, "").await?,
                    ..TagsEdit::default()
                });
            }
            return Ok(());
        }
        // A click that crossed a save or a cancel has nothing left to change.
        let Some(edit) = &mut self.tags_edit else {
            return Ok(());
        };
        edit.error = None;
        let text = |key: &str| value[key].as_str().ok_or(Error::Invalid);
        match kind {
            "cancel_tags" => {
                self.tags_edit = None;
                return Ok(());
            }
            "save_tags" => return self.save_tags(db, scope, credential).await,
            "tag_search" => {
                let typed = text("query")?.replace('\0', "");
                edit.query = typed.trim().chars().take(100).collect();
                edit.unsent = !edit.query.is_empty();
            }
            "tag_create" => {
                edit.add(text("query")?);
                if edit.error.is_none() {
                    edit.query.clear();
                }
            }
            "tag_pick" | "tag_remove" => {
                let tag = text("value")?;
                if let Some(at) = edit.chosen.iter().position(|chosen| chosen == tag) {
                    edit.chosen.remove(at);
                    if kind == "tag_pick" {
                        edit.unsent = false;
                    }
                } else if kind == "tag_pick" {
                    edit.add(tag);
                }
            }
            _ => return Err(Error::Invalid),
        }
        edit.hits = self
            .pages
            .knowledge
            .search_tags(db, scope, &edit.query)
            .await?;
        Ok(())
    }

    async fn save_tags(&mut self, db: &mut Db, scope: &Scope, credential: &str) -> Result<()> {
        let current = self
            .pages
            .knowledge
            .revision(db, scope, self.article_id, None)
            .await?;
        let Some(edit) = &mut self.tags_edit else {
            return Ok(());
        };
        if edit.unsent {
            edit.error = Some(format!("Add “{}” or clear it, then save.", edit.query));
            return Ok(());
        }
        if edit.chosen == edit.original {
            self.tags_edit = None;
            return Ok(());
        }
        // Another fact may have moved the version on; only a change of the tags is a conflict.
        if current.tags != edit.original {
            edit.error = Some(bilibi_ui::stale_record().into());
            return Ok(());
        }
        let outcome = self
            .pages
            .submit(
                db,
                scope,
                credential,
                "save_tags",
                "core.knowledge.article.save",
                json!({
                    "article_id": self.article_id,
                    "revision_id": current.id,
                    "version": current.version,
                    "tags": edit.chosen,
                }),
                "The tags were not saved. Try again.",
            )
            .await?;
        match outcome {
            Ok(_) => {
                self.tags_edit = None;
                self.selected_revision = None;
                self.statuses.put("tags", CommitStatus::Saved);
            }
            Err(refusal) => edit.error = Some(refusal.text()),
        }
        Ok(())
    }

    pub(super) fn tags_fact(&self, rev: &Revision, editable: bool) -> Result<Html> {
        let shown = if rev.tags.is_empty() {
            "No tags".to_owned()
        } else {
            rev.tags.join(" · ")
        };
        if !editable {
            return Ok(Html::text(&shown));
        }
        let form = match &self.tags_edit {
            Some(edit) => {
                let mut actions = render(Button {
                    id: "knowledge-tags-save",
                    button_type: "submit",
                    variant: ButtonVariant::Primary,
                    working: "Saving…",
                    body: Html::text("Save"),
                    ..Button::default()
                })?;
                actions.push(&render(Button {
                    id: "knowledge-tags-cancel",
                    button_type: "button",
                    event: "cancel_tags",
                    body: Html::text("Cancel"),
                    ..Button::default()
                })?);
                render(Form {
                    id: "knowledge-tags-form",
                    event: "save_tags",
                    body: render(edit.control())?,
                    actions,
                    ..Form::default()
                })?
            }
            None => Html::EMPTY,
        };
        render(InlineForm {
            compact: false,
            id: "knowledge-fact-tags".into(),
            key: format!("{}:{}", rev.id, rev.version),
            label: "Tags".into(),
            value: shown,
            hint: String::new(),
            editing: self.tags_edit.is_some(),
            open_event: "edit_tags".into(),
            cancel_event: "cancel_tags".into(),
            form,
            status: self.statuses.get("tags"),
        })
    }
}
