//! Read-only review receipts shared by AI Chat and the standalone page.
use super::{review_error, BrowserReviewAuthority, Pages};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{status_badge, ActionLink, AppFrame, BadgeKind, Card, Cluster, Html, RecordLink};

impl Pages {
    /// Chat keeps the latest receipt compact, with the full set of links on
    /// the existing review page. Only a still-mounted uncertain card has the
    /// checked preview. Never reconstruct it from the opening draft.
    pub(crate) async fn review_receipt(
        &self,
        db: &mut Db,
        scope: &Scope,
        review: Option<&str>,
        uncertain_frame: Option<&str>,
    ) -> Result<Html> {
        let Some(receipt) = self
            .reviews
            .browser_receipt(db, scope, review)
            .await
            .map_err(review_error)?
        else {
            return Ok(Html::EMPTY);
        };
        let chat = review.is_none();
        let id = &receipt.id;
        let limit = if chat { 3 } else { receipt.saved };
        let uncertain = receipt.status == "uncertain";
        let mut links = Vec::new();
        if let Ok(claims) = self
            .access
            .review_claims(db, scope, receipt.connection, scope.tenant(), scope.user())
            .await
        {
            let authority = BrowserReviewAuthority {
                records: self.records.clone(),
                access: self.access.clone(),
                claims,
                tenant: scope.tenant(),
                user: scope.user(),
                trace: format!("review-{id}"),
                report: None,
                client: None,
            };
            // Access can change independently of the save. A missing or
            // temporarily unavailable link must not hide the confirmed count.
            if let Ok(current) = self
                .reviews
                .browser_receipt_links(db, scope, id, &self.plans, &authority, limit)
                .await
            {
                if uncertain && uncertain_frame == Some(id.as_str()) {
                    return Html::render(&AppFrame {
                        id: &format!("review-card-{id}"),
                        src: bilibi_ui::Assets::url("/assets/review-entries-v1.html"),
                        title: "Review entries",
                    })
                    .map_err(|_| Error::Internal);
                }
                links = current;
            }
        }
        let mut parts = Vec::new();
        if receipt.saved != 0 {
            let count = if receipt.saved == 1 {
                "1 entry saved".into()
            } else {
                format!("{} entries saved", receipt.saved)
            };
            parts.push(status_badge(BadgeKind::Success, &count));
        }
        for (step, label, path) in links {
            let text = if receipt.saved == 1 {
                label
            } else {
                format!("{}. {label}", step + 1)
            };
            parts.push(
                Html::render(&RecordLink {
                    workspace: false,
                    kind: "",
                    record_id: "",
                    href: &path,
                    class: "text-link hover:underline wrap-anywhere",
                    body: Html::text(&text),
                })
                .map_err(|_| Error::Internal)?,
            );
        }
        if receipt.saved > limit {
            parts.push(
                Html::render(&ActionLink {
                    id: "review-receipt-all",
                    href: &format!("/ai/reviews/{id}"),
                    icon: "",
                    method: "",
                    title: "View full receipt",
                    body: Html::text("View full receipt"),
                })
                .map_err(|_| Error::Internal)?,
            );
        }
        if uncertain {
            parts.push(status_badge(BadgeKind::Warning, "Save not confirmed"));
            parts.push(Html::text("Check the records before trying again."));
        } else if receipt.status == "cancelled" {
            parts.push(Html::text("Review cancelled"));
        }
        Html::render(&Card {
            id: "agent-review-receipt",
            title: if chat { "Latest review" } else { "" },
            body: Html::render(&Cluster { parts }).map_err(|_| Error::Internal)?,
            ..Default::default()
        })
        .map_err(|_| Error::Internal)
    }
}
