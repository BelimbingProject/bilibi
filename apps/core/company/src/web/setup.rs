//! `/setup/platform-operator` (ported
//! from Belimbing's `Setup/PlatformOperator`): designate an existing company
//! of the operator tenant, or create one, as the operator's primary company.
//! `bilibi-web platform-provision` stays the command-line path. The route is
//! an operator page, and each command proves the operator again on its own
//! transaction. Once the operator stands on a company the page sends the
//! reader to that company.
use super::{
    views::{allowed, options, render},
    Flash,
};
use crate::{agent_operations::administration, primary, FieldError};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    BackLink, Button, ButtonVariant, Card, Choice, Combobox, ErrorSummary, Field, FlashMap, Form,
    Header, Html, InputKind, RestrictedField, StatusKind,
};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};

/// The line under the page title, shared with `Page::description` so page search matches it.
pub(super) const DESCRIPTION: &str = "Set the primary operator company.";
/// The create form's fields as (name, label, kind, maxlength): name sits full
/// width at the top, followed by three two-column rows.
const FIELDS: [(&str, &str, InputKind, &str); 7] = [
    ("name", "Name", InputKind::Text, "255"),
    ("legal_name", "Legal name", InputKind::Text, "255"),
    ("jurisdiction", "Jurisdiction", InputKind::Select, "2"),
    (
        "registration_number",
        "Registration number",
        InputKind::Text,
        "255",
    ),
    ("tax_id", "Tax ID", InputKind::Text, "255"),
    ("email", "Email", InputKind::Email, "255"),
    ("website", "Website", InputKind::Text, "255"),
];

#[derive(Template)]
#[template(path = "platform_operator_setup.html")]
struct View<'a> {
    flash: FlashMap<'a>,
    header: Html,
    summary: Html,
    card: Html,
}

#[derive(Template)]
#[template(
    source = r#"{{ lead }}<div class="grid gap-x-4 sm:grid-cols-2">{% for field in rest %}{{ field }}{% endfor %}</div>"#,
    ext = "html"
)]
struct CreateFields {
    lead: Html,
    rest: Vec<Html>,
}

#[derive(Template)]
#[template(
    source = r#"<p id="platform-operator-settled" class="text-sm text-ink-muted">The platform operator stands on <a href="{{ href }}" class="text-action hover:underline">{{ name }}</a>.</p>"#,
    ext = "html"
)]
struct Settled<'a> {
    href: &'a str,
    name: &'a str,
}

pub(crate) struct Setup {
    contracts: Arc<PageContracts>,
    /// `None` until the first draw decides it from whether any company exists.
    select_mode: Option<bool>,
    company_id: String,
    form: HashMap<String, String>,
    errors: Vec<FieldError>,
    flash: Flash,
}
impl Setup {
    pub fn new(contracts: Arc<PageContracts>) -> Self {
        Self {
            contracts,
            select_mode: None,
            company_id: String::new(),
            form: HashMap::new(),
            errors: Vec::new(),
            flash: Flash::default(),
        }
    }

