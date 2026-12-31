//! Facts about a finished fragment that the stylesheet needs, read once while
//! the page is drawn and written as attributes.
//!
//! A `:has()` rule reads the same facts in the browser, which checks it again
//! on every change to the page; on a phone that was most of the style work.

/// One element of a fragment: its name, its attributes and how deep it sits
/// (0 for the fragment's own elements).
struct Element<'a> {
    name: &'a str,
    attributes: &'a str,
    depth: usize,
}

const VOID: [&str; 14] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// The elements of shared markup, in document order. It reads what Bilibi's own
/// templates write: quoted attributes and every end tag present.
fn elements(html: &str) -> impl Iterator<Item = Element<'_>> {
    let mut rest = html;
    let mut depth = 0usize;
    std::iter::from_fn(move || loop {
        rest = &rest[rest.find('<')?..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = &comment[comment.find("-->")? + 3..];
            continue;
        }
        let end = find_tag_end(rest, 1)?;
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        if tag.starts_with('/') {
            depth = depth.saturating_sub(1);
            continue;
        }
        let (tag, closed) = match tag.strip_suffix('/') {
            Some(tag) => (tag, true),
            None => (tag, false),
        };
        let split = tag
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(tag.len());
        let (name, attributes) = tag.split_at(split);
        let element = Element {
            name,
            attributes,
            depth,
        };
        if !closed && !VOID.contains(&name) {
            depth += 1;
        }
        return Some(element);
    })
}

/// The position of the `>` that closes the tag `from` is inside, past any in a
/// quoted value.
pub fn find_tag_end(html: &str, from: usize) -> Option<usize> {
    let mut quote = 0u8;
    for (i, &b) in html.as_bytes().iter().enumerate().skip(from) {
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
    }
    None
}

impl Element<'_> {
    fn attribute(&self, wanted: &str) -> Option<&str> {
        let mut rest = self.attributes.trim_ascii_start();
        while !rest.is_empty() {
            let end = rest
                .find(|c: char| c == '=' || c.is_ascii_whitespace())
                .unwrap_or(rest.len());
            let name = &rest[..end];
            rest = &rest[end..];
            let mut value = "";
            if let Some(after) = rest.strip_prefix('=') {
                let quoted = after.chars().next().filter(|c| matches!(c, '"' | '\''));
                if let Some(quote) = quoted {
                    let close = after[1..].find(quote)? + 1;
                    value = &after[1..close];
                    rest = &after[close + 1..];
                } else {
                    let close = after
                        .find(|c: char| c.is_ascii_whitespace())
                        .unwrap_or(after.len());
                    value = &after[..close];
                    rest = &after[close..];
                }
            }
            if name == wanted {
                return Some(value);
            }
            rest = rest.trim_ascii_start();
        }
        None
    }

    fn has(&self, attribute: &str) -> bool {
        self.attribute(attribute).is_some()
    }

    fn has_class(&self, class: &str) -> bool {
        self.attribute("class")
            .is_some_and(|classes| classes.split_ascii_whitespace().any(|own| own == class))
    }
}

/// Whether a card's body opens with an unframed table (after a heading only a
/// screen reader meets), so the table's notch sits above the card.
pub fn opens_with_table(body: &str) -> bool {
    let mut own = elements(body).filter(|element| element.depth == 0);
    let table = match own.next() {
        Some(first) if first.has_class("sr-only") => own.next(),
        first => first,
    };
    table.is_some_and(|table| table.has("data-table-frame") && table.has("data-unframed"))
}

/// Whether a table cell holds a link or a control that opens its record.
pub fn opens_record(cell: &str) -> bool {
    elements(cell).any(|element| {
        (element.name == "a" && element.has("href")) || element.has("data-record-select")
    })
}

/// Whether a cell holds a connection's status with its own second line, whose
/// parts take places of their own on a phone card.
pub fn has_connection_status(cell: &str) -> bool {
    elements(cell).any(|element| element.depth == 0 && element.has_class("ui-connection-status"))
}

fn is_inline_editor(element: &Element<'_>) -> bool {
    matches!(
        element.attribute("data-hook"),
        Some("InlineEdit" | "InlineLongText" | "InlineChoice" | "InlineForm" | "InlinePicker")
    )
}

