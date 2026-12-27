//! Company page read models and audited writes missing from the original slice
use crate::{
    organisation, CompanyFieldValues, CompanyService, CreateOutcome, FieldError, NewCompany, UPDATE,
};
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

impl CompanyService {
    pub async fn create_with_context(
        &self,
        db: &mut Db,
        scope: &Scope,
        new: &NewCompany,
        fields: &CompanyFieldValues,
        activities: Option<Value>,
        metadata: Option<Value>,
    ) -> Result<CreateOutcome> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("company.create"))
            .await?;
        // `create_with_fields` checks the parent after the tenant lock, the
        // order every company writer takes; checking it here first would lock
        // the parent before the tenant.
        let result =
            create_with_context_in(&mut tx, scope, new, fields, activities, metadata).await?;
        if matches!(result, CreateOutcome::Created(_)) {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(result)
    }
}

/// The Company create owner path with the structured fields from the create
/// page. The page and every agent door call this inside their reviewed
/// mutation transaction.
pub(crate) async fn create_with_context_in(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    new: &NewCompany,
    fields: &CompanyFieldValues,
    activities: Option<Value>,
    metadata: Option<Value>,
) -> Result<CreateOutcome> {
    let errors = validate_create_context(activities.as_ref(), metadata.as_ref());
    if !errors.is_empty() {
        return Ok(CreateOutcome::Refused(errors));
    }
    let result = organisation::create_with_fields(tx, scope, new, fields).await?;
    if let CreateOutcome::Created(company) = &result {
        if activities.is_none() && metadata.is_none() {
            return Ok(result);
        }
        let id = company.id;
        let tenant = scope.tenant();
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE companies SET scope_activities=$3,metadata=$4 WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &id, &activities, &metadata],
                )
                .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: "company".into(),
                        id,
                        old: json!({"scope_activities":null,"metadata":null}),
                        new: json!({"scope_activities":activities,"metadata":metadata}),
                    }],
                ))
            })
        })
        .await?;
    }
    Ok(result)
}

pub(crate) fn validate_create_context(
    activities: Option<&Value>,
    metadata: Option<&Value>,
) -> Vec<FieldError> {
    [("scope_activities", activities), ("metadata", metadata)]
        .into_iter()
        .filter_map(|(field, value)| {
            let value = value?;
            if !value.is_object() {
                Some(FieldError::new(field, "must be an object"))
            } else if contains_nul(value) {
                Some(FieldError::new(field, "must not contain a NUL character"))
            } else {
                None
            }
        })
        .collect()
}

pub(super) fn contains_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(items) => items.iter().any(contains_nul),
        Value::Object(fields) => fields
            .iter()
            .any(|(key, value)| key.contains('\0') || contains_nul(value)),
        _ => false,
    }
}

pub(crate) const DETAIL_FIELDS: [&str; 4] = [
    "legal_entity_type_id",
    "metadata",
    "scope_activities",
    "business_activities",
];

pub(crate) fn detail_value(
    field: &str,
    value: &Value,
) -> std::result::Result<Value, crate::FieldError> {
    let field_key = match field {
        "legal_entity_type_id" => "legal_entity_type_id",
        "metadata" => "metadata",
        "scope_activities" => "scope_activities",
        "business_activities" => "business_activities",
        _ => "fields",
    };
    let mut value = value.clone();
    let valid = match field {
        "legal_entity_type_id" => value.is_null() || value.as_i64().is_some_and(|id| id > 0),
        "metadata" => value.is_null() || value.is_object(),
        "scope_activities" => value.is_null() || value.is_object(),
        "business_activities" => match activity_names(&value) {
            Some(names) => {
                value = if names.is_empty() {
                    Value::Null
                } else {
                    json!(names)
                };
                true
            }
            None => value.is_null(),
        },
        _ => false,
    };
    if valid {
        Ok(value)
    } else {
        Err(crate::FieldError::new(
            field_key,
            match field {
                "legal_entity_type_id" => "must be a positive Legal Entity Type ID or null",
                "metadata" => "must be an object or null",
                "scope_activities" => "must be an object or null",
                "business_activities" => {
                    "must be an array of activities up to 255 characters, or null"
                }
                _ => "is not a Company detail field",
            },
        ))
    }
}

