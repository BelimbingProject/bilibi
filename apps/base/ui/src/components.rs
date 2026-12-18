//! Typed variants and view models behind the shared macros in
//! `templates/components.html`. The macros own the DOM; these types own the
//! closed vocabularies (kind, variant, context) and the class decisions that
//! are logic rather than markup. Each wrapper struct renders through the same
//! macro, so there is one markup source per component.
//!
use crate::Html;
use askama::Template;

/// A button is a control, so it wears the ledger geometry every control wears.
/// Each variant owns every color property it sets, including the focus ring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonVariant {
    #[default]
    Secondary,
    Primary,
    Danger,
}

impl ButtonVariant {
    pub fn class(&self) -> &'static str {
        match self {
            Self::Primary => {
                "border-transparent bg-action text-action-ink hover:bg-action-hover shadow-xs focus-visible:ring-brand-strong/30"
            }
            Self::Danger => {
                "border-transparent text-danger hover:bg-danger-surface hover:text-danger-ink hover:underline focus-visible:ring-brand-strong/30"
            }
            Self::Secondary => {
                "border-control-line bg-surface text-ink hover:bg-surface-sunken shadow-xs focus-visible:ring-brand-strong/30"
            }
        }
    }
}

/// Neutral by default; a status color for entity states such as archived.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BadgeKind {
    #[default]
    Neutral,
    Success,
    Warning,
    Danger,
    /// The pill with no colour: the source's `badge` paints only the four
    /// kinds above, and a kind outside them (Audit's `:info` for an updated
    /// record) renders the bare pill. Parity keeps that rendering.
    Plain,
}

impl BadgeKind {
    pub fn class(&self) -> &'static str {
        match self {
            Self::Neutral => "bg-surface-muted text-ink-muted",
            Self::Success => "bg-success-surface text-success-ink",
            Self::Warning => "bg-warning-surface text-warning-ink",
            Self::Danger => "bg-danger-surface text-danger-ink",
            Self::Plain => "",
        }
    }
}

/// `Inline` sits beside a heading or label; `Table` is the repeated table and
/// toolbar action.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IconContext {
    Inline,
    #[default]
    Table,
}

impl IconContext {
    pub fn is_inline(&self) -> bool {
        matches!(self, Self::Inline)
    }

    /// The glyph size of an icon button in this context.
    pub fn icon_class(&self) -> &'static str {
        match self {
            Self::Inline => "size-3.5",
            Self::Table => "size-4",
        }
    }

    /// The glyph of a busy icon button: the same size, spinning.
    pub fn spinner_class(&self) -> &'static str {
        match self {
            Self::Inline => "size-3.5 motion-safe:animate-spin",
            Self::Table => "size-4 motion-safe:animate-spin",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IconKind {
    #[default]
    Neutral,
    Danger,
}

impl IconKind {
    pub fn is_neutral(&self) -> bool {
        matches!(self, Self::Neutral)
    }
}

/// `Nav` is the sidebar pin and tile control: it renders the `nav-icon-button`
/// utility from `assets/css/app.css` instead of repeating that utility list on
/// every button. Other icon buttons keep `Utilities`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Chrome {
    #[default]
    Utilities,
    Nav,
}

impl Chrome {
    pub fn is_nav(&self) -> bool {
        matches!(self, Self::Nav)
    }
}

/// Every screen is one of three kinds, and the width is chosen here and
/// nowhere else: `List` and `Detail` take the full available width, `Form`
/// keeps a full-width header and tab strip with a `max-w-2xl` body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageVariant {
    #[default]
    List,
    Form,
    Detail,
}

impl PageVariant {
    /// The `data-page` value the stylesheet's list-fill rules read.
    pub fn name(&self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Form => "form",
            Self::Detail => "detail",
        }
    }

    /// `List` and `Detail` take the full available width so tables, tabs and
    /// record sections respond to the viewport without artificial margins.
    /// `Form` keeps its header and tab strip full width (so title, subtitle,
    /// Back and tabs sit in the same place on every page) and stops the form
    /// below them at about two fields side by side (`max-w-2xl`).
    pub fn width(&self) -> &'static str {
        match self {
            Self::List | Self::Detail => "w-full",
            Self::Form => "w-full [&>:not([data-page-header]):not([data-hook=TabStrip])]:max-w-2xl",
        }
    }
}

