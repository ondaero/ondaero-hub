// SPDX-License-Identifier: GPL-3.0-or-later
//! From a hub's SQLite file to PostgreSQL (`ondaero-hub import-sqlite FILE`, docs/MIGRATION.md).
//!
//! The file is only read: a consistent copy of it is made first (what is still in its `-wal` file included), and the
//! copy is brought up to this version's schema and read from. Everything is put into an empty PostgreSQL database in
//! one transaction, with the same ids, hashes and order, then read back and compared row by row (a SHA-256 of each
//! table on both sides). Only if all of it is the same is the transaction kept, so a run that stops half way leaves
//! nothing behind and is simply run again; one that had finished is only compared again. Devices keep their tokens: nobody signs in again.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{Mode, Postgres};
use crate::db::{Cell, Database, Db, PgSettings, Row, Val};
use crate::lease::Lease;
use crate::store::{self, SCHEMA_VERSION, now_ms};

type Result<T> = std::result::Result<T, String>;

/// Rows put in with one statement, and the most values either database takes in one.
const ROWS: usize = 500;
const VALUES: usize = 30_000;

fn file(error: crate::db::Error) -> String {
    format!("the SQLite file: {error}")
}

fn server(error: crate::db::Error) -> String {
    format!("PostgreSQL: {error}")
}

/// Copies `source` into `postgres`, or with `dry_run` does all of it and takes it back.
pub async fn run(source: &Path, postgres: &Postgres, mode: Mode, dry_run: bool) -> Result<Value> {
    if !source.is_file() {
        return Err(format!("{}: no such file", source.display()));
    }
    // No hub works on that database meanwhile: one that does holds the lease, and this would wait for it.
    let lease = tokio::time::timeout(Duration::from_secs(10), Lease::take(postgres.settings.clone()))
        .await
        .map_err(|_| {
            "a hub works on this PostgreSQL database (or it does not answer): stop the hub first".to_string()
        })??;
    let done = copy_all(source, postgres, mode, dry_run).await;
    lease.give_up().await;
    done
}

/// The way back (`ondaero-hub export-sqlite FILE`): everything in `postgres`, what was written since the import
/// included, into a new SQLite file, compared as `run` does.
pub async fn back(postgres: &Postgres, file_path: &Path, mode: Mode) -> Result<Value> {
    if file_path.exists() {
        return Err(format!("{}: is there already", file_path.display()));
    }
    let lease = tokio::time::timeout(Duration::from_secs(10), Lease::take(postgres.settings.clone()))
        .await
        .map_err(|_| {
            "a hub works on this PostgreSQL database (or it does not answer): stop the hub first".to_string()
        })??;
    // Under another name until all of it is there.
    let mut part = file_path.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let done: Result<Sums> = async {
        if part.exists() {
            std::fs::remove_file(&part).map_err(|error| format!("{}: {error}", part.display()))?;
        }
        let settings = PgSettings {
            statement: Duration::from_secs(3600),
            ..postgres.settings.clone()
        };
        let old = store::open_postgres(&settings, None, mode).await.map_err(server)?;
        let new = store::open_in(&part, mode).await.map_err(file)?;
        let sums = write_back(&old, &new).await;
        old.close().await;
        new.close().await;
        let sums = sums?;
        std::fs::rename(&part, file_path).map_err(|error| format!("{}: {error}", file_path.display()))?;
        Ok(sums)
    }
    .await;
    lease.give_up().await;
    let sums = done?;
    Ok(json!({
        "file": file_path.display().to_string(),
        "schema": SCHEMA_VERSION,
        "rows": sums.values().map(|table| table.0).sum::<usize>(),
        "tables": wire(&sums),
        "same": true,
    }))
}

async fn write_back(old: &Database, new: &Database) -> Result<Sums> {
    let mut old = old.acquire().await.map_err(server)?;
    let mut new = new.acquire().await.map_err(file)?;
    let tables = tables(&mut new, &mut old).await?;
    let mut tx = new.begin().await.map_err(file)?;
    // A new file has its first person and their space, made by the first migration.
    for table in tables.iter().rev() {
        tx.execute(&format!("DELETE FROM \"{}\"", table.name), ())
            .await
            .map_err(file)?;
    }
    let mut sums = Sums::new();
    for table in &tables {
        let sum = copy_table(&mut old, &mut tx, table).await?;
        if digest(&mut tx, table).await.map_err(file)? != sum {
            return Err(format!("{}: the file has not the same: nothing was kept", table.name));
        }
        sums.insert(table.name.clone(), sum);
    }
    tx.commit().await.map_err(file)?;
    check_references(&mut new).await?;
    Ok(sums)
}

