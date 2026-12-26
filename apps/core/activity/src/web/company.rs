//! Choosing an explicit filing company on activity create forms when no desk is
//! selected or when the tenant operates more than one company.
use crate::MANAGE;
use bilibi_database::{Db, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{Button, ButtonVariant, Choice, Combobox, Html};

/// Active operating companies where `scope` may file activities.
pub(crate) async fn writable_companies(db: &Db, scope: &Scope) -> Result<Vec<(i64, String)>> {
    let client = db.get().await?;
    let mut choices = Vec::new();
    for company in bilibi_company::work_companies(&**client, scope, &[MANAGE]).await? {
        if !company.archived
            && bilibi_tenancy::satisfies_sign_in(&**client, scope, company.id).await?
        {
            choices.push((company.id.get(), company.name));
        }
    }
    Ok(choices)
}

pub(crate) async fn may_file(db: &Db, scope: &Scope, may_create: bool) -> Result<bool> {
    Ok(may_create && !writable_companies(db, scope).await?.is_empty())
}

pub(crate) fn create_buttons(prefix: &str) -> Result<Html> {
    let mut actions = Html::EMPTY;
    for (kind, label) in [
        ("call", "Log call"),
        ("meeting", "New meeting"),
        ("task", "New task"),
        ("note", "New note"),
    ] {
        actions.push(&super::render(Button {
            id: &format!("{prefix}-new-{kind}"),
            button_type: "button",
            event: "new",
            name: "kind",
            value: kind,
            variant: if kind == "task" {
                ButtonVariant::Primary
            } else {
                ButtonVariant::default()
            },
            body: Html::text(label),
            ..Button::default()
        })?);
    }
    Ok(actions)
}

/// Default to the writable desk or the sole writable operating company.
pub(crate) fn default_company(
    scope: &Scope,
    companies: &[(i64, String)],
) -> Option<i64> {
    if let Some(id) = crate::store::filing_company(scope) {
        if companies.iter().any(|(cid, _)| *cid == id) {
            return Some(id);
        }
    }
    (companies.len() == 1).then(|| companies[0].0)
}

/// Whether the form should display the Company combobox.
pub(crate) fn show_picker(scope: &Scope, companies: &[(i64, String)]) -> bool {
    match companies {
        [] => false,
        [(id, _)] => crate::store::filing_company(scope) != Some(*id),
        _ => true,
    }
}

/// The searchable Company combobox for an activity form.
pub(crate) fn picker(
    prefix: &str,
    form: &str,
    value: &str,
    companies: &[(i64, String)],
    errors: Vec<String>,
) -> Combobox {
    let mut box_field = Combobox::new(
        format!("{prefix}-company-id"),
        format!("{form}[company_id]"),
    )
    .label("Company")
    .value(value)
    .options(
        companies
            .iter()
            .map(|(id, name)| Choice::new(name.clone(), id.to_string()))
            .collect(),
    )
    .errors(errors);
    box_field.attrs.required = true;
    box_field
}
