//! # rpt-db-mssql — a live Microsoft SQL Server [`RowSource`]
//!
//! The native live-data path over TDS ([`tiberius`]): given a report's decoded database schema and a
//! connection URL (`mssql://` / `sqlserver://`), it generates SQL via [`rpt_query`] with
//! [`Dialect::Mssql`], executes it, and returns a [`RowSource`] the [`rpt_data`] pipeline consumes
//! like the Postgres and SQLite drivers. The translatable subset of record-selection formulas is
//! pushed into `WHERE` (same rules as Postgres); the rest is applied per row in the pipeline.
//!
//! SQL generation is pure ([`rpt_query`]); this crate only parses the URL, connects (TLS via the
//! `native-tls` feature on [`tiberius`]), runs the string, and re-types cells. Text columns use
//! `CAST(... AS nvarchar(max))` from [`rpt_query`]. Binary columns are fetched through the query's
//! [`rpt_query::BinarySplit`] (each distinct value once), falling back to selecting them raw.

use rpt_data::{Cell, Column, RowData, RowSource};
use rpt_model::{Database, FieldValueType, Report};
use rpt_query::{
    build_query_for_report, build_query_full, BinarySplit, Dialect, QueryColumn, SqlQuery, Value,
};
use std::collections::HashMap;
use tokio::net::TcpStream;
use tokio_util::compat::TokioAsyncReadCompatExt;
use tiberius::{AuthMethod, Client, Config, EncryptionLevel};
use percent_encoding::percent_decode_str;
use url::Url;

mod browser;

/// A failure on the SQL Server path — the shared [`rpt_data::DbError`] with the driver's error type.
pub type DbError = rpt_data::DbError<MssqlError>;

/// Wraps [`tiberius::error::Error`] so this crate implements `Display`/`Error` for workspace lints.
#[derive(Debug)]
pub struct MssqlError(tiberius::error::Error);

impl std::fmt::Display for MssqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for MssqlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl MssqlError {
    /// Whether the failure is a passing one — no connection, a broken one, or the server asking for
    /// the statement to be run again — so that the same request may well succeed later. A rejected
    /// login, invalid SQL, a missing table and the like are not.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        is_connection_failure(&self.0)
            || self
                .0
                .code()
                .is_some_and(|c| TRANSIENT_SERVER_ERRORS.contains(&c))
    }
}

/// SQL Server error numbers that report a passing condition.
const TRANSIENT_SERVER_ERRORS: &[u32] = &[
    596,  // session killed
    1205, // deadlock victim
    1222, // lock request timeout
    3960, // snapshot isolation update conflict
    6005, // shutdown in progress
    // Azure SQL: service busy, reconfiguring or out of resources for now.
    10928, 10929, 40197, 40501, 40613, 49918, 49919, 49920,
];

/// Whether the connection itself failed (refused, reset, timed out, closed).
fn is_connection_failure(e: &tiberius::error::Error) -> bool {
    matches!(e, tiberius::error::Error::Io { .. })
}

/// Run `attempt`, and once more if it lost a connection that was already open before it (`reused`):
/// the server or the network may have dropped it while idle.
fn retry_stale<T>(
    reused: bool,
    mut attempt: impl FnMut() -> Result<T, MssqlError>,
) -> Result<T, MssqlError> {
    match attempt() {
        Err(e) if reused && is_connection_failure(&e.0) => attempt(),
        result => result,
    }
}

impl From<tiberius::error::Error> for MssqlError {
    fn from(e: tiberius::error::Error) -> Self {
        MssqlError(e)
    }
}

/// Rows materialized from a SQL Server query ([`RowSource`] wrapper over [`RowData`]).
#[derive(Debug, Clone)]
pub struct MssqlSource {
    data: RowData,
    binary_fallback: Option<String>,
}

impl MssqlSource {
    /// Why the query's [`rpt_query::BinarySplit`] was abandoned for the original query, if it was.
    pub fn binary_fallback(&self) -> Option<&str> {
        self.binary_fallback.as_deref()
    }
}

impl RowSource for MssqlSource {
    fn columns(&self) -> &[Column] {
        self.data.columns()
    }
    fn rows(&self) -> Vec<rpt_data::Row> {
        self.data.rows()
    }
}

