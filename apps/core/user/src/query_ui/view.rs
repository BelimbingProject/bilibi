//! Shared Header and Form own layout.
use super::*;
use askama::Template;
use bilibi_audit::console::ConsoleResult;
use bilibi_datetime::{Format, Precision};
use bilibi_ui::{
    flex_table::{FlexColumn, FlexRow, FlexTable, Instant},
    list_columns::ListColumns,
    Alert, BackLink, Badge, BadgeKind, Button, ButtonVariant, CreateButton, EmptyState, Field,
    FilterToolbar, FlashGroup, FlashMap, Form, Header, Icon, IconButton, InputKind, PageCounts,
    Pagination, RecordLink, StatusKind, TableEmpty, ToolbarControl,
};
use serde_json::Value;

#[derive(Template)]
#[template(path = "database_queries.html")]
struct IndexView {
    flash: Html,
    header: Html,
    toolbar: Html,
    table: Html,
    confirm: Html,
}
#[derive(Template)]
#[template(
    source = r#"<span class="block max-w-xs truncate text-ink-subtle" title="{{ value }}">{{ value }}</span>"#,
    ext = "html"
)]
struct Description<'a> {
    value: &'a str,
}
#[derive(Template)]
#[template(
    source = r#"<div class="inline-flex items-center gap-1.5">{{ duplicate }}{{ delete }}</div>"#,
    ext = "html"
)]
struct RowActions {
    duplicate: Html,
    delete: Html,
}

#[derive(Template)]
#[template(
    source = r#"{% import "flex_table.html" as flex %}<span class="whitespace-nowrap text-ink-subtle">{% call flex::instant(id=id, i=time) %}{% endcall %}</span>"#,
    ext = "html"
)]
struct DateCell {
    id: String,
    time: Instant,
}

