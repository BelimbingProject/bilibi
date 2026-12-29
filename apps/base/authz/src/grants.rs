//! Authenticated grant writes.
#[path = "group_roles.rs"]
mod group_roles;
#[path = "identity_roles.rs"]
mod identity_roles;
#[path = "portal_roles.rs"]
mod portal_roles;
#[path = "reconciliation.rs"]
mod reconciliation;
#[path = "role_edits.rs"]
mod role_edits;
use crate::step_up;
use crate::{
    authorize_key,
    roles::{NewRole, RoleErrors, CREATED_EVENT},
    vocabulary::Vocabulary,
    Reach,
};
use bilibi_database::{Change, Db, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{PartyProofs, Scope};
pub use group_roles::{group_roles, Group};
pub use portal_roles::PortalRoleInfo;
pub use role_edits::CapabilityChanges;
use serde_json::json;
use std::sync::Arc;
use tokio_postgres::GenericClient;

/// Changing roles and direct rules, and clearing a direct deny, all need this key.
const ROLE_UPDATE: &str = "admin.authz.role.update";

/// A rule set directly on one account for one key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direct {
    /// The key at this reach: it is the account's reach for the key, capping
    /// its roles and team roles. Narrower than all needs a key that supports
    /// reach.
    Allow(Reach),
    /// The key is refused, whatever else gives it.
    Deny,
}