/// Parsed `mssql://` / `sqlserver://` URL for [`tiberius`].
struct ParsedUrl {
    host: String,
    port: u16,
    database: String,
    user: String,
    password: String,
    trust_server_certificate: bool,
    /// `encrypt=false|off` → login-only TLS, `encrypt=disabled|notsupported` → no TLS (old servers).
    encryption: Option<EncryptionLevel>,
}

fn parse_mssql_url(raw: &str) -> Result<ParsedUrl, tiberius::error::Error> {
    let invalid = |msg: String| tiberius::error::Error::Conversion(msg.into());
    let u = Url::parse(raw).map_err(|e| invalid(format!("invalid URL: {e}")))?;
    let scheme = u.scheme();
    if !matches!(scheme, "mssql" | "sqlserver") {
        return Err(invalid(format!(
            "expected mssql:// or sqlserver:// URL, got scheme {scheme:?}"
        )));
    }
    let host = u
        .host_str()
        .ok_or_else(|| invalid("URL missing host".to_string()))?
        .to_string();
    let explicit_port = u.port();
    let database = u.path().trim_start_matches('/').to_string();
    if database.is_empty() {
        return Err(invalid(
            "URL path must name the database (e.g. mssql://user:pass@host/dbname)".into(),
        ));
    }
    let user = u.username();
    if user.is_empty() {
        return Err(invalid("URL must include a username (before @)".into()));
    }
    let user = percent_decode_str(user).decode_utf8_lossy().into_owned();
    let password = u
        .password()
        .map(|p| percent_decode_str(p).decode_utf8_lossy().into_owned())
        .unwrap_or_default();
    let mut trust_server_certificate = false;
    let mut instance: Option<String> = None;
    let mut encryption: Option<EncryptionLevel> = None;
    for (k, v) in u.query_pairs() {
        if k.eq_ignore_ascii_case("trustservercertificate")
            || k.eq_ignore_ascii_case("trust_server_certificate")
        {
            trust_server_certificate = matches!(v.as_ref(), "true" | "True" | "1" | "yes" | "on");
        } else if k.eq_ignore_ascii_case("encrypt") {
            encryption = match v.to_ascii_lowercase().as_str() {
                "false" | "no" | "0" | "off" => Some(EncryptionLevel::Off),
                "disabled" | "notsupported" | "none" => Some(EncryptionLevel::NotSupported),
                "true" | "yes" | "1" | "on" | "required" => Some(EncryptionLevel::Required),
                _ => None,
            };
        } else if k.eq_ignore_ascii_case("instance") {
            instance = Some(v.into_owned());
        }
    }
    if explicit_port.is_some()
        && instance
            .as_deref()
            .is_some_and(|i| !i.trim().is_empty())
    {
        return Err(invalid(
            "mssql URL: do not combine an explicit host port with ?instance= — remove the port \
             and let SQL Browser resolve it, or remove ?instance= and set the instance's TCP port"
                .into(),
        ));
    }
    let port = match (explicit_port, instance.as_deref()) {
        (Some(p), _) => p,
        (None, Some(inst)) => browser::resolve_tcp_port(&host, inst)?,
        (None, None) => 1433,
    };
    Ok(ParsedUrl {
        host,
        port,
        database,
        user,
        password,
        trust_server_certificate,
        encryption,
    })
}

impl std::fmt::Debug for ParsedUrl {
    /// Leaves the password out.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedUrl")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .finish_non_exhaustive()
    }
}

/// Map common boolean text to ODBC-style `1`/`0` for declared boolean columns.
fn bool_text_for_cell(s: &str) -> String {
    match s.trim() {
        "true" | "True" | "TRUE" => "1".to_string(),
        "false" | "False" | "FALSE" => "0".to_string(),
        other => other.to_string(),
    }
}

fn make_config(parsed: &ParsedUrl) -> Config {
    let mut c = Config::new();
    c.host(&parsed.host);
    c.port(parsed.port);
    c.database(&parsed.database);
    c.authentication(AuthMethod::sql_server(&parsed.user, &parsed.password));
    if parsed.trust_server_certificate {
        c.trust_cert();
    }
    if let Some(level) = parsed.encryption {
        c.encryption(level);
    }
    c
}

