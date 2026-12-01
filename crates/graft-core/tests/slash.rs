//! Slash against a real repository with a remote.

mod common;

use std::path::{Path, PathBuf};

use common::sh;
use graft_core::slash::{self, Reason, default_protected};
use graft_core::worktree::{self, Start};
use graft_core::{CancelToken, Git, preview, snapshot};

fn commit(dir: &Path, file: &str, text: &str) {
    common::commit(dir, file, text, file);
}

/// A branch with a commit of its own, merged into main (checked out in
/// `dir`).
fn merged_branch(dir: &Path, name: &str) {
    sh(dir, &["switch", "-q", "-c", name]);
    commit(
        dir,
        &format!("{}.txt", name.replace('/', "-")),
        "done
",
    );
    sh(dir, &["switch", "-q", "main"]);
    sh(dir, &["merge", "-q", "--ff-only", name]);
}

#[test]
fn scan_execute_and_restore() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("remote.git");
    common::init_bare(&remote);
    let main = common::init(&tmp.path().join("app"));
    sh(
        &main,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    commit(&main, "a.txt", "a\n");
    sh(&main, &["push", "-q", "-u", "origin", "main"]);

    // gone: pushed, then deleted on the remote (a merged PR).
    sh(&main, &["switch", "-q", "-c", "pr/done"]);
    commit(&main, "pr.txt", "pr\n");
    sh(&main, &["push", "-q", "-u", "origin", "pr/done"]);
    sh(&main, &["push", "-q", "origin", "--delete", "pr/done"]);
    // never pushed, not merged.
    sh(&main, &["switch", "-q", "-c", "idea", "main"]);
    commit(&main, "idea.txt", "idea\n");
    sh(&main, &["switch", "-q", "main"]);
    // merged into main, in a clean worktree / in a dirty worktree.
    merged_branch(&main, "merged-clean");
    sh(&main, &["branch", "merged-dirty"]);
    sh(&main, &["branch", "release/1"]);
    let git = common::git(&main);
    let clean = tmp.path().join("wt-clean");
    let dirty = tmp.path().join("wt-dirty");
    let gone_folder = tmp.path().join("wt-missing");
    worktree::add(&git, &clean, &Start::Existing("merged-clean".into())).unwrap();
    worktree::add(&git, &dirty, &Start::Existing("merged-dirty".into())).unwrap();
    std::fs::write(dirty.join("a.txt"), "changed\n").unwrap();
    worktree::add(
        &git,
        &gone_folder,
        &Start::NewBranch {
            name: "tmp/missing".into(),
            base: "main".into(),
        },
    )
    .unwrap();
    std::fs::remove_dir_all(&gone_folder).unwrap();

    let plan = slash::scan(&git, &default_protected(), &CancelToken::default(), |_| {}).unwrap();
    assert_eq!(plan.default_branch.as_deref(), Some("main"));
    assert_eq!(plan.fetch_error, None);
    let find = |name: &str| {
        plan.candidates
            .iter()
            .find(|c| c.branch.as_deref() == Some(name))
    };
    assert_eq!(find("pr/done").unwrap().reason, Reason::Gone);
    assert!(find("pr/done").unwrap().suggested);
    let merged = find("merged-clean").unwrap();
    assert_eq!(merged.reason, Reason::Merged);
    let folder = merged.worktree.as_ref().and_then(|p| p.file_name());
    assert_eq!(folder, clean.file_name());
    let idea = find("idea").unwrap();
    assert_eq!(idea.reason, Reason::NeverPushed);
    assert!(!idea.suggested);
    assert!(find("main").is_none());
    assert!(find("release/1").is_none());
    let dirty_one = find("merged-dirty").unwrap();
    assert_eq!(
        (dirty_one.reason, dirty_one.suggested),
        (Reason::Unsaved, false)
    );
    let what = &dirty_one.unsaved.as_ref().unwrap().what;
    assert_eq!(what, "1 file with uncommitted changes");
    assert!(plan.kept.iter().any(|(n, _)| n == "release/1"));
    assert!(
        plan.candidates
            .iter()
            .any(|c| c.reason == Reason::MissingWorktree)
    );

    let chosen: Vec<_> = plan
        .candidates
        .iter()
        .filter(|c| c.suggested)
        .cloned()
        .collect();
    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert!(!clean.exists());
    let snap = snapshot::load(&git).unwrap();
    assert!(snap.branch("pr/done").is_none());
    assert!(snap.branch("merged-clean").is_none());
    assert!(snap.branch("idea").is_some());
    assert!(snap.branch("merged-dirty").is_some());
    assert!(!snap.worktrees.iter().any(|wt| wt.prunable));

    let done = outcome
        .slashed
        .iter()
        .find(|s| s.branch == "pr/done")
        .unwrap();
    slash::restore(&git, done).unwrap();
    assert_eq!(
        snapshot::load(&git)
            .unwrap()
            .branch("pr/done")
            .unwrap()
            .target,
        done.target
    );
}

