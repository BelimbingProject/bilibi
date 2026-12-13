//! The add and edit step dialog's form. It is generated from the step kind's
//! fields and outcomes, so a Domain adds a kind without writing any page code.
//! The server keeps what was typed until the step is applied.
use super::{
    catalogue::{
        weighted_paths, StepField as Setting, StepFieldKind, StepKind, StepOutcome, PATH_NAME_MAX,
    },
    describe,
    document::{self, Document, DocumentStep, Join, Kinds, LABEL_MAX},
    edit::{self, Paths, Target},
    web::render,
};
use bilibi_database::Result;
use bilibi_ui::{forms::Attrs, Choice, Combobox, Field, Html, InputKind};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};

pub(crate) const FORM: &str = "stepform";
/// The most rows a weighted setting draws, whatever the kind allows.
const WEIGHTED_ROWS: usize = 8;

const MINUTE: i64 = 1;
const HOUR: i64 = 60;
const DAY: i64 = 1440;

/// The records each record field may pick, by the field's source.
pub(crate) type Records = BTreeMap<&'static str, Vec<(i64, String)>>;

#[derive(Clone)]
pub(crate) enum Place {
    /// A new step after this one, or first.
    Add {
        after: Option<String>,
    },
    Edit {
        key: String,
    },
}

#[derive(Clone)]
pub(crate) struct StepDraft {
    pub kind: &'static StepKind,
    pub place: Place,
    /// What the form holds, by field name.
    values: HashMap<String, String>,
    /// One sentence per field name.
    errors: BTreeMap<String, String>,
}

fn path_value(targets: Option<&Vec<Target>>) -> String {
    match targets.map(Vec::as_slice) {
        Some([Target::Step(key)]) => format!("step:{key}"),
        Some([]) => "end".into(),
        Some([Target::Next]) | None => "next".into(),
        Some(_) => "keep".into(),
    }
}

impl StepDraft {
    /// The form for a new step, or for the step the draft edits.
    pub fn open(document: &Document, kinds: &Kinds, kind: &'static StepKind, place: Place) -> Self {
        let mut values = HashMap::new();
        // A new step is named for its kind, which is usually enough.
        if matches!(place, Place::Add { .. }) {
            values.insert("label".into(), kind.label.to_owned());
        }
        if let Place::Edit { key } = &place {
            if let Some(step) = document.step(key) {
                let paths = edit::paths_of(document, kinds, key);
                values.insert("label".into(), step.label.clone());
                values.insert("mode".into(), step.mode.as_str().into());
                for field in kind.fields {
                    Self::fill(&mut values, field, step.settings.get(field.key), &paths);
                }
                for outcome in describe::outcomes(kinds, step) {
                    values.insert(
                        format!("g_{}", outcome.key),
                        path_value(paths.get(&outcome.key)),
                    );
                }
            }
        }
        Self {
            kind,
            place,
            values,
            errors: BTreeMap::new(),
        }
    }

    fn fill(
        values: &mut HashMap<String, String>,
        field: &Setting,
        saved: Option<&Value>,
        paths: &Paths,
    ) {
        let key = field.key;
        let Some(saved) = saved else { return };
        match field.kind {
            StepFieldKind::Duration { .. } => {
                if let Some(minutes) = saved.as_i64() {
                    let (count, unit) = describe::duration_parts(minutes);
                    values.insert(format!("s_{key}"), count.to_string());
                    values.insert(format!("u_{key}"), format!("{unit}s"));
                }
            }
            StepFieldKind::Weighted { .. } => {
                for (row, path) in weighted_paths(saved).unwrap_or_default().iter().enumerate() {
                    values.insert(format!("k_{key}_{row}"), path.key.clone());
                    values.insert(format!("n_{key}_{row}"), path.name.clone());
                    values.insert(format!("w_{key}_{row}"), path.weight.to_string());
                    values.insert(format!("p_{key}_{row}"), path_value(paths.get(&path.key)));
                }
            }
            _ => {
                let text = saved
                    .as_str()
                    .map_or_else(|| saved.to_string(), str::to_owned);
                values.insert(format!("s_{key}"), text);
            }
        }
    }

