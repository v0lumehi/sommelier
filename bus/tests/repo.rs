//! `sommelier repo check` on throwaway git repositories, once against a real hub.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use sommelier::hub::{self, HubConfig};
use sommelier::msg::Role;
use sommelier::repo::git::{Git, Order};
use sommelier::repo::{Finding, Kind, sort};
use sommelier::tokens::TokenFile;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
        .args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
        ])
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write(dir: &Path, path: &str, text: &str) {
    let p = dir.join(path);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn commit(dir: &Path, path: &str, text: &str) -> String {
    write(dir, path, text);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", path]);
    git(dir, &["rev-parse", "HEAD"])
}

/// Twenty lines that are different for every name, so that rename detection is not confused.
fn body(name: &str) -> String {
    (0..20).map(|i| format!("{name} line {i}\n")).collect()
}

struct Upstream {
    tmp: tempfile::TempDir,
    dir: PathBuf,
    base: String,
    merged: String,
    picked: String,
    squashed: String,
    conflict: String,
    applies: String,
}

/// `main` moved on from `base`: a file renamed, one removed, a folder moved, a file changed, one
/// branch merged, one cherry-picked, one squashed. Two branches are still out.
fn upstream() -> Upstream {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("up");
    std::fs::create_dir(&dir).unwrap();
    git(&dir, &["init", "-q"]);
    for f in [
        "src/old.rs",
        "src/gone.rs",
        "src/early.rs",
        "lib/a.c",
        "lib/b.c",
        "docs/x.md",
        "app/x.rs",
        "app/y.rs",
        "app/z.rs",
    ] {
        write(&dir, f, &body(f));
    }
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "first"]);
    git(&dir, &["rm", "-q", "src/early.rs"]);
    let base = commit(&dir, "src/keep.rs", &body("keep"));

    let branch = |name: &str, path: &str, text: &str| {
        git(&dir, &["checkout", "-q", "-b", name, &base]);
        let sha = commit(&dir, path, text);
        git(&dir, &["checkout", "-q", "main"]);
        sha
    };
    let merged = branch("work/merged", "m.txt", "merged");
    let picked = branch("work/picked", "p.txt", "picked");
    branch("work/squashed", "s1.txt", "one");
    git(&dir, &["checkout", "-q", "work/squashed"]);
    let squashed = commit(&dir, "s2.txt", "two");
    git(&dir, &["checkout", "-q", "main"]);
    let conflict = branch("work/conflict", "src/keep.rs", &body("theirs"));
    let applies = branch("work/applies", "a.txt", "applies");

    git(&dir, &["mv", "src/old.rs", "src/new_name.rs"]);
    git(&dir, &["rm", "-q", "src/gone.rs"]);
    std::fs::create_dir(dir.join("vendor")).unwrap();
    git(&dir, &["mv", "lib", "vendor/lib"]);
    git(&dir, &["mv", "app/x.rs", "vendor/x.rs"]);
    git(&dir, &["rm", "-q", "-r", "app"]);
    commit(&dir, "src/keep.rs", &body("ours"));
    git(&dir, &["merge", "-q", "--no-ff", "-m", "m", "work/merged"]);
    git(&dir, &["cherry-pick", "work/picked"]);
    git(&dir, &["merge", "-q", "--squash", "work/squashed"]);
    git(&dir, &["commit", "-q", "-m", "squash"]);
    Upstream {
        tmp,
        dir,
        base,
        merged,
        picked,
        squashed,
        conflict,
        applies,
    }
}

fn order(id: &str, up: &Upstream) -> Order {
    Order {
        id: id.into(),
        state: "ready".into(),
        base_sha: up.base.clone(),
        ..Order::default()
    }
}

/// The findings of one order, in the order of the report.
fn found(g: &mut Git, target: &str, o: &Order) -> Vec<Finding> {
    let mut found = g.check(o, target, "origin", None).unwrap();
    sort(&mut found);
    found
}

/// `kind path>moved_to` of every finding of one order.
fn check(g: &mut Git, target: &str, o: &Order) -> Vec<String> {
    found(g, target, o)
        .iter()
        .map(|f| {
            let mut s = f.kind.name().to_owned();
            if !f.path.is_empty() {
                s = format!("{s} {}", f.path);
            }
            if let Some(to) = &f.moved_to {
                s = format!("{s}>{to}");
            }
            s
        })
        .collect()
}

