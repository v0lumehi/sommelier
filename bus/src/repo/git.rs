//! Asking git, for `sommelier repo check`.
//!
//! Comparing happens in a throwaway bare repository that borrows the objects of the clone, so the
//! clone's config, hooks, attributes, filters and merge drivers are not used, and what `merge-tree`
//! writes lands in the throwaway folder. In the clone itself only `rev-parse`, `for-each-ref` and
//! `remote` run, with every transport off. Branch names from the hub are looked up in the list of
//! refs, a sha reaches git only when it is hex, and scope paths only after `--`. Calls go through
//! [`crate::bundle::runner`]: cleared environment, time limit, output cap, no shell.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use serde::Deserialize;

use super::{Finding, Kind, Source, brief_paths, covers, scope_paths};
use crate::bundle::runner::{Run, git_command, run_limited};

const SECS: u64 = 60;
const MAX_OUT: usize = 64 * 1024 * 1024;

/// An order as `task.list` tells it. `brief` is the text of its brief when it was read.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Order {
    pub id: String,
    pub state: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub base_sha: String,
    #[serde(default)]
    pub result_sha: String,
    #[serde(default)]
    pub result_ref: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub brief_sha256: String,
    #[serde(skip)]
    pub brief: Option<String>,
}

type Names = Rc<BTreeSet<String>>;

pub struct Git {
    repo: PathBuf,
    /// Holds `git/` (the throwaway repository) and `empty/` (hooks folder and home).
    tmp: tempfile::TempDir,
    pub shallow: bool,
    refs: BTreeMap<String, String>,
    trees: HashMap<String, Names>,
    renames: HashMap<(String, String), Rc<BTreeMap<String, String>>>,
    merge_bases: HashMap<(String, String), Option<String>>,
    first_parents: Option<BTreeSet<String>>,
}

/// No transport is allowed: a partial clone must not fetch a missing object on its own, which would
/// run whatever its config names.
fn run(mut cmd: Command) -> Result<Run, String> {
    cmd.env("GIT_ALLOW_PROTOCOL", "");
    run_limited(cmd, None, SECS, MAX_OUT).map_err(|e| format!("git: {e:?}"))
}

/// Git's complaint as one line.
fn complaint(r: &Run) -> String {
    super::one_line(&r.stderr.chars().take(300).collect::<String>())
}

fn ok(r: Run, what: &str) -> Result<String, String> {
    if r.ok {
        Ok(String::from_utf8_lossy(&r.stdout).into_owned())
    } else {
        Err(format!("git {what} failed: {}", complaint(&r)))
    }
}

fn text(r: &Run) -> String {
    String::from_utf8_lossy(&r.stdout).trim().to_owned()
}

