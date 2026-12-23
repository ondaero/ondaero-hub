// SPDX-License-Identifier: GPL-3.0-or-later
//! The database: one interface over SQLite (a self-hosted hub) and PostgreSQL (the cloud one), both asynchronous
//! (SQLx). Everything above it (`store`, `tasks`, `transfers`, `api`) is written once.
//!
//! - A query is SQL both understand, with SQLite's placeholders (`?`, `?3`); for PostgreSQL they become `$n`. Where the
//!   two differ the caller asks (`Db::postgres`, `Db::for_update`).
//! - `Database` is the pool. SQLite has one connection, on a thread of its own: its writers would wait for one another
//!   anyway, and a Raspberry Pi has no memory to spare. PostgreSQL has `pool_min..=pool_max`.
//! - `Db` is a connection taken from the pool; `Db::begin` starts a transaction on it (a savepoint inside another).
//!   One that is dropped without `commit` is rolled back, also when the request it served was cut off.
//! - **Take one connection at a time.** Holding one while waiting for another is a deadlock with SQLite at once and
//!   with PostgreSQL under load: what needs the database gets `&mut Db` from its caller.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use futures_util::TryStreamExt;
use sqlx::pool::PoolConnection;
use sqlx::postgres::{PgArguments, PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};
use sqlx::sqlite::{SqliteArguments, SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sqlx::{Arguments, AssertSqlSafe, Column, Connection, Postgres, Row as _, Sqlite, TypeInfo, ValueRef};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::metrics::metrics;

// Errors

#[derive(Debug)]
pub enum Error {
    /// `query_row` found nothing (`optional` makes it `None`).
    NoRows,
    Sqlx(sqlx::Error),
    /// A value of another kind than asked for, or a column that is not there: a mistake in the program.
    Shape(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// The database's own code for it (an SQLSTATE, or SQLite's number).
    pub fn code(&self) -> Option<String> {
        match self {
            Error::Sqlx(sqlx::Error::Database(error)) => error.code().map(|code| code.into_owned()),
            _ => None,
        }
    }

    /// A unique index refused the row.
    pub fn is_unique(&self) -> bool {
        matches!(self, Error::Sqlx(sqlx::Error::Database(error)) if error.is_unique_violation())
    }

    /// The database could not be reached, or had no connection free in time: the same request may work later.
    pub fn is_unavailable(&self) -> bool {
        match self {
            Error::Sqlx(sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed) => true,
            // 57P0x: shutting down; 53xxx: out of resources; 08xxx: the connection; 25006: a standby. And what took
            // too long or gave way to another (57014, 55P03, 40P01, 40001): nothing was kept, and it may work next time.
            // 55000: it takes no connections now, as while a backup is put back.
            Error::Sqlx(sqlx::Error::Database(error)) => error.code().is_some_and(|code| {
                code.len() == 5
                    && ["57P", "53", "08", "25006", "55000", "57014", "55P03", "40P01", "40001"]
                        .iter()
                        .any(|class| code.starts_with(class))
            }),
            _ => false,
        }
    }

    /// Every connection was taken for too long: nothing was asked of the database yet.
    pub fn is_busy(&self) -> bool {
        matches!(self, Error::Sqlx(sqlx::Error::PoolTimedOut))
    }

    /// Its kind for the metrics.
    fn kind(&self) -> &'static str {
        match self {
            Error::Sqlx(sqlx::Error::PoolTimedOut) => "pool_timeout",
            Error::Sqlx(sqlx::Error::Database(error)) => match error.code().as_deref() {
                Some("57014") => "statement_timeout",
                Some("55P03") => "lock_timeout",
                Some("40P01") => "deadlock",
                Some("40001") => "serialization",
                _ if error.is_unique_violation() => "unique",
                _ => "database",
            },
            error if error.is_unavailable() => "unavailable",
            _ => "other",
        }
    }
}

/// Says what went wrong without the values of the query: they may be what a task says, or an address.
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NoRows => f.write_str("no rows"),
            Error::Shape(what) => f.write_str(what),
            Error::Sqlx(sqlx::Error::Database(error)) => {
                write!(f, "error {}", error.code().unwrap_or_default())?;
                match error.constraint() {
                    Some(constraint) => write!(f, " ({constraint})"),
                    None => Ok(()),
                }
            }
            Error::Sqlx(sqlx::Error::PoolTimedOut) => f.write_str("no connection free in time"),
            Error::Sqlx(sqlx::Error::PoolClosed) => f.write_str("closed"),
            Error::Sqlx(sqlx::Error::Io(error)) => write!(f, "unreachable: {}", error.kind()),
            Error::Sqlx(sqlx::Error::Tls(_)) => f.write_str("TLS failed"),
            Error::Sqlx(sqlx::Error::Configuration(_)) => f.write_str("its address or settings cannot be used"),
            Error::Sqlx(_) => f.write_str("failed"),
        }
    }
}