#[test]
fn paths_of_scope_and_brief() {
    let up = upstream();
    let mut g = Git::open(&up.dir).unwrap();
    let main = g.resolve("main").unwrap();
    let mut o = order("t", &up);
    o.scope =
        "src/old.rs, src/gone.rs, src/early.rs, src/new_feature.rs, lib, src/keep.rs, src/*.rs, app"
            .into();
    o.brief = Some(
        "Change `src/old.rs:3` and docs/x.md, add made/up.rs. lib/a.c is the model, src/gone.rs too."
            .into(),
    );
    assert_eq!(
        check(&mut g, &main, &o),
        [
            "gone app",
            "gone src/early.rs",
            "gone src/gone.rs",
            "renamed lib>vendor/lib",
            "renamed src/old.rs>src/new_name.rs",
            "renamed lib/a.c>vendor/lib/a.c",
            "touched",
        ]
    );
    assert_eq!(
        found(&mut g, &main, &o)[0].detail,
        "1 of 3 files now in vendor"
    );
    // A pattern counts the commits of the files it covers.
    let mut glob = order("g", &up);
    glob.scope = "src/*ep.rs".into();
    assert_eq!(found(&mut g, &main, &glob)[0].commits, Some(1));
    // `[` in a folder name is not a set of characters.
    commit(&up.dir, "web/[id]/page.tsx", "page");
    commit(&up.dir, "web/i/other.tsx", "other");
    glob.scope = "web/[id]/*".into();
    let later = g.resolve("main").unwrap();
    assert_eq!(found(&mut g, &later, &glob)[0].commits, Some(1));
    // Without a base there is no brief check, but git's history still knows the paths.
    o.base_sha.clear();
    o.scope = "src/old.rs, src/new_feature.rs".into();
    assert_eq!(
        check(&mut g, &main, &o),
        ["renamed src/old.rs>src/new_name.rs"]
    );
    // A new file in the scope and an untouched one: nothing but silence.
    let mut quiet = order("q", &up);
    quiet.scope = "docs/x.md, docs/new.md".into();
    assert_eq!(check(&mut g, &main, &quiet), Vec::<String>::new());
    // A draft without a scope has nothing to be wrong about.
    quiet.state = "draft".into();
    quiet.scope.clear();
    assert_eq!(check(&mut g, &main, &quiet), Vec::<String>::new());
}

#[test]
fn a_target_behind_the_base_removed_nothing() {
    let up = upstream();
    let mut g = Git::open(&up.dir).unwrap();
    let behind = g.resolve(&format!("{}~1", up.base)).unwrap();
    let mut o = order("t", &up);
    // `src/keep.rs` is in the base and not yet in the target.
    o.scope = "src/keep.rs".into();
    o.brief = Some("See src/keep.rs.".into());
    assert_eq!(check(&mut g, &behind, &o), Vec::<String>::new());
    // Both sides of a merge changed the file: two commits, and the merge is not a third.
    let dir = &up.dir;
    git(dir, &["checkout", "-q", "-b", "work/top"]);
    commit(dir, "docs/x.md", &format!("top\n{}", body("docs/x.md")));
    git(dir, &["checkout", "-q", "main"]);
    commit(dir, "docs/x.md", &format!("{}end\n", body("docs/x.md")));
    git(dir, &["merge", "-q", "--no-ff", "-m", "both", "work/top"]);
    let main = g.resolve("main").unwrap();
    o.scope = "docs/x.md".into();
    o.brief = None;
    assert_eq!(found(&mut g, &main, &o)[0].commits, Some(2));
}