/// A new worktree for an agent starts at main, so its branch is "merged"
/// until the agent commits: Slash offers it in its own group, unchecked,
/// as removing its folder deletes the ignored files in it, which Recently
/// slashed cannot bring back.
#[test]
fn branches_without_commits_of_their_own_are_offered_unchecked() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(
        &main,
        ".gitignore",
        ".env
",
    );
    let git = common::git(&main);
    let agent = tmp.path().join("agent");
    let start = Start::NewBranch {
        name: "agent/x".into(),
        base: "main".into(),
    };
    worktree::add(&git, &agent, &start).unwrap();
    std::fs::write(
        agent.join(".env"),
        "SECRET=1
",
    )
    .unwrap();
    sh(&main, &["branch", "fresh"]);
    merged_branch(&main, "done");
    // Merged, but its reflog (where it started) is gone: with no worktree
    // to lose, it is still pre-selected.
    merged_branch(&main, "old");
    sh(
        &main,
        &["reflog", "expire", "--expire=now", "refs/heads/old"],
    );
    commit(
        &main,
        "a.txt",
        "main moved on
",
    );

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let find = |name: &str| {
        plan.candidates
            .iter()
            .find(|c| c.branch.as_deref() == Some(name))
    };
    for fresh in ["agent/x", "fresh"] {
        let c = find(fresh).unwrap();
        assert_eq!((c.reason, c.suggested), (Reason::NoCommitsYet, false));
    }
    let at = find("agent/x").unwrap().worktree.clone().unwrap();
    assert!(at.ends_with("agent"), "{at:?}");
    let done = find("done").unwrap();
    assert_eq!((done.reason, done.suggested), (Reason::Merged, true));
    let old = find("old").unwrap();
    assert_eq!((old.reason, old.suggested), (Reason::Merged, true));

    let (chosen, rest): (Vec<_>, Vec<_>) = plan.candidates.into_iter().partition(|c| c.suggested);
    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert!(agent.join(".env").exists());
    assert!(snapshot::load(&git).unwrap().branch("agent/x").is_some());

    // Checked by hand, a new branch goes with its worktree, ignored files
    // and all, and can be restored.
    let outcome = slash::execute(&git, &rest, &CancelToken::default(), |_| {});
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert!(!agent.exists());
    let snap = snapshot::load(&git).unwrap();
    assert!(snap.branch("agent/x").is_none() && snap.branch("fresh").is_none());
    let slashed: Vec<_> = outcome.slashed.iter().map(|s| s.branch.as_str()).collect();
    assert_eq!(slashed, ["agent/x", "fresh"]);
}

/// "No commits of its own" needs to know where a branch started: not
/// after gc dropped the start from its reflog, and not for a branch checked
/// out from its own remote branch.
#[test]
fn only_branches_started_as_new_work_count_as_having_no_commits_yet() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = common::init_bare(&tmp.path().join("remote.git"));
    let main = common::init(&tmp.path().join("app"));
    sh(
        &main,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    commit(&main, "a.txt", "a\n");
    sh(&main, &["push", "-q", "-u", "origin", "main"]);
    let git = common::git(&main);

    // Merged, but gc dropped the reflog entry of its start: the oldest
    // left is its commit, which is also its tip.
    merged_branch(&main, "trimmed");
    sh(&main, &["reflog", "delete", "refs/heads/trimmed@{1}"]);
    // Work pushed by someone else, checked out here (Graft's tracking
    // checkout), then merged into main.
    sh(&main, &["switch", "-q", "-c", "pr"]);
    commit(&main, "pr.txt", "pr\n");
    sh(&main, &["push", "-q", "origin", "pr"]);
    sh(&main, &["switch", "-q", "main"]);
    sh(&main, &["branch", "-q", "-D", "pr"]);
    graft_core::refs::switch_tracking(&git, "pr", "origin/pr").unwrap();
    sh(&main, &["switch", "-q", "main"]);
    sh(&main, &["merge", "-q", "--ff-only", "origin/pr"]);
    // A new agent worktree from the remote's main, tracking it (git's
    // default for a remote start): still new work.
    let agent = tmp.path().join("agent");
    sh(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent/y",
            agent.to_str().unwrap(),
            "origin/main",
        ],
    );
    sh(&main, &["push", "-q", "origin", "main"]);
    sh(&main, &["fetch", "-q", "origin"]);

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let find = |name: &str| {
        plan.candidates
            .iter()
            .find(|c| c.branch.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("{name}: {plan:?}"))
    };
    for name in ["trimmed", "pr"] {
        let c = find(name);
        assert_eq!((c.reason, c.suggested), (Reason::Merged, true), "{name}");
    }
    let c = find("agent/y");
    assert_eq!((c.reason, c.suggested), (Reason::NoCommitsYet, false));
}

/// Ignored build output (node_modules, target…) nested deeper than Windows'
/// old 260-character limit.
fn deep_ignored_files(worktree: &Path) {
    let mut dir = worktree.join("node_modules");
    while dir.as_os_str().len() < 320 {
        dir = dir.join("a-rather-long-package-name");
    }
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("index.js"), "module.exports = 1;\n").unwrap();
}

fn repo_with_merged_branch(tmp: &Path) -> (Git, std::path::PathBuf) {
    let main = common::init(&tmp.join("app"));
    commit(&main, ".gitignore", "node_modules/\n");
    merged_branch(&main, "merged-deep");
    let git = common::git(&main);
    let wt = tmp.join("wt-deep");
    worktree::add(&git, &wt, &Start::Existing("merged-deep".into())).unwrap();
    deep_ignored_files(&wt);
    (git, wt)
}

#[test]
fn worktrees_with_very_long_paths_are_slashed() {
    let tmp = tempfile::tempdir().unwrap();
    let (git, wt) = repo_with_merged_branch(tmp.path());

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let chosen: Vec<_> = plan
        .candidates
        .into_iter()
        .filter(|c| c.branch.as_deref() == Some("merged-deep"))
        .collect();
    assert_eq!(chosen.len(), 1);
    assert!(chosen[0].worktree.is_some());

    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(outcome.worktrees_removed, 1);
    assert_eq!(outcome.slashed.len(), 1);
    assert!(!wt.exists());
}

#[test]
fn a_worktree_that_cannot_be_removed_keeps_its_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let (git, wt) = repo_with_merged_branch(tmp.path());
    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let chosen: Vec<_> = plan
        .candidates
        .into_iter()
        .filter(|c| c.branch.as_deref() == Some("merged-deep"))
        .collect();
    // Changed after the plan was made, so removing it fails.
    std::fs::write(wt.join("notes.txt"), "not committed\n").unwrap();
    let mut lines = Vec::new();
    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |p| {
        lines.push(p.line);
    });
    assert_eq!(outcome.worktrees_removed, 0);
    assert_eq!(outcome.errors.len(), 1, "{:?}", outcome.errors);
    // Its branch stays with it, and the progress says so.
    assert!(outcome.slashed.is_empty());
    assert_eq!(
        lines.last().unwrap(),
        "Keeping branch merged-deep: its worktree is still there (2 of 2)"
    );
    assert!(wt.join("notes.txt").exists());
    let branches = git.read(["branch", "--list", "merged-deep"]).unwrap();
    assert!(branches.contains("merged-deep"));
}

