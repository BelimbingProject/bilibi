//! The geonames importer and postcode walkthroughs, in one example: both start
//! from the same migrated database and fixture server, so running them together
//! saves a migration and a server start without dropping a step. Each is still
//! its own process: `postcodes` names the second, whose registrations would
//! otherwise duplicate the first's.
#[path = "../support/fixture.rs"]
mod fixture;
mod import;
mod postcodes;

fn main() -> bilibi_database::Result<()> {
    if std::env::args().any(|arg| arg == "postcodes") {
        postcodes::main()
    } else {
        import::main()
    }
}
