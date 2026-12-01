//! GitHub release-list settings review and mutation, with disk policy and App
//! identity prepared outside the database transaction (ADR 38).
use super::{app, Saved, REFRESH_MINUTES};
use crate::{
    jobs, release_proof, review::Review, Software, SoftwareError, SoftwareResult, STEP_UP,
};
use bilibi_authz::authorize_operator;
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

#[derive(Deserialize, Serialize)]
struct PreparedGithub {
    watermark: Value,
    policy: std::result::Result<Option<(String, i64)>, String>,
    app: Option<String>,
}

impl Software {
    /// Read disk policy and GitHub App identity outside any database checkout.
    pub(crate) async fn prepare_github(&self, db: &mut Db, scope: &Scope) -> Result<Value> {
        let watermark = {
            let client = db.get().await?;
            authorize_operator(&**client, scope, crate::MANAGE).await?;
            jobs::watermark(&**client).await?
        };
        db.release();
        let paths = self.paths.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            let policy = paths
                .as_ref()
                .map(release_proof::Policy::load)
                .transpose()
                .map(|p| p.map(|p| (p.repository, p.repository_id)));
            let app = app::load(paths.as_ref())
                .ok()
                .flatten()
                .map(|app| app.client_id);
            PreparedGithub {
                watermark,
                policy,
                app,
            }
        })
        .await
        .map_err(|_| Error::Internal)?;
        serde_json::to_value(prepared).map_err(|_| Error::Internal)
    }

    /// What changing GitHub release-list access would do, using disk facts
    /// prepared outside the transaction.
    pub(crate) async fn review_github_prepared(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &Value,
        prepared: Option<&Value>,
    ) -> SoftwareResult<Review> {
        authorize_operator(client, scope, crate::MANAGE).await?;
        let prepared: PreparedGithub = match prepared {
            Some(value) => serde_json::from_value(value.clone()).map_err(|_| Error::Internal)?,
            None => return Err(Error::Internal.into()),
        };
        if jobs::watermark(client).await? != prepared.watermark {
            return Err(SoftwareError::field(
                "github",
                "The release or trust settings changed, review again.",
            ));
        }
        let policy = prepared.policy.map_err(Error::refused)?;
        let refresh_minutes = self.github_refresh_minutes(client).await?;
        let saved = Saved {
            repository: policy.as_ref().map(|(repo, _)| repo.clone()),
            repository_id: policy.as_ref().map(|(_, id)| *id),
            refresh_minutes,
            app: prepared.app,
        };
        github_review(input, &saved)
    }

    pub(crate) async fn github_in_prepared(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &Value,
        prepared: Option<&Value>,
    ) -> SoftwareResult<Value> {
        authorize_operator(tx.sql(), scope, crate::MANAGE).await?;
        let review = self
            .review_github_prepared(tx.sql(), scope, input, prepared)
            .await?;
        self.step_up.require(scope, STEP_UP, &review.target).await?;
        apply_github(tx, &self.settings, scope, input).await?;
        Ok(
            json!({"review": review.facts, "github": {"repository": review.facts["repository"], "repository_id": review.facts["repository_id"]}}),
        )
    }
}

fn github_review(input: &Value, saved: &Saved) -> SoftwareResult<Review> {
    let object = input.as_object().ok_or_else(|| {
        SoftwareError::field("github", "Give the GitHub release-list settings to review.")
    })?;
    let allowed = ["refresh_minutes"];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(SoftwareError::field(
            "github",
            "GitHub release access accepts only the check interval; servers do not accept GitHub tokens.",
        ));
    }
    let repository = &saved.repository;
    let refresh_minutes = match input.get("refresh_minutes") {
        Some(value) => value
            .as_i64()
            .filter(|minutes| (1..=1440).contains(minutes))
            .ok_or_else(|| {
                SoftwareError::field(
                    "refresh_minutes",
                    "Enter how many minutes to wait between GitHub checks, from 1 to 1440. 15 checks about four times an hour.",
                )
            })?,
        None => saved.refresh_minutes,
    };
    let repository_text = repository.clone().unwrap_or_else(|| "no repository".into());
    let summary = format!("Check GitHub for {repository_text} every {refresh_minutes} minutes");
    let notes = vec![
        "Private GitHub access uses a short-lived read token minted by this server's GitHub App; public access is anonymous. No person's login or hand-made token is accepted.".into(),
        format!("The release list is checked at most every {refresh_minutes} minutes, and when you choose Refresh."),
    ];
    let request = json!({
        "refresh_minutes": refresh_minutes,
    });
    Ok(Review {
        target: summary.clone(),
        request,
        facts: json!({
            "summary": summary,
            "repository": repository,
            "repository_id": saved.repository_id,
            "refresh_minutes": refresh_minutes,
            "notes": notes,
            "step_up": [STEP_UP],
        }),
        switch: "auto".into(),
    })
}

async fn apply_github(
    tx: &mut MutationTransaction<'_>,
    settings: &Settings,
    scope: &Scope,
    input: &Value,
) -> SoftwareResult<()> {
    if let Some(minutes) = input.get("refresh_minutes").and_then(Value::as_i64) {
        settings
            .put(tx, scope, Target::Global, REFRESH_MINUTES, json!(minutes))
            .await?;
    }
    Ok(())
}