fn is_hex(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Git {
    pub fn open(repo: &Path) -> Result<Git, String> {
        let tmp = tempfile::Builder::new()
            .prefix("sommelier-repo-")
            .tempdir()
            .map_err(|e| format!("cannot make a temp folder: {e}"))?;
        // Merged file contents of the repository land here: for this user only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        fs::create_dir(tmp.path().join("empty")).map_err(|e| e.to_string())?;
        let mut git = Git {
            repo: repo.to_path_buf(),
            tmp,
            shallow: false,
            refs: BTreeMap::new(),
            trees: HashMap::new(),
            renames: HashMap::new(),
            merge_bases: HashMap::new(),
            first_parents: None,
        };
        let facts = ok(
            git.source(&[
                "rev-parse",
                "--is-shallow-repository",
                "--show-object-format",
                "--path-format=absolute",
                "--git-path",
                "objects",
                "--git-path",
                "shallow",
            ])?,
            "rev-parse",
        )?;
        let [shallow, format, objects, grafts] = facts.lines().collect::<Vec<_>>()[..] else {
            return Err("git rev-parse gave an unexpected answer (git 2.38 or newer?)".into());
        };
        git.shallow = shallow == "true";

        let dir = git.tmp.path().join("git");
        let mut init = git.command(None);
        init.args(["init", "--quiet", "--bare", "--template="])
            .arg(format!("--object-format={format}"))
            .arg(&dir);
        ok(run(init)?, "init")?;
        let info = dir.join("objects").join("info");
        fs::create_dir_all(&info)
            .and_then(|()| fs::write(info.join("alternates"), format!("{objects}\n")))
            .map_err(|e| format!("cannot prepare the temp repository: {e}"))?;
        if git.shallow {
            fs::copy(grafts, dir.join("shallow")).map_err(|e| format!("cannot copy {e}"))?;
        }
        git.read_refs()?;
        Ok(git)
    }

    fn command(&self, git_dir: Option<&Path>) -> Command {
        let empty = self.tmp.path().join("empty");
        git_command(git_dir, Some(&empty), &empty)
    }

    /// A call in the clone itself.
    fn source(&self, args: &[&str]) -> Result<Run, String> {
        let mut c = self.command(None);
        c.arg("-C").arg(&self.repo).args(args);
        run(c)
    }

    /// A call in the throwaway repository.
    fn scratch(&self, args: &[&str]) -> Result<Run, String> {
        let mut c = self.command(Some(&self.tmp.path().join("git")));
        c.args(args);
        run(c)
    }

    fn read_refs(&mut self) -> Result<(), String> {
        let format = "--format=%(refname)%00%(objectname)%00%(*objectname)";
        let out = ok(self.source(&["for-each-ref", format])?, "for-each-ref")?;
        self.refs = out
            .lines()
            .filter_map(|l| {
                let mut p = l.split('\0');
                let (name, sha, peeled) = (p.next()?, p.next()?, p.next().unwrap_or(""));
                let sha = if peeled.is_empty() { sha } else { peeled };
                Some((name.to_owned(), sha.to_owned()))
            })
            .collect();
        Ok(())
    }

    /// The remote that a target like `origin/main` names, else `origin`.
    pub fn remote_of(&self, target: &str) -> Result<String, String> {
        let remotes = ok(self.source(&["remote"])?, "remote")?;
        let target = target.strip_prefix("refs/remotes/").unwrap_or(target);
        let named = |r: &&str| target.strip_prefix(r).is_some_and(|t| t.starts_with('/'));
        Ok(remotes.lines().find(named).unwrap_or("origin").to_owned())
    }

    /// The commit a `--target` or `--base` names, in the words of the clone.
    pub fn resolve(&self, name: &str) -> Result<String, String> {
        if name.is_empty() || name.starts_with('-') || name.chars().any(char::is_control) {
            return Err(format!("`{}` is not a ref name", super::one_line(name)));
        }
        let spec = format!("{name}^{{commit}}");
        let r = self.source(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ])?;
        if !r.ok {
            return Err(format!("`{name}` is not a commit in this repository"));
        }
        Ok(text(&r))
    }

    /// The commit that a sha or branch name from the hub means, if the clone has it.
    fn find(&self, name: &str, remote: &str) -> Result<Option<String>, String> {
        if is_hex(name) {
            let spec = format!("{name}^{{commit}}");
            let r = self.scratch(&["rev-parse", "--verify", "--quiet", &spec])?;
            if r.ok {
                return Ok(Some(text(&r)));
            }
        }
        Ok([
            format!("refs/remotes/{remote}/{name}"),
            format!("refs/heads/{name}"),
            format!("refs/remotes/origin/{name}"),
            format!("refs/remotes/{name}"),
            name.to_owned(),
        ]
        .iter()
        .find_map(|r| self.refs.get(r).cloned()))
    }

    /// The files of a commit.
    fn tree(&mut self, sha: &str) -> Result<Names, String> {
        if let Some(t) = self.trees.get(sha) {
            return Ok(t.clone());
        }
        let args = ["ls-tree", "-r", "-z", "--name-only", "--full-tree", sha];
        let out = ok(self.scratch(&args)?, "ls-tree")?;
        let set: Names = Rc::new(out.split_terminator('\0').map(str::to_owned).collect());
        self.trees.insert(sha.to_owned(), set.clone());
        Ok(set)
    }

    fn renames(&mut self, from: &str, to: &str) -> Result<Rc<BTreeMap<String, String>>, String> {
        let key = (from.to_owned(), to.to_owned());
        if let Some(r) = self.renames.get(&key) {
            return Ok(r.clone());
        }
        let args = [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--name-status",
            "-z",
            "-M",
            "-l20000",
            "--diff-filter=R",
            from,
            to,
        ];
        let out = ok(self.scratch(&args)?, "diff")?;
        let parts: Vec<&str> = out.split_terminator('\0').collect();
        let map: BTreeMap<String, String> = parts
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| (c[1].to_owned(), c[2].to_owned()))
            .collect();
        let map = Rc::new(map);
        self.renames.insert(key, map.clone());
        Ok(map)
    }

    /// Commits in `base..target` that changed a file of the scope, merges left out. The pathspecs
    /// match like [`covers`]; scope entries have no `:` (see [`scope_paths`]).
    fn touched(&self, base: &str, target: &str, scope: &BTreeSet<String>) -> Result<u64, String> {
        let specs: Vec<String> = scope
            .iter()
            .filter(|p| inside(p))
            .flat_map(|p| {
                if p.contains(['*', '?']) {
                    // `[` is a plain character for `covers`, so it has to be one for git too.
                    let p = p.replace('\\', r"\\").replace('[', r"\[");
                    vec![format!(":(glob){p}"), format!(":(glob){p}/**")]
                } else {
                    vec![format!(":(literal){p}")]
                }
            })
            .collect();
        if specs.is_empty() {
            return Ok(0);
        }
        let range = format!("{base}..{target}");
        let mut args = vec!["rev-list", "--count", "--no-merges", &range, "--"];
        args.extend(specs.iter().map(String::as_str));
        let out = ok(self.scratch(&args)?, "rev-list")?;
        out.trim().parse().map_err(|e| format!("git rev-list: {e}"))
    }

    /// For a scope path that neither the target nor the base has: the commit before the last one
    /// that touched it, so that a path that was already stale when the order was written shows too.
    fn before_removal(&self, path: &str, target: &str) -> Result<Option<String>, String> {
        // A pattern has no one history.
        if path.contains(['*', '?']) || !inside(path) {
            return Ok(None);
        }
        let spec = format!(":(literal){path}");
        let args = ["rev-list", "-1", target, "--", &spec];
        let last = ok(self.scratch(&args)?, "rev-list")?;
        if last.trim().is_empty() {
            return Ok(None);
        }
        let parent = format!("{}^", last.trim());
        let r = self.scratch(&["rev-parse", "--verify", "--quiet", &parent])?;
        Ok(r.ok.then(|| text(&r)))
    }

    /// The finding for one path that an order names. `since` is the history the base and the target
    /// share.
    fn path(
        &mut self,
        source: Source,
        path: &str,
        since: Option<&str>,
        target: &str,
    ) -> Result<Option<Finding>, String> {
        if has(&*self.tree(target)?, path) {
            return Ok(None);
        }
        let mut f = Finding::new(Kind::Gone, source);
        f.path = path.to_owned();
        let mut old = None;
        if let Some(since) = since
            && has(&*self.tree(since)?, path)
        {
            old = Some(since.to_owned());
        } else if source == Source::Scope
            && let Some(before) = self.before_removal(path, target)?
            && has(&*self.tree(&before)?, path)
        {
            if since.is_some() {
                f.detail = "already before its base".into();
            }
            old = Some(before);
        }
        let Some(old) = old else {
            // Never there: a file the order is to create looks like this.
            return Ok(None);
        };
        let tree = self.tree(&old)?;
        let files: Vec<&String> = tree.iter().filter(|file| covers(path, file)).collect();
        let renames = self.renames(&old, target)?;
        let moved: Vec<(&str, &str)> = files
            .iter()
            .filter_map(|f| Some((f.as_str(), renames.get(*f)?.as_str())))
            .collect();
        if let Some((to, n)) = destination(path, &moved) {
            // A folder of which only some files went to one place is gone, not renamed.
            let most = n * 2 > files.len();
            if n < files.len() {
                let sep = if f.detail.is_empty() { "" } else { ", " };
                let now = if most {
                    String::new()
                } else {
                    format!(" now in {to}")
                };
                f.detail = format!("{}{sep}{n} of {} files{now}", f.detail, files.len());
            }
            if most {
                (f.kind, f.moved_to) = (Kind::Renamed, Some(to));
            }
        }
        Ok(Some(f))
    }

    /// True when `sha` is on the first parent line of the target: a branch that stands there has no
    /// commits of its own.
    fn on_main_line(&mut self, sha: &str, target: &str) -> Result<bool, String> {
        if self.first_parents.is_none() {
            let args = ["rev-list", "--first-parent", target];
            let out = ok(self.scratch(&args)?, "rev-list")?;
            self.first_parents = Some(out.lines().map(str::to_owned).collect());
        }
        Ok(self.first_parents.as_ref().is_some_and(|s| s.contains(sha)))
    }

    /// `None`: no common history. Git says nothing then; a complaint is a failure. Remembered,
    /// because most orders share their base.
    fn merge_base(&mut self, a: &str, b: &str) -> Result<Option<String>, String> {
        let key = (a.to_owned(), b.to_owned());
        if let Some(found) = self.merge_bases.get(&key) {
            return Ok(found.clone());
        }
        let r = self.scratch(&["merge-base", a, b])?;
        if !r.ok && !r.stderr.is_empty() {
            return Err(format!("git merge-base failed: {}", complaint(&r)));
        }
        let found = r.ok.then(|| text(&r));
        self.merge_bases.insert(key, found.clone());
        Ok(found)
    }

    /// What became of the commit `sha`. `delivered`: the hub holds it as a result.
    fn verdict(
        &mut self,
        sha: &str,
        base: Option<&str>,
        target: &str,
        delivered: bool,
    ) -> Result<Option<Finding>, String> {
        let mut f = Finding::new(Kind::Unknown, Source::Result);
        f.sha = Some(sha.to_owned());
        let Some(common) = self.merge_base(target, sha)? else {
            f.detail = if self.shallow {
                "no common commit in this shallow clone".into()
            } else {
                "no common history with the target".into()
            };
            return Ok(Some(f));
        };
        if !delivered {
            // A branch without commits of its own says nothing about the order.
            if let Some(base) = base
                && self.merge_base(base, sha)?.as_deref() == Some(sha)
            {
                return Ok(None);
            }
            if common == sha && self.on_main_line(sha, target)? {
                return Ok(None);
            }
        }
        if common == sha {
            f.kind = Kind::Merged;
            return Ok(Some(f));
        }
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            target,
            sha,
        ];
        let r = self.scratch(&args)?;
        let out = String::from_utf8_lossy(&r.stdout);
        let mut parts = out.split_terminator('\0');
        // Exit 0 is clean, 1 is a conflict, both start with a tree. Anything else has no tree.
        let Some(tree) = parts.next().filter(|t| is_hex(t)) else {
            f.detail = complaint(&r);
            return Ok(Some(f));
        };
        if r.ok {
            let now = format!("{target}^{{tree}}");
            let now = ok(self.scratch(&["rev-parse", &now])?, "rev-parse")?;
            f.kind = Kind::Applies;
            if now.trim() == tree {
                (f.kind, f.detail) = (Kind::SameChange, "merging it changes nothing".into());
            }
            return Ok(Some(f));
        }
        // Picked and then changed on the same lines conflicts too. Asked only after the merge: a
        // picked change that was reverted merges cleanly and is rightly not "already in".
        let cherry = ok(self.scratch(&["cherry", target, sha])?, "cherry")?;
        if !cherry.is_empty() && cherry.lines().all(|l| l.starts_with('-')) {
            let how = format!("cherry-picked, {} commits", cherry.lines().count());
            (f.kind, f.detail) = (Kind::SameChange, how);
        } else {
            let files: BTreeSet<&str> = parts.collect();
            f.kind = Kind::Conflict;
            f.files = files.into_iter().map(str::to_owned).collect();
        }
        Ok(Some(f))
    }

    /// The findings for one order. `target` and `default_base` are full commit ids.
    pub fn check(
        &mut self,
        order: &Order,
        target: &str,
        remote: &str,
        default_base: Option<&str>,
    ) -> Result<Vec<Finding>, String> {
        let mut out = Vec::new();
        let base = if order.base_sha.is_empty() {
            default_base.map(str::to_owned)
        } else {
            self.find(&order.base_sha, remote)?
        };

        // A sent-back order keeps the result that was turned down: it counts only while it waits.
        let waits = matches!(order.state.as_str(), "delivered" | "landing");
        let name = [&order.result_sha, &order.result_ref]
            .into_iter()
            .find(|n| waits && !n.is_empty())
            .unwrap_or(&order.branch);
        if !name.is_empty() {
            match self.find(name, remote)? {
                Some(sha) => out.extend(self.verdict(&sha, base.as_deref(), target, waits)?),
                // Every order has a branch name from the start, so only a delivery can be missing.
                None if waits => {
                    let mut f = Finding::new(Kind::Missing, Source::Result);
                    f.sha = Some(name.clone());
                    out.push(f);
                }
                None => {}
            }
        }

        // The change is upstream: what the order names may well be gone because of it.
        let landed = |f: &Finding| matches!(f.kind, Kind::Merged | Kind::SameChange);
        if !out.iter().any(landed) {
            // Only history that the target shares can have been removed from it: a target that is
            // behind the base, or beside it, removed nothing of what the base added.
            let since = match &base {
                Some(base) => self.merge_base(base, target)?,
                None => None,
            };
            if !order.base_sha.is_empty() && base.is_none() {
                let mut f = Finding::new(Kind::Missing, Source::Base);
                f.sha = Some(order.base_sha.clone());
                out.push(f);
            } else if base.is_some() && since.is_none() {
                let mut f = Finding::new(Kind::Unknown, Source::Base);
                f.sha = base.clone();
                f.detail = "the base has no common history with the target".into();
                out.push(f);
            }
            let scope = scope_paths(&order.scope);
            for p in &scope {
                out.extend(self.path(Source::Scope, p, since.as_deref(), target)?);
            }
            if let (Some(since), Some(brief)) = (&since, &order.brief) {
                for p in brief_paths(brief).difference(&scope) {
                    out.extend(self.path(Source::Brief, p, Some(since), target)?);
                }
            }
            if let Some(base) = &base {
                let commits = self.touched(base, target, &scope)?;
                if commits > 0 {
                    let mut f = Finding::new(Kind::Touched, Source::Scope);
                    (f.commits, f.sha) = (Some(commits), Some(base.clone()));
                    out.push(f);
                }
            }
        }
        for f in &mut out {
            f.finish(&order.id, &order.state);
        }
        Ok(out)
    }
}

