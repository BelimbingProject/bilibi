//! The company list's specification, filters and agent page metadata.
use super::*;

pub(super) static LIST_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    let mut spec = ListSpec {
        sortable: BTreeMap::from([
            ("name".into(), SortDir::Asc),
            ("status".into(), SortDir::Asc),
            ("jurisdiction".into(), SortDir::Asc),
            ("created_at".into(), SortDir::Asc),
        ]),
        default_sort: Some("name".into()),
        page_size_param: "per_page".into(),
        page_size_aliases: vec!["size".into(), "perPage".into()],
        invalid_page_size: bilibi_ui::list_state::InvalidPageSize::Default,
        param_names: bilibi_ui::list_state::ParamNames {
            sort_by: "sort".into(),
            sort_dir: "dir".into(),
            ..Default::default()
        },
        filters: BTreeMap::from([
            (
                "status".into(),
                Filter::one_of(&["", "active", "suspended", "pending", "archived"], ""),
            ),
            ("own".into(), Filter::one_of(&["", "own", "other"], "")),
            ("relationship".into(), Filter::string("")),
        ]),
        omit_defaults: true,
        ..ListSpec::default()
    };
    if let Ok(fields) = crate::field_contributions::definitions() {
        for (_, field) in fields {
            spec.sortable.insert(field.id.into(), SortDir::Asc);
        }
    }
    spec.shared().expect("company list specification")
});
/// The list's state. A tenant's custom fields sort under their own `cf_<key>`
/// names, which differ per tenant, so the specification is the static one plus
/// the keys this tenant currently has.
pub(super) fn list_state(
    values: &HashMap<String, String>,
    custom_sorts: &[String],
) -> Result<ListState> {
    let mut values = values.clone();
    if !values.contains_key("search") {
        if let Some(q) = values.get("q").cloned() {
            values.insert("search".into(), q);
        }
    }
    if !values.contains_key("status") {
        if let Some(status) = values.get("status_filter").cloned() {
            values.insert("status".into(), status);
        }
    }
    let spec = if custom_sorts.is_empty() {
        LIST_SPEC.clone()
    } else {
        let mut spec = (**LIST_SPEC).clone();
        for id in custom_sorts {
            spec.sortable.insert(id.clone(), SortDir::Asc);
        }
        spec.shared().map_err(|_| Error::Internal)?
    };
    ListState::parse(&values, spec).map_err(|_| Error::Internal)
}
/// The several-choices fields a form posted (`cf_<key>[]`, one value per
/// tick), each kept as its codes joined by commas (a code never holds one).
pub(super) fn ticked(payload: &Value, previous: &HashMap<String, String>) -> Vec<(String, String)> {
    payload
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.starts_with("cf_") && key.ends_with("[]"))
        .filter_map(|(key, value)| {
            let codes: Vec<&str> = value
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .filter(|code| !code.is_empty())
                .collect();
            let held: Vec<&str> = previous
                .get(key)
                .map_or("", String::as_str)
                .split(',')
                .filter(|code| !code.is_empty())
                .collect();
            let ordered = if codes.len() > bilibi_picklists::VALUES_MAX {
                codes
            } else {
                held.iter()
                    .filter(|code| codes.contains(code))
                    .chain(codes.iter().filter(|code| !held.contains(code)))
                    .copied()
                    .collect()
            };
            Some((key.clone(), ordered.join(",")))
        })
        .collect()
}
pub(super) fn bounded_filter(value: &str, max: usize) -> String {
    let mut end = value.len().min(max);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}
pub(super) fn parse_filters(values: &HashMap<String, String>) -> Option<Vec<crate::FieldFilter>> {
    let Some(raw) = values.get("field_filters") else {
        return Some(Vec::new());
    };
    if raw.len() > crate::list_fields::MAX_FILTER_BYTES {
        return None;
    }
    let filters: Vec<crate::FieldFilter> = serde_json::from_str(raw).ok()?;
    if filters.len() > crate::list_fields::MAX_FILTERS
        || filters.iter().any(|f| {
            f.field.len() > 160
                || f.operator.len() > 20
                || f.value.len() > crate::list_fields::MAX_FILTER_DRAFT_BYTES
        })
    {
        return None;
    }
    Some(filters)
}
pub(super) fn filter_drafts(values: &HashMap<String, String>) -> Vec<crate::FieldFilter> {
    parse_filters(values).unwrap_or_default()
}
pub(super) fn filter_notice(values: &HashMap<String, String>) -> String {
    if parse_filters(values).is_none() {
        "The filter link is invalid or exceeds the supported limit. Re-enter the filters.".into()
    } else {
        String::new()
    }
}
pub(super) fn query_params(state: &ListState) -> Params {
    Params {
        page: state.page as i64,
        size: state.page_size as i64,
        sort: state.sort_by.clone().unwrap_or_else(|| "name".into()),
        dir: state.sort_dir.unwrap_or_default().key().into(),
        q: state.search.clone(),
        status: state.filters.get("status").cloned().unwrap_or_default(),
        own: match state.filters.get("own").map(String::as_str) {
            Some("own") => Some(true),
            Some("other") => Some(false),
            _ => None,
        },
        relationship: state
            .filters
            .get("relationship")
            .cloned()
            .unwrap_or_default(),
        field_filters: Vec::new(),
    }
}

pub(super) fn agent_filter_details<'a>(
    client: &'a tokio_postgres::Client,
    scope: &'a Scope,
) -> bilibi_grid::PageDetailsFuture<'a> {
    Box::pin(async move {
        let masked = crate::field_contributions::effective_restrictions(client, scope).await?;
        let catalog = bilibi_grid::Catalog::for_scope(client, scope).await?;
        let fields = crate::list_fields::available(client, scope, &catalog, &masked).await?;
        Ok(fields.iter().filter(|field| field.kind.filterable()).map(|field| serde_json::json!({
            "key":"field_filters", "type":"field_condition", "field":field.id, "label":field.label,
            "operators":crate::list_fields::operators(&field.kind).iter().map(|(key, _)| *key).collect::<Vec<_>>()
        })).collect())
    })
}

pub(super) async fn list_masked(
    client: &tokio_postgres::Client,
    scope: &Scope,
) -> Result<std::collections::HashSet<String>> {
    let mut masked = crate::field_contributions::effective_restrictions(client, scope).await?;
    if !crate::standing::readable(client, scope).await? {
        masked.insert("relationship".into());
    }
    Ok(masked)
}

pub(super) fn agent_columns<'a>(
    client: &'a tokio_postgres::Client,
    scope: &'a Scope,
    views: Arc<bilibi_grid::PageViews>,
) -> bilibi_grid::PageColumnsFuture<'a> {
    Box::pin(async move {
        let masked = list_masked(client, scope).await?;
        let custom = crate::field_contributions::custom_fields()?
            .active(
                client,
                scope,
                crate::field_contributions::CUSTOM_RECORD_TYPE,
            )
            .await?;
        views::columns(views, &masked, &custom)
    })
}

bilibi_grid::contribute_page_metadata!(
    "core/company",
    "core/company.grid-page",
    "companies",
    None,
    crate::contributions::LIST,
    Some(|| LIST_SPEC.clone()),
    &[(
        "field_filters",
        "JSON array of field, operator and value conditions; use fields offered by the company list"
    )],
    Some(agent_filter_details),
    agent_columns
);
