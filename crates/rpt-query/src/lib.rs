//! # rpt-query — SQL generation for the live-DB path
//!
//! The native engine builds a join graph from a report's decoded link metadata and emits joined
//! SQL to the query engine — a multi-table report needs every
//! referenced table joined into one query, not just the primary table. This crate is the
//! SQL-generation layer that produces that joined SQL: given a report's [`Database`] (tables +
//! links) it produces a single `SELECT … FROM … JOIN …` and the ordered [`QueryColumn`] list a
//! fetcher uses to key and re-type each returned column. It is pure (no I/O) and WASM-safe — the
//! structured SQL is rendered by [`sea_query`] (core only, no driver/binder features) so quoting,
//! text-casts, and joins are dialect-correct; the DB driver (native-only) consumes the string it
//! returns.
//!
//! Dialects: Postgres / SQLite / MySQL via sea-query's per-dialect builders; Microsoft SQL Server is
//! emitted by the hand-rolled [`build_sql_raw`] path (casts to `nvarchar(max)`, bracket identifiers)
//! because sea-query 0.32 does not ship an MSSQL backend. Record-selection push-down is implemented for
//! Postgres and MSSQL (same translatable subset; T-SQL identifier and literal spelling on MSSQL). Author-written
//! command tables (Crystal SQL Commands) are passed through **verbatim** and cannot be expressed as
//! a structured sea-query source, so a report containing one is rendered by the hand-rolled string
//! path instead; fully-structured reports use sea-query.
//!
//! Scope: `INNER`/`LEFT`/`RIGHT` joins over the link graph, multi-field link conditions, self-joins
//! (each table is aliased), command tables (`FROM (<sql>) AS alias`), and — via
//! [`build_query_full`] — pushing the translatable subset of the record-selection formula
//! into `WHERE`. A link's outer-ness and its comparison operator are stored separately, so any
//! combination renders (a left outer `>=` join is expressible); a full outer join has no
//! sea-query/keyword counterpart here and degrades to an inner join.

mod selection;
mod used_fields;

pub use selection::{push_down_selection_with_params, substitute_parameter_tokens, PushDown};
pub use used_fields::{prune_database, used_database_fields};

/// Re-exported so callers can name the parameter-value type used by [`build_query_full`] /
/// [`push_down_selection_with_params`] without depending on `rpt-formula` directly.
pub use rpt_formula::eval::Value;

pub mod autolink;

use rpt_model::{Database, FieldValueType, Report, Table, TableJoinKind, TableLinkOperator};
use sea_query::{
    Alias, Asterisk, BinOper, Condition, Expr, JoinType, MysqlQueryBuilder, PostgresQueryBuilder,
    Query, SimpleExpr, SqliteQueryBuilder,
};
use std::collections::HashSet;

/// One column of the generated query: how to key it back onto a [`Row`](rpt_data) (`alias.field`,
/// the name formulas use) and the report's declared type for re-typing the text-cast cell.
///
/// Most columns are a plain table field (`alias` + `field`). A **SQL Expression field**
/// (`ISQLExpressionField`) is instead a raw SQL fragment the server computes: it sets
/// `expr` to that fragment, leaves `alias` empty, and is keyed by its bare `field` name — the name a
/// `{%name}` reference resolves against (the render side looks it up via `row.get(name)`).
#[derive(Debug, Clone, PartialEq)]
pub struct QueryColumn {
    /// The table alias the column is selected from (empty for an expression column).
    pub alias: String,
    /// The field name, i.e. the last segment of the `{alias}.{field}` reference formulas use.
    pub field: String,
    /// The report's declared value type, used to re-type the text-cast cell fetched from the DB.
    pub value_type: FieldValueType,
    /// A raw SQL expression (a SQL Expression field's `text`) selected as `(<expr>) AS "<field>"`
    /// instead of a table column. `None` for a plain table field.
    pub expr: Option<String>,
}

impl QueryColumn {
    /// The key a [`Row`](rpt_data) is indexed by (how formulas reference the field). A plain field is
    /// `alias.field`; an expression column (empty `alias`) is keyed by its bare `field` name, which is
    /// how a `{%name}` SQL-expression reference resolves.
    pub fn key(&self) -> String {
        if self.alias.is_empty() {
            self.field.clone()
        } else {
            format!("{}.{}", self.alias, self.field)
        }
    }
}

/// The pipeline column projection for a query column: keyed by [`QueryColumn::key`] (how formulas
/// reference the value) and carrying the declared value type used to re-type the fetched text cell.
/// Defining it here means every DB backend keys and types its rows the same way.
impl From<&QueryColumn> for rpt_data::Column {
    fn from(c: &QueryColumn) -> Self {
        rpt_data::Column {
            name: c.key(),
            value_type: c.value_type,
        }
    }
}

/// A generated query: the SQL text and the ordered columns it selects (position `i` in the result
/// is `columns[i]`).
#[derive(Debug, Clone, PartialEq)]
pub struct SqlQuery {
    /// The generated `SELECT` statement, ready to execute against the target dialect.
    pub sql: String,
    /// The selected columns in result order (result position `i` is `columns[i]`).
    pub columns: Vec<QueryColumn>,
    /// Selection conjuncts that could **not** be translated into the `WHERE` clause and are therefore
    /// applied locally, per row, after the fetch.
    ///
    /// The result is the same either way, but the query fetches more rows than the report shows —
    /// which is the answer to "why is this slow / why did it read a million rows". Carried here so a
    /// caller can report it without the user knowing to re-run under `-v`.
    pub not_pushed: Vec<String>,
    /// An equivalent form of [`sql`](Self::sql) that sends each distinct binary value only once.
    /// Built only for [`Dialect::Mssql`] queries that select a binary column.
    pub binary_split: Option<BinarySplit>,
}

/// A batch that returns the rows of a [`SqlQuery`] with every binary value replaced by its SHA-256
/// hash, plus the distinct `(hash, bytes)` pairs needed to put the values back. A join repeats a
/// blob (a signature, a logo) on every row it multiplies, so this avoids sending it once per row.
#[derive(Debug, Clone, PartialEq)]
pub struct BinarySplit {
    /// The batch. Result set 0 is the main query (same columns, order and `FROM`/`WHERE`); result
    /// set `k + 1` holds the `(hash, bytes)` pairs of the column at `columns[k]`.
    pub sql: String,
    /// Positions, in [`SqlQuery::columns`], of the columns whose value is sent as a hash.
    pub columns: Vec<usize>,
}

impl SqlQuery {
    /// The pipeline column projection: one [`rpt_data::Column`] per selected column, in result order.
    /// A DB backend builds its [`Row`](rpt_data::Row)s against this (via
    /// [`rows_from_cells`](rpt_data::rows_from_cells)) so the column keying and declared types live in
    /// one place rather than being re-derived per driver.
    pub fn result_columns(&self) -> Vec<rpt_data::Column> {
        self.columns.iter().map(rpt_data::Column::from).collect()
    }

    /// Prepend a tracking comment as a leading SQL block comment (`/* … */`), so a query surfacing in
    /// the database's own logs (e.g. slow-query log) is traceable back to the report that issued it.
    /// The text is sanitized to keep the comment well-formed and single-line (control chars removed,
    /// any `*/`/`/*` broken up). A no-op for an empty (or all-whitespace) comment.
    pub fn with_comment(mut self, comment: &str) -> SqlQuery {
        let clean = sanitize_sql_comment(comment);
        if !clean.is_empty() {
            self.sql = format!("/* {clean} */ {}", self.sql);
            if let Some(split) = &mut self.binary_split {
                split.sql = format!("/* {clean} */ {}", split.sql);
            }
        }
        self
    }
}

/// Flatten a tracking comment to a single line that cannot terminate or nest the enclosing `/* … */`:
/// control characters (incl. newlines) are dropped and the comment delimiters `*/` and `/*` are
/// broken with a space.
fn sanitize_sql_comment(s: &str) -> String {
    let flattened: String = s.chars().filter(|c| !c.is_control()).collect();
    flattened
        .replace("*/", "* /")
        .replace("/*", "/ *")
        .trim()
        .to_string()
}