/// Git refuses a pathspec that leaves the repository, and a NUL byte cannot be passed at all.
fn inside(path: &str) -> bool {
    !path.starts_with('/') && !path.contains('\0') && path.split('/').all(|part| part != "..")
}

/// True when a file of the tree is covered by the scope entry.
fn has(tree: &BTreeSet<String>, pat: &str) -> bool {
    if pat.contains(['*', '?']) {
        return tree.iter().any(|f| covers(pat, f));
    }
    let folder = format!("{pat}/");
    tree.contains(pat)
        || tree
            .range(folder.clone()..)
            .next()
            .is_some_and(|f| f.starts_with(&folder))
}

/// Where the renamed files of `path` went, and how many went there: the new name of a file, or for a
/// folder or pattern the folder that took most of them.
fn destination(path: &str, moved: &[(&str, &str)]) -> Option<(String, usize)> {
    let mut to: BTreeMap<&str, usize> = BTreeMap::new();
    for (old, new) in moved {
        let dest = if *old == path {
            new
        } else {
            old.strip_prefix(path)
                .and_then(|rest| new.strip_suffix(rest))
                .unwrap_or_else(|| new.rsplit_once('/').map_or(new, |(dir, _)| dir))
        };
        *to.entry(dest).or_default() += 1;
    }
    to.into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(d, n)| (d.to_owned(), n))
}
