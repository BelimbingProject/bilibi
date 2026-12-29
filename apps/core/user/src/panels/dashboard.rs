//! The Users stat strip and recent-users table share a desk-scoped summary.
//! The separate missing-desks panel uses the same tenant-wide population as
//! the Users repair filter.
use super::{event, render, summary, verified_badge, Listed, Strong, Summary};
use crate::{contributions::LIST, web::Pages};
use askama::Template;
use bilibi_dashboard::PanelArgs;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_security::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageRequest},
    params, ActionLink, BuiltinColumn, Card, ColumnsOutcome, FlexRow, FlexTable, Html, ListColumns,
    SectionHeading, StatItem, StatStrip, TableEmpty,
};
use std::time::Instant;

bilibi_table_columns::table_columns! { "core/user",
    static USERS = bilibi_table_columns::TableColumns::new("users")
        .shown(&[("organisation_id", "company")]);
}

/// What a panel shows.
enum Read {
    /// The actor may not list accounts.
    Hidden,
    Accounts(Summary),
}
impl Read {
    fn accounts(&self) -> Option<&Summary> {
        match self {
            Self::Accounts(summary) => Some(summary),
            Self::Hidden => None,
        }
    }
}

/// The last read and when; `refresh` from the dashboard says how long it stands.
struct Cache {
    read: Option<(Read, Instant)>,
}
impl Cache {
    async fn summary(
        &mut self,
        db: &Db,
        pages: &Pages,
        scope: &Scope,
        args: &PanelArgs,
    ) -> Result<&Read> {
        let fresh = self
            .read
            .as_ref()
            .is_some_and(|(_, at)| args.refresh.is_zero() || at.elapsed() < args.refresh);
        if !fresh {
            let value = if pages.allowed(db, scope, LIST).await? {
                let client = db.get().await?;
                let companies = bilibi_company::work_companies(&**client, scope, &[LIST]).await?;
                let ids: Vec<i64> = companies.iter().map(|company| company.id.get()).collect();
                Read::Accounts(summary(&**client, scope, &ids).await?)
            } else {
                Read::Hidden
            };
            self.read = Some((value, Instant::now()));
        }
        Ok(&self.read.as_ref().ok_or(Error::Internal)?.0)
    }
}

pub(crate) struct Stats {
    pages: Pages,
    args: PanelArgs,
    cache: Cache,
}
impl Stats {
    pub fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        Ok(Self {
            pages,
            args: PanelArgs::from_request(request)?,
            cache: Cache { read: None },
        })
    }
}
impl LiveState<Scope, Error> for Stats {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if !matches!(request.input, LiveInput::Refresh) {
                return Err(Error::Invalid);
            }
            let read = self
                .cache
                .summary(request.db, &self.pages, request.scope, &self.args)
                .await?;
            let accounts = read.accounts();
            let (total, verified, unverified) = match accounts {
                Some(summary) => (
                    summary.total.to_string(),
                    summary.verified.to_string(),
                    (summary.total - summary.verified).to_string(),
                ),
                None => ("—".into(), "—".into(), "—".into()),
            };
            let id = self.args.id();
            let html = render(&StatStrip {
                id: &id,
                title: "Users",
                href: if accounts.is_some() && !self.args.editing {
                    "/users"
                } else {
                    ""
                },
                items: vec![
                    StatItem::number("Total", total),
                    StatItem::number("Verified", verified),
                    StatItem::number("Unverified", unverified),
                ],
            })?;
            Ok(LiveBody {
                html: html.to_string(),
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
}

#[derive(Template)]
#[template(
    source = r#"<div id="{{ id }}" data-target="{{ id }}">{{ card }}</div>"#,
    ext = "html"
)]
struct View<'a> {
    id: &'a str,
    card: Html,
}
#[derive(Template)]
#[template(
    source = r#"<div class="ui-inset px-5 sm:px-6">{{ heading }}</div>{{ table }}"#,
    ext = "html"
)]
struct CardBody {
    heading: Html,
    table: Html,
}