impl std::error::Error for Error {}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Error {
        match error {
            sqlx::Error::RowNotFound => Error::NoRows,
            error => Error::Sqlx(error),
        }
    }
}

/// `None` instead of "no rows".
pub trait OptionalExtension<T> {
    fn optional(self) -> Result<Option<T>>;
}

impl<T> OptionalExtension<T> for Result<T> {
    fn optional(self) -> Result<Option<T>> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(Error::NoRows) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

// Values going in

/// A query's argument. A missing one keeps its type: PostgreSQL asks for it.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Int(Option<i64>),
    Text(Option<String>),
    Bool(bool),
    Real(f64),
}

pub trait ToVal {
    fn val(&self) -> Val;
}

impl<T: ToVal + ?Sized> ToVal for &T {
    fn val(&self) -> Val {
        (**self).val()
    }
}

impl ToVal for Val {
    fn val(&self) -> Val {
        self.clone()
    }
}

impl ToVal for i64 {
    fn val(&self) -> Val {
        Val::Int(Some(*self))
    }
}

impl ToVal for Option<i64> {
    fn val(&self) -> Val {
        Val::Int(*self)
    }
}

impl ToVal for bool {
    fn val(&self) -> Val {
        Val::Bool(*self)
    }
}

impl ToVal for str {
    fn val(&self) -> Val {
        Val::Text(Some(self.to_string()))
    }
}

impl ToVal for String {
    fn val(&self) -> Val {
        Val::Text(Some(self.clone()))
    }
}

impl ToVal for Option<String> {
    fn val(&self) -> Val {
        Val::Text(self.clone())
    }
}

impl ToVal for Option<&str> {
    fn val(&self) -> Val {
        Val::Text(self.map(str::to_string))
    }
}

impl ToVal for Option<&String> {
    fn val(&self) -> Val {
        Val::Text(self.cloned())
    }
}

/// A query's arguments: `()`, an array of one kind, or `params![…]`.
pub trait Params {
    fn vals(self) -> Vec<Val>;
}

impl Params for () {
    fn vals(self) -> Vec<Val> {
        Vec::new()
    }
}

impl Params for Vec<Val> {
    fn vals(self) -> Vec<Val> {
        self
    }
}

impl<T: ToVal, const N: usize> Params for [T; N] {
    fn vals(self) -> Vec<Val> {
        self.iter().map(ToVal::val).collect()
    }
}

#[macro_export]
macro_rules! params {
    ($($value:expr),* $(,)?) => { vec![$($crate::db::ToVal::val(&$value)),*] as Vec<$crate::db::Val> };
}

// Values coming out

#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
}

/// A row, read out of the driver's.
#[derive(Clone, Debug)]
pub struct Row {
    names: Arc<[String]>,
    cells: Vec<Cell>,
}

pub trait RowIndex {
    fn of(&self, row: &Row) -> Option<usize>;
}

impl RowIndex for usize {
    fn of(&self, row: &Row) -> Option<usize> {
        (*self < row.cells.len()).then_some(*self)
    }
}

impl RowIndex for &str {
    fn of(&self, row: &Row) -> Option<usize> {
        row.names.iter().position(|name| name == self)
    }
}

pub trait FromCell: Sized {
    fn from_cell(cell: &Cell) -> Option<Self>;
}

impl FromCell for i64 {
    fn from_cell(cell: &Cell) -> Option<i64> {
        match cell {
            Cell::Int(value) => Some(*value),
            _ => None,
        }
    }
}

