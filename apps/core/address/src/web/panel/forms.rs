//! The panel's forms: the in-row kinds editor, the attach dialog and the
//! create-and-attach dialog. Controls are the shared form models.
use super::{super::location::Ids, *};
use bilibi_ui::{
    Button, ButtonVariant, Field, InputKind, Modal, ModalWidth, NamedKind, RecordPicker,
    RestrictedField,
};

/// The attach dialog's address search: an address it finds raises
/// `address:<id>`, and its typed text posts as `attach_search[address_id_search]`.
pub(super) const ADDRESS: NamedKind<'static> = NamedKind {
    kind: "core/address",
    prefix: "address",
    label: "Address",
    page: Some("/addresses"),
};
pub(super) const ATTACH_SEARCH: &str = "attach_search";

const CREATE_IDS: Ids = Ids {
    prefix: "create-address",
    country: "create-address-country-iso",
    admin1: "create-address-admin1-code",
};

#[derive(Template)]
#[template(path = "address_kinds_editor.html")]
struct KindsEditor {
    id: String,
    kinds: Vec<Field>,
    save: Html,
    cancel: Html,
}
#[derive(Template)]
#[template(path = "address_attach_form.html")]
struct AttachForm {
    notice: Html,
    search: Html,
    /// The chosen address, posted as `address[address_id]`.
    chosen: Option<Field>,
    kinds: Vec<Field>,
    primary: Field,
    priority: Field,
    cancel: Html,
    submit: Html,
}
#[derive(Template)]
#[template(path = "address_create_attach_form.html")]
struct CreateForm {
    notice: Html,
    contact: Vec<Field>,
    restricted: Vec<RestrictedField>,
    lines: Vec<Field>,
    location: Html,
    kinds: Vec<Field>,
    primary: Field,
    priority: Field,
    cancel: Html,
    submit: Html,
}

/// One checkbox per address kind, `<form>[kind_<key>]`.
fn kind_boxes(form: &str, prefix: &str, checked: &[crate::AddressKind]) -> Vec<Field> {
    crate::AddressKind::ALL
        .into_iter()
        .map(|kind| {
            Field::in_form(form, &format!("kind_{}", kind.key()))
                .id(format!("{prefix}-kind-{}", kind.key()))
                .kind(InputKind::Checkbox)
                .label(kind.label())
                .checked(checked.contains(&kind))
        })
        .collect()
}
fn small(
    id: &'static str,
    event: &'static str,
    variant: ButtonVariant,
    text: &str,
    submit: bool,
) -> Result<Html> {
    render(Button {
        id,
        button_type: if submit { "submit" } else { "button" },
        event: if submit { "" } else { event },
        variant,
        body: Html::text(text),
        ..Button::default()
    })
}

