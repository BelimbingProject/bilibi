//! Configured workspace languages (`core_knowledge_languages`) and article
//! translations (`parent_article_id`, `parent_number`).
use crate::{
    links, readers, store, Knowledge, Revision, APPROVE, ARTICLE_RECORD, AUTHOR, LANGUAGE_RECORD,
    MANAGE, REVISION_RECORD, VIEW,
};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::{GenericClient, Row};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Language {
    pub id: i64,
    pub code: String,
    pub name: String,
    pub is_base: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Localization {
    pub article_id: i64,
    pub language: String,
    pub title: String,
    pub status: String,
    pub revision_number: i32,
    pub revision_id: i64,
    pub version: i64,
    pub parent_number: i32,
    pub certified_source_number: Option<i32>,
    pub outdated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Localizations {
    pub source_article_id: i64,
    pub source_language: Option<String>,
    pub source_published: bool,
    pub source_number: Option<i32>,
    pub source_revision_id: Option<i64>,
    pub source_version: Option<i64>,
    pub items: Vec<Localization>,
}

#[derive(Clone, Debug)]
pub(crate) struct OutdatedTranslation {
    pub version: i64,
    pub revision_id: i64,
    pub article_id: i64,
    pub language: String,
    pub title: String,
    pub status: String,
    pub parent_article_id: i64,
    pub parent_title: String,
    pub current_parent_number: i32,
    pub source_revision_id: i64,
    pub source_version: i64,
}

/// Check BCP-47 language codes accepted by the schema (`^[a-z]{2,3}(-[A-Z]{2})?$`).
pub fn valid_code(code: &str) -> bool {
    let (primary, region) = match code.split_once('-') {
        Some((p, r)) => (p, Some(r)),
        None => (code, None),
    };
    let primary_ok =
        (2..=3).contains(&primary.len()) && primary.bytes().all(|b| b.is_ascii_lowercase());
    let region_ok =
        region.is_none_or(|r| r.len() == 2 && r.bytes().all(|b| b.is_ascii_uppercase()));
    primary_ok && region_ok
}

/// `is_base` stored by a language save, and reported by its preview.
/// The first saved language is the default. Saving the current default with
/// `is_base` false leaves that language as the default. A later language stays
/// off the default unless the caller asks for it.
fn stored_is_base(requested: bool, current_base: Option<&str>, code: &str) -> bool {
    requested || current_base.is_none() || current_base == Some(code)
}

const FIRST_LANGUAGE_NOTE: &str =
    "No default language is saved yet, so this language is the default.";

fn decode_language(row: &Row) -> Language {
    Language {
        id: row.get(0),
        code: row.get(1),
        name: row.get(2),
        is_base: row.get(3),
    }
}

async fn language_name_on(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    code: &str,
    name: Option<&str>,
    is_base: bool,
) -> Result<String> {
    if !valid_code(code) {
        return Err(Error::refused(
            "Use a valid language code such as en, ms, de or zh-CN.",
        ));
    }
    if let Some(name) = name.map(str::trim) {
        if name.is_empty() || name.chars().count() > 60 || name.contains('\0') {
            return Err(Error::refused(
                "Give the language a display name up to 60 characters.",
            ));
        }
        return Ok(name.to_owned());
    }
    if !is_base {
        return Err(Error::refused("Give the language a display name."));
    }
    client
        .query_opt(
            "SELECT name FROM core_knowledge_languages WHERE tenant_id=$1 AND code=$2",
            &[&scope.tenant(), &code],
        )
        .await?
        .map(|row| row.get(0))
        .ok_or(Error::NotFound)
}

pub(crate) async fn base_language_on(
    client: &(impl GenericClient + Sync),
    tenant: i64,
) -> Result<String> {
    Ok(client
        .query_opt(
            "SELECT code FROM core_knowledge_languages WHERE tenant_id=$1 AND is_base LIMIT 1",
            &[&tenant],
        )
        .await?
        .map_or_else(|| "en".into(), |r| r.get(0)))
}

impl Knowledge {
    pub async fn languages(&self, db: &mut Db, scope: &Scope) -> Result<Vec<Language>> {
        let client = db.get().await?;
        self.languages_on(&**client, scope).await
    }

    pub async fn languages_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<Language>> {
        let scope = self.fresh(client, scope, VIEW).await?;
        let rows = client
            .query(
                "SELECT id, code, name, is_base FROM core_knowledge_languages \
                 WHERE tenant_id=$1 ORDER BY is_base DESC, code ASC",
                &[&scope.tenant()],
            )
            .await?;
        if rows.is_empty() {
            return Ok(vec![Language {
                id: 0,
                code: "en".into(),
                name: "English".into(),
                is_base: true,
            }]);
        }
        Ok(rows.iter().map(decode_language).collect())
    }

    pub async fn preview_save_language(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        code: &str,
        name: Option<&str>,
        is_base: bool,
    ) -> Result<Value> {
        let scope = self.fresh(client, scope, MANAGE).await?;
        let code = code.trim();
        let name = language_name_on(client, &scope, code, name, is_base).await?;
        let current_base: Option<String> = client
            .query_opt(
                "SELECT code FROM core_knowledge_languages WHERE tenant_id=$1 AND is_base",
                &[&scope.tenant()],
            )
            .await?
            .map(|row| row.get(0));
        let stored = stored_is_base(is_base, current_base.as_deref(), code);
        let mut body = json!({
            "code": code,
            "name": name,
            "is_base": stored,
        });
        if !is_base && current_base.is_none() {
            body["note"] = json!(FIRST_LANGUAGE_NOTE);
        }
        Ok(body)
    }

    pub async fn save_language(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        code: &str,
        name: Option<&str>,
        is_base: bool,
    ) -> Result<Language> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, MANAGE).await?;
        store::lock(tx.sql(), &scope).await?;
        let code = code.trim().to_owned();
        let name = language_name_on(tx.sql(), &scope, &code, name, is_base).await?;
        let tenant = scope.tenant();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let mut changes = Vec::new();
                let any_base = sql
                    .query_opt(
                        "SELECT id, code, name FROM core_knowledge_languages WHERE tenant_id=$1 AND is_base FOR UPDATE",
                        &[&tenant],
                    )
                    .await?;
                let current_base_code: Option<String> =
                    any_base.as_ref().map(|row| row.get(1));
                let make_base =
                    stored_is_base(is_base, current_base_code.as_deref(), &code);
                if make_base {
                    if let Some(prev) = any_base {
                        let prev_id: i64 = prev.get(0);
                        let prev_code: String = prev.get(1);
                        let prev_name: String = prev.get(2);
                        if prev_code != code {
                            sql.execute(
                                "UPDATE core_knowledge_languages SET is_base=false WHERE tenant_id=$1 AND id=$2",
                                &[&tenant, &prev_id],
                            )
                            .await?;
                            changes.push(Change {
                                kind: LANGUAGE_RECORD.into(),
                                id: prev_id,
                                old: json!({"code": prev_code, "name": prev_name, "is_base": true}),
                                new: json!({"code": prev_code, "name": prev_name, "is_base": false}),
                            });
                        }
                    }
                }
                let existing = sql
                    .query_opt(
                        "SELECT id, name, is_base FROM core_knowledge_languages WHERE tenant_id=$1 AND code=$2 FOR UPDATE",
                        &[&tenant, &code],
                    )
                    .await?;
                let row = sql
                    .query_one(
                        "INSERT INTO core_knowledge_languages(tenant_id, code, name, is_base) \
                         VALUES ($1, $2, $3, $4) \
                         ON CONFLICT (tenant_id, code) DO UPDATE \
                         SET name=EXCLUDED.name, is_base=EXCLUDED.is_base \
                         RETURNING id, code, name, is_base",
                        &[&tenant, &code, &name, &make_base],
                    )
                    .await?;
                let saved = decode_language(&row);
                let old = existing.map_or_else(
                    || json!({}),
                    |r| json!({"code": code, "name": r.get::<_, String>(1), "is_base": r.get::<_, bool>(2)}),
                );
                changes.push(Change {
                    kind: LANGUAGE_RECORD.into(),
                    id: saved.id,
                    old,
                    new: json!({"code": saved.code, "name": saved.name, "is_base": saved.is_base}),
                });
                Ok((saved, changes))
            })
        })
        .await
    }

    pub async fn preview_remove_language(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        code: &str,
        expected_id: Option<i64>,
    ) -> Result<Language> {
        let scope = self.fresh(client, scope, MANAGE).await?;
        let code = code.trim();
        let row = client
            .query_opt(
                "SELECT id, code, name, is_base FROM core_knowledge_languages WHERE tenant_id=$1 AND code=$2",
                &[&scope.tenant(), &code],
            )
            .await?
            .ok_or(if expected_id.is_some() {
                Error::Conflict
            } else {
                Error::NotFound
            })?;
        let lang = decode_language(&row);
        if expected_id.is_some_and(|id| id != lang.id) {
            return Err(Error::Conflict);
        }
        if lang.is_base {
            return Err(Error::refused(
                "Choose another default language before removing the current default.",
            ));
        }
        Ok(lang)
    }

    pub async fn remove_language(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        code: &str,
        expected_id: Option<i64>,
    ) -> Result<()> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        store::lock(tx.sql(), scope).await?;
        let lang = self
            .preview_remove_language(tx.sql(), scope, code, expected_id)
            .await?;
        let tenant = scope.tenant();
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "DELETE FROM core_knowledge_languages WHERE tenant_id=$1 AND id=$2 AND NOT is_base",
                    &[&tenant, &lang.id],
                )
                .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: LANGUAGE_RECORD.into(),
                        id: lang.id,
                        old: json!({"code": lang.code, "name": lang.name, "is_base": false}),
                        new: json!({}),
                    }],
                ))
            })
        })
        .await
    }

    pub async fn localizations(
        &self,
        db: &mut Db,
        scope: &Scope,
        article_id: i64,
    ) -> Result<Localizations> {
        let client = db.get().await?;
        self.localizations_on(&**client, scope, article_id).await
    }

    pub async fn localizations_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
    ) -> Result<Localizations> {
        let scope = self.fresh(client, scope, VIEW).await?;
        links::article_exists(client, &scope, article_id).await?;
        let closed = readers::closed(client, &scope).await?;
        let root_id: i64 = client
            .query_opt(
                "SELECT COALESCE(parent_article_id, id) FROM core_knowledge_articles \
                 WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                &[&scope.tenant(), &article_id],
            )
            .await?
            .map(|r| r.get(0))
            .ok_or(Error::NotFound)?;
        // A source the reader may not open is left out, like a missing one.
        let root_row = client
            .query_opt(
                "SELECT a.language, r.number, r.id, r.version, r.status = 'published' AND a.published_revision_id = r.id AND (r.expires_at IS NULL OR r.expires_at>now()) \
                 FROM core_knowledge_articles a \
                 JOIN core_knowledge_revisions r \
                   ON r.tenant_id=a.tenant_id \
                  AND r.id=COALESCE(a.published_revision_id, a.taken_down_revision_id, a.active_revision_id) \
                  AND r.deleted_at IS NULL \
                 WHERE a.tenant_id=$1 AND a.id=$2 AND a.deleted_at IS NULL \
                   AND (r.category_id = ANY($3)) IS NOT TRUE",
                &[&scope.tenant(), &root_id, &closed],
            )
            .await?;
        let source_language = root_row.as_ref().map(|row| row.get(0));
        let source_number = root_row.as_ref().map(|row| row.get(1));
        let source_published = root_row.as_ref().is_some_and(|row| row.get(4));
        let rows = client
            .query(
                &format!(
                    "SELECT a.id, a.language, COALESCE(a.parent_number, 1), r.title, r.status, r.number, r.id, r.version, r.certified_source_number \
                 FROM core_knowledge_articles a \
                 JOIN core_knowledge_revisions r \
                   ON r.tenant_id=a.tenant_id \
                  AND r.id=({}) \
                 WHERE a.tenant_id=$1 AND a.parent_article_id=$2 AND a.deleted_at IS NULL AND {} \
                 ORDER BY a.language ASC",
                    readers::current(3),
                    readers::readable(3)
                ),
                &[&scope.tenant(), &root_id, &closed],
            )
            .await?;
        let items = rows
            .into_iter()
            .map(|r| {
                let parent_number: i32 = r.get(2);
                Localization {
                    article_id: r.get(0),
                    language: r.get(1),
                    parent_number,
                    title: r.get(3),
                    status: r.get(4),
                    revision_number: r.get(5),
                    revision_id: r.get(6),
                    version: r.get(7),
                    certified_source_number: r.get(8),
                    outdated: source_published && r.get::<_, Option<i32>>(8) != source_number,
                }
            })
            .collect();
        Ok(Localizations {
            source_article_id: root_id,
            source_language,
            source_published,
            source_number,
            source_revision_id: root_row.as_ref().map(|row| row.get(2)),
            source_version: root_row.as_ref().map(|row| row.get(3)),
            items,
        })
    }

    pub async fn preview_localize(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
        language: &str,
        title: Option<&str>,
    ) -> Result<Value> {
        let scope = self.fresh(client, scope, AUTHOR).await?;
        let language = language.trim();
        if !valid_code(language) {
            return Err(Error::refused(
                "Use a valid language code such as en, ms, de or zh-CN.",
            ));
        }
        let source = self.revision_on(client, &scope, article_id, None).await?;
        let root_id = source.parent_article_id.unwrap_or(source.article_id);
        let root = if root_id == source.article_id {
            source
        } else {
            self.revision_on(client, &scope, root_id, None).await?
        };
        if root.language == language {
            return Err(Error::refused(
                "The source article is already written in that language.",
            ));
        }
        let existing = client
            .query_opt(
                "SELECT id FROM core_knowledge_articles \
                 WHERE tenant_id=$1 AND parent_article_id=$2 AND language=$3 AND deleted_at IS NULL",
                &[&scope.tenant(), &root.article_id, &language],
            )
            .await?
            .map(|row| row.get::<_, i64>(0));
        if let Some(translation) = existing {
            return Err(
                match links::article_exists(client, &scope, translation).await {
                    Ok(()) => Error::refused(
                        "A translation for that language already exists on this article.",
                    ),
                    // One the author may not read is not given away.
                    Err(Error::NotFound) => Error::refused(
                        "You cannot add a translation in that language. Ask a knowledge manager.",
                    ),
                    Err(error) => error,
                },
            );
        }
        let chosen_title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&root.title);
        Ok(json!({
            "source_article_id": root.article_id,
            "source_number": root.number,
            "language": language,
            "title": chosen_title,
        }))
    }

    pub async fn localize(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        article_id: i64,
        language: &str,
        title: Option<&str>,
        body_markdown: Option<&str>,
    ) -> Result<Revision> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, AUTHOR).await?;
        store::lock(tx.sql(), &scope).await?;
        let _ = self
            .preview_localize(tx.sql(), &scope, article_id, language, title)
            .await?;
        let source = self.revision_on(tx.sql(), &scope, article_id, None).await?;
        let root_id = source.parent_article_id.unwrap_or(source.article_id);
        let root = if root_id == source.article_id {
            source
        } else {
            self.revision_on(tx.sql(), &scope, root_id, None).await?
        };
        let target_lang = language.trim().to_owned();
        let target_title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&root.title)
            .to_owned();
        let target_body = body_markdown
            .map(|b| b.replace("\r\n", "\n"))
            .unwrap_or_else(|| root.body_markdown.clone());
        if target_title.chars().count() > 255 || target_body.chars().count() > 32_000 {
            return Err(Error::refused(
                "Keep the title within 255 characters and body within 32,000 characters.",
            ));
        }
        let (tenant, user) = (scope.tenant(), scope.user());
        let parent_id = root.article_id;
        let parent_num = root.number;
        let summary = root.summary.clone();
        let audience = root.audience.clone();
        let for_support = root.for_support;
        let category_id = root.category_id;
        let tags = root.tags.clone();
        let new_id = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let art = sql
                        .query_one(
                            "INSERT INTO core_knowledge_articles(\
                                tenant_id, author_id, language, parent_article_id, parent_number\
                             ) VALUES ($1, $2, $3, $4, $5) RETURNING id",
                            &[&tenant, &user, &target_lang, &parent_id, &parent_num],
                        )
                        .await?;
                    let new_article_id: i64 = art.get(0);
                    let rev = sql
                        .query_one(
                            "INSERT INTO core_knowledge_revisions(\
                                tenant_id, article_id, number, title, summary, body_markdown, \
                                audience, for_support, category_id, tags, status\
                             ) VALUES ($1, $2, 1, $3, $4, $5, $6, $7, $8, $9, 'draft') RETURNING id",
                            &[
                                &tenant,
                                &new_article_id,
                                &target_title,
                                &summary,
                                &target_body,
                                &audience,
                                &for_support,
                                &category_id,
                                &tags,
                            ],
                        )
                        .await?;
                    let new_rev_id: i64 = rev.get(0);
                    sql.execute(
                        "UPDATE core_knowledge_articles SET active_revision_id=$3 WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &new_article_id, &new_rev_id],
                    )
                    .await?;
                    Ok((
                        new_article_id,
                        vec![
                            Change {
                                kind: ARTICLE_RECORD.into(),
                                id: new_article_id,
                                old: json!({}),
                                new: json!({
                                    "language": target_lang,
                                    "parent_article_id": parent_id,
                                    "parent_number": parent_num,
                                }),
                            },
                            Change {
                                kind: REVISION_RECORD.into(),
                                id: new_rev_id,
                                old: json!({}),
                                new: json!({
                                    "article_id": new_article_id,
                                    "number": 1,
                                    "title": target_title,
                                    "status": "draft",
                                }),
                            },
                        ],
                    ))
                })
            })
            .await?;
        self.revision_on(tx.sql(), &scope, new_id, None).await
    }

    pub async fn preview_mark_current(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        article_id: i64,
        source_revision_id: i64,
        source_version: i64,
        translation: (i64, i64),
    ) -> Result<(i64, Option<i32>, i32)> {
        let scope = self.fresh(client, scope, APPROVE).await?;
        bilibi_authz::authorize_key(client, &scope, VIEW).await?;
        // Both the translation and its source must be open to the reviewer.
        let shown = self.revision_on(client, &scope, article_id, None).await?;
        if let Some(source) = shown.parent_article_id {
            links::article_exists(client, &scope, source).await?;
        }
        let row = client
            .query_opt(
                "SELECT a.parent_article_id, tr.certified_source_number, pr.number, pr.id, pr.version, tr.id, tr.version \
                 FROM core_knowledge_articles a \
                 JOIN core_knowledge_articles p \
                   ON p.tenant_id=a.tenant_id AND p.id=a.parent_article_id AND p.deleted_at IS NULL \
                 JOIN core_knowledge_revisions pr \
                   ON pr.tenant_id=p.tenant_id \
                  AND pr.id=p.published_revision_id AND pr.status='published' AND (pr.expires_at IS NULL OR pr.expires_at>now()) AND pr.deleted_at IS NULL \
                 JOIN core_knowledge_revisions tr ON tr.tenant_id=a.tenant_id \
                  AND tr.id=COALESCE(a.active_revision_id, a.published_revision_id) AND tr.deleted_at IS NULL \
                 WHERE a.tenant_id=$1 AND a.id=$2 AND a.deleted_at IS NULL",
                &[&scope.tenant(), &article_id],
            )
            .await?
            .ok_or_else(|| Error::refused("Publish the source article before reviewing this translation."))?;
        if source_revision_id != row.get::<_, i64>(3) || source_version != row.get::<_, i64>(4) {
            return Err(Error::refused("Review the updated source article."));
        }
        if translation != (row.get(5), row.get(6)) || shown.id != translation.0 {
            return Err(Error::refused("Review the updated translation."));
        }
        let parent_id: i64 = row.get(0);
        let old_num: Option<i32> = row.get(1);
        let latest_num: i32 = row.get(2);
        Ok((parent_id, old_num, latest_num))
    }

    pub async fn mark_current(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        article_id: i64,
        source_revision_id: i64,
        source_version: i64,
        translation: (i64, i64),
    ) -> Result<Revision> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        store::lock(tx.sql(), scope).await?;
        let (parent_id, old_num, latest_num) = self
            .preview_mark_current(
                tx.sql(),
                scope,
                article_id,
                source_revision_id,
                source_version,
                translation,
            )
            .await?;
        if old_num != Some(latest_num) {
            let tenant = scope.tenant();
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let count = sql.execute(
                        "UPDATE core_knowledge_revisions SET certified_source_number=$3 \
                         WHERE tenant_id=$1 AND id=$2 AND version=$4 AND deleted_at IS NULL",
                        &[&tenant, &translation.0, &latest_num, &translation.1],
                    )
                    .await?;
                    if count != 1 { return Err(Error::Conflict); }
                    Ok((
                        (),
                        vec![Change {
                            kind: REVISION_RECORD.into(),
                            id: translation.0,
                            old: json!({"parent_article_id":parent_id, "certified_source_number":old_num}),
                            new: json!({"parent_article_id":parent_id,"certified_source_number":latest_num,"version":translation.1}),
                        }],
                    ))
                })
            })
            .await?;
        }
        self.revision_on(tx.sql(), scope, article_id, None).await
    }

    pub(crate) async fn outdated_translations(
        &self,
        db: &Db,
        scope: &Scope,
        limit: usize,
    ) -> Result<Vec<OutdatedTranslation>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope, VIEW).await?;
        let cap = i64::try_from(limit.clamp(1, 100)).unwrap_or(50);
        let closed = readers::closed(&**client, &scope).await?;
        let rows = client
            .query(
                &format!(
                    "SELECT a.id, a.language, r.title, r.status, \
                        p.id, pr.title, pr.number, pr.id, pr.version, r.id, r.version \
                 FROM core_knowledge_articles a \
                 JOIN core_knowledge_revisions r \
                   ON r.tenant_id=a.tenant_id \
                  AND r.id=({}) \
                  AND r.deleted_at IS NULL \
                 JOIN core_knowledge_articles p \
                   ON p.tenant_id=a.tenant_id AND p.id=a.parent_article_id AND p.deleted_at IS NULL \
                 JOIN core_knowledge_revisions pr \
                   ON pr.tenant_id=p.tenant_id \
                  AND pr.id=p.published_revision_id AND pr.status='published' AND (pr.expires_at IS NULL OR pr.expires_at>now()) \
                  AND pr.deleted_at IS NULL \
                 WHERE a.tenant_id=$1 AND a.deleted_at IS NULL \
                   AND r.certified_source_number IS DISTINCT FROM pr.number \
                   AND (pr.category_id = ANY($3)) IS NOT TRUE AND {} \
                 ORDER BY a.updated_at DESC, a.id DESC LIMIT $2",
                    readers::current(3),
                    readers::readable(3)
                ),
                &[&scope.tenant(), &cap, &closed],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| OutdatedTranslation {
                article_id: r.get(0),
                language: r.get(1),
                title: r.get(2),
                status: r.get(3),
                parent_article_id: r.get(4),
                parent_title: r.get(5),
                current_parent_number: r.get(6),
                source_revision_id: r.get(7),
                source_version: r.get(8),
                revision_id: r.get(9),
                version: r.get(10),
            })
            .collect())
    }
}