impl FromCell for bool {
    fn from_cell(cell: &Cell) -> Option<bool> {
        i64::from_cell(cell).map(|value| value != 0)
    }
}

impl FromCell for String {
    fn from_cell(cell: &Cell) -> Option<String> {
        match cell {
            Cell::Text(text) => Some(text.clone()),
            _ => None,
        }
    }
}

impl<T: FromCell> FromCell for Option<T> {
    fn from_cell(cell: &Cell) -> Option<Option<T>> {
        match cell {
            Cell::Null => Some(None),
            cell => T::from_cell(cell).map(Some),
        }
    }
}

impl Row {
    pub fn get<I: RowIndex, T: FromCell>(&self, index: I) -> Result<T> {
        let cell = self.get_ref(index)?;
        T::from_cell(cell).ok_or_else(|| {
            let kind = match cell {
                Cell::Null => "null",
                Cell::Int(_) => "an integer",
                Cell::Real(_) => "a real",
                Cell::Text(_) => "text",
            };
            Error::Shape(format!("a column is {kind}, not {}", std::any::type_name::<T>()))
        })
    }

    pub fn get_ref<I: RowIndex>(&self, index: I) -> Result<&Cell> {
        index
            .of(self)
            .and_then(|at| self.cells.get(at))
            .ok_or_else(|| Error::Shape("no such column".into()))
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }
}

fn sqlite_row(row: &sqlx::sqlite::SqliteRow, names: &Arc<[String]>) -> Result<Row> {
    let mut cells = Vec::with_capacity(names.len());
    for at in 0..names.len() {
        let raw = row.try_get_raw(at)?;
        cells.push(if raw.is_null() {
            Cell::Null
        } else {
            match raw.type_info().name() {
                "INTEGER" | "BOOLEAN" => Cell::Int(row.try_get_unchecked(at)?),
                "REAL" | "NUMERIC" => Cell::Real(row.try_get_unchecked(at)?),
                // As bytes: a file written by hand may hold text that is not UTF-8.
                _ => Cell::Text(String::from_utf8_lossy(&row.try_get_unchecked::<Vec<u8>, _>(at)?).into_owned()),
            }
        });
    }
    Ok(Row {
        names: Arc::clone(names),
        cells,
    })
}

fn pg_row(row: &sqlx::postgres::PgRow, names: &Arc<[String]>) -> Result<Row> {
    let mut cells = Vec::with_capacity(names.len());
    for at in 0..names.len() {
        let raw = row.try_get_raw(at)?;
        let kind = raw.type_info().name().to_string();
        cells.push(if raw.is_null() {
            Cell::Null
        } else {
            match kind.as_str() {
                "INT8" => Cell::Int(row.try_get(at)?),
                "INT4" => Cell::Int(row.try_get::<i32, _>(at)?.into()),
                "INT2" => Cell::Int(row.try_get::<i16, _>(at)?.into()),
                "BOOL" => Cell::Int(row.try_get::<bool, _>(at)?.into()),
                "FLOAT8" => Cell::Real(row.try_get(at)?),
                "FLOAT4" => Cell::Real(row.try_get::<f32, _>(at)?.into()),
                "TEXT" | "VARCHAR" | "NAME" | "CHAR" | "UNKNOWN" => Cell::Text(row.try_get_unchecked(at)?),
                "VOID" => Cell::Null,
                kind => return Err(Error::Shape(format!("a column of type {kind}"))),
            }
        });
    }
    Ok(Row {
        names: Arc::clone(names),
        cells,
    })
}

fn sqlite_arguments(vals: Vec<Val>) -> Result<SqliteArguments> {
    let mut arguments = SqliteArguments::default();
    for val in vals {
        match val {
            Val::Int(value) => arguments.add(value),
            Val::Text(value) => arguments.add(value),
            Val::Bool(value) => arguments.add(i64::from(value)),
            Val::Real(value) => arguments.add(value),
        }
        .map_err(sqlx::Error::Encode)?;
    }
    Ok(arguments)
}