    /// The page, or where to send the reader: the operator's company once it
    /// stands on one.
    async fn draw(&mut self, db: &Db, scope: &Scope) -> Result<LiveBody> {
        let client = db.get().await?;
        if let Some(company) = primary::platform_operator_company(&**client).await? {
            let href = format!("/companies/{}", company.id.get());
            // Without the live socket the page still says where to go.
            let html = render(&Settled {
                href: &href,
                name: &company.display_name,
            })?;
            return Ok(LiveBody {
                html: html.to_string(),
                redirect: Some(href),
                ..LiveBody::default()
            });
        }
        let companies = client
            .query(
                "SELECT id, code, name, legal_name FROM companies WHERE tenant_id = $1 AND deleted_at IS NULL ORDER BY id",
                &[&scope.tenant()],
            )
            .await?;
        let has_companies = !companies.is_empty();
        let select_mode = *self.select_mode.get_or_insert(has_companies);
        let masked = bilibi_authz::restrictions(&**client, scope).await?;
        let header = render(&Header {
            title: Html::text("Set up platform operator"),
            subtitle: DESCRIPTION,
            actions: render(&BackLink {
                id: "platform-operator-back",
                href: "/companies",
                title: "Back to companies",
                ..BackLink::default()
            })?,
            ..Header::default()
        })?;
        let (summary, card) = if select_mode && has_companies {
            let choices = companies
                .iter()
                .map(|row| {
                    let id: i64 = row.get(0);
                    let code: Option<&str> = row.get(1);
                    let choice = Choice::new(
                        crate::organisation::display_name(row.get(3), row.get(2)),
                        id.to_string(),
                    );
                    match code.filter(|c| !c.trim().is_empty()) {
                        Some(code) => choice.detail(code),
                        None => choice,
                    }
                })
                .collect();
            let company = render(
                &Combobox::new("platform-operator-company", "company_id")
                    .label("Company")
                    .value(&self.company_id)
                    .options(choices)
                    .placeholder("Select a company…"),
            )?;
            let mut actions = render(&Button {
                id: "platform-operator-designate",
                button_type: "submit",
                variant: ButtonVariant::Primary,
                working: "Saving…",
                body: Html::text("Set as primary company"),
                ..Button::default()
            })?;
            actions.push(&render(&Button {
                id: "platform-operator-switch-create",
                button_type: "button",
                event: "set_mode",
                data_key: "create",
                body: Html::text("Create a new company"),
                ..Button::default()
            })?);
            let form = render(&Form {
                id: "platform-operator-designate-form",
                event: "designate",
                body: company,
                actions,
                ..Form::default()
            })?;
            let card = render(&Card {
                id: "platform-operator-select",
                title: "Select existing company",
                body: form,
                ..Card::default()
            })?;
            (Html::EMPTY, card)
        } else {
            let countries = options(&**client, true).await?.countries;
            let mut fields = Vec::with_capacity(FIELDS.len());
            for (name, label, kind, maxlength) in FIELDS {
                let id = format!("platform-operator-{}", name.replace('_', "-"));
                if masked.contains(name) {
                    fields.push(render(
                        &RestrictedField::new(format!("{id}-restricted"), label)
                            .grid_field(format!("companies.{name}")),
                    )?);
                    continue;
                }
                let field_errors: Vec<String> = self
                    .errors
                    .iter()
                    .filter(|error| error.field == name)
                    .map(|error| error.message.clone())
                    .collect();
                let current = self.form.get(name).cloned().unwrap_or_default();
                if name == "jurisdiction" {
                    fields.push(render(
                        &Combobox::new(&id, name)
                            .grid_field("companies.jurisdiction")
                            .label(label)
                            .value(&current)
                            .options(countries.clone())
                            .placeholder("Select country…")
                            .errors(field_errors),
                    )?);
                    continue;
                }
                let mut field = Field::named(name)
                    .grid_field(format!("companies.{name}"))
                    .id(id)
                    .kind(kind)
                    .label(label)
                    .value(current)
                    .attr("maxlength", maxlength)
                    .errors(field_errors);
                if name == "name" {
                    field = field.required();
                    field.attrs.autofocus = true;
                }
                fields.push(render(&field)?);
            }
            let rest = fields.split_off(1);
            let lead = fields.pop().unwrap_or(Html::EMPTY);
            let mut actions = render(&Button {
                id: "platform-operator-save",
                button_type: "submit",
                variant: ButtonVariant::Primary,
                working: "Creating…",
                body: Html::text("Create primary company"),
                ..Button::default()
            })?;
            if has_companies {
                actions.push(&render(&Button {
                    id: "platform-operator-switch-select",
                    button_type: "button",
                    event: "set_mode",
                    data_key: "select",
                    body: Html::text("Select an existing company"),
                    ..Button::default()
                })?);
            }
            let form = Form {
                id: "platform-operator-create-form",
                event: "create",
                body: render(&CreateFields { lead, rest })?,
                actions,
                ..Form::default()
            }
            .submit_event_unvalidated("")
            .map_err(|_| Error::Internal)?;
            let mut summary = ErrorSummary::new("platform-operator-errors");
            for error in &self.errors {
                summary.push(
                    format!("platform-operator-{}", error.field.replace('_', "-")),
                    error.message.clone(),
                );
            }
            let card = render(&Card {
                id: "platform-operator-create",
                title: "Create primary company",
                body: form,
                ..Card::default()
            })?;
            (render(&summary)?, card)
        };
        let html = render(&View {
            flash: self.flash.map(),
            header,
            summary,
            card,
        })?;
        Ok(LiveBody {
            html: html.to_string(),
            rows: 1,
            ..LiveBody::default()
        })
    }

