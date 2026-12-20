use super::{invalid, positive, reserve_writable_company, write_error, WRITES};
use crate::{organisation, primary};
use bilibi_agent_api::{OperationClient, OperationFuture, WriteHandler};
use bilibi_database::MutationTransaction;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

pub(super) struct PrimaryDesignate;
impl WriteHandler for PrimaryDesignate {
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn requires_homogeneous_plan(&self) -> bool {
        true
    }
    fn plan_companions(&self) -> &'static [&'static str] {
        WRITES
    }
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/companies/{id}",
            "/company_id",
        ))
    }
    fn uses_selected_work_company(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let sql = client.sql_client().await?;
            bilibi_tenancy::prove_operator(sql, scope).await?;
            organisation::authorize_target(sql, scope, company_id, crate::UPDATE).await?;
            organisation::require_writable(sql, scope, company_id, false)
                .await
                .map_err(write_error)?;
            preview_primary_unassigned(client, scope).await?;
            reserve_writable_company(client, company_id, "company_id")?;
            Ok(json!({"summary":"Designate the primary company","company_id":company_id,"changes":[{"field":"primary_company_id","from":null,"to":company_id}]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = positive(input, "company_id")?;
            let status = primary::designate_operator_company_in(tx, scope, company_id)
                .await
                .map_err(write_error)?;
            Ok(json!({"company_id":company_id,"status":format!("{status:?}"),"path":format!("/companies/{company_id}")}).into())
        })
    }
}

async fn preview_primary_unassigned(
    client: &dyn OperationClient,
    scope: &Scope,
) -> bilibi_agent_api::Result<()> {
    primary::require_unassigned(
        primary::primary_company(client.sql_client().await?, scope.tenant()).await?,
    )
    .map_err(write_error)?;
    if !client.reserve_preview_value("core.company.primary", "assignment") {
        return Err(bilibi_database::Error::Conflict.into());
    }
    Ok(())
}

fn primary_company_input(input: &Value) -> bilibi_agent_api::Result<organisation::NewCompany> {
    serde_json::from_value(input.clone()).map_err(|_| bilibi_database::Error::Invalid.into())
}

pub(super) struct PrimaryCreate;
impl WriteHandler for PrimaryCreate {
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        Some(bilibi_agent_api::CreatedRecord {
            kind: "company",
            id_pointer: "/company_id",
        })
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn requires_homogeneous_plan(&self) -> bool {
        true
    }
    fn plan_companions(&self) -> &'static [&'static str] {
        WRITES
    }
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/companies/{id}",
            "/company_id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let sql = client.sql_client().await?;
            bilibi_tenancy::prove_operator(sql, scope).await?;
            bilibi_authz::authorize_key(sql, scope, crate::UPDATE).await?;
            bilibi_authz::authorize_key(sql, scope, crate::CREATE).await?;
            preview_primary_unassigned(client, scope).await?;
            let new = primary_company_input(input)?;
            let preview = organisation::preview_create(sql, scope, &new)
                .await?
                .map_err(invalid)?;
            let errors =
                crate::duplicates::check_create(sql, scope, &new, Some(&preview.matches)).await?;
            if !errors.is_empty() {
                return Err(invalid(errors));
            }
            Ok(json!({"summary":"Create the primary company","changes":[
                {"field":"name","from":null,"to":preview.company.name},
                {"field":"code","from":null,"to":preview.company.code},
                {"field":"status","from":null,"to":preview.company.status},
                {"field":"legal_name","from":null,"to":preview.company.legal_name},
                {"field":"registration_number","from":null,"to":preview.company.registration_number},
                {"field":"tax_id","from":null,"to":preview.company.tax_id},
                {"field":"jurisdiction","from":null,"to":preview.company.jurisdiction},
                {"field":"email","from":null,"to":preview.company.email},
                {"field":"website","from":null,"to":preview.company.website}
            ]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let new = primary_company_input(input)?;
            match primary::create_operator_company_in(tx, scope, &new)
                .await
                .map_err(write_error)?
            {
                crate::CreateOutcome::Created(company) => Ok(json!({
                    "company_id":company.id,"path":format!("/companies/{}", company.id)
                })
                .into()),
                crate::CreateOutcome::Refused(errors) => Err(invalid(errors)),
            }
        })
    }
}

pub(super) fn primary_schema() -> Value {
    json!({"type":"object","required":["company_id"],"properties":{"company_id":{"type":"integer","minimum":1}}})
}

pub(super) fn primary_create_schema() -> Value {
    json!({"type":"object","required":["name"],"properties":{
        "name":{"type":"string","maxLength":255},
        "legal_name":{"type":"string","maxLength":255},
        "registration_number":{"type":"string","maxLength":255},
        "tax_id":{"type":"string","maxLength":255},
        "jurisdiction":{"type":"string","maxLength":2},
        "email":{"type":"string","maxLength":255},
        "website":{"type":"string","maxLength":255}
    }})
}
