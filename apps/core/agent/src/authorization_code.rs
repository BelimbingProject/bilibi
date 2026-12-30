use super::*;

impl AgentAccess {
    pub async fn authorization_request(
        &self,
        db: &mut Db,
        params: &AuthorizeParams,
        resource: &str,
    ) -> std::result::Result<AuthorizationRequest, OAuthError> {
        let metadata = self.client_metadata(db, &params.client_id).await?;
        oauth_client::request(&metadata, params, resource)
    }
    /// Creates a person-owned MCP grant only after explicit browser consent,
    /// returning the one-time authorization code for the registered callback.
    pub async fn authorize(
        &self,
        db: &mut Db,
        scope: &Scope,
        params: &AuthorizeParams,
        resource: &str,
    ) -> std::result::Result<String, OAuthError> {
        self.authorize_reviewed(db, scope, params, resource, None, &[])
            .await
    }
    /// Keep the app's currently declared facts equal to what the person saw.
    pub(crate) async fn authorize_reviewed(
        &self,
        db: &mut Db,
        scope: &Scope,
        params: &AuthorizeParams,
        resource: &str,
        reviewed: Option<&AuthorizationRequest>,
        replace: &[i64],
    ) -> std::result::Result<String, OAuthError> {
        let result = self
            .issue_code(db, scope, params, resource, reviewed, replace)
            .await;
        if let Err(error) = &result {
            let (who, trail) = (Who::Person(scope), Trail::default());
            self.record_refused(
                db,
                connect_log::APPROVE,
                who,
                &params.client_id,
                trail,
                error,
            )
            .await;
        }
        result
    }
    async fn issue_code(
        &self,
        db: &mut Db,
        scope: &Scope,
        params: &AuthorizeParams,
        resource: &str,
        reviewed: Option<&AuthorizationRequest>,
        replace: &[i64],
    ) -> std::result::Result<String, OAuthError> {
        self_service(scope)?;
        let request = self.authorization_request(db, params, resource).await?;
        if reviewed.is_some_and(|reviewed| reviewed != &request) {
            return Err(OAuthError::InvalidRequest);
        }
        self.step_up
            .require(
                scope,
                STEP_UP_APPROVE,
                &format!("oauth_client:{}", request.client_id),
            )
            .await?;
        let browser = {
            let client = db.get().await?;
            self.sessions.client(&**client, scope).await?
        };
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("agent_access.connection.authorize"),
            )
            .await?;
        let (tenant, user) = (scope.tenant(), scope.user());
        let resource = resource.to_owned();
        // Serialize the same PKCE approval, then take its code rows before
        // the browser session. Account-wide revocation takes all pending code
        // rows before sessions in the same order.
        let request_lock = format!(
            "{tenant}\u{1f}{user}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
            request.client_id, request.redirect_uri, resource, request.code_challenge
        );
        tx.sql()
            .query_one(
                "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
                &[&request_lock],
            )
            .await?;
        tx.sql()
            .query(
                "SELECT id FROM core_agent_authorization_codes WHERE tenant_id=$1 AND user_id=$2 AND client_id=$3 AND redirect_uri=$4 AND resource=$5 AND code_challenge=$6 AND connection_id IS NULL AND used_at IS NULL AND expires_at>now() ORDER BY id FOR UPDATE",
                &[&tenant,&user,&request.client_id,&request.redirect_uri,&resource,&request.code_challenge],
            )
            .await?;
        self.sessions.hold_current(tx.sql(), scope).await?;
        let code_seconds = self
            .settings
            .get_global(tx.sql(), AUTHORIZATION_CODE_SECONDS)
            .await?
            .as_f64()
            .ok_or(Error::Invalid)?;
        let code = secrets::secret()?;
        let code_hash = secrets::digest(&code);
        let identity = if browser.authority.is_portable() {
            self.users
                .portable_identity_of(tx.sql(), tenant, user)
                .await?
        } else {
            None
        };
        let organisation = scope.actor().organisation().map(OrganisationId::get);
        let person = scope.actor().person().map(PersonId::get);
        let sign_in_link = self.users.sign_in_link(tx.sql(), scope).await?;
        let replace = replace.to_vec();
        let enabled_session = browser.id.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                // The later approval expires the earlier code before
                // publishing its replacement.
                let replaced = sql.query(
                    "UPDATE core_agent_authorization_codes SET expires_at=now() WHERE tenant_id=$1 AND user_id=$2 AND client_id=$3 AND redirect_uri=$4 AND resource=$5 AND code_challenge=$6 AND connection_id IS NULL AND used_at IS NULL AND expires_at>now() RETURNING id",
                    &[&tenant,&user,&request.client_id,&request.redirect_uri,&resource,&request.code_challenge],
                ).await?;
                let auth = sql.query_one(
                    "INSERT INTO core_agent_authorization_codes(connection_id,code_hash,code_challenge,redirect_uri,expires_at,tenant_id,user_id,identity_id,organisation_id,person_id,agent_id,client_id,resource,oauth_scope,approved_client,replace_connection_ids,enabled_session_id,sign_in_link_id) VALUES(NULL,$1,$2,$3,now()+make_interval(secs => $4::double precision),$5,$6,$16,$7,$8,$9,$10,$11,$12,$13,$14,$15,$17) RETURNING id,expires_at::text",
                    &[&code_hash,&request.code_challenge,&request.redirect_uri,&code_seconds,&tenant,&user,&organisation,&person,&request.client_name,&request.client_id,&resource,&OAUTH_SCOPE,&browser.name,&replace,&enabled_session,&identity,&sign_in_link],
                ).await?;
                let mut changes = replaced
                    .iter()
                    .map(|row| change("agent_authorization_code", row.get(0), json!({"live":true}), json!({"live":false,"reason":"replaced by later approval"})))
                    .collect::<Vec<_>>();
                changes.push(change("agent_authorization_code", auth.get(0), json!({}), json!({"agent_id":request.client_name,"client_id":request.client_id,"resource":resource,"oauth_scope":OAUTH_SCOPE,"approved_client":browser.name,"redirect_uri":request.redirect_uri,"expires_at":auth.get::<_,String>(1)})));
                Ok(((), changes))
            })
        })
        .await?;
        tx.commit().await?;
        Ok(code)
    }
    /// Redeems a short-lived code once, bound to client, callback, resource and
    /// the S256 verifier. A second redemption revokes the whole connection.
    pub async fn exchange_code(
        &self,
        db: &mut Db,
        params: &CodeExchange,
        resource: &str,
    ) -> std::result::Result<TokenResponse, OAuthError> {
        self.exchange_code_from(db, params, resource, None).await
    }
    /// `exchange_code` for a host that observed the transport client: its
    /// label is recorded on the action audit.
    pub async fn exchange_code_from(
        &self,
        db: &mut Db,
        params: &CodeExchange,
        resource: &str,
        client_identity: Option<&ClientIdentity>,
    ) -> std::result::Result<TokenResponse, OAuthError> {
        let mut trail = Trail::default();
        let result = self
            .redeem_code(db, params, resource, client_identity, &mut trail)
            .await;
        if let Err(error) = &result {
            let who = Who::Nobody;
            self.record_refused(
                db,
                connect_log::CODE_EXCHANGE,
                who,
                &params.client_id,
                trail,
                error,
            )
            .await;
        }
        result
    }
    async fn redeem_code(
        &self,
        db: &mut Db,
        params: &CodeExchange,
        resource: &str,
        client_identity: Option<&ClientIdentity>,
        trail: &mut Trail,
    ) -> std::result::Result<TokenResponse, OAuthError> {
        if !secret_shaped(&params.code) {
            return Err(trail.refuse(OAuthError::InvalidGrant, "the code is malformed"));
        }
        loop {
            let client = db.get_mut().await?;
            let found = client
                .query_opt(
                    "SELECT id,connection_id,tenant_id,user_id,identity_id,organisation_id,person_id,agent_id,client_id,resource,oauth_scope,approved_client,replace_connection_ids,enabled_session_id,sign_in_link_id FROM core_agent_authorization_codes WHERE code_hash=$1",
                    &[&secrets::digest(&params.code)],
                )
                .await?
                .ok_or_else(|| trail.refuse(OAuthError::InvalidGrant, "the code is unknown"))?;
            let code_id: i64 = found.get("id");
            trail.account(
                found.get("tenant_id"),
                found.get("user_id"),
                found.get("connection_id"),
            );
            if let Some(connection_id) = found.get::<_, Option<i64>>("connection_id") {
                // A spent code keeps its connection binding so replay can end
                // the whole grant. Lock the parent before the child as every
                // other token path does.
                let unlocked = self.connection(&**client, connection_id, false).await?;
                // This branch only refuses or ends the connection, so what it
                // commits is never recorded as tokens issued.
                let mut context = unlocked.agent_context(connect_log::CONNECTION_END);
                context.client_identity = client_identity.map(|client| client.as_str().to_owned());
                let mut tx = self.mutations.begin(&mut *client, context).await?;
                let connection = self.connection(tx.sql(), connection_id, true).await?;
                let auth = match tx.sql().query_opt(
                    "SELECT code_challenge,redirect_uri,expires_at>now() AS live,used_at IS NOT NULL AS used FROM core_agent_authorization_codes WHERE id=$1 FOR UPDATE",
                    &[&code_id],
                ).await? {
                    Some(auth) => auth,
                    None => {
                        tx.rollback().await?;
                        return Err(trail.refuse(OAuthError::InvalidGrant, "the code is unknown"));
                    }
                };
                let mismatch = code_mismatch(
                    params,
                    resource,
                    &connection.client_id,
                    connection.resource.as_deref().unwrap_or_default(),
                    &auth,
                );
                if let Some(why) = mismatch {
                    tx.rollback().await?;
                    return Err(trail.refuse(OAuthError::InvalidGrant, why));
                }
                if auth.get::<_, bool>("used") && connection.live {
                    let cancelled = self
                        .revoke_connection(&mut tx, &connection, "security_event")
                        .await?;
                    tx.commit().await?;
                    self.notify_confirmations(cancelled);
                    return Err(trail.refuse(
                        OAuthError::InvalidGrant,
                        "the code was used twice, so the connection was ended",
                    ));
                }
                tx.rollback().await?;
                return Err(trail.refuse(OAuthError::InvalidGrant, "the code was already used"));
            }

            let pending = PendingAuthorization::from_row(&found);
            let mut context = pending.agent_context("agent_access.code.exchange");
            context.client_identity = client_identity.map(|client| client.as_str().to_owned());
            let mut tx = self.mutations.begin(&mut *client, context).await?;
            let auth = match tx.sql().query_opt(
                "SELECT id,connection_id,tenant_id,user_id,identity_id,organisation_id,person_id,agent_id,client_id,resource,oauth_scope,approved_client,replace_connection_ids,enabled_session_id,sign_in_link_id,code_challenge,redirect_uri,expires_at>now() AS live,used_at IS NOT NULL AS used FROM core_agent_authorization_codes WHERE id=$1 FOR UPDATE",
                &[&code_id],
            ).await? {
                Some(auth) => auth,
                None => {
                    tx.rollback().await?;
                    return Err(trail.refuse(OAuthError::InvalidGrant, "the code is unknown"));
                }
            };
            // A concurrent redemption may have activated the receipt while we
            // waited. Restart so replay follows connection-before-code locks.
            if auth.get::<_, Option<i64>>("connection_id").is_some() {
                tx.rollback().await?;
                continue;
            }
            let pending = PendingAuthorization::from_row(&auth);
            let mismatch = code_mismatch(
                params,
                resource,
                &pending.client_id,
                &pending.resource,
                &auth,
            )
            .or_else(|| {
                auth.get::<_, bool>("used")
                    .then_some("the code was already used")
            });
            if let Some(why) = mismatch {
                tx.rollback().await?;
                return Err(trail.refuse(OAuthError::InvalidGrant, why));
            }
            let tenant = pending.tenant;
            let user = pending.user;
            let identity = pending.identity;
            let agent_id = pending.agent_id.clone();
            let client_id = pending.client_id.clone();
            let resource = pending.resource.clone();
            let oauth_scope = pending.oauth_scope.clone();
            let approved_client = pending.approved_client.clone();
            let enabled_session = pending.enabled_session.clone();
            let organisation = pending.organisation;
            let person = pending.person;
            let sign_in_link = pending.sign_in_link;
            let replace = pending.replace.clone();
            let (connection_id, cancelled) = tx.mutate(move |sql| {
                Box::pin(async move {
                    let (mut changes, cancelled, level) =
                        replace_connections(sql, tenant, user, identity, &agent_id, &replace).await?;
                    let handle = crate::chat::allocate_handle_in(sql, tenant, user, identity, &agent_id).await?;
                    let row = sql.query_one(
                        "INSERT INTO core_agent_connections(tenant_id,user_id,identity_id,organisation_id,person_id,agent_id,handle,client_id,resource,oauth_scope,expires_at,approved_client,enabled_session_id,permission_level,sign_in_link_id) VALUES($1,$2,$11,$3,$4,$5,$12,$6,$7,$8,'infinity',$9,$10,$14,$13) RETURNING id",
                        &[&tenant,&user,&organisation,&person,&agent_id,&client_id,&resource,&oauth_scope,&approved_client,&enabled_session,&identity,&handle,&sign_in_link,&level.code()],
                    ).await?;
                    let connection_id: i64 = row.get(0);
                    sql.execute(
                        "UPDATE core_agent_authorization_codes SET connection_id=$2,used_at=now() WHERE id=$1",
                        &[&code_id,&connection_id],
                    ).await?;
                    changes.extend([
                        change("agent_connection", connection_id, json!({}), json!({"agent_id":agent_id,"client_id":client_id,"resource":resource,"oauth_scope":oauth_scope,"approved_client":approved_client,"enabled":true,"session_bound":true})),
                        change("agent_authorization_code", code_id, json!({"used":false}), json!({"used":true,"connection_id":connection_id})),
                    ]);
                    Ok(((connection_id, cancelled), changes))
                })
            }).await?;
            let connection = self.connection(tx.sql(), connection_id, true).await?;
            self.live(tx.sql(), &connection)
                .await
                .map_err(|error| trail.refuse(error, ACCOUNT_GONE))?;
            let tokens = self.issue(&mut tx, &connection).await?;
            let recipients = self
                .connection_owner_recipients(tx.sql(), tenant, user, identity)
                .await?;
            tx.commit().await?;
            self.notify_confirmations(cancelled);
            self.notify_recipients(recipients);
            return Ok(tokens);
        }
    }
}
