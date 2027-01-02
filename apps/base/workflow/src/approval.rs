//! Shared approval cases are the owner-proven human gate.
//! Business meaning remains in the bound owner; Base never queries its tables.
use crate::{ApprovalFact, ApprovalFactKind, OwnerFuture, Subject};
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Transaction;

/// Static action keys belong to the contributing owner, as do the operation
/// contracts emitted beside the case. No universal approval capability exists.
#[derive(Clone, Copy, Debug)]
pub struct ApprovalDecisionAction {
    pub label: &'static str,
    pub key: &'static str,
    pub capability: &'static str,
    pub contract: &'static str,
}
#[derive(Clone, Copy, Debug)]
pub struct ApprovalCase {
    pub key: &'static str,
    pub label: &'static str,
    pub subject: &'static str,
    pub process: &'static str,
    pub decisions: &'static [ApprovalDecisionAction],
    /// Pure owner defaults; validated at boot and installed only explicitly.
    pub default_policy: fn(&ApprovalCase) -> crate::ApprovalPolicy,
    pub recall_capability: &'static str,
    pub delegation_capability: &'static str,
    pub policy_capability: &'static str,
    pub review_capability: &'static str,
    pub policy_contract: &'static str,
    pub recall_contract: &'static str,
    pub delegation_contract: &'static str,
    pub revoke_contract: &'static str,
    pub review_contract: &'static str,
    pub facts: &'static [(&'static str, ApprovalFactKind)],
    pub relationships: &'static [&'static str],
    pub required_capabilities: &'static [&'static str],
    pub distinct_stages: bool,
    pub approval_reason: bool,
    pub reason_characters: usize,
    pub reason_bytes: usize,
    pub allow_preparer: bool,
    pub delegation: bool,
    pub forbid_impersonation: bool,
    pub step_up: Option<&'static str>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalIdentities {
    pub accounts: BTreeSet<i64>,
    pub people: BTreeSet<i64>,
}
impl ApprovalIdentities {
    pub fn overlaps(&self, other: &Self) -> bool {
        !self.accounts.is_disjoint(&other.accounts) || !self.people.is_disjoint(&other.people)
    }
    pub(crate) fn extend(&mut self, other: &Self) {
        self.accounts.extend(&other.accounts);
        self.people.extend(&other.people);
    }
    pub(crate) fn valid(&self) -> bool {
        self.accounts.iter().chain(&self.people).all(|id| *id > 0)
    }
}
/// Supplied only by the locked owner, never from a decision payload. Complete
/// preparer sets are stored as participant rows rather than bounded JSON input.
#[derive(Clone, Debug)]
pub struct ApprovalSubject {
    pub company: i64,
    pub revision: String,
    pub facts: BTreeMap<String, ApprovalFact>,
    pub preparers: ApprovalIdentities,
    pub beneficiaries: ApprovalIdentities,
    pub label: String,
    pub url: String,
    /// Only owner-authorized, field-masked values for the decision summary.
    pub summary: Vec<ApprovalSummary>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalSummary {
    pub label: String,
    pub value: String,
}
/// One block shown after the summary on the approval page: a labelled fact or
/// a small table.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPageSection {
    Fact(ApprovalSummary),
    Table(ApprovalTable),
}
/// A column heading on an approval page table, and whether it holds figures.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalTableColumn {
    /// The heading shown above the column.
    pub label: String,
    /// True for figures such as amounts and counts: right-aligned with tabular
    /// numerals on the desktop table.
    pub figure: bool,
}
impl ApprovalTableColumn {
    /// A text column.
    pub fn text(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            figure: false,
        }
    }
    /// A figure column: amounts, counts and other numbers.
    pub fn figure(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            figure: true,
        }
    }
}
/// A small table on the approval page: labelled columns and one text per
/// cell, for comparing offers, lines or amounts. Return only values the reader
/// may see, as with [`ApprovalSummary`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalTable {
    /// A short caption naming what the table compares.
    pub label: String,
    /// The column headings, left to right.
    pub columns: Vec<ApprovalTableColumn>,
    /// One row per record, with one value for every column.
    pub rows: Vec<Vec<String>>,
}
impl ApprovalTable {
    /// Refuses an empty table or a row that does not match the columns.
    pub fn validate(&self) -> Result<()> {
        if self.columns.is_empty()
            || self.rows.is_empty()
            || self.rows.iter().any(|row| row.len() != self.columns.len())
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug)]
pub enum ApprovalAccess {
    Read,
    Submit,
    Decide,
    Recall,
    Policy,
    Delegate,
    Review,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOutcome {
    Approved,
    Rejected,
    Recalled,
}
impl ApprovalOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Recalled => "recalled",
        }
    }
}
/// What stands between a person and an approval they may decide, from
/// [`ApprovalAdapter::approval_blocked`].
#[derive(Clone, Debug)]
pub struct ApprovalBlock {
    /// One sentence saying what is missing.
    pub reason: String,
    /// What to do about it, as the words of a link, without a full stop.
    pub next: String,
    /// The page to do it on, when this person can open and use it.
    pub href: Option<String>,
}
impl ApprovalBlock {
    /// The refusal of an approving decision.
    pub fn refusal(&self) -> Error {
        Error::Refused(format!("{} {}.", self.reason, self.next))
    }
}
/// Names what an approval deletes for good, as its approval page shows it.
pub type DeletionName = fn(&ApprovalSubject) -> String;
/// What has happened to a permanent deletion since it was approved, each with
/// one short line for its approval page: the state, then where to see more.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeletionProgress {
    Started(String),
    Finished(String),
    Stopped(String),
}
/// Bind one adapter during the owner's service installation. Every call uses
/// the handed connection. `apply_in` calls the owner's existing `_in` methods,
/// opens no transaction, performs no external I/O and captures each change once.
pub trait ApprovalAdapter: Send + Sync {
    /// Opt a case into finishing new work without a published company rule.
    fn optional_approval(&self, _case: &str) -> bool {
        false
    }

