//! What an owner declares to make its Grid table searchable, and the checked
//! set of kinds the program searches. Declarations are static data: nothing
//! here reads a database, and no identifier ever comes from a request.
use bilibi_grid::{FieldType, Table};
use bilibi_module_registry::{
    contributions::{Access, Method, Route, ROUTES},
    Catalog, Entry, Provenance, RegistryError, Result,
};
use std::{collections::BTreeSet, sync::OnceLock};

pub(crate) const MAX_SUBTITLE: usize = 2;
const MAX_PREFIX: usize = 4;
const MAX_DIGITS: usize = 4;
const MAX_KINDS: usize = 64;
const MAX_VALUE: usize = 64;

/// One owner's Grid table made searchable (`bilibi_search::contribute!`).
/// The owner's Grid source selects `vector`, a stored generated `tsvector`
/// built only from fields operators cannot restrict, declared as a hidden
/// Grid field and indexed with GIN in the owner's migration.
#[derive(Clone, Copy, Debug)]
pub struct Searchable {
    /// The Grid table id; it is also the kind's id in settings and results.
    pub table: &'static str,
    /// The field a hit is named by; operators cannot restrict it.
    pub title: &'static str,
    /// Match inside the protected title and accept close spellings. The
    /// owner's Grid source must expose a title indexed with `lower(title)`
    /// (`lower(bilibi_searchable(title))` when normalized) and `gin_trgm_ops`
    /// in the owner's migration.
    pub title_trigrams: bool,
    /// Up to two fields shown under the title, each left out for a reader
    /// whose role restricts it.
    pub subtitle: &'static [&'static str],
    /// The hidden Grid field holding the stored `tsvector`.
    pub vector: &'static str,
    /// Up to four text fields that also match when they start with the
    /// query (a personal email or phone). A restrictable one takes part
    /// only for a reader no held role restricts.
    pub prefix: &'static [&'static str],
    /// Up to four text fields that also match a query's digits, ignoring
    /// spaces, dashes and a country prefix (a phone number as it appears on
    /// a caller display). A restrictable field takes part only for a reader
    /// who sees it unmasked.
    pub digits: &'static [&'static str],
    /// The record's page, a GET route of the owner with `{id}` for the key:
    /// a hit is offered only to a reader that route admits.
    pub link: &'static str,
    /// Marks the records that are no longer current, which stay findable,
    /// ranked after current ones in the same match tier and labelled with their state.
    pub state: Option<State>,
    /// The date or time the results page shows as Updated.
    pub updated: Option<&'static str>,
    /// Whether the kind is searched until an operator says otherwise.
    pub default_on: bool,
    /// The hidden Grid field holding a stored `tsvector` of the row's tenant
    /// custom values (`jsonb_to_tsvector` over `custom_fields`), GIN-indexed.
    /// A record matches on it only through the tenant's active text fields.
    pub custom: Option<&'static str>,
    /// The kind's vectors and title index are built with `bilibi_searchable`,
    /// so matching ignores accents and the dots and ampersands inside names.
    pub normalized: bool,
    /// The fields holding a `base/records` reference (kind, id): its live name,
    /// as this reader may view it, both matches searches and leads the line
    /// under the title, with no stored name copy on the holder.
    pub related: Option<(&'static str, &'static str)>,
    /// Each hit is also put to the record owner's read rule (the
    /// `base/records` owner of this table's record kind) before the kind is
    /// counted and listed, for an owner whose rule a Grid source cannot say in
    /// SQL (a record readable only when every record it links to is).
    pub checked: bool,
}

/// A field whose listed values mean the record is retired or archived.
#[derive(Clone, Copy, Debug)]
pub struct State {
    pub field: &'static str,
    pub inactive: &'static [&'static str],
}