    /// Takes what the form posted.
    pub fn posted(&mut self, values: HashMap<String, String>) {
        self.values = values;
        self.errors.clear();
    }

    fn value(&self, name: &str) -> &str {
        self.values.get(name).map_or("", |v| v.trim())
    }

    fn error(&self, name: &str) -> Vec<String> {
        self.errors.get(name).cloned().into_iter().collect()
    }

    fn fail(&mut self, name: impl Into<String>, message: impl Into<String>) {
        self.errors
            .entry(name.into())
            .or_insert_with(|| message.into());
    }

    fn step_key(&self, document: &Document) -> String {
        match &self.place {
            Place::Add { .. } => edit::next_key(document),
            Place::Edit { key } => key.clone(),
        }
    }

    // ------------------------------------------------------------ applying

    /// The settings the form holds, reporting what cannot be read.
    fn settings(&mut self) -> Map<String, Value> {
        let mut settings = Map::new();
        for field in self.kind.fields {
            let key = field.key;
            let name = format!("s_{key}");
            let typed = self.value(&name).to_owned();
            if let StepFieldKind::Weighted { min, max } = field.kind {
                if let Some(paths) = self.weighted(field, min, max) {
                    settings.insert(key.to_owned(), paths);
                }
                continue;
            }
            if typed.is_empty() {
                if field.required {
                    self.fail(name, format!("Enter {}.", field.label.to_lowercase()));
                }
                continue;
            }
            let value = match field.kind {
                StepFieldKind::Text { max } if typed.chars().count() > max => {
                    self.fail(name, format!("Use {max} characters or fewer."));
                    continue;
                }
                StepFieldKind::Number { min, max } => {
                    match typed
                        .parse::<i64>()
                        .ok()
                        .filter(|n| (min..=max).contains(n))
                    {
                        Some(number) => json!(number),
                        None => {
                            self.fail(name, format!("Enter a whole number from {min} to {max}."));
                            continue;
                        }
                    }
                }
                StepFieldKind::Duration { max_minutes } => {
                    let factor = match self.value(&format!("u_{key}")) {
                        "days" => DAY,
                        "hours" => HOUR,
                        _ => MINUTE,
                    };
                    let minutes = typed
                        .parse::<i64>()
                        .ok()
                        .filter(|n| *n >= 0)
                        .and_then(|n| n.checked_mul(factor))
                        .filter(|n| *n <= max_minutes);
                    match minutes {
                        Some(minutes) => json!(minutes),
                        None => {
                            self.fail(
                                name,
                                format!(
                                    "Enter a whole number, at most {}.",
                                    describe::duration(max_minutes)
                                ),
                            );
                            continue;
                        }
                    }
                }
                StepFieldKind::Record { .. } => match typed.parse::<i64>() {
                    Ok(id) => json!(id),
                    Err(_) => {
                        self.fail(name, format!("Choose {}.", field.label.to_lowercase()));
                        continue;
                    }
                },
                _ => json!(typed),
            };
            settings.insert(key.to_owned(), value);
        }
        settings
    }