fn repo_with_merged_branches(tmp: &Path, count: usize) -> (Git, Vec<slash::Candidate>) {
    let main = common::init(&tmp.join("app"));
    commit(&main, "a.txt", "a\n");
    for i in 0..count {
        merged_branch(&main, &format!("done/{i}"));
    }
    let git = common::git(&main);
    let snap = snapshot::load(&git).unwrap();
    let mut chosen = slash::plan(&git, &snap, &default_protected())
        .unwrap()
        .candidates;
    chosen.sort_by(|a, b| a.branch.cmp(&b.branch));
    assert_eq!(chosen.len(), count);
    (git, chosen)
}

#[test]
fn every_step_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let (git, chosen) = repo_with_merged_branches(tmp.path(), 5);
    let mut lines = Vec::new();
    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |p| {
        lines.push((p.line, p.fraction));
    });
    assert_eq!(outcome.slashed.len(), 5);
    assert!(!outcome.cancelled);
    assert_eq!(lines.len(), 5);
    assert_eq!(
        lines[0],
        ("Deleting branch done/0 (1 of 5)".to_owned(), Some(0.0))
    );
    assert_eq!(
        lines[4],
        ("Deleting branch done/4 (5 of 5)".to_owned(), Some(0.8))
    );
}

#[test]
fn cancelling_stops_after_the_current_step() {
    let tmp = tempfile::tempdir().unwrap();
    let (git, chosen) = repo_with_merged_branches(tmp.path(), 5);
    let cancel = CancelToken::default();
    let mut steps = 0;
    let outcome = slash::execute(&git, &chosen, &cancel, |_| {
        steps += 1;
        if steps == 2 {
            cancel.cancel();
        }
    });
    // The step that was running finishes; nothing after it starts.
    assert!(outcome.cancelled);
    assert_eq!(outcome.slashed.len(), 2);
    let left = git.read(["branch", "--list", "done/*"]).unwrap();
    assert_eq!(left.lines().count(), 3);
}

#[test]
fn branches_that_moved_since_the_scan_are_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let (git, wt) = repo_with_merged_branch(tmp.path());
    let main = git.read(["rev-parse", "--show-toplevel"]).unwrap();
    let main = Path::new(main.trim());
    merged_branch(main, "done/plain");
    sh(main, &["config", "branch.done/gone.remote", "origin"]);
    merged_branch(main, "done/gone");
    let snap = snapshot::load(&git).unwrap();
    let chosen = slash::plan(&git, &snap, &default_protected())
        .unwrap()
        .candidates;
    assert_eq!(chosen.len(), 3);

    // An agent commits in the worktree and on the plain branch meanwhile.
    commit(&wt, "agent.txt", "work\n");
    sh(main, &["switch", "-q", "done/plain"]);
    commit(main, "agent2.txt", "more work\n");
    sh(main, &["switch", "-q", "main"]);
    let moved_to = git.read(["rev-parse", "done/plain"]).unwrap();

    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 2, "{:?}", outcome.errors);
    assert!(
        outcome
            .errors
            .iter()
            .all(|e| e.contains("moved since the scan")),
        "{:?}",
        outcome.errors
    );
    assert_eq!(outcome.worktrees_removed, 0);
    assert!(wt.join("agent.txt").exists());
    assert_eq!(git.read(["rev-parse", "done/plain"]).unwrap(), moved_to);
    // The one that did not move goes, settings and all.
    let slashed: Vec<_> = outcome.slashed.iter().map(|s| s.branch.as_str()).collect();
    assert_eq!(slashed, ["done/gone"]);
    assert!(
        git.read(["branch", "--list", "done/gone"])
            .unwrap()
            .is_empty()
    );
    let settings = std::fs::read_to_string(main.join(".git/config")).unwrap();
    assert!(!settings.contains("done/gone"), "{settings}");
}

/// During a preview the main folder is detached, but Restore main goes back
/// to its branch: Slash keeps that branch, like any checked-out one.
#[test]
fn the_branch_main_returns_to_after_a_preview_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    sh(&main, &["switch", "-q", "-c", "topic"]);
    let git = common::git(&main);
    let agent = tmp.path().join("agent");
    let start = Start::NewBranch {
        name: "agent/x".into(),
        base: "main".into(),
    };
    worktree::add(&git, &agent, &start).unwrap();
    std::fs::write(agent.join("b.txt"), "b\n").unwrap();
    preview::start(&git, &git.at(&agent)).unwrap();

    let snap = snapshot::load(&git).unwrap();
    assert!(snap.preview.is_some());
    assert_eq!(snap.main_worktree().unwrap().branch, None);
    assert_eq!(snap.main_branch(), Some("topic"));
    assert!(snap.worktree_for_branch("topic").unwrap().is_main);
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let topic = Some("topic");
    assert!(plan.candidates.iter().all(|c| c.branch.as_deref() != topic));
    assert!(plan.kept.iter().any(|(branch, _)| branch == "topic"));
    preview::restore_main(&git).unwrap();
    assert_eq!(sh(&main, &["symbolic-ref", "--short", "HEAD"]), "topic");
}

