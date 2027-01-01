//! What Company keeps for one page load (Base Authz README, "One page load
//! asks once"): which companies the scope may work in.
use crate::operating::OperatingStanding;
use bilibi_tenancy::{AccessQuestion, NamedOrganisation};

/// The primary hierarchy and companies with explicit staff desks.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Workplaces;
impl AccessQuestion for Workplaces {
    type Answer = Vec<i64>;
}
/// Hierarchy and the supplied staffed companies, used in two access proofs.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct OwnIds {
    pub(crate) staffed: Vec<i64>,
}
impl AccessQuestion for OwnIds {
    type Answer = Vec<i64>;
}
/// The tenant's own companies ([`crate::setup::tenant_own`]).
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Own;
impl AccessQuestion for Own {
    type Answer = Vec<i64>;
}
/// The companies the tenant trades with.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Trading;
impl AccessQuestion for Trading {
    type Answer = Vec<i64>;
}
/// Which of them are customers and which are vendors.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Partners;
impl AccessQuestion for Partners {
    type Answer = crate::operating::PartnerLinks;
}
/// Every company the tenant operates.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Operated;
impl AccessQuestion for Operated {
    type Answer = Vec<NamedOrganisation>;
}
/// Whether the tenant operates one company.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Standing {
    pub(crate) company: i64,
}
impl AccessQuestion for Standing {
    type Answer = OperatingStanding;
}
/// Whether one company is live in the tenant.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Live {
    pub(crate) company: i64,
}
impl AccessQuestion for Live {
    type Answer = bool;
}
/// Whether the scope holds an explicit all-desks grant.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct AllDesks;
impl AccessQuestion for AllDesks {
    type Answer = bool;
}
/// The scope's explicit desk company IDs.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Desks;
impl AccessQuestion for Desks {
    type Answer = Vec<bilibi_party_ids::OrganisationId>;
}
/// Whether the scope holds desk access (explicit desk or all-desks) to one company.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Desk {
    pub(crate) company: i64,
}
impl AccessQuestion for Desk {
    type Answer = bool;
}
