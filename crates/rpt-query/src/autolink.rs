//! Table linking for reports that store no links.
//!
//! Some `.rpt` files carry no `QeTableLink` records, so the query builder would emit a `CROSS JOIN`
//! between every table. [`resolve_links`] fills the gap in two steps:
//!
//! 1. **Explicit links** (`--link "A.col=B.col[:left|:right|:full|:inner]"`) are added first and
//!    always win.
//! 2. **Inference** connects every still-unconnected table to the tables already connected: a table
//!    `T` joins `U` when `T` has columns with the same names (and types) as `U`'s primary key, or
//!    the other way round. Exactly one candidate is required. More than one is an error that names
//!    the flags that resolve it; it never guesses.
//!
//! A table with no candidate at all is left unlinked (a `CROSS JOIN`) and reported in
//! [`LinkReport::unlinked`].

#![allow(missing_docs)] // plain data carriers, documented at the type level

use rpt_model::{Database, Table, TableJoinKind, TableLink, TableLinkOperator};

/// One `--link` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpec {
    pub source_alias: String,
    pub source_fields: Vec<String>,
    pub target_alias: String,
    pub target_fields: Vec<String>,
    pub kind: TableJoinKind,
}

/// Parse `A.col=B.col`, optionally `A.c1+A.c2=B.c1+B.c2`, with an optional `:inner|:left|:right|:full`.
pub fn parse_link_spec(raw: &str) -> Result<LinkSpec, String> {
    let (body, kind) = match raw.rsplit_once(':') {
        Some((b, k)) if !k.contains('=') && !k.contains('.') => {
            let kind = match k.trim().to_ascii_lowercase().as_str() {
                "inner" => TableJoinKind::Inner,
                "left" => TableJoinKind::LeftOuter,
                "right" => TableJoinKind::RightOuter,
                "full" => TableJoinKind::FullOuter,
                other => {
                    return Err(format!(
                        "--link {raw:?}: unknown join kind {other:?} (use inner, left, right or full)"
                    ))
                }
            };
            (b, kind)
        }
        _ => (raw, TableJoinKind::Inner),
    };
    let (l, r) = body
        .split_once('=')
        .ok_or_else(|| format!("--link {raw:?}: expected `Table.column=Table.column`"))?;
    let (source_alias, source_fields) = parse_side(l, raw)?;
    let (target_alias, target_fields) = parse_side(r, raw)?;
    if source_fields.len() != target_fields.len() {
        return Err(format!("--link {raw:?}: both sides need the same number of columns"));
    }
    Ok(LinkSpec {
        source_alias,
        source_fields,
        target_alias,
        target_fields,
        kind,
    })
}

fn parse_side(side: &str, raw: &str) -> Result<(String, Vec<String>), String> {
    let mut alias: Option<String> = None;
    let mut fields = Vec::new();
    for part in side.split('+') {
        let (a, f) = part
            .trim()
            .rsplit_once('.')
            .ok_or_else(|| format!("--link {raw:?}: {part:?} is not `Table.column`"))?;
        if a.is_empty() || f.is_empty() {
            return Err(format!("--link {raw:?}: {part:?} is not `Table.column`"));
        }
        match &alias {
            Some(x) if !x.eq_ignore_ascii_case(a) => {
                return Err(format!("--link {raw:?}: one side must use a single table"))
            }
            _ => alias = Some(a.to_string()),
        }
        fields.push(f.to_string());
    }
    Ok((alias.unwrap_or_default(), fields))
}

/// A link added by [`resolve_links`], with the reason it was added.
#[derive(Debug, Clone, PartialEq)]
pub struct AddedLink {
    pub link: TableLink,
    pub reason: String,
}

/// What [`resolve_links`] did to one database.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinkReport {
    pub added: Vec<AddedLink>,
    /// Aliases still joined by `CROSS JOIN`.
    pub unlinked: Vec<String>,
}

/// Why linking failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    /// An explicit link names a table or column the report does not have.
    UnknownReference { spec: String, detail: String },
    /// More than one way to connect `table`; `flags` are ready-to-paste `--link` values.
    Ambiguous { table: String, flags: Vec<String> },
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LinkError::UnknownReference { spec, detail } => {
                write!(f, "--link {spec:?}: {detail}")
            }
            LinkError::Ambiguous { table, flags } => {
                write!(
                    f,
                    "table `{table}` can be linked in more than one way; choose one with --link: {}",
                    flags
                        .iter()
                        .map(|x| format!("--link \"{x}\""))
                        .collect::<Vec<_>>()
                        .join("  |  ")
                )
            }
        }
    }
}