fn flash(success: &str, error: &str) -> Result<Html> {
    fragment(&FlashGroup {
        id: "flash-group",
        flash: FlashMap {
            success,
            error,
            ..Default::default()
        },
    })
}
fn confirm(pending: Option<&DeleteTarget>, phrase_error: &str) -> Result<Html> {
    let Some(query) = pending else {
        return Ok(Html::EMPTY);
    };
    let consequence = format!("Delete “{}”?", query.name);
    ConfirmDialog {
        id: "delete-query-confirm",
        consequence: &consequence,
        detail: "This database query and its parameters cannot be restored.",
        confirm: "Delete",
        working: "Deleting…",
        confirm_event: "delete",
        cancel_event: "cancel_delete",
    }
    .typed_with_key(
        &ConfirmPhrase::new(
            "delete-query-phrase",
            bilibi_tenancy::deletion_phrase(&query.name),
        )
        .error(phrase_error),
        &rendered_key(query.id, query.version),
    )
    .map_err(|_| Error::Internal)
}
pub(super) async fn index(
    db: &Db,
    pages: &Pages,
    scope: &Scope,
    list: &ListState,
    columns: &ListColumns,
    found: queries::QueryPage,
    editor: bool,
    pending: Option<&DeleteTarget>,
    phrase_error: &str,
    success: &str,
    error: &str,
) -> Result<String> {
    let client = db.get().await?;
    let locale = pages.locales.resolve(&**client, scope, None).await?.locale;
    let display = pages
        .display
        .display(&**client, scope, None, locale)
        .await?;
    let mut rows = Vec::new();
    // Rendering a column event must retain the add-column query and offers.
    // This static catalogue changes only through ListColumns::handle.
    for query in &found.entries {
        let key = query.id.to_string();
        let mut result = FlexRow::new(&key)
            .slot(
                "name",
                fragment(&RecordLink {
                    workspace: false,
                    kind: "",
                    record_id: &key,
                    href: &format!("{ROOT}/{}", query.slug),
                    class: "font-medium text-action hover:underline",
                    body: Html::text(&query.name),
                })?,
            )
            .slot(
                "description",
                fragment(&Description {
                    value: if query.description.is_empty() {
                        "—"
                    } else {
                        &query.description
                    },
                })?,
            );
        result.dom_id = Some(format!("query-row-{}", query.id));
        for (key, at) in [
            ("created_at", query.created_at),
            ("updated_at", query.updated_at),
        ] {
            let stamp = jiff::Timestamp::try_from(at).map_err(|_| Error::Internal)?;
            let time = display.render(stamp, Format::DateTime, Precision::Minute);
            result = result.slot(
                key,
                fragment(&DateCell {
                    id: format!(
                        "{}-{}",
                        if key == "created_at" {
                            "created"
                        } else {
                            "updated"
                        },
                        query.id
                    ),
                    time: Instant::new(
                        &time.iso,
                        &time.text,
                        &time.company,
                        &time.utc,
                        time.mode.as_str(),
                    ),
                })?,
            );
        }
        if editor {
            let target = rendered_key(query.id, query.version);
            result.actions = fragment(&RowActions {
                duplicate: fragment(&IconButton {
                    id: &format!("duplicate-query-{}", query.id),
                    event: "duplicate",
                    data_role: "write",
                    name: "query",
                    value: &target,
                    ..IconButton::duplicate("Duplicate query")
                })?,
                delete: fragment(&IconButton {
                    id: &format!("delete-query-{}", query.id),
                    event: "request_delete",
                    name: "query",
                    value: &target,
                    ..IconButton::delete("Delete query")
                })?,
            })?;
        }
        rows.push(result);
    }
    let counts = PageCounts::new(list.page, list.page_size, found.total as u64);
    let mut table = FlexTable::new("database-queries-table", columns.flex_columns(), rows)
        .sorted(list.sort_by.as_deref(), list.sort_dir)
        .pagination(Pagination::new(
            "database-queries-pagination",
            counts,
            &SIZES,
        ));
    columns.apply_to(&mut table);
    table.framed = false;
    table.actions = editor;
    table.caption = "Database queries";
    table.empty = Some(TableEmpty::Content(Html::text("No queries found.")));
    let create = if editor {
        fragment(&CreateButton {
            noun: "Query",
            href: &format!("{ROOT}/_new"),
            id: "btn-create-query",
            ..Default::default()
        })?
    } else {
        Html::EMPTY
    };
    IndexView {
        flash: flash(success, error)?,
        header: fragment(&Header {
            title: Html::text("Database queries"),
            subtitle: super::DESCRIPTION,
            actions: create,
            title_actions: Html::EMPTY,
        })?,
        toolbar: fragment(&FilterToolbar::new(
            "database-queries-filters",
            vec![ToolbarControl::search(
                "search-input",
                "search",
                "Search database queries",
                &list.search,
                "Search by name or description...",
            )],
        ))?,
        table: fragment(&table)?,
        confirm: confirm(pending, phrase_error)?,
    }
    .render()
    .map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(path = "database_query.html")]
struct DetailView {
    flash: Html,
    header: Html,
    run: Html,
    details: Html,
    sql: Html,
    caution: Html,
    review: Html,
    error: Html,
    parameters: Vec<Html>,
    results: Html,
    confirm: Html,
}
#[derive(Template)]
#[template(
    source = r#"<span id="query-results-summary">{{ text }}</span>"#,
    ext = "html"
)]
struct Summary {
    text: String,
}
#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::section_heading(id="query-results-heading", title="Results", description_html=summary) %}{% endcall %}"#,
    ext = "html"
)]
struct ResultsHeading {
    summary: Html,
}
#[derive(Template)]
#[template(path = "database_query_results.html")]
struct ResultsView {
    heading: Html,
    table: Html,
}

