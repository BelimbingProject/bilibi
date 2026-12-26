//! Approval rules editor rendering, draft updates, and field-specific validation.
use crate::approval_web::{button, button_variant, choices, field, render, select, State};
use crate::*;
use bilibi_database::{Error, Result};
use bilibi_ui::*;
use std::collections::HashMap;

fn render_fields(items: Vec<Field>) -> Result<Vec<Html>> {
    items
        .into_iter()
        .map(|item| {
            if item.kind.is_select() && !item.attrs.disabled {
                let mut attrs = item.attrs;
                attrs.required = !item.options.iter().any(|option| option.value.is_empty());
                render(Combobox {
                    id: item.id,
                    name: item.name,
                    label: item.label,
                    value: item.value,
                    options: item.options,
                    attrs,
                    ..Combobox::default()
                })
            } else {
                render(item)
            }
        })
        .collect()
}

fn join_html(parts: Vec<Html>) -> Html {
    parts.into_iter().collect()
}

fn locked_select(
    name: &str,
    label: &str,
    locked: bool,
    locked_choice: (&str, &str),
    value: bool,
    unlocked_choices: &[(&str, &str)],
) -> Field {
    let field = select(
        name,
        label,
        if locked {
            locked_choice.1
        } else if value {
            "true"
        } else {
            "false"
        },
        if locked {
            choices(&[locked_choice])
        } else {
            choices(unlocked_choices)
        },
    );
    if locked {
        field.disabled().hint("Required by this approval type.")
    } else {
        field
    }
}