/// While a rebase stops, git sees the worktree detached, but the rebase
/// ends on its branch: Slash keeps that branch, in the main folder and in
/// a linked worktree, even when the scan's plan is out of date.
#[test]
fn a_branch_being_rebased_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    for branch in ["fix", "feat"] {
        sh(&main, &["branch", branch]);
        // Its upstream was deleted (a merged PR): Slash would suggest it.
        sh(&main, &["config", &format!("branch.{branch}.remote"), "."]);
        let merge = format!("refs/heads/gone/{branch}");
        sh(
            &main,
            &["config", &format!("branch.{branch}.merge"), &merge],
        );
    }
    commit(&main, "a.txt", "main\n");
    let git = common::git(&main);
    let feat = tmp.path().join("feat");
    worktree::add(&git, &feat, &Start::Existing("feat".into())).unwrap();
    sh(&main, &["switch", "-q", "fix"]);
    for dir in [&main, &feat] {
        commit(dir, "a.txt", "mine\n");
        let rebase = common::try_sh(dir, &["rebase", "main"]);
        assert!(!rebase.status.success(), "the rebase must stop");
    }

    let snap = snapshot::load(&git).unwrap();
    assert_eq!(snap.main_branch(), Some("fix"));
    assert!(!snap.worktree_for_branch("feat").unwrap().is_main);
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    // The main folder's branch is kept; the linked worktree's is offered
    // only one by one, as uncommitted work.
    let fix = Some("fix");
    assert!(plan.candidates.iter().all(|c| c.branch.as_deref() != fix));
    assert!(plan.kept.iter().any(|(b, _)| b == "fix"), "{plan:?}");
    let feat = plan
        .candidates
        .iter()
        .find(|c| c.branch.as_deref() == Some("feat"))
        .unwrap();
    assert_eq!((feat.reason, feat.suggested), (Reason::Unsaved, false));

    // Chosen anyway (a plan from before the rebase): still kept.
    let chosen: Vec<_> = ["fix", "feat"]
        .map(|branch| slash::Candidate {
            reason: Reason::Gone,
            branch: Some(branch.to_owned()),
            target: Some(snap.branch(branch).unwrap().target),
            worktree: None,
            suggested: true,
            unsaved: None,
        })
        .into();
    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert!(outcome.slashed.is_empty(), "{:?}", outcome.slashed);
    assert_eq!(outcome.errors.len(), 2, "{:?}", outcome.errors);
    assert!(
        outcome.errors.iter().all(|e| e.contains("rebasing it")),
        "{:?}",
        outcome.errors
    );
    let after = snapshot::load(&git).unwrap();
    assert!(after.branch("fix").is_some() && after.branch("feat").is_some());
}

/// Worktrees with uncommitted work (changes, an unfinished rebase) are
/// offered unchecked, and go with their branch when checked. One that
/// changed after the scan stays, with its branch: Slash never throws away
/// work the user did not see.
#[test]
fn uncommitted_work_goes_only_as_it_was_seen() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let git = common::git(&main);
    let mut folders = Vec::new();
    for name in ["dirty", "busy", "rebasing"] {
        let folder = tmp.path().join(name);
        let start = Start::NewBranch {
            name: name.into(),
            base: "main".into(),
        };
        worktree::add(&git, &folder, &start).unwrap();
        folders.push(folder);
    }
    // Merged into main (a commit of its own), then edited again.
    for folder in &folders[..2] {
        commit(folder, "own.txt", "mine\n");
        let name = folder.file_name().unwrap().to_str().unwrap();
        sh(&main, &["merge", "-q", "--no-edit", name]);
        std::fs::write(folder.join("a.txt"), "edited\n").unwrap();
        std::fs::write(folder.join("new.txt"), "new\n").unwrap();
    }
    // A rebase that stopped on a conflict, never pushed.
    let rebasing = &folders[2];
    commit(rebasing, "a.txt", "rebasing\n");
    commit(&main, "a.txt", "main moved\n");
    let rebase = common::try_sh(rebasing, &["rebase", "main"]);
    assert!(!rebase.status.success(), "the rebase must stop");

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let find = |name: &str| {
        plan.candidates
            .iter()
            .find(|c| c.branch.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("{name}: {plan:?}"))
            .clone()
    };
    for name in ["dirty", "busy", "rebasing"] {
        let c = find(name);
        assert_eq!((c.reason, c.suggested), (Reason::Unsaved, false), "{name}");
        assert!(!c.reason.checks_together());
    }
    assert_eq!(
        find("dirty").unsaved.unwrap().what,
        "2 files with uncommitted changes"
    );
    let what = find("rebasing").unsaved.unwrap().what;
    assert!(what.starts_with("an unfinished rebase"), "{what}");

    // "busy" is still being worked on after the scan.
    std::fs::write(folders[1].join("new.txt"), "more\n").unwrap();
    let chosen: Vec<_> = ["dirty", "busy", "rebasing"].map(find).into();
    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 1, "{:?}", outcome.errors);
    assert!(outcome.errors[0].contains("changed since the scan"));
    let slashed: Vec<_> = outcome.slashed.iter().map(|s| s.branch.as_str()).collect();
    assert_eq!(slashed, ["dirty", "rebasing"]);
    assert!(!folders[0].exists() && !folders[2].exists());
    assert_eq!(
        std::fs::read_to_string(folders[1].join("new.txt")).unwrap(),
        "more\n"
    );
    let after = snapshot::load(&git).unwrap();
    assert!(after.branch("busy").is_some());
    assert!(after.branch("dirty").is_none() && after.branch("rebasing").is_none());
}

/// The candidate for `name` in `plan`.
fn candidate(plan: &slash::Plan, name: &str) -> slash::Candidate {
    plan.candidates
        .iter()
        .find(|c| c.branch.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("{name}: {plan:?}"))
        .clone()
}

/// New worktrees `names` in `tmp`, each with a commit of its own merged
/// into `main`.
fn merged_worktrees(tmp: &Path, git: &Git, main: &Path, names: &[&str]) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    for name in names {
        let folder = tmp.join(name);
        let start = Start::NewBranch {
            name: (*name).into(),
            base: "main".into(),
        };
        worktree::add(git, &folder, &start).unwrap();
        commit(&folder, &format!("{name}.txt"), "mine\n");
        sh(main, &["merge", "-q", "--no-edit", name]);
        folders.push(folder);
    }
    folders
}

