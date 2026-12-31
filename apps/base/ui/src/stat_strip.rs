//! Stat strip view models behind `stat_strip` in `templates/components.html`.
use askama::Template;

/// Numeric values use the larger tabular treatment; `Text` is a short
/// non-numeric label or value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatKind {
    #[default]
    Number,
    Text,
}

impl StatKind {
    pub fn class(&self) -> &'static str {
        match self {
            Self::Text => "wrap-anywhere text-sm",
            Self::Number => "text-sm @2xs:text-base @sm:text-xl tabular-nums",
        }
    }
}

/// How urgently a stat strip value asks to be read: the owner decides the
/// threshold. `Success` quietly marks a genuine win (a target met, zero
/// breaches, a tie-out matched) so `Warning` and `Danger` still draw the eye
/// first. Every non-neutral tone tints the value, draws a matching left
/// divider and icon, and names the tone to assistive technology, so colour is
/// never the only signal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatTone {
    #[default]
    Neutral,
    Success,
    Warning,
    Danger,
}

impl StatTone {
    pub fn is_neutral(&self) -> bool {
        *self == Self::Neutral
    }

    /// The `data-tone` value.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Success => "success",
            Self::Warning => "warning",
            Self::Danger => "danger",
        }
    }

    /// The value's colour; a link keeps its link colour when neutral.
    pub fn value_class(&self) -> &'static str {
        match self {
            Self::Neutral => "text-ink-strong",
            Self::Success => "text-success-ink",
            Self::Warning => "text-warning-ink",
            Self::Danger => "text-danger-ink",
        }
    }

    /// The item's left rule. `Success` uses the softer `border-success-line`
    /// so `Warning` and `Danger` still lead the eye.
    pub fn rule_class(&self) -> &'static str {
        match self {
            Self::Neutral => "border-line",
            Self::Success => "border-success-line",
            Self::Warning => "border-warning",
            Self::Danger => "border-danger",
        }
    }

    /// Optional quiet tile tint; `Success` wears a whisper wash that stays
    /// flush with the strip's rhythm while keeping `Warning` and `Danger`
    /// sharper.
    pub fn surface_class(&self) -> &'static str {
        match self {
            Self::Success => "bg-success-surface/65 -my-1 py-1",
            Self::Neutral | Self::Warning | Self::Danger => "",
        }
    }

    pub fn icon(&self) -> &'static str {
        match self {
            Self::Neutral => "",
            Self::Success => "success",
            Self::Warning => "warning",
            Self::Danger => "error",
        }
    }

    pub fn icon_class(&self) -> &'static str {
        match self {
            Self::Neutral => "",
            Self::Success => {
                "mr-1 inline-block size-3 @2xs:size-3.5 @sm:size-4 align-[-0.125em] text-success"
            }
            Self::Warning => {
                "mr-1 inline-block size-3 @2xs:size-3.5 @sm:size-4 align-[-0.125em] text-warning"
            }
            Self::Danger => {
                "mr-1 inline-block size-3 @2xs:size-3.5 @sm:size-4 align-[-0.125em] text-danger"
            }
        }
    }

    /// The word a screen reader hears before the value.
    pub fn word(&self) -> &'static str {
        match self {
            Self::Neutral => "",
            Self::Success => "Good",
            Self::Warning => "Warning",
            Self::Danger => "Critical",
        }
    }
}

/// One label and value of a stat strip. Construct with [`StatItem::number`],
/// [`StatItem::text`] or [`StatItem::link`] and refine with its chained
/// builders.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatItem {
    pub label: String,
    pub value: String,
    pub kind: StatKind,
    /// When set, the value is a link to this address.
    pub href: String,
    /// Neutral unless the owner marks the value as a win, warning or danger.
    pub tone: StatTone,
    /// Optional secondary context line beneath the value (a target, due date
    /// or period comparison).
    pub detail: String,
    /// Optional short explanation shown in an info tooltip beside the label.
    pub hint: String,
}

impl StatItem {
    pub fn number(label: impl Into<String>, value: impl ToString) -> Self {
        Self {
            label: label.into(),
            value: group_integer_digits(value.to_string()),
            kind: StatKind::Number,
            href: String::new(),
            tone: StatTone::Neutral,
            detail: String::new(),
            hint: String::new(),
        }
    }

