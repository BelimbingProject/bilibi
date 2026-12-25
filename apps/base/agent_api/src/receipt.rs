//! One receipt per plan, or per batch of a review. The plan holds no input
//! values. The commit locks the receipt before running owners and fills it
//! before the same transaction commits, including after a simulation rollback.
use crate::{
    plans::{binding, PlanIdentity, PlannedOperation, Plans},
    review_batches::ReviewCommit,
    Error, Result,
};
use bilibi_database::Error as Database;
use bilibi_settings::Encryption;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_postgres::Transaction;

pub(crate) struct Receipt {
    hash: Vec<u8>,
    binding: Vec<u8>,
    cipher: Encryption,
}

fn mismatch() -> Error {
    crate::invalid(
        "request_key",
        "Check the tenant and company, then use the request key from the matching plan.",
    )
}

impl Receipt {
    fn new(
        key: &str,
        identity: &PlanIdentity,
        company: Option<i64>,
        encoded: &str,
    ) -> Result<Self> {
        let cipher = Encryption::from_hex(Some(key));
        if !cipher.available() {
            return Err(mismatch());
        }
        let scope = &identity.scope;
        let context = json!([
            binding(identity)?,
            scope.agent().map(|a| a.connection()),
            scope.current_company(),
            scope
                .setup_operator()
                .map(|operator| (operator.tenant(), operator.user())),
            company
        ]);
        let binding = Sha256::new()
            .chain_update(key)
            .chain_update(context.to_string())
            .chain_update(encoded)
            .finalize()
            .to_vec();
        Ok(Self {
            hash: Sha256::digest(key).to_vec(),
            binding,
            cipher,
        })
    }

    pub(crate) async fn issue(
        tx: &Transaction<'_>,
        identity: &PlanIdentity,
        company: Option<i64>,
        encoded: &str,
    ) -> Result<String> {
        let key = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let receipt = Self::new(&key, identity, company, encoded)?;
        tx.execute(
            "INSERT INTO base_agent_api_commits(tenant_id,request_hash,binding) VALUES($1,$2,$3)",
            &[&identity.scope.tenant(), &receipt.hash, &receipt.binding],
        )
        .await
        .map_err(Database::from)?;
        Ok(key)
    }

    pub(crate) async fn save(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        answer: &Value,
    ) -> Result<()> {
        let sealed = self.cipher.encrypt(answer, &self.binding)?;
        let rows = tx.execute("UPDATE base_agent_api_commits SET answer=$4 WHERE tenant_id=$1 AND request_hash=$2 AND binding=$3 AND answer IS NULL",
            &[&scope.tenant(), &self.hash, &self.binding, &sealed]).await.map_err(Database::from)?;
        if rows != 1 {
            return Err(Database::Conflict.into());
        }
        Ok(())
    }
}

impl Plans {
    pub(crate) async fn receipt(
        &self,
        tx: &Transaction<'_>,
        identity: &PlanIdentity,
        scope: &Scope,
        operations: &[PlannedOperation],
        encoded: &str,
        key: Option<&str>,
        review: Option<&ReviewCommit<'_>>,
        lock: bool,
    ) -> Result<(Option<Receipt>, Option<Value>)> {
        let batch;
        let key = if let Some(review) = review {
            // A review can contain several independent, even identical, rows.
            // Clients without row indices identify a batch by its exact input.
            let agent = scope.agent().ok_or(Error::Forbidden)?;
            let session = agent
                .browser_session_fingerprint()
                .ok_or(Error::Forbidden)?;
            let context = json!([
                "review",
                review.id,
                session,
                review.rows,
                review.trusted_card
            ]);
            batch = Sha256::new()
                .chain_update(context.to_string())
                .chain_update(if review.rows.is_none() { encoded } else { "" })
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            &batch
        } else if let Some(key) = key {
            key
        } else {
            return Ok((None, None));
        };
        let company = crate::plan_work_company::resolve_work_company_id(
            &self.registry,
            &self.parties,
            tx,
            scope,
            operations,
            true,
        )
        .await?;
        let mut receipt = Receipt::new(key, identity, company, encoded)?;
        if review.is_some() {
            receipt.hash = Sha256::new()
                .chain_update(b"review:")
                .chain_update(key)
                .finalize()
                .to_vec();
        }
        let tenant = scope.tenant();
        if review.is_some() && lock {
            tx.execute("INSERT INTO base_agent_api_commits(tenant_id,request_hash,binding) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
                &[&tenant,&receipt.hash,&receipt.binding]).await.map_err(Database::from)?;
        }
        let sql = if lock {
            "SELECT binding,answer FROM base_agent_api_commits WHERE tenant_id=$1 AND request_hash=$2 FOR UPDATE"
        } else {
            "SELECT binding,answer FROM base_agent_api_commits WHERE tenant_id=$1 AND request_hash=$2"
        };
        let row = tx
            .query_opt(sql, &[&tenant, &receipt.hash])
            .await
            .map_err(Database::from)?;
        let Some(row) = row else {
            if review.is_some() && !lock {
                return Ok((None, None));
            }
            return Err(mismatch());
        };
        if row.get::<_, Vec<u8>>(0) != receipt.binding {
            return Err(if review.is_some() {
                Error::Forbidden
            } else {
                mismatch()
            });
        }
        let Some(sealed) = row.get::<_, Option<Value>>(1) else {
            return Ok((Some(receipt), None));
        };
        if let Some(review) = review {
            let agent = scope.agent().ok_or(Error::Forbidden)?;
            if tx.query_opt("SELECT 1 FROM base_agent_api_reviews WHERE tenant_id=$1 AND user_id=$2 AND connection_id=$3 AND id=$4 AND browser_session_hash=$5 AND erased_at IS NULL AND status NOT IN ('cancelled','replaced')",
                &[&tenant,&scope.user(),&agent.connection(),&review.id,&agent.browser_session_fingerprint()])
                .await.map_err(Database::from)?.is_none() {
                return Err(Error::Forbidden);
            }
        }
        self.admit_all(tx, scope, operations).await?;
        let answer = receipt.cipher.decrypt(&sealed, &receipt.binding)?;
        Ok((None, Some(answer)))
    }

    pub(crate) fn stored_answer(&self, operations: &[PlannedOperation], answer: &Value) -> Value {
        let mut stored = answer.clone();
        for (index, op) in operations.iter().enumerate() {
            if self
                .registry
                .operations
                .get(op.key.as_str())
                .is_some_and(|registered| registered.output["x-one-time-secret"] == true)
            {
                stored["results"][index]["result"]["result"] = json!({"already_saved":true});
            }
        }
        stored
    }
}