fn pg_arguments(vals: Vec<Val>) -> Result<PgArguments> {
    let mut arguments = PgArguments::default();
    for val in vals {
        match val {
            Val::Int(value) => arguments.add(value),
            // PostgreSQL's text holds no NUL character (SQLite's does): it is left out rather than refused.
            Val::Text(Some(value)) if value.contains('\0') => arguments.add(Some(value.replace('\0', ""))),
            Val::Text(value) => arguments.add(value),
            // The schema keeps yes and no as 1 and 0, as SQLite does.
            Val::Bool(value) => arguments.add(i64::from(value)),
            Val::Real(value) => arguments.add(value),
        }
        .map_err(sqlx::Error::Encode)?;
    }
    Ok(arguments)
}

/// The query with PostgreSQL's placeholders. As in SQLite, a bare `?` is the number after the biggest so far.
fn numbered(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len() + 16);
    let mut chars = sql.chars().peekable();
    let (mut biggest, mut quote) = (0usize, None);
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some(open), _) => {
                if ch == open {
                    quote = None;
                }
                out.push(ch);
            }
            (None, '\'' | '"') => {
                quote = Some(ch);
                out.push(ch);
            }
            (None, '?') => {
                let mut digits = String::new();
                while let Some(digit) = chars.peek().filter(|next| next.is_ascii_digit()) {
                    digits.push(*digit);
                    chars.next();
                }
                let number = digits.parse().unwrap_or(biggest + 1);
                biggest = biggest.max(number);
                out.push('$');
                out.push_str(&number.to_string());
            }
            _ => out.push(ch),
        }
    }
    out
}

/// `numbered`, each query once: the program has a fixed set of them.
fn postgres_sql(sql: &str) -> Arc<str> {
    static KNOWN: RwLock<Option<HashMap<String, Arc<str>>>> = RwLock::new(None);
    if let Ok(known) = KNOWN.read()
        && let Some(found) = known.as_ref().and_then(|known| known.get(sql))
    {
        return Arc::clone(found);
    }
    let made: Arc<str> = numbered(sql).into();
    if let Ok(mut known) = KNOWN.write() {
        let known = known.get_or_insert_default();
        if known.len() < 2000 {
            known.insert(sql.to_string(), Arc::clone(&made));
        }
    }
    made
}

// The pool

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Sqlite => "sqlite",
            Backend::Postgres => "postgres",
        }
    }
}

/// How the hub uses PostgreSQL.
#[derive(Clone)]
pub struct PgSettings {
    pub url: String,
    pub pool_min: u32,
    pub pool_max: u32,
    /// How long a request waits for a free connection.
    pub acquire: Duration,
    /// How long one statement may take.
    pub statement: Duration,
}

/// Without the address: it holds the password.
impl std::fmt::Debug for PgSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgSettings")
            .field("pool_min", &self.pool_min)
            .field("pool_max", &self.pool_max)
            .field("acquire", &self.acquire)
            .field("statement", &self.statement)
            .finish_non_exhaustive()
    }
}

impl PgSettings {
    pub fn new(url: &str) -> PgSettings {
        PgSettings {
            url: url.to_string(),
            pool_min: 2,
            pool_max: 20,
            acquire: Duration::from_secs(5),
            statement: Duration::from_secs(15),
        }
    }

    /// The connection's options. Over a network the line is TLS with the server's certificate checked; a server on this
    /// machine, or one the operator says is on a private network (`sslmode=disable` in the address), may go without.
    pub fn options(&self) -> Result<PgConnectOptions> {
        if !self.url.starts_with("postgres://") && !self.url.starts_with("postgresql://") {
            return Err(Error::Shape("not a postgres:// address".into()));
        }
        let options = PgConnectOptions::from_str(&self.url)?;
        let explicit = self.url.contains("sslmode=") || self.url.contains("ssl-mode=");
        let host = options.get_host();
        let local = options.get_socket().is_some()
            || host.starts_with('/')
            || matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]");
        let options = if explicit || local {
            options
        } else {
            options.ssl_mode(PgSslMode::VerifyFull)
        };
        Ok(options.application_name("ondaero-hub").options([
            ("statement_timeout", self.statement.as_millis().to_string()),
            ("lock_timeout", "5000".to_string()),
            ("idle_in_transaction_session_timeout", "30000".to_string()),
        ]))
    }
}