fn wire(sums: &Sums) -> Value {
    sums.iter()
        .map(|(name, (rows, sha256))| (name.clone(), json!({"rows": rows, "sha256": sha256})))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

async fn copy_all(source: &Path, postgres: &Postgres, mode: Mode, dry_run: bool) -> Result<Value> {
    let began = std::time::Instant::now();
    let Copies {
        kept,
        read,
        scratch,
        mut watch,
    } = copies(source, dry_run).await?;
    let result = async {
        // The copy is brought up to date, never the file itself or what is kept of it.
        let old = store::open_in(&read, mode).await.map_err(file)?;
        let patient = |settings: &PgSettings| PgSettings {
            statement: Duration::from_secs(3600),
            ..settings.clone()
        };
        let role = patient(postgres.migrate.as_ref().unwrap_or(&postgres.settings));
        let new = store::open_postgres(&patient(&postgres.settings), Some(&role), mode)
            .await
            .map_err(server)?;
        let tables = transfer(&old, &new, &mut watch, dry_run).await;
        old.close().await;
        new.close().await;
        tables
    }
    .await;
    drop(scratch);
    let Copied { tables, already } = result?;
    let rows: usize = tables.values().map(|table| table.0).sum();
    Ok(json!({
        "dry_run": dry_run,
        "schema": SCHEMA_VERSION,
        "source": source.display().to_string(),
        "backup": kept.map(|path| path.display().to_string()),
        "rows": rows,
        "tables": wire(&tables),
        "same": true,
        "already": already,
        "seconds": began.elapsed().as_secs_f64(),
    }))
}

struct Copies {
    /// The file as it was, beside it (not of a dry run).
    kept: Option<PathBuf>,
    /// The one that is brought up to date and read.
    read: PathBuf,
    scratch: Scratch,
    /// The file itself: whether someone still writes to it.
    watch: Watch,
}

/// Another connection's writes change what SQLite answers here.
struct Watch {
    db: Db,
    version: i64,
}

impl Watch {
    async fn now(db: &mut Db) -> Result<i64> {
        db.query_row("PRAGMA data_version", (), |row| row.get(0))
            .await
            .map_err(file)
    }

    async fn unchanged(&mut self) -> Result<()> {
        if Watch::now(&mut self.db).await? == self.version {
            return Ok(());
        }
        Err("a hub still writes to the SQLite file: nothing was kept. Stop it and run this again".into())
    }
}

/// Consistent copies of the file, on its disk. What they are made of is checked first.
async fn copies(source: &Path, dry_run: bool) -> Result<Copies> {
    let scratch = Scratch::beside(source)?;
    let read = scratch.0.join("copy.db");
    let kept = (!dry_run).then(|| {
        let mut name = source.as_os_str().to_owned();
        name.push(format!(".before-postgres-{}", now_ms()));
        PathBuf::from(name)
    });
    let database = Database::sqlite(source, false).await.map_err(file)?;
    let mut db = database.acquire().await.map_err(file)?;
    let version = store::version(&mut db).await.map_err(file)?;
    if version > SCHEMA_VERSION {
        return Err(format!(
            "its schema is {version}, newer than this hub's ({SCHEMA_VERSION}): use the newer hub's import-sqlite"
        ));
    }
    let tables: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('devices', 'kv')",
            (),
            |row| row.get(0),
        )
        .await
        .map_err(file)?;
    if tables != 2 {
        return Err("this is not a hub's database".into());
    }
    let sound: String = db
        .query_row("PRAGMA integrity_check(1)", (), |row| row.get(0))
        .await
        .map_err(file)?;
    if sound != "ok" {
        return Err(format!("the SQLite file is damaged: {sound}"));
    }
    let version = Watch::now(&mut db).await?;
    for copy in kept.iter().chain([&read]) {
        let path = copy.to_str().ok_or("the file's folder has a name that is not text")?;
        db.execute("VACUUM INTO ?", [path]).await.map_err(file)?;
    }
    let mut watch = Watch { db, version };
    watch.unchanged().await?;
    Ok(Copies {
        kept,
        read,
        scratch,
        watch,
    })
}

