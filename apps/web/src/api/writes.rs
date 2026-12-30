//! The `/api/v1` plan, commit and bulk upload endpoints.
use super::*;

pub(super) async fn plan(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
    let mut targets = Vec::new();
    let mut named = vec!["plan".to_owned()];
    let mut setup = None;
    let result = async {
        let mut fields = fields?;
        let operations = operations(fields.remove("operations").ok_or_else(invalid_request)?)?;
        let tenant = setup_tenant(&mut fields)?;
        setup = tenant;
        targets = planned_targets(&app, &operations, None);
        named = keys(&operations);
        let authority = Grant {
            records: &app.api.records,
            access: &app.api.access,
            claims: &agent.claims,
            trace: &agent.trace,
        };
        let tenant_setup = tenant.map(|tenant| app.api.plans.tenant_setup(&authority, tenant));
        let authority: &dyn PlanAuthority = match &tenant_setup {
            Some(tenant_setup) => tenant_setup,
            None => &authority,
        };
        let planned = match fields.get("request_key") {
            Some(key) => {
                let key = key.as_str().ok_or_else(invalid_request)?;
                async {
                    let scope = match tenant {
                        Some(tenant) => {
                            app.api
                                .plans
                                .seal_tenant_setup(db, &agent.scope, tenant)
                                .await?
                        }
                        None => agent.scope.clone(),
                    };
                    app.api
                        .plans
                        .recheck(db, &scope, authority, &operations, key)
                        .await
                }
                .await
            }
            None => {
                app.api
                    .plans
                    .preview_for_door(db, authority, &operations)
                    .await
            }
        };
        let planned = planned.map_err(|error| match error {
            bilibi_base::agent_api::Error::Forbidden
            | bilibi_base::agent_api::Error::Backend(Error::Forbidden)
                if tenant.is_some() =>
            {
                refusal(
                    StatusCode::FORBIDDEN,
                    bilibi_base::agent_api::MissingCapability::for_tenant_setup().door_error_json(),
                )
            }
            other => api_error(other),
        });
        match planned {
            Ok(answer) => Ok(answer),
            Err(refused) => {
                Err(guided_single(db, &app, &agent.scope, tenant, &operations, refused).await)
            }
        }
    }
    .await;
    let operation = if result.as_ref().is_ok_and(is_receipt) {
        targets.clear();
        setup = None;
        "agent_api.receipt"
    } else {
        "agent_api.plan"
    };
    let result = with_record_urls(&app, named_setup_tenant(result, setup));
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    agent
        .answer(db, &named, Some(operation.into()), targets, result)
        .await
}

