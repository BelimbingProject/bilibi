//! `/knowledge/citations/{article}/{revision}/{start}/{end}`: staff citation
//! trace showing the exact passage an AI answer cited and whether that revision
//! is still current, superseded, or withdrawn.
use super::{audience_label, render, revision_path, Pages, Region, INDEX};
use crate::{Citation, CitedStatus};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::*, status_badge, ActionLink, BackLink, BadgeKind, Card, Fact, Facts, Header, Html,
    Markdown, PageVariant, SectionHeading,
};
use std::collections::HashMap;

pub(crate) struct CitationPage {
    pages: Pages,
    citation: Citation,
}

fn citation_slug(query: &HashMap<String, String>) -> String {
    query.get("slug").map_or("", |slug| slug.trim()).to_owned()
}

impl CitationPage {
    pub async fn new(
        db: &Db,
        pages: Pages,
        scope: &Scope,
        request: &PageRequest<'_, Scope>,
    ) -> Result<Self> {
        let parse_pos = |k: &str| {
            request
                .path
                .get(k)
                .and_then(|v| v.parse::<i64>().ok())
                .filter(|n| *n > 0)
                .ok_or(Error::NotFound)
        };
        let parse_off = |k: &str| {
            request
                .path
                .get(k)
                .and_then(|v| v.parse::<i32>().ok())
                .filter(|n| *n >= 0)
                .ok_or(Error::NotFound)
        };
        let citation = Citation {
            article_id: parse_pos("article")?,
            revision_id: parse_pos("revision")?,
            revision_number: 0,
            position: 0,
            slug: citation_slug(request.query),
            start: parse_off("start")?,
            end: parse_off("end")?,
        };
        let _ = pages.knowledge.trace_citation(db, scope, &citation).await?;
        Ok(Self { pages, citation })
    }

    async fn view(&self, db: &Db, scope: &Scope, citation: &Citation) -> Result<LiveBody> {
        let traced = self
            .pages
            .knowledge
            .trace_citation(db, scope, citation)
            .await?;
        let clock = self.pages.clock(db, scope).await?;

        let status_pill = match traced.status {
            CitedStatus::Current => status_badge(BadgeKind::Success, "Current"),
            CitedStatus::Superseded { number } => status_badge(
                BadgeKind::Warning,
                &format!("Superseded by revision #{number}"),
            ),
            CitedStatus::Restricted => status_badge(BadgeKind::Warning, "Restricted"),
            CitedStatus::Withdrawn => status_badge(BadgeKind::Danger, "Withdrawn"),
        };

        let mut actions = render(BackLink {
            id: "knowledge-citation-back",
            href: INDEX,
            title: "Back to knowledge",
            ..BackLink::default()
        })?;
        actions.push(&render(ActionLink {
            id: "knowledge-citation-open-article",
            href: &revision_path(traced.citation.article_id, traced.citation.revision_id),
            body: Html::text("Open cited revision"),
            ..ActionLink::default()
        })?);

        let mut body = render(Header {
            title: Html::text(&traced.title),
            title_actions: status_pill,
            actions,
            ..Header::default()
        })?;

        let mut passage_body = render(SectionHeading {
            id: "knowledge-citation-passage-heading",
            title: "Cited passage",
            ..SectionHeading::default()
        })?;
        passage_body.push(&render(Markdown::new(&traced.text))?);
        body.push(&render(Card {
            id: "knowledge-citation-passage-card",
            role: "region",
            labelledby: "knowledge-citation-passage-heading",
            body: passage_body,
            ..Card::default()
        })?);

        let facts = Facts {
            id: "knowledge-citation-facts",
            items: vec![
                Fact {
                    title: "Citation key",
                    id: "knowledge-citation-key",
                    value: Html::text(&traced.citation.key()),
                },
                Fact {
                    title: "Revision",
                    id: "knowledge-citation-revision",
                    value: Html::text(&format!("#{}", traced.citation.revision_number)),
                },
                Fact {
                    title: "Audience",
                    id: "knowledge-citation-audience",
                    value: Html::text(audience_label(&traced.audience)),
                },
                Fact {
                    title: "Language",
                    id: "knowledge-citation-language",
                    value: Html::text(&traced.language),
                },
                Fact {
                    title: "Verified",
                    id: "knowledge-citation-verified",
                    value: clock
                        .instant_html("knowledge-citation-verified-at", &traced.verified_at)?,
                },
            ],
        };
        let mut details_body = render(SectionHeading {
            id: "knowledge-citation-details-heading",
            title: "Details",
            ..SectionHeading::default()
        })?;
        details_body.push(&render(facts)?);
        body.push(&render(Card {
            id: "knowledge-citation-details-card",
            role: "region",
            labelledby: "knowledge-citation-details-heading",
            body: details_body,
            ..Card::default()
        })?);

        let region = render(Region {
            id: "knowledge-citation-region",
            target: false,
            body,
        })?;
        let html = render(bilibi_ui::Page {
            id: "knowledge-citation-page",
            variant: PageVariant::Detail,
            body: region,
            ..bilibi_ui::Page::default()
        })?
        .to_string();
        Ok(LiveBody {
            html,
            rows: 1,
            query: citation.query(),
            ..LiveBody::default()
        })
    }
}

impl LiveState<Scope, Error> for CitationPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Params(query) = request.input {
                let citation = Citation {
                    slug: citation_slug(query),
                    ..self.citation.clone()
                };
                let body = self.view(request.db, request.scope, &citation).await?;
                self.citation = citation;
                Ok(body)
            } else {
                self.view(request.db, request.scope, &self.citation).await
            }
        })
    }
}