/// Numeric values use the larger tabular treatment; `Text` is a storage or
/// scope description.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatKind {
    #[default]
    Number,
    Text,
}

impl StatKind {
    pub fn class(&self) -> &'static str {
        match self {
            Self::Text => "truncate text-sm",
            Self::Number => "text-xl tabular-nums",
        }
    }
}

/// How urgently a stat strip value asks to be read: the owner decides the
/// threshold. A warning or danger tone tints the value, shows an icon beside
/// it and names the tone to assistive technology, so colour is never the only
/// signal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatTone {
    #[default]
    Neutral,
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
            Self::Warning => "warning",
            Self::Danger => "danger",
        }
    }

    /// The value's colour; a link keeps its link colour when neutral.
    pub fn value_class(&self) -> &'static str {
        match self {
            Self::Neutral => "text-ink-strong",
            Self::Warning => "text-warning-ink",
            Self::Danger => "text-danger-ink",
        }
    }

    /// The item's left rule.
    pub fn rule_class(&self) -> &'static str {
        match self {
            Self::Neutral => "border-line",
            Self::Warning => "border-warning",
            Self::Danger => "border-danger",
        }
    }

    pub fn icon(&self) -> &'static str {
        match self {
            Self::Neutral => "",
            Self::Warning => "warning",
            Self::Danger => "error",
        }
    }

    pub fn icon_class(&self) -> &'static str {
        match self {
            Self::Neutral => "",
            Self::Warning => "mr-1 inline-block size-4 align-[-0.125em] text-warning",
            Self::Danger => "mr-1 inline-block size-4 align-[-0.125em] text-danger",
        }
    }

    /// The word a screen reader hears before the value.
    pub fn word(&self) -> &'static str {
        match self {
            Self::Neutral => "",
            Self::Warning => "Warning",
            Self::Danger => "Critical",
        }
    }
}

/// One label and value of a stat strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatItem {
    pub label: String,
    pub value: String,
    pub kind: StatKind,
    /// When set, the value is a link to this address.
    pub href: String,
    /// Neutral unless the owner marks the value as a warning or danger.
    pub tone: StatTone,
}

impl StatItem {
    pub fn number(label: impl Into<String>, value: impl ToString) -> Self {
        Self {
            label: label.into(),
            value: group_integer_digits(value.to_string()),
            kind: StatKind::Number,
            href: String::new(),
            tone: StatTone::Neutral,
        }
    }

    pub fn text(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            kind: StatKind::Text,
            href: String::new(),
            tone: StatTone::Neutral,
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
        }
    }

    /// Mark the value as a warning or danger, such as a count over its limit.
    pub fn tone(mut self, tone: StatTone) -> Self {
        self.tone = tone;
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

/// The one treatment for a demoted secondary action: a quiet labelled control
/// in `text-link` that darkens on hover. `back_link` and `action_link` apply it
/// themselves; it is public for the one member that is structurally not a
/// link, a disclosure button such as the record-history trigger. Do not use it
/// to style a control that changes data: that control is a button.
pub const DEMOTED_ACTION_CLASS: &str = "inline-flex items-center gap-1 whitespace-nowrap text-sm text-link transition-colors hover:text-ink focus-visible:outline-none focus-visible:rounded-sm focus-visible:ring-1 focus-visible:ring-brand-strong/40";

/// The default `count` of `section_heading`: no badge.
pub const NO_COUNT: Option<usize> = None;

/// A live panel target for hosts that place a panel outside the section stack.
/// The stable wrapper preserves the provider's fragment during parent patches.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::live_panel_anchor(id=id) %}{% endcall %}"#,
    ext = "html"
)]
pub struct LivePanelAnchor<'a> {
    pub id: &'a str,
}

/// Record sections followed by live panels, with the standard section gap.
/// Pass only the bottom-stack `PanelSpec::id` values, once each, in display
/// order. Render header and other standalone targets with `LivePanelAnchor`.
/// See the panel layout contract in `docs/live-pages.md`.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::live_panel_stack(parts=parts, panel_ids=panel_ids) %}{% endcall %}"#,
    ext = "html"
)]
pub struct LivePanelStack<'a> {
    pub parts: &'a [Html],
    pub panel_ids: &'a [&'a str],
}

