//! The saved views of a list page: the strip of views a reader opens, the
//! form that saves the current list as one under a name of its own making, and
//! the delete that asks first.
//! A view is a link to the page's own address ([`SharedView::query`]); the
//! store and its rules are [`crate::shared_views`].
use super::{Outcome, PageColumns, ViewCaller};
use crate::shared_views::{Audience, SharedView, ROLE_AUDIENCE_LABEL};
use bilibi_agent_api::page::Call;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::flex_table::{SaveViewDraft, ViewLink, ViewsBar};
use bilibi_ui::list_state::SortDir;
use bilibi_ui::{sort_words, view_name};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};

/// What the page knows of its saved views; see [`PageColumns::refresh_views`].
#[derive(Default)]
pub(super) struct Saved {
    shared: Vec<SharedView>,
    /// The staff roles a view may be shared with; `None` when the reader may not share.
    roles: Option<Vec<(i64, String)>>,
    /// The view whose delete awaits confirmation.
    confirming: Option<i64>,
    /// What the last delete said, when it was refused.
    notice: Option<String>,
    /// Incremented after every successful save so the browser clears the form.
    save_seq: u64,
    /// What the last save said, when it was refused.
    save_error: Option<String>,
    /// What the form keeps after a refused save.
    save_draft: SaveViewDraft,
}

impl PageColumns {
    pub async fn refresh_views(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        if !self.named_views {
            return Ok(());
        }
        self.saved.shared = self.views.shared(db, scope, &self.table).await?;
        self.saved.roles = self.views.share_roles(db, scope).await?;
        let confirming = self.saved.confirming;
        if !self
            .saved
            .shared
            .iter()
            .any(|view| Some(view.id) == confirming)
        {
            self.saved.confirming = None;
        }
        Ok(())
    }

    /// The views strip and save form state for the flexible table.
    pub(super) fn views_bar(&self) -> ViewsBar {
        let roles = self.saved.roles.clone().unwrap_or_default();
        ViewsBar {
            links: self
                .saved
                .shared
                .iter()
                .map(|view| ViewLink {
                    id: view.id,
                    name: view.name.clone(),
                    query: view.query(),
                    audience: audience_text(view, &roles),
                    deletable: view.owned
                        || (view.audience != Audience::OnlyMe && self.saved.roles.is_some()),
                })
                .collect(),
            can_share: self.saved.roles.is_some(),
            roles,
            confirming: self.saved.confirming,
            notice: self.saved.notice.clone(),
            save_seq: self.saved.save_seq,
            save_error: self.saved.save_error.clone(),
            save_draft: self.saved.save_draft.clone(),
        }
    }

    /// A view's name from the address, for a page that does not put its filters
    /// in words: each value with its underscores spaced, then the sort.
    fn name_from(&self, query: &BTreeMap<String, String>) -> String {
        let is = |key: &str, names: [&str; 2]| names.iter().any(|name| key.ends_with(name));
        let (mut filters, mut sort, mut dir) = (Vec::new(), None, None);
        for (key, value) in query {
            let value = value.trim();
            if value.is_empty() || key.ends_with("page_size") || key.ends_with("per_page") {
                continue;
            }
            if is(key, ["sort", "sort_by"]) {
                let column = self
                    .columns
                    .iter()
                    .find(|column| column.sort_key.as_deref().unwrap_or(&column.spec) == value);
                sort = Some(column.map_or_else(|| spaced(value), |column| column.label.clone()));
            } else if is(key, ["dir", "direction"]) && SortDir::parse(Some(value)).is_some() {
                dir = SortDir::parse(Some(value));
            } else {
                filters.push(spaced(value));
            }
        }
        view_name(&filters, sort.map(|column| sort_words(&column, dir)))
    }

