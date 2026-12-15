//! Tenant definitions, their draft and versions, behind the Engine. The page
//! and the agent operations call these, so both read and write the same draft
//! under the same checks.
mod write;

use super::{
    catalogue::{Described, ProcessOwner, Publication, StepKind},
    describe::{self, Names},
    document::{self, Document, DocumentDependency, DocumentStep, Join, Kinds, Problem},
    AUDIT, MANAGE, PUBLISH, PUBLISH_STEP_UP, VIEW,
};
use crate::{definitions::OwnedSubject, process::ProcessDefinition, Engine};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_step_up::InlinePrompt;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio_postgres::Transaction;

/// A write refused by the definition's own checks, or done.
pub type Checked<T> = std::result::Result<T, Vec<Problem>>;

/// One row of the definition list.
#[derive(Clone, Debug)]
pub struct DefinitionSummary {
    /// `None` for a code default no one has copied yet.
    pub id: Option<i64>,
    pub key: String,
    pub subject: String,
    pub published_version: Option<i32>,
    pub published_at: Option<String>,
    pub has_draft: bool,
    /// The code process that supplies a default for this key.
    pub code_version: Option<i32>,
    pub described: Option<Described>,
}

#[derive(Clone, Debug)]
pub struct DefinitionVersion {
    pub version: i32,
    pub published_at: String,
}

#[derive(Clone, Debug)]
pub struct Definition {
    pub id: i64,
    pub key: String,
    pub subject: String,
    pub described: Option<Described>,
    /// The draft, when there is one.
    pub draft: Option<Document>,
    /// The fence a draft write names; zero before the first draft.
    pub draft_version: i64,
    /// The newest published version.
    pub published: Option<(i32, Document)>,
    /// Newest first.
    pub versions: Vec<DefinitionVersion>,
}

impl Engine {
    /// The kinds a subject's processes may use. Empty when no module lets
    /// tenants define them.
    pub(crate) fn step_kinds(&self, subject: &str) -> Kinds {
        self.registry
            .kinds
            .values()
            .filter(|(_, kind)| kind.subject == subject)
            .map(|(_, kind)| (kind.key, *kind))
            .collect()
    }

