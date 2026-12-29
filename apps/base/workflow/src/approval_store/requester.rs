//! Only the owner knows when money moved. A successful vote is never payment.
use crate::Engine;
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_notifications::Notice;
use bilibi_tenancy::Scope;

impl Engine {
    /// Call once in the owner's authorised transition to paid, including for a
    /// directly recorded request. Take the recipient and local link from that
    /// locked record. The minimal label may reach the person's other channels.
    pub async fn notify_requester_paid_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        requester: i64,
        label: &str,
        url: &str,
    ) -> Result<()> {
        self.writer_or_principal(tx.context(), scope, requester)?;
        self.tell_requester(tx, scope, requester, "Paid", label, url)
            .await
    }

    pub(super) async fn tell_requester(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        requester: i64,
        outcome: &str,
        label: &str,
        url: &str,
    ) -> Result<()> {
        let notices = self.approval.notices.as_ref().ok_or(Error::Internal)?;
        let recipients = notices.eligible(tx, &[requester]).await?;
        if recipients.is_empty() {
            return Ok(());
        }
        // A full-length owner label must never prevent a decision from saving.
        let title: String = format!("{outcome} · {label}").chars().take(255).collect();
        notices
            .notify(tx, scope, &recipients, &Notice::new(title).url(url))
            .await
    }
}