fn class_tokens(class: &str) -> impl Iterator<Item = &str> {
    class.split_whitespace()
}

/// The utility after its variant prefixes (`sm:`, `hover:`), without a leading
/// or trailing `!` or a leading `-`, so `sm:!-mt-4`, `-mt-4` and `max-w-none!`
/// are judged like their base utility.
fn bare_utility(token: &str) -> &str {
    let utility = token.rsplit(':').next().unwrap_or(token);
    let utility = utility.strip_prefix('!').unwrap_or(utility);
    let utility = utility.strip_suffix('!').unwrap_or(utility);
    utility.strip_prefix('-').unwrap_or(utility)
}

fn starts_with_any(utility: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| utility.starts_with(prefix))
}

/// Vertical margin and `space-y` choose a gap between blocks. The page rhythm,
/// `stack` and `form` own those gaps (`DESIGN.md`, Compact scale).
fn is_vertical_margin(token: &str) -> bool {
    starts_with_any(bare_utility(token), &["mt-", "mb-", "my-", "space-y-"])
}

/// Page width and horizontal centring are owned by [`PageVariant`] (`DESIGN.md`,
/// Page layout). A caller's `max-w-*` or `mx-auto` would override that shared
/// layout, so it is discarded.
fn is_page_width_override(token: &str) -> bool {
    let utility = bare_utility(token);
    utility.starts_with("max-w-") || utility == "mx-auto"
}

fn is_padding(token: &str) -> bool {
    starts_with_any(
        bare_utility(token),
        &["p-", "px-", "py-", "pt-", "pr-", "pb-", "pl-", "ps-", "pe-"],
    )
}