    fn weighted(&mut self, field: &Setting, min: usize, max: usize) -> Option<Value> {
        let key = field.key;
        let first = format!("n_{key}_0");
        let mut taken: Vec<String> = (0..WEIGHTED_ROWS)
            .map(|row| self.value(&format!("k_{key}_{row}")).to_owned())
            .filter(|k| !k.is_empty())
            .collect();
        let mut paths = Vec::new();
        let mut total = 0;
        for row in 0..WEIGHTED_ROWS {
            let name = self.value(&format!("n_{key}_{row}")).to_owned();
            let share = self.value(&format!("w_{key}_{row}")).to_owned();
            if name.is_empty() && share.is_empty() {
                continue;
            }
            if name.is_empty() || name.chars().count() > PATH_NAME_MAX {
                self.fail(
                    format!("n_{key}_{row}"),
                    format!("Give the path a name of {PATH_NAME_MAX} characters or fewer."),
                );
            }
            let weight = share.parse::<i64>().ok().filter(|w| (1..=99).contains(w));
            if weight.is_none() {
                self.fail(format!("w_{key}_{row}"), "Enter a share from 1 to 99.");
            }
            let mut path_key = self.value(&format!("k_{key}_{row}")).to_owned();
            if path_key.is_empty() {
                path_key = (1..)
                    .map(|n| format!("p{n}"))
                    .find(|k| !taken.contains(k))
                    .unwrap_or_default();
                taken.push(path_key.clone());
                // Remembered so this row's path choice is found below.
                self.values
                    .insert(format!("k_{key}_{row}"), path_key.clone());
            }
            total += weight.unwrap_or(0);
            paths.push(json!({"key": path_key, "name": name, "weight": weight.unwrap_or(0)}));
        }
        if paths.len() < min || paths.len() > max {
            self.fail(first, format!("Give from {min} to {max} paths."));
        } else if total != 100 {
            self.fail(
                first,
                format!("The shares add up to {total}. Make them 100."),
            );
        }
        (!paths.is_empty()).then_some(Value::Array(paths))
    }

    /// The path choice posted for one outcome.
    fn choice(&self, outcome: &str) -> String {
        for field in self.kind.fields {
            if let StepFieldKind::Weighted { .. } = field.kind {
                let key = field.key;
                if let Some(row) =
                    (0..WEIGHTED_ROWS).find(|row| self.value(&format!("k_{key}_{row}")) == outcome)
                {
                    return self.value(&format!("p_{key}_{row}")).to_owned();
                }
            }
        }
        self.value(&format!("g_{outcome}")).to_owned()
    }

    /// The document with this step applied, or `None` after marking the fields
    /// that stop it.
    pub fn apply(
        &mut self,
        document: &Document,
        kinds: &Kinds,
        max_steps: usize,
    ) -> Option<Document> {
        let key = self.step_key(document);
        let old = document.step(&key);
        let label = self.value("label").to_owned();
        if label.is_empty() {
            self.fail("label", "Give the step a name.");
        } else if label.chars().count() > LABEL_MAX {
            self.fail("label", format!("Use {LABEL_MAX} characters or fewer."));
        }
        let settings = self.settings();
        let existing = match &self.place {
            Place::Edit { key } => edit::paths_of(document, kinds, key),
            Place::Add { .. } => Paths::new(),
        };
        let paths: Paths = self
            .kind
            .rules
            .outcomes(&settings)
            .into_iter()
            .map(|outcome| {
                let choice = self.choice(&outcome.key);
                let targets = match choice.as_str() {
                    "end" => Vec::new(),
                    "keep" => existing.get(&outcome.key).cloned().unwrap_or_default(),
                    other => vec![other
                        .strip_prefix("step:")
                        .map_or(Target::Next, |k| Target::Step(k.to_owned()))],
                };
                (outcome.key, targets)
            })
            .collect();
        if !self.errors.is_empty() {
            return None;
        }
        let step = DocumentStep {
            key: key.clone(),
            kind: self.kind.key.to_owned(),
            label,
            settings,
            depends_on: Vec::new(),
            mode: match self.value("mode") {
                "all" => Join::All,
                "any" => Join::Any,
                _ => old.map_or(Join::Any, |s| s.mode),
            },
            required_signal: old.and_then(|s| s.required_signal.clone()),
            delay_seconds: old.map_or(0, |s| s.delay_seconds),
            max_attempts: old.map_or(1, |s| s.max_attempts),
            priority: old.map_or(0, |s| s.priority),
        };
        let next = match &self.place {
            Place::Add { after } => edit::insert(document, kinds, after.as_deref(), step, paths),
            Place::Edit { .. } => edit::update(document, kinds, step, paths),
        };
        // Only a problem with one of this step's own fields keeps the dialog
        // open; the rest of the process may still be unfinished.
        for problem in document::structure(&next, kinds, max_steps) {
            if problem.step.as_deref() != Some(key.as_str()) {
                continue;
            }
            if let Some(field) = problem.field.as_deref() {
                if self.kind.field(field).is_some() {
                    self.fail(format!("s_{field}"), problem.message);
                }
            }
        }
        self.errors.is_empty().then_some(next)
    }