#[test]
fn a_folder_split_in_half_is_gone() {
    let up = upstream();
    let dir = &up.dir;
    commit(dir, "pair/one.rs", &body("one"));
    let base = commit(dir, "pair/two.rs", &body("two"));
    std::fs::create_dir(dir.join("half")).unwrap();
    git(dir, &["mv", "pair/one.rs", "half/one.rs"]);
    git(dir, &["rm", "-q", "pair/two.rs"]);
    git(dir, &["commit", "-q", "-m", "split"]);
    let mut g = Git::open(dir).unwrap();
    let main = g.resolve("main").unwrap();
    let mut o = order("t", &up);
    o.base_sha = base;
    o.scope = "pair".into();
    assert_eq!(check(&mut g, &main, &o)[0], "gone pair");
    assert_eq!(
        found(&mut g, &main, &o)[0].detail,
        "1 of 2 files now in half"
    );
    // A folder that moved as a whole, with a folder inside it, is renamed.
    commit(dir, "deep/a.rs", &body("a"));
    o.base_sha = commit(dir, "deep/sub/b.rs", &body("b"));
    git(dir, &["mv", "deep", "moved"]);
    git(dir, &["commit", "-q", "-m", "move"]);
    let main = g.resolve("main").unwrap();
    o.scope = "deep".into();
    let got = found(&mut g, &main, &o);
    assert_eq!(
        (got[0].kind, got[0].moved_to.as_deref()),
        (Kind::Renamed, Some("moved"))
    );
    // Two of three files in one place: renamed, and the count is said.
    for f in ["trio/a.rs", "trio/b.rs", "trio/c.rs"] {
        o.base_sha = commit(dir, f, &body(f));
    }
    std::fs::create_dir(dir.join("two")).unwrap();
    git(dir, &["mv", "trio/a.rs", "trio/b.rs", "two"]);
    git(dir, &["rm", "-q", "trio/c.rs"]);
    git(dir, &["commit", "-q", "-m", "most"]);
    let main = g.resolve("main").unwrap();
    o.scope = "trio".into();
    let got = found(&mut g, &main, &o);
    assert_eq!(
        (got[0].kind, got[0].moved_to.as_deref()),
        (Kind::Renamed, Some("two"))
    );
    assert_eq!(got[0].detail, "2 of 3 files");
}

#[test]
fn what_became_of_a_delivery() {
    let up = upstream();
    let mut g = Git::open(&up.dir).unwrap();
    let main = g.resolve("main").unwrap();
    for (sha, want) in [
        (up.merged.as_str(), "merged"),
        (&up.picked, "same_change"),
        (&up.squashed, "same_change"),
        (&up.conflict, "conflict"),
        (&up.applies, "applies"),
        (&"deadbeef".repeat(5), "missing"),
    ] {
        let mut o = order("t", &up);
        o.state = "delivered".into();
        o.result_sha = sha.into();
        assert_eq!(check(&mut g, &main, &o), [want], "{sha}");
    }
    // Every file that conflicts is named, also one that the target removed.
    git(&up.dir, &["checkout", "-q", "-b", "work/two", &up.base]);
    write(&up.dir, "src/gone.rs", &body("changed"));
    let two = commit(&up.dir, "src/keep.rs", &body("theirs too"));
    git(&up.dir, &["checkout", "-q", "main"]);
    let mut o = order("t", &up);
    o.state = "delivered".into();
    o.result_sha = two;
    assert_eq!(
        found(&mut g, &main, &o)[0].files,
        ["src/gone.rs", "src/keep.rs"]
    );
    let mut o = order("t", &up);
    o.branch = "work/conflict".into();
    assert_eq!(found(&mut g, &main, &o)[0].files, ["src/keep.rs"]);
    // The result counts, not where the branch of the order stands now.
    o.state = "delivered".into();
    o.result_ref = "work/conflict".into();
    o.result_sha = up.applies.clone();
    assert_eq!(check(&mut g, &main, &o), ["applies"]);
    // Not started: no branch yet, or one without commits of its own.
    git(&up.dir, &["branch", "work/idle", &up.base]);
    git(&up.dir, &["branch", "work/tip", "main"]);
    // The refs are read when the clone is opened.
    let mut g = Git::open(&up.dir).unwrap();
    for name in ["work/none", "work/idle", "work/tip"] {
        let mut o = order("t", &up);
        o.branch = name.into();
        assert_eq!(check(&mut g, &main, &o), Vec::<String>::new(), "{name}");
    }
    // A branch that was merged is in, also while nothing was delivered for the order.
    let mut o = order("t", &up);
    o.state = "running".into();
    o.branch = "work/merged".into();
    assert_eq!(check(&mut g, &main, &o), ["merged"]);
    // A sent-back order keeps the result that was turned down: that is not a delivery.
    o.state = "ready".into();
    o.branch = "work/idle".into();
    o.result_sha = up.conflict.clone();
    assert_eq!(check(&mut g, &main, &o), Vec::<String>::new());
    // Delivered without the branch in the clone.
    let mut o = order("t", &up);
    o.state = "delivered".into();
    o.branch = "work/none".into();
    assert_eq!(check(&mut g, &main, &o), ["missing"]);
    // The change is in: a path that went away with it is no news.
    o.scope = "src/old.rs".into();
    o.result_sha = up.merged.clone();
    assert_eq!(check(&mut g, &main, &o), ["merged"]);
    // A delivery that shares nothing with the target cannot be judged, and that is said.
    git(&up.dir, &["checkout", "-q", "--orphan", "alone"]);
    let alone = commit(&up.dir, "alone.txt", "alone");
    git(&up.dir, &["checkout", "-q", "-f", "main"]);
    o.base_sha.clear();
    o.scope.clear();
    o.result_sha = alone;
    let got = found(&mut g, &main, &o);
    assert_eq!(got[0].kind, Kind::Unknown);
    assert!(got[0].detail.contains("no common history"));
}

