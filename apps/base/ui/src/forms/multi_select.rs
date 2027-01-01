use super::*;

/// A multi-select dropdown with Bilibi's canonical inset label, selected count
/// and chips.
///
/// One door for every multi-selection:
/// - **Local options** (`.options(...)`): lists longer than [`Self::SEARCH_THRESHOLD`]
///   automatically expose a 0ms client-side filter box; shorter lists omit it.
/// - **Server-backed search** (`.server_search(search, pick, remove)`): the owner
///   handles search (`query`), pick/remove (`value`) and optional create (`query`)
///   events, passing selected choices independently of bounded search results (max 50).
///
/// Chips occupy one line by default; `wrap_chips` lets the field grow.
#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "forms.html" as forms %}{% call forms::multi_select(control=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct MultiSelect {
    pub id: String,
    pub name: String,
    pub label: String,
    pub label_class: String,
    pub wrapper_class: String,
    pub errors: Vec<String>,
    pub options: Vec<Choice>,
    pub values: Vec<String>,
    /// Prompt beneath the label when nothing is selected (or input placeholder
    /// in server-search mode). Empty resolves via [`Self::placeholder_text`].
    pub placeholder: String,
    /// The `singular|plural` summary template; `:count` is the count.
    pub selection_label: String,
    pub hint: String,
    pub required: bool,
    /// Chip removals use the owner's explicit `remove_event` when true (local mode).
    pub chips: bool,
    /// Allow chips to wrap; false keeps complete chips on one line with an ellipsis.
    pub wrap_chips: bool,
    /// Owner search event (`query`). Non-empty switches the control to server-search mode.
    pub search_event: String,
    /// Owner pick/toggle event (`value`) in server-search mode.
    pub pick_event: String,
    /// Explicit remove event (used in server-search mode or local `.chips(event)`).
    pub remove_event: String,
    /// Echoed search query in server-search mode.
    pub query: String,
    /// Currently selected choices in server-search mode (independent of results).
    pub selected: Vec<Choice>,
    /// Bounded server search results (truncated to 50).
    results: Vec<Choice>,
    /// Optional trailing create event (`query`) in server-search mode.
    pub create_event: String,
    /// Label prefix for the trailing create option in server-search mode.
    pub create_label: String,
    /// Inside a record page's fact, which draws its label in the heading's
    /// place: the heading keeps its space, unseen, and still names the
    /// trigger through `aria-labelledby`.
    pub in_fact: bool,
    pub attrs: Attrs,
    /// Local options draw their detail smaller, on a second line.
    pub detail_below: bool,
}

impl MultiSelect {
    /// Local option lists longer than this automatically show a client-side filter box.
    pub const SEARCH_THRESHOLD: usize = 7;

