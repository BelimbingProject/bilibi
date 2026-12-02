//! Company page read models and audited writes missing from the original slice
use crate::{
    organisation, CompanyFieldValues, CompanyService, CreateOutcome, Edit, NewCompany, UPDATE,
};
use bilibi_database::Db;
use bilibi_database::{Change, Error, Result};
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
        if activities.as_ref().is_some_and(|v| !v.is_object())
            || metadata.as_ref().is_some_and(|v| !v.is_object())
        {
            return Err(Error::Invalid);
        }
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("company.create"))
            .await?;
        // `create_with_fields` checks the parent after the tenant lock, the
        // order every company writer takes; checking it here first would lock
        // the parent before the tenant.
        let result = organisation::create_with_fields(&mut tx, scope, new, fields).await?;
        if let CreateOutcome::Created(company) = &result {
            let id = company.id;
            let tenant = scope.tenant();
            tx.mutate(move |sql| Box::pin(async move {
                sql.execute("UPDATE companies SET scope_activities=$3,metadata=$4 WHERE tenant_id=$1 AND id=$2", &[&tenant,&id,&activities,&metadata]).await?;
                Ok(((), vec![Change { kind:"company".into(), id, old:json!({"scope_activities":null,"metadata":null}), new:json!({"scope_activities":activities,"metadata":metadata}) }]))
            })).await?;
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(result)
    }

    pub async fn save_fact(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        edit: &Edit,
    ) -> std::result::Result<(), crate::WriteError> {
        if ![
            "parent_id",
            "legal_entity_type_id",
            "metadata",
            "scope_activities",
        ]
        .contains(&edit.field.as_str())
        {
            return self.save(db, credential, edit).await.map_err(Into::into);
        }
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("company.update"))
            .await?;
        if edit.field == "parent_id" {
            save_parent_in(&mut tx, scope, edit).await?;
            return tx.commit().await.map_err(Into::into);
        }
        organisation::authorize_target(tx.sql(), scope, edit.id, UPDATE).await?;
        organisation::require_writable(tx.sql(), scope, edit.id, true)
            .await
            .map_err(|e| match e {
                crate::WriteError::Access(e) => e,
                _ => Error::Forbidden,
            })?;
        let row = tx
            .sql()
            .query_one(
                "SELECT version FROM companies WHERE tenant_id=$1 AND id=$2",
                &[&scope.tenant(), &edit.id],
            )
            .await?;
        if row.get::<_, i64>(0) != edit.version {
            return Err(Error::Conflict.into());
        }
        let value = if ["metadata", "scope_activities"].contains(&edit.field.as_str()) {
            if edit.value.trim().is_empty() {
                Value::Null
            } else {
                let value: Value = serde_json::from_str(&edit.value).map_err(|_| Error::Invalid)?;
                if !(value.is_object()
                    || (edit.field == "scope_activities"
                        && value
                            .as_array()
                            .is_some_and(|a| a.iter().all(Value::is_string))))
                {
                    return Err(Error::Invalid.into());
                }
                value
            }
        } else {
            let id: Option<i64> = if edit.value.is_empty() {
                None
            } else {
                Some(edit.value.parse().map_err(|_| Error::Invalid)?)
            };
            if let Some(id) = id {
                if id <= 0 {
                    return Err(Error::Invalid.into());
                }
                if tx
                    .sql()
                    .query_opt(
                        "SELECT id FROM company_legal_entity_types WHERE id=$1",
                        &[&id],
                    )
                    .await?
                    .is_none()
                {
                    return Err(Error::Invalid.into());
                }
            }
            json!(id)
        };
        let field = edit.field.clone();
        let tenant = scope.tenant();
        let id = edit.id;
        tx.mutate(move |sql| Box::pin(async move {
            let old: Value = sql.query_one(&format!("SELECT to_jsonb({field}) FROM companies WHERE tenant_id=$1 AND id=$2"), &[&tenant,&id]).await?.get::<_,Option<Value>>(0).unwrap_or(Value::Null);
            if field == "legal_entity_type_id" {
                sql.execute(&format!("UPDATE companies SET {field}=$3,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2"), &[&tenant,&id,&value.as_i64()]).await?;
            } else {
                sql.execute(&format!("UPDATE companies SET {field}=$3,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2"), &[&tenant,&id,&Some(value.clone()).filter(|v| !v.is_null())]).await?;
            }
            Ok(((),vec![Change {kind:"company".into(),id,old:json!({&field:old}),new:json!({&field:value})}]))
        })).await?;
        tx.commit().await.map_err(Into::into)
    }
}

/// The one owner write for changing or clearing a company's parent.
///
/// The caller supplies the reviewed mutation transaction. Parent changes
/// serialize on the tenant before either company row, so concurrent moves
/// cannot both approve a cycle against uncommitted snapshots.
pub(crate) async fn save_parent_in(
    tx: &mut bilibi_database::MutationTransaction<'_>,
    scope: &Scope,
    edit: &Edit,
) -> std::result::Result<i64, crate::WriteError> {
    if edit.field != "parent_id" {
        return Err(Error::Invalid.into());
    }
    crate::hierarchy::lock(tx.sql(), scope).await?;
    organisation::authorize_target(tx.sql(), scope, edit.id, UPDATE).await?;
    organisation::require_writable(tx.sql(), scope, edit.id, true)
        .await
        .map_err(write_error)?;
    let row = tx
        .sql()
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&scope.tenant(), &edit.id],
        )
        .await?;
    if row.get::<_, i64>(0) != edit.version {
        return Err(Error::Conflict.into());
    }
    let parent = if edit.value.is_empty() {
        None
    } else {
        Some(
            edit.value
                .parse::<i64>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or(Error::Invalid)?,
        )
    };
    if let Some(parent) = parent {
        organisation::authorize_target(tx.sql(), scope, parent, UPDATE).await?;
        organisation::require_writable(tx.sql(), scope, parent, true)
            .await
            .map_err(write_error)?;
        let errors =
            crate::hierarchy::check_parent(tx.sql(), scope, Some(edit.id), Some(parent)).await?;
        if !errors.is_empty() {
            return Err(crate::WriteError::Invalid(errors));
        }
    }
    let tenant = scope.tenant();
    let id = edit.id;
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
    Ok(edit.version + 1)
}

fn write_error(error: crate::WriteError) -> Error {
    match error {
        crate::WriteError::Access(error) => error,
        crate::WriteError::NotFound => Error::NotFound,
        _ => Error::Forbidden,
    }
}
