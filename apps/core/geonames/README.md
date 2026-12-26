# Core Geonames

Global geographic reference data: countries, first-level divisions (Admin1),
postcodes and cities. No tenant column, no owner. Callers use `Geonames`
(registry service `core/geonames.lookup`); table layout and SQL stay private.

For country inputs use [`CountryField::load(geo, db)`](../../base/ui/README.md#coded-fields). It uses `country_options` for the same names and ISO codes as address forms. Check the submitted country with `country_known`.

## Initial reference data

`bilibi-web migrate` installs countries and Admin1 divisions in the same transaction as the schema, ready for address forms before the app starts. `migrations/003-countries-admin1.sql` embeds a GeoNames snapshot of 251 countries and 3,865 divisions. Cities and postcodes stay empty until an operator imports them. `Geonames::presence()` reports the current counts; lookups with no matching data still return `None`, `[]` or a zero-total `Page`.

- **Offline and once.** The snapshot is part of the binary, with no download, cache, background worker or service seed. The existing migration runner serializes concurrent migration/seed commands with its transaction advisory lock and commits the snapshot together with the migration receipt. A failure or interruption rolls both back; retry applies the whole migration. Repeated migrations skip it, preserving edits, refreshes and deliberate deletions.
- **Startup paths.** `./bilibi start` runs migrations after a successful build, on launch and watched rebuilds; server installation and software installation also run migrations explicitly. Direct application boot performs no migration or seeding. Seeding adds no network phase or extra database lock to those commands.
- **Existing identities.** The new migration leaves conflicting unique identities untouched, including operator names and imported facts. The historical migrations are unchanged. This is an initial reference snapshot, not a recurring refresh; use the import command or the Update controls below for current upstream data.

The snapshot is adapted from [GeoNames](https://www.geonames.org/), under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/), retrieved on 2026-11-04 from [`countryInfo.txt`](https://download.geonames.org/export/dump/countryInfo.txt) and [`admin1CodesASCII.txt`](https://download.geonames.org/export/dump/admin1CodesASCII.txt). Its SQL maps the same upstream fields as the importer, omits blank optional values, and preserves Unicode and postal-code regular expressions. As in the importer, the `XK` country row is omitted because its upstream numeric code (`0`) fails the schema's three-character requirement. Source SHA-256 hashes are recorded in the migration. Never regenerate an applied migration; publish a new version if the bundled baseline changes.

## Import

```bash
cargo run -p bilibi-web -- geonames-import
cargo run -p bilibi-web -- geonames-import --datasets countries,admin1
cargo run -p bilibi-web -- geonames-import --datasets countries,admin1 --postcodes MY,SG
cargo run -p bilibi-web -- geonames-import --cache-dir /var/lib/bilibi/geonames --force
```

Countries, Admin1 and cities (`cities15000`) import by default, in that order.
**Postcodes are opt-in per country** (`--postcodes MY,SG`, two-letter ISO
codes; `ImportOptions::postcodes`): a country's file ranges from a few rows
to millions, so nothing imports postcodes unasked and no seed ever will. A
country must be imported before its postcodes; its rows are replaced wholesale
(GeoNames gives postcodes no upstream identity), a line naming another country
is skipped, and the operator's corrections (below) are materialized again
before the transaction commits.

`ReferenceImport` (registry service `core/geonames.import`) offers `run` for the operator command and `run_as` for screens. `import_as` runs one `Target` so a screen can report each country as it runs. A run reports one `DatasetReport` per `Target` (a dataset or one country's postcodes), in that order. Both screen entry points normalize postcode country codes and return `ImportError::InvalidCountryIso` before any cache access or network request for the malformed target.

- **Bounded reads and atomic writes.** Bilibi releases its database connection for downloads, extraction and the initial file read. It reads complete lines up to the end of the file or until it reaches 16 MiB of input or 100 batches of 500 valid rows. It writes each target in one transaction, streaming any remaining input in the same batches. A read or database error rolls back that target and ends the run. Earlier targets stay committed. Bilibi skips blank, comment and malformed lines, including rows that fail parser validation. It refuses files with no valid rows or a line over 64 KiB, counting the line ending.
- **Final checks.** Scoped imports check `admin.geonames.update` before preparing each target and again inside its write transaction. A denial at the final check is recorded in the authorization log. Before replacing postcodes, Bilibi confirms the country still exists and takes a lock that prevents deletion or a change to its ISO key until the transaction ends.
- **Local names survive.** A re-import refreshes every upstream fact but never
  replaces a country's `country` or an Admin1 `name`.
- **A moved Admin1 code.** When upstream gives a division a new code, the import adds the new code. The old code's row stays, for the records that name it, and gives up its GeoNames ID.
- **ETag cache.** Downloads go through `base/integration` as system exchanges. Use a durable `--cache-dir` in production. The default is `GEONAMES_CACHE_DIR` or `$TMPDIR/bilibi/geonames`. Bilibi sends the stored ETag in `If-None-Match` and keeps the cached file on a 304. A cached file with no ETag sidecar is trusted for 7 days by default. If the server is unreachable or answers 429, 500, 502, 503 or 504, Bilibi uses a non-empty cached file if available and reports its age. Use `--force` to download again with cache fallback disabled.
- **Cache publication.** A new payload, ETag and extracted entry stay in staging until the database commits the import. Bilibi serializes imports of the same target within a cache directory. A refused import keeps the previous cache. If saving the cache fails after commit, Bilibi reports the import as successful and writes a warning to standard error.
- `--base-url` points at a mirror with GeoNames' `export/dump` layout;
  `--postcodes-url` at one with the `export/zip` layout (`<CC>.zip` holding
  `<CC>.txt`).

Geonames tables are reference data imported wholesale, so the import writes
outside mutation capture, as these tables are excluded from audit.

## Operator postcode corrections

`geonames_postcodes` stays the Belimbing-compatible source and lookup table
and carries no provenance. The `geonames_postcode_overrides` sidecar
(`src/corrections.rs`) stores the operator's desired record, a snapshot of the
upstream row it supersedes (every `source_*` column NULL for an
operator-created row) and a lock version. The desired record is materialized
into the compatible table, so `lookup_postcode` and `search_postcodes` keep
working unchanged, and `page_postcodes` reports each row's `provenance`
(`Geonames` or `Operator`) and opaque `revision`.

- Make postcode corrections through `Geonames::create_postcode`, `Geonames::update_postcode` or the [shared correction operations](#corrections-through-ai-connect). All use the same owner code to check `admin.geonames.update` and keep the sidecar, the compatible row and the audit trail together.
- `PostcodeDraft` is a partial form (`from_params` takes the present keys): a
  `None` field is left as it is, so an inline place-name correction sends only
  `place_name`; an empty string clears an optional field. Refusals come back
  as `PostcodeWriteError::Invalid(Vec<FieldError>)` in fixed words (`can't be
  blank`, `has invalid format`, `is not available`, `should be at most 20
  character(s)`, `must be less than or equal to 90`, …). The country and Admin1 must exist; `admin1_code` takes GeoNames'
  raw value (`14`) or the full identity (`MY.14`) and is stored raw, with
  `admin_name1`/`admin_code1` filled from the Admin1 table. Deliberate
  difference: an Admin1 is resolved only when the draft changes it
  or moves the record to another country, so a place-name correction of an
  upstream row whose admin code is not an Admin1 identity (GeoNames publishes
  such rows) is not refused and keeps that row's admin facts.
- `update_postcode` needs the `revision` the index returned; a stale one is
  `Stale` and changes nothing. The first correction of an upstream row
  snapshots it; later corrections bump the lock version. Saving unchanged
  values leaves the row and its history intact.
- During a country refresh, overrides are selected by both original and
  desired country and locked. An upstream row that still matches its snapshot
  exactly is replaced in place; one that changed stays visible beside the
  operator's record, because Bilibi does not silently hide new upstream facts;
  an operator-created row is reinserted.
- The sidecar row is the operator's decision and goes through mutation
  capture (`base_audit_mutations`, auditable type `geonames_postcode_override`);
  the materialized compatible row and the import do not, as the reference tables are excluded from audit.

## Lookups are bounded

- Page queries (`page_countries`, `page_admin1`, `page_postcodes`) take an untrusted `IndexQuery`. Page sizes clamp to 25/50/100/300, and search text clamps to 255 characters with `LIKE` metacharacters treated literally. The searchable indexes reject NUL in search text. Sort keys resolve through closed enums to static SQL. A malformed country filter matches nothing.
- Lists are capped (`MAX_LIST`); form lookups are capped too (postcode prefix
  10, city names 15, exact postcode places 100).
- Lookups are ungated global reads. The index pages and the AI Connect index operation each require `admin.geonames.list`.
- Callers holding a client can use `country_summary` or the `_on` variants of `get_admin1`, `resolve_admin1`, `admin1_options`, `search_postcodes`, `search_city_names` and `lookup_postcode` on that client. `resolve_admin1` accepts canonical codes (`MY.12`, case-insensitive), country-scoped code suffixes (`12`, `CA`), and human-readable names or `alt_name` values (trimmed, case- and diacritic-insensitive), returning `Admin1Resolution::Ambiguous` with the matching divisions instead of guessing.

## Catalog contributions

- Authz vocabulary: `admin.geonames.view`, `admin.geonames.list` (tenant) and
  `admin.geonames.update` (platform: it edits a table shared by every tenant);
  `tenant_owner` holds all three.
- Grid: table `countries` (global source, keyed by `iso`, read with `list`).
- Menu: the Administration › Geonames branch (`admin.geonames`, visible with
  `admin.geonames.list`) with Countries, Admin1 Divisions and Postcodes.
- Routes: `/geonames/countries`, `/geonames/admin1` and `/geonames/postcodes`
  (registry service `core/geonames.pages`), framed live pages behind
  `admin.geonames.list`.

## Screens

`src/web/` serves the three index screens. Each page keeps its search, sort and page in the URL (`search`, `sortBy`, `sortDir`, `page`, `perPage`; Admin1 adds
`filterCountryIso`, Postcodes `summarySortBy`/`summarySortDir`) through the
shared `ListState`, so Back and reload restore it, and draws its built-in
columns through `ListColumns`/`FlexTable` (add, remove, reorder, zoom and
reset without a Grid catalog). The route gate is `admin.geonames.list`;
`admin.geonames.update` only decides whether the write controls are drawn,
and every write asks for it again inside the API it calls. A refusal is a
flash, never a page-clearing error.

- **Countries**: ISO, editable name, capital, phone, currency, population and updated date. Update (operators) runs `ReferenceImport::import_as` for the countries dataset in the background and reports what it did: a fresh or confirmed-current download counts as an update, a fallback to the cached file is a warning that says how old that data is, and a failed download or import says the data was not changed.
- **Admin1 Divisions**: country filter (only countries with divisions), code, editable name, alt name, updated date. Update (operators; Belimbing's Admin1 `update`) runs the same background import for the Admin1 dataset: GeoNames' whole `admin1CodesASCII.txt`, every country's divisions, with the same report.
- **Postcodes**: the per-country totals card with its own sort, the index with a `Local` badge on operator rows, an inline place-name correction that carries the row's revision in the fact's id (`{id}|{revision}`), the Edit action per row and the New/Edit Postcode dialog. The dialog focuses Postcode when it opens, validates as values change and lists the chosen country's divisions by name and code. Use the clear button to remove a saved division. Field errors appear beside their fields. A stale revision or vanished row closes the dialog with a message and reloads the list. Import and Update (operators; Belimbing `Postcodes\Index::{import, update}`): Import opens the country picker (search, a checkbox grid with ISO codes, already-imported countries marked), and pressed again runs the ticked countries' postcodes through `ReferenceImport::import_as`, one country at a time in the background (`src/refresh.rs`), so the page shows which country is running and the rows so far; Update runs every imported country again. The finished run is one flash that names what was imported, what was imported from the local download because the download failed (Import) or kept its existing data (Update), and what was not imported and why. A result lands on the page that started the run; leaving it loses the message, not the import.

### Corrections through AI Connect

Use `core.geonames.index` to find the record. Propose the correction and show the review before committing. Both the browser and AI Connect use the operations below. The contracts check `admin.geonames.list` and the platform permission `admin.geonames.update` during preview and again before writing.

- `core.geonames.country.rename` and `core.geonames.admin1.rename` require the current name you read and a different, single-line replacement. A stale current name stops the rename.
- `core.geonames.postcode.create` adds a local postcode. Omit accuracy to use the default, or send an empty string for unknown accuracy.
- `core.geonames.postcode.update` uses the revision from the index. Send only the fields you want to change. Use an empty string to clear the division, latitude, longitude or accuracy.

When assigning a division to a postcode, send its code as `admin1_code` and its exact name from the index as `expected_admin1_name`. If the name changes before approval, check it again and show a new review. Saving a postcode in another country clears the old division unless you supply one for the new country.

Run `scripts/run-walkthroughs.sh geonames-parity` to check browser and AI Connect results, postcode history, stale inputs and permission refusals in a disposable database.

Name updates write the reference tables outside mutation capture, like the
import, as the reference tables are excluded from audit; postcode corrections
are audited through the sidecar as described above.

### Background updates through AI Connect

Review the update before starting it. Bilibi checks the operator's permission before each download and again before applying the data. The receipt confirms that the run started. When you start a run from the browser, that page also shows the progress and result.

- Use `core.geonames.countries.refresh` to update countries.
- Use `core.geonames.admin1.refresh` to update first-level divisions across all countries.
- Use `core.geonames.postcodes.refresh` with `country_isos` to import or update specific countries. For example, pass `["MY", "SG"]` for Malaysia and Singapore.

## Running proof

```bash
DATABASE_URL=<disposable db> BILIBI_DISPOSABLE_GEONAMES_DEMO=yes \
  cargo run -p bilibi-geonames --example geonames-walkthrough
```

Shows the installed snapshot, then deliberately empties the disposable database's geography to demonstrate empty lookups, a few hand-inserted rows, hostile input and the Grid catalog entry. Run on a fresh database to inspect initial seeding; the snapshot is not replayed after the walkthrough clears it.

```bash
DATABASE_URL=<disposable migrated db> BILIBI_DISPOSABLE_GEONAMES_DEMO=yes \
  cargo run -p bilibi-geonames --example geonames-import-walkthrough
```

Serves the files in [`sample/`](sample/README.md) with a local ETag fixture. It exercises first import, 304 revalidation, local-name preservation, a moved Admin1 code, 503 and unreachable-server fallback, `--force`, a file with no valid rows, the ETag-less cache lifetime and the permission check. It also checks city rollback on a database error beyond the initial read and deduplication across the read cutoff. During a paused download, it revokes permission and checks the denial log, committed data and cache.

```bash
DATABASE_URL=<disposable migrated db> BILIBI_DISPOSABLE_GEONAMES_DEMO=yes \
  cargo run -p bilibi-geonames --example geonames-import-walkthrough -- postcodes
```

Imports countries, Admin1 and the opted-in `MY` postcodes from the same fixture. It checks permissions, new rows, field errors, inline corrections, stale revisions, a refresh that reapplies corrections, upstream changes beside corrected records, a file with no valid rows that leaves the cache intact, a missing country, a malformed `--postcodes` and the audit trail for corrections. It pauses downloads to check a concurrent correction, a country deleted before replacement and permission revoked before replacement. It also compares committed rows, corrections and cache before and after a late read failure.

Both import walkthroughs use Python 3 and a filesystem that supports Linux file leases to pause a valid cached-file import while another lookup uses the only pooled database connection.

To try the command itself offline, zip `sample/cities15000.txt` as
`cities15000.zip` and `sample/MY.txt` as `MY.zip` beside the other two files,
serve that directory over HTTP and pass it as both `--base-url` and
`--postcodes-url`.

The Postcodes table shows **First-level division** names by default, and the table tab also offers **Latitude**, **Longitude** and **Accuracy** from the Edit postcode dialog. Shared record fields keep the labels together.
