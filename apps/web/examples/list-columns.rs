//! Checks every list's database table against a migrated database, and prints
//! what each one shows, offers and leaves out.
//!
//! Run it with `DATABASE_URL` naming a database the app has migrated. It reads
//! the database's catalogue and writes nothing. It fails when a declaration
//! (`bilibi_table_columns::table_columns!`) names a table or a column the
//! database does not have, or reads a table without a tenant column and does
//! not say why that is safe. A column added later needs no line here: it is
//! offered, or left out by a rule whose reason is printed.
use bilibi_table_columns::{declared, Coverage};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[tokio::main]
async fn main() -> Result<()> {
    // Links every module, so each one declares its lists.
    bilibi_web::modules()?;
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let db = pool.open();
    let client = db.get().await?;
    let lists = declared();
    if lists.is_empty() {
        return Err("no list declares its table; is the app linked?".into());
    }
    let mut broken = Vec::new();
    println!("| Module | List | Shown by default | Offered | Left out |");
    println!("| --- | --- | --- | --- | --- |");
    for (module, list) in &lists {
        let columns = match list.columns.coverage(&**client).await? {
            Ok(columns) => columns,
            Err(error) => {
                broken.push(format!("{module} {}: {error}", list.name));
                continue;
            }
        };
        let (mut shown, mut offered, mut excluded) = (Vec::new(), Vec::new(), Vec::new());
        for (column, coverage) in columns {
            match coverage {
                Coverage::Shown(_) => shown.push(column),
                Coverage::Offered(label) => offered.push(label),
                Coverage::Excluded(reason) => excluded.push(format!("{column}: {reason}")),
            }
        }
        println!(
            "| {module} | {} (`{}`) | {} | {} | {} |",
            list.name,
            list.columns.table(),
            shown.join(", "),
            offered.join(", "),
            excluded.join("; ")
        );
    }
    if broken.is_empty() {
        println!("\n{} lists checked.", lists.len());
        return Ok(());
    }
    for error in &broken {
        eprintln!("{error}");
    }
    Err(format!(
        "{} lists name what the database does not have",
        broken.len()
    )
    .into())
}
