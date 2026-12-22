//! The dashboard's Recent activity panel (embed `audit.dashboard-activity`):
//! the five most recent audit mutations on registered record kinds in this
//! tenant.
//!
//! The dashboard offers the card to holders of `admin.audit.log.list`; the
//! embed itself is only `SignedIn`, so a card already on the page stays mounted
//! after the grant is removed and the panel shows an em dash without reading.
//! Like every panel it answers from its `PanelCache` until the entry's refresh
//! interval passes, and asks the capability again on each real read.
use crate::{present, LIST};
use askama::Template;
use bilibi_authz::effective_capabilities;
use bilibi_dashboard::{PanelArgs, PanelCache};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayPolicy;
use bilibi_locale::Locales;
use bilibi_records::Records;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageFuture,
        PageRequest,
    },
    EmptyState, Html, IconButton, IconContext,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const FEED: i64 = 5;

pub(crate) struct Panels {
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
    pub records: Arc<Records>,
}

struct Panel {
    display: Arc<DisplayPolicy>,
    locales: Arc<Locales>,
    records: Arc<Records>,
    args: PanelArgs,
    cache: PanelCache,
}

struct Entry {
    /// TODO(copy): `present::activity_line`, not a written sentence.
    label: String,
    href: Option<String>,
    when: Html,
}
enum Feed {
    /// Not read: the reader lacks `LIST`.
    Pending,
    Empty,
    Entries(Vec<Entry>),
}
#[derive(Template)]
#[template(path = "activity.html")]
struct Activity {
    id: String,
    open: Html,
    feed: Feed,
    empty: EmptyState,
}

impl Page<Scope, Error> for Panels {
    fn render<'a>(&'a self, _request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async { Err(Error::NotFound) })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if request.operation != "recent" {
                return Err(Error::NotFound);
            }
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(Panel {
                display: self.display.clone(),
                locales: self.locales.clone(),
                records: self.records.clone(),
                args: PanelArgs::from_request(&request)?,
                cache: PanelCache::default(),
            });
            Ok(Some(state))
        })
    }
}

impl Panel {
    async fn read(&self, db: &mut Db, scope: &Scope) -> Result<String> {
        let (allowed, prepared) = {
            let client = db.get().await?;
            let allowed = effective_capabilities(&**client, scope)
                .await?
                .contains(LIST);
            if !allowed {
                (false, None)
            } else {
                let locale = self.locales.resolve(&**client, scope, None).await?.locale;
                let display = self.display.display(&**client, scope, None, locale).await?;
                let kinds: Vec<&str> = self.records.kinds().map(|kind| kind.key).collect();
                let recent = bilibi_audit::recent_mutations(&**client, scope, &kinds, FEED).await?;
                let deleted_kinds: Vec<&str> = recent
                    .iter()
                    .filter(|mutation| mutation.event == "deleted")
                    .map(|mutation| mutation.auditable_type.as_str())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let withheld = if deleted_kinds.is_empty() {
                    BTreeMap::new()
                } else {
                    bilibi_authz::fields::withheld_by_record_type(&**client, scope, &deleted_kinds)
                        .await?
                };
                (true, Some((display, recent, withheld)))
            }
        };
        let feed = if !allowed {
            Feed::Pending
        } else if let Some((display, recent, withheld)) = prepared {
            if recent.is_empty() {
                Feed::Empty
            } else {
                let refs: Vec<bilibi_records::Reference> = recent
                    .iter()
                    .map(|mutation| {
                        bilibi_records::Reference::new(
                            &mutation.auditable_type,
                            &mutation.auditable_id,
                        )
                    })
                    .collect();
                let resolved = self.records.resolve(db, scope, &refs).await.ok();
                let mut entries = Vec::new();
                for (index, mutation) in recent.iter().enumerate() {
                    let row = resolved.as_ref().and_then(|rows| rows.get(index));
                    let noun = self.records.kind_nouns(&mutation.auditable_type).0;
                    let name_withheld = withheld.get(&mutation.auditable_type).is_some_and(|set| {
                        set.contains("name") || set.contains("title") || set.contains("label")
                    });
                    let name = row
                        .and_then(|resolved| resolved.label.as_deref())
                        .or_else(|| {
                            (mutation.event == "deleted" && !name_withheld)
                                .then_some(mutation.subject_name.as_deref())
                                .flatten()
                        });
                    entries.push(Entry {
                        when: present::time(
                            &display,
                            &format!("audit-entry-{}", mutation.id),
                            mutation.occurred_at,
                            "text-xs tabular-nums text-ink-faint",
                        )?,
                        label: present::activity_line(&mutation.event, &noun, name),
                        href: row.and_then(|resolved| resolved.path.clone()),
                    });
                }
                Feed::Entries(entries)
            }
        } else {
            Feed::Pending
        };
        // The open control is a navigation, so it is withheld while the account
        // customizes the layout (the page lays its own controls over this corner).
        let open = if !self.args.editing && allowed {
            let mut button = IconButton::new("forward", "Open audit log");
            button.context = IconContext::Inline;
            button.id = "stat-recent-audit-open";
            // Opens the Data Mutations list, which this feed shows.
            button.href = "/audit/mutations";
            Html::render(&button).map_err(|_| Error::Internal)?
        } else {
            Html::EMPTY
        };
        Activity {
            id: self.args.id(),
            open,
            feed,
            empty: EmptyState::missing("No recent activity.", "").id("stat-recent-audit-empty"),
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for Panel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if !matches!(request.input, LiveInput::Refresh) {
                return Err(Error::Invalid);
            }
            if let Some(html) = self.cache.fresh(&self.args) {
                return Ok(LiveBody {
                    html: html.to_owned(),
                    ..LiveBody::default()
                });
            }
            let html = self.read(request.db, request.scope).await?;
            Ok(LiveBody {
                html: self.cache.store(html),
                ..LiveBody::default()
            })
        })
    }
}