impl State {
    pub(super) fn policy_parts(&self) -> Result<Vec<Html>> {
        let company = self.company_field();
        let approval = self.case_field();
        if company.options.is_empty() || approval.options.is_empty() {
            return Ok(vec![render(Card {
                id: "policy-empty-card",
                body: Html::text("Ask your administrator for access to approval rules."),
                ..Card::default()
            })?]);
        }
        let mut parts = vec![render(Card {
            id: "policy-selector-card",
            body: render(Form {
                id: "policy-case",
                event: "choose_case",
                change: true,
                body: join_html(render_fields(vec![company, approval])?),
                ..Form::default()
            })?,
            ..Card::default()
        })?];
        let Some(policy) = &self.policy else {
            if self.error.is_empty() {
                parts.push(render(Card {
                    id: "policy-empty-card",
                    body: Html::text("Choose a company and approval type."),
                    ..Card::default()
                })?);
            }
            return Ok(parts);
        };
        let case = self.selected_case()?;
        let capabilities = case
            .decisions
            .iter()
            .map(|a| Choice::from((a.label, a.capability)))
            .collect::<Vec<_>>();
        let published = self.policy_id > 0;
        if self.optional {
            parts.push(render(SectionHeading {
                id: "policy-switch-heading",
                title: "Require approval for new requests",
                title_actions: render(Toggle {
                    id: "policy-switch",
                    label: "Require approval for new requests",
                    on: published,
                    event: if published {
                        "policy_withdraw"
                    } else {
                        "policy_review"
                    },
                    ..Toggle::default()
                })?,
                ..SectionHeading::default()
            })?);
        }
        let mut sections = Vec::new();
        for (i, stage) in policy.stages.iter().enumerate() {
            let mut body = render_fields(vec![
                field(&format!("s{i}_label"), "Step name", &stage.label),
                select(
                    &format!("s{i}_mode"),
                    "Approvals needed",
                    if stage.mode == ApprovalMode::All {
                        "all"
                    } else {
                        "any"
                    },
                    choices(&[("All approvers", "all"), ("Any one approver", "any")]),
                ),
            ])?;
            for (j, seat) in stage.seats.iter().enumerate() {
                body.extend(render_fields(seat_fields(
                    &format!("s{i}"),
                    j,
                    seat,
                    &self.routes,
                    &capabilities,
                    case,
                ))?);
                if stage.seats.len() > 1 {
                    body.push(render(Cluster {
                        parts: vec![button(
                            &format!("Remove {}", seat.label),
                            "remove_seat",
                            "seat",
                            &format!("{i}:{j}"),
                        )?],
                    })?);
                }
            }
            let mut step_actions =
                vec![button("Add approver", "add_seat", "stage", &i.to_string())?];
            if i > 0 {
                step_actions.push(button(
                    "Move earlier",
                    "move_stage",
                    "stage",
                    &i.to_string(),
                )?);
            }
            if policy.stages.len() > 1 {
                step_actions.push(button(
                    "Remove step",
                    "remove_stage",
                    "stage",
                    &i.to_string(),
                )?);
            }
            body.push(render(Cluster {
                parts: step_actions,
            })?);
            let step_name = if stage.label.trim().is_empty() {
                "Untitled step"
            } else {
                stage.label.as_str()
            };
            let title = format!("Step {}: {step_name}", i + 1);
            let card_id = format!("policy-stage-{i}");
            sections.push(render(Card {
                id: &card_id,
                title: &title,
                inner_class: "ui-surface",
                body: join_html(body),
                ..Card::default()
            })?);
        }
        for (r, rule) in policy.rules.iter().enumerate() {
            let mut body = Vec::new();
            for (c, condition) in rule.when.iter().enumerate() {
                body.extend(render_fields(condition_fields(
                    &format!("r{r}_c{c}"),
                    condition,
                    case,
                ))?);
            }
            for (s, stage) in rule.stages.iter().enumerate() {
                let prefix = format!("r{r}_s{s}");
                body.extend(render_fields(vec![
                    field(&format!("{prefix}_label"), "Step name", &stage.label),
                    select(
                        &format!("{prefix}_mode"),
                        "Approvals needed",
                        if stage.mode == ApprovalMode::All {
                            "all"
                        } else {
                            "any"
                        },
                        choices(&[("All approvers", "all"), ("Any one approver", "any")]),
                    ),
                ])?);
                for (a, seat) in stage.seats.iter().enumerate() {
                    body.extend(render_fields(seat_fields(
                        &prefix,
                        a,
                        seat,
                        &self.routes,
                        &capabilities,
                        case,
                    ))?);
                }
            }
            body.push(render(Cluster {
                parts: vec![
                    button("Add condition", "add_condition", "rule", &r.to_string())?,
                    button("Add approver", "add_rule_seat", "rule", &r.to_string())?,
                    button("Remove rule", "remove_rule", "rule", &r.to_string())?,
                ],
            })?);
            let title = format!("Extra rule {}", r + 1);
            let card_id = format!("policy-rule-{r}");
            sections.push(render(Card {
                id: &card_id,
                title: &title,
                inner_class: "ui-surface",
                body: join_html(body),
                ..Card::default()
            })?);
        }
        let safety_fields = render_fields(vec![
            locked_select(
                "distinct",
                "Different people at each step",
                case.distinct_stages,
                ("Yes", "true"),
                policy.distinct_stages,
                &[("Yes", "true"), ("No", "false")],
            ),
            locked_select(
                "approval_reason",
                "Reason for approval",
                case.approval_reason,
                ("Required", "true"),
                policy.approval_reason,
                &[("Required", "true"), ("Optional", "false")],
            ),
            locked_select(
                "allow_preparer",
                "Approval by a preparer",
                !case.allow_preparer,
                ("Forbidden", "false"),
                policy.allow_preparer,
                &[
                    ("Forbidden", "false"),
                    ("Allowed with a recorded exception", "true"),
                ],
            ),
        ])?;
        sections.push(render(Card {
            id: "policy-safety-card",
            title: "Safety rules",
            inner_class: "ui-surface",
            body: join_html(safety_fields),
            ..Card::default()
        })?);
        let fields = render(Form {
            id: "policy-fields",
            event: "policy_draft",
            change: true,
            class: "ui-group-gap",
            body: join_html(sections),
            actions: Html::EMPTY,
        })?;
        let mut actions = Vec::new();
        if published || !self.optional {
            actions.push(button_variant(
                ButtonVariant::Primary,
                "Review rules",
                "policy_review",
                "",
                "",
            )?);
        }
        actions.push(button("Add a step", "add_stage", "", "")?);
        if !case.facts.is_empty() {
            actions.push(button("Add an amount or type rule", "add_rule", "", "")?);
        }
        let actions = render(Cluster { parts: actions })?;
        if self.optional && !published {
            let summary = match policy.stages.len() {
                1 => "1 step".to_owned(),
                count => format!("{count} steps"),
            };
            parts.push(render(Fold {
                id: "policy-draft",
                title: "Draft rules",
                summary: &summary,
                open: !self.error.is_empty(),
                body: join_html(vec![fields, actions]),
            })?);
        } else {
            parts.extend([fields, actions]);
        }
        Ok(parts)
    }