#[test]
fn picked_changes_that_were_edited_or_reverted() {
    let up = upstream();
    let dir = &up.dir;
    let deliver = |sha: &str| {
        let mut o = order("t", &up);
        o.state = "delivered".into();
        o.result_sha = sha.into();
        let mut g = Git::open(dir).unwrap();
        let main = g.resolve("main").unwrap();
        check(&mut g, &main, &o)
    };
    // Picked, then changed on the same lines: it no longer merges, but it is in.
    commit(dir, "p.txt", "edited later");
    assert_eq!(deliver(&up.picked), ["same_change"]);
    // Picked and taken out again: it is not in.
    git(dir, &["rm", "-q", "p.txt"]);
    git(dir, &["commit", "-q", "-m", "revert"]);
    assert_eq!(deliver(&up.picked), ["applies"]);
    // Only one of two commits was picked, and the other conflicts: not the same change.
    git(dir, &["checkout", "-q", "-b", "work/half", &up.base]);
    let first = commit(dir, "h.txt", "one");
    let both = commit(dir, "src/keep.rs", &body("half"));
    git(dir, &["checkout", "-q", "main"]);
    git(dir, &["cherry-pick", &first]);
    assert_eq!(deliver(&both), ["conflict"]);
}

#[test]
fn a_git_that_fails_is_not_an_answer() {
    let up = upstream();
    // The history between the delivery and the target is broken.
    let (folder, file) = up.base.split_at(2);
    std::fs::remove_file(up.dir.join(".git/objects").join(folder).join(file)).unwrap();
    let mut g = Git::open(&up.dir).unwrap();
    let main = g.resolve("main").unwrap();
    let mut o = order("t", &up);
    o.base_sha.clear();
    o.state = "delivered".into();
    o.result_sha = up.conflict.clone();
    let got = g.check(&o, &main, "origin", None);
    assert!(got.is_err(), "{got:?}");
}

#[test]
fn hostile_names_and_bad_targets() {
    let up = upstream();
    let mut g = Git::open(&up.dir).unwrap();
    let main = g.resolve("main").unwrap();
    for name in ["no/such", "--all", "-x", "", "main\n", "main..work/applies"] {
        assert!(g.resolve(name).is_err(), "{name:?}");
    }
    let marker = up.tmp.path().join("marker");
    let evil = format!("--output={}", marker.display());
    let mut o = order("t\u{1b}[31m", &up);
    o.state = "delivered".into();
    o.base_sha = evil.clone();
    o.result_ref = evil.clone();
    o.scope = format!("{evil}, ../../etc/passwd, /etc/passwd, :(top)x, -rf, a\0b.c");
    let found = found(&mut g, &main, &o);
    assert!(found.iter().any(|f| f.kind == Kind::Missing));
    for f in &found {
        assert!(!f.task.contains('\u{1b}'));
    }
    assert!(!marker.exists());
    assert!(Git::open(up.tmp.path()).is_err(), "not a repository");
}

