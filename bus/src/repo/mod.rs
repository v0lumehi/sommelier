//! `sommelier repo check`: what of the open orders is out of date in a git repository.
//!
//! This file holds what a finding says and how scopes and briefs are read. [`git`] makes the findings.

pub mod git;

use std::collections::BTreeSet;

use serde::Serialize;

use crate::cli::plain::plain;
use crate::gate::glob::glob_match;

/// Order states that still wait for something.
pub const OPEN_STATES: [&str; 8] = [
    "draft",
    "ready",
    "offered",
    "leased",
    "running",
    "stuck",
    "delivered",
    "landing",
];

/// What a finding says. The declaration order is the print order, worst first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Conflict,
    Gone,
    Renamed,
    Missing,
    Merged,
    SameChange,
    Unknown,
    Touched,
    Applies,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Conflict => "conflict",
            Kind::Gone => "gone",
            Kind::Renamed => "renamed",
            Kind::Missing => "missing",
            Kind::Merged => "merged",
            Kind::SameChange => "same_change",
            Kind::Unknown => "unknown",
            Kind::Touched => "touched",
            Kind::Applies => "applies",
        }
    }

    /// True when somebody should do something. Only these set exit code 3.
    pub fn needs_action(self) -> bool {
        !matches!(self, Kind::Touched | Kind::Applies)
    }
}

/// Where the thing a finding is about was named.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Scope,
    Brief,
    Base,
    Result,
}

/// One line of the report. All fields are always present in the JSON form.
#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub kind: Kind,
    pub action: bool,
    pub task: String,
    pub state: String,
    pub source: Source,
    pub path: String,
    pub moved_to: Option<String>,
    pub sha: Option<String>,
    pub files: Vec<String>,
    pub commits: Option<u64>,
    pub detail: String,
}

/// Text from the hub or the repository as one harmless line.
pub fn one_line(s: &str) -> String {
    plain(s).replace(['\n', '\t'], " ")
}

/// Worst first. The same findings give the same list.
pub fn sort(findings: &mut [Finding]) {
    findings.sort_by(|a, b| {
        (a.kind, a.source, &a.task, &a.path).cmp(&(b.kind, b.source, &b.task, &b.path))
    });
}

impl Finding {
    fn new(kind: Kind, source: Source) -> Finding {
        Finding {
            kind,
            action: false,
            task: String::new(),
            state: String::new(),
            source,
            path: String::new(),
            moved_to: None,
            sha: None,
            files: Vec::new(),
            commits: None,
            detail: String::new(),
        }
    }

    /// Name the order and make every text harmless, for the terminal and for JSON alike.
    fn finish(&mut self, task: &str, state: &str) {
        self.action = self.kind.needs_action();
        (self.task, self.state) = (one_line(task), one_line(state));
        for s in [&mut self.path, &mut self.detail]
            .into_iter()
            .chain(&mut self.moved_to)
            .chain(&mut self.sha)
            .chain(&mut self.files)
        {
            *s = one_line(s);
        }
    }

    /// The text line.
    pub fn line(&self, target: &str) -> String {
        let mut sha = self.sha.as_deref().unwrap_or("");
        if sha.len() > 12 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            sha = &sha[..12];
        }
        let by = match self.source {
            Source::Brief => "brief names",
            _ => "scope",
        };
        let (path, mut extra) = (&self.path, String::new());
        if !self.detail.is_empty() {
            extra = format!(" ({})", self.detail);
        }
        let what = match self.kind {
            Kind::Conflict => {
                let shown = &self.files[..self.files.len().min(8)];
                let mut list = shown.join(", ");
                if self.files.len() > shown.len() {
                    list += &format!(", and {} more", self.files.len() - shown.len());
                }
                format!("{sha} does not merge: {list}")
            }
            Kind::Gone => format!("{by} {path}, which is not in {target}{extra}"),
            Kind::Renamed => {
                let to = self.moved_to.as_deref().unwrap_or("?");
                format!("{by} {path}, now {to}{extra}")
            }
            Kind::Missing if self.source == Source::Base => {
                format!("base commit {sha} is not in this clone")
            }
            Kind::Missing => format!("{sha} is not in this clone"),
            Kind::Merged => format!("{sha} is already part of {target}"),
            Kind::SameChange => format!("the change of {sha} is already in {target}{extra}"),
            Kind::Unknown => format!("cannot judge {sha}{extra}"),
            Kind::Touched => {
                let n = self.commits.unwrap_or(0);
                format!("{n} commits changed its scope since {sha}")
            }
            Kind::Applies => format!("{sha} merges cleanly into {target}"),
        };
        let kind = self.kind.name();
        format!("{kind:<11} {} [{}] {what}", self.task, self.state)
    }
}

/// True when the scope entry `pat` covers the file: the path itself, a folder above it, or a pattern
/// read as the gates read it ([`glob_match`]), matching the file or a folder above it.
pub fn covers(pat: &str, file: &str) -> bool {
    file.strip_prefix(pat)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        || (pat.contains(['*', '?'])
            && (glob_match(pat, file) || glob_match(&format!("{pat}/**"), file)))
}

fn tidy(mut s: &str) -> &str {
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.trim_end_matches('/')
}

/// The paths of a scope. `path:symbol` and `path (note)` count as the path.
pub fn scope_paths(scope: &str) -> BTreeSet<String> {
    crate::task::state::split_csv(scope)
        .into_iter()
        .filter(|s| !crate::task::state::placeholder_scope(s))
        .filter_map(|s| s.split([' ', '\t', '\n', ':']).next())
        .map(|s| tidy(s.trim_matches('`')).to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Words of a brief that can be repository paths: they have a `/` or a `.`.
pub fn brief_paths(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !(c.is_alphanumeric() || "/._+-@".contains(c)))
        .map(|w| tidy(w.trim_end_matches('.')))
        .filter(|w| w.len() <= 300 && w.contains(['/', '.']))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_entries_and_brief_words() {
        let scope = scope_paths("./src/a.rs:fn_x, lib/ (all of it), see brief, `b.md`, n/a, lib");
        assert_eq!(Vec::from_iter(scope), ["b.md", "lib", "src/a.rs"]);
        let words = brief_paths("Fix `src/a.rs:12` and ./docs/x.md. See https://e.org/y, the end.");
        for w in ["src/a.rs", "docs/x.md"] {
            assert!(words.contains(w), "{words:?}");
        }
        assert!(!words.contains("end"));
        for (pat, file, want) in [
            ("src", "src/a.rs", true),
            ("src", "src2/a.rs", false),
            ("src*", "src2/a.rs", true),
            ("src/*", "src/a/b.rs", true),
            ("src/*.rs", "src/a.rs", true),
            ("src/*.rs", "src/a/b.rs", false),
            ("crates/*/x.rs", "crates/a/x.rs", true),
            ("**/x.rs", "x.rs", true),
            ("crates/f?o", "crates/foo/y.rs", true),
            ("app/[id]", "app/[id]/page.tsx", true),
            ("*.md", "a.rs", false),
        ] {
            assert_eq!(covers(pat, file), want, "{pat} {file}");
        }
    }
}
