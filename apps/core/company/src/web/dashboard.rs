//! The dashboard entries (embed
//! `dashboard.companies`, and `DashboardCompanyPanel`, embed
//! `dashboard.company`): the tenant's live company counts beside the viewer's
//! company name, and that company's facts. The viewer's company is the one
//! they are working in (`Scope::current_company`: the chosen, remembered or
//! first valid desk). A missing desk is not a refusal: the card has no
//! current company to show. Both read
//! `summary` once per refresh period the dashboard asks for; `dashboard.companies`
//! requires `admin.company.update`, `dashboard.company` needs no capability to
//! read, and each link is offered only to a reader its page admits.
use super::views::render;
use crate::{organisation::display_name, LIST, VIEW};
use askama::Template;
use bilibi_dashboard::PanelArgs;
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

/// The one company a panel shows.
struct Current {
    id: i64,
    code: String,
    name: String,
    status: String,
}
/// What a panel shows, read in one statement and so one snapshot: the
/// viewer's current company by id, and either the tenant's live company counts
/// (the strip) or only whether it has any (the card). The card never counts.
struct Summary {
    /// Live companies and active ones; the card reads `(1, 0)` when any exists.
    total: i64,
    active: i64,
    company: Option<Current>,
}
async fn summary(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    counts: bool,
) -> Result<Summary> {
    let current = scope.current_company().map_or(0, |id| id.get());
    let totals = if counts {
        "(SELECT count(*) AS total, count(*) FILTER (WHERE status = 'active') AS active FROM companies WHERE tenant_id = $1 AND deleted_at IS NULL)"
    } else {
        "(SELECT count(*) AS total, 0::int8 AS active FROM (SELECT 1 FROM companies WHERE tenant_id = $1 AND deleted_at IS NULL LIMIT 1) one)"
    };
    let row = client
        .query_one(
            &format!("SELECT c.id, c.code, c.name, c.legal_name, c.status, t.total, t.active FROM {totals} t LEFT JOIN companies c ON c.tenant_id = $1 AND c.id = $2 AND c.deleted_at IS NULL"),
            &[&scope.tenant(), &current],
        )
        .await?;
    let total: i64 = row.get(5);
    Ok(Summary {
        total,
        active: row.get(6),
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
        link: &str,
        counts: bool,
    ) -> Result<(&Summary, bool, bool, &RecordWords)> {
        let fresh = self
            .read
            .as_ref()
            .is_some_and(|(_, _, _, _, at)| args.refresh.is_zero() || at.elapsed() < args.refresh);
        if !fresh {
            let client = db.get().await?;
            let read = summary(&**client, scope, counts).await?;
            let linked = bilibi_authz::holds(&**client, scope, link).await?;
            let can_manage_desks = !counts
                && read.company.is_none()
                && read.total > 0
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
    cache: Cache,
}
impl Stats {
    pub fn new(request: &PageRequest<'_, Scope>) -> Result<Self> {
        Ok(Self {
            args: PanelArgs::from_request(request)?,
            cache: Cache { read: None },
        })
    }
}
impl LiveState<Scope, Error> for Stats {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            only_refresh(&request.input)?;
            let (read, linked, _, _) = self
                .cache
                .summary(request.db, request.scope, &self.args, LIST, true)
                .await?;
            let mut items = vec![
                StatItem::number("Total", read.total),
                StatItem::number("Active", read.active),
            ];
            if let Some(company) = read.company.as_ref() {
                items.push(StatItem::text("Current", company.name.as_str()));
            } else if read.total == 0 {
                items.push(StatItem::text("Current", "—"));
            }
            let strip = render(&StatStrip {
                id: "stat-companies",
                title: "Companies",
                href: if linked && !self.args.editing {
                    "/companies"
                } else {
                    ""
                },
                items,
            })?;
            let id = self.args.id();
            Ok(LiveBody {
                html: render(&View {
                    id: &id,
                    body: strip,
                })?
                .to_string(),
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
                .summary(request.db, request.scope, &self.args, VIEW, false)
                .await?;
            let id = self.args.id();
            if read.company.is_none() && read.total > 0 && !self.args.editing {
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
                None if read.total == 0 => render(
                    &EmptyState::missing("No company yet.", "")
                        .id("dashboard-current-company-none"),
                )?,
                None => {
                    let mut empty = EmptyState::missing(
                        "No desk",
                        if can_manage_desks {
                            "Assign yourself a desk in Users to work in a company."
                        } else {
                            "Ask an administrator for a desk to see a company here."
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
