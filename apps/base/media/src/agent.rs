//! Agent operations over the quarantine facade (issue 141): the tenant's
//! files with their scan verdicts, clean ones included, a count per state,
//! and reviewed rescan and purge. The same `Media`
//! methods the Malware scan page calls, reached through Agent API's
//! plans (ADR 01).
use crate::{
    quarantine::{MANAGE, MAX_LISTED, VIEW},
    Error, Media, QuarantineQuery, ScanState,
};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Error as AgentError, Guide, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::MutationTransaction;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

static MEDIA: OnceLock<Arc<Media>> = OnceLock::new();
/// Bound once at boot by the `base/media.agent` service.
pub(crate) fn bind(media: Arc<Media>) -> bool {
    MEDIA.set(media).is_ok()
}
fn media() -> bilibi_agent_api::Result<&'static Arc<Media>> {
    MEDIA.get().ok_or(bilibi_database::Error::Internal.into())
}

/// A refusal in the words of the field it is about; other failures keep
/// their shared meaning (forbidden, unavailable).
pub(crate) fn refusal(error: Error) -> AgentError {
    match error {
        Error::NotFound => {
            bilibi_agent_api::invalid("file_id", "is not a stored file of this tenant")
        }
        Error::NoScanner
        | Error::AlreadyClean
        | Error::Purged
        | Error::NotPurgeable
        | Error::InvalidRules => bilibi_agent_api::invalid("file_id", error.to_string()),
        Error::Database(error) => error.into(),
        _ => bilibi_database::Error::Internal.into(),
    }
}
/// The states a list asks for: `attention` (infected and failed, the
/// default), one state (`clean` included), or `all` of them, which alone
/// lists files whose contents a purge removed.
pub(crate) fn states(filter: &str) -> Option<Vec<ScanState>> {
    Some(match filter {
        "" | "attention" => vec![ScanState::Infected, ScanState::Failed],
        "infected" => vec![ScanState::Infected],
        "failed" => vec![ScanState::Failed],
        "pending" => vec![ScanState::Pending],
        "unscanned" => vec![ScanState::Unscanned],
        "clean" => vec![ScanState::Clean],
        "all" => crate::quarantine::ALL_STATES.to_vec(),
        _ => return None,
    })
}
fn file_id(input: &Value) -> bilibi_agent_api::Result<i64> {
    input["file_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| bilibi_agent_api::invalid("file_id", "must be a positive integer"))
}

struct List;
impl ReadHandler for List {
    fn owner(&self) -> &'static str {
        "base/media"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let states = states(input["state"].as_str().unwrap_or_default()).ok_or_else(|| {
                bilibi_agent_api::invalid(
                    "state",
                    "must be attention, infected, failed, pending, unscanned, clean or all",
                )
            })?;
            let media = media()?;
            let query = QuarantineQuery {
                states: &states,
                search: input["search"].as_str().unwrap_or_default(),
                before: input["before"].as_i64(),
                offset: input["offset"].as_i64().unwrap_or(0),
                limit: input["limit"].as_i64().unwrap_or(100),
            };
            let page = media
                .quarantine(client, scope, query)
                .await
                .map_err(refusal)?;
            let counts = media.scan_counts(client, scope).await.map_err(refusal)?;
            Ok(Output::Data(Data::Json(json!({
                "scanner_installed": media.scanning(),
                "total": page.total,
                "more": page.more,
                "counts": counts.to_json(),
                "files": page.files.iter().map(|file| file.to_json()).collect::<Vec<_>>(),
            }))))
        })
    }
}

#[derive(Clone, Copy)]
enum Act {
    Rescan,
    Purge,
}
struct Write(Act);
impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "base/media"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(crate::web::PATH))
    }
    fn check_review_draft<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
        _review_schema: &'a mut Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>,
    > {
        Box::pin(async move {
            if matches!(self.0, Act::Purge) && !scope.person_acting() {
                return Err(bilibi_database::Error::from(
                    bilibi_tenancy::DeletionRefusal::NotAPerson,
                )
                .into());
            }
            Ok(())
        })
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let id = file_id(input)?;
            let media = media()?;
            // The plan holds one pooled transaction while it previews: read
            // on the client it hands us and take no other connection, so
            // concurrent plans cannot fill the pool and wait on each other.
            let file = media
                .quarantined_file(client, scope, id)
                .await
                .map_err(refusal)?;
            let name = crate::quarantine::display_filename(file.original_filename.as_deref());
            let requested = file.purge_requested_at.is_some();
            let summary = match self.0 {
                Act::Rescan if requested => return Err(refusal(Error::Purged)),
                Act::Rescan if file.state == ScanState::Clean => {
                    return Err(refusal(Error::AlreadyClean))
                }
                Act::Rescan if !media.scanning() => return Err(refusal(Error::NoScanner)),
                Act::Rescan => format!(
                    "Scan {name} again (now {}); nobody can open it until the scanner calls it clean",
                    file.state.as_str()
                ),
                Act::Purge if file.purged_at.is_some() => {
                    format!("{name}'s contents were already purged; nothing changes")
                }
                Act::Purge if requested => {
                    format!("{name} was purged but its contents are not removed yet; queue their removal again")
                }
                Act::Purge if matches!(file.state, ScanState::Infected | ScanState::Failed) => {
                    format!("Remove {name}'s contents for good; its record and verdict stay as evidence")
                }
                Act::Purge => return Err(refusal(Error::NotPurgeable)),
            };
            if matches!(self.0, Act::Purge) && !scope.person_acting() {
                return Err(bilibi_database::Error::from(
                    bilibi_tenancy::DeletionRefusal::NotAPerson,
                )
                .into());
            }
            let mut facts = file.to_json();
            facts["summary"] = json!(summary);
            Ok(facts.into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let id = file_id(input)?;
            let media = media()?;
            let mut result = match self.0 {
                Act::Rescan => media.rescan(tx, scope, id).await,
                Act::Purge => media.purge(tx, scope, id).await,
            }
            .map_err(refusal)?;
            result["file_id"] = json!(id);
            Ok(result.into())
        })
    }
}