#[derive(Clone)]
enum Pool {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

#[derive(Clone)]
pub struct Database {
    pool: Pool,
    /// A cloud hub's: its devices may be browsers (kind `web`).
    pub(crate) cloud: bool,
    /// PostgreSQL's: a place for each connection of the pool, and how long to wait for one. The pool's own limit
    /// counts the wait and the connecting together. After an outage everyone who got a place had waited for nearly all
    /// of it, broke off connecting, and left the place to the next one just as late: the hub stayed down long after
    /// the database was back. With a place taken first, connecting always has its whole time.
    places: Option<(Arc<Semaphore>, Duration)>,
}

impl Database {
    pub async fn sqlite(path: &Path, cloud: bool) -> Result<Database> {
        let options = if path == Path::new(":memory:") {
            SqliteConnectOptions::from_str("sqlite::memory:")?
        } else {
            SqliteConnectOptions::new().filename(path).create_if_missing(true)
        }
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .acquire_timeout(Duration::from_secs(30))
            .test_before_acquire(false)
            .connect_with(options)
            .await?;
        Ok(Database {
            pool: Pool::Sqlite(pool),
            cloud,
            places: None,
        })
    }

    pub async fn postgres(settings: &PgSettings, cloud: bool) -> Result<Database> {
        let pool = PgPoolOptions::new()
            .min_connections(settings.pool_min)
            .max_connections(settings.pool_max.max(1))
            .acquire_timeout(settings.acquire)
            .idle_timeout(Duration::from_secs(600))
            .max_lifetime(Duration::from_secs(1800))
            // One that was just used is still there; one that lay idle is asked first, so that a database started
            // again is not met by old connections.
            .test_before_acquire(false)
            .before_acquire(|conn, meta| {
                Box::pin(async move {
                    if meta.idle_for > Duration::from_secs(5) {
                        sqlx::Connection::ping(conn).await?;
                    }
                    Ok(true)
                })
            })
            .connect_with(settings.options()?)
            .await?;
        Ok(Database {
            pool: Pool::Postgres(pool),
            cloud,
            places: Some((
                Arc::new(Semaphore::new(settings.pool_max.max(1) as usize)),
                settings.acquire,
            )),
        })
    }

    pub fn backend(&self) -> Backend {
        match self.pool {
            Pool::Sqlite(_) => Backend::Sqlite,
            Pool::Postgres(_) => Backend::Postgres,
        }
    }

    /// A connection of the pool's, waiting for one if all are taken.
    pub async fn acquire(&self) -> Result<Db> {
        let from = Instant::now();
        let place = match &self.places {
            Some((places, most)) => match tokio::time::timeout(*most, Arc::clone(places).acquire_owned()).await {
                Ok(place) => Ok(place.ok()),
                Err(_) => Err(sqlx::Error::PoolTimedOut),
            },
            None => Ok(None),
        };
        let conn = match (&self.pool, &place) {
            (_, Err(_)) => Err(sqlx::Error::PoolTimedOut),
            (Pool::Sqlite(pool), _) => pool.acquire().await.map(Conn::Sqlite),
            (Pool::Postgres(pool), _) => pool.acquire().await.map(Conn::Postgres),
        };
        metrics().pool_wait.observe(from.elapsed());
        let conn = conn.map_err(|error| {
            let error = Error::from(error);
            metrics().db_error(error.kind());
            error
        })?;
        Ok(Db {
            conn: Some(conn),
            cloud: self.cloud,
            idea_boards: None,
            depth: 0,
            undo: None,
            _place: place.ok().flatten(),
        })
    }

    /// `(open, idle, the most)`.
    pub fn connections(&self) -> (u32, usize, u32) {
        match &self.pool {
            Pool::Sqlite(pool) => (pool.size(), pool.num_idle(), 1),
            Pool::Postgres(pool) => (pool.size(), pool.num_idle(), pool.options().get_max_connections()),
        }
    }