fn keep_classes(class: &str, drop: impl Fn(&str) -> bool) -> String {
    class_tokens(class)
        .filter(|token| !drop(token))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Classes on `ui::page`. A caller's `space-y-*`, vertical margin, `max-w-*`
/// or `mx-auto` would override the shared page rhythm or `PageVariant` width,
/// so they are discarded. Padding stays: the component specimens frame a page
/// in a dashed box.
pub fn page_class(class: &str) -> String {
    keep_classes(class, |token| {
        is_vertical_margin(token) || is_page_width_override(token)
    })
}

/// Classes on the card's outer element. The gap between cards is the page
/// rhythm, never a caller's `mt-*`.
pub fn card_outer_class(class: &str) -> String {
    keep_classes(class, is_vertical_margin)
}

/// Classes on `section_heading`. Padding (`p-5 pb-0`) and vertical margin
/// would move the heading off the 8 px / 12 px rhythm the page draws for it.
pub fn section_heading_class(class: &str) -> String {
    keep_classes(class, |token| {
        is_vertical_margin(token) || is_padding(token)
    })
}

/// `.ui-form` owns its vertical column layout (`display: flex; flex-direction:
/// column; align-items: stretch`). Horizontal flex-container or cross-axis
/// alignment utilities (`items-end`, `flex-row`, `flex-wrap`) belong on a
/// child wrapper inside the form, never on the form itself.
fn is_form_layout_conflict(token: &str) -> bool {
    let utility = bare_utility(token);
    utility.starts_with("items-")
        || matches!(
            utility,
            "flex"
                | "inline-flex"
                | "flex-row"
                | "flex-row-reverse"
                | "flex-wrap"
                | "flex-wrap-reverse"
                | "flex-nowrap"
        )
}

/// Classes on `form`. The form owns its vertical column stack, the 12 px field
/// gap and the 16 px before its actions; a caller's `space-y-*`, vertical
/// margin, padding (`p-4` inside a card), or conflicting flex-container /
/// alignment classes (`items-*`, `flex`, `flex-row`, `flex-wrap`) are discarded.
pub fn form_class(class: &str) -> String {
    keep_classes(class, |token| {
        is_vertical_margin(token) || is_padding(token) || is_form_layout_conflict(token)
    })
}

/// `inner_class` carrying `p-0` is the flat-corner signal: a card framing a
/// table and its pager drops its radius so the table picks up no corner.
pub fn card_flat(inner_class: &str) -> bool {
    class_tokens(inner_class).any(|token| token == "p-0")
}

/// The shared card owns its padding: 12px, or zero for a flat table frame.
/// Retain layout classes but discard legacy padding overrides, including
/// responsive ones, so an existing caller cannot undo the compact scale.
pub fn card_body_class(inner_class: &str) -> String {
    let mut classes = vec![if card_flat(inner_class) {
        "p-0"
    } else {
        "p-panel"
    }];
    classes.extend(class_tokens(inner_class).filter(|token| {
        let utility = token.rsplit(':').next().unwrap_or(token);
        !["p-", "px-", "py-", "pt-", "pr-", "pb-", "pl-", "ps-", "pe-"]
            .iter()
            .any(|prefix| utility.starts_with(prefix))
    }));
    classes.join(" ")
}

/// The shared button owns its size: 24 px with 8 px side padding, on every
/// pointer and width (`DESIGN.md`, Compact scale). Retain a caller's layout
/// classes (`w-full`, `ml-auto`) but discard its padding, height and text-size
/// utilities, including responsive and state-prefixed ones, so a page cannot
/// give itself a larger or smaller button. The `button` macro applies it.
pub fn button_class(class: &str) -> String {
    const SIZE_PREFIXES: [&str; 13] = [
        "p-", "px-", "py-", "pt-", "pr-", "pb-", "pl-", "ps-", "pe-", "h-", "min-h-", "max-h-",
        "leading-",
    ];
    const TEXT_SIZES: [&str; 10] = [
        "text-xs",
        "text-sm",
        "text-base",
        "text-lg",
        "text-xl",
        "text-2xl",
        "text-3xl",
        "text-4xl",
        "text-5xl",
        "text-[",
    ];
    class_tokens(class)
        .filter(|token| {
            let utility = token.rsplit(':').next().unwrap_or(token);
            !SIZE_PREFIXES
                .iter()
                .any(|prefix| utility.starts_with(prefix))
                && !TEXT_SIZES.iter().any(|size| {
                    utility == *size
                        || utility.starts_with(&format!("{size}/"))
                        || (size.ends_with('[') && utility.starts_with(size))
                })
        })
        .collect::<Vec<_>>()
        .join(" ")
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

/// A named action icon or SVG from the embedded `crate::Icons` catalogue.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::icon(name=name, class=class) %}{% endcall %}"#,
    ext = "html"
)]
pub struct Icon<'a> {
    pub name: &'a str,
    pub class: &'a str,
}

impl<'a> Icon<'a> {
    pub fn new(name: &'a str) -> Self {
        Self {
            name,
            class: "size-4",
        }
    }
}

/// The company mark or account picture used by authenticated chrome and its
/// editors. A fixed box keeps the shell still while an uploaded image loads;
/// the fallback occupies that same box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IdentityImageKind {
    #[default]
    Company,
    Person,
}

impl IdentityImageKind {
    pub fn is_company(&self) -> bool {
        matches!(self, Self::Company)
    }

    pub fn box_class(&self) -> &'static str {
        match self {
            Self::Company => "rounded-sm bg-surface-sunken text-ink-subtle",
            Self::Person => "rounded-full bg-action text-action-ink",
        }
    }

    pub fn image_class(&self) -> &'static str {
        match self {
            Self::Company => "object-contain",
            Self::Person => "object-cover",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IdentityImageSize {
    #[default]
    Shell,
    Preview,
}

impl IdentityImageSize {
    pub fn box_class(&self) -> &'static str {
        match self {
            Self::Shell => "size-4 text-[0.5rem]",
            Self::Preview => "size-10 text-xs",
        }
    }

    pub fn icon_class(&self) -> &'static str {
        match self {
            Self::Shell => "size-4",
            Self::Preview => "size-6",
        }
    }

    pub fn pixels(&self) -> u8 {
        match self {
            Self::Shell => 16,
            Self::Preview => 40,
        }
    }
}