/// Ignore `pattern` in every worktree of the repository at `main`.
fn ignore(main: &Path, pattern: &str) {
    let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let info = Path::new(&sh(main, &common)).join("info");
    std::fs::create_dir_all(&info).unwrap();
    let file = info.join("exclude");
    let mut text = std::fs::read_to_string(&file).unwrap_or_default();
    text.push_str(pattern);
    text.push('\n');
    std::fs::write(file, text).unwrap();
}

/// A commit in `dir` with HEAD's tree on top of `parent`: merging it
/// changes no file.
fn empty_commit(dir: &Path, parent: &str) -> String {
    let tree = sh(dir, &["rev-parse", "HEAD^{tree}"]);
    sh(dir, &["commit-tree", &tree, "-p", parent, "-m", "empty"])
}

/// Changes after the scan that leave every file's size and time alone
/// still keep the worktree: another branch checked out, other content
/// staged, and (in a clean worktree) a merge that was started. A clean
/// worktree whose folder was deleted since still goes.
#[test]
fn quiet_changes_after_the_scan_keep_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let git = common::git(&main);
    let names = ["switched", "restaged", "merging", "vanished"];
    let folders = merged_worktrees(tmp.path(), &git, &main, &names);
    let [switched, restaged, merging, vanished] = &folders[..] else {
        unreachable!()
    };
    std::fs::write(switched.join("new.txt"), "new\n").unwrap();
    // a.txt: one version staged, another in the folder.
    std::fs::write(restaged.join("a.txt"), "staged\n").unwrap();
    sh(restaged, &["add", "a.txt"]);
    std::fs::write(restaged.join("a.txt"), "in the folder\n").unwrap();

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let chosen: Vec<_> = names.map(|name| candidate(&plan, name)).into();
    assert_eq!(chosen[2].reason, Reason::Merged, "clean at the scan");

    sh(switched, &["switch", "-q", "-c", "other"]);
    let other = tmp.path().join("other.txt");
    std::fs::write(&other, "other\n").unwrap();
    let blob = sh(restaged, &["hash-object", "-w", other.to_str().unwrap()]);
    let entry = format!("100644,{blob},a.txt");
    sh(restaged, &["update-index", "--cacheinfo", &entry]);
    let empty = empty_commit(merging, "HEAD");
    sh(merging, &["merge", "-q", "--no-ff", "--no-commit", &empty]);
    std::fs::remove_dir_all(vanished).unwrap();

    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 3, "{:?}", outcome.errors);
    let slashed: Vec<_> = outcome.slashed.iter().map(|s| s.branch.as_str()).collect();
    assert_eq!(slashed, ["vanished"]);
    assert!(folders[..3].iter().all(|f| f.exists()));
    let after = snapshot::load(&git).unwrap();
    assert!(names[..3].iter().all(|name| after.branch(name).is_some()));
}

/// More changes the worktree's status and file times don't show: a file
/// rewritten to the same size with its old time, a longer merge message,
/// a merge started over with another commit and the same message, and (in
/// a clean worktree) another branch checked out. A worktree switched to
/// another branch while the scan ran is kept, not offered.
#[test]
fn hidden_changes_after_the_scan_keep_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let git = common::git(&main);
    let names = ["rewritten", "messaging", "remerging", "moved-on", "raced"];
    let folders = merged_worktrees(tmp.path(), &git, &main, &names);
    let [rewritten, messaging, remerging, moved_on, raced] = &folders[..] else {
        unreachable!()
    };
    std::fs::write(rewritten.join("same.txt"), "aaaa\n").unwrap();
    let empty = empty_commit(messaging, "HEAD");
    sh(
        messaging,
        &["merge", "-q", "--no-ff", "--no-commit", &empty],
    );
    let first = empty_commit(remerging, "HEAD");
    let waiting = ["merge", "-q", "--no-ff", "--no-commit", "-m", "Waiting"];
    sh(remerging, &[&waiting[..], &[first.as_str()]].concat());
    std::fs::write(raced.join("wip.txt"), "wip\n").unwrap();

    let snap = snapshot::load(&git).unwrap();
    // Between the snapshot and the scan's own read of it.
    sh(raced, &["switch", "-q", "-c", "release/1"]);
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    assert!(
        plan.kept
            .iter()
            .any(|(n, why)| n == "raced" && why.contains("changed during the scan")),
        "{plan:?}"
    );
    let chosen: Vec<_> = names[..4]
        .iter()
        .map(|name| candidate(&plan, name))
        .collect();
    assert_eq!(chosen[3].reason, Reason::Merged, "clean at the scan");

    let same = rewritten.join("same.txt");
    let time = std::fs::metadata(&same).unwrap().modified().unwrap();
    std::fs::write(&same, "bbbb\n").unwrap();
    let file = std::fs::File::options().write(true).open(&same).unwrap();
    file.set_modified(time).unwrap();
    drop(file);
    let git_dir = sh(messaging, &["rev-parse", "--absolute-git-dir"]);
    let message = Path::new(&git_dir).join("MERGE_MSG");
    let mut text = std::fs::read_to_string(&message).unwrap();
    text.push_str("Why this merge waits.\n");
    std::fs::write(&message, text).unwrap();
    sh(remerging, &["merge", "--abort"]);
    let second = empty_commit(remerging, &first);
    sh(remerging, &[&waiting[..], &[second.as_str()]].concat());
    sh(moved_on, &["switch", "-q", "-c", "moved-on-2"]);

    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 4, "{:?}", outcome.errors);
    assert!(outcome.slashed.is_empty());
    assert!(folders.iter().all(|f| f.exists()));
    let after = snapshot::load(&git).unwrap();
    assert!(names.iter().all(|name| after.branch(name).is_some()));
}