impl Searchable {
    pub const fn new(
        table: &'static str,
        title: &'static str,
        vector: &'static str,
        link: &'static str,
    ) -> Self {
        Self {
            table,
            title,
            title_trigrams: false,
            subtitle: &[],
            vector,
            prefix: &[],
            digits: &[],
            link,
            state: None,
            updated: None,
            default_on: true,
            custom: None,
            normalized: false,
            related: None,
            checked: false,
        }
    }
    pub const fn subtitle(self, fields: &'static [&'static str]) -> Self {
        Self {
            subtitle: fields,
            ..self
        }
    }
    pub const fn title_trigrams(self) -> Self {
        Self {
            title_trigrams: true,
            ..self
        }
    }
    pub const fn prefix(self, fields: &'static [&'static str]) -> Self {
        Self {
            prefix: fields,
            ..self
        }
    }
    /// Also match the query's digits in these phone-like fields, ignoring
    /// spaces, dashes and a country prefix on either side.
    pub const fn digits(self, fields: &'static [&'static str]) -> Self {
        Self {
            digits: fields,
            ..self
        }
    }
    pub const fn state(self, field: &'static str, inactive: &'static [&'static str]) -> Self {
        Self {
            state: Some(State { field, inactive }),
            ..self
        }
    }
    pub const fn updated(self, field: &'static str) -> Self {
        Self {
            updated: Some(field),
            ..self
        }
    }
    /// Also find records by the tenant's custom text fields, through the
    /// hidden custom-values vector `field`.
    pub const fn custom(self, field: &'static str) -> Self {
        Self {
            custom: Some(field),
            ..self
        }
    }
    /// Match ignoring accents and punctuation, over vectors built so.
    pub const fn normalized(self) -> Self {
        Self {
            normalized: true,
            ..self
        }
    }
    /// Name the record these fields reference under the title.
    pub const fn related(self, kind: &'static str, id: &'static str) -> Self {
        Self {
            related: Some((kind, id)),
            ..self
        }
    }
    /// Keep only the hits the record owner's read rule admits for this
    /// reader, checked before the kind is counted and listed. The table must
    /// be a `base/records` kind.
    pub const fn checked(self) -> Self {
        Self {
            checked: true,
            ..self
        }
    }
    /// Searched only once an operator turns the kind on.
    pub const fn off(self) -> Self {
        Self {
            default_on: false,
            ..self
        }
    }
}

/// One kind the program searches: a checked declaration with what its Grid
/// table and its record page say about it.
#[derive(Clone, Debug)]
pub struct Kind {
    /// The Grid table id (`persons`).
    pub id: &'static str,
    /// The Grid table's label (`Contacts`).
    pub label: &'static str,
    /// The `base/records` kind a reference to this record uses (`person`),
    /// when the owner registered one.
    pub record_kind: Option<&'static str>,
    /// The module that owns the table and declared it searchable.
    pub owner: &'static str,
    pub(crate) decl: &'static Searchable,
    /// Who the record page admits; a hit is offered only to them.
    pub(crate) access: Access,
    /// Extra subline contributors attached to this kind, in deterministic id order.
    pub(crate) sublines: Vec<&'static crate::Subline>,
}

impl Kind {
    /// The record's page for its key, which is encoded as one path segment.
    pub fn href(&self, key: &str) -> String {
        let segment: String =
            url::form_urlencoded::byte_serialize(key.as_bytes()).collect::<String>();
        self.decl
            .link
            .replacen("{id}", &segment.replace('+', "%20"), 1)
    }
}

fn invalid(provenance: &Provenance, why: impl std::fmt::Display) -> RegistryError {
    RegistryError::Contribution(format!(
        "searchable from {} ({}:{}): {why}",
        provenance.module, provenance.source, provenance.line
    ))
}

/// A value an operator's setting or a state may hold: what Grid allows for
/// an id, plus hyphens.
pub(crate) fn value_valid(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= MAX_VALUE
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
}

/// The record page pattern: a local path with exactly one `{id}`.
fn link_valid(link: &str) -> bool {
    link.starts_with('/')
        && link.len() <= 200
        && link.matches("{id}").count() == 1
        && link.matches('{').count() == 1
        && link
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-_{}".contains(&b))
}