    /// Applies the views ops; `None` when `op` is not one of them.
    pub(super) async fn handle_views(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        params: &HashMap<String, String>,
        caller: ViewCaller<'_>,
    ) -> Result<Option<Outcome>> {
        let get = |key: &str| params.get(key).map(String::as_str).unwrap_or("");
        let id = get("id").parse::<i64>().unwrap_or(0);
        match get("op") {
            "save_view" => {
                self.saved.notice = None;
                self.saved.save_error = None;
                if !self.named_views {
                    return Err(Error::Invalid);
                }
                let raw_audience = get("audience");
                let role_id = get("role_id");
                let draft = SaveViewDraft {
                    audience: match raw_audience {
                        "" | "only_me" => "only_me".into(),
                        "everyone" => "everyone".into(),
                        "role" => "role".into(),
                        role if role.starts_with("role:") => "role".into(),
                        other => other.to_owned(),
                    },
                    role_id: if let Some(id) = raw_audience.strip_prefix("role:") {
                        id.to_owned()
                    } else {
                        role_id.to_owned()
                    },
                };
                let audience = match raw_audience {
                    "" | "only_me" => json!({"only_me": true}),
                    "everyone" => json!({"everyone": true}),
                    "role" => match role_id.trim().parse::<i64>().ok().filter(|id| *id > 0) {
                        Some(id) => json!({"roles": [id]}),
                        None => {
                            self.saved.save_error = Some("Choose a role.".into());
                            self.saved.save_draft = draft;
                            return Ok(Some(Outcome::Update));
                        }
                    },
                    role if role.starts_with("role:") => {
                        match role[5..].trim().parse::<i64>().ok().filter(|id| *id > 0) {
                            Some(id) => json!({"roles": [id]}),
                            None => {
                                self.saved.save_error = Some("Choose a role.".into());
                                self.saved.save_draft = draft;
                                return Ok(Some(Outcome::Update));
                            }
                        }
                    }
                    _ => {
                        self.saved.save_error = Some("Choose who can open this view.".into());
                        self.saved.save_draft = draft;
                        return Ok(Some(Outcome::Update));
                    }
                };
                let query = crate::shared_views::clean_params(&caller.query.into_iter().collect())?;
                let words = match get("name").trim() {
                    "" => self.name_from(&query),
                    name => name.to_owned(),
                };
                let name = self.views.free_name(db, scope, &self.table, &words).await?;
                let result = caller
                    .contracts
                    .submit(
                        db,
                        &Call {
                            scope,
                            credential: caller.credential,
                            service: caller.service,
                            event: caller.event,
                            contract: "base.grid.view.save",
                        },
                        json!({
                            "page": self.table,
                            "view": self.view.to_json().to_string(),
                            "params": serde_json::to_string(&query).map_err(|_| Error::Invalid)?,
                            "name": name,
                            "audience": audience,
                        }),
                    )
                    .await;
                if let Some(message) = refusal(result)? {
                    self.saved.save_error = Some(message);
                    self.saved.save_draft = draft;
                } else {
                    self.saved.save_error = None;
                    self.saved.save_draft = SaveViewDraft::default();
                    self.saved.save_seq += 1;
                }
                self.refresh_views(db, scope).await?;
            }
            "ask_delete_view" => {
                self.saved.notice = None;
                self.saved.save_error = None;
                self.saved.save_draft = SaveViewDraft::default();
                self.saved.confirming = Some(id).filter(|id| *id > 0);
            }
            "keep_view" => {
                self.saved.notice = None;
                self.saved.save_error = None;
                self.saved.save_draft = SaveViewDraft::default();
                self.saved.confirming = None;
            }
            "delete_view" => {
                self.saved.confirming = None;
                self.saved.save_error = None;
                self.saved.save_draft = SaveViewDraft::default();
                if !self.named_views {
                    return Err(Error::Invalid);
                }
                self.saved.notice = refusal(
                    caller
                        .contracts
                        .submit(
                            db,
                            &Call {
                                scope,
                                credential: caller.credential,
                                service: caller.service,
                                event: caller.event,
                                contract: "base.grid.view.delete",
                            },
                            json!({"id": id}),
                        )
                        .await,
                )?;
                self.refresh_views(db, scope).await?;
            }
            _ => return Ok(None),
        }
        Ok(Some(Outcome::Update))
    }
}

/// "http_error" as "Http error".
fn spaced(value: &str) -> String {
    let text = value.replace('_', " ");
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// What a refused write tells the reader; any other failure is the page's.
fn refusal<T>(result: bilibi_agent_api::Result<T>) -> Result<Option<String>> {
    use bilibi_agent_api::Error as ContractError;
    match result {
        Ok(_) => Ok(None),
        Err(ContractError::Backend(Error::Refused(message))) => Ok(Some(message)),
        Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
            Ok(Some("You may not share views.".into()))
        }
        Err(ContractError::Backend(Error::NotFound)) => {
            Ok(Some("That view is already gone.".into()))
        }
        Err(ContractError::InvalidInput(fields)) => Ok(Some(
            fields
                .into_values()
                .flatten()
                .collect::<Vec<_>>()
                .join("; "),
        )),
        Err(ContractError::Backend(error)) => Err(error),
        Err(_) => Err(Error::Internal),
    }
}

fn audience_text(view: &SharedView, roles: &[(i64, String)]) -> String {
    match &view.audience {
        Audience::OnlyMe => "Only me".into(),
        Audience::Everyone => "Everyone".into(),
        Audience::Roles(ids) => {
            let names: Vec<&str> = ids
                .iter()
                .filter_map(|id| roles.iter().find(|(role, _)| role == id))
                .map(|(_, name)| name.as_str())
                .collect();
            if names.is_empty() {
                ROLE_AUDIENCE_LABEL.into()
            } else {
                names.join(", ")
            }
        }
    }
}