/// The SQL dialect a generated query targets. The cast-to-text syntax differs across the backends
/// (Postgres `x::text`, SQLite `CAST(x AS TEXT)`, MySQL `CAST(x AS CHAR)` — MySQL has no `AS TEXT`),
/// as does identifier quoting (`"…"` vs MySQL's `` `…` ``). Structured queries are rendered by
/// sea-query's per-dialect builder so all of this is dialect-correct by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Dialect {
    /// PostgreSQL (`x::text` casts, `"…"` quoting). The default dialect.
    #[default]
    Postgres,
    /// SQLite (`CAST(x AS TEXT)` casts, `"…"` quoting).
    Sqlite,
    /// MySQL/MariaDB (`CAST(x AS CHAR)` casts, `` `…` `` quoting).
    Mysql,
    /// Microsoft SQL Server (`CAST(x AS nvarchar(max))`, `[…]` bracket quoting). The builder uses the
    /// hand-rolled SQL path for every report (structured and command-table); record-selection push-down
    /// uses the same translator as Postgres with T-SQL identifier and literal spelling.
    Mssql,
}

impl Dialect {
    /// Cast a (raw, already-quoted) column reference to text so every value is fetched uniformly as a
    /// string and re-typed against the report's declared field type by the executor. Used only by the
    /// hand-rolled command-table path; the structured (sea-query) path builds the cast via [`cast_expr`].
    fn cast_text(self, expr: &str) -> String {
        match self {
            Dialect::Postgres => format!("{expr}::text"),
            Dialect::Sqlite => format!("CAST({expr} AS TEXT)"),
            Dialect::Mysql => format!("CAST({expr} AS CHAR)"),
            Dialect::Mssql => format!("CAST({expr} AS nvarchar(max))"),
        }
    }

    /// Quote a SQL identifier for this dialect, escaping the embedded quote character by doubling it.
    /// MySQL uses backticks (`` `…` ``); SQL Server uses brackets (`[…]`, `]` → `]]`); every other
    /// dialect uses ANSI double quotes (`"…"`).
    pub(crate) fn quote_ident(self, ident: &str) -> String {
        match self {
            Dialect::Mysql => format!("`{}`", ident.replace('`', "``")),
            Dialect::Mssql => format!("[{}]", ident.replace(']', "]]")),
            _ => format!("\"{}\"", ident.replace('"', "\"\"")),
        }
    }

    /// `alias.field` — a column reference with both identifiers quoted for this dialect.
    pub(crate) fn qualify(self, alias: &str, field: &str) -> String {
        format!("{}.{}", self.quote_ident(alias), self.quote_ident(field))
    }
}

/// The dialect-correct "cast this column to text" sea-query expression for the structured path.
/// Postgres keeps the `x::text` operator form (byte-identical to the legacy builder and to the live
/// `rpt-db-postgres` path); SQLite/MySQL use `CAST(x AS TEXT|CHAR)`. sea-query renders the qualified
/// `"alias"."field"` reference (quoted per dialect) via the `$1` placeholder / column ref.
// The per-dialect cast forms here, in `cast_raw_expr`, and in `Dialect::cast_text` duplicate the
// same per-dialect logic.
fn cast_expr(dialect: Dialect, alias: &str, field: &str) -> SimpleExpr {
    let colref = Expr::col((Alias::new(alias), Alias::new(field)));
    match dialect {
        Dialect::Postgres => Expr::cust_with_expr("$1::text", colref),
        Dialect::Sqlite => colref.cast_as(Alias::new("TEXT")),
        Dialect::Mysql => colref.cast_as(Alias::new("CHAR")),
        Dialect::Mssql => {
            let q = format!(
                "CAST({} AS nvarchar(max))",
                dialect.qualify(alias, field)
            );
            Expr::cust(q)
        }
    }
}

/// Cast a raw SQL Expression field fragment to text (structured path). The author's SQL is emitted
/// verbatim (wrapped in parens, like a command table's SQL) and cast the same way as a column
/// reference — so a SQL Expression's value arrives as a uniformly-text cell to re-type.
fn cast_raw_expr(dialect: Dialect, raw: &str) -> SimpleExpr {
    let inner = Expr::cust(format!("({raw})"));
    match dialect {
        Dialect::Postgres => Expr::cust_with_expr("$1::text", inner),
        Dialect::Sqlite => inner.cast_as(Alias::new("TEXT")),
        Dialect::Mysql => inner.cast_as(Alias::new("CHAR")),
        Dialect::Mssql => Expr::cust(format!("CAST(({raw}) AS nvarchar(max))")),
    }
}

/// Why no query could be built.
///
/// Typed rather than a bare `None` so a caller reports the actual cause instead of guessing one: a
/// hardcoded guess is only right while [`NoTables`](Self::NoTables) is the only variant.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum QueryError {
    /// The report binds no database table, so there is nothing to select from. A report rendered
    /// purely from saved data or from static text is the legitimate case.
    #[error("the report binds no database table, so there is no query to run")]
    NoTables,
}

/// Build the joined `SELECT` for a report's whole table graph. Equivalent to [`build_query_full`]
/// with no SQL Expression fields, selection, or bound parameters, targeting the Postgres dialect.
///
/// # Errors
///
/// [`QueryError::NoTables`] if the database binds no table.
pub fn build_query(database: &Database) -> Result<SqlQuery, QueryError> {
    build_query_full(database, &[], None, &[], Dialect::Postgres)
}

/// Like [`build_query`] but for an explicit SQL [`Dialect`] (no selection push-down).
///
/// # Errors
///
/// As [`build_query`].
pub fn build_query_in(database: &Database, dialect: Dialect) -> Result<SqlQuery, QueryError> {
    build_query_full(database, &[], None, &[], dialect)
}

/// The full builder: joins + optional SQL Expression fields + optional selection
/// push-down bound with parameter current-values. All the narrower public
/// builders delegate here.
///
/// - `sql_exprs` — `(field_name, sql_text)` pairs from `IDataDefinition.SQLExpressionFields`; each is
///   appended to the `SELECT` as `(<sql_text>) AS "<field_name>"` (cast to text) and keyed by its
///   bare name so `{%name}` resolves against it.
/// - `params` — parameter current-values (`{?Name}` → literal); only consulted by the Postgres
///   `WHERE` push-down, so a selection formula comparing a field to a parameter binds the literal.
///
/// # Errors
///
/// [`QueryError::NoTables`] if the database binds no table.
pub fn build_query_full(
    database: &Database,
    sql_exprs: &[(String, String)],
    selection: Option<&str>,
    params: &[(String, Value)],
    dialect: Dialect,
) -> Result<SqlQuery, QueryError> {
    build_query_typed(database, sql_exprs, &[], selection, params, dialect)
}

/// [`build_query_full`], told the declared types of the SQL Expression fields (by name). Only SQL
/// Server uses them, and only the date and time ones: such a column has to be asked for in ISO form
/// (see [`raw_select_item`]). Elsewhere, and for every other type, an expression is read as text.
///
/// # Errors
///
/// [`QueryError::NoTables`] if the report binds no database table.
pub fn build_query_typed(
    database: &Database,
    sql_exprs: &[(String, String)],
    expr_types: &[(String, FieldValueType)],
    selection: Option<&str>,
    params: &[(String, Value)],
    dialect: Dialect,
) -> Result<SqlQuery, QueryError> {
    if database.tables.is_empty() {
        return Err(QueryError::NoTables);
    }
    let order = join_order(database);

    // Columns in placement order: every placed table's fields, keyed by its alias.
    let mut columns = Vec::new();
    for ti in &order.placed {
        let t = &database.tables[*ti];
        for f in &t.data_fields {
            columns.push(QueryColumn {
                alias: t.alias.clone(),
                field: f.name.clone(),
                value_type: f.value_type,
                expr: None,
            });
        }
    }

    // SQL Expression fields (server-computed raw SQL), appended after the table columns and keyed by
    // their bare name (empty alias) so a `{%name}` reference resolves to `row.get("name")`.
    for (name, text) in sql_exprs {
        columns.push(QueryColumn {
            alias: String::new(),
            field: name.clone(),
            value_type: expr_types
                .iter()
                .find(|(n, t)| n == name && dialect == Dialect::Mssql && is_date_or_time(*t))
                .map_or(FieldValueType::String, |(_, t)| *t),
            expr: Some(text.clone()),
        });
    }

    // Dialects with a predicate translator push the translatable subset into `WHERE`; the rest is
    // applied per row after the fetch (correct, but more rows fetched). Carried on the result so a
    // caller can report what was not pushed without the user re-running under `-v`.
    let mut not_pushed: Vec<String> = Vec::new();
    let where_sql: Option<String> = if matches!(dialect, Dialect::Postgres | Dialect::Mssql) {
        selection.and_then(|formula| {
            let pushed = push_down_selection_with_params(formula, &columns, params, dialect);
            not_pushed = pushed.not_pushed.clone();
            pushed.where_sql
        })
    } else {
        not_pushed = selection
            .filter(|f| !f.trim().is_empty())
            .map(|f| vec![f.to_string()])
            .unwrap_or_default();
        None
    };

    // Dual-path rendering. A report table's `command_text` is the report author's raw
    // SQL command; it is passed to the database verbatim as `(<command_text>) AS "alias"` and must
    // never be translated or restructured. sea-query has no raw-SQL `TableRef`, so any report that
    // contains a command table falls back to the hand-rolled string builder (which already emits the
    // command SQL verbatim + does the joins). Fully-structured reports are built with sea-query so
    // quoting / casts / joins are dialect-correct by construction.
    let has_command = order
        .placed
        .iter()
        .any(|ti| is_command_table(&database.tables[*ti]));

    // sea-query 0.32 has no MSSQL backend; the hand-rolled path emits T-SQL (bracket identifiers,
    // `CAST(... AS nvarchar(max))`, `1=1` for unconstrained joins).
    let mut binary_split = None;
    let sql = if has_command || dialect == Dialect::Mssql {
        let from_where = raw_from_where(database, &order, dialect, where_sql.as_deref(), params);
        if dialect == Dialect::Mssql {
            binary_split = mssql_binary_split(&columns, &from_where);
        }
        format!("SELECT {} {from_where}", raw_select_list(&columns, dialect))
    } else {
        build_sql_seaquery(database, &order, &columns, dialect, where_sql.as_deref())
    };

    Ok(SqlQuery {
        sql,
        columns,
        not_pushed,
        binary_split,
    })
}