#[derive(Template, Debug)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::identity_image(id=id, src=src, kind=kind, size=size, initials=initials) %}{% endcall %}"#,
    ext = "html"
)]
pub struct IdentityImage<'a> {
    pub id: &'a str,
    pub src: &'a str,
    pub kind: IdentityImageKind,
    pub size: IdentityImageSize,
    pub initials: &'a str,
}

impl<'a> IdentityImage<'a> {
    pub fn company(src: Option<&'a str>) -> Self {
        Self {
            id: "",
            src: src.unwrap_or_default(),
            kind: IdentityImageKind::Company,
            size: IdentityImageSize::Shell,
            initials: "",
        }
    }

    pub fn person(src: Option<&'a str>, initials: &'a str) -> Self {
        Self {
            id: "",
            src: src.unwrap_or_default(),
            kind: IdentityImageKind::Person,
            size: IdentityImageSize::Shell,
            initials,
        }
    }

    pub fn preview(mut self) -> Self {
        self.size = IdentityImageSize::Preview;
        self
    }
}

/// A compact status badge. `dot` is kept for source compatibility and ignored.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::badge(kind=kind, dot=dot, class=class) %}{{ body|safe }}{% endcall %}"#,
    ext = "html"
)]
pub struct Badge<'a> {
    pub kind: BadgeKind,
    pub dot: bool,
    pub class: &'a str,
    pub body: Html,
}

impl Badge<'_> {
    pub fn status(kind: BadgeKind, text: &str) -> Self {
        Self {
            kind,
            dot: false,
            class: "",
            body: Html::text(text),
        }
    }
}

/// Render a status badge of `kind` showing `text`.
///
/// Shared helper: `.slot("status", bilibi_ui::status_badge(BadgeKind::Success, "Posted"))`
pub fn status_badge(kind: BadgeKind, text: &str) -> Html {
    // Only escaped text is written to a String, so rendering cannot fail.
    Html::render(&Badge::status(kind, text)).unwrap_or(Html::EMPTY)
}

/// Render the Active (success) or Inactive (neutral) status badge.
///
/// Shared helper: `.slot("status", bilibi_ui::active_badge(account.active))`
pub fn active_badge(active: bool) -> Html {
    if active {
        status_badge(BadgeKind::Success, "Active")
    } else {
        status_badge(BadgeKind::Neutral, "Inactive")
    }
}

/// What a date is, as a day tile shows it: Belimbing's day-type vocabulary
/// (Normal, Rest, Off, Holiday). Base UI keeps the four kinds itself so it
/// imports no calendar module; a calendar maps its own type onto one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DayKind {
    #[default]
    Working,
    /// The weekly rest day.
    Rest,
    /// Another non-working day, such as Saturday in a five-day week.
    Off,
    Holiday,
}

impl DayKind {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Rest => "rest",
            Self::Off => "off",
            Self::Holiday => "holiday",
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Self::Working => "Working",
            Self::Rest => "Rest",
            Self::Off => "Off",
            Self::Holiday => "Holiday",
        }
    }
    /// The day-type tint and ink (`--color-day-*`); a working day keeps the
    /// plain surface.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Working => "bg-surface text-ink",
            Self::Rest => "bg-day-rest text-day-rest-ink",
            Self::Off => "bg-day-off text-day-off-ink",
            Self::Holiday => "bg-day-holiday text-day-holiday-ink",
        }
    }
}

/// The column names of a month grid, Monday first (ISO 8601).
pub const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/// One resolved day (Belimbing `x-ui.day-tile`): `date` as shown ("31",
/// "Mon 31"), the kind as a tint and a word, and the owner's `lines` of plain
/// text (opening hours, a holiday's name). `description` is the whole day in
/// words for the tooltip and assistive technology, so it repeats what the
/// lines say; `outside` dims a neighbouring month's date in a month grid, and
/// `today` marks the current date as the activity calendar does.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::day_tile(id=id, kind=kind, date=date, description=description, outside=outside, lines=lines, today=today) %}{% endcall %}"#,
    ext = "html"
)]
pub struct DayTile<'a> {
    pub id: &'a str,
    pub kind: DayKind,
    pub date: &'a str,
    pub description: &'a str,
    pub outside: bool,
    pub today: bool,
    pub lines: Vec<String>,
}