    pub(super) fn policy_explanation(&self, policy: &ApprovalPolicy) -> String {
        if let [stage] = policy.stages.as_slice() {
            if let [seat] = stage.seats.as_slice() {
                let value = selector_value(&seat.selector);
                if policy.rules.is_empty() {
                    if let Some(choice) = self.routes.iter().find(|r| r.value == value) {
                        return format!("{} · {}", seat.label, choice.label);
                    }
                }
            }
        }
        let mut text = policy.explanation();
        for stage in policy
            .stages
            .iter()
            .chain(policy.rules.iter().flat_map(|r| r.stages.iter()))
        {
            for seat in &stage.seats {
                let value = selector_value(&seat.selector);
                if let Some(choice) = self.routes.iter().find(|r| r.value == value) {
                    text.push_str(&format!(" {}: {}.", seat.label, choice.label));
                }
            }
        }
        text
    }

    pub(super) fn apply_policy_draft(&mut self, input: &HashMap<String, String>) -> Result<()> {
        let case = self.selected_case()?;
        if let Some(policy) = &mut self.policy {
            for (i, stage) in policy.stages.iter_mut().enumerate() {
                if let Err(message) = update_stage(stage, &format!("s{i}"), input, case) {
                    self.error = message;
                    return Ok(());
                }
            }
            for (r, rule) in policy.rules.iter_mut().enumerate() {
                for (c, condition) in rule.when.iter_mut().enumerate() {
                    if let Err(message) =
                        update_condition(condition, &format!("r{r}_c{c}"), input, case)
                    {
                        self.error = message;
                        return Ok(());
                    }
                }
                for (s, stage) in rule.stages.iter_mut().enumerate() {
                    if let Err(message) = update_stage(stage, &format!("r{r}_s{s}"), input, case) {
                        self.error = message;
                        return Ok(());
                    }
                }
            }
            policy.distinct_stages =
                case.distinct_stages || input.get("distinct").is_some_and(|v| v == "true");
            policy.approval_reason =
                case.approval_reason || input.get("approval_reason").is_some_and(|v| v == "true");
            policy.allow_preparer =
                case.allow_preparer && input.get("allow_preparer").is_some_and(|v| v == "true");
            self.error.clear();
        }
        Ok(())
    }
}

pub(super) fn default_seat(case: ApprovalCase, index: usize) -> ApprovalSeat {
    ApprovalSeat {
        key: format!("approver_{index}"),
        label: format!("Approver {}", index + 1),
        capability: case.decisions[0].capability.into(),
        selector: ApprovalSelector::Capability,
        delegation: case.delegation,
        reminder_hours: Some(24),
        escalation_hours: None,
        escalation: None,
    }
}

pub(super) fn default_condition(case: ApprovalCase) -> Result<ApprovalCondition> {
    let (key, kind) = case.facts.first().ok_or(Error::Invalid)?;
    Ok(ApprovalCondition {
        fact: (*key).into(),
        comparison: ApprovalComparison::Equal,
        value: match kind {
            ApprovalFactKind::Money => ApprovalFact::Money {
                currency: String::new(),
                value: "0".into(),
            },
            ApprovalFactKind::Decimal => ApprovalFact::Decimal { value: "0".into() },
            ApprovalFactKind::Code => ApprovalFact::Code {
                value: String::new(),
            },
            ApprovalFactKind::Boolean => ApprovalFact::Boolean { value: true },
            ApprovalFactKind::Identifier => ApprovalFact::Identifier { value: 1 },
        },
    })
}