/// The report-aware builder: like [`build_query_full`] but first prunes the database to the tables
/// and columns the report actually references ([`used_database_fields`] + [`prune_database`]), so the
/// generated `SELECT` projects only used columns and omits declared-but-unused tables. This is what
/// the native engine does; without it, a report's stray unused tables are cross-joined into a
/// cartesian. A report that references no attributable field falls back to the full database.
///
/// `sql_exprs` / `selection` / `params` behave exactly as in [`build_query_full`] — SQL Expression
/// fields are always projected, and the selection push-down sees the pruned columns.
///
/// # Errors
///
/// [`QueryError::NoTables`] if the report binds no database table.
pub fn build_query_for_report(
    report: &Report,
    sql_exprs: &[(String, String)],
    selection: Option<&str>,
    params: &[(String, Value)],
    dialect: Dialect,
) -> Result<SqlQuery, QueryError> {
    let used = used_database_fields(report);
    let pruned = prune_database(&report.database, &used);
    let expr_types: Vec<(String, FieldValueType)> = report
        .data_definition
        .sql_expression_fields()
        .map(|(f, _)| (f.name.clone(), f.value_type))
        .collect();
    build_query_typed(&pruned, sql_exprs, &expr_types, selection, params, dialect)
}

/// Whether a table is a Crystal SQL Command (author-written raw SQL), which is passed through
/// verbatim and therefore forces the hand-rolled (non-sea-query) build path.
fn is_command_table(table: &Table) -> bool {
    matches!(&table.command_text, Some(cmd) if !cmd.trim().is_empty())
}

/// Build the `SELECT` for a fully-structured report (no command tables) with sea-query, so quoting,
/// text-casts, and joins are rendered correctly for `dialect`. Rendered with `to_string` (not
/// `build`) so no values are parameterized — the returned SQL is self-contained/executable (all
/// values are inlined via the text casts and the raw `WHERE`).
fn build_sql_seaquery(
    database: &Database,
    order: &JoinOrder,
    columns: &[QueryColumn],
    dialect: Dialect,
    where_sql: Option<&str>,
) -> String {
    let tables = &database.tables;
    let mut q = Query::select();

    if columns.is_empty() {
        q.column(Asterisk);
    } else {
        for c in columns {
            match &c.expr {
                // A SQL Expression field: the raw fragment cast to text, aliased by its field name.
                Some(e) => q.expr_as(cast_raw_expr(dialect, e), Alias::new(&c.field)),
                // A binary (blob/bytea) column is selected raw so its bytes survive; a text cast would
                // corrupt it (Postgres would return a `\x…` hex string). Everything else casts to text.
                None if c.value_type.is_binary() => {
                    q.expr(Expr::col((Alias::new(&c.alias), Alias::new(&c.field))))
                }
                None => q.expr(cast_expr(dialect, &c.alias, &c.field)),
            };
        }
    }

    let base = &tables[order.placed[0]];
    q.from_as(Alias::new(&base.name), Alias::new(&base.alias));

    for step in &order.steps {
        let t = &tables[step.table];
        match step.link {
            Some(li) => {
                let link = &database.links[li];
                let (kind, mut cond) = join_spec(link, step.reversed);
                for &extra in &step.extra_links {
                    cond = add_link_conditions(cond, &database.links[extra]);
                }
                q.join_as(kind, Alias::new(&t.name), Alias::new(&t.alias), cond);
            }
            // Linkless table: a cartesian product. `JOIN … ON TRUE` is exactly a CROSS JOIN.
            None => {
                q.join_as(
                    JoinType::Join,
                    Alias::new(&t.name),
                    Alias::new(&t.alias),
                    Expr::cust(if dialect == Dialect::Mssql {
                        "1=1"
                    } else {
                        "TRUE"
                    }),
                );
            }
        }
    }

    if let Some(w) = where_sql {
        q.cond_where(Expr::cust(w));
    }

    match dialect {
        Dialect::Postgres => q.to_string(PostgresQueryBuilder),
        Dialect::Sqlite => q.to_string(SqliteQueryBuilder),
        Dialect::Mysql => q.to_string(MysqlQueryBuilder),
        Dialect::Mssql => {
            unreachable!("MSSQL uses build_sql_raw only; sea-query has no SqlServer builder in 0.32")
        }
    }
}

/// Neutral join kind — the LEFT/RIGHT/INNER choice, decoupled from any SQL representation. Both the
/// structured (sea-query) and hand-rolled string paths derive their own keyword/type from this one
/// resolution ([`resolve_join_kind`]) so the two can't drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinKind {
    Inner,
    Left,
    Right,
}

/// Neutral link comparison operator for the ON condition, shared by both render paths (mapped from
/// [`resolve_link_op`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkOp {
    Eq,
    Gt,
    Ge,
    Lt,
    Le,
    Ne,
}

/// Resolve a link's stored join kind + placement reversal to the neutral [`JoinKind`]. `reversed`
/// (the link's *source* is the newly-reached table) flips `LEFT`↔`RIGHT` so the intended table stays
/// the preserved side of an outer join. A full outer join has no `JoinKind` and degrades to `Inner`.
fn resolve_join_kind(join_kind: &TableJoinKind, reversed: bool) -> JoinKind {
    match (join_kind, reversed) {
        (TableJoinKind::LeftOuter, false) | (TableJoinKind::RightOuter, true) => JoinKind::Left,
        (TableJoinKind::RightOuter, false) | (TableJoinKind::LeftOuter, true) => JoinKind::Right,
        _ => JoinKind::Inner,
    }
}

/// Map a link's stored comparison operator to the neutral [`LinkOp`] for its ON condition. An
/// unmapped stored code degrades to an equijoin, which is what nearly every link is.
fn resolve_link_op(operator: &TableLinkOperator) -> LinkOp {
    match operator {
        TableLinkOperator::GreaterThan => LinkOp::Gt,
        TableLinkOperator::GreaterOrEqual => LinkOp::Ge,
        TableLinkOperator::LessThan => LinkOp::Lt,
        TableLinkOperator::LessOrEqual => LinkOp::Le,
        TableLinkOperator::NotEqual => LinkOp::Ne,
        TableLinkOperator::Equal | TableLinkOperator::Other(_) => LinkOp::Eq,
    }
}

/// The sea-query `JoinType` + ON `Condition` for `link`. Mirrors [`join_clause`]: both derive the
/// LEFT/RIGHT/INNER choice and the comparison operator from the shared [`resolve_join_kind`] /
/// [`resolve_link_op`]. No field pairs → `ON TRUE` (an empty `Condition::all()`).
fn join_spec(link: &rpt_model::TableLink, reversed: bool) -> (JoinType, Condition) {
    let kind = match resolve_join_kind(&link.join_kind, reversed) {
        JoinKind::Inner => JoinType::Join,
        JoinKind::Left => JoinType::LeftJoin,
        JoinKind::Right => JoinType::RightJoin,
    };
    (kind, add_link_conditions(Condition::all(), link))
}