    pub async fn close(&self) {
        match &self.pool {
            Pool::Sqlite(pool) => pool.close().await,
            Pool::Postgres(pool) => pool.close().await,
        }
    }
}

// A connection

enum Conn {
    Sqlite(PoolConnection<Sqlite>),
    Postgres(PoolConnection<Postgres>),
}

pub struct Db {
    conn: Option<Conn>,
    pub(crate) cloud: bool,
    pub(crate) idea_boards: Option<crate::tasks::IdeaBoards>,
    /// Open transactions: the first and the savepoints in it.
    depth: u32,
    /// The outermost transaction that was dropped without a commit: rolled back before anything else is done.
    undo: Option<u32>,
    /// Given back after the connection (fields are dropped in order).
    _place: Option<OwnedSemaphorePermit>,
}

impl Db {
    pub fn postgres(&self) -> bool {
        matches!(self.conn, Some(Conn::Postgres(_)))
    }

    /// After a `SELECT` of a row about to be changed on what it says: nobody else changes it before this transaction
    /// ends. SQLite needs nothing: its transactions here take the whole file to write (`BEGIN IMMEDIATE`).
    pub fn for_update(&self) -> &'static str {
        if self.postgres() { " FOR UPDATE" } else { "" }
    }

    /// As `for_update`, for a row that must only stay as it is.
    pub fn for_share(&self) -> &'static str {
        if self.postgres() { " FOR SHARE" } else { "" }
    }

    /// One at a time across every connection (and every hub on this database) until the transaction ends: for what no
    /// single row stands for.
    pub async fn exclusive(&mut self, key: &str) -> Result<()> {
        if self.postgres() {
            self.query_row(
                "SELECT pg_advisory_xact_lock(hashtextextended(?, 0))",
                [key],
                |_| Ok(()),
            )
            .await?;
        }
        Ok(())
    }

    fn conn(&mut self) -> Result<&mut Conn> {
        self.conn
            .as_mut()
            .ok_or_else(|| Error::Shape("the connection is gone".into()))
    }

    async fn plain(&mut self, sql: &str) -> Result<()> {
        let sql = AssertSqlSafe(sql.to_string());
        match self.conn()? {
            Conn::Sqlite(conn) => sqlx::raw_sql(sql).execute(&mut **conn).await.map(|_| ())?,
            Conn::Postgres(conn) => sqlx::raw_sql(sql).execute(&mut **conn).await.map(|_| ())?,
        }
        Ok(())
    }

    /// Rolls back what was dropped without a commit.
    async fn settle(&mut self) -> Result<()> {
        let Some(level) = self.undo else { return Ok(()) };
        if level == 1 {
            self.plain("ROLLBACK").await?;
        } else {
            self.plain(&format!("ROLLBACK TO SAVEPOINT s{level}; RELEASE SAVEPOINT s{level}"))
                .await?;
        }
        self.undo = None;
        Ok(())
    }

    pub async fn begin(&mut self) -> Result<Tx<'_>> {
        self.settle().await?;
        let level = self.depth + 1;
        // Counted before it is sent: cut off in between, it is rolled back.
        self.depth = level;
        let tx = Tx {
            db: self,
            level,
            done: false,
        };
        let sql = match (level, tx.db.postgres()) {
            (1, true) => "BEGIN".to_string(),
            (1, false) => "BEGIN IMMEDIATE".to_string(),
            _ => format!("SAVEPOINT s{level}"),
        };
        tx.db.plain(&sql).await?;
        Ok(tx)
    }

    /// Several statements with no arguments and no answer, as a migration has them.
    pub async fn execute_batch(&mut self, sql: &str) -> Result<()> {
        self.settle().await?;
        self.plain(sql).await
    }

    /// How many rows it changed.
    pub async fn execute(&mut self, sql: &str, params: impl Params) -> Result<usize> {
        let vals = params.vals();
        self.settle().await?;
        let from = Instant::now();
        let changed = match self.conn()? {
            Conn::Sqlite(conn) => {
                let arguments = sqlite_arguments(vals)?;
                sqlx::query_with(AssertSqlSafe(sql.to_string()), arguments)
                    .execute(&mut **conn)
                    .await
                    .map(|done| done.rows_affected())
            }
            Conn::Postgres(conn) => {
                let arguments = pg_arguments(vals)?;
                sqlx::query_with(AssertSqlSafe(postgres_sql(sql)), arguments)
                    .execute(&mut **conn)
                    .await
                    .map(|done| done.rows_affected())
            }
        };
        measured(sql, from, changed.map(|changed| changed as usize).map_err(Error::from))
    }

    async fn rows(&mut self, sql: &str, vals: Vec<Val>, most: usize) -> Result<Vec<Row>> {
        self.settle().await?;
        let from = Instant::now();
        let read = match self.conn()? {
            Conn::Sqlite(conn) => sqlite_rows(conn, sql, vals, most).await,
            Conn::Postgres(conn) => pg_rows(conn, sql, vals, most).await,
        };
        measured(sql, from, read)
    }

    /// The first row, as `read` makes it; `Error::NoRows` if there is none.
    pub async fn query_row<T>(
        &mut self,
        sql: &str,
        params: impl Params,
        read: impl FnOnce(&Row) -> Result<T>,
    ) -> Result<T> {
        let rows = self.rows(sql, params.vals(), 1).await?;
        read(rows.first().ok_or(Error::NoRows)?)
    }

    /// Every row, as `read` makes it.
    pub async fn query_map<T>(
        &mut self,
        sql: &str,
        params: impl Params,
        read: impl FnMut(&Row) -> Result<T>,
    ) -> Result<Vec<T>> {
        let rows = self.rows(sql, params.vals(), usize::MAX).await?;
        rows.iter().map(read).collect()
    }
}