    /// Allow the initiating person to recall through a replacement account.
    /// Only opt in when the owner re-proves current ownership on recall.
    fn recall_by_person(&self, _case: &str) -> bool {
        false
    }

    /// A short, masked description for eligible readers only, without the
    /// requester or amount. The minimal subject label stays in emails.
    fn waiting_label(&self, _subject: &ApprovalSubject) -> Option<String> {
        None
    }

    /// What approving does that cannot be taken back, in one short sentence,
    /// said beside Approve.
    fn approval_warning(&self, _subject: &ApprovalSubject) -> Option<String> {
        None
    }

    /// For a case whose approval deletes something nothing can bring back: how
    /// to name what goes. Every approving decision then needs a person to type
    /// "permanently delete <name>" on the approval page, and an AI connection
    /// cannot approve. Rejecting and recalling ask for nothing more. Leave it
    /// out when the deletion can be undone.
    fn permanent_deletion(&self, _case: &str) -> Option<DeletionName> {
        None
    }

    /// Why this person cannot give the approval although they may decide it,
    /// for example because the work it starts could not finish as them. Asked
    /// only for the final vote, the one that approves the request; an earlier
    /// step is never blocked. The approval page then shows it instead of
    /// Approve, and that decision is refused with it before a phrase or 2FA
    /// code is checked. They can still reject. By default nothing stands in
    /// the way.
    fn approval_blocked<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _subject: &'a ApprovalSubject,
    ) -> OwnerFuture<'a, Option<ApprovalBlock>> {
        Box::pin(async { Ok(None) })
    }

    /// Where an approved `permanent_deletion` stands now, read from the owner's
    /// own record. The approval page says it above the record. Called after
    /// `inspect` has allowed the reader.
    fn deletion_progress<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _subject: &'a Subject,
    ) -> OwnerFuture<'a, Option<DeletionProgress>> {
        Box::pin(async { Ok(None) })
    }

    /// Facts shown after the summary on the approval page only: no agent read,
    /// decision preview or stored review carries them. Called after `inspect`
    /// has allowed the reader.
    fn approval_page_facts<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _subject: &'a Subject,
    ) -> OwnerFuture<'a, Vec<ApprovalSummary>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Blocks shown after the summary and [`Self::approval_page_facts`] on the
    /// approval page only: labelled facts and small tables, in order. Agent
    /// reads, decision previews and stored reviews do not carry them. Return
    /// only values this viewer may see. By default there are none.
    fn approval_page_sections<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _subject: &'a Subject,
    ) -> OwnerFuture<'a, Vec<ApprovalPageSection>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// True only if apply_in already sends this requester their decision.
    fn already_notifies_requester(&self, _subject: &ApprovalSubject, _requester: i64) -> bool {
        false
    }

    /// Whether the requester may still read the record. The decision notice
    /// carries its name, so it is not sent when this is false.
    fn may_tell_requester<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _subject: &'a Subject,
        _requester: i64,
    ) -> OwnerFuture<'a, bool> {
        Box::pin(async { Ok(true) })
    }

    /// Only an amount safe to show every routed recipient on To do.
    /// Never infer it from private policy facts or a formatted summary.
    fn todo_amount(&self, _subject: &ApprovalSubject) -> Option<bilibi_notifications::TodoAmount> {
        None
    }
    fn authorize_company<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        company: i64,
        access: ApprovalAccess,
    ) -> OwnerFuture<'a, ()>;
    fn inspect<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        access: ApprovalAccess,
    ) -> OwnerFuture<'a, ApprovalSubject>;
    /// Eligibility of another live account in this company. This is a routing
    /// read, never a replacement for the acting person's owner authorization.
    /// By default no account may cover: a case that declares `delegation`
    /// supplies its own.
    fn cover_candidate<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _company: i64,
        _account: i64,
        _identity: &'a bilibi_tenancy::AccountIdentity,
    ) -> OwnerFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn candidate<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        company: i64,
        account: i64,
        identity: &'a bilibi_tenancy::AccountIdentity,
    ) -> OwnerFuture<'a, bool>;
    /// Safe routing facts for named maintenance only; no business effects.
    fn maintenance<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a bilibi_authz::SystemScope,
        subject: &'a Subject,
    ) -> OwnerFuture<'a, ApprovalSubject>;
    /// Whether `account` holds the relationship `key` to the subject. By
    /// default every key is invalid: a case that declares `relationships`
    /// supplies its own.
    fn relationship<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _subject: &'a Subject,
        _key: &'a str,
        _account: i64,
    ) -> OwnerFuture<'a, bool> {
        Box::pin(async { Err(Error::Invalid) })
    }
    /// Whether this person may record an exception to the owner's business
    /// control. By default no control may be overridden.
    fn authorize_control<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _subject: &'a Subject,
        _kind: &'a str,
        _control_reference: &'a str,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async { Err(Error::Forbidden) })
    }
    /// Recheck hard business/security floors for all saved decision identities
    /// immediately before final application. Ordinary role removal does not
    /// retrospectively erase a valid historical decision.
    fn validate_saved<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        identities: &'a ApprovalIdentities,
    ) -> OwnerFuture<'a, ()>;
    fn apply_in<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        outcome: ApprovalOutcome,
        reason: &'a str,
        input: &'a serde_json::Value,
    ) -> OwnerFuture<'a, ()>;
}
/// Another account of this tenant as its own live scope, for an owner's
/// `candidate` and `cover_candidate` to check as that person. `None` when it
/// cannot sign in now, so it is not eligible.
pub async fn candidate_scope(
    authentication: &bilibi_tenancy::Authentication,
    sql: &Transaction<'_>,
    scope: &Scope,
    account: i64,
) -> Result<Option<Scope>> {
    match authentication
        .authenticate(sql, scope.tenant(), account, String::new())
        .await
    {
        Ok(candidate) => Ok(Some(candidate)),
        Err(Error::Unauthorized | Error::Forbidden | Error::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalVote {
    pub request: i64,
    pub version: i64,
    pub stage: String,
    pub seat: String,
    pub routing_version: i64,
    pub approve: bool,
    pub reason: String,
    pub input: serde_json::Value,
}
pub(crate) struct Unreachable;
pub(crate) const WAIT_STEPS: &[crate::Step] = &[crate::Step::new("approval.wait", "Approval")];
pub(crate) static UNREACHABLE: Unreachable = Unreachable;
impl crate::HumanActionHandler for Unreachable {
    fn handle<'a>(
        &'a self,
        _: &'a Transaction<'_>,
        _: &'a Scope,
        _: &'a Subject,
        _: &'a crate::HumanAction,
        _: &'a crate::ActionRequest,
    ) -> OwnerFuture<'a, crate::HumanOutcome> {
        Box::pin(async { Err(Error::Forbidden) })
    }
}
impl crate::ProcessAdapter for Unreachable {
    fn authorize<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        run: &'a crate::RunFacts,
        operation: crate::Operation,
    ) -> OwnerFuture<'a, ()> {
        Box::pin(async move {
            // No signal, waiver, lease, generic completion or administrator
            // command can manufacture approval proof or terminate the wait.
            if !matches!(
                operation,
                crate::Operation::StartRun
                    | crate::Operation::ReadRun
                    | crate::Operation::ReconcileRun
            ) {
                return Err(Error::Forbidden);
            }
            let request = run
                .input
                .get("approval_request")
                .and_then(serde_json::Value::as_i64)
                .ok_or(Error::Invalid)?;
            if sql.query_opt("SELECT id FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2 AND subject_id=$3 AND subject_type=$4 AND case_key=$5 AND (NOT $6::bool OR (run_id IS NULL AND state='awaiting'))", &[&scope.tenant(), &request, &subject.id, &run.subject_type, &run.definition_key,&matches!(operation,crate::Operation::StartRun)]).await?.is_none() {
                return Err(Error::Forbidden);
            }
            Ok(())
        })
    }
}

