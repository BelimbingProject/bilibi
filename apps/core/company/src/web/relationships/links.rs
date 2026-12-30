//! One company's relationships page.
mod events;
use super::*;

/// The related party of a new link is found by name on the server (Base
/// Records, under the reader's own permissions), so a tenant with any number
/// of companies or people can link each of them.
pub(super) const PARTY_FORM: &str = "relationship";
const PARTY_SEARCH: &str = "relationship[party_search]";
fn link_id(value: &Value) -> Result<RelationshipId> {
    RelationshipId::new(get(value, "id").parse().map_err(|_| Error::Invalid)?)
        .map_err(|_| Error::Invalid)
}
pub(super) struct LinkModal {
    pub(super) editing: Option<Entry>,
    pub(super) ending: bool,
    pub(super) values: HashMap<String, String>,
    pub(super) errors: Vec<FieldError>,
    pub(super) roles: Vec<Choice>,
    /// The typed search, its hits and the chosen related party.
    pub(super) query: String,
    pub(super) hits: Vec<Hit>,
    pub(super) chosen: Option<Resolved>,
}
impl LinkModal {
    /// The record kind the radio asks for.
    fn kind(&self) -> &'static str {
        if self.values.get("target_kind").map(String::as_str) == Some("person") {
            "person"
        } else {
            "company"
        }
    }
}
pub(super) struct LinksPage {
    pub(super) shared: Arc<Shared>,
    pub(super) company: OrganisationId,
    pub(super) framed: bool,
    pub(super) columns: KeptColumns,
    pub(super) list: ListState,
    pub(super) modal: Option<LinkModal>,
    pub(super) pending_unlink: Option<Entry>,
    pub(super) flash: Flash,
}
impl LinksPage {
    async fn roles(&self, db: &Db, scope: &Scope) -> Result<Vec<Choice>> {
        let roles = self
            .shared
            .company
            .relationship_roles(db, scope, false)
            .await?;
        let client = db.get().await?;
        let mut choices = Vec::new();
        for role in roles {
            if crate::relationships::may_manage_role(&**client, scope, &role.code).await? {
                choices.push(Choice::new(role.name, role.id.get().to_string()).detail(role.code));
            }
        }
        Ok(choices)
    }
    /// Whether ended and unlinked links are listed too.
    fn history(&self) -> bool {
        self.list.filters["history"] == "yes"
    }
    async fn links(&self, db: &Db, scope: &Scope) -> Result<Links> {
        self.shared
            .company
            .company_relationships(
                db,
                scope,
                self.company,
                self.history(),
                &self.list.search,
                window(&self.list),
            )
            .await
    }
    async fn draw(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.ready(db, scope).await?;
        let client = db.get().await?;
        let company = organisation::heading(&**client, scope, self.company.get())
            .await?
            .ok_or(Error::NotFound)?;
        let writable = writable(&**client, scope, self.company.get()).await?;
        let can_view_person = bilibi_authz::holds(&**client, scope, bilibi_person::VIEW).await?;
        let can_update = writable == Writable::Yes;
        let can_add = can_update && has_assignable_role(&**client, scope).await?;
        // A search the owner refuses (too long, or too many linked people to
        // search by name) shows why in place of the rows.
        let (mut links, refusal) = match self.links(db, scope).await {
            Ok(links) => (links, None),
            Err(Error::Refused(message)) => (
                Links {
                    entries: Vec::new(),
                    total: 0,
                },
                Some(message),
            ),
            Err(error) => return Err(error),
        };
        if self
            .list
            .clamp_to_last_page((links.total as u64).div_ceil(self.list.page_size), true)
        {
            links = self.links(db, scope).await?;
        }
        let entries = &links.entries;
        let title = format!("{} — Relationships", company.name);
        let back_title = format!("Back to {}", company.name);
        let mut html = self.flash.render()?;
        html.push(&render(&CodeHeader {
            title: Html::text(&title),
            code: render(&CodeCell {
                text: &company.code,
            })?,
            header_actions: render(&BackLink {
                id: "relationships-back",
                href: &format!("/companies/{}", company.id.get()),
                title: &back_title,
                ..BackLink::default()
            })?,
        })?);
        if writable == Writable::Archived {
            html.push(&render(&Alert {
                kind: StatusKind::Warning,
                id: "company-archived",
                class: "ui-before",
                body: Html::text("This company is archived and read-only."),
            })?);
        }
        let mut actions = Html::EMPTY;
        if can_add {
            actions.push(&render(&Button {
                id: "add-rel-btn",
                event: "new",
                button_type: "button",
                variant: ButtonVariant::Primary,
                body: Html::text("Add relationship"),
                ..Button::default()
            })?);
        }
        let mut body = render(&Wrap {
            class: "ui-inset pb-2 sm:pb-2",
            body: render(&SectionHeading {
                id: "company-relationships-heading",
                title: "Relationships",
                count: Some(links.total as usize),
                actions: render(&Wrap {
                    class: "flex items-center gap-2",
                    body: actions,
                })?,
                ..SectionHeading::default()
            })?,
        })?;
        body.push(&render(&FilterToolbar::new(
            "company-relationships-filters",
            vec![
                ToolbarControl::search(
                    "company-relationships-search",
                    "search",
                    "Search relationships",
                    &self.list.search,
                    "Search by company or person name...",
                ),
                ToolbarControl::select(
                    "relationships-history",
                    "history",
                    "History",
                    &self.list.filters["history"],
                    vec![
                        Choice::new("Current only", ""),
                        Choice::new("Current and past", "yes"),
                    ],
                ),
            ],
        ))?);
        if let Some(message) = &refusal {
            body.push(&render(&Alert {
                kind: StatusKind::Warning,
                id: "company-relationships-search-refused",
                class: "ui-after mx-5 sm:mx-6",
                body: Html::text(message),
            })?);
        }
        let ids = entries.iter().map(|entry| entry.relationship.id.get());
        LINKS.load(db, scope, &mut self.columns, ids).await?;
        let mut rows = Vec::with_capacity(entries.len());
        let mut has_row_actions = false;
        {
            let client = db.get().await?;
            for entry in entries {
                let row_editable = can_update
                    && !entry.relationship.unlinked()
                    && crate::relationships::may_manage_role(&**client, scope, &entry.role.code)
                        .await?;
                if row_editable {
                    has_row_actions = true;
                }
                rows.push(link_row(
                    entry,
                    self.columns.mode(),
                    can_view_person,
                    self.framed,
                    row_editable,
                )?);
            }
        }
        let counts = PageCounts::new(self.list.page, self.list.page_size, links.total as u64);
        body.push(&render(
            &link_table(
                &self.columns,
                rows,
                "Company relationships",
                has_row_actions,
                if !self.list.search.trim().is_empty() {
                    "No relationships match this search."
                } else if self.history() {
                    "No relationships recorded for this company, current or past."
                } else {
                    "No current relationships. Choose Current and past to see ended or unlinked ones."
                },
            )
            .pagination(Pagination::new(
                "company-relationships-pages",
                counts,
                &PAGE_SIZES,
            )),
        )?);
        html.push(&render(&Card {
            id: "company-relationships-card",
            class: "ui-before",
            inner_class: "p-0",
            role: "region",
            labelledby: "company-relationships-heading",
            body,
            ..Card::default()
        })?);
        if let Some(modal) = &self.modal {
            html.push(&self.link_modal(&company.name, modal)?);
        } else if let Some(entry) = &self.pending_unlink {
            html.push(&render(&(ConfirmDialog{ id: "unlink-rel-confirm",
                consequence: &format!(
                    "The {} relationship with {} will be unlinked.",
                    entry.label, entry.other_name
                ),
                detail: "Both parties are kept. The relationship stays in the history with its dates and can no longer be edited.",
                confirm: "Unlink",
                working: "Unlinking…",
                confirm_event: "unlink",
                cancel_event: "cancel_unlink",
            }))?);
        }
        Ok(LiveBody {
            html: page("company-relationships-page", PageVariant::Detail, html)?,
            query: self.columns.query(self.list.to_params()),
            rows: 1,
            ..LiveBody::default()
        })
    }
    fn link_modal(&self, company: &str, modal: &LinkModal) -> Result<Html> {
        modals::link_modal(&self.shared.records, self.flash.map(), company, modal)
    }
    /// The two checks every write's opening makes again:
    /// reach over the company, and the company unarchived.
    async fn guard(&mut self, client: &(impl GenericClient + Sync), scope: &Scope) -> Result<bool> {
        Ok(match writable(client, scope, self.company.get()).await? {
            Writable::Yes => true,
            Writable::Forbidden => {
                self.pending_unlink = None;
                self.flash.error(super::admin_denied());
                false
            }
            Writable::Archived => {
                self.pending_unlink = None;
                self.flash.error(ARCHIVED);
                false
            }
        })
    }
    async fn find(&self, db: &Db, scope: &Scope, id: RelationshipId) -> Result<Option<Entry>> {
        match self
            .shared
            .company
            .company_relationship(db, scope, self.company, id)
            .await
        {
            Ok(entry) => Ok(Some(entry).filter(|entry| !entry.relationship.unlinked())),
            Err(Error::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
impl LiveState<Scope, Error> for LinksPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
                LiveInput::Params(values) => {
                    self.columns.at_address(values);
                    self.list =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?
                }
                LiveInput::Refresh => {}
            }
            self.draw(request.db, request.scope).await
        })
    }
}
