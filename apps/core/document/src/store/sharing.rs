use super::*;
use crate::ShareInput;

impl Store<'_> {
    /// Checks a share and returns when the grant ends (`end_of` its `until`)
    /// and the document it is on. A sharer never changes their own
    /// grant, never gives more than their own grant holds (download, manage,
    /// or a later end), and changes the creator's grant only as the creator.
    async fn check_share(
        &self,
        on: On<'_>,
        scope: &Scope,
        id: i64,
        input: &ShareInput,
    ) -> WriteResult<(Document, Option<Timestamp>)> {
        let document = self.editable(on, scope, id, None, MANAGE).await?;
        if input.email && scope.principal().is_some() {
            return Err(WriteError::field(
                "email",
                "a system principal cannot email document links",
            ));
        }
        let client = on.client();
        let own = match own_grant(client, scope, id).await? {
            Some(own) if own.can_share => own,
            _ => return Err(WriteError::Forbidden),
        };
        if !(input.user_id > 0 && self.active_account(client, scope, input.user_id).await?) {
            return Err(WriteError::field(
                "user_id",
                "is not an active account you can share with",
            ));
        }
        if input.user_id == scope.user() {
            return Err(WriteError::field(
                "user_id",
                "is you: ask another person who can share to change your own access",
            ));
        }
        if document.created_by > 0
            && input.user_id == document.created_by
            && scope.user() != document.created_by
        {
            return Err(WriteError::field(
                "user_id",
                "created this document: only they can change their own access",
            ));
        }
        if input.can_download && !own.can_download {
            return Err(WriteError::field(
                "can_download",
                "cannot be given: your own access does not include downloading",
            ));
        }
        if input.can_manage && !own.can_manage {
            return Err(WriteError::field(
                "can_manage",
                "cannot be given: your own access does not include managing",
            ));
        }
        let expires_at = match input.until {
            None => None,
            Some(day) => {
                let held = client
                    .query_opt(
                        "SELECT expires_at FROM core_document_access WHERE tenant_id=$1 AND document_id=$2 AND user_id=$3",
                        &[&scope.tenant(), &id, &input.user_id],
                    )
                    .await?
                    .and_then(|row| row.get::<_, Option<SystemTime>>(0))
                    .map(time)
                    .transpose()?;
                let held = [held, own.expires_at];
                Some(end_of(client, scope, document.company_id, day, &held).await?)
            }
        };
        if let Some(own_end) = own.expires_at {
            if expires_at.is_none_or(|end| end > own_end) {
                return Err(WriteError::field(
                    "until",
                    "must be no later than the day your own access ends",
                ));
            }
        }
        Ok((document, expires_at))
    }

    pub(crate) async fn preview_share(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        input: &ShareInput,
    ) -> WriteResult<AccessGrant> {
        let (_, expires_at) = self
            .check_share(On::Preview(client), scope, id, input)
            .await?;
        Ok(AccessGrant {
            id: 0,
            user_id: input.user_id,
            can_view: true,
            can_download: input.can_download,
            can_manage: input.can_manage,
            can_share: input.can_share,
            expires_at,
        })
    }

    /// Returns the grant and the document it is on.
    pub(crate) async fn share(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        input: &ShareInput,
    ) -> WriteResult<(AccessGrant, Document)> {
        let (document, expires_at) = self
            .check_share(On::Commit(tx.sql()), scope, id, input)
            .await?;
        let tenant = scope.tenant();
        let filer = Filer::of(scope);
        let input = *input;
        let grant = tx.mutate(move |sql| Box::pin(async move {
            let before = sql.query_opt(
                "SELECT id,can_view,can_download,can_manage,can_share,expires_at FROM core_document_access WHERE tenant_id=$1 AND document_id=$2 AND user_id=$3 FOR UPDATE",
                &[&tenant,&id,&input.user_id],
            ).await?;
            let row = sql.query_one(
                "INSERT INTO core_document_access(tenant_id,document_id,user_id,can_view,can_download,can_manage,can_share,expires_at,granted_by,granted_by_principal) VALUES($1,$2,$3,true,$4,$5,$6,$7,$8,$9) ON CONFLICT(tenant_id,document_id,user_id) DO UPDATE SET can_view=true,can_download=EXCLUDED.can_download,can_manage=EXCLUDED.can_manage,can_share=EXCLUDED.can_share,expires_at=EXCLUDED.expires_at,granted_by=EXCLUDED.granted_by,granted_by_principal=EXCLUDED.granted_by_principal,granted_at=now() RETURNING id,user_id,can_view,can_download,can_manage,can_share,expires_at",
                &[&tenant,&id,&input.user_id,&input.can_download,&input.can_manage,&input.can_share,&expires_at.map(SystemTime::from),&filer.user,&filer.principal],
            ).await?;
            let grant = grant(&row)?;
            let old = before.map(|row| json!({"document_id":id,"user_id":input.user_id,"view":row.get::<_,bool>(1),"download":row.get::<_,bool>(2),"manage":row.get::<_,bool>(3),"share":row.get::<_,bool>(4),"expires_at":row.get::<_,Option<SystemTime>>(5).and_then(|t| time(t).ok()).map(|t| t.to_string())})).unwrap_or_else(|| json!({}));
            let change = Change { kind: crate::ACCESS_RECORD.into(), id: grant.id, old, new: json!({"document_id":id,"user_id":grant.user_id,"view":grant.can_view,"download":grant.can_download,"manage":grant.can_manage,"share":grant.can_share,"expires_at":grant.expires_at.map(|t| t.to_string())}) };
            Ok((grant, vec![change]))
        })).await.map_err(write_error)?;
        Ok((grant, document))
    }

    pub(crate) async fn unshare(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        grant: i64,
    ) -> WriteResult<()> {
        let document = self
            .editable(On::Commit(tx.sql()), scope, id, None, MANAGE)
            .await?;
        if !permission(tx.sql(), scope, id, "share").await? {
            return Err(WriteError::Forbidden);
        }
        // The grantee's reminder task goes before their access does.
        let grantee: i64 = tx
            .sql()
            .query_opt(
                "SELECT user_id FROM core_document_access WHERE tenant_id=$1 AND document_id=$2 AND id=$3",
                &[&scope.tenant(), &id, &grant],
            )
            .await
            .map_err(Error::from)?
            .ok_or(WriteError::NotFound)?
            .get(0);
        // Only the creator removes the creator's access.
        if document.created_by > 0
            && grantee == document.created_by
            && scope.user() != document.created_by
        {
            return Err(WriteError::Forbidden);
        }
        if grantee != scope.user() {
            self.drop_reminder_of(tx, scope, &document, grantee).await?;
        }
        let tenant = scope.tenant();
        let actor = scope.user();
        tx.mutate(move |sql| Box::pin(async move {
            let row = sql.query_opt(
                "SELECT user_id,can_view,can_download,can_manage,can_share FROM core_document_access WHERE tenant_id=$1 AND document_id=$2 AND id=$3 FOR UPDATE",
                &[&tenant,&id,&grant],
            ).await?.ok_or(Error::NotFound)?;
            if row.get::<_,i64>(0) == actor {
                return Err(Error::Forbidden);
            }
            sql.execute("DELETE FROM core_document_access WHERE tenant_id=$1 AND id=$2", &[&tenant,&grant]).await?;
            let change = Change { kind: crate::ACCESS_RECORD.into(), id: grant, old: json!({"document_id":id,"user_id":row.get::<_,i64>(0),"view":row.get::<_,bool>(1),"download":row.get::<_,bool>(2),"manage":row.get::<_,bool>(3),"share":row.get::<_,bool>(4)}), new: json!({}) };
            Ok(((), vec![change]))
        })).await.map_err(write_error)
    }

    pub(crate) async fn preview_unshare(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        grant: i64,
    ) -> WriteResult<AccessGrant> {
        let document = self
            .editable(On::Preview(client), scope, id, None, MANAGE)
            .await?;
        if !permission(client, scope, id, "share").await? {
            return Err(WriteError::Forbidden);
        }
        let row = client.query_opt(
            "SELECT id,user_id,can_view,can_download,can_manage,can_share,expires_at FROM core_document_access WHERE tenant_id=$1 AND document_id=$2 AND id=$3",
            &[&scope.tenant(),&id,&grant],
        ).await?.ok_or(WriteError::NotFound)?;
        let result = super::grant(&row)?;
        // Nobody removes their own access; only the creator removes theirs.
        if result.user_id == scope.user()
            || (document.created_by > 0
                && result.user_id == document.created_by
                && scope.user() != document.created_by)
        {
            return Err(WriteError::Forbidden);
        }
        Ok(result)
    }
}