/// The registry validator: each declaration's own shape and one per table.
/// Whether its fields and page exist is checked at boot ([`installed`]), once
/// Grid's catalog and the routes are known.
pub(crate) fn validate(entries: &[Entry]) -> Result<()> {
    let mut tables = BTreeSet::new();
    if entries.len() > MAX_KINDS {
        return Err(RegistryError::Contribution(format!(
            "more than {MAX_KINDS} searchable tables"
        )));
    }
    for entry in entries {
        let decl = entry.get::<Searchable>()?;
        let at = &entry.provenance;
        let fields = [decl.title, decl.vector]
            .into_iter()
            .chain(decl.subtitle.iter().copied())
            .chain(decl.prefix.iter().copied())
            .chain(decl.digits.iter().copied())
            .chain(decl.state.map(|state| state.field))
            .chain(decl.updated)
            .chain(decl.related.into_iter().flat_map(|(kind, id)| [kind, id]));
        if !bilibi_grid::id_valid(decl.table) {
            return Err(invalid(at, format!("invalid table id {}", decl.table)));
        }
        if let Some(field) = fields.clone().find(|field| !bilibi_grid::id_valid(field)) {
            return Err(invalid(at, format!("invalid field id {field}")));
        }
        if decl.subtitle.len() > MAX_SUBTITLE
            || decl.prefix.len() > MAX_PREFIX
            || decl.digits.len() > MAX_DIGITS
        {
            return Err(invalid(
                at,
                format!(
                    "at most {MAX_SUBTITLE} subtitle, {MAX_PREFIX} prefix and {MAX_DIGITS} digits fields"
                ),
            ));
        }
        if !link_valid(decl.link) {
            return Err(invalid(
                at,
                format!("link {} must be a local path with one {{id}}", decl.link),
            ));
        }
        if let Some(state) = decl.state {
            if state.inactive.is_empty() || !state.inactive.iter().all(|value| value_valid(value)) {
                return Err(invalid(
                    at,
                    "state needs inactive values of lowercase letters, digits, _ and -",
                ));
            }
        }
        if !tables.insert(decl.table) {
            return Err(invalid(
                at,
                format!("table {} is already searchable", decl.table),
            ));
        }
    }
    Ok(())
}

static INSTALLED: OnceLock<Vec<Kind>> = OnceLock::new();

/// Every searchable kind, by label, checked once against the Grid table it
/// names and the page it links to. Boot calls it from the facade's factory, so
/// a declaration naming an unknown table, field or page refuses to boot.
pub(crate) fn installed(catalog: &Catalog) -> Result<&'static [Kind]> {
    if let Some(kinds) = INSTALLED.get() {
        return Ok(kinds);
    }
    let grid = bilibi_grid::installed()?;
    let record_kinds = catalog
        .entries::<bilibi_records::RecordKind>(bilibi_records::KINDS)?
        .iter()
        .map(Entry::get::<bilibi_records::RecordKind>)
        .collect::<Result<Vec<_>>>()?;
    let routes = catalog
        .entries::<Route>(ROUTES)?
        .iter()
        .map(Entry::get::<Route>)
        .collect::<Result<Vec<_>>>()?;
    let picklists: BTreeSet<&'static str> = catalog
        .entries::<bilibi_picklists::PickList>(bilibi_picklists::LISTS)?
        .iter()
        .map(Entry::get::<bilibi_picklists::PickList>)
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .map(|list| list.key)
        .collect();
    let mut kinds = Vec::new();
    for entry in catalog.entries::<Searchable>(crate::SOURCES)? {
        let decl = entry.get::<Searchable>()?;
        let at = &entry.provenance;
        let table = grid.table(decl.table).ok_or_else(|| {
            invalid(
                at,
                format!("names grid table {}, which no module declares", decl.table),
            )
        })?;
        if table.owner != at.module {
            return Err(invalid(
                at,
                format!("{} does not own grid table {}", at.module, decl.table),
            ));
        }
        check_fields(table, decl, &picklists).map_err(|why| invalid(at, why))?;
        let access = routes
            .iter()
            .find(|route| route.method == Method::Get && route.path == decl.link)
            .map(|route| route.access)
            .ok_or_else(|| invalid(at, format!("link {} is no page route", decl.link)))?;
        let record_kind = record_kinds
            .iter()
            .find(|kind| kind.table == decl.table)
            .map(|kind| kind.key);
        if decl.checked && record_kind.is_none() {
            return Err(invalid(
                at,
                format!(
                    "checked table {} is no base/records kind, so no owner can check its hits",
                    decl.table
                ),
            ));
        }
        kinds.push(Kind {
            id: decl.table,
            label: table.label(),
            record_kind,
            owner: at.module,
            decl,
            access,
            sublines: Vec::new(),
        });
    }
    let mut sublines = catalog.entries::<crate::Subline>(crate::SUBLINES)?.to_vec();
    sublines.sort_by_key(|entry| entry.id);
    for entry in sublines {
        let decl = entry.get::<crate::Subline>()?;
        let Some(kind) = kinds.iter_mut().find(|kind| kind.id == decl.table) else {
            return Err(RegistryError::Contribution(format!(
                "search subline from {} ({}:{}): names table {}, which no module declared searchable",
                entry.provenance.module,
                entry.provenance.source,
                entry.provenance.line,
                decl.table
            )));
        };
        kind.sublines.push(decl);
    }
    kinds.sort_by_key(|kind| kind.label);
    Ok(INSTALLED.get_or_init(|| kinds))
}