fn action(
    id: &str,
    event: &str,
    label: &str,
    icon: &str,
    variant: ButtonVariant,
    target: &str,
    working: &str,
) -> Result<Html> {
    let mut body = fragment(&Icon {
        name: icon,
        class: "size-4 mr-1.5",
    })?;
    body.push(&Html::text(label));
    fragment(&Button {
        id,
        event,
        working,
        button_type: "button",
        name: if target.is_empty() { "" } else { "query" },
        value: target,
        body,
        variant,
        ..Default::default()
    })
}
fn editor_field(name: &str, id: &str, value: &str, placeholder: &str, class: &str) -> Field {
    Field::named(name)
        .id(id)
        .value(value)
        .placeholder(placeholder)
        .attr("data-debounce", "150")
        .wrapper_class("mb-0")
        .class(class)
}
pub(super) fn detail(state: &detail::Detail, editor: bool) -> Result<String> {
    let back = fragment(&BackLink {
        id: "database-query-back",
        href: ROOT,
        title: "Back to database queries",
        ..Default::default()
    })?;
    let mut actions = Html::EMPTY;
    if state.saved.is_none() {
        actions.push(&action(
            "btn-discard-query",
            "discard",
            "Discard",
            "close",
            ButtonVariant::Secondary,
            "",
            "",
        )?);
    }
    if editor {
        let target = state
            .saved
            .as_ref()
            .map(|query| rendered_key(query.id, query.version));
        if let Some(target) = &target {
            actions.push(&action(
                "btn-duplicate-query",
                "duplicate",
                "Duplicate",
                "duplicate",
                ButtonVariant::Secondary,
                target,
                "Duplicating…",
            )?);
            actions.push(&action(
                "btn-delete-query",
                "request_delete",
                "Delete",
                "delete",
                ButtonVariant::Danger,
                target,
                "",
            )?);
        }
        actions.push(&action(
            "btn-save-query",
            "save",
            "Save",
            "save",
            ButtonVariant::Primary,
            target.as_deref().unwrap_or_default(),
            "Saving…",
        )?);
    }
    let metadata_field = |name, id, label, value: &str, rows| {
        let field = Field::named(name)
            .id(id)
            .label(label)
            .kind(InputKind::Textarea)
            .attr("rows", rows)
            .value(value)
            .attr("data-debounce", "150");
        if name == "name" {
            field.hint("Example: Active customers")
        } else {
            field
        }
    };
    let mut details = fragment(&Form {
        id: "query-label-form",
        event: "change_field",
        change: true,
        body: fragment(&metadata_field(
            "name",
            "query-name-input",
            "Label",
            &state.draft.name,
            "2",
        ))?,
        ..Default::default()
    })?;
    details.push(&fragment(&Form {
        id: "query-details-form",
        event: "change_field",
        change: true,
        class: "mt-2",
        body: fragment(&metadata_field(
            "description",
            "query-description-input",
            "Description",
            &state.draft.description,
            "3",
        ))?,
        actions,
    })?);
    let dirty = if state.dirty {
        fragment(&Badge {
            kind: BadgeKind::Warning,
            body: Html::text("Unsaved changes"),
            ..Default::default()
        })?
    } else {
        Html::EMPTY
    };
    let sql = editor_field("sql_query", "query-sql-textarea", &state.draft.sql_query, "SELECT * FROM users WHERE id = :id LIMIT 25;", "block w-full rounded-md border border-line bg-surface-sunken font-mono text-xs text-ink px-3 py-1.5 placeholder:text-ink-faint focus:border-brand-strong focus:outline-none focus:ring-1 focus:ring-brand-strong/30").kind(InputKind::Textarea).attr("rows", "5").aria_label("SQL query");
    let parameters = state
        .detected
        .iter()
        .map(|key| {
            fragment(
                &Field::in_form("parameters", key)
                    .id(format!("param-input-{key}"))
                    .label(format!(":{key}"))
                    .wrapper_class("mb-0")
                    .placeholder(format!("Value for :{key}"))
                    .value(
                        state
                            .parameters
                            .get(key)
                            .and_then(|v| v.as_deref())
                            .unwrap_or(""),
                    ),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    DetailView {
        flash: flash(&state.success, "")?,
        header: fragment(&Header {
            title: Html::text(&state.draft.name),
            subtitle: &state.draft.description,
            title_actions: dirty,
            actions: back,
        })?,
        details,
        run: {
            let mut body = fragment(&Icon {
                name: "play",
                class: "size-3.5 mr-1",
            })?;
            body.push(&Html::text("Run query"));
            fragment(&Button {
                id: "btn-run-query",
                event: "run_query",
                variant: ButtonVariant::Primary,
                body,
                ..Default::default()
            })?
        },
        sql: fragment(&sql)?,
        parameters,
        caution: fragment(&Alert {
            id: "database-query-reach-caution",
            kind: StatusKind::Warning,
            class: "mt-2",
            body: Html::text("SQL here can read data from every company, not only yours."),
        })?,
        review: if state.review_notice.is_empty() {
            Html::EMPTY
        } else {
            fragment(&Alert {
                id: "query-sql-review",
                kind: StatusKind::Info,
                class: "mt-2",
                body: Html::text(&state.review_notice),
            })?
        },
        error: if state.error.is_empty() {
            Html::EMPTY
        } else {
            fragment(&Alert {
                id: "query-execution-error",
                kind: StatusKind::Error,
                class: "",
                body: Html::text(&state.error),
            })?
        },
        results: match &state.result {
            Some(result) => results(state, result)?,
            None => Html::EMPTY,
        },
        confirm: confirm(state.pending.as_ref(), &state.phrase_error)?,
    }
    .render()
    .map_err(|_| Error::Internal)
}
#[derive(Template)]
#[template(
    source = r#"<span class="block max-w-sm truncate whitespace-nowrap font-mono text-xs{% if missing %} text-ink-faint{% endif %}">{{ text }}</span>"#,
    ext = "html"
)]
struct ResultCell {
    text: String,
    missing: bool,
}
fn results(state: &detail::Detail, result: &ConsoleResult) -> Result<Html> {
    // Result names may contain spaces, quotes, duplicate names or Unicode. DOM
    // identities use positions; the original names only reach C9's bound sort.
    let all = result
        .columns
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let mut column = FlexColumn::new(&format!("c{i}"), &format!("c{i}"), name).fixed();
            column.sort_key = Some(name.clone());
            column.sortable = !result.columns[..i].contains(name);
            column
        })
        .collect();
    let columns = state
        .columns
        .as_ref()
        .map_or(all, ListColumns::flex_columns);
    let mut rows = Vec::new();
    for (i, values) in result.rows.iter().enumerate() {
        let mut row = FlexRow::new(i.to_string());
        row.dom_id = Some(format!("result-row-{i}"));
        for (index, value) in values.iter().enumerate() {
            row = row.slot(
                &format!("c{index}"),
                fragment(&ResultCell {
                    text: match value {
                        Value::Null => "—".into(),
                        Value::String(value) => value.clone(),
                        _ => value.to_string(),
                    },
                    missing: value.is_null(),
                })?,
            );
        }
        rows.push(row);
    }
    let counts = PageCounts::new(
        result.page as u64,
        result.per_page as u64,
        result.total as u64,
    );
    let mut pagination = Pagination::new("query-results-pagination", counts, &SIZES);
    pagination.filters_event = "result_page_size";
    pagination.page_event = "page_results";
    let mut table = FlexTable::new("query-results-table", columns, rows)
        .sorted(state.sort.as_deref(), state.sort_dir())
        .pagination(pagination);
    table.event = "results_grid";
    table.caption = "Query results";
    table.framed = false;
    table.empty = Some(TableEmpty::State(EmptyState::missing(
        "No rows returned",
        "",
    )));
    if let Some(columns) = &state.columns {
        columns.apply_to(&mut table);
    }
    fragment(&ResultsView {
        heading: fragment(&ResultsHeading {
            summary: fragment(&Summary {
                text: format!(
                    "{} columns · {} total rows",
                    result.columns.len(),
                    result.total
                ),
            })?,
        })?,
        table: fragment(&table)?,
    })
}