type Session = Client<tokio_util::compat::Compat<TcpStream>>;

async fn connect_client(config: &Config) -> Result<Session, MssqlError> {
    let addr = config.get_addr();
    let tcp = TcpStream::connect(addr)
        .await
        .map_err(|e| tiberius::error::Error::Io {
            kind: e.kind(),
            message: format!("TCP connect: {e}"),
        })?;
    tcp.set_nodelay(true).ok();
    Client::connect(config.clone(), tcp.compat())
        .await
        .map_err(MssqlError::from)
}

/// Decode one result row. `binary` and `bool_mask` are positional over the selected columns.
fn decode_row(
    row: &tiberius::Row,
    binary: &[bool],
    bool_mask: &[bool],
) -> Result<Vec<Option<Cell>>, MssqlError> {
    let n = binary.len();
    let mut cells = Vec::with_capacity(n);
    for i in 0..n {
        let is_bin = binary.get(i).copied().unwrap_or(false);
        let is_bool = bool_mask.get(i).copied().unwrap_or(false);
        let cell = if is_bin {
            row.try_get::<&[u8], usize>(i)?
                .map(|b| Cell::Bytes(b.to_vec()))
        } else if is_bool {
            if let Ok(Some(b)) = row.try_get::<bool, usize>(i) {
                Some(Cell::Text(if b { "1".into() } else { "0".into() }))
            } else if let Ok(Some(v)) = row.try_get::<u8, usize>(i) {
                Some(Cell::Text(if v != 0 { "1".into() } else { "0".into() }))
            } else if let Ok(Some(s)) = row.try_get::<&str, usize>(i) {
                Some(Cell::Text(bool_text_for_cell(s)))
            } else {
                None
            }
        } else if let Ok(Some(s)) = row.try_get::<&str, usize>(i) {
            Some(Cell::Text(s.to_string()))
        } else if let Ok(Some(n)) = row.try_get::<i64, usize>(i) {
            Some(Cell::Text(n.to_string()))
        } else if let Ok(Some(n)) = row.try_get::<i32, usize>(i) {
            Some(Cell::Text(n.to_string()))
        } else if let Ok(Some(n)) = row.try_get::<f64, usize>(i) {
            Some(Cell::Text(n.to_string()))
        } else {
            None
        };
        cells.push(cell);
    }
    Ok(cells)
}

/// One row of a [`BinarySplit`] lookup: `(hash, bytes)`.
type BlobPair = (Option<Vec<u8>>, Option<Vec<u8>>);

/// Index one binary column's `(hash, bytes)` pairs. `None` if a value came back without a hash, as
/// it would then be indistinguishable from `NULL` in the main result.
fn blob_map(pairs: impl IntoIterator<Item = BlobPair>) -> Option<HashMap<Vec<u8>, Vec<u8>>> {
    let mut map = HashMap::new();
    for pair in pairs {
        match pair {
            (Some(hash), Some(bytes)) => {
                map.insert(hash, bytes);
            }
            (None, None) => {}
            _ => return None,
        }
    }
    Some(map)
}

/// Replace the hash at each of `positions` with its bytes from the matching entry of `blobs`. A
/// `NULL` stays `NULL`. `None` if any hash is unknown (the data changed between the statements).
fn restore_blobs(
    mut rows: Vec<Vec<Option<Cell>>>,
    positions: &[usize],
    blobs: &[HashMap<Vec<u8>, Vec<u8>>],
) -> Option<Vec<Vec<Option<Cell>>>> {
    for row in &mut rows {
        for (&position, map) in positions.iter().zip(blobs) {
            let slot = row.get_mut(position)?;
            if let Some(Cell::Bytes(hash)) = slot {
                *hash = map.get(hash.as_slice())?.clone();
            }
        }
    }
    Some(rows)
}

/// An open SQL Server handle: [`ping`](Self::ping) then [`run`](Self::run).
///
/// One TCP + TDS session is opened on first use and reused. A failed operation discards it, so the
/// next one reconnects; if a reused session turns out to have lost its connection, the operation
/// (only ever a read) is repeated once on a new one.
pub struct MssqlConn {
    session: Option<Session>,
    rt: tokio::runtime::Runtime,
    config: Config,
}

