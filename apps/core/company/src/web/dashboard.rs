//! The dashboard entries (embed
//! `dashboard.companies`, and `DashboardCompanyPanel`, embed
//! `dashboard.company`): the tenant's live company counts, and the viewer's
//! current company facts. The viewer's company is the one they are working in
//! (`Scope::current_company`: the chosen, remembered or first valid desk). A
//! missing desk is not a refusal: the card has no current company to show.
//! Both refresh at the period the dashboard asks for; `dashboard.companies`
//! requires `admin.company.update`, `dashboard.company` needs no capability to
//! read, and each link is offered only to a reader its page admits.
use super::views::render;
use crate::{organisation::display_name, LIST, VIEW};
use askama::Template;
use bilibi_dashboard::{PanelArgs, PanelCache};
use bilibi_database::{Db, Error, Result};
use bilibi_grid::RecordWords;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageRequest},
    ActionLink, Badge, BadgeKind, Button, Card, EmptyState, Fact, Facts, Html, SectionHeading,
    StatItem, StatStrip,
};
use std::time::Instant;
use tokio_postgres::GenericClient;

async fn counts(client: &(impl GenericClient + Sync), scope: &Scope) -> Result<(i64, i64)> {
    let row = client
        .query_one(
            "SELECT count(*), count(*) FILTER (WHERE status = 'active') FROM companies WHERE tenant_id = $1 AND deleted_at IS NULL",
            &[&scope.tenant()],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

/// The one company a panel shows.
struct Current {
    id: i64,
    code: String,
    name: String,
    status: String,
}
/// What the current-company card shows, read in one statement and so one
/// snapshot: the viewer's current company by id and whether the tenant has any
/// live company. The card never counts.
struct Summary {
    has_any: bool,
    company: Option<Current>,
}
async fn summary(client: &(impl GenericClient + Sync), scope: &Scope) -> Result<Summary> {
    let current = scope.current_company().map_or(0, |id| id.get());
    let row = client
        .query_one(
            "SELECT c.id, c.code, c.name, c.legal_name, c.status, t.has_any FROM (SELECT EXISTS (SELECT 1 FROM companies WHERE tenant_id = $1 AND deleted_at IS NULL) AS has_any) t LEFT JOIN companies c ON c.tenant_id = $1 AND c.id = $2 AND c.deleted_at IS NULL",
            &[&scope.tenant(), &current],
        )
        .await?;
    Ok(Summary {
        has_any: row.get(5),
        company: row.get::<_, Option<i64>>(0).map(|id| Current {
            id,
            code: row.get(1),
            name: display_name(row.get::<_, Option<&str>>(3), row.get(2)),
            status: row.get(4),
        }),
    })
}

/// The last read, whether its link may show, the tenant's words for the
/// company's fields, and when; `refresh` from the dashboard says how long it
/// stands.
struct Cache {
    read: Option<(Summary, bool, bool, RecordWords, Instant)>,
}
impl Cache {
    async fn summary(
        &mut self,
        db: &Db,
        scope: &Scope,
        args: &PanelArgs,
    ) -> Result<(&Summary, bool, bool, &RecordWords)> {
        let fresh = self
            .read
            .as_ref()
            .is_some_and(|(_, _, _, _, at)| args.refresh.is_zero() || at.elapsed() < args.refresh);
        if !fresh {
            let client = db.get().await?;
            let read = summary(&**client, scope).await?;
            let linked = bilibi_authz::holds(&**client, scope, VIEW).await?;
            let can_manage_desks = read.company.is_none()
                && read.has_any
                && bilibi_authz::holds(&**client, scope, "admin.user.desk.manage").await?
                && bilibi_authz::holds(&**client, scope, "admin.user.list").await?;
            let words = RecordWords::load(&**client, scope, "companies").await?;
            self.read = Some((read, linked, can_manage_desks, words, Instant::now()));
        }
        let (read, linked, can_manage_desks, words, _) =
            self.read.as_ref().ok_or(Error::Internal)?;
        Ok((read, *linked, *can_manage_desks, words))
    }
}

#[derive(Template)]
#[template(
    source = r#"<div id="{{ id }}" data-target="{{ id }}">{{ body }}</div>"#,
    ext = "html"
)]
struct View<'a> {
    id: &'a str,
    body: Html,
}
#[derive(Template)]
#[template(
    source = r#"<code class="font-medium">{{ code }}</code>"#,
    ext = "html"
)]
struct Code<'a> {
    code: &'a str,
}

fn only_refresh(input: &LiveInput<'_>) -> Result<()> {
    match input {
        LiveInput::Refresh => Ok(()),
        _ => Err(Error::Invalid),
    }
}

