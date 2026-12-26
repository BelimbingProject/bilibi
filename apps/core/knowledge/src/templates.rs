//! Reusable Markdown article templates (`core_knowledge_templates`, up to
//! 32,000 characters).
use crate::{store, Knowledge, MANAGE, MAX_BODY_CHARS, TEMPLATE_RECORD, VIEW};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::{GenericClient, Row};

const MAX_TEMPLATE_NAME: usize = 120;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Template {
    pub id: i64,
    pub name: String,
    pub body_markdown: String,
    pub version: i64,
    pub created_by: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Default)]
pub struct TemplateInput {
    pub id: Option<i64>,
    pub version: Option<i64>,
    pub name: String,
    pub body_markdown: String,
}

const SELECT_TEMPLATE: &str = "SELECT id, name, body_markdown, version, created_by, \
    to_json(created_at)#>>'{}', to_json(updated_at)#>>'{}' \
    FROM core_knowledge_templates";

fn decode_template(row: &Row) -> Template {
    Template {
        id: row.get(0),
        name: row.get(1),
        body_markdown: row.get(2),
        version: row.get(3),
        created_by: row.get(4),
        created_at: row.get(5),
        updated_at: row.get(6),
    }
}

fn validate_template(input: &TemplateInput) -> Result<(String, String)> {
    let name = input.name.trim();
    if name.is_empty() || name.chars().count() > MAX_TEMPLATE_NAME || name.contains('\0') {
        return Err(Error::refused(
            "Give the template a name up to 120 characters.",
        ));
    }
    let body = input.body_markdown.replace("\r\n", "\n");
    if body.trim().is_empty() || body.chars().count() > MAX_BODY_CHARS || body.contains('\0') {
        return Err(Error::refused(
            "Write template Markdown between 1 and 32,000 characters.",
        ));
    }
    Ok((name.to_owned(), body))
}

pub(crate) async fn template_body_on(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    template_id: i64,
) -> Result<String> {
    if template_id <= 0 {
        return Err(Error::refused("Choose an existing template."));
    }
    client
        .query_opt(
            "SELECT body_markdown FROM core_knowledge_templates WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &template_id],
        )
        .await?
        .map(|row| row.get(0))
        .ok_or_else(|| Error::refused("Template could not be found."))
}

impl Knowledge {
    pub async fn templates(&self, db: &mut Db, scope: &Scope) -> Result<Vec<Template>> {
        let client = db.get().await?;
        self.templates_on(&**client, scope).await
    }

    pub async fn templates_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<Template>> {
        let scope = self.fresh(client, scope, VIEW).await?;
        Ok(client
            .query(
                &format!("{SELECT_TEMPLATE} WHERE tenant_id=$1 ORDER BY lower(name), id LIMIT 200"),
                &[&scope.tenant()],
            )
            .await?
            .iter()
            .map(decode_template)
            .collect())
    }

    pub async fn template(&self, db: &mut Db, scope: &Scope, id: i64) -> Result<Template> {
        let client = db.get().await?;
        self.template_on(&**client, scope, id).await
    }

    pub async fn template_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<Template> {
        let scope = self.fresh(client, scope, VIEW).await?;
        if id <= 0 {
            return Err(Error::NotFound);
        }
        client
            .query_opt(
                &format!("{SELECT_TEMPLATE} WHERE tenant_id=$1 AND id=$2"),
                &[&scope.tenant(), &id],
            )
            .await?
            .as_ref()
            .map(decode_template)
            .ok_or(Error::NotFound)
    }

    pub async fn preview_save_template(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &TemplateInput,
    ) -> Result<Value> {
        let scope = self.fresh(client, scope, MANAGE).await?;
        let (name, body) = validate_template(input)?;
        let exclude = input.id.unwrap_or(0);
        if let Some(id) = input.id {
            let row = client
                .query_opt(
                    "SELECT version FROM core_knowledge_templates WHERE tenant_id=$1 AND id=$2",
                    &[&scope.tenant(), &id],
                )
                .await?
                .ok_or(Error::NotFound)?;
            let current: i64 = row.get(0);
            let expected = input
                .version
                .ok_or_else(|| Error::refused("Supply the template version to update it."))?;
            if expected != current {
                return Err(Error::stale(current));
            }
        }
        let duplicate = client
            .query_opt(
                "SELECT 1 FROM core_knowledge_templates \
                 WHERE tenant_id=$1 AND lower(btrim(name))=lower(btrim($2)) AND id<>$3",
                &[&scope.tenant(), &name, &exclude],
            )
            .await?
            .is_some();
        if duplicate {
            return Err(Error::refused(
                "Another template in this workspace already uses that name.",
            ));
        }
        Ok(json!({
            "id": input.id,
            "name": name,
            "chars": body.chars().count(),
        }))
    }