    // ------------------------------------------------------------ rendering

    fn input(&self, name: &str, label: &str) -> Field {
        Field::named(format!("{FORM}[{name}]"))
            .id(format!("step-{name}"))
            .label(label)
            .value(self.values.get(name).cloned().unwrap_or_default())
            .errors(self.error(name))
    }

    fn pick(
        &self,
        name: &str,
        label: &str,
        options: Vec<Choice>,
        fallback: &str,
        required: bool,
    ) -> Result<Html> {
        let value = self
            .values
            .get(name)
            .map_or(fallback, String::as_str)
            .to_owned();
        let mut combobox = Combobox::new(format!("step-{name}"), format!("{FORM}[{name}]"))
            .label(label)
            .value(value)
            .options(options)
            .placeholder("Choose…")
            .errors(self.error(name));
        combobox.attrs = Attrs {
            required,
            ..Attrs::default()
        };
        render(combobox)
    }

    /// The "go to" choices of one path.
    fn destinations(&self, document: &Document, kinds: &Kinds, outcome: &str) -> Vec<Choice> {
        let mut choices = vec![
            Choice::new("The next step in the list", "next"),
            Choice::new("End here", "end"),
        ];
        let own = match &self.place {
            Place::Edit { key } => Some(key.as_str()),
            Place::Add { .. } => None,
        };
        for (at, step) in document.steps.iter().enumerate() {
            if Some(step.key.as_str()) != own {
                choices.push(Choice::new(
                    format!("Step {}: {}", at + 1, step.label),
                    format!("step:{}", step.key),
                ));
            }
        }
        if let Some(key) = own {
            if edit::paths_of(document, kinds, key)
                .get(outcome)
                .is_some_and(|targets| targets.len() > 1)
            {
                choices.push(Choice::new("Several steps, as they are now", "keep"));
            }
        }
        choices
    }

    /// The earlier steps a step setting may name.
    fn earlier(&self, document: &Document, kinds: &[&str]) -> Vec<Choice> {
        let end = match &self.place {
            Place::Edit { key } => document.number(key).map_or(document.steps.len(), |n| n - 1),
            Place::Add { after } => after
                .as_deref()
                .and_then(|key| document.number(key))
                .unwrap_or(0),
        };
        document
            .steps
            .iter()
            .take(end)
            .enumerate()
            .filter(|(_, step)| kinds.contains(&step.kind.as_str()))
            .map(|(at, step)| {
                Choice::new(format!("Step {}: {}", at + 1, step.label), step.key.clone())
            })
            .collect()
    }

