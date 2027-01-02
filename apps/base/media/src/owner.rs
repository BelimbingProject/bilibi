//! Trusted subject owners. A module that wants private files for its records
//! contributes a `Subject` under a stable key; Media then asks that owner, with
//! the caller's sealed scope, before every attachment operation. Media
//! never learns the owner's tables: the owner resolves its live record through
//! its own public API and refuses missing, deleted or cross-tenant subjects.
use crate::{Error, Result};
use bilibi_module_registry::{Catalog, Consumer, Entry, Module, RegistryError};
use bilibi_personal_data::People;
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use std::collections::BTreeMap;

pub const SUBJECTS: &str = "base/media.subjects";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubjectAction {
    Upload,
    Submit,
    Retain,
    Download,
    /// Read attachment metadata and scan verdict without opening bytes.
    Inspect,
    Discard,
}
/// One attachment Media asks a subject owner to authorize: the subject it is
/// bound to and the attachment's public ID, both read from rows in the
/// caller's tenant.
#[derive(Clone, Copy, Debug)]
pub struct AttachmentCheck<'a> {
    pub subject_type: &'a str,
    pub subject_id: &'a str,
    pub public_id: &'a str,
}

/// Implement on the owner's own type. Return `Ok` only for a live subject this
/// scope may perform `action` on; the owner checks its own capability. IDs are
/// requests, never proof, and an unknown subject has no access.
pub trait SubjectOwner: Send + Sync {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        action: SubjectAction,
        subject_id: &'a str,
    ) -> ProofFuture<'a, ()>;

    /// Authorize a download or inspection of one attachment. Media supplies
    /// the public ID from the attachment row in the caller's tenant. The
    /// default checks access to the subject. Owners with per-file rules also
    /// check that this attachment is still accessible on the live subject.
    fn authorize_attachment<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        action: SubjectAction,
        subject_id: &'a str,
        _attachment_public_id: &'a str,
    ) -> ProofFuture<'a, ()> {
        self.authorize(client, scope, action, subject_id)
    }

    /// Authorize a batch of attachments and return one result per input in
    /// order. Media supplies only rows from the caller's tenant. The default
    /// asks [`SubjectOwner::authorize_attachment`] for each; owners can
    /// override it to check the batch in fewer database round trips while
    /// keeping every per-file rule and error.
    fn authorize_attachments<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        action: SubjectAction,
        attachments: &'a [AttachmentCheck<'a>],
    ) -> ProofFuture<'a, Vec<Result<()>>> {
        Box::pin(async move {
            let mut results = Vec::with_capacity(attachments.len());
            for attachment in attachments {
                results.push(
                    self.authorize_attachment(
                        client,
                        scope,
                        action,
                        attachment.subject_id,
                        attachment.public_id,
                    )
                    .await
                    .map_err(Error::from),
                );
            }
            Ok(results)
        })
    }

    /// Whether `subject_id`, one of this owner's subjects that is not a person
    /// ID (a case about a person), belongs to the person whose contact
    /// records `people` lists, in `scope`'s tenant, so
    /// an approved request about that person reaches its files for export and
    /// erasure. Answer from your own record on `client`, the caller's
    /// connection (inside the erasure's transaction for `erase_attachments`).
    /// A yes vouches for the whole subject, not one attachment: answer yes only
    /// when every file under it belongs to this person. Use separate subjects
    /// (for example, notes) if one record holds different people's files.
    /// Keep the subject linked to the person after erasure until no hold keeps
    /// any of its files and their bytes are removed; held erasures resume later.
    /// It is never an authorization: Media asks it only under a grant.
    /// Default: no.
    fn person_subject<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
        _people: &'a People,
        _subject_id: &'a str,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    /// Whether `subject_id`, one of this owner's records in `scope`'s tenant,
    /// was erased by one of this owner's retention sweeps, so a sweep grant
    /// (which names no person) reaches its files for erasure and byte
    /// removal. Answer from your own record on `client`, the caller's
    /// connection (inside the sweep's transaction for `erase_attachments`):
    /// mark the record swept before erasing its files in that transaction,
    /// and keep it marked until no hold keeps any of its files and their
    /// bytes are removed, since `remove_swept_bytes` asks again later. A yes
    /// vouches for every file under the subject. It is never an
    /// authorization: Media asks it only under a sweep grant. Default: no.
    fn swept_subject<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
        _subject_id: &'a str,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    /// Whether this subject takes audio files (a call recording, a voice
    /// note): yes adds the operator's `media.audio_allowed_types` to the
    /// attachment types for its uploads. `Rules` may still narrow them.
    /// Default: no, so no other subject gains audio by this.
    fn accepts_audio(&self) -> bool {
        false
    }
}
/// Contribution payload: `Contribution::new(SUBJECTS, "orders.order", provenance, &Subject { owner: &OWNER })`.
pub struct Subject {
    pub owner: &'static dyn SubjectOwner,
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 100
        && key.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        })
}
fn validate(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        entry.get::<Subject>()?;
        if !valid_key(entry.id) {
            return Err(RegistryError::Contribution(format!(
                "invalid media subject key {} at {}:{}",
                entry.id, entry.provenance.source, entry.provenance.line
            )));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<Subject>(SUBJECTS, "base/media", validate) }

/// Immutable lookup built once. The contributing module must depend on
/// `base/media`, so a stray registration cannot borrow Media's trust.
#[derive(Default)]
pub struct Subjects {
    owners: BTreeMap<&'static str, &'static dyn SubjectOwner>,
}
impl Subjects {
    pub fn from_catalog(
        catalog: &Catalog,
        modules: &[&Module],
    ) -> bilibi_module_registry::Result<Self> {
        let mut owners = BTreeMap::new();
        for entry in catalog.entries::<Subject>(SUBJECTS)? {
            let depends = entry.provenance.module == "base/media"
                || modules.iter().any(|module| {
                    module.id == entry.provenance.module
                        && module.dependencies.contains(&"base/media")
                });
            if !depends {
                return Err(RegistryError::Contribution(format!(
                    "media subject {} at {}:{} is contributed by a module that does not depend on base/media",
                    entry.id, entry.provenance.source, entry.provenance.line
                )));
            }
            owners.insert(entry.id, entry.get::<Subject>()?.owner);
        }
        Ok(Self { owners })
    }
    pub async fn authorize(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        key: &str,
        action: SubjectAction,
        subject_id: &str,
    ) -> Result<()> {
        self.owner(key, subject_id)?
            .authorize(client, scope, action, subject_id)
            .await?;
        Ok(())
    }

    pub(crate) async fn authorize_attachment(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        key: &str,
        action: SubjectAction,
        subject_id: &str,
        attachment_public_id: &str,
    ) -> Result<()> {
        self.owner(key, subject_id)?
            .authorize_attachment(client, scope, action, subject_id, attachment_public_id)
            .await?;
        Ok(())
    }

    pub(crate) async fn authorize_attachments(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        action: SubjectAction,
        attachments: &[AttachmentCheck<'_>],
    ) -> Result<Vec<Result<()>>> {
        let mut results: Vec<Result<()>> = Vec::with_capacity(attachments.len());
        results.resize_with(attachments.len(), || Ok(()));
        let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
        for (index, attachment) in attachments.iter().enumerate() {
            if let Err(error) = self.owner(attachment.subject_type, attachment.subject_id) {
                results[index] = Err(error);
                continue;
            }
            if let Some(group) = groups
                .iter_mut()
                .find(|(kind, _)| *kind == attachment.subject_type)
            {
                group.1.push(index);
            } else {
                groups.push((attachment.subject_type, vec![index]));
            }
        }
        for (kind, indexes) in groups {
            let Some(owner) = self.owners.get(kind).copied() else {
                continue;
            };
            let group: Vec<AttachmentCheck<'_>> =
                indexes.iter().map(|&index| attachments[index]).collect();
            match owner
                .authorize_attachments(client, scope, action, &group)
                .await
            {
                Ok(answers) if answers.len() == indexes.len() => {
                    for (index, answer) in indexes.into_iter().zip(answers) {
                        results[index] = answer;
                    }
                }
                _ => {
                    for index in indexes {
                        results[index] = owner
                            .authorize_attachment(
                                client,
                                scope,
                                action,
                                attachments[index].subject_id,
                                attachments[index].public_id,
                            )
                            .await
                            .map_err(Error::from);
                    }
                }
            }
        }
        Ok(results)
    }

    fn owner(&self, key: &str, subject_id: &str) -> Result<&'static dyn SubjectOwner> {
        if subject_id.is_empty() || subject_id.len() > 255 {
            return Err(Error::UnknownSubject);
        }
        self.owners.get(key).copied().ok_or(Error::UnknownSubject)
    }

    /// Whether the registered owner of `key` takes audio files. An unknown key is no.
    pub(crate) fn accepts_audio(&self, key: &str) -> bool {
        self.owners
            .get(key)
            .is_some_and(|owner| owner.accepts_audio())
    }
    /// Whether the registered owner of `key` says `subject_id` belongs to
    /// the person whose contact records `people` lists. An unknown key or an out-of-range ID is no.
    pub(crate) async fn person_subject(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        key: &str,
        people: &People,
        subject_id: &str,
    ) -> Result<bool> {
        if subject_id.is_empty() || subject_id.len() > 255 {
            return Ok(false);
        }
        let Some(owner) = self.owners.get(key) else {
            return Ok(false);
        };
        Ok(owner
            .person_subject(client, scope, people, subject_id)
            .await?)
    }
    /// Whether the registered owner of `key` says its sweep erased
    /// `subject_id`. An unknown key or an out-of-range ID is no.
    pub(crate) async fn swept_subject(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        key: &str,
        subject_id: &str,
    ) -> Result<bool> {
        if subject_id.is_empty() || subject_id.len() > 255 {
            return Ok(false);
        }
        let Some(owner) = self.owners.get(key) else {
            return Ok(false);
        };
        Ok(owner.swept_subject(client, scope, subject_id).await?)
    }
}