/// A month of rendered [`DayTile`]s under [`WEEKDAYS`]: whole weeks, Monday
/// to Sunday, the neighbouring months' dates (`outside`) filling the first
/// and last. `caption` names the month for assistive technology.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::day_month(id=id, caption=caption, tiles=tiles) %}{% endcall %}"#,
    ext = "html"
)]
pub struct DayMonth<'a> {
    pub id: &'a str,
    pub caption: &'a str,
    pub tiles: Vec<Html>,
}

/// A button, or the same control as a link when `href` is set. `busy` renders
/// `aria-busy` and disables the control; a link ignores it. `event` is the
/// browser adapter's `data-event` name; `working` is the label the browser
/// shows while the click's round trip is in flight.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::button(variant=variant, class=class, href=href, id=id, button_type=button_type, name=name, value=value, disabled=disabled, busy=busy, aria_busy=aria_busy, event=event, working=working, download=download, data_key=data_key) %}{{ body|safe }}{% endcall %}"#,
    ext = "html"
)]
pub struct Button<'a> {
    pub variant: ButtonVariant,
    pub class: &'a str,
    pub href: &'a str,
    pub id: &'a str,
    pub button_type: &'a str,
    pub name: &'a str,
    pub value: &'a str,
    pub disabled: bool,
    pub busy: bool,
    /// Announces an in-flight control while retaining its disabled appearance.
    /// `busy` also adds a spinner.
    pub aria_busy: bool,
    pub event: &'a str,
    pub working: &'a str,
    /// With `href`, the link saves its target under this file name instead
    /// of opening it (a `data:` text file the page itself built).
    pub download: &'a str,
    /// Sent with the event as `key` (`data-value-key`): which of several
    /// like controls raised it, such as the field a record picker serves.
    pub data_key: &'a str,
    pub body: Html,
}

/// A copy icon for a text the person pastes elsewhere, carrying the
/// `ClipboardCopy` hook: it writes the clipboard and turns the glyph into a
/// check named "Copied" for a moment. A refused copy changes nothing and
/// nothing goes to the server. `label` is the accessible name and tooltip.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "components.html" as ui %}<span data-hook="ClipboardCopy">{% call ui::copy_button(id=id, text=text, label=label) %}{% endcall %}</span>"#,
    ext = "html"
)]
pub struct CopyButton<'a> {
    pub id: &'a str,
    pub text: &'a str,
    pub label: &'a str,
}

/// A pill toggle switch (`role="switch"`) for an on/off setting; see the
/// `toggle` macro. `label` is the accessible name, `event` the browser
/// adapter's event posted with `name`=`value`.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::toggle(on=on, label=label, id=id, event=event, name=name, value=value, disabled=disabled) %}{% endcall %}"#,
    ext = "html"
)]
pub struct Toggle<'a> {
    pub on: bool,
    pub label: &'a str,
    pub id: &'a str,
    pub event: &'a str,
    pub name: &'a str,
    pub value: &'a str,
    pub disabled: bool,
}

/// A compact icon-only action with an accessible label.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::icon_button(icon=icon, label=label, context=context, kind=kind, chrome=chrome, busy=busy, disabled=disabled, class=class, id=id, href=href, title=title, button_type=button_type, event=event, name=name, value=value, draggable=draggable, data_role=data_role, method=method) %}{% endcall %}"#,
    ext = "html"
)]
pub struct IconButton<'a> {
    pub icon: &'a str,
    pub label: &'a str,
    pub context: IconContext,
    pub kind: IconKind,
    pub chrome: Chrome,
    pub busy: bool,
    pub disabled: bool,
    pub class: &'a str,
    pub id: &'a str,
    pub href: &'a str,
    pub title: &'a str,
    pub button_type: &'a str,
    pub event: &'a str,
    /// Sent as `{name: value}` with the event, like a form button's own value.
    pub name: &'a str,
    pub value: &'a str,
    /// A drag source; `data_role` names it to a controller (`drag-handle`).
    pub draggable: bool,
    pub data_role: &'a str,
    /// With `href`, the HTTP method of a submitting action link (`post`);
    /// `ui.js` sends it with the CSRF token and follows the redirect.
    pub method: &'a str,
}

