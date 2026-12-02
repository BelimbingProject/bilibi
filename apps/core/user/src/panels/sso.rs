//! Company sign-in and provisioning summary panel (`user.company-sso`) for `/companies/{id}`.
use super::render;
use crate::web::Pages;
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_security::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageRequest},
    params, Badge, BadgeKind, Button, Card, Fact, Facts, Html, SectionHeading,
};

#[derive(Template)]
#[template(
    source = r#"<div id="{{ id }}" data-target="{{ id }}">{{ card }}</div>"#,
    ext = "html"
)]
struct View<'a> {
    id: &'a str,
    card: Html,
}

pub(crate) struct CompanySso {
    pages: Pages,
    anchor: String,
    company: i64,
}

impl CompanySso {
    pub fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        Ok(Self {
            pages,
            anchor: request.path.get("panel").cloned().ok_or(Error::Invalid)?,
            company: params::positive_id(request.path.get("id").map(String::as_str))
                .ok_or(Error::Invalid)?,
        })
    }

    async fn view(&self, db: &Db, scope: &Scope) -> Result<LiveBody> {
        let client = db.get().await?;
        match self
            .pages
            .users
            .sso_company(&**client, scope, self.company)
            .await
        {
            Ok(()) => {}
            Err(Error::Forbidden | Error::NotFound) => {
                return Ok(LiveBody {
                    html: render(&View {
                        id: &self.anchor,
                        card: Html::EMPTY,
                    })?
                    .to_string(),
                    rows: 0,
                    ..LiveBody::default()
                });
            }
            Err(error) => return Err(error),
        }
        let rows = client
            .query(
                "SELECT enabled, enforce_sso FROM user_identity_providers WHERE tenant_id = $1 AND company_id = $2 ORDER BY id LIMIT 100",
                &[&scope.tenant(), &self.company],
            )
            .await?;
        let total = rows.len();
        let enabled = rows.iter().filter(|row| row.get::<_, bool>(0)).count();
        let enforced = rows
            .iter()
            .any(|row| row.get::<_, bool>(0) && row.get::<_, bool>(1));

        let heading_id = format!("{}-heading", self.anchor);
        let href = format!(
            "/companies/{}/sso?return=%2Fcompanies%2F{}%3Ftab%3Dadministration",
            self.company, self.company
        );
        let status_pill = if enabled > 0 {
            render(&Badge::status(BadgeKind::Success, "enabled"))?
        } else if total > 0 {
            render(&Badge::status(BadgeKind::Neutral, "disabled"))?
        } else {
            render(&Badge::status(BadgeKind::Neutral, "not configured"))?
        };
        let mut body = render(&SectionHeading {
            id: &heading_id,
            title: "Sign-in and provisioning",
            title_actions: status_pill,
            description: "Single sign-on (OIDC) and automatic directory provisioning (SCIM) for this company.",
            actions: render(&Button {
                id: &format!("{}-configure", self.anchor),
                href: &href,
                body: Html::text("Configure sign-in"),
                ..Button::default()
            })?,
            ..SectionHeading::default()
        })?;
        let connections_text = match (total, enabled) {
            (0, _) => "None configured".to_owned(),
            (1, 1) => "1 connection (active)".to_owned(),
            (1, 0) => "1 connection (disabled)".to_owned(),
            (n, e) => format!("{n} connections ({e} active)"),
        };
        let policy_text = if enforced {
            "Single sign-on required"
        } else {
            "Password and configured providers"
        };
        body.push(&render(&Facts {
            id: &format!("{}-facts", self.anchor),
            items: vec![
                Fact {
                    title: "Identity providers",
                    id: "",
                    value: Html::text(&connections_text),
                },
                Fact {
                    title: "Sign-in policy",
                    id: "",
                    value: Html::text(policy_text),
                },
            ],
        })?);
        let card = render(&Card {
            id: &format!("{}-card", self.anchor),
            role: "region",
            labelledby: &heading_id,
            body,
            ..Card::default()
        })?;
        Ok(LiveBody {
            html: render(&View {
                id: &self.anchor,
                card,
            })?
            .to_string(),
            rows: total,
            ..LiveBody::default()
        })
    }
}

impl LiveState<Scope, Error> for CompanySso {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if matches!(request.input, LiveInput::Event(_)) {
                return Err(Error::Invalid);
            }
            self.view(request.db, request.scope).await
        })
    }
}