impl Panel {
    pub(super) fn kinds_editor(&self, attached: &AttachedAddress) -> Result<Html> {
        let id = attached.address.id.get();
        let save_id = format!("save-kinds-{id}");
        let cancel_id = format!("cancel-kinds-{id}");
        render(KindsEditor {
            id: id.to_string(),
            kinds: kind_boxes(
                "kinds",
                &format!("edit-kinds-{id}"),
                &attached.attachment.attachment.kinds,
            )
            .into_iter()
            .map(|f| {
                f.wrapper_class("mb-0")
                    .label_class("flex cursor-pointer items-center gap-1.5 text-xs")
            })
            .collect(),
            save: render(Button {
                id: &save_id,
                button_type: "submit",
                variant: ButtonVariant::Primary,
                body: Html::text("Save"),
                ..Button::default()
            })?,
            cancel: render(Button {
                id: &cancel_id,
                button_type: "button",
                event: "cancel_address_kinds",
                body: Html::text("Cancel"),
                ..Button::default()
            })?,
        })
    }
    pub(super) fn attach_modal(&self) -> Result<Html> {
        let draft = self.attach.as_ref().ok_or(Error::Internal)?;
        let prefix = self.profile.prefix;
        let label = |a: &crate::Address| {
            a.address
                .label
                .clone()
                .unwrap_or_else(|| format!("Address {}", a.id))
        };
        // A hit says where the address is; the chosen pill names it, and its
        // link opens the rest.
        let hits: Vec<(i64, String)> = draft
            .hits
            .iter()
            .map(|a| (a.id.get(), format!("{} — {}", label(a), summary(a))))
            .collect();
        let chosen_text = draft.chosen.as_ref().map(label);
        let mut search = RecordPicker::named(
            ADDRESS,
            &format!("{prefix}-attach-address"),
            ATTACH_SEARCH,
            "address_id",
            "Address",
            &draft.query,
            &hits,
            draft
                .chosen
                .as_ref()
                .zip(chosen_text.as_deref())
                .map(|(a, name)| (a.id.get(), name)),
            ("pick_attach_address", "clear_attach_address"),
            if draft.error.is_empty() {
                Vec::new()
            } else {
                vec![draft.error.clone()]
            },
        );
        // How to search, said only while searching.
        if draft.chosen.is_none() {
            search = search.hint("Type part of its label, street, locality or postcode.");
        }
        // The id names the address: another choice is a new input, never a
        // patched value that a form with ticked kinds would keep.
        let chosen = draft.chosen.as_ref().map(|a| {
            Field::in_form("address", "address_id")
                .id(format!("{prefix}-attach-address-id-{}", a.id))
                .kind(InputKind::Hidden)
                .value(a.id.to_string())
        });
        let mut priority = Field::in_form("address", "priority")
            .id(format!("{prefix}-attach-priority"))
            .kind(InputKind::Number)
            .label("Priority")
            .value("0")
            .hint("Lower numbers appear first; 0 appears at the top.");
        priority.attrs.min = Some("0".into());
        let body = render(AttachForm {
            notice: self.notice_html()?,
            search: render(&search)?,
            chosen,
            kinds: kind_boxes("address", &format!("{prefix}-attach"), &[]),
            primary: Field::in_form("address", "is_primary")
                .id(format!("{prefix}-attach-is-primary"))
                .kind(InputKind::Switch)
                .label("Primary address")
                .value("false"),
            priority,
            cancel: small(
                "attach-address-cancel",
                "close_attach_modal",
                ButtonVariant::default(),
                "Cancel",
                false,
            )?,
            submit: small(
                "btn-submit-attach-address",
                "",
                ButtonVariant::Primary,
                "Attach",
                true,
            )?,
        })?;
        render(Modal {
            id: "attach-address-modal",
            title: "Attach address",
            cancel_event: "close_attach_modal",
            body,
            ..Modal::default()
        })
    }
    pub(super) async fn create_modal(&self, db: &Db, scope: &Scope) -> Result<Html> {
        let draft = self.create.as_ref().ok_or(Error::Internal)?;
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "addresses").await?;
        let masked = bilibi_authz::restrictions_for(&**client, scope, "addresses").await?;
        let errors = |key: &str| -> Vec<String> {
            draft
                .errors
                .iter()
                .filter(|e| e.field == key)
                .map(|e| e.message.clone())
                .collect()
        };
        let field = |key: &str, value: &Option<String>| {
            Field::in_form("address", key)
                .id(format!("create-address-{key}"))
                .label(words.get(&super::super::fields::get(key)))
                .value(value.clone().unwrap_or_default())
                .attr("data-debounce", "300")
                .errors(errors(key))
        };
        let i = &draft.input;
        let mut contact = vec![field("label", &i.label)];
        let mut restricted = Vec::new();
        if masked.contains("phone") {
            restricted.push(RestrictedField::new(
                "create-address-phone",
                words.get(&super::super::fields::PHONE),
            ));
        } else {
            contact.push(field("phone", &i.phone).kind(InputKind::Tel));
        }
        let mut priority = Field::in_form("address", "priority")
            .id("create-address-priority")
            .kind(InputKind::Number)
            .label("Priority")
            .value(&draft.priority)
            .errors(errors("priority"));
        priority.attrs.min = Some("0".into());
        let body = render(CreateForm {
            notice: self.notice_html()?,
            contact,
            restricted,
            lines: vec![
                field("line1", &i.line1),
                field("line2", &i.line2),
                field("line3", &i.line3),
            ],
            location: draft.location.render(
                "address",
                &CREATE_IDS,
                &words,
                &self.countries,
                &draft.errors,
            )?,
            kinds: kind_boxes("address", "create-address", &draft.kinds),
            primary: Field::in_form("address", "is_primary")
                .id("create-address-is-primary")
                .kind(InputKind::Switch)
                .label("Primary address")
                .value(if draft.primary { "true" } else { "false" }),
            priority,
            cancel: small(
                "create-address-cancel",
                "close_create_modal",
                ButtonVariant::default(),
                "Cancel",
                false,
            )?,
            submit: render(Button {
                id: "btn-submit-create-address",
                button_type: "submit",
                variant: ButtonVariant::Primary,
                working: "Creating…",
                body: Html::text("Create & attach"),
                ..Button::default()
            })?,
        })?;
        render(Modal {
            id: &format!("{}-create-address-modal", self.profile.prefix),
            title: "Create & attach address",
            cancel_event: "close_create_modal",
            width: ModalWidth::Wide,
            body,
            ..Modal::default()
        })
    }
}
