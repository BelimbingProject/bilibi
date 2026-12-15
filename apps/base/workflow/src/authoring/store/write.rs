//! Changes to a definition: its draft, its versions and copies of code
//! defaults. Each runs under the lock of the definition it changes.
use super::*;

/// The locked head of a definition a write works on.
struct Head {
    id: i64,
    key: String,
    subject: String,
    fence: i64,
    draft: Option<Document>,
    published: Option<Document>,
}

impl Engine {
    async fn head(&self, sql: &Transaction<'_>, scope: &Scope, id: i64) -> Result<Head> {
        let row = sql
            .query_opt(
                "SELECT key,subject_type FROM base_workflow_definitions WHERE id=$1 AND tenant_id=$2 FOR UPDATE",
                &[&id, &scope.tenant()],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let (key, subject): (String, String) = (row.get(0), row.get(1));
        // A definition whose module is gone cannot be changed.
        self.process_owner(&subject)?;
        let draft = sql
            .query_opt(
                "SELECT document,version FROM base_workflow_definition_drafts WHERE definition_id=$1 AND tenant_id=$2",
                &[&id, &scope.tenant()],
            )
            .await?;
        let fence = draft.as_ref().map_or(0, |row| row.get(1));
        let draft = draft
            .and_then(|row| row.get::<_, Option<String>>(0))
            .as_deref()
            .map(Document::parse)
            .transpose()?;
        let published = sql
            .query_opt(
                "SELECT document FROM base_workflow_definition_versions WHERE definition_id=$1 AND tenant_id=$2 ORDER BY version DESC LIMIT 1",
                &[&id, &scope.tenant()],
            )
            .await?
            .map(|row| Document::parse(row.get(0)))
            .transpose()?;
        Ok(Head {
            id,
            key,
            subject,
            fence,
            draft,
            published,
        })
    }

    /// A kind's capability is needed to add a step of it or to change one.
    async fn may_change_steps(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        kinds: &Kinds,
        before: Option<&Document>,
        after: &Document,
    ) -> Result<()> {
        let mut needed = Vec::new();
        for step in &after.steps {
            let unchanged = before.and_then(|b| b.step(&step.key)).is_some_and(|old| {
                old.kind == step.kind && old.settings == step.settings && old.label == step.label
            });
            if unchanged {
                continue;
            }
            if let Some(kind) = kinds.get(step.kind.as_str()) {
                if !needed.contains(&kind.capability) {
                    needed.push(kind.capability);
                }
            }
        }
        for capability in needed {
            bilibi_authz::authorize_key(sql, scope, capability).await?;
        }
        Ok(())
    }

    /// Saves the next draft under the fence, or removes it with `None`.
    async fn put_draft(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        id: i64,
        fence: i64,
        document: Option<&str>,
    ) -> Result<i64> {
        let next = fence + 1;
        let written = if fence == 0 {
            sql.execute(
                "INSERT INTO base_workflow_definition_drafts(definition_id,tenant_id,document,version,updated_by) VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
                &[&id, &scope.tenant(), &document, &next, &scope.user()],
            )
            .await?
        } else {
            sql.execute(
                "UPDATE base_workflow_definition_drafts SET document=$3,version=$4,updated_by=$5,updated_at=now() WHERE definition_id=$1 AND tenant_id=$2 AND version=$6",
                &[&id, &scope.tenant(), &document, &next, &scope.user(), &fence],
            )
            .await?
        };
        if written != 1 {
            return Err(Error::Conflict);
        }
        sql.execute(
            "UPDATE base_workflow_definitions SET updated_at=now() WHERE id=$1 AND tenant_id=$2",
            &[&id, &scope.tenant()],
        )
        .await?;
        Ok(next)
    }

    /// Writes `document` as the draft, after the checks no draft may skip.
    async fn write_draft(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        head: &Head,
        expected: i64,
        document: Document,
    ) -> Result<(Checked<i64>, Vec<Change>)> {
        if expected != head.fence {
            return Err(Error::Conflict);
        }
        if document.key != head.key || document.subject != head.subject {
            return Ok((
                Err(vec![Problem::new(
                    "This document belongs to another definition.",
                )]),
                Vec::new(),
            ));
        }
        let (_, owner) = self.process_owner(&head.subject)?;
        let kinds = self.step_kinds(&head.subject);
        let problems = document::shape(&document, &kinds, owner.max_steps);
        if !problems.is_empty() {
            return Ok((Err(problems), Vec::new()));
        }
        let before = head.draft.as_ref().or(head.published.as_ref());
        self.may_change_steps(sql, scope, &kinds, before, &document)
            .await?;
        let text = document.canonical()?;
        let next = self
            .put_draft(sql, scope, head.id, head.fence, Some(&text))
            .await?;
        let empty = Document::new(head.key.clone(), head.subject.clone());
        let names = self
            .record_names_in(sql, scope, &head.subject, &[&document])
            .await?;
        let lines = describe::changes(before.unwrap_or(&empty), &document, &kinds, &names);
        let change = Change {
            kind: AUDIT.into(),
            id: head.id,
            old: json!({"draft": head.fence}),
            new: audited(json!({"draft": next}), &lines),
        };
        Ok((Ok(next), vec![change]))
    }

    /// Replaces the draft. `expected` is the fence the caller read.
    pub(crate) async fn save_draft_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        expected: i64,
        document: Document,
    ) -> Result<Checked<i64>> {
        let engine = self.clone();
        let scope = scope.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let scope = engine.may_define(sql, &scope, MANAGE).await?;
                let head = engine.head(sql, &scope, id).await?;
                engine
                    .write_draft(sql, &scope, &head, expected, document)
                    .await
            })
        })
        .await
    }

    /// Removes the draft; published versions stay.
    pub(crate) async fn discard_draft_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        expected: i64,
    ) -> Result<i64> {
        let engine = self.clone();
        let scope = scope.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let scope = engine.may_define(sql, &scope, MANAGE).await?;
                let head = engine.head(sql, &scope, id).await?;
                if expected != head.fence || head.draft.is_none() {
                    return Err(Error::Conflict);
                }
                let next = engine.put_draft(sql, &scope, id, head.fence, None).await?;
                let change = Change {
                    kind: AUDIT.into(),
                    id,
                    old: json!({"draft": head.fence}),
                    new: json!({"draft": Value::Null}),
                };
                Ok((next, vec![change]))
            })
        })
        .await
    }

    /// Copies a published version into the draft. History is not edited.
    pub(crate) async fn restore_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i32,
        expected: i64,
    ) -> Result<Checked<i64>> {
        let engine = self.clone();
        let scope = scope.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let scope = engine.may_define(sql, &scope, MANAGE).await?;
                let head = engine.head(sql, &scope, id).await?;
                let document = engine.saved_version(sql, &scope, id, version).await?;
                engine
                    .write_draft(sql, &scope, &head, expected, document)
                    .await
            })
        })
        .await
    }

    /// Whether publishing this document asks for 2FA.
    pub(crate) fn sensitive(&self, document: &Document) -> bool {
        let kinds = self.step_kinds(&document.subject);
        document
            .steps
            .iter()
            .any(|step| kinds.get(step.kind.as_str()).is_some_and(|k| k.sensitive))
    }

    /// What the page asks for before publishing `document`: nothing, or the
    /// person's second factor when a step in it is sensitive.
    pub(crate) async fn publish_prompt(
        &self,
        scope: &Scope,
        document: &Document,
        back: &str,
    ) -> Result<InlinePrompt> {
        if !self.sensitive(document) {
            return Ok(InlinePrompt::Hidden);
        }
        self.approval
            .step_up
            .as_ref()
            .ok_or(Error::Internal)?
            .inline_prompt(scope, &[PUBLISH_STEP_UP], back)
            .await
    }

    /// Publishes the draft as the next immutable version.
    pub(crate) async fn publish_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        expected: i64,
    ) -> Result<Checked<i32>> {
        let engine = self.clone();
        let scope = scope.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let scope = engine.may_define(sql, &scope, PUBLISH).await?;
                let head = engine.head(sql, &scope, id).await?;
                if expected != head.fence {
                    return Err(Error::Conflict);
                }
                let Some(document) = head.draft.as_ref() else {
                    return Ok((
                        Err(vec![Problem::new("There is no draft to publish.")]),
                        Vec::new(),
                    ));
                };
                let problems = engine.check_definition_in(sql, &scope, document).await?;
                if !problems.is_empty() {
                    return Ok((Err(problems), Vec::new()));
                }
                if engine.sensitive(document) {
                    engine
                        .approval
                        .step_up
                        .as_ref()
                        .ok_or(Error::Internal)?
                        .require(
                            &scope,
                            PUBLISH_STEP_UP,
                            &format!("workflow.definition:{id}"),
                        )
                        .await?;
                }
                let text = document.canonical()?;
                let fingerprint = document::fingerprint(&text);
                let row = sql
                    .query_one(
                        "INSERT INTO base_workflow_definition_versions(definition_id,tenant_id,version,fingerprint,document,published_by) VALUES($1,$2,(SELECT coalesce(max(version),0)+1 FROM base_workflow_definition_versions WHERE definition_id=$1),$3,$4,$5) RETURNING version",
                        &[&id, &scope.tenant(), &fingerprint, &text, &scope.user()],
                    )
                    .await?;
                let version: i32 = row.get(0);
                engine
                    .put_draft(sql, &scope, id, head.fence, None)
                    .await?;
                let (_, owner) = engine.process_owner(&head.subject)?;
                let mut changes = owner
                    .rules
                    .published(
                        sql,
                        &scope,
                        &Publication {
                            key: &head.key,
                            version,
                            fingerprint: &fingerprint,
                            document,
                        },
                    )
                    .await?;
                let kinds = engine.step_kinds(&head.subject);
                let names = engine
                    .record_names_in(sql, &scope, &head.subject, &[document])
                    .await?;
                let empty = Document::new(head.key.clone(), head.subject.clone());
                let lines = describe::changes(
                    head.published.as_ref().unwrap_or(&empty),
                    document,
                    &kinds,
                    &names,
                );
                changes.push(Change {
                    kind: AUDIT.into(),
                    id,
                    old: json!({"published_version": version - 1}),
                    new: audited(
                        json!({"published_version": version, "fingerprint": fingerprint}),
                        &lines,
                    ),
                });
                Ok((Ok(version), changes))
            })
        })
        .await
    }

    /// Creates the tenant definition of a key and a draft from its code
    /// default.
    pub(crate) async fn copy_default_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
    ) -> Result<i64> {
        let engine = self.clone();
        let scope = scope.clone();
        let key = key.to_owned();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let scope = engine.may_define(sql, &scope, MANAGE).await?;
                let process = engine.registry.process(&key, None).map_err(|_| Error::NotFound)?;
                let document = engine.code_document(process).ok_or(Error::NotFound)?;
                let id: i64 = sql
                    .query_opt(
                        "INSERT INTO base_workflow_definitions(tenant_id,key,subject_type,owner) VALUES($1,$2,$3,$4) ON CONFLICT(tenant_id,key) DO NOTHING RETURNING id",
                        &[&scope.tenant(), &key, &process.subject, &process.owner],
                    )
                    .await?
                    .ok_or(Error::Conflict)?
                    .get(0);
                let kinds = engine.step_kinds(process.subject);
                engine
                    .may_change_steps(sql, &scope, &kinds, None, &document)
                    .await?;
                let text = document.canonical()?;
                engine.put_draft(sql, &scope, id, 0, Some(&text)).await?;
                let change = Change {
                    kind: AUDIT.into(),
                    id,
                    old: json!({}),
                    new: json!({"key": key, "copied_from_code_version": process.version}),
                };
                Ok((id, vec![change]))
            })
        })
        .await
    }
}

/// The audit values with the change sentences as one readable text, which
/// History shows as written.
fn audited(mut new: Value, lines: &[String]) -> Value {
    if !lines.is_empty() {
        new["changes"] = Value::String(lines.join(" "));
    }
    new
}
