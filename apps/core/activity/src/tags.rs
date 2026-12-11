//! An activity's free tags (`core.activity.tags`): Base Picklists values the
//! tenant curates, held by their stable code in `core_activity_tags`. The four
//! shape codes (`call`, `meeting`, `task`, `note`) are locked because module
//! code reads them to know what an event is; every other tag is the tenant's
//! own. An event carries exactly one shape code; a free tag that used to be named
//! like one was moved to `<code>-tag` by migration 013.
use bilibi_picklists::{PickList, Start};

/// The tenant-curated tags an activity carries: free text to the reader, a
/// stable code to the record.
pub const TAGS: &str = "core.activity.tags";

bilibi_picklists::declare!(
    "core/activity",
    PickList::new(
        TAGS,
        "Activity tag",
        &[
            Start::new("meeting", "Meeting").locked(),
            Start::new("call", "Call").locked(),
            Start::new("task", "Task").locked(),
            Start::new("note", "Note").locked(),
            Start::new("visit", "Visit"),
            Start::new("follow-up", "Follow-up"),
        ]
    )
);