impl<'a> IconButton<'a> {
    pub fn new(icon: &'a str, label: &'a str) -> Self {
        Self {
            icon,
            label,
            context: IconContext::Table,
            kind: IconKind::Neutral,
            chrome: Chrome::Utilities,
            busy: false,
            disabled: false,
            class: "",
            id: "",
            href: "",
            title: "",
            button_type: "button",
            event: "",
            name: "",
            value: "",
            draggable: false,
            data_role: "",
            method: "",
        }
    }

    /// Destructive table-row delete, remove or clear action (`delete` icon,
    /// `IconKind::Danger`, `IconContext::Table`).
    pub fn delete(label: &'a str) -> Self {
        Self {
            kind: IconKind::Danger,
            ..Self::new("delete", label)
        }
    }

    /// Table-row edit action (`edit` icon, `IconKind::Neutral`,
    /// `IconContext::Table`).
    pub fn edit(label: &'a str) -> Self {
        Self::new("edit", label)
    }

    /// Table-row duplicate action (`duplicate` icon, `IconKind::Neutral`,
    /// `IconContext::Table`).
    pub fn duplicate(label: &'a str) -> Self {
        Self::new("duplicate", label)
    }

    /// Table-row archive or retire action (`archive` icon, `IconKind::Neutral`,
    /// `IconContext::Table`).
    pub fn archive(label: &'a str) -> Self {
        Self::new("archive", label)
    }
}

/// The primary create button of a page header: "+ Noun".
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::create_button(noun=noun, href=href, id=id, class=class, event=event, button_type=button_type) %}{% endcall %}"#,
    ext = "html"
)]
pub struct CreateButton<'a> {
    pub noun: &'a str,
    pub href: &'a str,
    pub id: &'a str,
    pub class: &'a str,
    pub event: &'a str,
    pub button_type: &'a str,
}

/// The demoted "← Back" navigation of a page header.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::back_link(href=href, id=id, title=title, class=class) %}{% endcall %}"#,
    ext = "html"
)]
pub struct BackLink<'a> {
    pub href: &'a str,
    pub id: &'a str,
    pub title: &'a str,
    pub class: &'a str,
}

/// A demoted secondary action as a plain link; `method` marks an action that
/// submits a request rather than navigating.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::action_link(id=id, icon=icon, title=title, href=href, method=method) %}{{ body|safe }}{% endcall %}"#,
    ext = "html"
)]
pub struct ActionLink<'a> {
    pub id: &'a str,
    pub icon: &'a str,
    pub title: &'a str,
    pub href: &'a str,
    pub method: &'a str,
    pub body: Html,
}

/// The page content container at the width of its workflow kind.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::page(id=id, variant=variant, class=class) %}{{ body|safe }}{% endcall %}"#,
    ext = "html"
)]
pub struct Page<'a> {
    pub id: &'a str,
    pub variant: PageVariant,
    pub class: &'a str,
    pub body: Html,
}

/// The page header: title, optional subtitle, title actions and trailing actions.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::header(subtitle=subtitle, title_actions=title_actions, actions=actions) %}{{ title|safe }}{% endcall %}"#,
    ext = "html"
)]
pub struct Header<'a> {
    pub title: Html,
    pub subtitle: &'a str,
    pub title_actions: Html,
    pub actions: Html,
}

/// The heading row of one section on a detail page.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::section_heading(title=title, id=id, count=count, class=class, title_actions=title_actions, description=description, actions=actions) %}{% endcall %}"#,
    ext = "html"
)]
pub struct SectionHeading<'a> {
    pub title: &'a str,
    pub id: &'a str,
    pub count: Option<usize>,
    pub class: &'a str,
    pub title_actions: Html,
    pub description: &'a str,
    pub actions: Html,
}