pub(super) fn describe_policy_error(policy: &ApprovalPolicy, case: &ApprovalCase) -> String {
    if policy.stages.is_empty() {
        return "Keep at least one approval step.".into();
    }
    if policy.stages.len() > 32 {
        return "Keep 32 approval steps or fewer.".into();
    }
    if policy.rules.len() > 64 {
        return "Keep 64 extra rules or fewer.".into();
    }
    if case.distinct_stages && !policy.distinct_stages {
        return "This approval type requires different people at each step.".into();
    }
    if case.approval_reason && !policy.approval_reason {
        return "This approval type requires a reason for approval.".into();
    }
    if policy.allow_preparer && !case.allow_preparer {
        return "This approval type forbids approval by a preparer.".into();
    }
    for stage in policy
        .stages
        .iter()
        .chain(policy.rules.iter().flat_map(|r| &r.stages))
    {
        if stage.label.trim().is_empty() {
            return "Enter a step name for every step.".into();
        }
        if !crate::approval_policy::label(&stage.label) {
            return "Shorten each step name to 255 characters or fewer.".into();
        }
        if stage.seats.is_empty() {
            return "Keep at least one approver in every step.".into();
        }
        if stage.seats.len() > 32 {
            return "Keep 32 approvers or fewer in each step.".into();
        }
        for seat in &stage.seats {
            if seat.label.trim().is_empty() {
                return "Enter an approver label for every approver.".into();
            }
            if !crate::approval_policy::label(&seat.label) {
                return "Shorten each approver label to 255 characters or fewer.".into();
            }
            if !case
                .decisions
                .iter()
                .any(|a| a.capability == seat.capability)
            {
                return "Choose a valid approval permission for every approver.".into();
            }
            if seat.reminder_hours.is_some_and(|h| h == 0 || h > 87600) {
                return "Reminder hours must be between 1 and 87600.".into();
            }
            if seat.escalation_hours.is_some_and(|h| h == 0 || h > 87600) {
                return "Reassignment hours must be between 1 and 87600.".into();
            }
            if seat.escalation.is_some() != seat.escalation_hours.is_some() {
                return "Set both reassignment hours and a later approver, or leave both blank."
                    .into();
            }
            if seat
                .reminder_hours
                .zip(seat.escalation_hours)
                .is_some_and(|(r, e)| r >= e)
            {
                return "Reminder hours must be fewer than reassignment hours.".into();
            }
            if seat.delegation && !case.delegation {
                return "This approval type forbids approval cover.".into();
            }
        }
    }
    for rule in &policy.rules {
        if rule.when.is_empty() {
            return "Keep at least one condition on every extra rule.".into();
        }
        if rule.when.len() > 16 {
            return "Keep 16 conditions or fewer on each extra rule.".into();
        }
        if rule.stages.is_empty() {
            return "Keep at least one step on every extra rule.".into();
        }
        for c in &rule.when {
            if !case
                .facts
                .iter()
                .any(|(k, t)| *k == c.fact && *t == c.value.kind())
            {
                return "Choose a valid condition field for every rule.".into();
            }
            if !c.value.valid() {
                return if matches!(c.value, ApprovalFact::Money { .. }) {
                    "Enter a valid amount and three-letter currency code such as USD.".into()
                } else {
                    "Enter a valid condition value for every rule.".into()
                };
            }
            if !matches!(c.comparison, ApprovalComparison::Equal)
                && !matches!(
                    c.value,
                    ApprovalFact::Decimal { .. } | ApprovalFact::Money { .. }
                )
            {
                return "Use \"Is\" for non-numeric rule conditions.".into();
            }
        }
    }
    for required in case.required_capabilities {
        let covered = policy.stages.iter().any(|s| {
            (s.mode == ApprovalMode::All && s.seats.iter().any(|seat| seat.capability == *required))
                || (s.mode == ApprovalMode::Any
                    && s.seats.iter().all(|seat| seat.capability == *required))
        });
        if !covered {
            if let Some(action) = case.decisions.iter().find(|a| a.capability == *required) {
                return format!(
                    "Include a required step with the {} permission.",
                    action.label
                );
            }
            return "Include every required approval permission in the base steps.".into();
        }
    }
    "Check each step, approver, and rule before reviewing.".into()
}

