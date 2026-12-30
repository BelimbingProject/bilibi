//! What Authz keeps for one page load (README, "One page load asks once").
//! Each question names everything beside the scope that its answer depends on.
use crate::{account::Account, Decision, Effective, Judged};
use bilibi_database::Result;
use bilibi_tenancy::{AccessQuestion, ProofClient, Scope};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

/// One capability in one company, for the scope's account.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Judgement {
    pub(crate) key: String,
    pub(crate) company: Option<i64>,
}
impl AccessQuestion for Judgement {
    type Answer = Judged;
}
/// The grants of one account of the tenant, with its roles in one company.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Grants {
    pub(crate) user: i64,
    pub(crate) company: Option<i64>,
}
impl AccessQuestion for Grants {
    type Answer = Arc<Account>;
}
/// Everything one account of the tenant holds in one company.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Held {
    pub(crate) user: i64,
    pub(crate) company: Option<i64>,
}
impl AccessQuestion for Held {
    type Answer = Effective;
}
/// Which of `keys` the account holds in which of `companies`.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct HeldIn {
    pub(crate) companies: Vec<i64>,
    pub(crate) keys: Vec<String>,
    pub(crate) limit: Option<i64>,
    pub(crate) with_bound: bool,
}
impl AccessQuestion for HeldIn {
    type Answer = Vec<(i64, String)>;
}
/// The fields withheld from the account, by table.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Withheld;
impl AccessQuestion for Withheld {
    type Answer = BTreeMap<String, HashSet<String>>;
}

/// One row of the decision log.
#[derive(Eq, Hash, PartialEq)]
struct Logged {
    key: String,
    company: Option<i64>,
    allowed: bool,
    reason: &'static str,
    via: Option<String>,
}
/// Logs an account's decision on the caller's connection. Within one page
/// load the same decision about the same company is one row.
pub(crate) async fn log(
    client: &dyn ProofClient,
    scope: &Scope,
    key: &str,
    company: Option<i64>,
    decision: Decision,
    via: Option<String>,
) -> Result<()> {
    let row = Logged {
        key: key.to_owned(),
        company,
        allowed: decision.allowed,
        reason: decision.reason,
        via: via.clone(),
    };
    scope
        .recorded_once(row, async {
            client
                .query_opt(
                    crate::LOG_RETURNING_SQL,
                    &[
                        &scope.tenant(),
                        &scope.user(),
                        &key,
                        &decision.allowed,
                        &decision.reason,
                        &"user",
                        &None::<&str>,
                        &via,
                    ],
                )
                .await?;
            Ok(())
        })
        .await
}