    pub fn text(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            kind: StatKind::Text,
            href: String::new(),
            tone: StatTone::Neutral,
            detail: String::new(),
            hint: String::new(),
        }
    }

    /// A text value that links somewhere, such as a phone number or a contact.
    pub fn link(
        label: impl Into<String>,
        value: impl Into<String>,
        href: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            kind: StatKind::Text,
            href: href.into(),
            tone: StatTone::Neutral,
            detail: String::new(),
            hint: String::new(),
        }
    }

    /// Choose the typography treatment (`Number` or `Text`).
    pub fn kind(mut self, kind: StatKind) -> Self {
        self.kind = kind;
        self
    }

    /// Make the value a link to `href`.
    pub fn href(mut self, href: impl Into<String>) -> Self {
        self.href = href.into();
        self
    }

    /// Mark the value with a status tone; use `Success` sparingly for genuine
    /// wins and keep routine figures `Neutral`.
    pub fn tone(mut self, tone: StatTone) -> Self {
        self.tone = tone;
        self
    }

    /// Add a quiet secondary context line beneath the value (such as a target,
    /// due date or period comparison).
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    /// Add a short explanation behind an info button beside the label.
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }
}

/// Group plain integer strings with `,` thousands separators (`12345` ->
/// `"12,345"`, `-1234567` -> `"-1,234,567"`). Values that are already
/// formatted or carry non-digit suffixes are returned unchanged.
fn group_integer_digits(raw: String) -> String {
    let (sign, digits) = match raw.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", raw.as_str()),
    };
    if digits.len() <= 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return raw;
    }
    let mut out = String::with_capacity(raw.len() + (digits.len() - 1) / 3);
    out.push_str(sign);
    let first = match digits.len() % 3 {
        0 => 3,
        rem => rem,
    };
    out.push_str(&digits[..first]);
    for chunk in digits.as_bytes()[first..].chunks(3) {
        out.push(',');
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
    }
    out
}

/// Stat strip grid columns: one row for up to three figures; more take two
/// or three a row on a narrow strip and share one row (six at most) once the
/// strip is wide enough.
pub fn stat_strip_columns(count: usize) -> &'static str {
    match count {
        1 => "grid-cols-1",
        2 => "grid-cols-2",
        3 => "grid-cols-3",
        4 => "grid-cols-2 @md:grid-cols-4",
        5 => "grid-cols-3 @2xl:grid-cols-5",
        _ => "grid-cols-3 @3xl:grid-cols-6",
    }
}

/// The item's left divider: a toned item draws its own tone rule, and a
/// neutral item immediately after a `Success` item shares `border-success-line`
/// so an achieved tile's right border aligns in the same subdued colour
/// (including when the `Success` tile starts a row and its own left divider is
/// clipped).
pub fn stat_strip_rule_class(items: &[StatItem], index: &usize) -> &'static str {
    let index = *index;
    let tone = items.get(index).map(|item| item.tone).unwrap_or_default();
    if tone.is_neutral()
        && index > 0
        && items.get(index - 1).map(|item| item.tone) == Some(StatTone::Success)
    {
        StatTone::Success.rule_class()
    } else {
        tone.rule_class()
    }
}

/// Whether any item in the strip has its own link destination. When true and
/// the strip also sets `href`, `stat_strip` renders the header title and arrow
/// as a separate `<a>` instead of wrapping the whole card in `<a>`, avoiding
/// nested anchors while keeping both the card destination and per-count links.
pub fn stat_strip_has_item_links(items: &[StatItem]) -> bool {
    items.iter().any(|item| !item.href.is_empty())
}

/// Read-only key facts contributed to a record page. Empty strips disappear.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% if !items.is_empty() %}{% call ui::stat_strip(id=id, title="Key facts", items=items) %}{% endcall %}{% endif %}"#,
    ext = "html"
)]
pub struct RecordFacts<'a> {
    pub id: &'a str,
    pub items: Vec<StatItem>,
}

/// A compact strip of related statistics. Setting `href` makes the whole card a
/// quiet link when no item has its own `href`, or renders a linked header row
/// with a forward arrow alongside clickable item links.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::stat_strip(id=id, title=title, items=items, href=href) %}{% endcall %}"#,
    ext = "html"
)]
pub struct StatStrip<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub href: &'a str,
    pub items: Vec<StatItem>,
}