/// A cherry-pick or revert of several commits that stopped, was committed
/// by hand and not continued is still unfinished: it is not a clean
/// worktree "Check all" may take. The row also says the branch was never
/// pushed.
#[test]
fn a_cherry_pick_or_revert_left_halfway_is_unfinished_work() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    sh(&main, &["switch", "-q", "-c", "source"]);
    commit(&main, "a.txt", "from source\n");
    commit(&main, "b.txt", "b\n");
    sh(&main, &["switch", "-q", "main"]);
    let git = common::git(&main);
    let new = |name: &str| {
        let folder = tmp.path().join(name);
        let start = Start::NewBranch {
            name: name.into(),
            base: "main".into(),
        };
        worktree::add(&git, &folder, &start).unwrap();
        folder
    };
    let picking = new("picking");
    commit(&picking, "a.txt", "mine\n");
    let pick = common::try_sh(&picking, &["cherry-pick", "main..source"]);
    assert!(!pick.status.success(), "the first pick must stop");
    let reverting = new("reverting");
    commit(&reverting, "a.txt", "one\n");
    let one = sh(&reverting, &["rev-parse", "HEAD"]);
    commit(&reverting, "b.txt", "b\n");
    let two = sh(&reverting, &["rev-parse", "HEAD"]);
    commit(&reverting, "a.txt", "three\n");
    let revert = common::try_sh(&reverting, &["revert", "--no-edit", &one, &two]);
    assert!(!revert.status.success(), "the first revert must stop");
    for folder in [&picking, &reverting] {
        std::fs::write(folder.join("a.txt"), "resolved\n").unwrap();
        sh(folder, &["add", "a.txt"]);
        sh(folder, &["commit", "-q", "--no-edit"]);
    }

    let kind = |folder: &Path| graft_core::repo::in_progress(folder).map(|op| op.kind);
    assert_eq!(kind(&picking), Some(graft_core::Operation::CherryPick));
    assert_eq!(kind(&reverting), Some(graft_core::Operation::Revert));
    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    for (name, what) in [
        ("picking", "an unfinished cherry-pick"),
        ("reverting", "an unfinished revert"),
    ] {
        let c = candidate(&plan, name);
        assert_eq!((c.reason, c.suggested), (Reason::Unsaved, false));
        let unsaved = c.unsaved.unwrap();
        assert_eq!(unsaved.what, what);
        assert!(unsaved.never_pushed, "{name}");
    }
}

/// A worktree that holds another git repository is kept: a clone made in
/// its folder, or a submodule (whose history git keeps with the worktree)
/// with a commit of its own that is nowhere else.
#[test]
fn worktrees_holding_another_repository_are_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let lib = common::init(&tmp.path().join("lib"));
    commit(&lib, "l.txt", "lib\n");
    let git = common::git(&main);
    let names = ["cloned", "with-lib"];
    let folders = merged_worktrees(tmp.path(), &git, &main, &names);
    let [cloned, with_lib] = &folders[..] else {
        unreachable!()
    };
    std::fs::write(cloned.join("a.txt"), "edited\n").unwrap();
    let inner = common::init(&cloned.join("dep"));
    commit(&inner, "fix.txt", "fixed\n");
    let url = lib.to_str().unwrap();
    let add = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
    sh(with_lib, &[&add[..], &[url, "lib"]].concat());
    sh(with_lib, &["commit", "-q", "-m", "lib"]);
    commit(&with_lib.join("lib"), "local.txt", "only here\n");
    sh(with_lib, &["commit", "-q", "-am", "lib moved"]);
    std::fs::write(with_lib.join("a.txt"), "edited\n").unwrap();
    // Ones git's status doesn't show: a repository in an ignored folder
    // (in a clean and a changed worktree), and one added as a folder.
    ignore(&main, "tmp/");
    // And a submodule switched off: its history stays in the git dir.
    // And ones git's own walk skips: a repository started in a folder with
    // tracked files, and a bare one (a local remote) in an ignored folder.
    let more = [
        "ignored-clone",
        "dirty-ignored",
        "embedded",
        "parked-lib",
        "initd",
        "bare",
        "bare-top",
    ];
    let folders = merged_worktrees(tmp.path(), &git, &main, &more);
    let [
        ignored_clone,
        dirty_ignored,
        embedded,
        parked,
        initd,
        bare,
        bare_top,
    ] = &folders[..]
    else {
        unreachable!()
    };
    commit(initd, "lib/x/a.txt", "tracked\n");
    let inner = common::init(&initd.join("lib").join("x"));
    commit(&inner, "own.txt", "only here\n");
    let remote = bare.join("tmp").join("remote.git");
    common::init_bare(&remote);
    common::init_bare(&bare_top.join("mirror.git"));
    sh(parked, &[&add[..], &[url, "lib"]].concat());
    sh(parked, &["commit", "-q", "-m", "lib"]);
    sh(parked, &["submodule", "deinit", "-q", "-f", "lib"]);
    for folder in [ignored_clone, dirty_ignored] {
        let inner = common::init(&folder.join("tmp").join("other"));
        commit(&inner, "fix.txt", "only here\n");
    }
    std::fs::write(dirty_ignored.join("a.txt"), "edited\n").unwrap();
    let inner = common::init(&embedded.join("vendor"));
    commit(&inner, "v.txt", "only here\n");
    sh(embedded, &["add", "vendor"]);
    sh(embedded, &["commit", "-q", "-m", "vendor"]);

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    for name in names.iter().chain(&more) {
        assert!(
            plan.kept
                .iter()
                .any(|(n, why)| n == name && why.contains("another git repository")),
            "{name}: {plan:?}"
        );
    }
}

/// A changed file Slash can't read keeps its worktree: it can't tell
/// whether the file changes before the removal.
#[cfg(windows)]
#[test]
fn a_file_slash_cannot_read_keeps_the_worktree() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let git = common::git(&main);
    let folders = merged_worktrees(tmp.path(), &git, &main, &["busy"]);
    let file = folders[0].join("db.lock");
    std::fs::write(&file, "in use\n").unwrap();
    // Held open with no sharing, as a running program may.
    let held = std::fs::File::options()
        .read(true)
        .share_mode(0)
        .open(&file)
        .unwrap();

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    drop(held);
    assert!(
        plan.kept
            .iter()
            .any(|(n, why)| n == "busy" && why.contains("could not be read")),
        "{plan:?}"
    );
}

