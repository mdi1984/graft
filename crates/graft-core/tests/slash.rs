//! Slash against a real repository with a remote.

mod common;

use std::path::Path;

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

/// Changes after the scan that leave every file's size and time alone
/// still keep the worktree: another branch checked out, other content
/// staged, work in a repository inside the worktree, and (in a clean
/// worktree) a merge that was started.
#[test]
fn quiet_changes_after_the_scan_keep_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let git = common::git(&main);
    let names = ["switched", "restaged", "nested", "merging"];
    let mut folders = Vec::new();
    for name in names {
        let folder = tmp.path().join(name);
        let start = Start::NewBranch {
            name: name.into(),
            base: "main".into(),
        };
        worktree::add(&git, &folder, &start).unwrap();
        commit(&folder, &format!("{name}.txt"), "mine\n");
        sh(&main, &["merge", "-q", "--no-edit", name]);
        folders.push(folder);
    }
    let [switched, restaged, nested, merging] = &folders[..] else {
        unreachable!()
    };
    std::fs::write(switched.join("new.txt"), "new\n").unwrap();
    // a.txt: one version staged, another in the folder.
    std::fs::write(restaged.join("a.txt"), "staged\n").unwrap();
    sh(restaged, &["add", "a.txt"]);
    std::fs::write(restaged.join("a.txt"), "in the folder\n").unwrap();
    let inner = common::init(&nested.join("inner"));
    std::fs::write(inner.join("notes.txt"), "1\n").unwrap();

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let chosen: Vec<_> = names
        .map(|name| {
            plan.candidates
                .iter()
                .find(|c| c.branch.as_deref() == Some(name))
                .unwrap_or_else(|| panic!("{name}: {plan:?}"))
                .clone()
        })
        .into();
    assert_eq!(chosen[3].reason, Reason::Merged, "clean at the scan");

    sh(switched, &["switch", "-q", "-c", "other"]);
    let other = tmp.path().join("other.txt");
    std::fs::write(&other, "other\n").unwrap();
    let blob = sh(restaged, &["hash-object", "-w", other.to_str().unwrap()]);
    let entry = format!("100644,{blob},a.txt");
    sh(restaged, &["update-index", "--cacheinfo", &entry]);
    std::fs::write(inner.join("notes.txt"), "longer\n").unwrap();
    // A merge that changes no file: the folder stays clean.
    let tree = sh(merging, &["rev-parse", "HEAD^{tree}"]);
    let empty = sh(
        merging,
        &["commit-tree", &tree, "-p", "HEAD", "-m", "empty"],
    );
    sh(merging, &["merge", "-q", "--no-ff", "--no-commit", &empty]);

    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 4, "{:?}", outcome.errors);
    assert!(outcome.slashed.is_empty());
    assert!(folders.iter().all(|f| f.exists()));
    let after = snapshot::load(&git).unwrap();
    assert!(names.iter().all(|name| after.branch(name).is_some()));
}