    /// The subject's kinds in the order their module listed them.
    pub(crate) fn catalogue(&self, subject: &str) -> Vec<&'static StepKind> {
        let mut kinds: Vec<_> = self
            .registry
            .kinds
            .values()
            .map(|(_, kind)| *kind)
            .filter(|kind| kind.subject == subject)
            .collect();
        // By name: the order contributions are linked in is not stable.
        kinds.sort_by_key(|kind| kind.label);
        kinds
    }

    pub(crate) fn process_owner(&self, subject: &str) -> Result<(&'static str, ProcessOwner)> {
        self.registry
            .process_owners
            .get(subject)
            .map(|(module, owner)| (*module, **owner))
            .ok_or(Error::Invalid)
    }

    /// Proves the caller's session and capability for a definition read or
    /// write, and returns the live scope.
    pub(crate) async fn may_define(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        capability: &str,
    ) -> Result<Scope> {
        let scope = self.live(sql, scope).await?;
        bilibi_authz::authorize_key(sql, &scope, capability).await?;
        Ok(scope)
    }

    /// The code process of a key as a definition document, when every step
    /// has a kind in the subject's catalogue. An approval wait has none, so an
    /// approval process is never customisable.
    pub(crate) fn code_document(&self, process: &ProcessDefinition) -> Option<Document> {
        self.process_owner(process.subject).ok()?;
        let kinds = self.step_kinds(process.subject);
        let kind_of = |executor: &str| {
            self.catalogue(process.subject)
                .into_iter()
                .find(|kind| kind.executor == executor)
                .filter(|kind| kinds.contains_key(kind.key))
        };
        let mut steps = Vec::with_capacity(process.steps.len());
        for step in &process.steps {
            let kind = kind_of(&step.executor_key)?;
            steps.push(DocumentStep {
                key: step.key.clone(),
                kind: kind.key.to_owned(),
                label: step.label.clone(),
                settings: step.input.as_object().cloned().unwrap_or_default(),
                depends_on: step
                    .dependencies
                    .iter()
                    .map(|d| DocumentDependency {
                        step: d.step_key.clone(),
                        outcomes: d.acceptable_outcomes.clone(),
                    })
                    .collect(),
                mode: if step.dependency_mode == "any" {
                    Join::Any
                } else {
                    Join::All
                },
                required_signal: step.required_signal.clone(),
                delay_seconds: step.delay_seconds,
                max_attempts: step.max_attempts,
                priority: step.priority,
            });
        }
        // The first step of the list must be one that waits for nothing.
        let first = steps.iter().position(|s| s.depends_on.is_empty())?;
        steps[..=first].rotate_right(1);
        let mut document = Document::new(process.key.clone(), process.subject);
        document.start = steps.first()?.key.clone();
        document.steps = steps;
        Some(document)
    }

    /// The newest installed version of each code process that a tenant may
    /// copy.
    fn code_defaults(&self) -> Vec<&ProcessDefinition> {
        let mut newest: BTreeMap<&str, &ProcessDefinition> = BTreeMap::new();
        for definition in self.registry.processes.values() {
            newest.insert(definition.key.as_str(), definition);
        }
        newest
            .into_values()
            .filter(|process| self.code_document(process).is_some())
            .collect()
    }

    async fn described(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        subject: &str,
        key: &str,
    ) -> Result<Option<Described>> {
        match self.process_owner(subject) {
            Ok((_, owner)) => owner.rules.describe(sql, scope, key).await,
            Err(_) => Ok(None),
        }
    }

    /// Every definition of the tenant, then every code default not yet copied.
    pub(crate) async fn definitions_in(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
    ) -> Result<Vec<DefinitionSummary>> {
        let scope = self.may_define(sql, scope, VIEW).await?;
        let rows = sql
            .query(
                "SELECT d.id,d.key,d.subject_type,v.version,to_jsonb(v.published_at)#>>'{}',coalesce(f.document IS NOT NULL,false) FROM base_workflow_definitions d LEFT JOIN LATERAL (SELECT version,published_at FROM base_workflow_definition_versions WHERE definition_id=d.id ORDER BY version DESC LIMIT 1) v ON true LEFT JOIN base_workflow_definition_drafts f ON f.definition_id=d.id WHERE d.tenant_id=$1 ORDER BY d.key LIMIT 2000",
                &[&scope.tenant()],
            )
            .await?;
        let mut definitions = Vec::with_capacity(rows.len());
        for row in rows {
            let key: String = row.get(1);
            let subject: String = row.get(2);
            definitions.push(DefinitionSummary {
                id: Some(row.get(0)),
                described: self.described(sql, &scope, &subject, &key).await?,
                code_version: self.registry.process(&key, None).ok().map(|p| p.version),
                published_version: row.get(3),
                published_at: row.get(4),
                has_draft: row.get(5),
                key,
                subject,
            });
        }
        for process in self.code_defaults() {
            if definitions.iter().any(|d| d.key == process.key) {
                continue;
            }
            definitions.push(DefinitionSummary {
                id: None,
                key: process.key.clone(),
                subject: process.subject.to_owned(),
                published_version: None,
                published_at: None,
                has_draft: false,
                code_version: Some(process.version),
                described: None,
            });
        }
        Ok(definitions)
    }

    /// One definition with its draft, newest version and version list.
    pub(crate) async fn definition_in(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        id: i64,
    ) -> Result<Definition> {
        let scope = self.may_define(sql, scope, VIEW).await?;
        let row = sql
            .query_opt(
                "SELECT d.key,d.subject_type,f.document,coalesce(f.version,0) FROM base_workflow_definitions d LEFT JOIN base_workflow_definition_drafts f ON f.definition_id=d.id WHERE d.id=$1 AND d.tenant_id=$2",
                &[&id, &scope.tenant()],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let key: String = row.get(0);
        let subject: String = row.get(1);
        let draft: Option<String> = row.get(2);
        let versions = sql
            .query(
                "SELECT version,to_jsonb(published_at)#>>'{}' FROM base_workflow_definition_versions WHERE definition_id=$1 AND tenant_id=$2 ORDER BY version DESC LIMIT 500",
                &[&id, &scope.tenant()],
            )
            .await?
            .into_iter()
            .map(|row| DefinitionVersion {
                version: row.get(0),
                published_at: row.get(1),
            })
            .collect::<Vec<_>>();
        let published = match versions.first() {
            Some(newest) => Some((
                newest.version,
                self.saved_version(sql, &scope, id, newest.version).await?,
            )),
            None => None,
        };
        Ok(Definition {
            id,
            described: self.described(sql, &scope, &subject, &key).await?,
            draft: draft.as_deref().map(Document::parse).transpose()?,
            draft_version: row.get(3),
            published,
            versions,
            key,
            subject,
        })
    }

    async fn saved_version(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        id: i64,
        version: i32,
    ) -> Result<Document> {
        let text: String = sql
            .query_opt(
                "SELECT document FROM base_workflow_definition_versions WHERE definition_id=$1 AND version=$2 AND tenant_id=$3",
                &[&id, &version, &scope.tenant()],
            )
            .await?
            .ok_or(Error::NotFound)?
            .get(0);
        Document::parse(&text)
    }

    /// One published version of a definition.
    pub(crate) async fn definition_version_in(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        id: i64,
        version: i32,
    ) -> Result<Document> {
        let scope = self.may_define(sql, scope, VIEW).await?;
        self.saved_version(sql, &scope, id, version).await
    }

    /// Names of every record the documents refer to, as the scope may read
    /// them.
    pub(crate) async fn record_names_in(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        subject: &str,
        documents: &[&Document],
    ) -> Result<Names> {
        let mut names = Names::new();
        let Ok((_, owner)) = self.process_owner(subject) else {
            return Ok(names);
        };
        let kinds = self.step_kinds(subject);
        for (source, ids) in describe::record_ids(documents.iter().copied(), &kinds) {
            for (id, name) in owner.rules.names(sql, scope, source, &ids).await? {
                names.insert((source, id), name);
            }
        }
        Ok(names)
    }

    /// What stops `document` from being published: the structure first, then
    /// what each kind and the subject's owner say.
    pub(crate) async fn check_definition_in(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        document: &Document,
    ) -> Result<Vec<Problem>> {
        let (_, owner) = self.process_owner(&document.subject)?;
        let kinds = self.step_kinds(&document.subject);
        let problems = document::structure(document, &kinds, owner.max_steps);
        if !problems.is_empty() {
            return Ok(problems);
        }
        let mut problems = Vec::new();
        for step in &document.steps {
            if let Some(kind) = kinds.get(step.kind.as_str()) {
                problems.extend(kind.rules.check(sql, scope, document, step).await?);
            }
        }
        problems.extend(owner.rules.check(sql, scope, document).await?);
        Ok(problems)
    }

    /// The definition a module keeps for one of its own records, created when
    /// first asked for. The calling module has authorized its own action; the
    /// subject must be the module's.
    pub async fn ensure_definition_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
        subject: &str,
    ) -> Result<i64> {
        let (module, _) = self.process_owner(subject)?;
        let prefix = format!("{}.", module.replace('/', "."));
        if !crate::definitions::key(key) || !key.starts_with(&prefix) {
            return Err(Error::Invalid);
        }
        let tenant = scope.tenant();
        let (key, subject) = (key.to_owned(), subject.to_owned());
        tx.mutate(move |sql| {
            Box::pin(async move {
                if let Some(row) = sql
                    .query_opt(
                        "INSERT INTO base_workflow_definitions(tenant_id,key,subject_type,owner) VALUES($1,$2,$3,$4) ON CONFLICT(tenant_id,key) DO NOTHING RETURNING id",
                        &[&tenant, &key, &subject, &module],
                    )
                    .await?
                {
                    let id: i64 = row.get(0);
                    let change = Change {
                        kind: AUDIT.into(),
                        id,
                        old: json!({}),
                        new: json!({"key": key}),
                    };
                    return Ok((id, vec![change]));
                }
                let id: i64 = sql
                    .query_opt(
                        "SELECT id FROM base_workflow_definitions WHERE tenant_id=$1 AND key=$2 AND subject_type=$3 AND owner=$4",
                        &[&tenant, &key, &subject, &module],
                    )
                    .await?
                    .ok_or(Error::Conflict)?
                    .get(0);
                Ok((id, Vec::new()))
            })
        })
        .await
    }

    /// The step contracts of one saved tenant version, proved against its
    /// fingerprint. The code default's run policy applies when the key has
    /// one, else the subject owner's.
    pub(crate) async fn tenant_process(
        &self,
        sql: &Transaction<'_>,
        tenant: i64,
        version_id: i64,
        subject: OwnedSubject,
    ) -> Result<ProcessDefinition> {
        let row = sql
            .query_opt(
                "SELECT version,fingerprint,document FROM base_workflow_definition_versions WHERE id=$1 AND tenant_id=$2",
                &[&version_id, &tenant],
            )
            .await?
            .ok_or(Error::Invalid)?;
        let (version, saved): (i32, String) = (row.get(0), row.get(1));
        let text: String = row.get(2);
        if document::fingerprint(&text) != saved {
            return Err(Error::Conflict);
        }
        let document = Document::parse(&text)?;
        let (module, owner) = self.process_owner(subject.key)?;
        if document.subject != subject.key || module != subject.owner {
            return Err(Error::Invalid);
        }
        let adapter = self
            .registry
            .process(&document.key, None)
            .ok()
            .map(|process| process.adapter)
            .or(owner.adapter)
            .ok_or(Error::Invalid)?;
        document::compile(
            &document,
            &self.step_kinds(subject.key),
            subject.owner,
            subject.key,
            version,
            saved,
            adapter,
        )
    }

    /// The tenant's newest published version of `key`, which new runs use in
    /// place of the code process, with its row id.
    pub(crate) async fn published_process(
        &self,
        sql: &Transaction<'_>,
        tenant: i64,
        key: &str,
        subject: OwnedSubject,
    ) -> Result<Option<(ProcessDefinition, i64)>> {
        let row = sql
            .query_opt(
                "SELECT v.id FROM base_workflow_definitions d JOIN base_workflow_definition_versions v ON v.definition_id=d.id AND v.tenant_id=d.tenant_id WHERE d.tenant_id=$1 AND d.key=$2 AND d.subject_type=$3 ORDER BY v.version DESC LIMIT 1",
                &[&tenant, &key, &subject.key],
            )
            .await?;
        match row {
            Some(row) => {
                let id: i64 = row.get(0);
                Ok(Some((
                    self.tenant_process(sql, tenant, id, subject).await?,
                    id,
                )))
            }
            None => Ok(None),
        }
    }
}
