//! What Company keeps for one page load (Base Authz README, "One page load
//! asks once"): which companies the scope may work in.
use crate::operating::OperatingStanding;
use bilibi_tenancy::{AccessQuestion, NamedOrganisation};

/// The primary company's group.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Hierarchy;
impl AccessQuestion for Hierarchy {
    type Answer = Vec<i64>;
}
/// The companies the tenant trades with.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Trading;
impl AccessQuestion for Trading {
    type Answer = Vec<i64>;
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