impl std::fmt::Debug for MssqlConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MssqlConn").finish_non_exhaustive()
    }
}

impl MssqlConn {
    /// Validate `url` and prepare a handle. The connection opens on [`ping`](Self::ping) /
    /// [`run`](Self::run). Append `?trustservercertificate=true` to accept a self-signed certificate.
    ///
    /// # Errors
    ///
    /// [`DbError::Connect`] if the URL is invalid or the async runtime cannot start.
    pub fn connect(url: &str) -> Result<MssqlConn, DbError> {
        let parsed = parse_mssql_url(url).map_err(|e| DbError::connect(MssqlError(e)))?;
        let config = make_config(&parsed);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| {
                DbError::connect(MssqlError(tiberius::error::Error::Conversion(
                    e.to_string().into(),
                )))
            })?;
        Ok(MssqlConn {
            session: None,
            rt,
            config,
        })
    }

    /// Send `sql` over the session, opening one if needed, and return the rows of every result set
    /// (told apart by [`tiberius::Row::result_index`]).
    fn query(&mut self, sql: &str) -> Result<Vec<tiberius::Row>, MssqlError> {
        retry_stale(self.session.is_some(), || self.query_once(sql))
    }

    fn query_once(&mut self, sql: &str) -> Result<Vec<tiberius::Row>, MssqlError> {
        // Taken out, and put back only on success: a session that failed is never reused.
        let session = self.session.take();
        let config = &self.config;
        let (session, rows) = self.rt.block_on(async move {
            let mut session = match session {
                Some(s) => s,
                None => connect_client(config).await?,
            };
            let results = session.simple_query(sql).await?.into_results().await?;
            Ok::<_, MssqlError>((session, results.into_iter().flatten().collect()))
        })?;
        self.session = Some(session);
        Ok(rows)
    }

    /// `SELECT 1` probe.
    ///
    /// # Errors
    ///
    /// [`DbError::Query`] on failure.
    pub fn ping(&mut self) -> Result<(), DbError> {
        self.query("SELECT 1").map_err(DbError::query)?;
        Ok(())
    }

    /// First line of `SELECT @@VERSION` for logs, or `None` if unavailable.
    pub fn server_version(&mut self) -> Option<String> {
        let rows = self.query("SELECT @@VERSION").ok()?;
        let full = rows.first()?.try_get::<&str, usize>(0).ok().flatten()?;
        full.lines().next().map(str::trim).map(String::from)
    }

    /// Run a [`BinarySplit`] batch and rebuild the original rows. The error is only the reason to
    /// fall back to the original query, which is the one whose failure gets reported.
    fn run_split(
        &mut self,
        split: &BinarySplit,
        binary: &[bool],
        bool_mask: &[bool],
    ) -> Result<Vec<Vec<Option<Cell>>>, String> {
        let results = self.query(&split.sql).map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        let mut pairs: Vec<Vec<BlobPair>> = vec![Vec::new(); split.columns.len()];
        for row in &results {
            match row.result_index() {
                0 => rows.push(decode_row(row, binary, bool_mask).map_err(|e| e.to_string())?),
                k => {
                    let bytes = |i| {
                        row.try_get::<&[u8], usize>(i)
                            .map(|b| b.map(<[u8]>::to_vec))
                            .map_err(|e| e.to_string())
                    };
                    pairs
                        .get_mut(k - 1)
                        .ok_or("unexpected extra result set")?
                        .push((bytes(0)?, bytes(1)?));
                }
            }
        }
        let blobs = pairs
            .into_iter()
            .map(blob_map)
            .collect::<Option<Vec<_>>>()
            .ok_or("a binary value came back without its hash")?;
        restore_blobs(rows, &split.columns, &blobs)
            .ok_or_else(|| "a row's hash has no matching binary value".to_string())
    }

    /// Execute `query` and return rows. Boolean-declared columns read `bit` as `1`/`0` text.
    ///
    /// When the query has a [`BinarySplit`] it runs that instead, and the original SQL only if the
    /// split fails (see [`MssqlSource::binary_fallback`]).
    ///
    /// # Errors
    ///
    /// [`DbError::Query`] on failure.
    pub fn run(&mut self, query: &SqlQuery, database: &Database) -> Result<MssqlSource, DbError> {
        let columns: Vec<Column> = query.result_columns();
        let bool_mask = bit_column_mask(database, &query.columns);
        let binary: Vec<bool> = columns.iter().map(|c| c.value_type.is_binary()).collect();

        let mut binary_fallback = None;
        let split_rows = match &query.binary_split {
            Some(split) => self
                .run_split(split, &binary, &bool_mask)
                .map_err(|reason| binary_fallback = Some(reason))
                .ok(),
            None => None,
        };
        let all_rows = match split_rows {
            Some(rows) => rows,
            None => self
                .query(&query.sql)
                .and_then(|rows| {
                    rows.iter()
                        .filter(|row| row.result_index() == 0)
                        .map(|row| decode_row(row, &binary, &bool_mask))
                        .collect()
                })
                .map_err(|e| DbError::query(e).in_context(None, Some(&query.sql)))?,
        };

        let mut row_iter = all_rows.into_iter();
        let data = RowData::from_cells(columns, move || Ok(row_iter.next()))
            .map_err(DbError::query)?;
        Ok(MssqlSource {
            data,
            binary_fallback,
        })
    }
}