/// A worktree with another worktree inside its folder (an agent's, in an
/// ignored folder) is kept: removing it would take the inner one and its
/// uncommitted work. One that gets such a worktree after the scan is
/// kept too.
#[test]
fn a_worktree_with_another_inside_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    ignore(&main, ".claude/");
    let git = common::git(&main);
    let names = ["outer-clean", "outer-dirty", "outer-later"];
    let folders = merged_worktrees(tmp.path(), &git, &main, &names);
    std::fs::write(folders[1].join("a.txt"), "edited\n").unwrap();
    let inner = |outer: &Path, name: &str| {
        let folder = outer.join(".claude").join("worktrees").join(name);
        let start = Start::NewBranch {
            name: name.into(),
            base: "main".into(),
        };
        worktree::add(&git, &folder, &start).unwrap();
        std::fs::write(folder.join("wip.txt"), "wip\n").unwrap();
        folder
    };
    inner(&folders[0], "agent-1");
    inner(&folders[1], "agent-2");

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    for name in &names[..2] {
        assert!(
            plan.kept
                .iter()
                .any(|(n, why)| n == name && why.contains("another worktree is inside")),
            "{name}: {plan:?}"
        );
    }
    let later = candidate(&plan, "outer-later");
    let agent = inner(&folders[2], "agent-3");

    let outcome = slash::execute(&git, &[later], &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 1, "{:?}", outcome.errors);
    assert!(outcome.errors[0].contains("another worktree is inside"));
    assert!(agent.join("wip.txt").exists());
    assert!(
        snapshot::load(&git)
            .unwrap()
            .branch("outer-later")
            .is_some()
    );
}

/// A submodule set up after the scan (`git submodule update --init`)
/// leaves the worktree's status alone, but removing the worktree would
/// take the submodule's history: it is kept.
#[test]
fn a_submodule_set_up_after_the_scan_keeps_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let lib = common::init(&tmp.path().join("lib"));
    commit(&lib, "l.txt", "lib\n");
    let file = ["-c", "protocol.file.allow=always"];
    sh(
        &main,
        &[
            &file[..],
            &["submodule", "add", "-q", lib.to_str().unwrap(), "lib"],
        ]
        .concat(),
    );
    sh(&main, &["commit", "-q", "-m", "lib"]);
    let git = common::git(&main);
    let folders = merged_worktrees(tmp.path(), &git, &main, &["late-lib"]);
    let folder = &folders[0];
    std::fs::write(folder.join("a.txt"), "edited\n").unwrap();

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let chosen = candidate(&plan, "late-lib");
    assert_eq!(chosen.reason, Reason::Unsaved);
    sh(
        folder,
        &[&file[..], &["submodule", "update", "-q", "--init"]].concat(),
    );

    let outcome = slash::execute(&git, &[chosen], &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 1, "{:?}", outcome.errors);
    assert!(folder.join("lib").join("l.txt").exists());
}

/// A merge started with `--autostash` keeps the user's changes aside
/// until it ends. Aborted after the scan, the changes edited and the same
/// merge started again, only that stash differs: the worktree is kept.
#[test]
fn a_merge_restarted_with_other_stashed_changes_keeps_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let git = common::git(&main);
    let folders = merged_worktrees(tmp.path(), &git, &main, &["stashing"]);
    let folder = &folders[0];
    let empty = empty_commit(folder, "HEAD");
    let merge = [
        "merge",
        "-q",
        "--no-ff",
        "--no-commit",
        "--autostash",
        "-m",
        "Waiting",
        &empty,
    ];
    std::fs::write(folder.join("a.txt"), "first try\n").unwrap();
    sh(folder, &merge);

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let chosen = candidate(&plan, "stashing");
    assert_eq!(chosen.reason, Reason::Unsaved);
    let what = &chosen.unsaved.as_ref().unwrap().what;
    assert_eq!(what, "an unfinished merge and changes it put aside");
    sh(folder, &["merge", "--abort"]);
    std::fs::write(folder.join("a.txt"), "second try, longer\n").unwrap();
    sh(folder, &merge);

    let outcome = slash::execute(&git, &[chosen], &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 1, "{:?}", outcome.errors);
    sh(folder, &["merge", "--abort"]);
    let text = std::fs::read_to_string(folder.join("a.txt")).unwrap();
    assert_eq!(text.replace('\r', ""), "second try, longer\n");
}

/// A repository cloned into an ignored folder after the scan leaves git's
/// status alone, but `git worktree remove` would delete it, even in a
/// clean worktree: the worktree is kept.
#[test]
fn a_repository_cloned_after_the_scan_keeps_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    ignore(&main, "tmp/");
    let git = common::git(&main);
    let names = ["clean-late", "dirty-late"];
    let folders = merged_worktrees(tmp.path(), &git, &main, &names);
    std::fs::write(folders[1].join("a.txt"), "edited\n").unwrap();

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let chosen: Vec<_> = names.map(|name| candidate(&plan, name)).into();
    assert_eq!(chosen[0].reason, Reason::Merged);
    assert_eq!(chosen[1].reason, Reason::Unsaved);
    for folder in &folders {
        let inner = common::init(&folder.join("tmp").join("other"));
        commit(&inner, "fix.txt", "only here\n");
    }

    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 2, "{:?}", outcome.errors);
    assert!(
        outcome
            .errors
            .iter()
            .all(|e| e.contains("holds another git repository")),
        "{:?}",
        outcome.errors
    );
    for folder in &folders {
        assert!(folder.join("tmp/other/fix.txt").exists());
    }
}