fn activity_names(value: &Value) -> Option<Vec<String>> {
    let mut kept: Vec<String> = Vec::new();
    for activity in value.as_array()? {
        let name = activity.as_str()?.trim();
        if name.chars().count() > 255 {
            return None;
        }
        if !name.is_empty() && !kept.iter().any(|kept| kept == name) {
            kept.push(name.to_owned());
        }
    }
    Some(kept)
}

/// The page's activity list is an array; business activities never replace
/// structured data held in the same column.
pub(crate) fn activities_replaceable(stored: &Value) -> std::result::Result<(), crate::FieldError> {
    if stored.is_null() || stored.is_array() {
        Ok(())
    } else {
        Err(crate::FieldError::new(
            "business_activities",
            "cannot replace structured scope_activities; clear it first",
        ))
    }
}

/// The owner mutation for the Company's structured and reference details.
pub(crate) async fn save_detail_in(
    tx: &mut bilibi_database::MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    version: i64,
    field: &str,
    value: Value,
) -> std::result::Result<i64, crate::WriteError> {
    let value =
        detail_value(field, &value).map_err(|error| crate::WriteError::Invalid(vec![error]))?;
    let activities = field == "business_activities";
    let field = if activities {
        "scope_activities"
    } else {
        field
    };
    organisation::authorize_record_target(tx.sql(), scope, id, UPDATE).await?;
    organisation::require_writable(tx.sql(), scope, id, true).await?;
    let row = tx
        .sql()
        .query_opt(
            "SELECT version,legal_entity_type_id,metadata,scope_activities FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL FOR NO KEY UPDATE",
            &[&scope.tenant(), &id],
        )
        .await?
        .ok_or(crate::WriteError::NotFound)?;
    if row.get::<_, i64>(0) != version {
        return Err(Error::Conflict.into());
    }
    if let Some(type_id) = value.as_i64().filter(|_| field == "legal_entity_type_id") {
        if tx
            .sql()
            .query_opt(
                "SELECT id FROM company_legal_entity_types WHERE id=$1",
                &[&type_id],
            )
            .await?
            .is_none()
        {
            return Err(crate::WriteError::Invalid(vec![crate::FieldError::new(
                "legal_entity_type_id",
                "does not name a Legal Entity Type",
            )]));
        }
    }
    let old = match field {
        "legal_entity_type_id" => json!(row.get::<_, Option<i64>>(1)),
        "metadata" => row.get::<_, Option<Value>>(2).unwrap_or(Value::Null),
        "scope_activities" => row.get::<_, Option<Value>>(3).unwrap_or(Value::Null),
        _ => return Err(Error::Invalid.into()),
    };
    if activities {
        activities_replaceable(&old).map_err(|error| crate::WriteError::Invalid(vec![error]))?;
    }
    let tenant = scope.tenant();
    let field = field.to_owned();
    tx.mutate(move |sql| {
        Box::pin(async move {
            match field.as_str() {
                "legal_entity_type_id" => {
                    sql.execute(
                        "UPDATE companies SET legal_entity_type_id=$3,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &id, &value.as_i64()],
                    )
                    .await?;
                }
                "metadata" => {
                    sql.execute(
                        "UPDATE companies SET metadata=$3,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &id, &Some(value.clone()).filter(|value| !value.is_null())],
                    )
                    .await?;
                }
                "scope_activities" => {
                    sql.execute(
                        "UPDATE companies SET scope_activities=$3,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &id, &Some(value.clone()).filter(|value| !value.is_null())],
                    )
                    .await?;
                }
                _ => return Err(Error::Invalid),
            }
            Ok((
                (),
                vec![Change {
                    kind: "company".into(),
                    id,
                    old: json!({&field:old}),
                    new: json!({&field:value}),
                }],
            ))
        })
    })
    .await?;
    Ok(version + 1)
}