pub(crate) struct People {
    pages: Pages,
    args: PanelArgs,
    cache: Cache,
    columns: KeptColumns,
}
impl People {
    pub fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        // columns: USERS
        let columns = KeptColumns::later(
            pages.views.clone(),
            "core-user-dashboard",
            ListColumns::mount(
                "dashboard-users",
                vec![
                    BuiltinColumn::new("name", "Name").grid_field("users.name"),
                    BuiltinColumn::new("company", "Company"),
                    BuiltinColumn::new("email", "Email").grid_field("users.email"),
                    BuiltinColumn::new("email_verified", "Email verified")
                        .grid_field("users.email_verified_at"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            &Default::default(),
        );
        Ok(Self {
            pages,
            args: PanelArgs::from_request(request)?,
            cache: Cache { read: None },
            columns,
        })
    }
}
impl LiveState<Scope, Error> for People {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut rows_changed = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => match event(value)? {
                    "people_grid" => {
                        let values = params::string_values_checked(value, params::FIELD_LIMIT)
                            .map_err(Error::refused)?;
                        if let ColumnsOutcome::Update | ColumnsOutcome::Noop = self
                            .columns
                            .handle(request.db, request.scope, &values)
                            .await
                        {
                            rows_changed = false;
                        }
                    }
                    _ => return Err(Error::Invalid),
                },
            }
            let read = self
                .cache
                .summary(request.db, &self.pages, request.scope, &self.args)
                .await?;
            let accounts = read.accounts();
            let users: &[Listed] = accounts.map_or(&[], |s| s.users.as_slice());
            self.columns.ready(request.db, request.scope).await?;
            if rows_changed {
                self.columns.load(users, Listed::key);
            }
            let mut rows = Vec::with_capacity(users.len());
            for user in users {
                rows.push(
                    FlexRow::new(user.key())
                        .slot("name", render(&Strong { text: &user.name })?)
                        .slot(
                            "company",
                            Html::text(user.company_name.as_deref().unwrap_or("—")),
                        )
                        .slot("email", Html::text(&user.email))
                        .slot("email_verified", verified_badge(user)?),
                );
            }
            let id = self.args.id();
            USERS
                .load(
                    request.db,
                    request.scope,
                    &mut self.columns,
                    users.iter().map(Listed::key),
                )
                .await?;
            let mut table = FlexTable::new("dashboard-users", self.columns.flex_columns(), rows);
            self.columns.apply_to(&mut table);
            table.event = "people_grid";
            table.target = &id;
            table.caption = "People in this workspace";
            table.framed = false;
            if users.is_empty() {
                table.empty = Some(TableEmpty::Content(Html::text(match read {
                    Read::Accounts(_) => "No accounts in this workspace yet.",
                    Read::Hidden => "—",
                })));
            }
            let actions = if accounts.is_some() && !self.args.editing {
                render(&ActionLink {
                    id: "dashboard-users-open",
                    icon: "forward",
                    title: "All users",
                    href: "/users",
                    method: "",
                    body: Html::text("All users"),
                })?
            } else {
                Html::EMPTY
            };
            let heading = render(&SectionHeading {
                id: "dashboard-recent-users-heading",
                title: "People in this workspace",
                actions,
                ..SectionHeading::default()
            })?;
            let card = render(&Card {
                id: "dashboard-recent-users",
                inner_class: "p-0",
                role: "region",
                labelledby: "dashboard-recent-users-heading",
                body: render(&CardBody {
                    heading,
                    table: render(&table)?,
                })?,
                ..Card::default()
            })?;
            Ok(LiveBody {
                html: render(&View { id: &id, card })?.to_string(),
                rows: users.len(),
                ..LiveBody::default()
            })
        })
    }
}

/// A full-width section can disappear without leaving an empty grid cell.
pub(crate) struct MissingDesks {
    args: PanelArgs,
    cache: bilibi_dashboard::PanelCache,
}

impl MissingDesks {
    pub fn new(request: &PageRequest<'_, Scope>) -> Result<Self> {
        Ok(Self {
            args: PanelArgs::from_request(request)?,
            cache: Default::default(),
        })
    }
}

impl LiveState<Scope, Error> for MissingDesks {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if !matches!(request.input, LiveInput::Refresh) {
                return Err(Error::Invalid);
            }
            let id = self.args.id();
            let client = request.db.get().await?;
            if !bilibi_authz::holds(&**client, request.scope, LIST).await?
                || !bilibi_authz::holds(&**client, request.scope, crate::DESK_MANAGE).await?
            {
                self.cache = Default::default();
                return Ok(LiveBody {
                    html: render(&View {
                        id: &id,
                        card: Html::EMPTY,
                    })?
                    .to_string(),
                    ..LiveBody::default()
                });
            }
            if let Some(html) = self.cache.fresh(&self.args) {
                return Ok(LiveBody {
                    html: html.to_string(),
                    ..LiveBody::default()
                });
            }
            let companies = crate::missing_desks::operating_ids(&**client, request.scope).await?;
            let total: i64 = client
                .query_one(
                    &format!("SELECT count(*) {}", crate::missing_desks::missing_from(2)),
                    &[&request.scope.tenant(), &companies],
                )
                .await?
                .get(0);
            let card = if self.args.editing {
                render(&Card {
                    body: render(&SectionHeading {
                        title: "Missing desks",
                        count: Some(total as usize),
                        ..Default::default()
                    })?,
                    ..Default::default()
                })?
            } else if total == 0 {
                Html::EMPTY
            } else {
                let action = render(&bilibi_ui::Button {
                    href: "/users?resetRequested=without_desk",
                    body: Html::text("Open Users"),
                    ..Default::default()
                })?;
                render(&bilibi_ui::Alert {
                    id: "dashboard-missing-desks",
                    kind: bilibi_ui::StatusKind::Error,
                    body: render(&bilibi_ui::Cluster {
                        parts: vec![
                            Html::text(&crate::missing_desks::count_label(total)),
                            action,
                        ],
                    })?,
                    ..Default::default()
                })?
            };
            Ok(LiveBody {
                html: self
                    .cache
                    .store(render(&View { id: &id, card })?.to_string()),
                ..LiveBody::default()
            })
        })
    }
}