fn seat_fields(
    prefix: &str,
    j: usize,
    seat: &ApprovalSeat,
    routes: &[Choice],
    capabilities: &[Choice],
    case: ApprovalCase,
) -> Vec<Field> {
    let prefix = format!("{prefix}_a{j}");
    let value = selector_value(&seat.selector);
    vec![
        field(&format!("{prefix}_label"), "Approver label", &seat.label),
        select(
            &format!("{prefix}_capability"),
            "Approval permission",
            &seat.capability,
            capabilities.to_vec(),
        ),
        select(
            &format!("{prefix}_route"),
            "Approver",
            &value,
            routes.to_vec(),
        ),
        field(
            &format!("{prefix}_reminder"),
            "Reminder after hours",
            &seat
                .reminder_hours
                .map(|v| v.to_string())
                .unwrap_or_default(),
        ),
        locked_select(
            &format!("{prefix}_delegation"),
            "Cover",
            !case.delegation,
            ("Forbidden", "false"),
            seat.delegation,
            &[("Allowed", "true"), ("Forbidden", "false")],
        ),
        field(
            &format!("{prefix}_escalation_hours"),
            "Reassign after hours",
            &seat
                .escalation_hours
                .map(|v| v.to_string())
                .unwrap_or_default(),
        ),
        select(
            &format!("{prefix}_escalation"),
            "Later approver",
            &seat
                .escalation
                .as_ref()
                .map(selector_value)
                .unwrap_or_default(),
            std::iter::once(Choice::from(("No reassignment", "")))
                .chain(routes.iter().cloned())
                .collect(),
        ),
    ]
}

fn selector_value(selector: &ApprovalSelector) -> String {
    match selector {
        ApprovalSelector::Capability => "capability".into(),
        ApprovalSelector::Person { account } => format!("person:{account}"),
        ApprovalSelector::Role { id } => format!("role:{id}"),
        ApprovalSelector::Relationship { key } => format!("relationship:{key}"),
    }
}

fn parse_selector(value: &str) -> std::result::Result<ApprovalSelector, String> {
    if value == "capability" {
        return Ok(ApprovalSelector::Capability);
    }
    let Some((kind, id)) = value.split_once(':') else {
        return Err("Choose a valid approver.".into());
    };
    match kind {
        "role" => Ok(ApprovalSelector::Role {
            id: id.parse().map_err(|_| "Choose a valid approver.")?,
        }),
        "person" => Ok(ApprovalSelector::Person {
            account: id.parse().map_err(|_| "Choose a valid approver.")?,
        }),
        "relationship" => Ok(ApprovalSelector::Relationship { key: id.into() }),
        _ => Err("Choose a valid approver.".into()),
    }
}

fn condition_fields(prefix: &str, c: &ApprovalCondition, case: ApprovalCase) -> Vec<Field> {
    let (value, currency) = match &c.value {
        ApprovalFact::Money { value, currency } => (value.clone(), currency.clone()),
        ApprovalFact::Decimal { value } | ApprovalFact::Code { value } => {
            (value.clone(), String::new())
        }
        ApprovalFact::Boolean { value } => (value.to_string(), String::new()),
        ApprovalFact::Identifier { value } => (value.to_string(), String::new()),
    };
    vec![
        select(
            &format!("{prefix}_fact"),
            "When",
            &c.fact,
            case.facts
                .iter()
                .map(|(key, _)| Choice::from((key.replace('_', " "), (*key).to_owned())))
                .collect(),
        ),
        select(
            &format!("{prefix}_comparison"),
            "Comparison",
            match c.comparison {
                ApprovalComparison::Equal => "equal",
                ApprovalComparison::Greater => "greater",
                ApprovalComparison::AtLeast => "at_least",
            },
            choices(&[
                ("Is", "equal"),
                ("Is over", "greater"),
                ("Is at least", "at_least"),
            ]),
        ),
        field(&format!("{prefix}_value"), "Amount or type", &value),
        field(
            &format!("{prefix}_currency"),
            "Currency (for amounts)",
            &currency,
        ),
    ]
}