impl std::error::Error for LinkError {}

fn find_table<'a>(db: &'a Database, alias: &str) -> Option<usize> {
    db.tables
        .iter()
        .position(|t| t.alias.eq_ignore_ascii_case(alias))
        .or_else(|| db.tables.iter().position(|t| t.name.eq_ignore_ascii_case(alias)))
}

fn column<'a>(t: &'a Table, name: &str) -> Option<&'a rpt_model::DbFieldDef> {
    t.data_fields.iter().find(|f| f.name.eq_ignore_ascii_case(name))
}

/// Does `spec` refer to tables of this database? `Ok(None)` when its tables are simply absent (a
/// subreport with other tables), `Err` when the tables exist but a column does not.
fn spec_applies(db: &Database, spec: &LinkSpec, raw: &str) -> Result<Option<(usize, usize)>, LinkError> {
    let (Some(s), Some(t)) = (find_table(db, &spec.source_alias), find_table(db, &spec.target_alias))
    else {
        return Ok(None);
    };
    for (ti, fields) in [(s, &spec.source_fields), (t, &spec.target_fields)] {
        for f in fields {
            if column(&db.tables[ti], f).is_none() {
                return Err(LinkError::UnknownReference {
                    spec: raw.to_string(),
                    detail: format!("table `{}` has no column `{f}`", db.tables[ti].alias),
                });
            }
        }
    }
    Ok(Some((s, t)))
}

/// Does any of `specs` refer to a table of `db`?
pub fn spec_matches(db: &Database, spec: &LinkSpec) -> bool {
    find_table(db, &spec.source_alias).is_some() && find_table(db, &spec.target_alias).is_some()
}

fn make_link(
    db: &Database,
    s: usize,
    t: usize,
    sf: Vec<String>,
    tf: Vec<String>,
    kind: TableJoinKind,
) -> TableLink {
    TableLink {
        join_kind: kind,
        operator: TableLinkOperator::Equal,
        source_table_alias: db.tables[s].alias.clone(),
        target_table_alias: db.tables[t].alias.clone(),
        source_fields: sf,
        target_fields: tf,
    }
}

fn describe(l: &TableLink) -> String {
    let side = |a: &str, fs: &[String]| fs.iter().map(|f| format!("{a}.{f}")).collect::<Vec<_>>().join("+");
    format!(
        "{}={}",
        side(&l.source_table_alias, &l.source_fields),
        side(&l.target_table_alias, &l.target_fields)
    )
}

/// Union-find over table indexes, seeded from the links already in `db`.
fn components(db: &Database) -> Vec<usize> {
    let n = db.tables.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn root(p: &mut Vec<usize>, x: usize) -> usize {
        if p[x] != x {
            let r = root(p, p[x]);
            p[x] = r;
        }
        p[x]
    }
    for l in &db.links {
        if let (Some(a), Some(b)) = (
            find_table(db, &l.source_table_alias),
            find_table(db, &l.target_table_alias),
        ) {
            let (ra, rb) = (root(&mut parent, a), root(&mut parent, b));
            parent[ra] = rb;
        }
    }
    (0..n).map(|i| root(&mut parent, i)).collect()
}

/// Same-named, same-typed columns of `t` covering all of `pk`'s names.
fn matching_columns(t: &Table, pk: &[String], from: &Table) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(pk.len());
    for name in pk {
        let theirs = column(from, name)?;
        let mine = column(t, name)?;
        if mine.value_type != theirs.value_type {
            return None;
        }
        out.push(mine.name.clone());
    }
    Some(out)
}

