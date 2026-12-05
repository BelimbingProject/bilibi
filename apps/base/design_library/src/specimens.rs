//! Phone-list and create-dialog specimens. They live apart from `view` so
//! that file stays within the length the guard rail allows.
use crate::state::Company;
use crate::view::{render, View};
use bilibi_ui::{
    BadgeKind, Button, ButtonVariant, CreateDialog, Field, FlexColumn, FlexRow, FlexTable, Form,
    Html, ModalWidth, RecordLink,
};

impl View<'_> {
    pub(crate) fn phone_list(&self) -> askama::Result<Html> {
        let columns = vec![
            FlexColumn::new("name", "name", "Name"),
            FlexColumn::new("status", "status", "Status").unsortable(),
            FlexColumn::new("code", "code", "Code").unsortable(),
        ];
        let mut rows = Vec::new();
        for company in [Company::new(1), Company::new(2), Company::new(3)] {
            let id = company.id.to_string();
            let href = format!("#phone-list-{id}");
            let kind = match company.status {
                "pending" => BadgeKind::Warning,
                "suspended" => BadgeKind::Danger,
                _ => BadgeKind::Success,
            };
            let link = render(RecordLink {
                workspace: false,
                kind: "example/company",
                record_id: &id,
                href: &href,
                class: "font-medium text-ink-strong hover:underline",
                body: Html::text(&company.name),
            })?;
            rows.push(
                FlexRow::new(id)
                    .slot("name", link)
                    .slot("status", bilibi_ui::status_badge(kind, company.status))
                    .slot("code", Html::text(&company.code)),
            );
        }
        let mut table = FlexTable::new("design-library-phone-list", columns, rows)
            .phone_columns(&["name", "status", "code"]);
        table.framed = true;
        table.event = "phone-list";
        render(table)
    }

    pub(crate) fn create_opener(&self) -> askama::Result<Html> {
        let dialog = self.create_dialog_model()?;
        render(dialog.opener())
    }

    pub(crate) fn create_dialog(&self) -> askama::Result<Html> {
        render(self.create_dialog_model()?)
    }

    fn create_dialog_model(&self) -> askama::Result<CreateDialog<'static>> {
        let mut body = render(
            Field::in_form("example", "name")
                .id("design-library-create-name")
                .label("Company name"),
        )?;
        body.push(&render(
            Field::in_form("example", "code")
                .id("design-library-create-code")
                .label("Code"),
        )?);
        let mut actions = render(Button {
            id: "design-library-create-cancel",
            event: "close-create",
            button_type: "button",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "design-library-create-save",
            variant: ButtonVariant::Primary,
            button_type: "submit",
            body: Html::text("Save"),
            ..Button::default()
        })?);
        let form = render(Form {
            id: "design-library-create-form",
            event: "save-create",
            body,
            actions,
            ..Form::default()
        })?;
        Ok(CreateDialog {
            id: "design-library-create",
            noun: "Company",
            title: "Edit example company",
            description: "Changes stay in this preview.",
            open: self.state.creating,
            open_event: "open-create",
            cancel_event: "close-create",
            button_id: "design-library-create-open",
            width: ModalWidth::Narrow,
            body: form,
        })
    }
}