fn update_condition(
    c: &mut ApprovalCondition,
    prefix: &str,
    input: &HashMap<String, String>,
    case: ApprovalCase,
) -> std::result::Result<(), String> {
    let fact = input
        .get(&format!("{prefix}_fact"))
        .ok_or_else(|| "Choose a valid condition field for every rule.".to_owned())?;
    let kind = case
        .facts
        .iter()
        .find(|(key, _)| *key == fact)
        .map(|(_, kind)| *kind)
        .ok_or_else(|| "Choose a valid condition field for every rule.".to_owned())?;
    let value = input
        .get(&format!("{prefix}_value"))
        .cloned()
        .unwrap_or_default();
    c.fact = fact.clone();
    c.comparison = match input
        .get(&format!("{prefix}_comparison"))
        .map(String::as_str)
    {
        Some("greater") => ApprovalComparison::Greater,
        Some("at_least") => ApprovalComparison::AtLeast,
        _ => ApprovalComparison::Equal,
    };
    c.value = match kind {
        ApprovalFactKind::Money => ApprovalFact::Money {
            currency: input
                .get(&format!("{prefix}_currency"))
                .cloned()
                .unwrap_or_default(),
            value,
        },
        ApprovalFactKind::Decimal => ApprovalFact::Decimal { value },
        ApprovalFactKind::Code => ApprovalFact::Code { value },
        ApprovalFactKind::Boolean => ApprovalFact::Boolean {
            value: value
                .parse()
                .map_err(|_| "Enter true or false for a yes/no condition.")?,
        },
        ApprovalFactKind::Identifier => ApprovalFact::Identifier {
            value: value
                .parse()
                .map_err(|_| "Enter a whole number for an identifier condition.")?,
        },
    };
    Ok(())
}

fn update_stage(
    stage: &mut ApprovalStage,
    prefix: &str,
    input: &HashMap<String, String>,
    case: ApprovalCase,
) -> std::result::Result<(), String> {
    if let Some(label) = input.get(&format!("{prefix}_label")) {
        stage.label = label.clone();
    }
    if let Some(mode) = input.get(&format!("{prefix}_mode")) {
        stage.mode = if mode == "all" {
            ApprovalMode::All
        } else {
            ApprovalMode::Any
        };
    }
    for (j, seat) in stage.seats.iter_mut().enumerate() {
        let prefix = format!("{prefix}_a{j}");
        if let Some(label) = input.get(&format!("{prefix}_label")) {
            seat.label = label.clone();
        }
        if let Some(capability) = input.get(&format!("{prefix}_capability")) {
            seat.capability = capability.clone();
        }
        seat.selector = parse_selector(
            input
                .get(&format!("{prefix}_route"))
                .map(String::as_str)
                .unwrap_or("capability"),
        )?;
        seat.escalation_hours = input
            .get(&format!("{prefix}_escalation_hours"))
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(|v| {
                v.parse()
                    .map_err(|_| "Reassignment hours must be a whole number.".to_owned())
            })
            .transpose()?;
        seat.escalation = input
            .get(&format!("{prefix}_escalation"))
            .filter(|v| !v.is_empty())
            .map(|v| parse_selector(v))
            .transpose()?;
        seat.reminder_hours = match input
            .get(&format!("{prefix}_reminder"))
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            Some(v) => Some(
                v.parse()
                    .map_err(|_| "Reminder hours must be a whole number.".to_owned())?,
            ),
            None => None,
        };
        seat.delegation = case.delegation
            && input
                .get(&format!("{prefix}_delegation"))
                .is_some_and(|v| v == "true");
    }
    Ok(())
}
