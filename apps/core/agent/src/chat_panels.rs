//! The chat page's prompt, open review cards and Show links.
//!
//! Review cards use the same App frame as `/ai/reviews/{id}`. That route is
//! not a tile, so the card stays on the chat page instead of navigating it.
use crate::{
    ai_status::connect_block,
    setup_prompt,
    web::{BrowserReviewPage, Pages},
};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_system::Instance;
use bilibi_tenancy::Scope;
use bilibi_ui::{page::LiveBody, AppFrame, Fold, Html};
use serde_json::Value;

pub(crate) async fn aside(
    pages: &Pages,
    db: &mut Db,
    scope: &Scope,
    presence: Html,
    show_prompt: bool,
) -> Result<Html> {
    let mut html = presence;
    html.push(&reviews(pages, db, scope).await?);
    html.push(&offers(scope));
    if show_prompt {
        html.push(&prompt(pages, db, scope, true).await?);
    }
    Ok(html)
}

/// Answers one review card on the chat page. The returned events go to that
/// card; the caller renders the chat page itself.
pub(crate) async fn review_bridge(
    pages: &Pages,
    db: &mut Db,
    scope: &Scope,
    payload: &Value,
) -> Result<LiveBody> {
    let frame = payload.get("frame").and_then(Value::as_str).unwrap_or("");
    let Some(review) = frame.strip_prefix("review-card-") else {
        return Err(Error::Invalid);
    };
    let review_id = review.len() == 32
        && review
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !review_id {
        return Err(Error::Invalid);
    }
    let page = BrowserReviewPage::for_frame(pages.clone(), review.to_owned(), frame.to_owned());
    page.answer(db, scope, payload).await
}

async fn reviews(pages: &Pages, db: &mut Db, scope: &Scope) -> Result<Html> {
    let open = pages
        .reviews
        .open_for(db, scope)
        .await
        .map_err(|error| match error {
            bilibi_agent_api::Error::Backend(error) => error,
            _ => Error::Internal,
        })?;
    let mut html = Html::EMPTY;
    for (id, _title) in open {
        let frame = format!("review-card-{id}");
        let src = bilibi_ui::Assets::url("/assets/review-entries-v1.html");
        html.push(
            &Html::render(&AppFrame {
                id: &frame,
                src,
                title: "Review entries",
            })
            .map_err(|_| Error::Internal)?,
        );
    }
    Ok(html)
}

fn offers(scope: &Scope) -> Html {
    let mut html = Html::EMPTY;
    for offer in bilibi_tiling::offers(scope.tenant(), scope.user()) {
        let id = format!("ai-chat-show-{}", offer.id);
        let link = Html::render(&ShowLink {
            id: &id,
            path: &offer.path,
        })
        .unwrap_or(Html::EMPTY);
        html.push(&link);
    }
    html
}

async fn prompt(pages: &Pages, db: &Db, scope: &Scope, open: bool) -> Result<Html> {
    if scope.impersonator().is_some() || scope.agent().is_some() {
        return Ok(Html::EMPTY);
    }
    let client = db.get().await?;
    let instance = Instance::resolve(&pages.settings, &**client).await?;
    let text = setup_prompt::prompt(&instance);
    let address = setup_prompt::address(&instance);
    let mut block = connect_block(
        "ai-chat",
        &text,
        &address,
        crate::offers_plugin(scope, &instance.origin),
    )?;
    if open {
        block.push(&Html::render(&ManageBotsNote).map_err(|_| Error::Internal)?);
    }
    Html::render(&Fold {
        id: "ai-chat-prompt",
        title: "Connect your AI",
        summary: "",
        open,
        body: block,
    })
    .map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(
    source = r#"<p class="text-xs text-ink-muted">Already connected? <a id="chat-list-no-apps-link" href="/settings/ai-connections" data-workspace-show="/settings/ai-connections" class="{{ bilibi_ui::DEMOTED_ACTION_CLASS }}">Open AI Connect</a> to activate it.</p>"#,
    ext = "html"
)]
struct ManageBotsNote;

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}<span class="mr-2 inline-flex" data-workspace-show="{{ path }}">{% call ui::button(id=id, href=path) %}Show{% endcall %}</span>"#,
    ext = "html"
)]
struct ShowLink<'a> {
    id: &'a str,
    path: &'a str,
}