pub(crate) struct Stats {
    args: PanelArgs,
    cache: PanelCache,
}
impl Stats {
    pub fn new(request: &PageRequest<'_, Scope>) -> Result<Self> {
        Ok(Self {
            args: PanelArgs::from_request(request)?,
            cache: PanelCache::default(),
        })
    }
}
impl LiveState<Scope, Error> for Stats {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            only_refresh(&request.input)?;
            if let Some(html) = self.cache.fresh(&self.args) {
                return Ok(LiveBody {
                    html: html.to_owned(),
                    rows: 1,
                    ..LiveBody::default()
                });
            }
            let (total, active, linked) = {
                let client = request.db.get().await?;
                let (total, active) = counts(&**client, request.scope).await?;
                let linked = bilibi_authz::holds(&**client, request.scope, LIST).await?;
                (total, active, linked)
            };
            let strip = render(&StatStrip {
                id: "stat-companies",
                title: "Companies",
                href: if linked && !self.args.editing {
                    "/companies"
                } else {
                    ""
                },
                items: vec![
                    StatItem::number("Total", total),
                    StatItem::number("Active", active),
                ],
            })?;
            let id = self.args.id();
            let html = render(&View {
                id: &id,
                body: strip,
            })?
            .to_string();
            Ok(LiveBody {
                html: self.cache.store(html),
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
}

pub(crate) struct CurrentCompany {
    args: PanelArgs,
    cache: Cache,
}
impl CurrentCompany {
    pub fn new(request: &PageRequest<'_, Scope>) -> Result<Self> {
        Ok(Self {
            args: PanelArgs::from_request(request)?,
            cache: Cache { read: None },
        })
    }
}
impl LiveState<Scope, Error> for CurrentCompany {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            only_refresh(&request.input)?;
            let (read, linked, can_manage_desks, words) = self
                .cache
                .summary(request.db, request.scope, &self.args)
                .await?;
            let id = self.args.id();
            if read.company.is_none() && read.has_any && !self.args.editing {
                return Ok(LiveBody {
                    html: render(&View {
                        id: &id,
                        body: Html::EMPTY,
                    })?
                    .to_string(),
                    rows: 0,
                    ..LiveBody::default()
                });
            }
            let actions = match &read.company {
                Some(company) if linked && !self.args.editing => {
                    let href = format!("/companies/{}", company.id);
                    render(&ActionLink {
                        id: "dashboard-company-open",
                        icon: "forward",
                        title: "Open company",
                        href: &href,
                        method: "",
                        body: Html::text("Open company"),
                    })?
                }
                _ => Html::EMPTY,
            };
            let heading = render(&SectionHeading {
                id: "dashboard-current-company-heading",
                title: "Current company",
                actions,
                ..SectionHeading::default()
            })?;
            let content = match &read.company {
                None if !read.has_any => render(
                    &EmptyState::missing("No company yet.", "")
                        .id("dashboard-current-company-none"),
                )?,
                None => {
                    let mut empty = EmptyState::missing(
                        "No desk",
                        if can_manage_desks {
                            "Assign yourself a desk in Users to work in a company."
                        } else {
                            "Ask your administrator for a desk to see a company here."
                        },
                    )
                    .id("dashboard-current-company-none");
                    if can_manage_desks && !self.args.editing {
                        empty = empty.action(render(&Button {
                            id: "dashboard-current-company-users",
                            href: "/users",
                            body: Html::text("Open Users"),
                            ..Button::default()
                        })?);
                    }
                    render(&empty)?
                }
                Some(company) => render(&Facts {
                    id: "dashboard-company-facts",
                    items: vec![
                        Fact {
                            title: words.field("name", "Name"),
                            id: "dashboard-company-name",
                            value: Html::text(&company.name),
                        },
                        Fact {
                            title: words.field("code", "Code"),
                            id: "",
                            value: render(&Code {
                                code: &company.code,
                            })?,
                        },
                        Fact {
                            title: words.field("status", "Status"),
                            id: "",
                            value: render(&Badge {
                                kind: if company.status == "active" {
                                    BadgeKind::Success
                                } else {
                                    BadgeKind::Warning
                                },
                                dot: true,
                                class: "",
                                body: Html::text(&company.status),
                            })?,
                        },
                    ],
                })?,
            };
            let mut card_body = heading;
            card_body.push(&content);
            let body = render(&Card {
                id: "dashboard-current-company",
                role: "region",
                labelledby: "dashboard-current-company-heading",
                body: card_body,
                ..Card::default()
            })?;
            Ok(LiveBody {
                html: render(&View { id: &id, body })?.to_string(),
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
}