/// Add explicit links, then infer links for tables that are still unconnected.
///
/// `explicit` specs naming tables this database lacks are skipped (they may belong to a subreport);
/// the caller checks that each spec matched at least one scope with [`spec_matches`].
///
/// # Errors
///
/// [`LinkError::UnknownReference`] for an explicit link naming a missing column,
/// [`LinkError::Ambiguous`] when a table has several candidate links.
pub fn resolve_links(
    db: &mut Database,
    explicit: &[(String, LinkSpec)],
    infer: bool,
) -> Result<LinkReport, LinkError> {
    let mut report = LinkReport::default();
    for (raw, spec) in explicit {
        if let Some((s, t)) = spec_applies(db, spec, raw)? {
            let link = make_link(db, s, t, spec.source_fields.clone(), spec.target_fields.clone(), spec.kind.clone());
            report.added.push(AddedLink {
                reason: format!("explicit --link {raw:?}"),
                link: link.clone(),
            });
            db.links.push(link);
        }
    }
    if !infer || db.tables.len() < 2 {
        report.unlinked = unlinked(db);
        return Ok(report);
    }
    // Tables are connected to the first table's component, in report order, until no progress.
    loop {
        let comp = components(db);
        let main = comp[0];
        let mut progressed = false;
        for ti in 0..db.tables.len() {
            if comp[ti] == main {
                continue;
            }
            let mut candidates: Vec<(usize, Vec<String>, Vec<String>)> = Vec::new();
            for ui in 0..db.tables.len() {
                if comp[ui] != main {
                    continue;
                }
                let (t, u) = (&db.tables[ti], &db.tables[ui]);
                // T's columns equal U's primary key.
                if !u.primary_key.is_empty() {
                    if let Some(cols) = matching_columns(t, &u.primary_key, u) {
                        candidates.push((ui, cols, u.primary_key.clone()));
                    }
                }
                // U's columns equal T's primary key.
                if !t.primary_key.is_empty() {
                    if let Some(cols) = matching_columns(u, &t.primary_key, t) {
                        candidates.push((ui, t.primary_key.clone(), cols));
                    }
                }
            }
            candidates = distinct_candidates(db, candidates);
            match candidates.len() {
                0 => continue,
                1 => {
                    let (ui, tf, uf) = candidates.remove(0);
                    let link = make_link(db, ti, ui, tf, uf, TableJoinKind::Inner);
                    report.added.push(AddedLink {
                        reason: "inferred from primary key".into(),
                        link: link.clone(),
                    });
                    db.links.push(link);
                    progressed = true;
                    break;
                }
                _ => {
                    let flags = candidates
                        .into_iter()
                        .map(|(ui, tf, uf)| describe(&make_link(db, ti, ui, tf, uf, TableJoinKind::Inner)))
                        .collect();
                    return Err(LinkError::Ambiguous {
                        table: db.tables[ti].alias.clone(),
                        flags,
                    });
                }
            }
        }
        if !progressed {
            break;
        }
    }
    report.unlinked = unlinked(db);
    Ok(report)
}

/// Drop candidates that are equal through existing equality links: if `A.k = B.k` is already a link,
/// joining a new table to `A.k` or to `B.k` is the same constraint, so it is not an ambiguity.
fn distinct_candidates(
    db: &Database,
    candidates: Vec<(usize, Vec<String>, Vec<String>)>,
) -> Vec<(usize, Vec<String>, Vec<String>)> {
    use std::collections::HashMap;
    // Equality classes over `alias.column` from the inner `=` links.
    let mut parent: HashMap<String, String> = HashMap::new();
    fn find(p: &mut HashMap<String, String>, x: &str) -> String {
        let mut cur = x.to_string();
        while let Some(n) = p.get(&cur).cloned() {
            if n == cur {
                break;
            }
            cur = n;
        }
        p.entry(cur.clone()).or_insert_with(|| cur.clone());
        cur
    }
    for l in &db.links {
        if l.join_kind != TableJoinKind::Inner || l.operator != TableLinkOperator::Equal {
            continue;
        }
        for (a, b) in l.source_fields.iter().zip(&l.target_fields) {
            let ka = format!("{}.{}", l.source_table_alias, a).to_ascii_lowercase();
            let kb = format!("{}.{}", l.target_table_alias, b).to_ascii_lowercase();
            let (ra, rb) = (find(&mut parent, &ka), find(&mut parent, &kb));
            parent.insert(ra, rb);
        }
    }
    let mut seen: Vec<(Vec<String>, Vec<String>)> = Vec::new();
    let mut out = Vec::new();
    for (ui, tf, uf) in candidates {
        // The new table's side is `tf`; the connected side is `uf` on table `ui`.
        let uk = db.tables[ui].alias.clone();
        let sig_u: Vec<String> = uf
            .iter()
            .map(|c| find(&mut parent, &format!("{uk}.{c}").to_ascii_lowercase()))
            .collect();
        let sig_t: Vec<String> = tf.iter().map(|c| c.to_ascii_lowercase()).collect();
        if seen.iter().any(|(a, b)| *a == sig_t && *b == sig_u) {
            continue;
        }
        seen.push((sig_t, sig_u));
        out.push((ui, tf, uf));
    }
    out
}