impl MssqlSource {
    /// Connect, build SQL, and fetch.
    pub fn fetch(
        url: &str,
        database: &Database,
        sql_exprs: &[(String, String)],
        selection: Option<&str>,
        params: &[(String, Value)],
        comment: Option<&str>,
    ) -> Result<MssqlSource, DbError> {
        let mut query = build_query_full(database, sql_exprs, selection, params, Dialect::Mssql)
            .map_err(|e| DbError::no_query(e.to_string()))?;
        if let Some(c) = comment {
            query = query.with_comment(c);
        }
        let mut conn = MssqlConn::connect(url)?;
        conn.ping()?;
        conn.run(&query, database)
    }

    /// Like [`fetch`](Self::fetch) with [`build_query_for_report`].
    pub fn fetch_for_report(
        url: &str,
        report: &Report,
        selection: Option<&str>,
        sql_exprs: &[(String, String)],
        params: &[(String, Value)],
    ) -> Result<MssqlSource, DbError> {
        let query = build_query_for_report(report, sql_exprs, selection, params, Dialect::Mssql)
            .map_err(|e| DbError::no_query(e.to_string()))?;
        let mut conn = MssqlConn::connect(url)?;
        conn.ping()?;
        conn.run(&query, &report.database)
    }
}

/// Remap `true`/`false` strings when the report declares a Boolean (Crystal often compares to `"1"`).
fn bit_column_mask(database: &Database, columns: &[QueryColumn]) -> Vec<bool> {
    use std::collections::HashMap;
    let alias_to_table: HashMap<&str, &str> = database
        .tables
        .iter()
        .map(|t| (t.alias.as_str(), t.name.as_str()))
        .collect();
    let _ = alias_to_table;
    columns
        .iter()
        .map(|c| c.expr.is_none() && c.value_type == FieldValueType::Boolean)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_standard_url() {
        let p = parse_mssql_url("mssql://sa:sec%20ret@db.local:1433/mydb").unwrap();
        assert_eq!(p.host, "db.local");
        assert_eq!(p.port, 1433);
        assert_eq!(p.database, "mydb");
        assert_eq!(p.user, "sa");
        assert_eq!(p.password, "sec ret");
        assert!(!p.trust_server_certificate);
    }

    #[test]
    fn parse_trust_cert_query_flag() {
        let p = parse_mssql_url("sqlserver://u:p@h/db?trustServerCertificate=true").unwrap();
        assert!(p.trust_server_certificate);
    }

    #[test]
    fn explicit_port_and_instance_query_is_rejected() {
        let err = parse_mssql_url("mssql://u:p@localhost:49268/db?instance=SQLEXPRESS")
            .unwrap_err()
            .to_string();
        assert!(err.contains("explicit host port"), "{err}");
    }

    #[test]
    fn empty_instance_in_query_is_rejected() {
        let err = parse_mssql_url("mssql://u:p@h/db?instance=")
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty"), "{err}");
    }

    fn hash(n: u8) -> Option<Cell> {
        Some(Cell::Bytes(vec![n; 32]))
    }

    fn blobs(entries: &[(u8, &[u8])]) -> HashMap<Vec<u8>, Vec<u8>> {
        blob_map(
            entries
                .iter()
                .map(|(n, b)| (Some(vec![*n; 32]), Some(b.to_vec()))),
        )
        .unwrap()
    }

    #[test]
    fn restore_blobs_puts_each_column_back_and_keeps_order_null_and_empty() {
        let text = |t: &str| Some(Cell::Text(t.into()));
        let rows = vec![
            vec![text("a"), hash(1), hash(1)],
            vec![text("b"), None, hash(2)],
            vec![text("c"), hash(2), None],
        ];
        let maps = [
            blobs(&[(1, b"sign"), (2, b"")]),
            blobs(&[(1, b"logo"), (2, b"seal")]),
        ];
        let bytes = |b: &[u8]| Some(Cell::Bytes(b.to_vec()));
        assert_eq!(
            restore_blobs(rows, &[1, 2], &maps).unwrap(),
            vec![
                vec![text("a"), bytes(b"sign"), bytes(b"logo")],
                vec![text("b"), None, bytes(b"seal")],
                vec![text("c"), bytes(b""), None],
            ]
        );
    }

    #[test]
    fn restore_blobs_rejects_an_unknown_hash() {
        let rows = vec![vec![hash(1)], vec![hash(9)]];
        assert!(restore_blobs(rows, &[0], &[blobs(&[(1, b"x")])]).is_none());
    }

    #[test]
    fn blob_map_skips_null_and_rejects_a_value_without_hash() {
        assert!(blob_map([(None, None)]).unwrap().is_empty());
        assert!(blob_map([(None, Some(Vec::new()))]).is_none());
    }

    fn io_error() -> MssqlError {
        MssqlError(std::io::Error::from(std::io::ErrorKind::ConnectionReset).into())
    }

    #[test]
    fn connection_failures_are_transient_and_the_rest_are_not() {
        use tiberius::error::Error;
        assert!(io_error().is_transient());
        for permanent in [
            Error::Conversion("bad value".into()),
            Error::Protocol("bad token".into()),
            Error::Tls("certificate rejected".into()),
        ] {
            assert!(!MssqlError(permanent).is_transient());
        }
        // A server error cannot be built outside the driver, so the list is checked directly:
        // deadlock victim is in; login failed, syntax error and invalid object name are out.
        assert!(TRANSIENT_SERVER_ERRORS.contains(&1205));
        for code in [18456, 102, 208, 207] {
            assert!(!TRANSIENT_SERVER_ERRORS.contains(&code));
        }
    }

    #[test]
    fn an_invalid_url_is_not_transient() {
        let DbError::Connect { source, .. } = MssqlConn::connect("mssql://h/db").unwrap_err()
        else {
            panic!("expected a connect error");
        };
        assert!(!source.is_transient());
    }

    #[test]
    fn only_a_reused_session_that_lost_its_connection_is_retried_and_only_once() {
        let attempts = |reused, fail: fn() -> MssqlError| {
            let mut n = 0;
            let result: Result<(), _> = retry_stale(reused, || {
                n += 1;
                Err(fail())
            });
            assert!(result.is_err());
            n
        };
        let sql_error = || MssqlError(tiberius::error::Error::Conversion("x".into()));
        assert_eq!(attempts(true, io_error), 2);
        assert_eq!(attempts(false, io_error), 1);
        assert_eq!(attempts(true, sql_error), 1);

        let mut n = 0;
        let recovered = retry_stale(true, || {
            n += 1;
            if n == 1 {
                Err(io_error())
            } else {
                Ok(n)
            }
        });
        assert_eq!(recovered.unwrap(), 2);
    }

    #[test]
    fn parsed_url_debug_hides_the_password() {
        let p = parse_mssql_url("mssql://sa:hunter2@h/db").unwrap();
        assert!(!format!("{p:?}").contains("hunter2"));
    }
}