/// The fields a declaration names, as its Grid table declares them: a title
/// and a state no operator can restrict, a hidden vector (never a column),
/// text prefix fields and a dated updated field.
fn check_fields(
    table: &Table,
    decl: &Searchable,
    picklists: &BTreeSet<&'static str>,
) -> std::result::Result<(), String> {
    let field = |id: &str| {
        table
            .field(id)
            .ok_or_else(|| format!("field {id} is not declared on grid table {}", table.id()))
    };
    let title = field(decl.title)?;
    if title.hidden || !table.is_protected(decl.title) {
        return Err(format!(
            "title {} must be a shown field operators cannot restrict",
            decl.title
        ));
    }
    if decl.title_trigrams && title.ty != FieldType::String {
        return Err(format!("trigram title {} must be text", decl.title));
    }
    if !field(decl.vector)?.hidden {
        return Err(format!(
            "vector {} must be a hidden grid field",
            decl.vector
        ));
    }
    if let Some(custom) = decl.custom {
        if !field(custom)?.hidden {
            return Err(format!(
                "custom vector {custom} must be a hidden grid field"
            ));
        }
    }
    for id in decl.subtitle {
        let subtitle = field(id)?;
        if subtitle.hidden {
            return Err(format!("subtitle {id} is a hidden field"));
        }
        if let Some(list) = subtitle.picklist {
            if !picklists.contains(list) {
                return Err(format!("subtitle {id} names unknown pick-list {list}"));
            }
        }
    }
    for id in decl.prefix {
        let prefix = field(id)?;
        if prefix.hidden || prefix.ty != FieldType::String {
            return Err(format!("prefix {id} must be a shown text field"));
        }
    }
    for id in decl.digits {
        let digits = field(id)?;
        if digits.hidden || digits.ty != FieldType::String {
            return Err(format!("digits {id} must be a shown text field"));
        }
    }
    if let Some((kind, id)) = decl.related {
        for id in [kind, id] {
            let related = field(id)?;
            if related.hidden || !table.is_protected(id) || related.ty != FieldType::String {
                return Err(format!(
                    "related {id} must be a shown text field operators cannot restrict"
                ));
            }
        }
    }
    if let Some(state) = decl.state {
        if field(state.field)?.hidden || !table.is_protected(state.field) {
            return Err(format!(
                "state {} must be a shown field operators cannot restrict",
                state.field
            ));
        }
    }
    if let Some(id) = decl.updated {
        if !field(id)?.ty.dated() {
            return Err(format!("updated {id} must be a date or datetime"));
        }
    }
    Ok(())
}
