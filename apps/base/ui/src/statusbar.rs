//! A tag in the status bar's centre that opens a panel: the AI tag Core Agent
//! Access contributes through the `shell.ai` embed. The tag is drawn like the
//! instance status (`templates/feedback.html`, `statusbar_tag`): the same text
//! in a bordered box in every state, so the border weight and the title repeat
//! the state and colour is never the only cue. The panel (`statusbar_panel`)
//! opens upward over the bar, spans the viewport on a phone, and its open or
//! closed state belongs to the shell's disclosure controller
//! (`assets/shell.js`), as the bell's dropdown does.
use askama::Template;

/// The button in the status bar. `quiet` draws the faint border of an idle
/// state (no AI app connected). The `on`, `warning` and `error` states use
/// their matching semantic colours; other active states are neutral.
/// `title` is the tooltip and the accessible name, so it names the state in
/// words ("No AI app connected" or "Claude · last used 5 min ago").
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "feedback.html" as ui %}{% call ui::statusbar_tag(tag=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct StatusbarTag<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub title: &'a str,
    /// The id of the panel it opens (`aria-controls`).
    pub controls: &'a str,
    /// A word for the state, stamped as `data-state` for styling and proof.
    pub state: &'a str,
    pub quiet: bool,
}

/// A shell-mounted status bar tag and its shared disclosure panel. Keep the
/// root even when empty so the live shell can show a newly arrived status.
#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "feedback.html" as fb %}{% import "components.html" as c %}<div id="{{ id }}" data-target="{{ id }}" class="relative flex min-w-0 items-center gap-1.5 empty:hidden">{% if visible %}{{ tag|safe }}{{ actions|safe }}{% call fb::statusbar_panel(id=panel_id, label=label, align_left=align_left) %}<div role="dialog" aria-label="{{ label }}"><div class="flex items-center justify-end gap-1 px-2 pt-1">{{ tools|safe }}<button type="button" data-statusbar-close aria-label="Close {{ label }}" class="ui-icon-button rounded-sm p-1 text-ink-muted hover:bg-surface-sunken focus-visible:ring-2 focus-visible:ring-brand-strong">{% call c::icon(name="close", class="size-4") %}{% endcall %}</button></div><div class="max-h-[70vh] space-y-2 overflow-y-auto p-3">{{ body|safe }}</div></div>{% endcall %}{% endif %}</div>"#,
    ext = "html"
)]
pub struct StatusbarPanel<'a> {
    pub id: &'a str,
    pub panel_id: &'a str,
    pub label: &'a str,
    pub visible: bool,
    /// Align the panel's left edge with the tag from `sm`; otherwise centre it.
    pub align_left: bool,
    pub tag: crate::Html,
    /// Optional inline controls placed beside the tag on the status bar.
    pub actions: crate::Html,
    /// Optional panel-level tools in the panel's top row, beside Close (its
    /// copy icon, for a panel whose body is copied whole).
    pub tools: crate::Html,
    pub body: crate::Html,
}
