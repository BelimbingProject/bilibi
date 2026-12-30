//! The Relationships card of a record page.
use super::*;

/// The Relationships card of a record page:
/// the party's current links, read-only, with a link to a company's
/// relationships page: Manage for those who may change it, View for others.
pub(super) struct Panel {
    pub(super) shared: Arc<Shared>,
    pub(super) framed: bool,
    pub(super) id: String,
    pub(super) party: PartyId,
    pub(super) columns: KeptColumns,
    pub(super) list: ListState,
}
impl Panel {
    async fn links(&self, db: &Db, scope: &Scope) -> Result<crate::RelationshipLinks> {
        match self.party {
            PartyId::Organisation(company) => {
                self.shared
                    .company
                    .company_relationships(db, scope, company, false, "", window(&self.list))
                    .await
            }
            PartyId::Person(person) => {
                self.shared
                    .company
                    .person_relationships(db, scope, person, false, "", window(&self.list))
                    .await
            }
        }
    }
    async fn draw(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.ready(db, scope).await?;
        let can_view_person =
            bilibi_authz::holds(&**db.get().await?, scope, bilibi_person::VIEW).await?;
        let mut links = self.links(db, scope).await?;
        if self
            .list
            .clamp_to_last_page((links.total as u64).div_ceil(self.list.page_size), true)
        {
            links = self.links(db, scope).await?;
        }
        let entries = &links.entries;
        let heading = format!("{}-heading", self.id);
        let card = format!("{}-card", self.id);
        let manage_id = format!("{}-manage", self.id);
        let editable = match self.party {
            PartyId::Organisation(company) => {
                let client = db.get().await?;
                let can_edit_company = bilibi_authz::holds_proof(&**client, scope, UPDATE).await?
                    && organisation::may_change_record(&**client, scope, company.get()).await?
                    && organisation::require_writable(&**client, scope, company.get(), false)
                        .await
                        .is_ok();
                if can_edit_company {
                    let mut any = has_assignable_role(&**client, scope).await?;
                    if !any {
                        for entry in entries {
                            if !entry.relationship.unlinked()
                                && crate::relationships::may_manage_role(
                                    &**client,
                                    scope,
                                    &entry.role.code,
                                )
                                .await?
                            {
                                any = true;
                                break;
                            }
                        }
                    }
                    any
                } else {
                    false
                }
            }
            PartyId::Person(_) => false,
        };
        let (actions, description) = match self.party {
            PartyId::Organisation(company) => (
                render(&ActionLink {
                    id: &manage_id,
                    icon: if editable { "manage" } else { "" },
                    title: if editable {
                        "Manage relationships"
                    } else {
                        "View relationships"
                    },
                    href: &format!("/companies/{}/relationships", company.get()),
                    body: Html::text(if editable { "Manage" } else { "View" }),
                    ..ActionLink::default()
                })?,
                "Related companies and people, such as customers, vendors and partners.",
            ),
            PartyId::Person(_) => (Html::EMPTY, "Companies linked to this person."),
        };
        let mut body = render(&SectionHeading {
            id: &heading,
            title: "Relationships",
            count: Some(links.total as usize),
            description,
            actions,
            ..SectionHeading::default()
        })?;
        let ids = entries.iter().map(|entry| entry.relationship.id.get());
        LINKS.load(db, scope, &mut self.columns, ids).await?;
        let rows = entries
            .iter()
            .map(|entry| {
                link_row(
                    entry,
                    self.columns.mode(),
                    can_view_person,
                    self.framed,
                    false,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let counts = PageCounts::new(self.list.page, self.list.page_size, links.total as u64);
        let pages = format!("{}-pages", self.id);
        let mut pagination = Pagination::new(&pages, counts, &PAGE_SIZES);
        pagination.target = &self.id;
        let mut table = link_table(
            &self.columns,
            rows,
            "Relationships",
            false,
            "No relationships defined.",
        )
        .pagination(pagination);
        table.target = &self.id;
        body.push(&render(&table)?);
        let card = render(&Card {
            id: &card,
            role: "region",
            labelledby: &heading,
            body,
            ..Card::default()
        })?;
        // The fragment's root carries the panel's own id: the host patches the
        // panel by that id, so a root named otherwise would rename the anchor
        // and every later patch would miss it.
        let html = render(&PanelRoot {
            id: &self.id,
            body: card,
        })?;
        Ok(LiveBody {
            html: html.as_str().to_owned(),
            rows: 1,
            ..LiveBody::default()
        })
    }
}
impl LiveState<Scope, Error> for Panel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                let kind = get(value, "type");
                if !paginate(&mut self.list, kind, value)? {
                    if kind != "grid" {
                        return Err(Error::Invalid);
                    }
                    self.columns
                        .handle(request.db, request.scope, &values_of(value)?)
                        .await;
                }
            }
            self.draw(request.db, request.scope).await
        })
    }
}