/// `cond` with `link`'s field comparisons ANDed on (each side by its fixed `alias.field`).
fn add_link_conditions(mut cond: Condition, link: &rpt_model::TableLink) -> Condition {
    let op = match resolve_link_op(&link.operator) {
        LinkOp::Eq => BinOper::Equal,
        LinkOp::Gt => BinOper::GreaterThan,
        LinkOp::Ge => BinOper::GreaterThanOrEqual,
        LinkOp::Lt => BinOper::SmallerThan,
        LinkOp::Le => BinOper::SmallerThanOrEqual,
        LinkOp::Ne => BinOper::NotEqual,
    };
    for (sf, tf) in link.source_fields.iter().zip(link.target_fields.iter()) {
        let left = Expr::col((Alias::new(&link.source_table_alias), Alias::new(sf)));
        let right = Expr::col((Alias::new(&link.target_table_alias), Alias::new(tf)));
        cond = cond.add(left.binary(op, right));
    }
    cond
}

/// The select list of the hand-rolled path (command tables, and every SQL Server query).
fn raw_select_list(columns: &[QueryColumn], dialect: Dialect) -> String {
    if columns.is_empty() {
        return "*".to_string();
    }
    columns
        .iter()
        .map(|c| raw_select_item(c, dialect))
        .collect::<Vec<_>>()
        .join(", ")
}

/// One column of [`raw_select_list`].
fn raw_select_item(c: &QueryColumn, dialect: Dialect) -> String {
    // SQL Server's default text form of a date ("Sep 30 2026 11:19AM") follows the server's
    // language and is not readable back; style 126 is ISO 8601. It leaves a text column as it is.
    let as_text = |expr: String| {
        if dialect == Dialect::Mssql && is_date_or_time(c.value_type) {
            format!("CONVERT(nvarchar(max), {expr}, 126)")
        } else {
            dialect.cast_text(&expr)
        }
    };
    match &c.expr {
        // A SQL Expression field: the raw fragment (verbatim, in parens) cast to text and aliased by
        // its field name.
        Some(e) => format!(
            "{} AS {}",
            as_text(format!("({e})")),
            dialect.quote_ident(&c.field)
        ),
        // A binary (blob/bytea) column is selected raw so its bytes survive a text cast.
        None if c.value_type.is_binary() => dialect.qualify(&c.alias, &c.field),
        None => as_text(dialect.qualify(&c.alias, &c.field)),
    }
}

/// Whether a declared type is a date, a time or both.
fn is_date_or_time(t: FieldValueType) -> bool {
    matches!(
        t,
        FieldValueType::Date | FieldValueType::Time | FieldValueType::DateTime
    )
}

/// The [`BinarySplit`] of a SQL Server query, or `None` when it selects no binary column.
/// `from_where` is the original query's text from `FROM` on, so both forms read the same rows.
fn mssql_binary_split(columns: &[QueryColumn], from_where: &str) -> Option<BinarySplit> {
    let dialect = Dialect::Mssql;
    let mut positions = Vec::new();
    let mut select = Vec::with_capacity(columns.len());
    let mut lookups = Vec::new();
    for (i, c) in columns.iter().enumerate() {
        if c.expr.is_none() && c.value_type.is_binary() {
            let bytes = format!(
                "CAST({} AS varbinary(max))",
                dialect.qualify(&c.alias, &c.field)
            );
            let hash = format!("HASHBYTES('SHA2_256', {bytes})");
            lookups.push(format!("SELECT DISTINCT {hash}, {bytes} {from_where}"));
            select.push(hash);
            positions.push(i);
        } else {
            select.push(raw_select_item(c, dialect));
        }
    }
    if positions.is_empty() {
        return None;
    }
    // Newlines keep a trailing `--` comment in a command table from swallowing the next statement.
    let mut sql = format!("SELECT {} {from_where}", select.join(", "));
    for lookup in lookups {
        sql.push_str(";\n");
        sql.push_str(&lookup);
    }
    Some(BinarySplit {
        sql,
        columns: positions,
    })
}

/// Everything from `FROM` on (joins and `WHERE`) built by hand (sea-query cannot wrap the author's
/// raw SQL as a structured source). The command SQL is emitted verbatim as
/// `(<command_text>) AS "alias"` by [`from_source`]; identifiers in the joins are quoted per
/// `dialect` (backticks for MySQL, ANSI double quotes otherwise).
fn raw_from_where(
    database: &Database,
    order: &JoinOrder,
    dialect: Dialect,
    where_sql: Option<&str>,
    params: &[(String, Value)],
) -> String {
    let tables = &database.tables;
    let mut sql = format!(
        "FROM {}",
        from_source(&tables[order.placed[0]], dialect, params)
    );
    for step in &order.steps {
        sql.push(' ');
        match step.link {
            Some(li) => {
                let extra: Vec<&rpt_model::TableLink> = step
                    .extra_links
                    .iter()
                    .map(|&e| &database.links[e])
                    .collect();
                sql.push_str(&join_clause(
                    &tables[step.table],
                    &database.links[li],
                    &extra,
                    step.reversed,
                    dialect,
                    params,
                ))
            }
            None => sql.push_str(&format!(
                "CROSS JOIN {}",
                from_source(&tables[step.table], dialect, params)
            )),
        }
    }

    if let Some(w) = where_sql {
        sql.push_str(" WHERE ");
        sql.push_str(w);
    }
    sql
}

/// The tables placed (in join order) plus the ordered steps connecting them.
struct JoinOrder {
    /// Indices into `database.tables`, primary first, then each table as it is joined in.
    placed: Vec<usize>,
    /// One step per non-primary placed table (aligned with `placed[1..]`).
    steps: Vec<JoinStep>,
}

/// How one non-primary table is attached to the already-placed set.
struct JoinStep {
    /// Index into `database.tables` of the newly-attached table.
    table: usize,
    /// Index into `database.links` of the connecting link, or `None` for a linkless `CROSS JOIN`.
    link: Option<usize>,
    /// The link's *source* is the new table (reached from the target side) — flips `LEFT`↔`RIGHT`.
    reversed: bool,
    /// Further forward links into the same new table, from tables placed before it (indices into
    /// `database.links`). A lookup keyed from two tables — `Prices.FirmID = Invoice.FirmID` *and*
    /// `Prices.CustID = Customer.ID` — is one join with both conditions in its `ON`, as the native
    /// engine writes it; keeping only the first would join every price row of the firm.
    extra_links: Vec<usize>,
}

/// Order the tables by walking the link graph out from the primary (`tables[0]`), emitting a join
/// step for each newly-reached table. Tables not reachable through any link are appended as a
/// `CROSS JOIN` (a cartesian product — a linkless report, rare; the pipeline still filters).
///
/// Links are directional (`source.field = target.field` means the target is a lookup joined *onto*
/// the source, a many-to-one). When a table is reachable by more than one stored link (a cycle /
/// redundant link), which link is used is chosen by [`link_priority`] so the join follows link
/// direction: a lookup is reached from its own fact via the forward link, never routed backwards
/// through a dimension-to-dimension edge (which would join one dimension row to many fact rows — a
/// cartesian blow-up). See [`link_priority`] for the exact precedence.
fn join_order(database: &Database) -> JoinOrder {
    let tables = &database.tables;
    let index_of = |alias: &str| tables.iter().position(|t| t.alias == alias);

    // A table alias that is the *target* of at least one link can potentially be reached by a
    // forward (source→target) join, so it should not be pulled in backwards while any such link is
    // still pending. Aliases absent from this set are pure sources (fact/detail tables) reachable
    // only by reversing a link.
    let target_aliases: HashSet<&str> = database
        .links
        .iter()
        .map(|l| l.target_table_alias.as_str())
        .collect();

    let mut placed: Vec<usize> = vec![0];
    let mut placed_aliases: HashSet<String> = HashSet::new();
    placed_aliases.insert(tables[0].alias.clone());
    let mut steps: Vec<JoinStep> = Vec::new();

    // The link graph may have several connected components (plus fully isolated tables). Process one
    // component at a time: grow the current frontier through its links, then — if tables remain —
    // bridge to the next unplaced table with a CROSS JOIN and grow *its* component. Every table
    // linked to an already-placed one is attached via that link, regardless of which component the
    // primary (tables[0]) fell in; only genuine cross-component bridges become a cartesian.
    loop {
        // Repeatedly attach the single best-priority link with exactly one endpoint already placed,
        // until none remains. Picking one at a time (rather than every eligible link in a pass) lets
        // a higher-priority link that only becomes eligible after this step still win the table.
        loop {
            let mut best: Option<(u8, usize, usize, bool)> = None; // (priority, link index, new table, reversed)
            for (li, link) in database.links.iter().enumerate() {
                let src_placed = placed_aliases.contains(&link.source_table_alias);
                let dst_placed = placed_aliases.contains(&link.target_table_alias);
                let (new_alias, reversed) = match (src_placed, dst_placed) {
                    (true, false) => (&link.target_table_alias, false),
                    (false, true) => (&link.source_table_alias, true),
                    _ => continue, // both placed (redundant link) or neither (not yet reachable)
                };
                let Some(ni) = index_of(new_alias) else {
                    continue;
                };
                let prio = link_priority(reversed, &target_aliases, new_alias);
                if best.is_none_or(|(bp, bl, _, _)| (prio, li) < (bp, bl)) {
                    best = Some((prio, li, ni, reversed));
                }
            }
            match best {
                Some((_, li, ni, reversed)) => {
                    steps.push(JoinStep {
                        table: ni,
                        link: Some(li),
                        reversed,
                        extra_links: Vec::new(),
                    });
                    placed.push(ni);
                    placed_aliases.insert(tables[ni].alias.clone());
                }
                None => break,
            }
        }

        // Bridge to the next unplaced table (a separate component or an isolated table) with a
        // CROSS JOIN, then loop to grow that component through its own links.
        match tables
            .iter()
            .position(|t| !placed_aliases.contains(&t.alias))
        {
            Some(i) => {
                steps.push(JoinStep {
                    table: i,
                    link: None,
                    reversed: false,
                    extra_links: Vec::new(),
                });
                placed.push(i);
                placed_aliases.insert(tables[i].alias.clone());
            }
            None => break,
        }
    }

    attach_extra_links(database, &placed, &mut steps);
    JoinOrder { placed, steps }
}