/// Bounds on one role assignment. Dates are inclusive
/// days where the company works (the tenant's for a tenant-wide one).
/// A missing company is tenant-wide; dates never create company reach.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub company_id: Option<i64>,
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
    #[serde(default)]
    pub purpose: String,
}
impl Assignment {
    pub fn validate(&self) -> Result<()> {
        if self.company_id.is_some_and(|id| id <= 0) || self.purpose.chars().count() > 1000 {
            return Err(Error::Invalid);
        }
        let date = |text: &str| -> Result<jiff::civil::Date> {
            let date: jiff::civil::Date = text
                .parse()
                .map_err(|_| Error::Refused("Enter dates as YYYY-MM-DD.".into()))?;
            if date.year() < 1 || date.year() > 9999 || date.to_string() != text {
                return Err(Error::Refused(
                    "Enter dates from 0001-01-01 to 9999-12-31.".into(),
                ));
            }
            Ok(date)
        };
        let from = self.valid_from.as_deref().map(date).transpose()?;
        let until = self.valid_until.as_deref().map(date).transpose()?;
        if from.zip(until).is_some_and(|(a, b)| a > b) {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

pub enum CreatedRole {
    Created(i64),
    Refused(RoleErrors),
}

/// Serialises one tenant's system-principal grant writes.
async fn lock_system_grants(client: &(impl GenericClient + Sync), tenant: i64) -> Result<()> {
    client
        .execute(
            "SELECT pg_advisory_xact_lock(841318,$1::integer)",
            &[&i32::try_from(tenant).map_err(|_| Error::Invalid)?],
        )
        .await?;
    Ok(())
}
pub struct Grants {
    boundary: Arc<MutationBoundary>,
    vocabulary: Vocabulary,
    authentication: Arc<bilibi_tenancy::Authentication>,
    parties: Arc<PartyProofs>,
    step_up: Arc<bilibi_step_up::StepUp>,
}
impl Grants {
    pub fn new(
        boundary: Arc<MutationBoundary>,
        vocabulary: Vocabulary,
        authentication: Arc<bilibi_tenancy::Authentication>,
        parties: Arc<PartyProofs>,
        step_up: Arc<bilibi_step_up::StepUp>,
    ) -> Self {
        Self {
            boundary,
            vocabulary,
            authentication,
            parties,
            step_up,
        }
    }
    pub fn vocabulary(&self) -> &Vocabulary {
        &self.vocabulary
    }
    /// The live companies that own a role of this tenant, as Tenancy's
    /// organisation directory names them: the `companies` argument of
    /// `roles::list`/`get`, which decides which custom roles are visible.
    /// Only role owners are asked about, so a tenant with many companies
    /// (customers, suppliers) does not load them all for each roles page.
    pub async fn visible_companies(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<i64>> {
        let owners = client
            .query(
                "SELECT DISTINCT company_id FROM roles WHERE tenant_id=$1 AND company_id IS NOT NULL",
                &[&scope.tenant()],
            )
            .await?
            .iter()
            .map(|row| OrganisationId::new(row.get(0)).map_err(|_| Error::Internal))
            .collect::<Result<Vec<_>>>()?;
        Ok(self
            .parties
            .organisations_named(client, scope, &owners)
            .await?
            .into_iter()
            .map(|company| company.id.get())
            .collect())
    }
    /// Company choices for an administrator granting a scoped role, as many
    /// as `search` asks for. Target
    /// validation repeats the directory proof on the saving transaction.
    pub async fn assignable_companies(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        search: bilibi_tenancy::OrganisationSearch<'_>,
    ) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
        authorize_key(client, scope, ROLE_UPDATE).await?;
        self.parties
            .selectable_organisations(client, scope, ROLE_UPDATE, search)
            .await
    }
    /// Live company names for `ids` in the actor's tenant, via `PartyProofs`.
    pub async fn company_names(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        ids: &[i64],
    ) -> Result<std::collections::BTreeMap<i64, String>> {
        let mut parsed = ids
            .iter()
            .copied()
            .filter_map(|id| OrganisationId::new(id).ok())
            .collect::<Vec<_>>();
        parsed.sort_unstable();
        parsed.dedup();
        if parsed.is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        Ok(self
            .parties
            .organisations_named(client, scope, &parsed)
            .await?
            .into_iter()
            .map(|company| (company.id.get(), company.name))
            .collect())
    }
    fn known(&self, key: &str) -> Result<()> {
        if self.vocabulary.capabilities.contains_key(key) {
            Ok(())
        } else {
            Err(Error::Invalid)
        }
    }
    /// These writes administer staff (ADR 16): a portal capability is never
    /// granted to a staff account or a custom role, where it could only sit
    /// inert. Clearing one stays possible.
    fn staff_key(&self, key: &str, deny: bool) -> Result<()> {
        match self.vocabulary.capabilities.get(key) {
            Some(owned)
                if owned.definition.audience != crate::Audience::Portal
                    && (deny || owned.definition.audience != crate::Audience::Owner) =>
            {
                Ok(())
            }
            _ => Err(Error::Invalid),
        }
    }
    /// Assign/remove an authorization role to a live or invited staff
    /// principal of this tenant. Business relationship roles never enter this
    /// table.
    pub async fn assign_role(
        &self,
        db: &mut Db,
        actor: &Scope,
        user: i64,
        role: i64,
        assigned: bool,
    ) -> Result<()> {
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(
                &mut *client,
                actor.mutation_context("authz.principal_role.set"),
            )
            .await?;
        self.assign_role_in(&mut tx, actor, user, role, assigned)
            .await?;
        tx.commit().await
    }
    /// [`Grants::assign_role`] inside the caller's audited transaction (an agent
    /// plan's commit): the same checks, step-up and write, committed by the caller.
    pub async fn assign_role_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        user: i64,
        role: i64,
        assigned: bool,
    ) -> Result<()> {
        self.assign_role_with_in(tx, actor, user, role, assigned, &Assignment::default())
            .await
    }
    /// Validate the exact grant on the caller's read connection, for both page
    /// and agent review. Scoped grants accept only owner-opted-in company keys;
    /// a global administrative key cannot accidentally acquire scoped reach.
    pub async fn validate_assignment(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        user: i64,
        role: i64,
        assigned: bool,
        bounds: &Assignment,
    ) -> Result<()> {
        bounds.validate()?;
        self.verify_actor(client, actor).await?;
        authorize_key(client, actor, ROLE_UPDATE).await?;
        self.verify_role_target(client, actor, user).await?;
        let row = client.query_opt("SELECT grant_all,requires_engagement,COALESCE(is_system AND code='tenant_owner',false) FROM roles WHERE tenant_id=$1 AND id=$2 FOR SHARE", &[&actor.tenant(), &role]).await?.ok_or(Error::Invalid)?;
        let grant_all: bool = row.get(0);
        if assigned
            && row.get::<_, bool>(1)
            && (bounds.company_id.is_none() || bounds.purpose.trim().is_empty())
        {
            return Err(Error::Refused(
                "This role requires a company and a purpose. Dates are optional.".into(),
            ));
        }
        if let Some(company) = bounds.company_id {
            let company = OrganisationId::new(company).map_err(|_| Error::Invalid)?;
            self.parties
                .organisation_target(client, actor, company, ROLE_UPDATE)
                .await?;
            self.parties.organisation(client, actor, company).await?;
            if grant_all {
                return Err(Error::Refused(
                    "A full-access role cannot be limited to one company.".into(),
                ));
            }
        }
        if !assigned {
            self.validate_removal(client, actor, user, role, grant_all, row.get(2), bounds)
                .await?;
        }
        if assigned {
            self.refuse_own_setup_grant(client, actor, user).await?;
            let keys: Vec<(String, Reach)> = client
                .query(
                    "SELECT capability,reach FROM role_capabilities WHERE tenant_id=$1 AND role_id=$2",
                    &[&actor.tenant(), &role],
                )
                .await?
                .iter()
                .map(|r| (r.get(0), Reach::parse(r.get(1)).unwrap_or(Reach::All)))
                .collect();
            // The platform operator running this tenant's setup (ADR 36)
            // gives any of the tenant's roles: deciding who administers the
            // tenant is setup, and the operator holds no grant in this tenant
            // to compare. The role's own rules still apply.
            let actor_grants = match actor.setup_operator() {
                Some(_) => None,
                None => Some(
                    crate::effective_capabilities_in_company(
                        client,
                        actor,
                        actor.user(),
                        bounds.company_id,
                    )
                    .await?,
                ),
            };
            if grant_all && actor_grants.as_ref().is_some_and(|held| !held.grant_all) {
                return Err(Error::Forbidden);
            }
            for (key, reach) in keys {
                self.staff_key(&key, false)?;
                if bounds.company_id.is_some()
                    && !self
                        .vocabulary
                        .capabilities
                        .get(key.as_str())
                        .is_some_and(|c| c.definition.company_scoped)
                {
                    return Err(Error::Refused("This role contains tenant-wide permissions and cannot be limited to one company.".into()));
                }
                if actor_grants
                    .as_ref()
                    .is_some_and(|held| !held.may_give(&key, reach))
                {
                    return Err(Error::Forbidden);
                }
            }
        }
        Ok(())
    }
    /// The operator on a tenant's setup never gives their own membership there
    /// another role or permission: what they may open in the tenant is its owner's decision
    /// (ADR 36). An operator who owns the tenant today already decides that; an
    /// ownership whose dates have passed or not begun does not count.
    async fn refuse_own_setup_grant(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        user: i64,
    ) -> Result<()> {
        let Some(operator) = actor.setup_operator() else {
            return Ok(());
        };
        let own = client
            .query_opt(
                "SELECT 1 FROM users u JOIN users own ON own.identity_id=u.identity_id AND own.tenant_id=$3 AND own.id=$4
                 WHERE u.tenant_id=$1 AND u.id=$2
                   AND NOT EXISTS (SELECT 1 FROM authz_roles_for(u.tenant_id,u.id,NULL) p JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id
                       WHERE r.is_system AND r.code='tenant_owner' AND p.company_id IS NULL AND p.via IS NULL)",
                &[&actor.tenant(), &user, &operator.tenant(), &operator.user()],
            )
            .await?
            .is_some();
        if own {
            return Err(Error::refused(
                "This is your own account in that tenant. Ask its administrator to change what you may do there.",
            ));
        }
        Ok(())
    }
    /// Taking a role away is bounded too: only a full-access actor changes a
    /// full-access account's roles (else a narrow role administrator could
    /// strip every administrator), and the tenant keeps at least one
    /// tenant-wide full-access assignment, so it is never left without
    /// someone who can administer it. A tenant with no full-access account
    /// keeps its last tenant-wide Tenant Owner (`tenant_owner`) the same way.
    /// For Tenant Owner only an assignment held directly counts, never one
    /// through a group.
    async fn validate_removal(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        user: i64,
        role: i64,
        grant_all: bool,
        tenant_owner: bool,
        bounds: &Assignment,
    ) -> Result<()> {
        self.require_full_access_for(client, actor, user).await?;
        if !(grant_all || tenant_owner) || bounds.company_id.is_some() {
            return Ok(());
        }
        // Only a live staff account counts: a deleted, suspended or
        // still-invited holder cannot administer the tenant.
        let another: bool = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM authz_roles_for($1,NULL,NULL) p JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id JOIN users u ON u.tenant_id=p.tenant_id AND u.id=p.user_id AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL WHERE (r.grant_all OR ($4 AND r.is_system AND r.code='tenant_owner' AND p.via IS NULL)) AND p.company_id IS NULL AND NOT (p.user_id=$2 AND p.role_id=$3))",
                &[&actor.tenant(), &user, &role, &tenant_owner],
            )
            .await?
            .get(0);
        if !another {
            return Err(Error::Refused(if grant_all {
                "This is the last full-access role assignment in this tenant. Give another administrator full access first."
            } else {
                "This is the last Tenant Owner in this workspace. Give another person Tenant Owner first."
            }.into()));
        }
        Ok(())
    }
    /// Refuses (`Forbidden`) when `user` holds full access and the actor
    /// does not: a narrower administrator cannot take access away from a
    /// full-access account, by removing its roles or by a direct deny (which
    /// beats `grant_all`).
    async fn require_full_access_for(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        user: i64,
    ) -> Result<()> {
        if actor.setup_operator().is_some()
            || !crate::effective_capabilities_in_company(client, actor, user, None)
                .await?
                .grant_all
        {
            return Ok(());
        }
        if crate::effective_capabilities_in_company(client, actor, actor.user(), None)
            .await?
            .grant_all
        {
            return Ok(());
        }
        Err(Error::Forbidden)
    }
    /// Set or remove one company/date-qualified assignment in the same audited
    /// transaction as an agent plan. Revalidates after preview, with role locks.
    pub async fn assign_role_with_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        user: i64,
        role: i64,
        assigned: bool,
        bounds: &Assignment,
    ) -> Result<()> {
        if !assigned {
            // Two removals at once must not each see the other's
            // full-access assignment as the one that remains.
            lock_tenant_grants(tx, actor.tenant()).await?;
        }
        self.validate_assignment(tx.sql(), actor, user, role, assigned, bounds)
            .await?;
        let role_row = tx
            .sql()
            .query_one(
                "SELECT grant_all,name FROM roles WHERE tenant_id=$1 AND id=$2",
                &[&actor.tenant(), &role],
            )
            .await?;
        let (grant_all, role_name): (bool, String) = (role_row.get(0), role_row.get(1));
        let target = format!(
            "user:{user} role:{role} assigned:{assigned} bounds:{}",
            serde_json::to_string(bounds).map_err(|_| Error::Invalid)?
        );
        self.step_up
            .require(actor, step_up::PRINCIPAL_ROLE, &target)
            .await?;
        if assigned && grant_all {
            self.step_up
                .require(actor, step_up::GRANT_ALL_ROLE, &target)
                .await?;
        }
        let tenant = actor.tenant();
        let bounds = bounds.clone();
        tx.mutate(|sql| Box::pin(async move {
            let prev = sql.query_opt("SELECT company_id,valid_from::text,valid_until::text,purpose FROM principal_roles WHERE tenant_id=$1 AND user_id=$2 AND role_id=$3 AND company_id IS NOT DISTINCT FROM $4 FOR UPDATE", &[&tenant,&user,&role,&bounds.company_id]).await?;
            let old = match prev {
                Some(r) => json!({"user_id":user,"role_name":role_name,"assigned":true,"company_id":r.get::<_,Option<i64>>(0),"valid_from":r.get::<_,Option<String>>(1),"valid_until":r.get::<_,Option<String>>(2),"purpose":r.get::<_,String>(3)}),
                None => json!({"user_id":user,"role_name":role_name,"assigned":false,"company_id":null,"valid_from":null,"valid_until":null,"purpose":""}),
            };
            if assigned {
                sql.execute("INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id,valid_from,valid_until,purpose) VALUES($1,$2,$3,$4,$5::text::date,$6::text::date,$7) ON CONFLICT ON CONSTRAINT principal_roles_scope DO UPDATE SET valid_from=EXCLUDED.valid_from,valid_until=EXCLUDED.valid_until,purpose=EXCLUDED.purpose", &[&tenant,&user,&role,&bounds.company_id,&bounds.valid_from,&bounds.valid_until,&bounds.purpose]).await?;
            } else {
                sql.execute("DELETE FROM principal_roles WHERE tenant_id=$1 AND user_id=$2 AND role_id=$3 AND company_id IS NOT DISTINCT FROM $4", &[&tenant,&user,&role,&bounds.company_id]).await?;
            }
            let new = if assigned {
                json!({"user_id":user,"role_name":role_name,"assigned":true,"company_id":bounds.company_id,"valid_from":bounds.valid_from,"valid_until":bounds.valid_until,"purpose":bounds.purpose})
            } else {
                json!({"user_id":user,"role_name":role_name,"assigned":false,"company_id":null,"valid_from":null,"valid_until":null,"purpose":""})
            };
            Ok(((),vec![Change { kind:"authz.principal_role".into(),id:role,old,new }]))
        })).await
    }
    /// Direct deny always overrides direct allow, role grants and grant_all.
    /// A direct allow reaches as far as it says, capping the account's roles
    /// and team roles for the key (#683). None removes an override; grants
    /// become effective at the next decision.
    pub async fn set_direct(
        &self,
        db: &mut Db,
        actor: &Scope,
        user: i64,
        key: &str,
        rule: Option<Direct>,
    ) -> Result<()> {
        self.known(key)?;
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(
                &mut *client,
                actor.mutation_context("authz.principal_capability.set"),
            )
            .await?;
        self.set_direct_in(&mut tx, actor, user, key, rule).await?;
        tx.commit().await
    }
    /// [`Grants::set_direct`] inside the caller's audited transaction (an agent
    /// plan's commit): the same checks, step-up and write, committed by the caller.
    /// The actor must hold the key at least as far as the allow reaches.
    pub async fn set_direct_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        user: i64,
        key: &str,
        rule: Option<Direct>,
    ) -> Result<()> {
        self.known(key)?;
        // Keep the rule read by validate_direct stable through the write.
        lock_tenant_grants(tx, actor.tenant()).await?;
        self.verify_actor(tx.sql(), actor).await?;
        authorize_key(tx.sql(), actor, ROLE_UPDATE).await?;
        self.verify_user(tx.sql(), actor, user).await?;
        if rule == Some(Direct::Deny) {
            self.require_full_access_for(tx.sql(), actor, user).await?;
        }
        self.step_up
            .require(
                actor,
                step_up::PRINCIPAL_CAPABILITY,
                &format!("user:{user} capability:{key} {rule:?}"),
            )
            .await?;
        self.validate_direct(tx.sql(), actor, user, key, rule)
            .await?;
        let tenant = actor.tenant();
        let key = key.to_owned();
        let allowed = rule.map(|rule| rule != Direct::Deny);
        let reach = match rule {
            Some(Direct::Allow(reach)) => Some(reach.code()),
            _ => None,
        };
        tx.mutate(|sql|Box::pin(async move {
            let old=sql.query_opt("SELECT is_allowed,reach FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",&[&tenant,&user,&key]).await?.map(|row|(row.get::<_,bool>(0),row.get::<_,String>(1)));
            let old_reach=old.as_ref().filter(|(allowed,_)|*allowed).map(|(_,reach)|reach.clone());
            match allowed {
                Some(value)=>{sql.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES($1,$2,$3,$4,$5) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=EXCLUDED.is_allowed,reach=EXCLUDED.reach",&[&tenant,&user,&key,&value,&reach.unwrap_or("all")]).await?;},
                None=>{sql.execute("DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",&[&tenant,&user,&key]).await?;},
            }
            Ok(((),vec![Change{kind:"authz.principal_capability".into(),id:user,old:json!({"capability":key,"allowed":old.map(|(allowed,_)|allowed),"reach":old_reach}),new:json!({"capability":key,"allowed":allowed,"reach":reach})}]))
        })).await?;
        Ok(())
    }
    /// Review and commit both limit an allow to the actor's own reach (#683).
    /// Clearing a rule requires the resulting reach, even on the actor's own
    /// account. For keys without record reach, lifting a deny requires the key.
    /// A deny of the key that sets and clears these rules must leave another
    /// account holding it (`keep_a_rule_administrator`).
    pub async fn validate_direct(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        user: i64,
        key: &str,
        rule: Option<Direct>,
    ) -> Result<()> {
        if let Some(rule) = rule {
            self.staff_key(key, rule == Direct::Deny)?;
        }
        if rule != Some(Direct::Deny) {
            self.refuse_own_setup_grant(client, actor, user).await?;
        }
        let needed = match rule {
            Some(Direct::Deny) => {
                if key == ROLE_UPDATE {
                    self.keep_a_rule_administrator(client, actor, user).await?;
                }
                return Ok(());
            }
            Some(Direct::Allow(reach)) => {
                self.reach_supported(key, reach)?;
                reach
            }
            None if self.has_record_reach(key) => {
                match crate::effective::reach_without_direct(client, actor, user, key).await? {
                    Some(after) => after,
                    None => return Ok(()),
                }
            }
            None => {
                let denied = client.query_opt(
                    "SELECT 1 FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3 AND NOT is_allowed",
                    &[&actor.tenant(), &user, &key],
                ).await?;
                if denied.is_none() {
                    return Ok(());
                }
                Reach::All
            }
        };
        if crate::effective_grants_in_company(client, actor, None)
            .await?
            .reaches(key, needed)
        {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
    /// A direct deny beats every role, and clearing one needs
    /// `ROLE_UPDATE`. So a deny of that key is refused when no other
    /// live staff account of the tenant would still hold it: nobody inside the
    /// tenant could clear the deny afterwards. The same reason keeps the last
    /// full-access assignment (`validate_removal`).
    async fn keep_a_rule_administrator(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        user: i64,
    ) -> Result<()> {
        let another: bool = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM (SELECT user_id FROM principal_capabilities WHERE tenant_id=$1 AND capability=$2 AND is_allowed UNION SELECT p.user_id FROM authz_roles_for($1,NULL,NULL) p JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id WHERE p.tenant_id=$1 AND r.grant_all AND p.company_id IS NULL UNION SELECT p.user_id FROM authz_roles_for($1,NULL,NULL) p JOIN role_capabilities r ON r.tenant_id=p.tenant_id AND r.role_id=p.role_id WHERE p.tenant_id=$1 AND r.capability=$2 AND p.company_id IS NULL) h JOIN users u ON u.tenant_id=$1 AND u.id=h.user_id AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL WHERE h.user_id<>$3 AND NOT EXISTS (SELECT 1 FROM principal_capabilities d WHERE d.tenant_id=$1 AND d.user_id=h.user_id AND d.capability=$2 AND NOT d.is_allowed))",
                &[&actor.tenant(), &ROLE_UPDATE, &user],
            )
            .await?
            .get(0);
        if another {
            Ok(())
        } else {
            Err(Error::refused(
                "This is the last account that can change roles and permissions in this tenant. Give another person that permission first.",
            ))
        }
    }
    /// Give `key` on a custom role with `grant` reach, change how far it
    /// reaches, or take it away (`None`). Reach narrower than all needs a key
    /// whose owner supports it (`CapabilityDefinition::with_reach`).
    pub async fn set_role_capability(
        &self,
        db: &mut Db,
        actor: &Scope,
        role: i64,
        key: &str,
        grant: Option<Reach>,
    ) -> Result<()> {
        self.known(key)?;
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(
                &mut *client,
                actor.mutation_context("authz.role_capability.set"),
            )
            .await?;
        self.set_role_capability_in(&mut tx, actor, role, key, grant)
            .await?;
        tx.commit().await
    }
    fn has_record_reach(&self, key: &str) -> bool {
        self.vocabulary
            .capabilities
            .get(key)
            .is_some_and(|c| c.definition.reach)
    }
    /// Only keys with record reach accept a narrower grant than `all`.
    pub fn reach_supported(&self, key: &str, reach: Reach) -> Result<()> {
        if reach == Reach::All || self.has_record_reach(key) {
            Ok(())
        } else {
            Err(Error::Refused(format!(
                "{key} always reaches all records; it cannot be limited to {}.",
                reach.label().to_lowercase()
            )))
        }
    }
    /// [`Grants::set_role_capability`] inside the caller's audited transaction (an agent
    /// plan's commit): the same checks, step-up and write, committed by the caller.
    /// The actor must hold the key at least as far as the reach given.
    pub async fn set_role_capability_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        role: i64,
        key: &str,
        grant: Option<Reach>,
    ) -> Result<()> {
        self.known(key)?;
        if let Some(reach) = grant {
            self.staff_key(key, false)?;
            self.reach_supported(key, reach)?;
        }
        self.verify_actor(tx.sql(), actor).await?;
        authorize_key(tx.sql(), actor, ROLE_UPDATE).await?;
        tx.sql()
            .query_opt(
                "SELECT id FROM roles WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
                &[&actor.tenant(), &role],
            )
            .await?
            .ok_or(Error::Invalid)?;
        if grant.is_some() && !self.vocabulary.capabilities.get(key).is_some_and(|c|c.definition.company_scoped)
            && tx.sql().query_opt("SELECT role_id FROM principal_roles WHERE tenant_id=$1 AND role_id=$2 AND company_id IS NOT NULL LIMIT 1", &[&actor.tenant(),&role]).await?.is_some() { return Err(Error::Invalid); }
        if let Some(reach) = grant {
            if !crate::effective_capabilities_in_company(tx.sql(), actor, actor.user(), None)
                .await?
                .reaches(key, reach)
            {
                return Err(Error::Forbidden);
            }
        }
        self.step_up
            .require(
                actor,
                step_up::ROLE_CAPABILITY,
                &format!(
                    "role:{role} capability:{key} {}",
                    grant.map_or("remove", Reach::code)
                ),
            )
            .await?;
        let tenant = actor.tenant();
        let key = key.to_owned();
        let reach = grant.map(Reach::code);
        tx.mutate(|sql|Box::pin(async move {
            let row=sql.query_opt("SELECT is_system,name FROM roles WHERE tenant_id=$1 AND id=$2 FOR UPDATE",&[&tenant,&role]).await?.ok_or(Error::Invalid)?;
            if row.get::<_,bool>(0) {return Err(Error::Forbidden);}
            let role_name:String=row.get(1);
            let old:Option<String>=sql.query_opt("SELECT reach FROM role_capabilities WHERE tenant_id=$1 AND role_id=$2 AND capability=$3",&[&tenant,&role,&key]).await?.map(|row|row.get(0));
            match reach {
                Some(reach)=>{sql.execute("INSERT INTO role_capabilities(tenant_id,role_id,capability,reach) VALUES($1,$2,$3,$4) ON CONFLICT(tenant_id,role_id,capability) DO UPDATE SET reach=EXCLUDED.reach",&[&tenant,&role,&key,&reach]).await?;},
                None=>{sql.execute("DELETE FROM role_capabilities WHERE tenant_id=$1 AND role_id=$2 AND capability=$3",&[&tenant,&role,&key]).await?;},
            }
            Ok(((),vec![Change{kind:"authz.role_capability".into(),id:role,old:json!({"role_name":role_name,"capability":key,"granted":old.is_some(),"reach":old}),new:json!({"role_name":role_name,"capability":key,"granted":reach.is_some(),"reach":reach})}]))
        })).await?;
        Ok(())
    }
    async fn verify_role_capability_reach(
        client: &impl GenericClient,
        actor: &Scope,
        key: &str,
        reach: Reach,
    ) -> Result<()> {
        if !crate::effective_capabilities_in_company(client, actor, actor.user(), None)
            .await?
            .reaches(key, reach)
        {
            return Err(Error::Forbidden);
        }
        if let Some(operator) = actor.impersonator() {
            if !crate::effective_capabilities_in_company(client, actor, operator.user(), None)
                .await?
                .reaches(key, reach)
            {
                return Err(Error::Forbidden);
            }
        }
        Ok(())
    }

    /// Create a custom role (never system, never grant-all) owned by a
    /// company of the actor's tenant. It starts with
    /// no capabilities. A name or code already used in the tenant, and a
    /// company that is missing, cross-tenant or archived, come back as field
    /// errors rather than a failed write: the company is reproved through
    /// Tenancy on the write's own transaction, never trusted from the form.
    pub async fn create_role(
        &self,
        db: &mut Db,
        actor: &Scope,
        role: &NewRole,
    ) -> Result<CreatedRole> {
        self.create_role_with_capabilities(db, actor, role, &[])
            .await
    }

    /// Create a role and its capabilities together, with the ordinary grant checks.
    pub async fn create_role_with_capabilities(
        &self,
        db: &mut Db,
        actor: &Scope,
        role: &NewRole,
        capabilities: &[String],
    ) -> Result<CreatedRole> {
        let errors = crate::roles::validate(role);
        if !errors.is_empty() {
            return Ok(CreatedRole::Refused(errors));
        }
        let capabilities = capabilities
            .iter()
            .map(|key| (key.clone(), Reach::All))
            .collect::<Vec<_>>();
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(&mut *client, actor.mutation_context(CREATED_EVENT))
            .await?;
        let created = self
            .create_role_in(&mut tx, actor, role, &capabilities)
            .await?;
        if let CreatedRole::Created(_) = created {
            tx.commit().await?;
        }
        Ok(created)
    }

    /// Whether [`Grants::create_role_in`] would create `role` with
    /// `capabilities`, read without writing: the same field errors, company
    /// proof and escalation guard, for an agent's review.
    pub async fn check_role_create(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        role: &NewRole,
        capabilities: &[(String, Reach)],
    ) -> Result<RoleErrors> {
        let errors = crate::roles::validate(role);
        if !errors.is_empty() {
            return Ok(errors);
        }
        let company = role
            .company_id
            .and_then(|id| OrganisationId::new(id).ok())
            .ok_or(Error::Invalid)?;
        self.validate_role_create(client, actor, company, role, capabilities)
            .await
    }

    /// [`Grants::create_role_with_capabilities`] inside the caller's audited
    /// transaction (an agent plan's commit), with each capability at its own
    /// reach (a copied role keeps its source's reach). The same field errors,
    /// company proof, escalation guard and step-up; a refusal writes nothing,
    /// and the caller commits.
    pub async fn create_role_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        role: &NewRole,
        capabilities: &[(String, Reach)],
    ) -> Result<CreatedRole> {
        let errors = crate::roles::validate(role);
        if !errors.is_empty() {
            return Ok(CreatedRole::Refused(errors));
        }
        let company = role
            .company_id
            .and_then(|id| OrganisationId::new(id).ok())
            .ok_or(Error::Invalid)?;
        let tenant = actor.tenant();
        // Serialize creates in the tenant so the uniqueness answer holds until
        // the insert; a refused create writes nothing and is rolled back.
        tx.sql()
            .execute(
                "SELECT pg_advisory_xact_lock(841318,$1::integer)",
                &[&i32::try_from(tenant).map_err(|_| Error::Invalid)?],
            )
            .await?;
        let errors = self
            .validate_role_create(tx.sql(), actor, company, role, capabilities)
            .await?;
        if !errors.is_empty() {
            return Ok(CreatedRole::Refused(errors));
        }
        if !capabilities.is_empty() {
            self.step_up
                .require(
                    actor,
                    step_up::ROLE_CAPABILITY,
                    &format!("create role:{}", role.code),
                )
                .await?;
        }
        let role_name = role.name.clone();
        let role = role.clone();
        let owner = company.get();
        let id = tx.mutate(|sql|Box::pin(async move {
            let id:i64=sql.query_one("INSERT INTO roles(tenant_id,company_id,name,code,description,is_system,grant_all) VALUES($1,$2,$3,$4,$5,false,false) RETURNING id",&[&tenant,&owner,&role.name,&role.code,&role.description]).await?.get(0);
            Ok((id,vec![Change{kind:"authz.role".into(),id,old:json!({}),new:json!({"company_id":owner,"name":role.name,"code":role.code,"description":role.description,"is_system":false,"grant_all":false})}]))
        })).await?;
        let capabilities = capabilities
            .iter()
            .map(|(key, reach)| (key.clone(), reach.code()))
            .collect::<std::collections::BTreeMap<_, _>>();
        for (key, reach) in capabilities {
            let role_name = role_name.clone();
            tx.mutate(|sql| Box::pin(async move {
                sql.execute("INSERT INTO role_capabilities(tenant_id,role_id,capability,reach) VALUES($1,$2,$3,$4)", &[&tenant,&id,&key,&reach]).await?;
                Ok(((), vec![Change {kind:"authz.role_capability".into(), id, old:json!({"role_name":role_name,"capability":key,"granted":false,"reach":null}), new:json!({"role_name":role_name,"capability":key,"granted":true,"reach":reach})}]))
            })).await?;
        }
        Ok(CreatedRole::Created(id))
    }
    async fn validate_role_create(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        company: OrganisationId,
        role: &NewRole,
        capabilities: &[(String, Reach)],
    ) -> Result<RoleErrors> {
        self.verify_actor(client, actor).await?;
        authorize_key(client, actor, crate::roles::CREATE).await?;
        let mut errors = RoleErrors::default();
        match self.parties.organisation(client, actor, company).await {
            Ok(_) => {}
            Err(Error::NotFound) => errors
                .company_id
                .push("is no longer available; choose another company".into()),
            Err(Error::Forbidden) => errors
                .company_id
                .push("is archived and read-only; choose another company".into()),
            Err(error) => return Err(error),
        }
        if !errors.is_empty() {
            return Ok(errors);
        }
        let tenant = actor.tenant();
        let taken = client.query_one("SELECT EXISTS(SELECT 1 FROM roles WHERE tenant_id=$1 AND name=$2), EXISTS(SELECT 1 FROM roles WHERE tenant_id=$1 AND code=$3)",&[&tenant,&role.name,&role.code]).await?;
        if taken.get::<_, bool>(0) {
            errors.name.push("has already been taken".into());
        }
        if taken.get::<_, bool>(1) {
            errors.code.push("has already been taken".into());
        }
        if errors.is_empty() && !capabilities.is_empty() {
            authorize_key(client, actor, crate::roles::UPDATE).await?;
            for (key, reach) in capabilities {
                self.staff_key(key, false)?;
                self.reach_supported(key, *reach)?;
                Self::verify_role_capability_reach(client, actor, key, *reach).await?;
            }
        }
        Ok(errors)
    }

    /// Named principals cannot grant themselves access. A live user must hold
    /// the administration capability. Declaration bounds every stored allow.
    pub async fn set_system(
        &self,
        db: &mut Db,
        actor: &Scope,
        principal: &str,
        key: &str,
        allowed: Option<bool>,
    ) -> Result<()> {
        self.system_grant(db, actor, principal, key, allowed, None)
            .await
    }
    /// [`Self::set_system`] that also replaces the companies an allow names.
    /// `companies` is stored sorted and de-duplicated. An empty list names no
    /// company. Deny and clear refuse a non-empty list and store none.
    /// Passing this method on an allow replaces the stored list; [`Self::set_system`]
    /// leaves it.
    pub async fn set_system_for_companies(
        &self,
        db: &mut Db,
        actor: &Scope,
        principal: &str,
        key: &str,
        allowed: Option<bool>,
        companies: &[i64],
    ) -> Result<()> {
        self.system_grant(db, actor, principal, key, allowed, Some(companies))
            .await
    }
    async fn system_grant(
        &self,
        db: &mut Db,
        actor: &Scope,
        principal: &str,
        key: &str,
        allowed: Option<bool>,
        companies: Option<&[i64]>,
    ) -> Result<()> {
        self.known(key)?;
        let declaration = self
            .vocabulary
            .system_principals
            .get(principal)
            .ok_or(Error::Invalid)?;
        if !declaration.capabilities.contains(&key) {
            return Err(Error::Invalid);
        }
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(
                &mut *client,
                actor.mutation_context("authz.system_principal.set"),
            )
            .await?;
        self.write_system_grant(&mut tx, actor, principal, key, allowed, companies)
            .await?;
        tx.commit().await
    }
    /// The transaction form used by reviewed operation adapters. It keeps the
    /// same declaration bound, administrator checks, step-up and audit record
    /// as [`Self::set_system`] without opening a second transaction. An allow
    /// leaves `company_ids` as stored. A deny clears them.
    pub async fn set_system_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        principal: &str,
        key: &str,
        allowed: Option<bool>,
    ) -> Result<()> {
        self.write_system_grant(tx, actor, principal, key, allowed, None)
            .await
    }
    /// [`Self::set_system_in`] that replaces the companies an allow names.
    pub async fn set_system_for_companies_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        principal: &str,
        key: &str,
        allowed: Option<bool>,
        companies: &[i64],
    ) -> Result<()> {
        self.write_system_grant(tx, actor, principal, key, allowed, Some(companies))
            .await
    }
    /// Sorted, de-duplicated company ids, each a live unarchived company of
    /// the actor's tenant. More than 100, or an id that is not positive, is
    /// `Invalid`. A missing company is `NotFound`; an archived one is `Forbidden`.
    pub async fn prove_system_companies(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        companies: &[i64],
    ) -> Result<Vec<i64>> {
        if actor.principal().is_some() {
            return Err(Error::Forbidden);
        }
        if companies.iter().any(|id| *id <= 0) || companies.len() > 100 {
            return Err(Error::Invalid);
        }
        let mut ids = companies.to_vec();
        ids.sort_unstable();
        ids.dedup();
        for id in &ids {
            let company = OrganisationId::new(*id).map_err(|_| Error::Invalid)?;
            self.parties.organisation(client, actor, company).await?;
        }
        Ok(ids)
    }
    async fn write_system_grant(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        principal: &str,
        key: &str,
        allowed: Option<bool>,
        companies: Option<&[i64]>,
    ) -> Result<()> {
        self.known(key)?;
        let declaration = self
            .vocabulary
            .system_principals
            .get(principal)
            .ok_or(Error::Invalid)?;
        if !declaration.capabilities.contains(&key) {
            return Err(Error::Invalid);
        }
        if allowed != Some(true) && companies.is_some_and(|ids| !ids.is_empty()) {
            return Err(Error::Invalid);
        }
        let gate = if allowed.is_some() {
            "admin.authz.system-principal.grant"
        } else {
            "admin.authz.system-principal.revoke"
        };
        self.verify_actor(tx.sql(), actor).await?;
        authorize_key(tx.sql(), actor, gate).await?;
        // A declared key is held by default, so clearing a deny gives it back
        // and takes what an allow takes. The lock holds that answer still.
        let gives = match allowed {
            Some(allowed) => allowed,
            None => {
                lock_system_grants(tx.sql(), actor.tenant()).await?;
                tx.sql()
                    .query_opt(
                        "SELECT 1 FROM authz_system_grants WHERE tenant_id=$1 AND principal=$2 AND capability=$3 AND NOT is_allowed",
                        &[&actor.tenant(), &principal, &key],
                    )
                    .await?
                    .is_some()
            }
        };
        // A named principal reaches all of the key's records (#683). Naming
        // companies does not narrow that decision; a filing path reads the list.
        if gives {
            authorize_key(tx.sql(), actor, "admin.authz.system-principal.grant").await?;
            if !crate::effective_capabilities_in_company(tx.sql(), actor, actor.user(), None)
                .await?
                .reaches(key, Reach::All)
            {
                return Err(Error::Forbidden);
            }
        }
        let stored = match companies {
            Some(companies) => Some(
                self.prove_system_companies(tx.sql(), actor, companies)
                    .await?,
            ),
            None => None,
        };
        let subject = match &stored {
            None => format!("principal:{principal} capability:{key} {allowed:?}"),
            Some(ids) => {
                format!("principal:{principal} capability:{key} {allowed:?} companies:{ids:?}")
            }
        };
        self.step_up
            .require(actor, step_up::SYSTEM_PRINCIPAL, &subject)
            .await?;
        let tenant = actor.tenant();
        let key = key.to_owned();
        let principal = principal.to_owned();
        let id = actor.user();
        // Some means the caller named a list, including an empty one that
        // replaces whatever was stored. None leaves an allow's list alone.
        let replacing = stored.clone();
        tx.mutate(|sql| {
            Box::pin(async move {
                lock_system_grants(sql, tenant).await?;
                let previous = sql
                    .query_opt(
                        "SELECT is_allowed,company_ids FROM authz_system_grants WHERE tenant_id=$1 AND principal=$2 AND capability=$3",
                        &[&tenant, &principal, &key],
                    )
                    .await?;
                let old_allowed = previous.as_ref().map(|row| row.get::<_, bool>(0));
                let old_companies: Vec<i64> = previous.map(|row| row.get(1)).unwrap_or_default();
                let replace_list = replacing.is_some();
                let new_companies: Vec<i64> = match (allowed, replacing) {
                    (Some(true), Some(ids)) => ids,
                    (Some(true), None) => old_companies.clone(),
                    _ => Vec::new(),
                };
                match allowed {
                    Some(true) if replace_list => {
                        sql.execute(
                            "INSERT INTO authz_system_grants(tenant_id,principal,capability,is_allowed,company_ids) VALUES($1,$2,$3,true,$4) ON CONFLICT(tenant_id,principal,capability) DO UPDATE SET is_allowed=true,company_ids=EXCLUDED.company_ids",
                            &[&tenant, &principal, &key, &new_companies],
                        )
                        .await?;
                    }
                    Some(value) => {
                        sql.execute(
                            "INSERT INTO authz_system_grants(tenant_id,principal,capability,is_allowed) VALUES($1,$2,$3,$4) ON CONFLICT(tenant_id,principal,capability) DO UPDATE SET is_allowed=EXCLUDED.is_allowed,company_ids=CASE WHEN EXCLUDED.is_allowed THEN authz_system_grants.company_ids ELSE '{}' END",
                            &[&tenant, &principal, &key, &value],
                        )
                        .await?;
                    }
                    None => {
                        sql.execute(
                            "DELETE FROM authz_system_grants WHERE tenant_id=$1 AND principal=$2 AND capability=$3",
                            &[&tenant, &principal, &key],
                        )
                        .await?;
                    }
                }
                Ok((
                    (),
                    vec![Change {
                        kind: "authz.system_principal".into(),
                        id,
                        old: json!({"principal":principal,"capability":key,"allowed":old_allowed,"company_ids":old_companies}),
                        new: json!({"principal":principal,"capability":key,"allowed":allowed,"company_ids":new_companies}),
                    }],
                ))
            })
        })
        .await?;
        Ok(())
    }
    /// Proves `user` is a live account of the actor's tenant, as every write
    /// here does first; for an adapter's review before it writes.
    pub async fn verify_principal(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        user: i64,
    ) -> Result<()> {
        self.verify_user(client, actor, user).await
    }
    /// The acting account proves itself: an account of this tenant, or the
    /// platform operator on this tenant's setup (ADR 36), who has no account
    /// here and is proved again with the tenant instead.
    async fn verify_actor(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
    ) -> Result<()> {
        if actor.principal().is_some() {
            return Err(Error::Forbidden);
        }
        if actor.setup_operator().is_some() {
            self.authentication.reprove(client, actor).await?;
            return Ok(());
        }
        self.verify_user(client, actor, actor.user()).await
    }
    async fn verify_user(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        user: i64,
    ) -> Result<()> {
        // Grant administration is an account's act: a system principal's
        // scope (SP1) never administers grants, its own included.
        if actor.principal().is_some() {
            return Err(Error::Forbidden);
        }
        // A target is always one of this tenant's accounts: the platform
        // operator on its setup (ADR 36) has none, so it is never a target.
        if actor.setup_operator().is_some() && user == actor.user() {
            return Err(Error::Forbidden);
        }
        // Grants administer staff accounts; a customer's portal role is
        // its owner's to assign (ADR 16).
        let principal = self
            .authentication
            .authenticate(client, actor.tenant(), user, String::new())
            .await?;
        if principal.actor().kind() != bilibi_tenancy::AccountKind::Staff {
            return Err(Error::Unauthorized);
        }
        Ok(())
    }
    /// A role can be prepared before an invited staff account accepts its
    /// sign-in. Every other target must pass the normal live authentication
    /// proof; invited is the only identity-less account state accepted here.
    async fn verify_role_target(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        user: i64,
    ) -> Result<()> {
        let invited = client
            .query_opt(
                "SELECT status='invited' FROM users WHERE tenant_id=$1 AND id=$2 AND kind='staff' AND deleted_at IS NULL",
                &[&actor.tenant(), &user],
            )
            .await?
            .map(|row| row.get::<_, bool>(0))
            .ok_or(Error::Unauthorized)?;
        if invited {
            Ok(())
        } else {
            self.verify_user(client, actor, user).await
        }
    }
    /// The installation's first administrator (role assignment): reconciles the tenant's system roles, then gives
    /// `user` the grant-all `core_admin` role as one audited change, and
    /// returns the role id. No account exists yet to authorize it, so it runs
    /// only on a system-attributed bootstrap transaction of that tenant whose
    /// owner (`bilibi_user::bootstrap`) has proved the tenant holds no live
    /// account; a user- or agent-attributed transaction is refused. It never
    /// replaces `assign_role`, which proves the actor and asks for step-up.
    pub async fn grant_first_administrator_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        user: i64,
    ) -> Result<i64> {
        self.grant_bootstrap_role_in(tx, tenant, user, "core_admin", true)
            .await
    }

    pub async fn grant_first_tenant_owner_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        user: i64,
    ) -> Result<i64> {
        self.grant_bootstrap_role_in(tx, tenant, user, "tenant_owner", false)
            .await
    }

    /// The first owner of another tenant, prepared by an installation
    /// operator: gives `user` of `tenant` the `tenant_owner` role as one
    /// audited change attributed to the operator, and returns the role id.
    /// It runs only on the operator's own person- or agent-attributed
    /// transaction, holding operator standing and `admin.tenancy.tenant.create`,
    /// for a tenant other than the operator's whose owner role nobody holds
    /// yet. Core User, which calls it, has also proved the tenant has no
    /// account; this check keeps the grant from ever adding a second owner.
    pub async fn grant_operator_tenant_owner_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        tenant: i64,
        user: i64,
    ) -> Result<i64> {
        const OWNER: &str = "tenant_owner";
        let context = tx.context();
        if context.actor.kind != "user"
            || context.tenant != scope.tenant()
            || context.actor.id != scope.user().to_string()
            || tenant == scope.tenant()
            || scope.impersonator().is_some()
        {
            return Err(Error::Forbidden);
        }
        crate::authorize_operator(tx.sql(), scope, bilibi_tenancy::CREATE).await?;
        tx.sql()
            .execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
                &[&format!("tenant-first-owner:{tenant}")],
            )
            .await?;
        self.reconcile_tenant_in(tx.sql(), tenant).await?;
        let held = tx
            .sql()
            .query_opt(
                "SELECT 1 FROM principal_roles p JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id WHERE p.tenant_id=$1 AND r.code=$2 AND r.is_system LIMIT 1",
                &[&tenant, &OWNER],
            )
            .await?
            .is_some();
        if held {
            return Err(Error::Conflict);
        }
        Self::give_system_role_in(tx, tenant, user, OWNER).await
    }

    /// The Staff role of an operator who joins the tenant they are creating:
    /// one audited change attributed to the operator. `receipt` proves the
    /// tenant was made by this same transaction and actor, so this can never
    /// give a role in a tenant that already exists.
    pub async fn grant_operator_staff_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        receipt: &bilibi_tenancy::CreatedTenant,
        user: i64,
    ) -> Result<i64> {
        let tenant = receipt.verify(tx, scope).await?;
        if scope.impersonator().is_some() {
            return Err(Error::Forbidden);
        }
        crate::authorize_operator(tx.sql(), scope, bilibi_tenancy::CREATE).await?;
        self.reconcile_tenant_in(tx.sql(), tenant).await?;
        Self::give_system_role_in(tx, tenant, user, crate::STAFF_ROLE).await
    }

    /// Writes one system role of `tenant` for `user`; its callers decide who may.
    async fn give_system_role_in(
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        user: i64,
        code: &str,
    ) -> Result<i64> {
        let (role, role_name): (i64, String) = tx.sql().query_opt("SELECT id,name FROM roles WHERE tenant_id=$1 AND code=$2 AND is_system AND NOT grant_all", &[&tenant, &code]).await?.map(|row| (row.get(0), row.get(1))).ok_or_else(role_unavailable)?;
        tx.mutate(move |sql| Box::pin(async move {
            sql.execute("INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES($1,$2,$3) ON CONFLICT DO NOTHING", &[&tenant, &user, &role]).await?;
            Ok(((), vec![Change { kind: "authz.principal_role".into(), id: role, old: json!({"user_id":user,"role_name":role_name,"tenant":tenant,"assigned":false}), new: json!({"user_id":user,"role_name":role_name,"tenant":tenant,"assigned":true}) }]))
        })).await?;
        Ok(role)
    }

    async fn grant_bootstrap_role_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        user: i64,
        code: &str,
        grant_all: bool,
    ) -> Result<i64> {
        if tx.context().actor.kind != "system" || tx.context().tenant != tenant {
            return Err(Error::Forbidden);
        }
        self.reconcile_tenant_in(tx.sql(), tenant).await?;
        let (role, role_name): (i64, String) = tx.sql().query_opt("SELECT id,name FROM roles WHERE tenant_id=$1 AND code=$2 AND is_system AND grant_all=$3", &[&tenant, &code, &grant_all]).await?.map(|row| (row.get(0), row.get(1))).ok_or_else(role_unavailable)?;
        tx.mutate(move |sql| Box::pin(async move {
            sql.execute("INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES($1,$2,$3) ON CONFLICT DO NOTHING", &[&tenant, &user, &role]).await?;
            Ok(((), vec![Change { kind: "authz.principal_role".into(), id: role, old: json!({"user_id":user,"role_name":role_name,"assigned":false}), new: json!({"user_id":user,"role_name":role_name,"assigned":true}) }]))
        })).await?;
        Ok(role)
    }
}

fn role_unavailable() -> Error {
    Error::refused("The built-in role is unavailable because another role uses its name or code.")
}

/// The per-tenant lock grant writes that check the tenant's other grants take
/// before validation and hold until commit.
async fn lock_tenant_grants(tx: &MutationTransaction<'_>, tenant: i64) -> Result<()> {
    tx.sql()
        .execute(
            "SELECT pg_advisory_xact_lock(841318,$1::integer)",
            &[&i32::try_from(tenant).map_err(|_| Error::Invalid)?],
        )
        .await?;
    Ok(())
}
