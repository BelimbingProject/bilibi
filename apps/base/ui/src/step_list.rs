//! The numbered steps of a process, one card each, reordered with buttons
//! rather than by dragging so it works by touch and keyboard alike. The DOM is
//! `ui::step_list` in `templates/components.html`.
use crate::{Button, Html};
use askama::Template;

/// One card of a [`StepList`].
#[derive(Clone, Debug, Default)]
pub struct StepCard {
    /// The article's element id.
    pub id: String,
    /// The accessible name, such as "Step 3 of 7: Send a message".
    pub heading: String,
    /// The step's kind, in words.
    pub badge: String,
    /// The card's own buttons.
    pub actions: Html,
    pub body: Html,
}

#[derive(Template, Debug, Default)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::step_list(id=id, label=label, steps=steps, announcement=announcement) %}{% endcall %}"#,
    ext = "html"
)]
pub struct StepList<'a> {
    pub id: &'a str,
    /// What the list is, for a screen reader.
    pub label: &'a str,
    pub steps: Vec<StepCard>,
    /// What just moved or was removed; read out politely.
    pub announcement: &'a str,
}

/// The Design Library's sample: a first, a middle and a last card.
pub(crate) fn specimen() -> askama::Result<Html> {
    let button = |label: &str, disabled: bool| {
        Html::render(&Button {
            body: Html::text(label),
            disabled,
            ..Button::default()
        })
    };
    let names = ["Fetch source", "Render", "Publish"];
    let steps = names
        .iter()
        .enumerate()
        .map(|(at, name)| {
            let mut actions = Html::EMPTY;
            actions.push(&button("Edit", false)?);
            actions.push(&button("Move up", at == 0)?);
            actions.push(&button("Move down", at + 1 == names.len())?);
            Ok(StepCard {
                id: format!("specimen-step-{at}"),
                heading: format!("Step {} of {}: {name}", at + 1, names.len()),
                badge: "Task".into(),
                actions,
                body: Html::text("Then the next step."),
            })
        })
        .collect::<askama::Result<Vec<_>>>()?;
    Html::render(&StepList {
        id: "specimen-steps",
        label: "Steps of the sample process",
        steps,
        announcement: "",
    })
}
