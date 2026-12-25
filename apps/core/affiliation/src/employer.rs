//! The companies Core Person creates a contact with (`bilibi_person::Employers`).
use crate::{identity, AffiliationId, AffiliationInput, EffectiveDates, OrganisationId, PersonId};
use bilibi_agent_api::OperationClient;
use bilibi_database::{Error, MutationTransaction};
use bilibi_person::{EmployerFuture, Employers};
use bilibi_tenancy::Scope;

pub(crate) struct AffiliationEmployers;
impl Employers for AffiliationEmployers {
    fn find<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        company: &'a str,
    ) -> EmployerFuture<'a, i64> {
        Box::pin(async move {
            let client = client.sql_client().await?;
            crate::agent_operations::named_company(client, scope, company)
                .await?
                .map(OrganisationId::get)
                .map_err(|why| bilibi_agent_api::invalid("company", &why))
        })
    }
    fn attach<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        person: PersonId,
        company: i64,
    ) -> EmployerFuture<'a, ()> {
        Box::pin(async move {
            let linked = tx
                .sql()
                .query_opt(
                    concat!(
                        "SELECT 1 FROM person_affiliations WHERE tenant_id=$1 AND person_id=$2 AND organisation_id=$3 AND unlinked_at IS NULL AND ",
                        not_ended!(""),
                        " LIMIT 1"
                    ),
                    &[&scope.tenant(), &person.get(), &company],
                )
                .await
                .map_err(Error::from)?;
            if linked.is_some() {
                return Ok(());
            }
            let input = AffiliationInput {
                person_id: person,
                organisation_id: OrganisationId::new(company).map_err(|_| Error::Internal)?,
                title: None,
                work_email: None,
                work_phone: None,
                dates: EffectiveDates::new(None, None).map_err(|_| Error::Internal)?,
            };
            identity::create(tx, scope, &input).await?;
            Ok(())
        })
    }
    fn release<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        person: PersonId,
    ) -> EmployerFuture<'a, ()> {
        Box::pin(async move {
            let rows = tx
                .sql()
                .query(
                    "SELECT a.id FROM person_affiliations a JOIN persons p ON p.tenant_id=a.tenant_id AND p.id=a.person_id WHERE a.tenant_id=$1 AND a.person_id=$2 AND a.version=1 AND a.created_at=p.created_at",
                    &[&scope.tenant(), &person.get()],
                )
                .await
                .map_err(Error::from)?;
            for row in rows {
                let id = AffiliationId::new(row.get(0)).map_err(|_| Error::Internal)?;
                identity::remove_created(tx, scope, id, 1, crate::contributions::CREATE).await?;
            }
            Ok(())
        })
    }
}