pub(super) async fn commit(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
    let mut targets = Vec::new();
    let mut named = vec!["commit".to_owned()];
    let mut setup = None;
    let result = async {
        let mut fields = fields?;
        let operations = operations(fields.remove("operations").ok_or_else(invalid_request)?)?;
        named = keys(&operations);
        use bilibi_base::agent_api::ChatTransport as _;
        if let Some(message) = headers
            .get(bilibi_base::agent_api::CHAT_MESSAGE_ID_HEADER)
            .and_then(|value| value.to_str().ok())
        {
            agent
                .access
                .check_chat_commit(db, &agent.scope, message)
                .await
                .map_err(chat_error)?;
        }
        // The account holder's step-up code, sent after a `step_up_required`.
        let scope = match fields.remove("step_up_code") {
            None => agent.scope.clone(),
            Some(Value::String(step_up)) => agent.scope.clone().presenting_step_up(&step_up),
            Some(_) => return Err(invalid_request()),
        };
        let tenant = setup_tenant(&mut fields)?;
        setup = tenant;
        let request_key = fields.remove("request_key");
        let key = request_key
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or_default();
        let review = match fields.remove("without_review") {
            None | Some(Value::Bool(false)) => {
                bilibi_base::agent_api::plans::CommitReview::Standard
            }
            Some(Value::Bool(true)) => bilibi_base::agent_api::plans::CommitReview::WithoutReview,
            Some(_) => return Err(invalid_request()),
        };
        if !fields.is_empty() {
            return Err(invalid_request());
        }
        let authority = Grant {
            records: &app.api.records,
            access: &app.api.access,
            claims: &agent.claims,
            trace: &agent.trace,
        };
        let committed = match tenant {
            Some(tenant) => match app
                .api
                .plans
                .seal_tenant_setup_for_door(db, &scope, tenant)
                .await
            {
                Ok(scope) => {
                    let authority = app.api.plans.tenant_setup(&authority, tenant);
                    app.api
                        .plans
                        .commit_with_review_for_door(
                            db,
                            &scope,
                            &authority,
                            &operations,
                            review,
                            key,
                        )
                        .await
                }
                Err(error) => Err(error),
            },
            None => {
                app.api
                    .plans
                    .commit_with_review_for_door(db, &scope, &authority, &operations, review, key)
                    .await
            }
        };
        if let Ok(answer) = &committed {
            if !is_receipt(answer) {
                targets = planned_targets(&app, &operations, Some(answer));
            }
        }
        match committed {
            Ok(answer) => Ok(answer),
            Err(bilibi_base::agent_api::DoorError::Other(
                bilibi_base::agent_api::Error::Backend(Error::StepUpRequired { operation, reason }),
            )) => {
                let mut body = bilibi_base::step_up::refusal(operation, reason);
                attach_step_up_link(db, &app, &scope, &operations, &mut body).await;
                Err(refusal(StatusCode::FORBIDDEN, body))
            }
            Err(error) => {
                let unknown_outcome = matches!(
                    error,
                    bilibi_base::agent_api::DoorError::Other(
                        bilibi_base::agent_api::Error::Backend(Error::UnrecoveredTransaction(_))
                    )
                );
                let mut refused = door_error(error);
                if let Some(object) = refused.body.as_object_mut() {
                    if unknown_outcome {
                        object.insert("write_outcome".into(), json!("unknown"));
                        object.insert(
                            "next_step".into(),
                            json!(bilibi_base::agent_api::UNKNOWN_COMMIT_GUIDANCE),
                        );
                    } else {
                        object.insert("committed".into(), json!(false));
                        object.insert("write_outcome".into(), json!("rolled_back"));
                    }
                }
                Err(guided_single(db, &app, &scope, tenant, &operations, refused).await)
            }
        }
    }
    .await;
    let operation = if result.as_ref().is_ok_and(is_receipt) {
        setup = None;
        "agent_api.receipt"
    } else {
        "agent_api.commit"
    };
    let result = with_record_urls(&app, named_setup_tenant(result, setup));
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    agent
        .answer(db, &named, Some(operation.into()), targets, result)
        .await
}

