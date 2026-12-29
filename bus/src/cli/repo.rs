//! `sommelier repo check`: open orders and delivered branches against a git repository.
//!
//! Reads the hub (`task.list`, the briefs) and a local clone. It changes neither.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;

use serde_json::{Value, json};

use super::task::{ParsedArgs, call_op, client_opts};
use crate::brief::{self, MAX_BRIEF_BYTES};
use crate::client::Opts;
use crate::exit;
use crate::repo::git::{Git, Order};
use crate::repo::{OPEN_STATES, one_line, sort};
use crate::{errln, outln};

const USAGE: &str = "\
usage:
  sommelier repo check --repo DIR --target REF [--base REF] [--task ID ...] [--json]
  Compares the open orders and delivered branches of the hub with a git repository (git 2.38 or newer).
  --base is used for orders without a base commit. It does not fetch: run `git fetch` first.
  Exit 0: nothing to do, 3: findings, 1: error or incomplete, 2: usage.
";

pub async fn run(args: &[String]) -> Result<ExitCode, String> {
    let Some((_, rest)) = args.split_first().filter(|(sub, _)| *sub == "check") else {
        errln!("{USAGE}");
        return Ok(exit::code(exit::WRONG_USAGE));
    };
    let json = rest.iter().any(|a| a == "--json");
    let fail = |code: u8, why: &str| {
        let why = one_line(why);
        if json {
            outln!("{}", json!({ "ok": false, "code": code, "reason": why }));
        } else if code == exit::WRONG_USAGE {
            errln!("sommelier: {why}\n{USAGE}");
        } else {
            errln!("sommelier: error: {why}");
        }
        Ok(exit::code(code))
    };
    let values = [
        "repo",
        "target",
        "base",
        "task",
        "url",
        "token",
        "token-file",
    ];
    let a = match ParsedArgs::parse(rest, &values, &["json"]) {
        Ok(a) if a.pos.is_empty() => a,
        Ok(_) => return fail(exit::WRONG_USAGE, "unexpected argument"),
        Err(e) => return fail(exit::WRONG_USAGE, &e),
    };
    let (Some(repo), Some(target)) = (a.get("repo"), a.get("target")) else {
        return fail(exit::WRONG_USAGE, "--repo and --target are required");
    };
    match check(&a, repo, target).await {
        Ok(code) => Ok(exit::code(code)),
        Err(e) => fail(exit::INTERNAL_ERROR, &e),
    }
}

/// The brief of an order: by its id, which a key member may read, else by its hash.
async fn read_brief(opts: &Opts, order: &Order) -> Option<String> {
    for key in [&order.id, &order.brief_sha256] {
        if let Ok((text, _)) = brief::get_brief_http(opts, key, Some(&order.brief_sha256)).await
            && text.len() <= MAX_BRIEF_BYTES
        {
            return Some(text);
        }
    }
    None
}

/// The open orders, or those of `--task`. An answer that is not a task list is an error, never an
/// empty one.
async fn open_orders(opts: &Opts, wanted: &[String]) -> Result<Vec<Order>, String> {
    let mut reply = call_op(opts, "task.list", json!({})).await?;
    let mut orders: Vec<Order> = serde_json::from_value(reply["tasks"].take())
        .map_err(|e| format!("the hub did not answer with a task list: {e}"))?;
    orders.retain(|o| {
        OPEN_STATES.contains(&o.state.as_str()) && (wanted.is_empty() || wanted.contains(&o.id))
    });
    match wanted.iter().find(|w| orders.iter().all(|o| o.id != **w)) {
        Some(w) => Err(format!("no open order `{w}`")),
        None => Ok(orders),
    }
}

async fn check(a: &ParsedArgs, repo: &str, target: &str) -> Result<u8, String> {
    let opts = client_opts(a)?;
    let mut git = Git::open(Path::new(repo))?;
    let remote = git.remote_of(target)?;
    let target_sha = git.resolve(target)?;
    let default_base = a.get("base").map(|b| git.resolve(b)).transpose()?;

    let wanted = a.all("task");
    let mut orders = open_orders(&opts, &wanted).await?;
    let (mut no_base, mut unread) = (0, 0);
    let mut findings = Vec::new();
    for o in &mut orders {
        if o.base_sha.is_empty() && default_base.is_none() {
            no_base += 1;
        } else if !o.brief_sha256.is_empty() {
            o.brief = read_brief(&opts, o).await;
            unread += usize::from(o.brief.is_none());
        }
        let found = git
            .check(o, &target_sha, &remote, default_base.as_deref())
            .map_err(|e| format!("order {}: {e}", o.id))?;
        findings.extend(found);
    }
    sort(&mut findings);
    let mut counts = BTreeMap::new();
    for f in &findings {
        *counts.entry(f.kind).or_insert(0usize) += 1;
    }

    let mut notes = Vec::new();
    if git.shallow {
        notes.push(
            "shallow clone: history is cut, so counts are low and merged work may not show".into(),
        );
    }
    if no_base > 0 {
        notes.push(format!(
            "{no_base} orders have no base commit, their briefs were not checked: give --base REF"
        ));
    }
    if unread > 0 {
        notes.push(format!(
            "incomplete: {unread} briefs could not be read (a key member reads only the brief of the order it holds)"
        ));
    }
    // A check that could not look at everything is never "nothing to do".
    let code = if findings.iter().any(|f| f.action) {
        exit::REFUSED
    } else if unread > 0 {
        exit::INTERNAL_ERROR
    } else {
        exit::OK
    };
    if a.flag("json") {
        let report: Value = json!({
            "ok": unread == 0,
            "code": code,
            "target": { "ref": target, "sha": target_sha },
            "orders": orders.len(),
            "shallow": git.shallow,
            "findings": findings,
            "counts": counts,
            "notes": notes,
        });
        outln!("{report}");
        return Ok(code);
    }
    for f in &findings {
        outln!("{}", f.line(target));
    }
    for n in &notes {
        outln!("note: {n}");
    }
    let mut sum: Vec<String> = counts
        .iter()
        .map(|(k, n)| format!("{n} {}", k.name()))
        .collect();
    if unread > 0 {
        sum.push("incomplete".into());
    } else if sum.is_empty() {
        sum.push("nothing to do".into());
    }
    outln!(
        "repo check: {} open orders against {target} {}: {}",
        orders.len(),
        &target_sha[..target_sha.len().min(12)],
        sum.join(", ")
    );
    Ok(code)
}