    pub async fn save_template(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &TemplateInput,
    ) -> Result<Template> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, MANAGE).await?;
        store::lock(tx.sql(), &scope).await?;
        let (name, body) = validate_template(input)?;
        let exclude = input.id.unwrap_or(0);
        let duplicate = tx
            .sql()
            .query_opt(
                "SELECT 1 FROM core_knowledge_templates \
                 WHERE tenant_id=$1 AND lower(btrim(name))=lower(btrim($2)) AND id<>$3",
                &[&scope.tenant(), &name, &exclude],
            )
            .await?
            .is_some();
        if duplicate {
            return Err(Error::refused(
                "Another template in this workspace already uses that name.",
            ));
        }
        let (tenant, user) = (scope.tenant(), scope.user());
        let target_id = input.id;
        let expected_version = input.version;
        tx.mutate(move |sql| {
            Box::pin(async move {
                if let Some(id) = target_id {
                    let existing = sql
                        .query_opt(
                            &format!("{SELECT_TEMPLATE} WHERE tenant_id=$1 AND id=$2 FOR UPDATE"),
                            &[&tenant, &id],
                        )
                        .await?
                        .as_ref()
                        .map(decode_template)
                        .ok_or(Error::NotFound)?;
                    let expected = expected_version.ok_or_else(|| {
                        Error::refused("Supply the template version to update it.")
                    })?;
                    if existing.version != expected {
                        return Err(Error::stale(existing.version));
                    }
                    let row = sql
                        .query_one(
                            "UPDATE core_knowledge_templates \
                             SET name=$3, body_markdown=$4, version=version+1, updated_at=now() \
                             WHERE tenant_id=$1 AND id=$2 \
                             RETURNING id, name, body_markdown, version, created_by, \
                             to_json(created_at)#>>'{}', to_json(updated_at)#>>'{}'",
                            &[&tenant, &id, &name, &body],
                        )
                        .await?;
                    let saved = decode_template(&row);
                    Ok((
                        saved.clone(),
                        vec![Change {
                            kind: TEMPLATE_RECORD.into(),
                            id,
                            old: json!({"name": existing.name, "version": existing.version}),
                            new: json!({"name": saved.name, "version": saved.version}),
                        }],
                    ))
                } else {
                    let row = sql
                        .query_one(
                            "INSERT INTO core_knowledge_templates(tenant_id, name, body_markdown, created_by) \
                             VALUES ($1, $2, $3, $4) \
                             RETURNING id, name, body_markdown, version, created_by, \
                             to_json(created_at)#>>'{}', to_json(updated_at)#>>'{}'",
                            &[&tenant, &name, &body, &user],
                        )
                        .await?;
                    let saved = decode_template(&row);
                    Ok((
                        saved.clone(),
                        vec![Change {
                            kind: TEMPLATE_RECORD.into(),
                            id: saved.id,
                            old: json!({}),
                            new: json!({"name": saved.name, "version": saved.version}),
                        }],
                    ))
                }
            })
        })
        .await
    }

    pub async fn preview_delete_template(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> Result<Template> {
        let scope = self.fresh(client, scope, MANAGE).await?;
        if id <= 0 {
            return Err(Error::NotFound);
        }
        let found = client
            .query_opt(
                &format!("{SELECT_TEMPLATE} WHERE tenant_id=$1 AND id=$2"),
                &[&scope.tenant(), &id],
            )
            .await?
            .as_ref()
            .map(decode_template)
            .ok_or(Error::NotFound)?;
        if found.version != version {
            return Err(Error::stale(found.version));
        }
        Ok(found)
    }

    pub async fn delete_template(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> Result<()> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, MANAGE).await?;
        store::lock(tx.sql(), &scope).await?;
        let tenant = scope.tenant();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let found = sql
                    .query_opt(
                        &format!("{SELECT_TEMPLATE} WHERE tenant_id=$1 AND id=$2 FOR UPDATE"),
                        &[&tenant, &id],
                    )
                    .await?
                    .as_ref()
                    .map(decode_template)
                    .ok_or(Error::NotFound)?;
                if found.version != version {
                    return Err(Error::stale(found.version));
                }
                sql.execute(
                    "DELETE FROM core_knowledge_templates WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &id],
                )
                .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: TEMPLATE_RECORD.into(),
                        id,
                        old: json!({"name": found.name, "version": found.version}),
                        new: json!({}),
                    }],
                ))
            })
        })
        .await
    }
}