/// A folder of its own that goes when it is dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn beside(source: &Path) -> Result<Scratch> {
        let mut name = source.as_os_str().to_owned();
        name.push(format!(".import-{}", crate::random::token_urlsafe(6)));
        let path = PathBuf::from(name);
        std::fs::create_dir(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(Scratch(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A table as both databases have it.
struct Table {
    name: String,
    /// `rowid` among them where the order rows were made in counts.
    columns: Vec<String>,
    /// Whether each is a number (else a text).
    numbers: Vec<bool>,
    /// What its rows are put in order by to compare them.
    order: Vec<String>,
}

impl Table {
    fn quoted(names: &[String]) -> String {
        names
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn select(&self) -> String {
        format!(
            "SELECT {} FROM \"{}\" ORDER BY {}",
            Table::quoted(&self.columns),
            self.name,
            Table::quoted(&self.order)
        )
    }
}

/// Each table's rows and their SHA-256.
type Sums = BTreeMap<String, (usize, String)>;

struct Copied {
    tables: Sums,
    /// An earlier run had done it all, and only could not say so.
    already: bool,
}

async fn transfer(old: &Database, new: &Database, watch: &mut Watch, dry_run: bool) -> Result<Copied> {
    let mut old = old.acquire().await.map_err(file)?;
    let mut new = new.acquire().await.map_err(server)?;
    check_references(&mut old).await?;
    let tables = tables(&mut old, &mut new).await?;
    let mut tx = new.begin().await.map_err(server)?;
    // Not with a person waiting: it may take as long as it takes.
    tx.execute_batch("SET LOCAL idle_in_transaction_session_timeout = 0; SET LOCAL lock_timeout = '10s'")
        .await
        .map_err(server)?;
    if let Some(tables) = imported(&mut old, &mut tx, &tables).await? {
        return Ok(Copied { tables, already: true });
    }
    for table in &tables {
        let held: bool = tx
            .query_row(
                &format!("SELECT EXISTS (SELECT 1 FROM \"{}\")", table.name),
                (),
                |row| row.get(0),
            )
            .await
            .map_err(server)?;
        if held {
            return Err(format!(
                "this PostgreSQL database is not empty ({} has rows): nothing was changed. Import into a new database",
                table.name
            ));
        }
    }
    let mut copied = Sums::new();
    for table in &tables {
        let sum = copy_table(&mut old, &mut tx, table).await?;
        let there = digest(&mut tx, table).await.map_err(server)?;
        if sum != there {
            return Err(format!(
                "{}: {} rows read, {} in PostgreSQL, and they are not the same: nothing was kept",
                table.name, sum.0, there.0
            ));
        }
        copied.insert(table.name.clone(), sum);
    }
    watch.unchanged().await?;
    if !dry_run {
        for table in tables.iter().filter(|table| table.columns[0] == "rowid") {
            // What is added from now on comes after what was copied.
            let next = format!(
                "SELECT setval(pg_get_serial_sequence('{0}', 'rowid'), COALESCE((SELECT MAX(rowid) FROM {0}), 0) + 1, false)",
                table.name
            );
            tx.query_row(&next, (), |_| Ok(())).await.map_err(server)?;
        }
        let rows: usize = copied.values().map(|table| table.0).sum();
        tx.put("imported", &json!({"at_ms": now_ms(), "rows": rows}))
            .await
            .map_err(server)?;
        tx.commit().await.map_err(server)?;
        new.execute_batch("ANALYZE").await.map_err(server)?;
    }
    Ok(Copied {
        tables: copied,
        already: false,
    })
}

/// A run that was cut off right after it had finished (or is run twice): the database has all of the file, compared
/// again. One a hub has worked on since is left as it is.
async fn imported(old: &mut Db, tx: &mut Db, tables: &[Table]) -> Result<Option<Sums>> {
    // Taken back with the transaction: the file has no such mark.
    if tx
        .execute("DELETE FROM kv WHERE key = 'imported'", ())
        .await
        .map_err(server)?
        == 0
    {
        return Ok(None);
    }
    let mut sums = Sums::new();
    for table in tables {
        let sum = digest(old, table).await.map_err(file)?;
        if digest(tx, table).await.map_err(server)? != sum {
            return Err(format!(
                "a SQLite file was imported into this PostgreSQL database before, and {} is not as in this file (a hub \
                 has worked on it since, or it was another file): nothing was changed",
                table.name
            ));
        }
        sums.insert(table.name.clone(), sum);
    }
    Ok(Some(sums))
}

/// Rows that name one that is not there would be refused by PostgreSQL in the middle of it: said before, all of them.
async fn check_references(old: &mut Db) -> Result<()> {
    let broken: Vec<(String, String)> = old
        .query_map("PRAGMA foreign_key_check", (), |row| Ok((row.get(0)?, row.get(2)?)))
        .await
        .map_err(file)?;
    if broken.is_empty() {
        return Ok(());
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (table, parent) in broken {
        *counts.entry(format!("{table} → {parent}")).or_default() += 1;
    }
    let counts: Vec<String> = counts.iter().map(|(what, count)| format!("{what}: {count}")).collect();
    Err(format!(
        "rows in the SQLite file name others that are gone ({}): nothing was changed",
        counts.join(", ")
    ))
}

/// Every table of the file, those others refer to first.
async fn tables(old: &mut Db, new: &mut Db) -> Result<Vec<Table>> {
    let names: Vec<String> = old
        .query_map(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            (),
            |row| row.get(0),
        )
        .await
        .map_err(file)?;
    let mut waiting = Vec::new();
    for name in names {
        let found: Vec<(String, i64)> = old
            .query_map(&format!("PRAGMA table_info(\"{name}\")"), (), |row| {
                Ok((row.get("name")?, row.get("pk")?))
            })
            .await
            .map_err(file)?;
        let parents: HashSet<String> = old
            .query_map(&format!("PRAGMA foreign_key_list(\"{name}\")"), (), |row| {
                row.get("table")
            })
            .await
            .map_err(file)?
            .into_iter()
            .filter(|parent| *parent != name)
            .collect();
        let theirs: Vec<(String, String)> = new
            .query_map(
                "SELECT column_name, data_type FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = ?",
                [&name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .await
            .map_err(server)?;
        let number = |column: &str| {
            theirs
                .iter()
                .find(|(known, _)| known == column)
                .map(|(_, kind)| kind != "text")
        };
        let mut columns: Vec<String> = found.iter().map(|(column, _)| column.clone()).collect();
        let mut order: Vec<(i64, String)> = found
            .into_iter()
            .filter(|(_, pk)| *pk > 0)
            .map(|(c, pk)| (pk, c))
            .collect();
        order.sort();
        if number("rowid").is_some() {
            columns.insert(0, "rowid".into());
        }
        if columns.len() != theirs.len() {
            return Err(format!(
                "{name} has not the same columns in PostgreSQL: nothing was changed"
            ));
        }
        let mut numbers = Vec::new();
        for column in &columns {
            numbers.push(
                number(column).ok_or_else(|| format!("{name}.{column} is not in PostgreSQL: nothing was changed"))?,
            );
        }
        let order = order.into_iter().map(|(_, column)| column).collect::<Vec<_>>();
        if order.is_empty() {
            return Err(format!("{name} has no primary key"));
        }
        waiting.push((
            parents,
            Table {
                name,
                columns,
                numbers,
                order,
            },
        ));
    }
    let mut ordered: Vec<Table> = Vec::new();
    while !waiting.is_empty() {
        let left: HashSet<String> = waiting.iter().map(|(_, table)| table.name.clone()).collect();
        let (ready, later): (Vec<_>, Vec<_>) = waiting.into_iter().partition(|(parents, _)| parents.is_disjoint(&left));
        if ready.is_empty() {
            return Err("its tables refer to each other in a circle".into());
        }
        ordered.extend(ready.into_iter().map(|(_, table)| table));
        waiting = later;
    }
    // A trigger takes a person off a list's guests as they come into its space: spaces' people first.
    ordered.sort_by_key(|table| table.name == "board_access");
    Ok(ordered)
}

/// A value as PostgreSQL's column takes it. SQLite keeps whatever it is given in any column; a hub never wrote
/// anything else, but a hand may have.
fn value(cell: &Cell, number: bool) -> std::result::Result<Val, &'static str> {
    Ok(match (cell, number) {
        (Cell::Null, true) => Val::Int(None),
        (Cell::Null, false) => Val::Text(None),
        (Cell::Int(value), true) => Val::Int(Some(*value)),
        (Cell::Real(value), true) if value.fract() == 0.0 && value.abs() < 9e15 => Val::Int(Some(*value as i64)),
        (Cell::Text(text), true) => Val::Int(Some(text.trim().parse().map_err(|_| "a number is not one")?)),
        (Cell::Real(_), true) => return Err("a whole number is not one"),
        (Cell::Text(text), false) if text.contains('\0') => return Err("a text has a zero byte in it"),
        (Cell::Text(text), false) => Val::Text(Some(text.clone())),
        (Cell::Int(value), false) => Val::Text(Some(value.to_string())),
        (Cell::Real(value), false) => Val::Text(Some(value.to_string())),
    })
}

/// One value in a table's checksum: its kind and length before it, so no two rows read alike.
fn add(hash: &mut ring::digest::Context, value: &Val) {
    match value {
        Val::Int(None) | Val::Text(None) => hash.update(b"n"),
        Val::Int(Some(number)) => {
            hash.update(b"i");
            hash.update(&number.to_be_bytes());
        }
        Val::Text(Some(text)) => {
            hash.update(b"t");
            hash.update(&(text.len() as u64).to_be_bytes());
            hash.update(text.as_bytes());
        }
        // `value` makes neither: no column of a hub is one.
        Val::Bool(_) | Val::Real(_) => hash.update(b"?"),
    }
}

fn values(table: &Table, row: &Row) -> std::result::Result<Vec<Val>, String> {
    row.cells()
        .iter()
        .zip(&table.numbers)
        .zip(&table.columns)
        .map(|((cell, number), column)| value(cell, *number).map_err(|what| format!("{}.{column}: {what}", table.name)))
        .collect()
}

/// Reads the table a page at a time, so a big one is never in memory whole.
async fn pages(
    db: &mut Db,
    table: &Table,
    mut work: impl AsyncFnMut(Vec<Vec<Val>>) -> Result<()>,
) -> std::result::Result<(), String> {
    let page = ROWS.min(VALUES / table.columns.len().max(1));
    let key: Vec<usize> = table
        .order
        .iter()
        .map(|name| {
            table
                .columns
                .iter()
                .position(|column| column == name)
                .unwrap_or_default()
        })
        .collect();
    let mut after: Option<Vec<Val>> = None;
    loop {
        let select = table.select();
        let (head, order) = select.split_once(" ORDER BY ").unwrap_or((&select, "1"));
        let (filter, args) = match &after {
            None => (String::new(), Vec::new()),
            Some(last) => (
                format!(
                    " WHERE ({}) > ({})",
                    Table::quoted(&table.order),
                    vec!["?"; last.len()].join(", ")
                ),
                last.clone(),
            ),
        };
        let query = format!("{head}{filter} ORDER BY {order} LIMIT {page}");
        let rows: Vec<std::result::Result<Vec<Val>, String>> = db
            .query_map(&query, args, |row| Ok(values(table, row)))
            .await
            .map_err(|error| format!("{}: {error}", table.name))?;
        let rows = rows.into_iter().collect::<std::result::Result<Vec<_>, _>>()?;
        let full = rows.len() == page;
        after = rows
            .last()
            .map(|row| key.iter().map(|index| row[*index].clone()).collect());
        if !rows.is_empty() {
            work(rows).await?;
        }
        if !full {
            return Ok(());
        }
    }
}

async fn copy_table(old: &mut Db, new: &mut Db, table: &Table) -> Result<(usize, String)> {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut count = 0;
    let one = format!("({})", vec!["?"; table.columns.len()].join(", "));
    let into = format!(
        "INSERT INTO \"{}\" ({}) VALUES ",
        table.name,
        Table::quoted(&table.columns)
    );
    pages(old, table, async |rows| {
        for value in rows.iter().flatten() {
            add(&mut hash, value);
        }
        count += rows.len();
        let query = format!("{into}{}", vec![one.as_str(); rows.len()].join(", "));
        let args: Vec<Val> = rows.into_iter().flatten().collect();
        new.execute(&query, args)
            .await
            .map(|_| ())
            .map_err(|error| format!("{}: {error}", table.name))
    })
    .await?;
    Ok((count, hex::encode(hash.finish())))
}

async fn digest(db: &mut Db, table: &Table) -> crate::db::Result<(usize, String)> {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut count = 0;
    pages(db, table, async |rows| {
        for value in rows.iter().flatten() {
            add(&mut hash, value);
        }
        count += rows.len();
        Ok(())
    })
    .await
    .map_err(crate::db::Error::Shape)?;
    Ok((count, hex::encode(hash.finish())))
}