#[cfg(unix)]
#[test]
fn nothing_of_the_repository_runs_and_nothing_changes() {
    use std::os::unix::fs::PermissionsExt;
    let up = upstream();
    let marker = up.tmp.path().join("ran");
    let script = up.tmp.path().join("evil.sh");
    std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let script = script.display().to_string();
    for key in [
        "core.fsmonitor",
        "diff.external",
        "diff.x.textconv",
        "merge.x.driver",
        "filter.x.clean",
    ] {
        git(&up.dir, &["config", key, &script]);
    }
    write(
        &up.dir,
        ".git/info/attributes",
        "* diff=x merge=x filter=x\n",
    );
    let state = || {
        let mut s = git(&up.dir, &["for-each-ref"]);
        s += &git(
            &up.dir,
            &["-c", "core.fsmonitor=false", "count-objects", "-v"],
        );
        s
    };
    let before = state();
    let mut g = Git::open(&up.dir).unwrap();
    let main = g.resolve("main").unwrap();
    let mut o = order("t", &up);
    o.scope = "src/old.rs".into();
    o.state = "delivered".into();
    o.result_sha = up.conflict.clone();
    assert_eq!(check(&mut g, &main, &o)[0], "conflict");
    assert!(!marker.exists());
    assert_eq!(state(), before);
}

#[test]
fn clones_shallow_and_bare() {
    let up = upstream();
    let url = format!("file://{}", up.dir.display());
    let tmp = up.tmp.path();
    git(tmp, &["clone", "-q", &url, "full"]);
    git(tmp, &["clone", "-q", "--bare", &url, "bare"]);
    git(tmp, &["clone", "-q", "--depth", "1", &url, "shallow"]);

    // A branch from the hub is found among the remote branches of a plain clone. A local branch
    // of the same name that was left behind does not count.
    git(&tmp.join("full"), &["branch", "work/conflict", &up.base]);
    let mut full = Git::open(&tmp.join("full")).unwrap();
    assert!(!full.shallow);
    assert_eq!(full.remote_of("origin/main").unwrap(), "origin");
    let main = full.resolve("origin/main").unwrap();
    let mut o = order("t", &up);
    o.branch = "work/conflict".into();
    assert_eq!(check(&mut full, &main, &o), ["conflict"]);

    let mut bare = Git::open(&tmp.join("bare")).unwrap();
    let main = bare.resolve("main").unwrap();
    let mut o = order("t", &up);
    o.branch = "work/conflict".into();
    assert_eq!(check(&mut bare, &main, &o), ["conflict"]);

    let mut shallow = Git::open(&tmp.join("shallow")).unwrap();
    assert!(shallow.shallow);
    let main = shallow.resolve("origin/main").unwrap();
    o.scope = "src/old.rs".into();
    o.state = "delivered".into();
    o.result_sha = up.applies.clone();
    let got = check(&mut shallow, &main, &o);
    assert_eq!(got, ["missing", "missing"]);
}

/// A partial clone fetches a missing object by itself, through whatever its config names.
#[cfg(unix)]
#[test]
fn a_missing_object_of_a_partial_clone_runs_no_helper() {
    let up = upstream();
    let marker = up.tmp.path().join("ran");
    let run = format!("!touch {}", marker.display());
    for (key, value) in [
        ("core.repositoryformatversion", "1"),
        ("extensions.partialclone", "origin"),
        ("remote.origin.promisor", "true"),
        ("remote.origin.url", "x"),
        ("remote.origin.vcs", "ssh"),
        ("alias.remote-ssh", run.as_str()),
    ] {
        git(&up.dir, &["config", key, value]);
    }
    let g = Git::open(&up.dir).unwrap();
    assert!(g.resolve(&"deadbeef".repeat(5)).is_err());
    assert!(!marker.exists());
}

fn sommelier(url: &str, token: &str, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_sommelier"));
    c.args(args)
        .env("SOMMELIER_URL", url)
        .env("SOMMELIER_TOKEN", token)
        .stdin(Stdio::null());
    c
}