/// Give every table that is the **target** of more than one link all of those links, not only the one
/// that placed it: each forward link whose source was placed before its target joins the step that
/// placed the target. (A link that runs the other way, or that joins two tables placed for other
/// reasons, stays out of the `ON` as before.) A link-less `CROSS JOIN` step is left alone.
fn attach_extra_links(database: &Database, placed: &[usize], steps: &mut [JoinStep]) {
    let tables = &database.tables;
    let position = |alias: &str| {
        let ti = tables.iter().position(|t| t.alias == alias)?;
        placed.iter().position(|&p| p == ti)
    };
    for (li, link) in database.links.iter().enumerate() {
        let (Some(source), Some(target)) = (
            position(&link.source_table_alias),
            position(&link.target_table_alias),
        ) else {
            continue;
        };
        // `placed[0]` is the primary table; step `n` placed `placed[n + 1]`.
        if target == 0 || target <= source {
            continue;
        }
        let step = &mut steps[target - 1];
        if step.link.is_some() && step.link != Some(li) && !step.reversed {
            step.extra_links.push(li);
        }
    }
}

/// Precedence for which pending link attaches the next table, lower is preferred (ties broken by
/// stored link index). Encodes that a link `source.field = target.field` reaches the *target* from
/// the *source*, so joins follow link direction:
///
/// - `0` — a **forward** link (the source is already placed, so its lookup target is joined on).
///   Always preferred: it is the direction the link was authored in.
/// - `1` — a **reversed** link reaching a **pure-source** table (an alias that is never any link's
///   target: a fact/detail table). Such a table can only ever be reached by reversing a link, so
///   pulling it in unlocks its own forward links to the dimensions hanging off it.
/// - `2` — a **reversed** link reaching a table that *is* some link's target (a dimension reachable
///   forward from its fact). Deferred to last so it is normally reached forward instead; used only
///   to break a deadlock when nothing else makes progress. Routing through such an edge backwards is
///   the dimension-to-dimension cartesian this ordering exists to avoid.
fn link_priority(reversed: bool, target_aliases: &HashSet<&str>, new_alias: &str) -> u8 {
    if !reversed {
        0
    } else if !target_aliases.contains(new_alias) {
        1
    } else {
        2
    }
}

/// The `[LEFT|RIGHT] JOIN <source> ON …` clause attaching `new_table` to already-placed tables via
/// `link`. `reversed` = the link's *source* is the new table (we reached it from the target side),
/// which flips `LEFT`↔`RIGHT` so the intended table stays the preserved side of an outer join. Shares
/// [`resolve_join_kind`] / [`resolve_link_op`] with the structured [`join_spec`] path.
fn join_clause(
    new_table: &Table,
    link: &rpt_model::TableLink,
    extra: &[&rpt_model::TableLink],
    reversed: bool,
    dialect: Dialect,
    params: &[(String, Value)],
) -> String {
    let kind = match resolve_join_kind(&link.join_kind, reversed) {
        JoinKind::Inner => "JOIN",
        JoinKind::Left => "LEFT JOIN",
        JoinKind::Right => "RIGHT JOIN",
    };
    // The ON condition references each side by its fixed alias.field, independent of placement order.
    let conds: Vec<String> = std::iter::once(link)
        .chain(extra.iter().copied())
        .flat_map(|l| {
            let op = match resolve_link_op(&l.operator) {
                LinkOp::Eq => "=",
                LinkOp::Gt => ">",
                LinkOp::Ge => ">=",
                LinkOp::Lt => "<",
                LinkOp::Le => "<=",
                LinkOp::Ne => "<>",
            };
            l.source_fields
                .iter()
                .zip(l.target_fields.iter())
                .map(move |(sf, tf)| {
                    format!(
                        "{} {op} {}",
                        dialect.qualify(&l.source_table_alias, sf),
                        dialect.qualify(&l.target_table_alias, tf)
                    )
                })
        })
        .collect();
    let on = if conds.is_empty() {
        // A link with no field pairs can't constrain — emit a true expression so the SQL stays valid.
        if dialect == Dialect::Mssql {
            "1=1".to_string()
        } else {
            "TRUE".to_string()
        }
    } else {
        conds.join(" AND ")
    };
    format!("{kind} {} ON {on}", from_source(new_table, dialect, params))
}