pub(crate) fn check_reason(case: &ApprovalCase, reason: &str, required: bool) -> Result<()> {
    if (required && reason.trim().is_empty())
        || reason.contains('\0')
        || reason.chars().count() > case.reason_characters
        || reason.len() > case.reason_bytes
    {
        return Err(Error::Invalid);
    }
    Ok(())
}
pub(crate) fn check_facts(case: &ApprovalCase, subject: &ApprovalSubject) -> Result<()> {
    if subject.company <= 0
        || !crate::approval_policy::label(&subject.revision)
        || !subject.preparers.valid()
        || !subject.beneficiaries.valid()
        || !crate::approval_policy::label(&subject.label)
        || !bilibi_notifications::local_path(&subject.url)
        || subject.summary.len() > 32
        || subject.summary.iter().any(|s| {
            !crate::approval_policy::label(&s.label)
                || s.value.len() > 4096
                || s.value.contains('\0')
        })
        || subject.facts.values().any(|v| !v.valid())
        || subject.facts.len() != case.facts.len()
        || case
            .facts
            .iter()
            .any(|(key, kind)| subject.facts.get(*key).is_none_or(|v| v.kind() != *kind))
    {
        return Err(Error::Invalid);
    }
    Ok(())
}
pub(crate) fn validate_case(case: &ApprovalCase) -> Result<()> {
    if !crate::definitions::key(case.key)
        || case.process != case.key
        || !crate::definitions::key(case.subject)
        || !crate::approval_policy::label(case.label)
        || case.decisions.is_empty()
        || case.decisions.len() > 32
        || case.reason_characters > 4000
        || case.reason_characters == 0
        || case.reason_bytes == 0
    {
        return Err(Error::Invalid);
    }
    let mut keys = BTreeSet::new();
    for action in case.decisions {
        if !crate::definitions::key(action.key)
            || !crate::definitions::key(action.contract)
            || !crate::approval_policy::label(action.label)
            || !keys.insert(action.key)
            || !crate::definitions::key(action.capability)
        {
            return Err(Error::Invalid);
        }
    }
    let mut facts = BTreeSet::new();
    for (key, _) in case.facts {
        if !crate::definitions::key(key) || !facts.insert(*key) {
            return Err(Error::Invalid);
        }
    }
    let mut relationships = BTreeSet::new();
    for key in case.relationships {
        if !crate::definitions::key(key) || !relationships.insert(*key) {
            return Err(Error::Invalid);
        }
    }
    for key in case.required_capabilities {
        if !case.decisions.iter().any(|a| a.capability == *key) {
            return Err(Error::Invalid);
        }
    }
    (case.default_policy)(case).validate(case)?;
    Ok(())
}