fn names_of<C: Column>(columns: &[C]) -> Arc<[String]> {
    columns.iter().map(|column| column.name().to_string()).collect()
}

async fn sqlite_rows(conn: &mut PoolConnection<Sqlite>, sql: &str, vals: Vec<Val>, most: usize) -> Result<Vec<Row>> {
    let arguments = sqlite_arguments(vals)?;
    let mut rows = sqlx::query_with(AssertSqlSafe(sql.to_string()), arguments).fetch(&mut **conn);
    let (mut found, mut names) = (Vec::new(), None);
    while found.len() < most
        && let Some(row) = rows.try_next().await?
    {
        found.push(sqlite_row(&row, names.get_or_insert_with(|| names_of(row.columns())))?);
    }
    Ok(found)
}

async fn pg_rows(conn: &mut PoolConnection<Postgres>, sql: &str, vals: Vec<Val>, most: usize) -> Result<Vec<Row>> {
    let arguments = pg_arguments(vals)?;
    let mut rows = sqlx::query_with(AssertSqlSafe(postgres_sql(sql)), arguments).fetch(&mut **conn);
    let (mut found, mut names) = (Vec::new(), None);
    while found.len() < most
        && let Some(row) = rows.try_next().await?
    {
        found.push(pg_row(&row, names.get_or_insert_with(|| names_of(row.columns())))?);
    }
    Ok(found)
}

fn measured<T>(sql: &str, from: Instant, result: Result<T>) -> Result<T> {
    let took = from.elapsed();
    metrics().queries.observe(took);
    if took > Duration::from_millis(500) {
        // The query without its arguments.
        let words: Vec<_> = sql.split_whitespace().collect();
        let shown: String = words.join(" ").chars().take(160).collect();
        tracing::warn!("a slow query ({} ms): {shown}", took.as_millis());
    }
    if let Err(error) = &result
        && !matches!(error, Error::NoRows)
    {
        metrics().db_error(error.kind());
    }
    result
}

impl Drop for Db {
    fn drop(&mut self) {
        if self.undo.is_none() && self.depth == 0 {
            return;
        }
        // Back to the pool only once it is clean; a connection that cannot be cleaned is closed.
        let Some(conn) = self.conn.take() else { return };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            match conn {
                // It fails when the transaction had not begun yet: clean already.
                Conn::Sqlite(mut conn) => {
                    let _ = sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await;
                }
                Conn::Postgres(mut conn) => {
                    if sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.is_err() {
                        let _ = conn.detach().close().await;
                    }
                }
            }
        });
    }
}

/// An open transaction, used as the connection it is on. Dropped without `commit` it is undone.
pub struct Tx<'a> {
    db: &'a mut Db,
    level: u32,
    done: bool,
}