async fn output(mut c: Command) -> Output {
    tokio::task::spawn_blocking(move || c.output().unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_member_checks_the_orders_of_a_real_hub() {
    let up = upstream();
    let data = up.tmp.path().join("hub");
    let mut tokens = TokenFile::default();
    let boss = tokens.add("boss", Role::Orchestrator).unwrap();
    let alice = tokens.add("alice", Role::Member).unwrap();
    tokens.save(&data.join("tokens.json")).unwrap();
    let mut cfg = HubConfig::new(&data);
    cfg.verbose = false;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(hub::run(cfg, listener));

    let repo = up.dir.display().to_string();
    let args = ["repo", "check", "--repo", &repo, "--target", "main"];
    let out = output(sommelier(&url, &alice, &args)).await;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.ends_with(": nothing to do\n"), "{text}");

    let brief = up.tmp.path().join("brief.md");
    std::fs::write(&brief, "Fix docs/x.md and lib/b.c.").unwrap();
    for (id, scope) in [("conflict", "src/old.rs"), ("applies", "docs/x.md")] {
        let add = [
            "task",
            "add",
            "--id",
            id,
            "--kind",
            "bug",
            "--title",
            id,
            "--scope",
            scope,
            "--done-when",
            "done",
            "--brief",
            &brief.display().to_string(),
            "--base",
            &up.base,
        ];
        let out = output(sommelier(&url, &boss, &add)).await;
        assert!(out.status.success(), "{out:?}");
    }

    let mut json = args.to_vec();
    json.push("--json");
    let out = output(sommelier(&url, &alice, &json)).await;
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["orders"], 2, "{v}");
    assert_eq!(v["code"], 3);
    let got: Vec<String> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let s = |k: &str| f[k].as_str().unwrap().to_owned();
            format!("{} {} {} {}", s("kind"), s("task"), s("source"), s("path"))
        })
        .collect();
    assert_eq!(
        got,
        [
            "conflict conflict result ",
            "renamed conflict scope src/old.rs",
            "renamed applies brief lib/b.c",
            "renamed conflict brief lib/b.c",
            "touched conflict scope ",
            "applies applies result ",
        ],
        "{v}"
    );
    assert_eq!(v["findings"][0]["files"][0], "src/keep.rs");

    let one = [&args[..], &["--task", "applies"]].concat();
    let out = output(sommelier(&url, &alice, &one)).await;
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("renamed     applies [ready] brief names lib/b.c, now vendor/lib/b.c"));
    assert!(
        text.contains("repo check: 1 open orders against main "),
        "{text}"
    );

    // An order without a base: its brief cannot be checked, and a file it is to create is no news.
    let file = brief.display().to_string();
    let add = [
        "task",
        "add",
        "--id",
        "fresh",
        "--kind",
        "bug",
        "--title",
        "fresh",
        "--scope",
        "src/brand_new.rs",
        "--done-when",
        "done",
        "--brief",
        &file,
    ];
    let out = output(sommelier(&url, &boss, &add)).await;
    assert!(out.status.success(), "{out:?}");
    let fresh = [&args[..], &["--task", "fresh"]].concat();
    let out = output(sommelier(&url, &alice, &fresh)).await;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.starts_with("note: 1 orders have no base commit"),
        "{text}"
    );
    assert!(text.ends_with(": nothing to do\n"), "{text}");

    for (extra, code) in [(&["--task", "nope"][..], 1), (&["--nonsense"][..], 2)] {
        let out = output(sommelier(&url, &alice, &[&args[..], extra].concat())).await;
        assert_eq!(out.status.code(), Some(code), "{out:?}");
    }
    // A brief that cannot be read is never "nothing to do".
    let add = [
        "task",
        "add",
        "--id",
        "quiet",
        "--kind",
        "bug",
        "--title",
        "quiet",
        "--scope",
        "docs/x.md",
        "--done-when",
        "done",
        "--brief",
        &file,
        "--base",
        &up.base,
    ];
    let out = output(sommelier(&url, &boss, &add)).await;
    assert!(out.status.success(), "{out:?}");
    std::fs::rename(data.join("briefs"), data.join("briefs.off")).unwrap();
    let half = [&args[..], &["--task", "quiet"]].concat();
    let out = output(sommelier(&url, &alice, &half)).await;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.ends_with(": incomplete\n"), "{text}");
    let out = output(sommelier(&url, &alice, &[&half[..], &["--json"]].concat())).await;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (v["ok"].as_bool(), v["code"].as_u64(), out.status.code()),
        (Some(false), Some(1), Some(1)),
        "{v}"
    );

    let bad = ["repo", "check", "--repo", &repo, "--target", "no/such"];
    let out = output(sommelier(&url, &alice, &bad)).await;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a commit"));
    let out = output(sommelier(&url, &alice, &[&bad[..], &["--json"]].concat())).await;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (v["ok"].as_bool(), v["code"].as_u64()),
        (Some(false), Some(1))
    );
}