/// Edits to files git is told to skip (`--skip-worktree`, as for a local
/// config, or `--assume-unchanged`) don't show in git's status, and
/// `git worktree remove` deletes them: such a worktree is kept, also when
/// the edit comes after the scan. A flagged file that was not edited
/// keeps nothing.
#[test]
fn edits_git_is_told_to_skip_keep_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let git = common::git(&main);
    let names = ["local-config", "assumed", "flagged-only", "edited-later"];
    let folders = merged_worktrees(tmp.path(), &git, &main, &names);
    let [local_config, assumed, flagged_only, edited_later] = &folders[..] else {
        unreachable!()
    };
    let flag = |dir: &Path, how: &str| sh(dir, &["update-index", how, "a.txt"]);
    flag(local_config, "--skip-worktree");
    std::fs::write(local_config.join("a.txt"), "my settings\n").unwrap();
    flag(assumed, "--assume-unchanged");
    std::fs::write(assumed.join("a.txt"), "my settings\n").unwrap();
    flag(flagged_only, "--skip-worktree");
    flag(edited_later, "--skip-worktree");

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    for name in &names[..2] {
        assert!(
            plan.kept
                .iter()
                .any(|(n, why)| n == name && why.contains("git is told to skip")),
            "{name}: {plan:?}"
        );
    }
    let chosen: Vec<_> = names[2..].iter().map(|n| candidate(&plan, n)).collect();
    assert!(
        chosen.iter().all(|c| c.reason == Reason::Merged),
        "{chosen:?}"
    );
    std::fs::write(edited_later.join("a.txt"), "my settings\n").unwrap();

    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 1, "{:?}", outcome.errors);
    assert!(outcome.errors[0].contains("git is told to skip"));
    let slashed: Vec<_> = outcome.slashed.iter().map(|s| s.branch.as_str()).collect();
    assert_eq!(slashed, ["flagged-only"]);
    let text = std::fs::read_to_string(edited_later.join("a.txt")).unwrap();
    assert_eq!(text, "my settings\n");
}

/// Forgetting missing worktrees forgets only the ones checked, not every
/// missing one (`git worktree prune` would).
#[test]
fn only_the_checked_missing_worktrees_are_forgotten() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let git = common::git(&main);
    let folders = merged_worktrees(tmp.path(), &git, &main, &["gone-1", "gone-2"]);
    for folder in &folders {
        std::fs::remove_dir_all(folder).unwrap();
    }

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let missing: Vec<_> = plan
        .candidates
        .iter()
        .filter(|c| c.reason == Reason::MissingWorktree)
        .cloned()
        .collect();
    assert_eq!(missing.len(), 2, "{plan:?}");
    let checked = missing
        .into_iter()
        .find(|c| c.worktree.as_deref().is_some_and(|p| p.ends_with("gone-1")))
        .unwrap();

    let outcome = slash::execute(&git, &[checked], &CancelToken::default(), |_| {});
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(outcome.worktrees_removed, 1);
    let left = sh(&main, &["worktree", "list", "--porcelain"]);
    assert!(
        !left.contains("gone-1") && left.contains("gone-2"),
        "{left}"
    );
}

/// After the fetch, the scan says it is looking at the branches and
/// worktrees (which can take a while), not the fetch's last line.
#[test]
fn the_scan_says_it_checks_worktrees() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let git = common::git(&main);
    let mut lines = Vec::new();
    slash::scan(&git, &default_protected(), &CancelToken::default(), |p| {
        lines.push(p.line)
    })
    .unwrap();
    assert_eq!(lines, ["Checking branches and worktrees"]);
}

/// A flagged file committed with CRLF, unedited, while `core.autocrlf`
/// would now store it with LF: git's status shows it as unchanged, and so
/// does Slash (the worktree is offered, not kept).
#[test]
fn an_unedited_crlf_file_git_is_told_to_skip_keeps_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    sh(&main, &["config", "core.autocrlf", "false"]);
    commit(&main, "a.txt", "a\n");
    commit(&main, "w.txt", "one\r\ntwo\r\n");
    let git = common::git(&main);
    let folders = merged_worktrees(tmp.path(), &git, &main, &["crlf"]);
    sh(&main, &["config", "core.autocrlf", "true"]);
    sh(&folders[0], &["update-index", "--skip-worktree", "w.txt"]);
    assert_eq!(sh(&folders[0], &["status", "--porcelain"]), "");

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    assert_eq!(candidate(&plan, "crlf").reason, Reason::Merged, "{plan:?}");
}

/// Listing a worktree with a sparse index adds no hint to Git output that
/// would read as a problem.
#[test]
fn a_sparse_worktree_adds_no_hint_to_git_output() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    commit(&main, "docs/d.txt", "d\n");
    commit(&main, "src/s.txt", "s\n");
    let console = graft_core::console::Console::default();
    let git = Git::new(&main, console.clone());
    let folders = merged_worktrees(tmp.path(), &git, &main, &["sparse"]);
    let cone = ["sparse-checkout", "set", "--cone", "--sparse-index", "src"];
    sh(&folders[0], &cone);

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    assert_eq!(
        candidate(&plan, "sparse").reason,
        Reason::Merged,
        "{plan:?}"
    );
    let entries = console.snapshot();
    let listed = entries
        .iter()
        .find(|e| e.command.contains("ls-files -v"))
        .expect("the worktree's files were listed");
    assert!(!listed.stderr.contains("sparse"), "{}", listed.stderr);
}

/// A branch checked without its missing worktree says what to do, not
/// that it is checked out somewhere.
#[test]
fn a_branch_whose_missing_worktree_was_not_checked_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let git = common::git(&main);
    let folders = merged_worktrees(tmp.path(), &git, &main, &["lost"]);
    std::fs::remove_dir_all(&folders[0]).unwrap();

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let branch = candidate(&plan, "lost");
    let outcome = slash::execute(&git, &[branch], &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 1, "{:?}", outcome.errors);
    assert!(
        outcome.errors[0].contains("Missing worktrees"),
        "{:?}",
        outcome.errors
    );
}