/// More changes the worktree's status and file times don't show: a file
/// rewritten to the same size with its old time, more work in a changed
/// submodule, a longer merge message, and (in a clean worktree) another
/// branch checked out. A worktree switched to another branch while the
/// scan ran is kept, not offered.
#[test]
fn hidden_changes_after_the_scan_keep_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let lib = common::init(&tmp.path().join("lib"));
    commit(&lib, "l.txt", "lib\n");
    let git = common::git(&main);
    let names = ["rewritten", "submodule", "messaging", "moved-on", "raced"];
    let mut folders = Vec::new();
    for name in names {
        let folder = tmp.path().join(name);
        let start = Start::NewBranch {
            name: name.into(),
            base: "main".into(),
        };
        worktree::add(&git, &folder, &start).unwrap();
        commit(&folder, &format!("{name}.txt"), "mine\n");
        if name == "submodule" {
            let url = lib.to_str().unwrap();
            let add = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
            sh(&folder, &[&add[..], &[url, "lib"]].concat());
            sh(&folder, &["commit", "-q", "-m", "lib"]);
        }
        sh(&main, &["merge", "-q", "--no-edit", name]);
        folders.push(folder);
    }
    let [rewritten, submodule, messaging, moved_on, raced] = &folders[..] else {
        unreachable!()
    };
    std::fs::write(rewritten.join("same.txt"), "aaaa\n").unwrap();
    std::fs::write(submodule.join("lib").join("l.txt"), "changed\n").unwrap();
    let tree = sh(messaging, &["rev-parse", "HEAD^{tree}"]);
    let empty = sh(
        messaging,
        &["commit-tree", &tree, "-p", "HEAD", "-m", "empty"],
    );
    sh(
        messaging,
        &["merge", "-q", "--no-ff", "--no-commit", &empty],
    );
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
        .map(|name| {
            plan.candidates
                .iter()
                .find(|c| c.branch.as_deref() == Some(*name))
                .unwrap_or_else(|| panic!("{name}: {plan:?}"))
                .clone()
        })
        .collect();
    assert_eq!(chosen[3].reason, Reason::Merged, "clean at the scan");

    let same = rewritten.join("same.txt");
    let time = std::fs::metadata(&same).unwrap().modified().unwrap();
    std::fs::write(&same, "bbbb\n").unwrap();
    let file = std::fs::File::options().write(true).open(&same).unwrap();
    file.set_modified(time).unwrap();
    drop(file);
    std::fs::write(submodule.join("lib").join("l.txt"), "changed again\n").unwrap();
    let git_dir = sh(messaging, &["rev-parse", "--absolute-git-dir"]);
    let message = Path::new(&git_dir).join("MERGE_MSG");
    let mut text = std::fs::read_to_string(&message).unwrap();
    text.push_str("Why this merge waits.\n");
    std::fs::write(&message, text).unwrap();
    sh(moved_on, &["switch", "-q", "-c", "moved-on-2"]);

    let outcome = slash::execute(&git, &chosen, &CancelToken::default(), |_| {});
    assert_eq!(outcome.errors.len(), 4, "{:?}", outcome.errors);
    assert!(outcome.slashed.is_empty());
    assert!(folders.iter().all(|f| f.exists()));
    let after = snapshot::load(&git).unwrap();
    assert!(names.iter().all(|name| after.branch(name).is_some()));
}

/// A cherry-pick of several commits that stopped, was committed by hand
/// and not continued is still unfinished: it is not a clean worktree
/// "Check all" may take.
#[test]
fn a_cherry_pick_left_halfway_is_unfinished_work() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    sh(&main, &["switch", "-q", "-c", "source"]);
    commit(&main, "a.txt", "from source\n");
    commit(&main, "b.txt", "b\n");
    sh(&main, &["switch", "-q", "main"]);
    let git = common::git(&main);
    let folder = tmp.path().join("picking");
    let start = Start::NewBranch {
        name: "picking".into(),
        base: "main".into(),
    };
    worktree::add(&git, &folder, &start).unwrap();
    commit(&folder, "a.txt", "mine\n");
    let pick = common::try_sh(&folder, &["cherry-pick", "main..source"]);
    assert!(!pick.status.success(), "the first pick must stop");
    std::fs::write(folder.join("a.txt"), "resolved\n").unwrap();
    sh(&folder, &["add", "a.txt"]);
    sh(&folder, &["commit", "-q", "--no-edit"]);

    let op = graft_core::repo::in_progress(&folder).expect("still cherry-picking");
    assert_eq!(op.kind, graft_core::Operation::CherryPick);
    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let c = plan
        .candidates
        .iter()
        .find(|c| c.branch.as_deref() == Some("picking"))
        .unwrap_or_else(|| panic!("{plan:?}"));
    assert_eq!((c.reason, c.suggested), (Reason::Unsaved, false));
    assert_eq!(
        c.unsaved.as_ref().unwrap().what,
        "an unfinished cherry-pick"
    );
}

/// A repository inside a worktree goes with all its history: the dialog
/// says so, not "1 file".
#[test]
fn a_repository_inside_a_worktree_is_named() {
    let tmp = tempfile::tempdir().unwrap();
    let main = common::init(&tmp.path().join("app"));
    commit(&main, "a.txt", "a\n");
    let git = common::git(&main);
    let folder = tmp.path().join("cloned");
    let start = Start::NewBranch {
        name: "cloned".into(),
        base: "main".into(),
    };
    worktree::add(&git, &folder, &start).unwrap();
    std::fs::write(folder.join("a.txt"), "edited\n").unwrap();
    let inner = common::init(&folder.join("dep"));
    commit(&inner, "fix.txt", "fixed\n");

    let snap = snapshot::load(&git).unwrap();
    let plan = slash::plan(&git, &snap, &default_protected()).unwrap();
    let c = plan
        .candidates
        .iter()
        .find(|c| c.branch.as_deref() == Some("cloned"))
        .unwrap_or_else(|| panic!("{plan:?}"));
    assert_eq!(
        c.unsaved.as_ref().unwrap().what,
        "1 file with uncommitted changes and the git repository dep/ inside it, \
         with its history"
    );
}