/// A card container with a subtle border.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::card(id=id, title=title, class=class, inner_class=inner_class, role=role, labelledby=labelledby, in_section=in_section) %}{{ body|safe }}{% endcall %}"#,
    ext = "html"
)]
pub struct Card<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub class: &'a str,
    pub inner_class: &'a str,
    /// A landmark role (`region`) with the heading that labels it.
    pub role: &'a str,
    pub labelledby: &'a str,
    /// An `h2` already heads the part of the page this card is in, so its title
    /// is an `h3`. Otherwise the title is an `h2`, directly under the page title.
    pub in_section: bool,
    pub body: Html,
}

/// A same-origin interactive document whose App protocol is bridged through
/// the mounted page's live state.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::app_frame(id=id, src=src, title=title) %}{% endcall %}"#,
    ext = "html"
)]
pub struct AppFrame<'a> {
    pub id: &'a str,
    pub src: &'a str,
    pub title: &'a str,
}

/// A part of a form most people never need, folded under one line: `title` names it and `summary` says what it holds
/// now ("Source: manual · Unverified"), so a closed fold still reads true.
/// It is a native `<details>`; the live patcher keeps the open state the
/// person gave it, so `open` only decides the first render, and the `Fold`
/// hook (`assets/hooks.js`) opens it whenever `open` turns true later, which
/// is how an error inside it is never hidden.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::fold(id=id, title=title, summary=summary, open=open) %}{{ body|safe }}{% endcall %}"#,
    ext = "html"
)]
pub struct Fold<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub summary: &'a str,
    pub open: bool,
    pub body: Html,
}

/// A card whose whole header row opens and closes its body, for a secondary
/// or rarely used part of a page ("Move to a new phone?"). Use it instead of a
/// `Fold` inside a `Card`. `title` names it, `summary` says what it holds now,
/// and `card_actions` float at the right of the header without toggling it.
/// `id` names the `<details>`, so the `Fold` hook (`assets/hooks.js`) keeps the
/// person's open state across patches and opens it whenever `open` turns true,
/// which is how an error inside it is never hidden; the surface is `{id}-card`.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::expandable_card(id=id, title=title, summary=summary, card_actions=card_actions, open=open) %}{{ body|safe }}{% endcall %}"#,
    ext = "html"
)]
pub struct ExpandableCard<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub summary: &'a str,
    pub card_actions: Html,
    pub open: bool,
    pub body: Html,
}

/// One row of a record's facts; `id` names the value cell.
#[derive(Clone, Debug, Default)]
pub struct Fact<'a> {
    pub title: &'a str,
    pub id: &'a str,
    pub value: Html,
}

/// The facts of one record as a definition list.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::facts(id=id) %}{% for item in items %}{% call ui::fact(title=item.title, id=item.id) %}{{ item.value|safe }}{% endcall %}{% endfor %}{% endcall %}"#,
    ext = "html"
)]
pub struct Facts<'a> {
    pub id: &'a str,
    pub items: Vec<Fact<'a>>,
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

/// A compact strip of related statistics; `href` makes it a quiet link.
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

/// Fragments arranged on one wrapping row with standard 8 px spacing.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::cluster(parts=parts) %}{% endcall %}"#,
    ext = "html"
)]
pub struct Cluster {
    pub parts: Vec<Html>,
}

/// Whole-number completion percentage clamped to `0..=100` for [`ProgressBar`].
pub fn progress_percent(value: &i64, max: &i64) -> i64 {
    let (value, max) = (*value, *max);
    if max <= 0 || value <= 0 {
        0
    } else if value >= max {
        100
    } else {
        (value.saturating_mul(100)) / max
    }
}

/// Safe `max` attribute for `<progress>` (always at least `1`).
pub fn progress_max(max: &i64) -> i64 {
    (*max).max(1)
}

/// A value-driven progress bar built on native `<progress value max>` with
/// tabular percentage and optional caption.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::progress_bar(id=id, label=label, value=value, max=max, caption=caption, kind=kind) %}{% endcall %}"#,
    ext = "html"
)]
pub struct ProgressBar<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub value: i64,
    pub max: i64,
    pub caption: &'a str,
    pub kind: crate::StatusKind,
}
impl Default for ProgressBar<'_> {
    fn default() -> Self {
        Self {
            id: "",
            label: "",
            value: 0,
            max: 0,
            caption: "",
            kind: crate::StatusKind::Info,
        }
    }
}