    /// `name` gets its `[]` suffix if it lacks one.
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            id: id.into(),
            name: if name.ends_with("[]") {
                name
            } else {
                format!("{name}[]")
            },
            label: String::new(),
            label_class: String::new(),
            wrapper_class: String::new(),
            errors: Vec::new(),
            options: Vec::new(),
            values: Vec::new(),
            placeholder: String::new(),
            selection_label: ":count option selected|:count options selected".to_owned(),
            hint: String::new(),
            required: false,
            chips: false,
            wrap_chips: false,
            search_event: String::new(),
            pick_event: String::new(),
            remove_event: String::new(),
            query: String::new(),
            selected: Vec::new(),
            results: Vec::new(),
            create_event: String::new(),
            create_label: String::new(),
            in_fact: false,
            attrs: Attrs::default(),
            detail_below: false,
        }
    }

    pub fn in_form(form: &str, key: &str) -> Self {
        Self::new(format!("{form}_{key}"), format!("{form}[{key}]"))
    }

    /// Draws each local option's detail smaller, on a second line under the
    /// name, as [`Combobox::detail_below`] does. Chips keep the name only; the
    /// detail is still searched.
    pub fn detail_below(mut self) -> Self {
        self.detail_below = true;
        self
    }

    /// True when the control delegates searching and selection to server events.
    pub fn is_server_search(&self) -> bool {
        !self.search_event.is_empty()
    }

    /// True when local options exceed [`Self::SEARCH_THRESHOLD`] and show the
    /// automatic 0ms client-side filter box.
    pub fn has_local_search(&self) -> bool {
        !self.is_server_search() && self.options.len() > Self::SEARCH_THRESHOLD
    }

    /// Switches to server-backed search mode. The owner handles `search_event`
    /// (`query`), `pick_event` (`value`), `remove_event` (`value`) and optional
    /// [`Self::create`] (`query`), and re-authorizes every event.
    pub fn server_search(
        mut self,
        search_event: impl Into<String>,
        pick_event: impl Into<String>,
        remove_event: impl Into<String>,
    ) -> Self {
        self.search_event = search_event.into();
        self.pick_event = pick_event.into();
        self.remove_event = remove_event.into();
        self
    }

    pub fn query(mut self, query: impl Into<String>) -> Self {
        self.query = query.into();
        self
    }

    pub fn selected(mut self, selected: Vec<Choice>) -> Self {
        self.selected = selected;
        self
    }

    /// Bounds rendering as well as requiring the owner to bound its search.
    pub fn results(mut self, mut results: Vec<Choice>) -> Self {
        results.truncate(50);
        self.results = results;
        self
    }

    pub fn results_list(&self) -> &[Choice] {
        &self.results
    }

    pub fn create(mut self, label: impl Into<String>, event: impl Into<String>) -> Self {
        self.create_label = label.into();
        self.create_event = event.into();
        self
    }

    /// The editor of a record page's fact (inside `InlineChoice`): the fact
    /// shows the label where the heading sits, so the heading is read, not
    /// drawn, and the chips show the choices.
    pub fn in_fact(mut self) -> Self {
        self.in_fact = true;
        self
    }

    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    pub fn options(mut self, options: Vec<Choice>) -> Self {
        self.options = options;
        self
    }

    pub fn values(mut self, values: Vec<String>) -> Self {
        self.values = values;
        self
    }

    pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    pub fn placeholder_text(&self) -> &str {
        if !self.placeholder.is_empty() {
            &self.placeholder
        } else if self.is_server_search() {
            "Search…"
        } else {
            "Select options…"
        }
    }

    pub fn selection_label(mut self, template: impl Into<String>) -> Self {
        self.selection_label = template.into();
        self
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    pub fn errors(mut self, errors: Vec<String>) -> Self {
        self.errors = errors;
        self
    }

    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Use an owner event for chip removal instead of the checkbox change event.
    pub fn chips(mut self, remove_event: impl Into<String>) -> Self {
        self.chips = true;
        self.remove_event = remove_event.into();
        self
    }

    /// Expand the field to show every selected chip on multiple lines.
    pub fn wrap_chips(mut self) -> Self {
        self.wrap_chips = true;
        self
    }

    pub fn display_label(&self) -> &str {
        if !self.label.is_empty() {
            &self.label
        } else {
            self.attrs.aria_label.as_deref().unwrap_or("Selections")
        }
    }

    pub fn disabled(&self) -> bool {
        self.attrs.disabled || self.attrs.readonly
    }

    pub fn wrapper_class(mut self, class: impl Into<String>) -> Self {
        self.wrapper_class = class.into();
        self
    }

    pub fn label_class(mut self, class: impl Into<String>) -> Self {
        self.label_class = class.into();
        self
    }

    pub fn aria_label(mut self, label: impl Into<String>) -> Self {
        self.attrs.aria_label = Some(label.into());
        self
    }

    pub fn attrs(mut self, attrs: Attrs) -> Self {
        self.attrs = attrs;
        self
    }

    pub fn wrapper(&self) -> &str {
        if self.wrapper_class.is_empty() {
            "mb-4"
        } else {
            &self.wrapper_class
        }
    }

    pub fn invalid(&self) -> bool {
        !self.errors.is_empty()
    }

    pub fn described_by(&self) -> String {
        described_by(&self.id, !self.hint.is_empty(), self.errors.len())
    }

    pub fn is_selected(&self, value: &str) -> bool {
        if self.is_server_search() {
            self.selected.iter().any(|item| item.value == value)
        } else {
            self.values.iter().any(|selected| selected == value)
        }
    }

    pub fn selected_options(&self) -> Vec<&Choice> {
        if self.is_server_search() {
            self.selected.iter().collect()
        } else {
            self.options
                .iter()
                .filter(|option| self.is_selected(&option.value))
                .collect()
        }
    }

    /// The heading drawn above local option `index`.
    pub fn group_heading(&self, index: &usize) -> Option<&str> {
        super::group_heading(&self.options, *index)
    }

    /// The local option whose heading names option `index`'s group.
    pub fn group_start(&self, index: &usize) -> Option<usize> {
        super::group_start(&self.options, *index)
    }

    /// The count beside the label. With nothing chosen the prompt below says
    /// so, and a zero beside "All staff" would contradict it.
    pub fn count_label(&self) -> String {
        match self.selected_count() {
            0 => String::new(),
            n => format!("({n} selected)"),
        }
    }

    pub fn selected_count(&self) -> usize {
        if self.is_server_search() {
            self.selected.len()
        } else {
            self.selected_options().len()
        }
    }

    /// In chip mode the chips carry the selection, so the trigger keeps its
    /// verb; a count beside the chips would say the same thing twice.
    pub fn summary_label(&self) -> String {
        if self.chips {
            return self.placeholder_text().to_owned();
        }
        let count = self.selected_count();
        if count == 0 {
            return self.placeholder_text().to_owned();
        }
        let template = match self.selection_label.split_once('|') {
            Some((singular, _)) if count == 1 => singular,
            Some((_, plural)) => plural,
            None => &self.selection_label,
        };
        template.replace(":count", &count.to_string())
    }

    pub fn filter_summary(&self) -> String {
        let selected = self.selected_options();
        match selected.len() {
            0 => self.placeholder_text().to_owned(),
            1 => selected[0].label.clone(),
            count => self
                .selection_label
                .split_once('|')
                .map_or(self.selection_label.as_str(), |(_, plural)| plural)
                .replace(":count", &count.to_string()),
        }
    }

    pub fn show_chips(&self) -> bool {
        self.selected_count() > 0
    }

    pub fn trigger_class(&self) -> String {
        format!(
            "ui-multi-field floating-anchor rounded-md border bg-surface text-ink shadow-xs {}",
            field_state_class(
                &self.errors,
                "border-control-line focus:border-brand-strong focus:ring-brand-strong/30"
            )
        )
    }

    pub fn label_classes(&self) -> String {
        join_classes(
            "mb-1.5 block text-sm font-medium text-ink",
            &self.label_class,
        )
    }
}