    fn setting(
        &self,
        body: &mut Html,
        field: &Setting,
        document: &Document,
        kinds: &Kinds,
        records: &Records,
    ) -> Result<()> {
        let key = field.key;
        let name = format!("s_{key}");
        let typed = |input: Field| {
            let input = input.hint(field.hint);
            if field.required {
                input.required()
            } else {
                input
            }
        };
        match field.kind {
            StepFieldKind::Text { max } => {
                let input = typed(self.input(&name, field.label))
                    .attr("maxlength", &max.to_string())
                    .kind(if max > 200 {
                        InputKind::Textarea
                    } else {
                        InputKind::Text
                    });
                body.push(&render(input)?);
            }
            StepFieldKind::Number { min, max } => {
                let input = typed(self.input(&name, field.label))
                    .kind(InputKind::Number)
                    .attr("min", &min.to_string())
                    .attr("max", &max.to_string());
                body.push(&render(input)?);
            }
            StepFieldKind::Duration { .. } => {
                let input = typed(self.input(&name, field.label))
                    .kind(InputKind::Number)
                    .attr("min", "0");
                body.push(&render(input)?);
                body.push(&self.pick(
                    &format!("u_{key}"),
                    &format!("{} unit", field.label),
                    vec![
                        Choice::new("Minutes", "minutes"),
                        Choice::new("Hours", "hours"),
                        Choice::new("Days", "days"),
                    ],
                    "days",
                    true,
                )?);
            }
            StepFieldKind::Choice(options) => {
                let options = options
                    .iter()
                    .map(|(value, label)| Choice::new(*label, *value))
                    .collect();
                body.push(&self.pick(&name, field.label, options, "", field.required)?);
            }
            StepFieldKind::Record { source } => {
                let options = records
                    .get(source)
                    .into_iter()
                    .flatten()
                    .map(|(id, record)| Choice::new(record.clone(), id.to_string()))
                    .collect();
                body.push(&self.pick(&name, field.label, options, "", field.required)?);
            }
            StepFieldKind::Step { kinds: allowed } => {
                body.push(&self.pick(
                    &name,
                    field.label,
                    self.earlier(document, allowed),
                    "",
                    field.required,
                )?);
            }
            StepFieldKind::Weighted { max, .. } => {
                for row in 0..max.min(WEIGHTED_ROWS) {
                    let number = row + 1;
                    let hidden = format!("k_{key}_{row}");
                    body.push(&render(
                        self.input(&hidden, field.label).kind(InputKind::Hidden),
                    )?);
                    body.push(&render(
                        self.input(&format!("n_{key}_{row}"), &format!("Path {number} name"))
                            .attr("maxlength", &PATH_NAME_MAX.to_string()),
                    )?);
                    body.push(&render(
                        self.input(
                            &format!("w_{key}_{row}"),
                            &format!("Path {number} share (%)"),
                        )
                        .kind(InputKind::Number)
                        .attr("min", "1")
                        .attr("max", "99"),
                    )?);
                    let outcome = self.value(&hidden).to_owned();
                    body.push(&self.pick(
                        &format!("p_{key}_{row}"),
                        &format!("Path {number} goes to"),
                        self.destinations(document, kinds, &outcome),
                        "next",
                        true,
                    )?);
                }
            }
        }
        Ok(())
    }

    /// The fields of the dialog's form.
    pub fn fields(&self, document: &Document, kinds: &Kinds, records: &Records) -> Result<Html> {
        let mut body = Html::EMPTY;
        body.push(&render(
            self.input("label", "Name")
                .required()
                .attr("maxlength", &LABEL_MAX.to_string()),
        )?);
        for field in self.kind.fields {
            self.setting(&mut body, field, document, kinds, records)?;
        }
        // A weighted kind asks where each path goes beside the path.
        let weighted = self
            .kind
            .fields
            .iter()
            .any(|f| matches!(f.kind, StepFieldKind::Weighted { .. }));
        let outcomes: Vec<StepOutcome> = if weighted {
            Vec::new()
        } else {
            self.kind.rules.outcomes(&Map::new())
        };
        for outcome in outcomes {
            let label = if outcome.lead == "Then" {
                "Then go to".to_owned()
            } else {
                format!("{}, go to", outcome.lead)
            };
            body.push(&self.pick(
                &format!("g_{}", outcome.key),
                &label,
                self.destinations(document, kinds, &outcome.key),
                "next",
                true,
            )?);
        }
        if let Place::Edit { key } = &self.place {
            if document.step(key).is_some_and(|s| s.depends_on.len() > 1) {
                body.push(&self.pick(
                    "mode",
                    "Starts when",
                    vec![
                        Choice::new("Any path arrives", "any"),
                        Choice::new("Every path arrives", "all"),
                    ],
                    "any",
                    true,
                )?);
            }
        }
        Ok(body)
    }
}
