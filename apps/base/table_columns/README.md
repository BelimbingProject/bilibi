# Table columns contract

**Use it for:** offering every column of a list's database table, and of the records it refers to, in the list's table tab ("Customise table").

**Not for:** a record page's facts (`bilibi_ui::record_fields!`), reports, or a list with no database table behind it.

The database table is the source of truth. A list names its table once; every column of it is then shown by the page, offered in the table tab, or left out for a stated reason. A column a later migration adds is offered without editing the page.

## Give a list its columns

1. Declare the table beside the page:

   ```rust
   bilibi_table_columns::table_columns! { "base/system",
       static FEEDBACK = bilibi_table_columns::TableColumns::new("base_feedback")
           .labels(&[("app_version", "Version")])
           .shown(&[("created_at", "submitted")]);
   }
   ```

2. Say it where the list's columns are mounted, so the check below can find it:

   ```rust
   // columns: FEEDBACK
   columns: ListColumns::mount("feedback", builtins())?,
   ```

3. Load it on every render, also with no rows, once the page knows its records. Then let `ListColumns` finish the table:

   ```rust
   FEEDBACK.load(db, scope, &mut self.columns, entries.iter().map(|entry| entry.id)).await?;
   let mut table = FlexTable::new("feedback-table", self.columns.flex_columns(), rows);
   self.columns.apply_to(&mut table);
   ```

   Read `flex_columns()` after `load`, never before: `load` decides what this reader may see on this render.

A list on Grid's `PageColumns` needs only `.with_database(&COMPANIES)` at its mount; `PageColumns::load` does the rest. Add `.under(&[&team])` when the rows belong to one record and the table's key starts with it.

Add `base/table_columns` to the module's descriptor `dependencies` and `bilibi-table-columns` to its `Cargo.toml`.

## Say only what the database cannot

| Call | When |
|---|---|
| `.key(&["code"])` | Rows are matched on something other than `id`. Several columns together make a key with `composite(&[&a, &b])`. |
| `.labels(&[(column, label)])` | The column's own name does not read well as a heading. |
| `.shown(&[(column, built-in)])` | A built-in of another id already draws the column. |
| `.exclude(&[(column, reason)])` | The column must not be offered. The reason is required. |
| `.references(&[(column, table)])` | The column names another table's record without a foreign key. |
| `.viewed_by(&[capability])` | The page opens the records under another permission than the Grid catalog's, or under any of several. |
| `.unscoped(reason)` | The rows are read without the reader's tenant: an operator's list, or installation-wide reference data. |
| `.shared_when(column)` | A boolean column says the row belongs to every tenant. |

What holds for **every** list of a table, its owner says once with `owned_table!`: labels, exclusions, and how a record of it is named where another list refers to it.

```rust
bilibi_table_columns::owned_table! { "base/authz",
    bilibi_table_columns::OwnedTable::new("roles")
        .named(bilibi_table_columns::NameSource::Column("name"))
}
```

The same name shows in [History](../authz/README.md#names-behind-ids), which reads it with `record_names`. Name a table with `NameSource::Column` only when any reader of a referring list may see that name. Use `NameSource::Read` for a rule, and name nothing when the record has its own visibility (an activity, a document): the list then shows its number.

## What a reader sees

- **Own tenant only.** Rows are read with the reader's tenant. A table without `tenant_id` offers nothing until its declaration says why that is safe.
- **Records the reader may view.** A table in the Grid catalog asks for the capability the catalog reads it under, or for any one named in `.viewed_by(...)`; without it the list offers nothing. Any other table has its page's own gate.
- **Tenant setup stays on setup facts.** Under a tenant-setup scope ([ADR 36](../../../docs/architecture/decisions/36-operator-runs-tenant-setup-not-business-data.md)) the catalog reads no table, so no linked column is offered; a setup list still leaves out its own table's business columns with `.exclude`.
- **Field restrictions hold.** A restricted field is not offered and its values are not read, as on the record page. A value masked elsewhere is masked here.
- **Names, not numbers.** A column that refers to another record shows its name when the reader may know it.
- **Linked records** come from the [Grid catalog](../grid/README.md), under the reader's own permission on that record. A relationship a Domain or Extension contributes to the catalog appears by itself; there is no second list of relationships here.
- **Defaults are the page's.** An offered column shows only after a person switches it on. It is not sortable: sorting stays the page's own.

## What is left out

Every table leaves these out, with no line in a declaration:

| Column | Reason |
|---|---|
| `tenant_id` of a tenant's own rows | Every row is the reader's own tenant's |
| A password, token, key or other secret, by name or by the owner's audit declaration | Holds a secret |
| `*session_id` | Names a live sign-in |
| A digest, fingerprint or idempotency key | An internal key of the program |
| `job_id` | The background queue's own number |
| JSON, binary and search columns | Structured or binary value; the record's own page reads it |

## Checks

- `python3 scripts/list-columns.py --check` fails when a list mounts columns and neither names its table (`// columns: NAME`) nor says why it has none (`// no table: <reason>`). `./bilibi check` runs it on a mounted Domain or Extension, where only a list your change adds fails. It also fails when a page reads `flex_columns()` before the same list's `load`.
- `list-columns-access-walkthrough` (`apps/web/examples`) mounts pages as readers with and without access and reads what each table offers.
- `cargo run -p bilibi-web --example list-columns`, with `DATABASE_URL` naming a migrated database, prints what every list shows, offers and leaves out, and fails when a declaration names a column the table does not have.

Neither runs at boot. A wrong declaration is logged and offers nothing; it never stops the app or a page.