/// Whether an element matches `predicate` outside every element `skip` names
/// (and outside their contents).
fn any_outside(
    cell: &str,
    skip: impl Fn(&Element<'_>) -> bool,
    mut predicate: impl FnMut(&Element<'_>) -> bool,
) -> bool {
    let mut skipped: Option<usize> = None;
    for element in elements(cell) {
        if let Some(depth) = skipped {
            if element.depth > depth {
                continue;
            }
            skipped = None;
        }
        if skip(&element) {
            skipped = Some(element.depth);
            continue;
        }
        if predicate(&element) {
            return true;
        }
    }
    false
}

fn any_non_inline(cell: &str, predicate: impl FnMut(&Element<'_>) -> bool) -> bool {
    any_outside(cell, is_inline_editor, predicate)
}

/// Whether a table cell holds its row's own record link or select control,
/// one outside every related-record pill. A phone card then taps as that
/// record, and a pill beside it taps only as itself.
pub fn opens_own_record(cell: &str) -> bool {
    any_outside(
        cell,
        |element| element.has("data-related-record"),
        is_record_control,
    )
}

/// Whether a table cell holds a related-record pill that opens its record.
pub fn has_linked_pill(cell: &str) -> bool {
    let mut pill: Option<usize> = None;
    for element in elements(cell) {
        if let Some(depth) = pill {
            if element.depth > depth {
                if is_record_control(&element) {
                    return true;
                }
                continue;
            }
            pill = None;
        }
        if element.has("data-related-record") {
            pill = Some(element.depth);
        }
    }
    false
}

/// A link or control that opens a record (`lists::record_link`).
fn is_record_control(element: &Element<'_>) -> bool {
    (element.name == "a" && element.has("data-record-link")) || element.has("data-record-select")
}

/// Whether a table cell holds a row action control (a button, a form, a
/// button-styled link, or a submitting link) outside an inline field editor.
/// Record-select buttons, copy icons, and on/off switch toggles are excluded so
/// record links stay on the card name and labelled controls keep their field
/// label.
pub fn has_action_control(cell: &str) -> bool {
    any_non_inline(cell, |element| {
        if element.name.eq_ignore_ascii_case("form") {
            return true;
        }
        if element.name.eq_ignore_ascii_case("button") {
            return !element.has("data-record-select")
                && !element.has("data-copy-button")
                && element.attribute("role") != Some("switch");
        }
        if element.name.eq_ignore_ascii_case("a") && !element.has("data-record-link") {
            return element.has_class("ui-button")
                || element.has_class("ui-icon-button")
                || element.has_class("nav-icon-button")
                || element.has_class("ui-named-action")
                || element.has("data-method");
        }
        false
    })
}

/// Whether a table cell holds an on/off toggle switch outside an inline field
/// editor.
pub fn has_switch_control(cell: &str) -> bool {
    any_non_inline(cell, |element| {
        element.name.eq_ignore_ascii_case("button") && element.attribute("role") == Some("switch")
    })
}

/// Whether a table cell holds a plain hyperlink (not a record link) outside an
/// inline field editor, used when an "Actions" column holds links such as
/// `ActionLink`.
pub fn has_action_link(cell: &str) -> bool {
    any_non_inline(cell, |element| {
        element.name.eq_ignore_ascii_case("a")
            && element.has("href")
            && !element.has("data-record-link")
    })
}

/// Where a phone card puts its row's actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowActions {
    /// Nothing to press, so the card keeps no room.
    None,
    /// One or two bare icons beside the name.
    Inline,
    /// Named, worded or more actions on a line of their own.
    Below,
}

impl RowActions {
    pub fn of(actions: &str) -> Self {
        let (mut any, mut worded, mut own) = (false, false, 0usize);
        for element in elements(actions) {
            any |= matches!(element.name, "a" | "button");
            worded |= element.has_class("ui-named-action") || element.has_class("ui-button");
            own += usize::from(element.depth == 0);
        }
        match (any, worded || own > 2) {
            (false, _) => Self::None,
            (true, false) => Self::Inline,
            (true, true) => Self::Below,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Inline => "inline",
            Self::Below => "below",
        }
    }
}