impl Tx<'_> {
    pub async fn commit(mut self) -> Result<()> {
        self.db.settle().await?;
        if self.level == 1 {
            self.db.plain("COMMIT").await?;
        } else {
            self.db.plain(&format!("RELEASE SAVEPOINT s{}", self.level)).await?;
        }
        self.done = true;
        self.db.depth = self.level - 1;
        Ok(())
    }
}

impl Deref for Tx<'_> {
    type Target = Db;
    fn deref(&self) -> &Db {
        self.db
    }
}

impl DerefMut for Tx<'_> {
    fn deref_mut(&mut self) -> &mut Db {
        self.db
    }
}

impl Drop for Tx<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.db.depth = self.level - 1;
            self.db.undo = Some(self.db.undo.map_or(self.level, |level| level.min(self.level)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_numbered_as_sqlite_numbers_them() {
        for (sqlite, postgres) in [
            ("a = ? AND b = ?", "a = $1 AND b = $2"),
            ("a = ?1 OR b = ?1 OR c = ?", "a = $1 OR b = $1 OR c = $2"),
            (
                "x = ? AND y = ? AND (?3 IS NULL OR z = ?3)",
                "x = $1 AND y = $2 AND ($3 IS NULL OR z = $3)",
            ),
            (
                "a = '?' AND b = ? AND c = 'it''s ?'",
                "a = '?' AND b = $1 AND c = 'it''s ?'",
            ),
            ("a LIKE 'ü?' AND b = ?12", "a LIKE 'ü?' AND b = $12"),
        ] {
            assert_eq!(numbered(sqlite), postgres);
        }
    }

    #[test]
    fn the_settings_shown_hold_no_address() {
        let settings = PgSettings::new("postgresql://hub:secret@db.example.test/hub");
        assert!(!format!("{settings:?}").contains("secret"));
    }

    #[test]
    fn a_remote_server_is_reached_over_checked_tls() {
        let mode = |url: &str| format!("{:?}", PgSettings::new(url).options().unwrap().get_ssl_mode());
        assert_eq!(mode("postgresql://hub@db.example.test/hub"), "VerifyFull");
        assert_eq!(mode("postgresql://hub@db.example.test/hub?sslmode=disable"), "Disable");
        assert_ne!(mode("postgresql://hub@127.0.0.1/hub"), "VerifyFull");
    }

    async fn empty() -> Database {
        let database = Database::sqlite(Path::new(":memory:"), false).await.unwrap();
        let mut db = database.acquire().await.unwrap();
        db.execute_batch("CREATE TABLE t (a INTEGER)").await.unwrap();
        database
    }

    async fn count(db: &mut Db) -> i64 {
        db.query_row("SELECT COUNT(*) FROM t", (), |row| row.get(0))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_dropped_transaction_is_undone_and_an_outer_one_goes_on() {
        let database = empty().await;
        let mut db = database.acquire().await.unwrap();
        {
            let mut tx = db.begin().await.unwrap();
            tx.execute("INSERT INTO t VALUES (?)", [1i64]).await.unwrap();
        }
        assert_eq!(count(&mut db).await, 0);
        let mut outer = db.begin().await.unwrap();
        outer.execute("INSERT INTO t VALUES (?)", [1i64]).await.unwrap();
        {
            let mut inner = outer.begin().await.unwrap();
            inner.execute("INSERT INTO t VALUES (?)", [2i64]).await.unwrap();
        }
        let mut kept = outer.begin().await.unwrap();
        kept.execute("INSERT INTO t VALUES (?)", [3i64]).await.unwrap();
        kept.commit().await.unwrap();
        outer.commit().await.unwrap();
        assert_eq!(count(&mut db).await, 2);
    }

    #[tokio::test]
    async fn a_connection_given_back_in_a_transaction_comes_back_clean() {
        let database = empty().await;
        {
            let mut db = database.acquire().await.unwrap();
            let mut tx = db.begin().await.unwrap();
            tx.execute("INSERT INTO t VALUES (?)", [1i64]).await.unwrap();
        }
        let mut db = database.acquire().await.unwrap();
        assert_eq!(count(&mut db).await, 0);
        let mut tx = db.begin().await.unwrap();
        tx.execute("INSERT INTO t VALUES (?)", [1i64]).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(count(&mut db).await, 1);
    }
}
