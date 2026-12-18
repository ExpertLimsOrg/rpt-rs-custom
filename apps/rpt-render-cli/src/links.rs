//! `--link` / auto-link: give a report that stores no table links real joins instead of a cross join.
//!
//! The work is in [`rpt_query::autolink`]; this module walks the main report and every subreport,
//! logs what was added, and turns a failure into a [`RenderError`] that names the flags to pass.

use crate::applog::{Comp, Log};
use crate::error::RenderError;
use crate::Cli;
use rpt_query::autolink::{parse_link_spec, resolve_links, spec_matches, LinkReport, LinkSpec};
use rpt_reader::model::Report;

/// `report` with its tables linked: explicit `--link`s first, then inference unless disabled.
pub(crate) fn with_links(report: &Report, cli: &Cli, log: &Log) -> Result<Report, RenderError> {
    let mut specs: Vec<(String, LinkSpec)> = Vec::new();
    for raw in &cli.links {
        specs.push((
            raw.clone(),
            parse_link_spec(raw).map_err(RenderError::Datasource)?,
        ));
    }
    let infer = !cli.no_auto_link
        && !std::env::var("RPT_AUTO_LINK").is_ok_and(|v| matches!(v.trim(), "0" | "false" | "off"));

    let mut out = report.clone();
    let mut used = vec![false; specs.len()];
    apply(&mut out, "main report", &specs, &mut used, infer, cli.links_check, log)?;
    for (i, spec) in specs.iter().enumerate() {
        if !used[i] {
            return Err(RenderError::Datasource(format!(
                "--link {:?}: none of the report's tables is called `{}` or `{}`",
                spec.0, spec.1.source_alias, spec.1.target_alias
            )));
        }
    }
    Ok(out)
}

fn apply(
    report: &mut Report,
    scope: &str,
    specs: &[(String, LinkSpec)],
    used: &mut [bool],
    infer: bool,
    check: bool,
    log: &Log,
) -> Result<(), RenderError> {
    for (i, (_, spec)) in specs.iter().enumerate() {
        if spec_matches(&report.database, spec) {
            used[i] = true;
        }
    }
    // A report that stores its own links is left alone: inference only fills what is missing, and
    // only when there is something to fill.
    let result = resolve_links(&mut report.database, specs, infer).map_err(|e| {
        RenderError::Datasource(format!("{scope}: {e}"))
    })?;
    announce(scope, &result, check, log);
    for sub in &mut report.subreports {
        let name = format!("subreport `{}`", sub.name);
        apply(&mut sub.report, &name, specs, used, infer, check, log)?;
    }
    Ok(())
}

fn announce(scope: &str, r: &LinkReport, check: bool, log: &Log) {
    for a in &r.added {
        let l = &a.link;
        let msg = format!(
            "{scope}: link {}.{} = {}.{} ({:?}; {})",
            l.source_table_alias,
            l.source_fields.join("+"),
            l.target_table_alias,
            l.target_fields.join("+"),
            l.join_kind,
            a.reason
        );
        if check {
            println!("{msg}");
        } else {
            log.info(Comp::Data, msg);
        }
    }
    if !r.unlinked.is_empty() {
        let msg = format!(
            "{scope}: no link found for {}: they stay cross-joined (pass --link to join them)",
            r.unlinked.join(", ")
        );
        if check {
            println!("{msg}");
        } else {
            log.warn(Comp::Data, msg);
        }
    }
}
