//! Tab selection, slot routing, tab bar, and dialogs for `/contacts/{id}`.
use super::{render, Pages, HISTORY_ANCHOR};
use crate::PersonId;
use bilibi_database::{Db, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::PanelSpec, Button, ButtonVariant, ConfirmDialog, Field, Form, Html, Modal, Tab, Tabs,
};
use std::collections::HashMap;

/// The reveal dialog of one masked contact: the reason typed so far and its errors.
pub(super) struct Reveal {
    pub field: String,
    pub reason: String,
    pub errors: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum DetailTab {
    #[default]
    Overview,
    Activity,
    Related,
    Access,
    Consent,
}

impl DetailTab {
    pub const ALL: [Self; 5] = [
        Self::Overview,
        Self::Activity,
        Self::Related,
        Self::Access,
        Self::Consent,
    ];

    pub fn parse(values: &HashMap<String, String>) -> Self {
        match values.get("tab").map(String::as_str) {
            Some("activity") => Self::Activity,
            Some("related") => Self::Related,
            Some("access") => Self::Access,
            Some("consent") => Self::Consent,
            _ => Self::Overview,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Activity => "activity",
            Self::Related => "related",
            Self::Access => "access",
            Self::Consent => "consent",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Activity => "Activity",
            Self::Related => "Related",
            Self::Access => "Access",
            Self::Consent => "Consent",
        }
    }