/// Authorizes changing or clearing a company's parent.
///
/// Changing the parent of any company when the company, its current parent or
/// its new parent belongs to the organisation's own group (`setup::tenant_own`)
/// requires tenant-wide company management reach (`admin.company.tenant-wide.manage`)
/// or a system principal. Moves wholly outside the organisation's own group
/// require reach over the company, its new parent and the parent it leaves.
pub(crate) async fn authorize_parent_change(
    client: &dyn bilibi_tenancy::ProofClient,
    scope: &Scope,
    id: i64,
    before: Option<i64>,
    after: Option<i64>,
) -> std::result::Result<(), crate::WriteError> {
    if before != after {
        let own = crate::setup::tenant_own(client, scope).await?;
        let touches_own = own.contains(&id)
            || before.is_some_and(|parent| own.contains(&parent))
            || after.is_some_and(|parent| own.contains(&parent));
        if touches_own && !organisation::reaches_tenant_proof(client, scope).await? {
            return Err(crate::WriteError::Invalid(vec![FieldError::new(
                "parent_id",
                bilibi_ui::forbidden_without_permission(
                    "change the parent of one of the organisation's own companies",
                    organisation::permission_label(crate::TENANT_WIDE),
                ),
            )]));
        }
    }
    match before {
        Some(old) if after != Some(old) => {
            match organisation::authorize_record_target(client, scope, old, UPDATE).await {
                // A deleted parent holds no group together.
                Ok(_) | Err(Error::NotFound) => Ok(()),
                Err(error) => Err(error.into()),
            }
        }
        _ => Ok(()),
    }
}

/// The one owner write for changing or clearing a company's parent.
/// The caller supplies the reviewed mutation transaction. Parent changes
/// serialize on the tenant before either company row, so concurrent moves
/// cannot both approve a cycle against uncommitted snapshots.
pub(crate) async fn save_parent_in(
    tx: &mut bilibi_database::MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    version: i64,
    parent: Option<i64>,
) -> std::result::Result<i64, crate::WriteError> {
    crate::setup::refuse(scope)?;
    crate::hierarchy::lock(tx.sql(), scope).await?;
    let mut companies = vec![id];
    companies.extend(parent);
    for &company in &companies {
        organisation::authorize_record_target(tx.sql(), scope, company, UPDATE).await?;
    }
    crate::eligibility::lock_company_rows(tx.sql(), scope, &companies).await?;
    for company in companies {
        organisation::authorize_record_target(tx.sql(), scope, company, UPDATE).await?;
    }
    organisation::require_writable(tx.sql(), scope, id, false)
        .await
        .map_err(write_error)?;
    let row = tx
        .sql()
        .query_one(
            "SELECT version,parent_id FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&scope.tenant(), &id],
        )
        .await?;
    if row.get::<_, i64>(0) != version {
        return Err(Error::Conflict.into());
    }
    authorize_parent_change(tx.sql(), scope, id, row.get(1), parent).await?;
    if let Some(parent) = parent {
        organisation::require_writable(tx.sql(), scope, parent, false)
            .await
            .map_err(write_error)?;
        let errors = crate::hierarchy::check_parent(
            tx.sql(),
            scope,
            Some(id),
            Some(parent),
            &crate::hierarchy::ParentChanges::default(),
        )
        .await?;
        if !errors.is_empty() {
            return Err(crate::WriteError::Invalid(errors));
        }
    }
    let tenant = scope.tenant();
    tx.mutate(move |sql| {
        Box::pin(async move {
            let old: Option<i64> = sql
                .query_one(
                    "SELECT parent_id FROM companies WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &id],
                )
                .await?
                .get(0);
            sql.execute(
                "UPDATE companies SET parent_id=$3,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &id, &parent],
            )
            .await?;
            Ok((
                (),
                vec![Change {
                    kind: "company".into(),
                    id,
                    old: json!({"parent_id":old}),
                    new: json!({"parent_id":parent}),
                }],
            ))
        })
    })
    .await?;
    Ok(version + 1)
}

fn write_error(error: crate::WriteError) -> Error {
    match error {
        crate::WriteError::Access(error) => error,
        crate::WriteError::NotFound => Error::NotFound,
        _ => Error::Forbidden,
    }
}
