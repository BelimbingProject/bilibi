//! Small Askama templates for `/users` table cells and page shell.
use askama::Template;
use bilibi_ui::{Html, Instant};

#[derive(Template)]
#[template(
    source = r#"<div class="flex items-center gap-3">{% if avatar %}<span class="grid size-8 shrink-0 place-items-center rounded-full bg-surface-sunken text-xs font-semibold text-ink">{{ initials }}</span>{% endif %}{{ name }}</div>"#,
    ext = "html"
)]
pub(super) struct NameCell<'a> {
    pub avatar: bool,
    pub initials: &'a str,
    pub name: Html,
}

#[derive(Template)]
#[template(
    source = r#"<span class="font-medium text-ink-strong">{{ name }}</span>"#,
    ext = "html"
)]
pub(super) struct PlainName<'a> {
    pub name: &'a str,
}

#[derive(Template)]
#[template(
    source = r#"<span class="whitespace-nowrap text-ink-muted">{{ text }}</span>"#,
    ext = "html"
)]
pub(super) struct Muted<'a> {
    pub text: &'a str,
}

#[derive(Template)]
#[template(
    source = r#"<div class="flex flex-wrap gap-1.5">{% for badge in badges %}{{ badge }}{% endfor %}{% if badges.is_empty() %}<span class="text-ink-faint">—</span>{% endif %}</div>"#,
    ext = "html"
)]
pub(super) struct RolesCell {
    pub badges: Vec<Html>,
}

#[derive(Template)]
#[template(
    source = r#"{% import "flex_table.html" as flex %}<span class="whitespace-nowrap tabular-nums text-ink-muted">{% call flex::instant(id=id, i=i) %}{% endcall %}</span>"#,
    ext = "html"
)]
pub(super) struct CreatedCell<'a> {
    pub id: &'a str,
    pub i: Instant,
}

#[derive(Template)]
#[template(
    source = r#"<div class="flex items-center justify-end gap-1">{{ add_to }}{{ reset }}{{ impersonate }}{{ change_roles }}{{ resend }}{{ revoke }}{{ delete }}</div>"#,
    ext = "html"
)]
pub(super) struct Actions {
    /// "Non-local actions": pages of other modules that take a staff
    /// account ("Add to team"), offered only when one accepts it.
    pub add_to: Html,
    pub reset: Html,
    pub impersonate: Html,
    /// An invited row's "Change roles": Invite User sends its open invitation
    /// again with other roles (an invited account has no page of its own yet).
    pub change_roles: Html,
    /// An invited row's "Send again": a fresh link for the same invitation.
    pub resend: Html,
    pub revoke: Html,
    pub delete: Html,
}

#[derive(Template)]
#[template(
    source = r#"{{ flash }}{{ header }}{{ missing }}{{ toolbar }}{{ card }}{{ dialog }}"#,
    ext = "html"
)]
pub(super) struct Body {
    pub flash: Html,
    pub header: Html,
    pub missing: Html,
    pub toolbar: Html,
    pub card: Html,
    pub dialog: Html,
}

#[derive(Template)]
#[template(
    source = r#"<h2 id="users-table-title" class="sr-only">Workspace users</h2>{{ table }}"#,
    ext = "html"
)]
pub(super) struct CardBody {
    pub table: Html,
}
