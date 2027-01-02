//! Presentation of the shared worklist and the five latest notifications.
use crate::{
    notifications::{self, Item},
    UserService,
};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_notifications::{TodoList, TodoQuery};
use bilibi_security::Scope;
use bilibi_ui::{flex_table::Instant, Tab, Tabs};

const RECENT: i64 = 5;

struct BellGroup {
    see_all_label: String,
    heading: String,
    rows: Vec<BellRow>,
    see_all: Option<String>,
}

struct BellRow {
    title: Vec<TitlePart>,
    url: String,
    overdue: bool,
    due: Option<Instant>,
}

struct TitlePart {
    text: String,
    whole: bool,
}

/// Splits a title into runs so a hyphenated code ("PAPER-CORE-76") stays on
/// one line instead of breaking after a hyphen.
fn title_parts(title: &str) -> Vec<TitlePart> {
    let mut parts: Vec<TitlePart> = Vec::new();
    let mut chars = title.char_indices().peekable();
    while let Some(&(start, first)) = chars.peek() {
        let whitespace = first.is_whitespace();
        let mut end = start;
        while let Some(&(index, ch)) = chars.peek() {
            if ch.is_whitespace() != whitespace {
                break;
            }
            chars.next();
            end = index + ch.len_utf8();
        }
        let text = &title[start..end];
        let whole = !whitespace && is_code(text);
        if let Some(last) = parts.last_mut() {
            if last.whole == whole {
                last.text.push_str(text);
                continue;
            }
        }
        parts.push(TitlePart {
            text: text.to_owned(),
            whole,
        });
    }
    parts
}

fn is_code(text: &str) -> bool {
    let bytes = text.as_bytes();
    (0..bytes.len()).any(|index| {
        bytes[index] == b'-'
            && bytes[..index]
                .iter()
                .any(|byte| byte.is_ascii_alphanumeric())
            && bytes[index + 1..]
                .iter()
                .any(|byte| byte.is_ascii_alphanumeric())
    })
}

impl BellGroup {
    fn new(list: TodoList, now: jiff::Timestamp, display: &DisplayContext) -> Result<Self> {
        let see_all_label = if list.key == "base.agent_api.reviews" {
            "See all AI reviews".to_owned()
        } else {
            format!("See all {}", list.label)
        };
        let mut heading = format!(
            "{} {}{}",
            list.label,
            list.count,
            if list.more { "+" } else { "" }
        );
        if list.more && list.count == 0 {
            heading = list.label.to_owned();
        }
        for (currency, value) in list.totals {
            heading.push_str(&format!(
                " · {} {currency}",
                bilibi_locale::money_in_full(value, value.scale())
            ));
        }
        let see_all = list
            .see_all
            .filter(|_| list.more || list.count > list.items.len());
        let rows = list
            .items
            .into_iter()
            .map(|item| {
                let mut title = item.title;
                if let Some(amount) = item.amount {
                    title.push_str(&format!(
                        " · {} {}",
                        bilibi_locale::money_in_full(amount.value, amount.value.scale()),
                        amount.currency
                    ));
                }
                Ok(BellRow {
                    due: item
                        .due_at
                        .or_else(|| (list.key == "base.agent_api.reviews").then_some(item.since))
                        .map(|due| super::instant(display, due.into()))
                        .transpose()?,
                    title: title_parts(&title),
                    url: item.url,
                    overdue: item.due_at.is_some_and(|d| d <= now),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            see_all_label,
            heading,
            rows,
            see_all,
        })
    }
}

#[derive(Template)]
#[template(path = "bell.html")]
struct BellView {
    unread: i64,
    badge: String,
    aria_label: String,
    items: Vec<Item>,
    todos: Vec<BellGroup>,
    skipped: Vec<&'static str>,
    loaded: bool,
    show_badge: bool,
    todo_tab: bool,
    tabs: Tabs<'static>,
}

pub(super) async fn bell_html(
    db: &mut Db,
    users: &UserService,
    scope: &Scope,
    todo_tab: bool,
    loaded: bool,
) -> Result<String> {
    let (unread, items) = {
        let client = db.get().await?;
        if todo_tab {
            (notifications::unread(&**client, scope).await?, Vec::new())
        } else {
            notifications::unread_and_recent(&**client, scope, RECENT).await?
        }
    };
    // Owner adapters acquire their own connections. Never hold one of ours
    // while invoking them: concurrent bells could otherwise exhaust the pool.
    let full = loaded && todo_tab;
    let read = users
        .notification_boundary
        .todos(
            db,
            scope,
            TodoQuery {
                counts_only: !full,
                ..Default::default()
            },
        )
        .await?;
    let todo_count = read.count;
    let todo_more = read.more || !read.skipped.is_empty();
    let todos = if full && !read.lists.is_empty() {
        let client = db.get().await?;
        let display = users
            .display
            .for_actor(&**client, scope, &users.locales, None)
            .await?;
        read.lists
            .into_iter()
            .map(|list| BellGroup::new(list, read.now, &display))
            .collect::<Result<_>>()?
    } else {
        Vec::new()
    };
    let todo_badge = if todo_count > 99 {
        "99+".to_owned()
    } else {
        format!("{todo_count}{}", if todo_more { "+" } else { "" })
    };
    let unread_badge = if unread > 99 {
        "99+".to_owned()
    } else {
        unread.to_string()
    };
    let total = todo_count.saturating_add(unread.max(0) as usize);
    let badge = if total > 99 {
        "99+".to_owned()
    } else {
        format!("{total}{}", if todo_more { "+" } else { "" })
    };
    let tabs = Tabs {
        id: "bell-tabs",
        tabs: vec![
            Tab {
                count: if todo_count > 0 {
                    todo_badge.clone()
                } else {
                    String::new()
                },
                ..Tab::button("todo_tab", "", "To do", todo_tab)
            },
            Tab {
                count: if unread > 0 {
                    unread_badge.clone()
                } else {
                    String::new()
                },
                ..Tab::button("notifications_tab", "", "Notifications", !todo_tab)
            },
        ],
        ..Tabs::default()
    };
    let aria_label = if todo_more && todo_count == 0 {
        format!("To do count unavailable, {unread_badge} unread notifications")
    } else {
        format!("{todo_badge} to do, {unread_badge} unread notifications")
    };
    BellView {
        todos,
        skipped: read.skipped,
        loaded,
        show_badge: todo_count > 0 || unread > 0,
        todo_tab,
        tabs,
        unread,
        badge,
        aria_label,
        items,
    }
    .render()
    .map_err(|_| Error::Internal)
}