    /// One event; `Some(url)` when the operator now stands on that company.
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<String>> {
        let get = |key| value.get(key).and_then(Value::as_str).unwrap_or("");
        match get("type") {
            "set_mode" => {
                let mode = match get("key") {
                    "" => get("mode"),
                    other => other,
                };
                self.select_mode = Some(match mode {
                    "select" => true,
                    "create" => false,
                    _ => return Err(Error::Invalid),
                });
                // A refusal of the form being left does not follow the reader.
                self.flash.clear();
                self.errors.clear();
            }
            "designate" => {
                self.company_id = get("company_id").to_owned();
                let Some(id) = self.company_id.parse::<i64>().ok().filter(|id| *id > 0) else {
                    self.flash
                        .put(StatusKind::Error, "Select a company in this workspace.");
                    return Ok(None);
                };
                let call = Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: "designate",
                    contract: administration::PRIMARY_DESIGNATE,
                };
                match self
                    .contracts
                    .submit(db, &call, serde_json::json!({"company_id":id}))
                    .await
                {
                    Ok(_) => {
                        self.flash.put(
                            StatusKind::Success,
                            "Platform-operator primary company designated.",
                        );
                        return Ok(Some(format!("/companies/{id}")));
                    }
                    Err(ContractError::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized);
                    }
                    Err(ContractError::NotFound | ContractError::Backend(Error::NotFound)) => self
                        .flash
                        .put(StatusKind::Error, "That company is not in this workspace."),
                    Err(ContractError::InvalidInput(fields))
                        if fields
                            .values()
                            .flatten()
                            .any(|message| message == administration::ARCHIVED_INPUT) =>
                    {
                        self.flash.put(
                            StatusKind::Error,
                            "Could not designate the primary company.",
                        )
                    }
                    Err(ContractError::InvalidInput(_)) => self.flash.put(
                        StatusKind::Error,
                        "This tenant already has a primary company.",
                    ),
                    Err(_) => self.flash.put(
                        StatusKind::Error,
                        "Could not designate the primary company.",
                    ),
                }
            }
            "create" => {
                self.form = FIELDS
                    .iter()
                    .filter_map(|(name, ..)| {
                        value
                            .get(*name)
                            .and_then(Value::as_str)
                            .map(|v| (name.to_string(), v.to_owned()))
                    })
                    .collect();
                self.flash.clear();
                self.errors = Vec::new();
                let mut input: serde_json::Map<String, Value> = self
                    .form
                    .iter()
                    .filter_map(|(name, value)| {
                        let value = value.trim();
                        (!value.is_empty()).then(|| (name.clone(), Value::from(value)))
                    })
                    .collect();
                input.entry("name").or_insert(Value::String(String::new()));
                let call = Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: "create",
                    contract: administration::PRIMARY_CREATE,
                };
                match self.contracts.submit(db, &call, Value::Object(input)).await {
                    Ok(result) => {
                        let path = result["result"]["path"].as_str().ok_or(Error::Internal)?;
                        self.flash.put(
                            StatusKind::Success,
                            "Platform-operator primary company created.",
                        );
                        return Ok(Some(path.to_owned()));
                    }
                    Err(ContractError::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized);
                    }
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        return Err(Error::Forbidden);
                    }
                    Err(ContractError::InvalidInput(fields))
                        if fields
                            .values()
                            .flatten()
                            .any(|message| message == primary::PRIMARY_ASSIGNED) =>
                    {
                        self.flash.put(
                            StatusKind::Error,
                            "This tenant already has a primary company.",
                        )
                    }
                    Err(ContractError::InvalidInput(fields)) => {
                        self.errors = fields
                            .into_iter()
                            .flat_map(|(field, messages)| {
                                messages.into_iter().map(move |message| {
                                    let sentence = told(&field, &message);
                                    FieldError::new_owned(field.clone(), sentence)
                                })
                            })
                            .collect();
                    }
                    Err(_) => self
                        .flash
                        .put(StatusKind::Error, "Could not create the primary company."),
                }
            }
            "clear-flash" => self.flash.dismiss(Some(get("key"))),
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
}
/// A create refusal as a sentence under its field, starting with the field's
/// label; the country rule reads in plain words, since the field takes a code.
fn told(field: &str, message: &str) -> String {
    let label = FIELDS
        .iter()
        .find(|(name, ..)| *name == field)
        .map_or("", |(_, label, ..)| *label);
    if field == "jurisdiction" && message == crate::organisation::JURISDICTION_RULE {
        return format!("{label} must be a two-letter country code, like MY.");
    }
    bilibi_ui::error_sentence(label, message)
}
impl LiveState<Scope, Error> for Setup {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => {}
                LiveInput::Event(value) => {
                    if let Some(url) = self
                        .event(request.db, request.scope, request.credential, value)
                        .await?
                    {
                        return Ok(LiveBody {
                            redirect: Some(url),
                            flash: self.flash.take(),
                            ..LiveBody::default()
                        });
                    }
                }
            }
            // The route admits only the operator holding `admin.company.update`;
            // a reader who lost it since mounting is refused here too.
            let client = request.db.get().await?;
            if !allowed(&**client, request.scope, crate::UPDATE).await? {
                return Err(Error::Forbidden);
            }
            request.db.release();
            self.draw(request.db, request.scope).await
        })
    }
}