    pub fn query(self) -> HashMap<String, String> {
        if self == Self::Overview {
            HashMap::new()
        } else {
            HashMap::from([("tab".into(), self.key().into())])
        }
    }
}

pub(super) struct PanelPlan {
    pub available_tabs: Vec<DetailTab>,
    pub active_tab: DetailTab,
    pub mounted_panels: Vec<PanelSpec>,
    pub tab_panel_ids: Vec<String>,
}

fn matches_prefix(slot: &str, prefix: &str) -> bool {
    slot == prefix
        || slot
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'))
}

fn tab_and_rank(slot: &str) -> (DetailTab, u8) {
    match slot {
        "person.affiliations" => (DetailTab::Overview, 0),
        "person.addresses" => (DetailTab::Overview, 1),
        s if matches_prefix(s, "person.overview") => (DetailTab::Overview, 2),

        "person.activities" => (DetailTab::Activity, 0),
        "person.documents" => (DetailTab::Activity, 1),
        s if matches_prefix(s, "person.activity") => (DetailTab::Activity, 2),

        "record.relationships" => (DetailTab::Related, 0),
        s if matches_prefix(s, "person.related") => (DetailTab::Related, 1),

        "person.accounts" => (DetailTab::Access, 0),
        "person.desks" => (DetailTab::Access, 1),
        "person.portal-access" => (DetailTab::Access, 2),
        s if matches_prefix(s, "person.access") => (DetailTab::Access, 3),

        "person.consent" => (DetailTab::Consent, 0),
        s if matches_prefix(s, "person.consent") => (DetailTab::Consent, 1),

        // Any other mounted domain panel slot lands on Related rather than
        // piling onto Overview.
        _ => (DetailTab::Related, 2),
    }
}

pub(super) async fn plan_panels(
    pages: &Pages,
    db: &Db,
    scope: &Scope,
    id: PersonId,
    requested: DetailTab,
) -> Result<PanelPlan> {
    let mut history_panel = None;
    let mut tab_panels: Vec<(DetailTab, u8, PanelSpec)> = Vec::new();
    let id_text = id.get().to_string();
    for panel in &pages.person_panels {
        if !pages.embed_allowed(db, scope, panel.access).await? {
            continue;
        }
        let mut path = HashMap::from([
            ("panel".into(), panel.anchor.clone()),
            ("id".into(), id_text.clone()),
            ("kinds".into(), "person".into()),
        ]);
        // The record-history panel accepts exactly panel/kinds/id
        // (`bilibi_audit_views::history`); the Person panels also
        // read the person under their own name.
        if panel.anchor == HISTORY_ANCHOR {
            history_panel = Some(PanelSpec {
                id: panel.anchor.clone(),
                embed: panel.embed.clone(),
                path,
                query: HashMap::new(),
            });
            continue;
        }
        path.insert("person_id".into(), id_text.clone());
        let (tab, rank) = tab_and_rank(panel.slot);
        tab_panels.push((
            tab,
            rank,
            PanelSpec {
                id: panel.anchor.clone(),
                embed: panel.embed.clone(),
                path,
                query: HashMap::new(),
            },
        ));
    }
    // `person_panels` is already sorted by embed ID; a stable sort by rank
    // orders built-in panels within a tab while keeping tie order deterministic.
    tab_panels.sort_by_key(|(_, rank, _)| *rank);

    let available_tabs: Vec<DetailTab> = DetailTab::ALL
        .into_iter()
        .filter(|tab| {
            *tab == DetailTab::Overview
                || tab_panels.iter().any(|(panel_tab, _, _)| panel_tab == tab)
        })
        .collect();
    let active_tab = if available_tabs.contains(&requested) {
        requested
    } else {
        DetailTab::Overview
    };

    let mut mounted_panels = Vec::new();
    if let Some(history) = history_panel {
        mounted_panels.push(history);
    }
    let mut tab_panel_ids = Vec::new();
    for (tab, _, spec) in tab_panels {
        if tab == active_tab {
            tab_panel_ids.push(spec.id.clone());
            mounted_panels.push(spec);
        }
    }

    Ok(PanelPlan {
        available_tabs,
        active_tab,
        mounted_panels,
        tab_panel_ids,
    })
}

pub(super) fn render_tabs(
    id: PersonId,
    available: &[DetailTab],
    active: DetailTab,
) -> Result<Html> {
    let base_path = format!("/contacts/{}", id.get());
    let links: Vec<(String, String, DetailTab)> = available
        .iter()
        .copied()
        .map(|tab| {
            let query = tab.query();
            (
                format!("person-tab-{}", tab.key()),
                bilibi_ui::params::address(&base_path, &query),
                tab,
            )
        })
        .collect();
    render(Tabs {
        id: "person-tabs",
        label: "Contact sections",
        class: "",
        tabs: links
            .iter()
            .map(|(dom, href, tab)| Tab {
                id: dom,
                ..Tab::patch(href, tab.label(), *tab == active)
            })
            .collect(),
    })
}

pub(super) fn detail_dialog(reveal: Option<&Reveal>, pending_retire: Option<&str>) -> Result<Html> {
    if let Some(reveal) = reveal {
        let mut actions = render(Button {
            button_type: "button",
            event: "close_reveal",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            button_type: "submit",
            variant: ButtonVariant::Primary,
            body: Html::text("Reveal"),
            ..Button::default()
        })?);
        let field = Field::in_form("reveal", "reason")
            .id("person-reveal-reason")
            .label("Why you need the full value")
            .hint("Case or ticket reference recorded with this reveal.")
            .value(reveal.reason.clone())
            .errors(reveal.errors.clone())
            .required();
        let title = format!(
            "Reveal {}",
            if reveal.field == "email" {
                "personal email"
            } else {
                "personal phone"
            }
        );
        render(Modal {
            id: "person-reveal-modal",
            title: &title,
            cancel_event: "close_reveal",
            description: "Revealing shows the full masked contact temporarily here.",
            body: render(Form {
                id: "person-reveal-form",
                event: "reveal",
                body: render(field)?,
                actions,
                ..Form::default()
            })?,
            ..Modal::default()
        })
    } else if let Some(name) = pending_retire {
        render(
            ConfirmDialog {
                id: "person-retire-confirm",
                consequence: &format!("{name} will be retired."),
                detail: "Nothing is deleted, but the contact can never be edited or linked again.",
                confirm: "Retire",
                working: "Retiring…",
                confirm_event: "retire",
                cancel_event: "cancel_retire",
            }
            .destructive(),
        )
    } else {
        Ok(Html::EMPTY)
    }
}