/// The `FROM`/`JOIN` source for a table: `"name" AS "alias"`, or `(<command sql>) AS "alias"` for a
/// command table. Identifiers are quoted for `dialect`.
fn from_source(table: &Table, dialect: Dialect, params: &[(String, Value)]) -> String {
    match &table.command_text {
        Some(cmd) if !cmd.trim().is_empty() => {
            let cmd = substitute_parameter_tokens(cmd, params, dialect);
            format!("({cmd}) AS {}", dialect.quote_ident(&table.alias))
        }
        _ => format!(
            "{} AS {}",
            dialect.quote_ident(&table.name),
            dialect.quote_ident(&table.alias)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpt_model::{Database, DbFieldDef, Table, TableLink};

    #[test]
    fn with_comment_prepends_a_block_comment() {
        let q = SqlQuery {
            not_pushed: Vec::new(),
            binary_split: None,
            sql: "SELECT 1".into(),
            columns: vec![],
        };
        let out = q.with_comment(r#"rpt-rs report="x.rpt" scope=main"#);
        assert_eq!(
            out.sql,
            r#"/* rpt-rs report="x.rpt" scope=main */ SELECT 1"#
        );
    }

    #[test]
    fn with_comment_sanitizes_delimiters_and_newlines() {
        let q = SqlQuery {
            not_pushed: Vec::new(),
            binary_split: None,
            sql: "SELECT 1".into(),
            columns: vec![],
        };
        // A stray `*/` cannot terminate the comment early, and newlines are flattened.
        let out = q.with_comment("evil */ DROP\nTABLE /* x");
        assert!(out.sql.starts_with("/* "), "has a leading comment");
        assert!(!out.sql[3..].contains("*/ DROP"), "no early terminator");
        assert!(out.sql.contains("SELECT 1"));
        assert!(!out.sql.contains('\n'), "flattened to one line");
    }

    #[test]
    fn with_comment_empty_is_noop() {
        let q = SqlQuery {
            not_pushed: Vec::new(),
            binary_split: None,
            sql: "SELECT 1".into(),
            columns: vec![],
        };
        assert_eq!(q.with_comment("   ").sql, "SELECT 1");
    }

    fn table(name: &str, fields: &[(&str, FieldValueType)]) -> Table {
        Table {
            name: name.into(),
            alias: name.into(),
            data_fields: fields
                .iter()
                .map(|(n, vt)| DbFieldDef {
                    name: (*n).into(),
                    value_type: *vt,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn link(
        join_kind: TableJoinKind,
        src: &str,
        tgt: &str,
        src_fields: &[&str],
        tgt_fields: &[&str],
    ) -> TableLink {
        link_with_op(
            join_kind,
            TableLinkOperator::Equal,
            src,
            tgt,
            src_fields,
            tgt_fields,
        )
    }

    fn link_with_op(
        join_kind: TableJoinKind,
        operator: TableLinkOperator,
        src: &str,
        tgt: &str,
        src_fields: &[&str],
        tgt_fields: &[&str],
    ) -> TableLink {
        TableLink {
            join_kind,
            operator,
            source_table_alias: src.into(),
            target_table_alias: tgt.into(),
            source_fields: src_fields.iter().map(|s| s.to_string()).collect(),
            target_fields: tgt_fields.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn single_table_select() {
        let db = Database {
            tables: vec![table(
                "countries",
                &[
                    ("id", FieldValueType::Int32s),
                    ("name", FieldValueType::String),
                ],
            )],
            ..Default::default()
        };
        let q = build_query(&db).unwrap();
        assert_eq!(
            q.sql,
            r#"SELECT "countries"."id"::text, "countries"."name"::text FROM "countries" AS "countries""#
        );
        assert_eq!(q.columns.len(), 2);
        assert_eq!(q.columns[0].key(), "countries.id");
    }

    #[test]
    fn unlinked_primary_still_joins_the_linked_component() {
        // The primary (tables[0]) is an isolated table in its own component; the linked pair
        // fact→dim lives in a *separate* component. The isolated table must not suppress the
        // pair's equijoin — regression for the cartesian-explosion bug (join_order walked out
        // from tables[0] only, so a linked core reachable from no primary got all CROSS JOINs).
        let db = Database {
            tables: vec![
                table("iso", &[("code", FieldValueType::String)]), // isolated, sorts first
                table(
                    "fact",
                    &[
                        ("id", FieldValueType::Int32s),
                        ("dim_id", FieldValueType::Int32s),
                    ],
                ),
                table("dim", &[("id", FieldValueType::Int32s)]),
            ],
            links: vec![link(
                TableJoinKind::Inner,
                "fact",
                "dim",
                &["dim_id"],
                &["id"],
            )],
        };
        let q = build_query(&db).unwrap();
        // The fact→dim link is applied (an equijoin, not ON TRUE)…
        assert!(
            q.sql
                .contains(r#"JOIN "dim" AS "dim" ON "fact"."dim_id" = "dim"."id""#),
            "linked component must equijoin; sql was: {}",
            q.sql
        );
        // …and exactly one CROSS JOIN bridges the isolated table to the linked component.
        assert_eq!(
            q.sql.matches("ON TRUE").count(),
            1,
            "only the cross-component bridge is a cartesian; sql was: {}",
            q.sql
        );
    }

    #[test]
    fn inner_join_two_tables() {
        let db = Database {
            tables: vec![
                table(
                    "orders",
                    &[
                        ("id", FieldValueType::Int32s),
                        ("cust", FieldValueType::Int32s),
                    ],
                ),
                table(
                    "customers",
                    &[
                        ("id", FieldValueType::Int32s),
                        ("name", FieldValueType::String),
                    ],
                ),
            ],
            links: vec![link(
                TableJoinKind::Inner,
                "orders",
                "customers",
                &["cust"],
                &["id"],
            )],
        };
        let q = build_query(&db).unwrap();
        assert!(
            q.sql.contains(r#"FROM "orders" AS "orders" JOIN "customers" AS "customers" ON "orders"."cust" = "customers"."id""#),
            "sql was: {}",
            q.sql
        );
        // All four columns fetched, orders first then customers.
        assert_eq!(
            q.columns.iter().map(|c| c.key()).collect::<Vec<_>>(),
            vec!["orders.id", "orders.cust", "customers.id", "customers.name"]
        );
    }

    /// A lookup keyed from two tables gets both links in its `ON` (as the native engine writes it), not just
    /// the first: `prices` is reached from `invoice` by firm and from `customer` by customer.
    #[test]
    fn a_table_linked_from_two_tables_gets_both_conditions() {
        let db = Database {
            tables: vec![
                table(
                    "invoice",
                    &[
                        ("firm", FieldValueType::Int32s),
                        ("cust", FieldValueType::Int32s),
                    ],
                ),
                table("customer", &[("id", FieldValueType::Int32s)]),
                table(
                    "prices",
                    &[
                        ("firm", FieldValueType::Int32s),
                        ("cust", FieldValueType::Int32s),
                        ("rate", FieldValueType::Number),
                    ],
                ),
            ],
            links: vec![
                link(
                    TableJoinKind::LeftOuter,
                    "invoice",
                    "customer",
                    &["cust"],
                    &["id"],
                ),
                link(
                    TableJoinKind::LeftOuter,
                    "invoice",
                    "prices",
                    &["firm"],
                    &["firm"],
                ),
                link(
                    TableJoinKind::LeftOuter,
                    "customer",
                    "prices",
                    &["id"],
                    &["cust"],
                ),
            ],
        };
        for dialect in [Dialect::Postgres, Dialect::Sqlite] {
            let q = build_query_in(&db, dialect).unwrap();
            let on = q
                .sql
                .split(r#"JOIN "prices""#)
                .nth(1)
                .expect("prices is joined");
            assert!(
                on.contains(r#""invoice"."firm" = "prices"."firm""#)
                    && on.contains(r#""customer"."id" = "prices"."cust""#),
                "{dialect:?}: both links belong in prices' ON, sql was: {}",
                q.sql
            );
        }
    }

    /// A link that runs against the placement order (its source placed after its target) is not added to
    /// the ON — only forward links into the placed table are.
    #[test]
    fn a_reverse_link_is_not_added_to_the_on() {
        let db = Database {
            tables: vec![
                table("a", &[("k", FieldValueType::Int32s)]),
                table("b", &[("k", FieldValueType::Int32s)]),
            ],
            links: vec![
                link(TableJoinKind::Inner, "a", "b", &["k"], &["k"]),
                // b → a would make a the lookup; a is already placed first, so it adds nothing here.
                link(TableJoinKind::Inner, "b", "a", &["k"], &["k"]),
            ],
        };
        let q = build_query_in(&db, Dialect::Postgres).unwrap();
        assert_eq!(q.sql.matches(" AND ").count(), 0, "sql was: {}", q.sql);
    }

    #[test]
    fn left_outer_join_keyword() {
        let db = Database {
            tables: vec![
                table("a", &[("k", FieldValueType::Int32s)]),
                table("b", &[("k", FieldValueType::Int32s)]),
            ],
            links: vec![link(TableJoinKind::LeftOuter, "a", "b", &["k"], &["k"])],
        };
        let q = build_query(&db).unwrap();
        assert!(
            q.sql
                .contains(r#"LEFT JOIN "b" AS "b" ON "a"."k" = "b"."k""#),
            "{}",
            q.sql
        );
    }

    #[test]
    fn reversed_left_outer_becomes_right() {
        // Link source = b (unplaced), target = a (the primary, placed first). Reaching b from a
        // reverses the link, so a LeftOuter (preserve b) must render as RIGHT JOIN.
        let db = Database {
            tables: vec![
                table("a", &[("k", FieldValueType::Int32s)]),
                table("b", &[("k", FieldValueType::Int32s)]),
            ],
            links: vec![link(TableJoinKind::LeftOuter, "b", "a", &["k"], &["k"])],
        };
        let q = build_query(&db).unwrap();
        assert!(
            q.sql
                .contains(r#"RIGHT JOIN "b" AS "b" ON "b"."k" = "a"."k""#),
            "{}",
            q.sql
        );
    }

    #[test]
    fn multi_field_link_conditions() {
        let db = Database {
            tables: vec![
                table(
                    "a",
                    &[("x", FieldValueType::Int32s), ("y", FieldValueType::Int32s)],
                ),
                table(
                    "b",
                    &[("x", FieldValueType::Int32s), ("y", FieldValueType::Int32s)],
                ),
            ],
            links: vec![link(
                TableJoinKind::Inner,
                "a",
                "b",
                &["x", "y"],
                &["x", "y"],
            )],
        };
        let q = build_query(&db).unwrap();
        assert!(
            q.sql
                .contains(r#"ON "a"."x" = "b"."x" AND "a"."y" = "b"."y""#),
            "{}",
            q.sql
        );
    }

    #[test]
    fn no_tables_is_none() {
        assert_eq!(build_query(&Database::default()), Err(QueryError::NoTables));
    }

    #[test]
    fn command_table_from_subquery() {
        let mut db = Database::default();
        let mut t = table("cmd", &[("v", FieldValueType::Int32s)]);
        t.command_text = Some("SELECT 1 AS v".into());
        db.tables = vec![t];
        let q = build_query(&db).unwrap();
        assert!(
            q.sql.contains(r#"FROM (SELECT 1 AS v) AS "cmd""#),
            "{}",
            q.sql
        );
    }

    // --- Per-dialect snapshots (sea-query structured path) -------------------------------------

    fn one_table_db() -> Database {
        Database {
            tables: vec![table(
                "countries",
                &[
                    ("id", FieldValueType::Int32s),
                    ("name", FieldValueType::String),
                ],
            )],
            ..Default::default()
        }
    }

    #[test]
    fn postgres_snapshot_uses_double_colon_cast() {
        let q = build_query_in(&one_table_db(), Dialect::Postgres).unwrap();
        assert_eq!(
            q.sql,
            r#"SELECT "countries"."id"::text, "countries"."name"::text FROM "countries" AS "countries""#
        );
    }

    #[test]
    fn sqlite_snapshot_uses_cast_as_text() {
        let q = build_query_in(&one_table_db(), Dialect::Sqlite).unwrap();
        assert_eq!(
            q.sql,
            r#"SELECT CAST("countries"."id" AS TEXT), CAST("countries"."name" AS TEXT) FROM "countries" AS "countries""#
        );
    }

    #[test]
    fn mysql_snapshot_uses_backticks_and_cast_as_char() {
        let q = build_query_in(&one_table_db(), Dialect::Mysql).unwrap();
        assert_eq!(
            q.sql,
            "SELECT CAST(`countries`.`id` AS CHAR), CAST(`countries`.`name` AS CHAR) FROM `countries` AS `countries`"
        );
    }

    #[test]
    fn mssql_snapshot_uses_brackets_and_nvarchar_max_cast() {
        let q = build_query_in(&one_table_db(), Dialect::Mssql).unwrap();
        assert_eq!(
            q.sql,
            "SELECT CAST([countries].[id] AS nvarchar(max)), CAST([countries].[name] AS nvarchar(max)) FROM [countries] AS [countries]"
        );
    }

    #[test]
    fn sqlite_join_snapshot() {
        let db = Database {
            tables: vec![
                table("orders", &[("cust", FieldValueType::Int32s)]),
                table("customers", &[("id", FieldValueType::Int32s)]),
            ],
            links: vec![link(
                TableJoinKind::Inner,
                "orders",
                "customers",
                &["cust"],
                &["id"],
            )],
        };
        let q = build_query_in(&db, Dialect::Sqlite).unwrap();
        assert_eq!(
            q.sql,
            r#"SELECT CAST("orders"."cust" AS TEXT), CAST("customers"."id" AS TEXT) FROM "orders" AS "orders" JOIN "customers" AS "customers" ON "orders"."cust" = "customers"."id""#
        );
    }

    #[test]
    fn sql_expression_field_emitted_and_keyed_by_name() {
        // A SQL Expression field is appended to the SELECT as `(<expr>) AS "name"` (cast to text) and
        // keyed by its bare name so a `{%name}` reference resolves via `row.get("name")`.
        let db = one_table_db();
        let exprs = vec![("TaxRate".to_string(), "unit_price * 0.2".to_string())];
        // Postgres (structured sea-query path).
        let q = build_query_full(&db, &exprs, None, &[], Dialect::Postgres).unwrap();
        assert!(
            q.sql.contains(r#"(unit_price * 0.2)::text AS "TaxRate""#),
            "{}",
            q.sql
        );
        let last = q.columns.last().unwrap();
        assert_eq!(last.expr.as_deref(), Some("unit_price * 0.2"));
        assert_eq!(last.alias, "");
        // Keyed by the bare name (no leading dot), so `row.get("TaxRate")` finds it.
        assert_eq!(last.key(), "TaxRate");

        // SQLite (hand-rolled raw path via a command table forcing it) still emits the aliased expr.
        let mut db2 = one_table_db();
        db2.tables[0].command_text = Some("SELECT 1 AS id, 'x' AS name".into());
        let q2 = build_query_full(&db2, &exprs, None, &[], Dialect::Sqlite).unwrap();
        assert!(
            q2.sql
                .contains(r#"CAST((unit_price * 0.2) AS TEXT) AS "TaxRate""#),
            "{}",
            q2.sql
        );
    }

    #[test]
    fn mssql_partial_push_reports_untranslated_conjunct() {
        let db = Database {
            tables: vec![table("orders", &[("amount", FieldValueType::Number)])],
            ..Default::default()
        };
        let q = build_query_full(
            &db,
            &[],
            Some("{orders.amount} > 0 And {@custom} = 1"),
            &[],
            Dialect::Mssql,
        )
        .unwrap();
        assert!(
            q.sql.contains("WHERE [orders].[amount] > 0"),
            "{}",
            q.sql
        );
        assert!(!q.not_pushed.is_empty());
        assert!(
            q.not_pushed.iter().any(|s| s.contains("@custom")),
            "{:?}",
            q.not_pushed
        );
    }

    #[test]
    fn mssql_command_table_inlines_tsql_parameter_literals() {
        let mut db = Database::default();
        let mut t = table("cmd", &[("v", FieldValueType::Int32s)]);
        t.command_text = Some("SELECT 1 AS id WHERE d = {?D}".into());
        db.tables = vec![t];
        let params = vec![("D".to_string(), rpt_formula::eval::Value::Date(
            rpt_formula::eval::Date::new(2024, 1, 15),
        ))];
        let q = build_query_full(&db, &[], None, &params, Dialect::Mssql).unwrap();
        assert!(
            q.sql.contains("CAST(N'2024-01-15' AS date)"),
            "{}",
            q.sql
        );
    }

    #[test]
    fn mssql_selection_reaches_where_in_generated_sql() {
        let db = Database {
            tables: vec![table(
                "GMMuestras",
                &[("IdMuestra", FieldValueType::Int32s)],
            )],
            ..Default::default()
        };
        let q = build_query_full(
            &db,
            &[],
            Some("{GMMuestras.IdMuestra} = 62820"),
            &[],
            Dialect::Mssql,
        )
        .unwrap();
        assert!(
            q.sql.contains("WHERE [GMMuestras].[IdMuestra] = 62820"),
            "{}",
            q.sql
        );
        assert!(q.not_pushed.is_empty());
    }

    #[test]
    fn command_report_uses_raw_path_in_every_dialect() {
        // A command table forces the hand-rolled path in all dialects; the author SQL is verbatim.
        let mut db = Database::default();
        let mut t = table("cmd", &[("v", FieldValueType::Int32s)]);
        t.command_text = Some("SELECT foo FROM bar".into());
        db.tables = vec![t];
        for d in [
            Dialect::Postgres,
            Dialect::Sqlite,
            Dialect::Mysql,
            Dialect::Mssql,
        ] {
            let q = build_query_in(&db, d).unwrap();
            // The alias is quoted per dialect: backticks for MySQL, brackets for MSSQL, ANSI double
            // quotes otherwise.
            let expected = match d {
                Dialect::Mysql => "FROM (SELECT foo FROM bar) AS `cmd`",
                Dialect::Mssql => "FROM (SELECT foo FROM bar) AS [cmd]",
                _ => r#"FROM (SELECT foo FROM bar) AS "cmd""#,
            };
            assert!(q.sql.contains(expected), "{d:?}: {}", q.sql);
        }
    }

    #[test]
    fn cycle_prefers_fact_link_over_dimension_dimension() {
        // A fact table (`fact`) is a pure source: it links to two dimensions, `dim` and `look`.
        // `dim` ALSO links to `look` (a dimension→dimension edge). Starting from the dimension
        // `look` as primary, `dim` must be reached via the fact (fact.dim_id = dim.id), NOT routed
        // backwards through `dim`.look_id = `look`.id — the latter joins one `look` row to many
        // `dim` rows (a cartesian). The fact must be pulled in first, then `dim` reached forward.
        let db = Database {
            tables: vec![
                table("look", &[("id", FieldValueType::Int32s)]), // primary: a leaf dimension
                table(
                    "fact",
                    &[
                        ("dim_id", FieldValueType::Int32s),
                        ("look_id", FieldValueType::Int32s),
                    ],
                ),
                table(
                    "dim",
                    &[
                        ("id", FieldValueType::Int32s),
                        ("look_id", FieldValueType::Int32s),
                    ],
                ),
            ],
            links: vec![
                // dimension→dimension edge (would be a cartesian if traversed backwards to reach dim).
                link(TableJoinKind::Inner, "dim", "look", &["look_id"], &["id"]),
                // fact→dimension edges (the correct way to reach dim and look).
                link(TableJoinKind::Inner, "fact", "dim", &["dim_id"], &["id"]),
                link(TableJoinKind::Inner, "fact", "look", &["look_id"], &["id"]),
            ],
        };
        let q = build_query(&db).unwrap();
        // `dim` is joined on the fact link, not the dimension→dimension link.
        assert!(
            q.sql.contains(r#"ON "fact"."dim_id" = "dim"."id""#),
            "dim must be reached via the fact link; sql was: {}",
            q.sql
        );
        assert!(
            !q.sql.contains(r#"ON "dim"."look_id" = "look"."id""#),
            "dimension→dimension edge must not be used to reach a table; sql was: {}",
            q.sql
        );
        // No cartesian: every non-primary table is joined via a real link (no ON TRUE).
        assert!(
            !q.sql.contains("ON TRUE"),
            "no cross join; sql was: {}",
            q.sql
        );
    }

    #[test]
    fn join_kind_resolution_flips_with_reversal() {
        use JoinKind::*;
        // Non-reversed: the stored side is preserved as-is.
        assert_eq!(resolve_join_kind(&TableJoinKind::LeftOuter, false), Left);
        assert_eq!(resolve_join_kind(&TableJoinKind::RightOuter, false), Right);
        assert_eq!(resolve_join_kind(&TableJoinKind::Inner, false), Inner);
        // Reversed (reached from the target side): LEFT↔RIGHT swap; inner is unaffected.
        assert_eq!(resolve_join_kind(&TableJoinKind::LeftOuter, true), Right);
        assert_eq!(resolve_join_kind(&TableJoinKind::RightOuter, true), Left);
        assert_eq!(resolve_join_kind(&TableJoinKind::Inner, true), Inner);
    }

    /// Every stored comparison operator maps to its own [`LinkOp`]; an unmapped stored code falls
    /// back to the equijoin.
    #[test]
    fn link_op_resolution_covers_every_operator() {
        use LinkOp::*;
        use TableLinkOperator as Op;
        assert_eq!(resolve_link_op(&Op::Equal), Eq);
        assert_eq!(resolve_link_op(&Op::NotEqual), Ne);
        assert_eq!(resolve_link_op(&Op::GreaterThan), Gt);
        assert_eq!(resolve_link_op(&Op::GreaterOrEqual), Ge);
        assert_eq!(resolve_link_op(&Op::LessThan), Lt);
        assert_eq!(resolve_link_op(&Op::LessOrEqual), Le);
        assert_eq!(resolve_link_op(&Op::Other(3)), Eq);
    }

    /// Outer-ness and comparison are independent: a left-outer `>=` link keeps both halves.
    #[test]
    fn outer_join_and_comparison_operator_compose() {
        let l = link_with_op(
            TableJoinKind::LeftOuter,
            TableLinkOperator::GreaterOrEqual,
            "a",
            "b",
            &["k"],
            &["k"],
        );
        let sql = join_clause(
            &table("b", &[("k", FieldValueType::Int32s)]),
            &l,
            &[],
            false,
            Dialect::Postgres,
            &[],
        );
        assert!(sql.starts_with("LEFT JOIN"), "{sql}");
        assert!(sql.contains(r#""a"."k" >= "b"."k""#), "{sql}");
    }

    /// `samples` left-joined to `signers`, with the named columns declared binary.
    fn blob_db(binary: &[&str]) -> Database {
        let table = |name: &str, fields: &[&str]| Table {
            name: name.into(),
            alias: name.into(),
            data_fields: fields
                .iter()
                .map(|f| rpt_model::DbFieldDef {
                    name: (*f).into(),
                    value_type: if binary.contains(f) {
                        FieldValueType::Blob
                    } else {
                        FieldValueType::String
                    },
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        Database {
            tables: vec![
                table("samples", &["id", "photo"]),
                table("signers", &["id", "signature"]),
            ],
            links: vec![rpt_model::TableLink {
                join_kind: TableJoinKind::LeftOuter,
                operator: TableLinkOperator::Equal,
                source_table_alias: "samples".into(),
                target_table_alias: "signers".into(),
                source_fields: vec!["id".into()],
                target_fields: vec!["id".into()],
            }],
        }
    }

    const BLOB_FROM: &str = "FROM [samples] AS [samples] LEFT JOIN [signers] AS [signers] \
                             ON [samples].[id] = [signers].[id]";

    #[test]
    fn mssql_without_binary_columns_has_no_split() {
        let q = build_query_in(&blob_db(&[]), Dialect::Mssql).unwrap();
        assert!(q.binary_split.is_none());
    }

    fn dated_database() -> Database {
        let field = |name: &str, value_type| rpt_model::DbFieldDef {
            name: name.into(),
            value_type,
            ..Default::default()
        };
        Database {
            tables: vec![Table {
                name: "t".into(),
                alias: "t".into(),
                data_fields: vec![
                    field("d", FieldValueType::Date),
                    field("h", FieldValueType::Time),
                    field("dh", FieldValueType::DateTime),
                    field("n", FieldValueType::Number),
                    field("s", FieldValueType::String),
                    field("sign", FieldValueType::Blob),
                ],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn mssql_asks_for_date_columns_in_iso_in_both_forms() {
        let exprs = [
            ("when".to_string(), "GETDATE()".to_string()),
            ("label".to_string(), "'x'".to_string()),
        ];
        let types = [("when".to_string(), FieldValueType::DateTime)];
        let q = build_query_typed(&dated_database(), &exprs, &types, None, &[], Dialect::Mssql)
            .unwrap();
        let split = q.binary_split.as_ref().expect("a blob is selected");
        for sql in [&q.sql, &split.sql] {
            for column in ["[t].[d]", "[t].[h]", "[t].[dh]", "(GETDATE())"] {
                let iso = format!("CONVERT(nvarchar(max), {column}, 126)");
                assert!(sql.contains(&iso), "{iso} missing from {sql}");
            }
            for other in ["[t].[n]", "[t].[s]", "('x')"] {
                let cast = format!("CAST({other} AS nvarchar(max))");
                assert!(sql.contains(&cast), "{cast} missing from {sql}");
            }
        }
        assert_eq!(q.columns[6].value_type, FieldValueType::DateTime);
        assert_eq!(q.columns[7].value_type, FieldValueType::String);
    }

    #[test]
    fn only_mssql_changes_how_dates_are_asked_for() {
        let exprs = [("when".to_string(), "now()".to_string())];
        let types = [("when".to_string(), FieldValueType::DateTime)];
        for dialect in [Dialect::Postgres, Dialect::Sqlite, Dialect::Mysql] {
            let typed =
                build_query_typed(&dated_database(), &exprs, &types, None, &[], dialect).unwrap();
            let plain = build_query_full(&dated_database(), &exprs, None, &[], dialect).unwrap();
            assert_eq!(typed, plain);
            assert!(!typed.sql.contains("CONVERT"));
        }
    }

    #[test]
    fn mssql_binary_split_hashes_each_blob_over_the_same_from_where() {
        let q = build_query_full(
            &blob_db(&["photo", "signature"]),
            &[],
            Some("{samples.id} = '7'"),
            &[],
            Dialect::Mssql,
        )
        .unwrap()
        .with_comment("c");
        let split = q.binary_split.unwrap();
        assert_eq!(split.columns, vec![1, 3]);

        let tail = q.sql.split_once(" FROM ").unwrap().1;
        assert!(format!("FROM {tail}").starts_with(BLOB_FROM), "{tail}");
        assert!(tail.contains(" WHERE "), "{tail}");
        let photo = "CAST([samples].[photo] AS varbinary(max))";
        let sign = "CAST([signers].[signature] AS varbinary(max))";
        let expected = format!(
            "/* c */ SELECT CAST([samples].[id] AS nvarchar(max)), HASHBYTES('SHA2_256', {photo}), \
             CAST([signers].[id] AS nvarchar(max)), HASHBYTES('SHA2_256', {sign}) FROM {tail};\n\
             SELECT DISTINCT HASHBYTES('SHA2_256', {photo}), {photo} FROM {tail};\n\
             SELECT DISTINCT HASHBYTES('SHA2_256', {sign}), {sign} FROM {tail}"
        );
        assert_eq!(split.sql, expected);
        // The fallback query still selects the columns raw.
        assert!(q.sql.contains("[samples].[photo], "), "{}", q.sql);
        assert!(!q.sql.contains("HASHBYTES"), "{}", q.sql);
    }

    #[test]
    fn other_dialects_never_split() {
        for dialect in [Dialect::Postgres, Dialect::Sqlite, Dialect::Mysql] {
            let q = build_query_in(&blob_db(&["photo"]), dialect).unwrap();
            assert!(q.binary_split.is_none());
            assert!(!q.sql.contains("HASHBYTES"));
        }
    }
}