/// Bearer-authenticated raw CSV or JSONL upload for large imports above the
/// 1 MiB plan payload bound (ADR 39). Respects ADR 37: `start=true` (real
/// write) requires **Save without asking me**, whereas draft uploads and
/// `dry_run=true` checks write zero business records.
pub(super) async fn bulk_upload(State(app): State<App>, request: Request) -> Response {
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let uri = request.uri().clone();
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let result = async {
        let Query(query) =
            Query::<HashMap<String, String>>::try_from_uri(&uri).map_err(|_| invalid_request())?;
        let record_type = query
            .get("record_type")
            .map(String::as_str)
            .filter(|v| !v.is_empty())
            .ok_or_else(invalid_request)?;
        let file_name = query
            .get("file_name")
            .map(String::as_str)
            .filter(|v| !v.is_empty());
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        let format = match query.get("format").map(String::as_str) {
            Some("csv") => bilibi_base::bulk_data::Format::Csv,
            Some("jsonl") => bilibi_base::bulk_data::Format::Jsonl,
            Some(_) => return Err(invalid_request()),
            None if content_type.contains("ndjson")
                || content_type.contains("jsonl")
                || file_name.is_some_and(|n| n.to_ascii_lowercase().ends_with(".jsonl")) =>
            {
                bilibi_base::bulk_data::Format::Jsonl
            }
            None => bilibi_base::bulk_data::Format::Csv,
        };
        let flag = |key: &str| -> std::result::Result<bool, Refusal> {
            match query.get(key).map(String::as_str) {
                None | Some("false") => Ok(false),
                Some("true") => Ok(true),
                Some(_) => Err(invalid_request()),
            }
        };
        let start = flag("start")?;
        let dry_run = flag("dry_run")?;
        let start_immediately = start || dry_run;
        if start && !dry_run {
            let auto_save = agent
                .scope
                .agent()
                .is_some_and(|facet| facet.permission().skips_review());
            if !auto_save {
                return Err(refusal(
                    StatusCode::FORBIDDEN,
                    json!({
                        "error": "review_required",
                        "message": "Starting an import directly requires Save without asking me. Upload as a draft (omit start=true) and plan base.bulk_data.import.start, or turn on Save without asking me.",
                        "settings_url": format!("{}/settings/ai-connections", app.origin.trim_end_matches('/')),
                    }),
                ));
            }
        }
        let duplicates = match query.get("duplicates").map(String::as_str) {
            None => None,
            Some("skip") => Some(bilibi_base::bulk_data::Policy::Skip),
            Some("update") => Some(bilibi_base::bulk_data::Policy::Update),
            Some("create") => Some(bilibi_base::bulk_data::Policy::Create),
            Some(_) => return Err(invalid_request()),
        };
        let source_key = query.get("source_key").cloned();
        let company = query
            .get("company_id")
            .map(|id| id.parse::<i64>().map_err(|_| invalid_request()))
            .transpose()?;
        let default_name = match format {
            bilibi_base::bulk_data::Format::Csv => "import.csv",
            bilibi_base::bulk_data::Format::Jsonl => "import.jsonl",
        };
        db.release();
        let bytes = axum::body::to_bytes(
            request.into_body(),
            usize::try_from(bilibi_ui::upload::MAX_FILE_SIZE).unwrap_or(usize::MAX),
        )
            .await
            .map_err(|_| {
                refusal(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({"error": "payload_too_large"}),
                )
            })?;
        let authority = Grant {
            records: &app.api.records,
            access: &app.api.access,
            claims: &agent.claims,
            trace: &agent.trace,
        };
        let uploaded = app
            .api
            .bulk_data
            .upload_raw(
                db,
                &agent.scope,
                bilibi_base::bulk_data::UploadOptions {
                    record_type,
                    format,
                    file_name: file_name.unwrap_or(default_name),
                    start_immediately,
                    dry_run,
                    duplicates,
                    source_key,
                    company,
                },
                &bytes,
                Some(&authority),
            )
            .await
            .map_err(|err| match err {
                Error::NotFound => error(StatusCode::NOT_FOUND, "not_found"),
                Error::Forbidden => error(StatusCode::FORBIDDEN, "forbidden"),
                Error::Unauthorized => error(StatusCode::UNAUTHORIZED, "invalid_token"),
                Error::Refused(why) if why == "ai_tenant_off" => tenant_off_refusal(),
                other => unavailable(&other),
            })?;
        match uploaded {
            Ok(run) => {
                let label = app.api.bulk_data.label(&run.record_type);
                let mut answer = run.json(label);
                answer["url"] = json!(format!(
                    "{}/imports/{}",
                    app.origin.trim_end_matches('/'),
                    run.id
                ));
                Ok(json!({"result": answer}))
            }
            Err(message) => Err(refusal(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"error": "invalid_input", "message": message}),
            )),
        }
    }
    .await;
    agent
        .answer(
            db,
            &["base.bulk_data.import.upload"],
            Some("base.bulk_data.import.upload".into()),
            Vec::new(),
            result,
        )
        .await
}