fn unlinked(db: &Database) -> Vec<String> {
    if db.tables.len() < 2 {
        return Vec::new();
    }
    let comp = components(db);
    (0..db.tables.len())
        .filter(|&i| comp[i] != comp[0])
        .map(|i| db.tables[i].alias.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpt_model::{DbFieldDef, FieldValueType};

    fn table(name: &str, cols: &[&str], pk: &[&str]) -> Table {
        Table {
            name: name.into(),
            alias: name.into(),
            data_fields: cols
                .iter()
                .map(|c| DbFieldDef {
                    name: (*c).into(),
                    value_type: FieldValueType::Int32s,
                    ..Default::default()
                })
                .collect(),
            primary_key: pk.iter().map(|s| (*s).into()).collect(),
            ..Default::default()
        }
    }

    fn db(tables: Vec<Table>) -> Database {
        Database {
            tables,
            ..Default::default()
        }
    }

    #[test]
    fn parses_specs() {
        let s = parse_link_spec("A.x=B.y:left").unwrap();
        assert_eq!((s.source_alias.as_str(), s.target_alias.as_str()), ("A", "B"));
        assert_eq!(s.kind, TableJoinKind::LeftOuter);
        let c = parse_link_spec("A.x+A.y=B.x+B.y").unwrap();
        assert_eq!(c.source_fields, ["x", "y"]);
        assert!(parse_link_spec("nope").is_err());
        assert!(parse_link_spec("A.x=B.y:sideways").is_err());
    }

    #[test]
    fn infers_a_single_candidate() {
        let mut d = db(vec![
            table("Clientes", &["IdCliente", "Nombre"], &["IdCliente"]),
            table("Contactos", &["IdContacto", "IdCliente"], &["IdContacto"]),
        ]);
        let r = resolve_links(&mut d, &[], true).unwrap();
        assert_eq!(d.links.len(), 1);
        assert_eq!(r.added.len(), 1);
        assert!(r.unlinked.is_empty());
        assert_eq!(d.links[0].source_table_alias, "Contactos");
        assert_eq!(d.links[0].target_table_alias, "Clientes");
    }

    #[test]
    fn two_connected_candidates_are_ambiguous() {
        let mut d = db(vec![
            table("A", &["IdA", "IdB"], &["IdA"]),
            table("B", &["IdB"], &["IdB"]),
            table("C", &["IdC", "IdA", "IdB"], &["IdC"]),
        ]);
        let err = resolve_links(&mut d, &[], true).unwrap_err();
        match err {
            LinkError::Ambiguous { table, flags } => {
                assert_eq!(table, "C");
                assert_eq!(flags.len(), 2);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn candidates_equal_through_an_existing_link_are_not_ambiguous() {
        // A.k = B.k is stored, so C.k can join either: one constraint, not a choice.
        let mut d = db(vec![
            table("A", &["k"], &["k"]),
            table("B", &["k"], &["k"]),
            table("C", &["IdC", "k"], &["IdC"]),
        ]);
        let spec = parse_link_spec("B.k=A.k").unwrap();
        let r = resolve_links(&mut d, &[("B.k=A.k".into(), spec)], true).unwrap();
        assert!(r.unlinked.is_empty(), "{r:?}");
        assert_eq!(d.links.len(), 2);
    }

    #[test]
    fn explicit_link_resolves_the_ambiguity() {
        let mut d = db(vec![
            table("A", &["IdA", "IdB"], &["IdA"]),
            table("B", &["IdB"], &["IdB"]),
            table("C", &["IdC", "IdA", "IdB"], &["IdC"]),
        ]);
        let ex = |s: &str| (s.to_string(), parse_link_spec(s).unwrap());
        // C reaches B directly or through A; pinning C.IdA and A.IdB settles both.
        let r = resolve_links(&mut d, &[ex("C.IdA=A.IdA"), ex("A.IdB=B.IdB")], true).unwrap();
        assert!(r.unlinked.is_empty(), "{r:?}");
        assert_eq!(d.links.len(), 2);
    }

    #[test]
    fn leaves_a_table_without_candidates_unlinked() {
        let mut d = db(vec![
            table("A", &["IdA"], &["IdA"]),
            table("Z", &["Foo"], &[]),
        ]);
        let r = resolve_links(&mut d, &[], true).unwrap();
        assert_eq!(r.unlinked, ["Z"]);
    }

    #[test]
    fn explicit_link_to_a_missing_column_fails() {
        let mut d = db(vec![table("A", &["IdA"], &[]), table("B", &["IdB"], &[])]);
        let spec = parse_link_spec("A.Nope=B.IdB").unwrap();
        assert!(matches!(
            resolve_links(&mut d, &[("A.Nope=B.IdB".into(), spec)], true),
            Err(LinkError::UnknownReference { .. })
        ));
    }
}