fn list_schema() -> Value {
    json!({"type":"object","properties":{
        "state":{"type":"string","enum":["attention","infected","failed","pending","unscanned","clean","all"],"description":"attention (default): infected and failed files whose contents are not removed yet, one still purging included; or one state, clean included (infected and failed leave out files whose contents a purge removed); or all: every file, those included"},
        "search":{"type":"string","maxLength":255,"description":"Part of the file name, any case"},
        "before":{"type":"integer","minimum":1,"description":"Only files with a smaller id: pass the last id of the previous page to read on, also past the first 10,000"},
        "offset":{"type":"integer","minimum":0,"description":"Matching files to skip, newest first; default 0. Files past the first 10,000 are reached with before, not offset"},
        "limit":{"type":"integer","minimum":1,"maximum":MAX_LISTED,"description":"Newest first; default 100"}
    }})
}
fn file_schema() -> Value {
    json!({"type":"object","required":["file_id"],"properties":{
        "file_id":{"type":"integer","minimum":1,"description":"A file id from base.media.quarantine.list"}
    }})
}
fn list_output() -> Value {
    json!({"type":"object","description":"scanner_installed, total (every matching file, not only this page, counted up to 10,000), more (more than 10,000 match), counts (how many files the whole tenant holds, whatever state, search and before ask for: infected, failed, pending, unscanned and clean, each the total of the list of that state, so infected and failed leave out files whose contents a purge removed (purged_at set) and keep one still purging, and all, every file with those; each counted up to 10,000, and counts.more is true when a count stopped there), and each file: id, filename, type, size, scan_state, scanner and version, signature (infected), reason (failed or unscanned: too_large, scanner_unavailable, file_unavailable, scan_error), scanned_at, purge_requested_at (when a manager purged it), purged_at (when its contents were removed), created_at, uploaded_by_id (the account that stored it) or uploaded_by_principal (the system principal that did) and, for a private attachment, its subject."})
}
fn write_output() -> Value {
    json!({"type":"object","description":"The file's scan facts after the write: scan_state, scanner, scanner_version, signature, reason, purge_requested (purged: nobody can open or rescan it, and its contents are removed right after the commit) and purged (its contents are gone)."})
}

static LIST: List = List;
static RESCAN: Write = Write(Act::Rescan);
static PURGE: Write = Write(Act::Purge);
inventory::submit! { Contribution::new(DEFINITIONS, "base/media", Provenance { module: "base/media", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key:"base.media.quarantine.list", title:"List scanned files", summary:"This tenant's stored files with their scan verdict, scanner and version: quarantined (infected), failed to scan, still being scanned, never scanned or clean, newest first, with a count per state.", keywords:&["malware","virus","scan","quarantine","upload","file","infected"], capability:VIEW, input:list_schema, output:list_output, handler:Handler::Read(&LIST), channels:Channels::Every, step_up:&[] },
        Operation { key:"base.media.quarantine.rescan", title:"Scan a file again", summary:"Queue a new malware scan for a file that failed, was quarantined, was stored unscanned or is stuck pending. It stays unreadable until the scanner calls it clean.", keywords:&["malware","scan","rescan","quarantine","failed"], capability:MANAGE, input:file_schema, output:write_output, handler:Handler::SafeWrite(&RESCAN), channels:Channels::Every, step_up:&[] },
        Operation { key:"base.media.quarantine.purge", title:"Purge a quarantined file", summary:"Remove the contents of a quarantined or failed file for good: from the commit nobody can open or rescan it, and its contents are removed right after. Its record, verdict and audit trail stay as evidence; a repeat does nothing once the contents are gone.", keywords:&["malware","quarantine","purge","delete","infected"], capability:MANAGE, input:file_schema, output:write_output, handler:Handler::SafeWrite(&PURGE), channels:Channels::Every, step_up:&[] },
    ],
    guides: &[Guide { key:"base.media.quarantine", title:"Scanned and quarantined files", summary:"See what the malware scan decided for each file, find the ones it held back, rescan or purge them.", keywords:&["malware","virus","scan","quarantine","upload"], capability:VIEW,
        body:"When a malware scanner is installed, every uploaded file is scanned before anyone can open it. List the files that need attention with base.media.quarantine.list (state attention: infected and failed; search by file name, and read on with before set to the last id while a page comes back full). An infected file failed the scan: purge its contents with base.media.quarantine.purge, or rescan it with base.media.quarantine.rescan if the scanner has since been corrected. A failed file could not be scanned (the scanner was down, or the file was larger than it accepts): rescan it once the scanner is back. To confirm a file was passed and not missed, list state clean (search by its name): a clean file names the scanner and version that passed it and when, while a file no scanner checked is state unscanned. counts in every answer says how many files the tenant holds in each state and in all, each counted up to 10,000; infected and failed count only files whose contents are not removed yet, so both reach zero when nothing is left to do, and a file whose contents a purge removed (purged_at set) is listed under state all only. A file with purge_requested_at set and no purged_at is still purging: it stays listed and counted, and if it stays so (storage was down, or a legal hold kept its contents) purge it again to queue the removal. Before turning on the required policy, list state unscanned and rescan those files, or nobody can open them. Plan, show the review to the person, then commit." }],
}) }
