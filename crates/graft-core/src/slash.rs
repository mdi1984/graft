//! Slash: clean up branches and worktrees that are done. Fetch with prune,
//! then propose branches whose upstream is gone, branches whose own commits
//! are merged into the default branch, branches never pushed and new
//! branches without commits of their own (both not pre-selected), and
//! worktree entries whose folder is missing. Worktrees go before their
//! branches. Worktrees with uncommitted work (changes, or a merge or rebase
//! left unfinished) are offered on their own, never pre-selected, and are
//! removed only if they are still exactly as the scan saw them.
//! Never touched: the main worktree's branch, the default branch, protected
//! names, locked worktrees and those whose status can't be read. Every
//! deleted branch is reported with its commit so it can be restored.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use crate::cli::{Git, Progress};
use crate::jobs::CancelToken;
use crate::model::{
    Branch, DEFAULT_BRANCHES, InProgress, Oid, RepoSnapshot, Upstream, Worktree, branch_name,
    local_ref,
};
use crate::paths::{display, folder_name, glob_match, is_inside, pattern_list};
use crate::{refs, remote, repo, snapshot, status, worktree};

/// The branch name patterns Slash never proposes unless the user changes
/// them, besides the default branch: the usual default branch names and
/// release branches.
pub fn default_protected() -> String {
    let mut patterns = DEFAULT_BRANCHES.to_vec();
    patterns.push("release/*");
    patterns.join(", ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// The upstream branch was deleted on the remote (usually: PR merged).
    Gone,
    /// Everything on it is in the default branch.
    Merged,
    /// No upstream and not merged: its commits exist only here.
    NeverPushed,
    /// Created from the default branch and still where it started: work
    /// that has not begun (or a worktree an agent has not committed in
    /// yet). Removing its worktree deletes the ignored files in it.
    NoCommitsYet,
    /// A worktree whose folder no longer exists.
    MissingWorktree,
    /// Its worktree has uncommitted work (see [`Unsaved`]), lost when it
    /// goes. Checked one by one only.
    Unsaved,
}

impl Reason {
    /// Whether "Check all" may check it with others; [`Reason::Unsaved`]
    /// is only ever checked one by one.
    pub fn checks_together(self) -> bool {
        self != Reason::Unsaved
    }
}

/// Uncommitted work in a candidate's worktree, which removing it throws
/// away: changed or new files, or a merge or rebase left unfinished.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsaved {
    /// What would be lost, e.g. "3 files with uncommitted changes".
    pub what: String,
    /// The worktree's state at the scan (see [`unsaved_state`]); Slash
    /// removes it only while it is still the same.
    state: String,
    /// The branch the worktree was on (or rebasing) in that state.
    branch: Option<String>,
    /// Whether the branch was never pushed: its commits exist only here
    /// (Recently slashed can bring the branch back).
    pub never_pushed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub reason: Reason,
    pub branch: Option<String>,
    /// The branch's commit, to restore it.
    pub target: Option<Oid>,
    /// A clean worktree that has the branch checked out (removed first), or
    /// the missing worktree to prune.
    pub worktree: Option<PathBuf>,
    /// Pre-selected in the dialog.
    pub suggested: bool,
    /// The uncommitted work in `worktree` (for [`Reason::Unsaved`]).
    pub unsaved: Option<Unsaved>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub default_branch: Option<String>,
    pub candidates: Vec<Candidate>,
    /// Branches that would qualify but are kept, and why.
    pub kept: Vec<(String, String)>,
    /// The fetch failed (offline?); the plan uses what was fetched before.
    pub fetch_error: Option<String>,
}

/// A deleted branch, for "Recently slashed".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slashed {
    pub branch: String,
    pub target: Oid,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub slashed: Vec<Slashed>,
    pub worktrees_removed: usize,
    pub errors: Vec<String>,
    /// Stopped early; what was done before is in `slashed`.
    pub cancelled: bool,
}

fn protected(name: &str, patterns: &str) -> bool {
    pattern_list(patterns).any(|p| glob_match(p, name))
}

/// How a branch started: the oldest entry of its reflog, when that is the
/// branch's creation.
struct Created {
    /// The commit it was created at.
    at: Oid,
    /// What it was created from, as git wrote it: `origin/x`,
    /// `refs/remotes/origin/x`, `HEAD`, …
    from: String,
}

impl Created {
    /// Checked out from its own remote branch (`x` from `origin/x`, which
    /// it tracks), rather than started as new work.
    fn checked_out_from_upstream(&self, branch: &Branch) -> bool {
        let Upstream::Tracking { name: upstream, .. } = &branch.upstream else {
            return false;
        };
        let from = branch_name(&self.from).unwrap_or(&self.from);
        from == upstream && upstream.ends_with(&format!("/{}", branch.name))
    }
}

/// How each of `branches` started. Left out: branches without a reflog
/// (expired, or never written), and those whose oldest entries expired
/// while newer ones stayed (gc), where the oldest left can be any commit.
fn created(git: &Git, branches: &[String]) -> Result<HashMap<String, Created>> {
    if branches.is_empty() {
        return Ok(HashMap::new());
    }
    let input: String = branches.iter().map(|b| local_ref(b) + "\n").collect();
    // On stdin: hundreds of merged branches do not fit on the command line.
    let args = [
        "log",
        "-g",
        "--ignore-missing",
        "--stdin",
        "--format=%gD%x00%H%x00%gs",
    ];
    let out = git.run_input(args, input.as_bytes())?.stdout_str();
    let mut oldest: HashMap<String, (u32, Option<Created>)> = HashMap::new();
    for line in out.lines() {
        let parsed = line.splitn(3, '\0').collect::<Vec<_>>();
        let [selector, oid, subject] = parsed[..] else {
            continue;
        };
        let Some((branch, index)) = selector.rsplit_once("@{").and_then(|(full, index)| {
            Some((branch_name(full)?, index.strip_suffix('}')?.parse().ok()?))
        }) else {
            continue;
        };
        let created = subject
            .strip_prefix("branch: Created from ")
            .zip(Oid::from_hex(oid.as_bytes()).ok())
            .map(|(from, at)| Created {
                at,
                from: from.to_owned(),
            });
        let entry = oldest.entry(branch.to_owned()).or_insert((index, None));
        if index >= entry.0 {
            *entry = (index, created);
        }
    }
    Ok(oldest
        .into_iter()
        .filter_map(|(branch, (_, created))| Some((branch, created?)))
        .collect())
}

/// Fetch (with prune) and work out what could go. `git` points at the main
/// worktree.
pub fn scan(
    git: &Git,
    patterns: &str,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(Progress),
) -> Result<Plan> {
    let has_remotes = !git.read(["remote"])?.trim().is_empty();
    let fetch_error = if has_remotes {
        remote::fetch(git, true, cancel, &mut on_progress)
            .err()
            .map(|e| format!("{e:#}"))
    } else {
        None
    };
    cancel.check()?;
    // Looking into each worktree can take a while on big ones.
    let checking = "Checking branches and worktrees".to_owned();
    on_progress(Progress {
        phase: checking.clone(),
        fraction: None,
        line: checking,
    });
    let snap = snapshot::load(git)?;
    let mut plan = plan(git, &snap, patterns)?;
    plan.fetch_error = fetch_error;
    Ok(plan)
}

/// The candidates for this snapshot (after fetching).
pub fn plan(git: &Git, snap: &RepoSnapshot, patterns: &str) -> Result<Plan> {
    let default = snap.default_branch().map(str::to_owned);
    let merged: Vec<String> = match &default {
        Some(d) => git
            .read([
                "for-each-ref",
                "--format=%(refname)",
                "--merged",
                &local_ref(d),
                "refs/heads",
            ])?
            .lines()
            .filter_map(|full| Some(branch_name(full)?.to_owned()))
            .collect(),
        None => Vec::new(),
    };
    let created = created(git, &merged)?;
    let main_branch = snap.main_branch();

    let mut out = Plan {
        default_branch: default.clone(),
        ..Plan::default()
    };
    for branch in &snap.branches {
        let name = branch.name.as_str();
        let is_merged = merged.iter().any(|m| m == name);
        let reason = match &branch.upstream {
            Upstream::Gone { .. } => Reason::Gone,
            _ if is_merged => Reason::Merged,
            Upstream::None => Reason::NeverPushed,
            Upstream::Tracking { .. } => continue,
        };
        let keep = |why: &str| (name.to_owned(), why.to_owned());
        if default.as_deref() == Some(name) || protected(name, patterns) {
            if reason != Reason::NeverPushed {
                out.kept.push(keep("protected name"));
            }
            continue;
        }
        if main_branch == Some(name) {
            if reason != Reason::NeverPushed {
                out.kept.push(keep("checked out in the main worktree"));
            }
            continue;
        }
        let worktree = match snap.worktree_for_branch(name) {
            Some(wt) if wt.prunable => None,
            Some(wt) if wt.locked => {
                out.kept.push(keep("its worktree is locked"));
                continue;
            }
            // Unknown is not clean: removing it could lose work.
            Some(wt) if wt.status.is_none() => {
                out.kept
                    .push(keep("the status of its worktree could not be read"));
                continue;
            }
            // Removing it would take the worktree inside its folder (an
            // agent's sub-worktree in an ignored folder) with it.
            Some(wt) if holds_worktree(&snap.worktrees, &wt.path) => {
                out.kept.push(keep("another worktree is inside its folder"));
                continue;
            }
            Some(wt) => match must_keep(&git.at(&wt.path)) {
                Ok(None) => Some(wt),
                Ok(Some(why)) => {
                    out.kept.push(keep(why));
                    continue;
                }
                Err(_) => {
                    out.kept
                        .push(keep("the status of its worktree could not be read"));
                    continue;
                }
            },
            None => None,
        };
        // What the dialog says it loses and what Slash checks again before
        // removing come from one read.
        let unsaved = match worktree.filter(|wt| wt.in_progress.is_some() || wt.is_dirty()) {
            Some(wt) => match unsaved_state(git, &wt.path) {
                // Switched to another branch since the snapshot: this read
                // is not about `name`.
                Ok(unsaved) if unsaved.branch.as_deref() != Some(name) => {
                    out.kept
                        .push(keep("its worktree changed during the scan (scan again)"));
                    continue;
                }
                Ok(unsaved) => Some(unsaved).filter(|u| !u.what.is_empty()),
                Err(_) => {
                    out.kept
                        .push(keep("the status of its worktree could not be read"));
                    continue;
                }
            },
            None => None,
        };
        let worktree = worktree.map(|wt| wt.path.clone());
        // A branch created from the default branch is "merged" before it has
        // commits of its own: a new worktree an agent has not committed in
        // yet, with its ignored .env and build output. It gets its own
        // group, not pre-selected. One checked out from its own remote
        // branch is not new work. Without its start in the
        // reflog (expired on old branches), a lone branch is pre-selected
        // (undo brings it back) but a worktree, whose folder undo can't
        // restore, is not.
        let (reason, suggested) = match (reason, created.get(name)) {
            (Reason::Merged, Some(start))
                if start.at == branch.target && !start.checked_out_from_upstream(branch) =>
            {
                (Reason::NoCommitsYet, false)
            }
            (Reason::Merged, created) => (reason, created.is_some() || worktree.is_none()),
            (reason, _) => (reason, reason != Reason::NeverPushed),
        };
        let unsaved = unsaved.map(|u| Unsaved {
            never_pushed: reason == Reason::NeverPushed,
            ..u
        });
        let (reason, suggested) = match unsaved {
            Some(_) => (Reason::Unsaved, false),
            None => (reason, suggested),
        };
        out.candidates.push(Candidate {
            reason,
            branch: Some(name.to_owned()),
            target: Some(branch.target),
            worktree,
            suggested,
            unsaved,
        });
    }
    for wt in snap.worktrees.iter().filter(|wt| wt.prunable && !wt.locked) {
        out.candidates.push(Candidate {
            reason: Reason::MissingWorktree,
            branch: None,
            target: None,
            worktree: Some(wt.path.clone()),
            suggested: true,
            unsaved: None,
        });
    }
    // Gone first, then merged, missing worktrees, no commits yet, never
    // pushed, uncommitted work: the ones not pre-selected last.
    let rank = |r: Reason| match r {
        Reason::Gone => 0,
        Reason::Merged => 1,
        Reason::MissingWorktree => 2,
        Reason::NoCommitsYet => 3,
        Reason::NeverPushed => 4,
        Reason::Unsaved => 5,
    };
    out.candidates.sort_by_key(|c| rank(c.reason));
    Ok(out)
}

/// Delete the chosen candidates: worktrees first, then branches. Keeps going
/// after an error and reports everything. Reports each step to
/// `on_progress`; `cancel` stops before the next one. A branch that moved
/// since the scan (new commits) is kept, and so is its worktree.
pub fn execute(
    git: &Git,
    chosen: &[Candidate],
    cancel: &CancelToken,
    mut on_progress: impl FnMut(Progress),
) -> Outcome {
    let mut outcome = Outcome::default();
    let mut removals: Vec<&Candidate> = chosen
        .iter()
        .filter(|c| c.reason != Reason::MissingWorktree && c.worktree.is_some())
        .collect();
    // Inner folders first: an outer worktree goes only once nothing else
    // is inside it.
    removals.sort_by_key(|c| std::cmp::Reverse(c.worktree.as_ref().map(|p| p.as_os_str().len())));
    let prune = chosen.iter().any(|c| c.reason == Reason::MissingWorktree);
    let deletions = chosen
        .iter()
        .filter(|c| c.branch.is_some() && c.target.is_some())
        .count();
    let total = removals.len() + usize::from(prune) + deletions;
    let mut done = 0;
    let mut step = |what: String| {
        if cancel.is_cancelled() {
            return false;
        }
        done += 1;
        on_progress(Progress::step(
            format!("{what} ({done} of {total})"),
            (done - 1) as f32 / total.max(1) as f32,
        ));
        true
    };

    let mut failed_worktrees = Vec::new();
    for c in removals {
        let path = c.worktree.as_ref().expect("filtered");
        if !step(format!("Removing worktree {}", folder_name(path))) {
            outcome.cancelled = true;
            return outcome;
        }
        let removed = remove_checked(git, c, path);
        match removed {
            Ok(()) => outcome.worktrees_removed += 1,
            Err(e) => {
                outcome
                    .errors
                    .push(format!("Worktree {}: {e:#}", display(path)));
                failed_worktrees.push(path.clone());
            }
        }
    }
    if prune {
        if !step("Forgetting missing worktrees".to_owned()) {
            outcome.cancelled = true;
            return outcome;
        }
        // Only the ones checked: `git worktree prune` would forget every
        // missing worktree.
        let missing = chosen
            .iter()
            .filter(|c| c.reason == Reason::MissingWorktree)
            .filter_map(|c| c.worktree.as_ref());
        for path in missing {
            let forgotten = if path.exists() {
                Err(anyhow!("its folder is back, so it was kept."))
            } else {
                worktree::remove(git, path, false)
            };
            match forgotten {
                Ok(()) => outcome.worktrees_removed += 1,
                Err(e) => outcome
                    .errors
                    .push(format!("Worktree {}: {e:#}", display(path))),
            }
        }
    }
    for c in chosen {
        let (Some(branch), Some(target)) = (&c.branch, c.target) else {
            continue;
        };
        // A branch whose worktree stayed stays too.
        let kept = c
            .worktree
            .as_ref()
            .is_some_and(|p| failed_worktrees.contains(p));
        let what = if kept {
            format!("Keeping branch {branch}: its worktree is still there")
        } else {
            format!("Deleting branch {branch}")
        };
        if !step(what) {
            outcome.cancelled = true;
            return outcome;
        }
        if kept {
            continue;
        }
        match delete_branch(git, branch, target) {
            Ok(()) => outcome.slashed.push(Slashed {
                branch: branch.clone(),
                target,
            }),
            Err(e) => outcome.errors.push(format!("Branch {branch}: {e:#}")),
        }
    }
    outcome
}

/// Remove candidate `c`'s worktree at `path`, only while it is as the scan
/// saw it: its branch where it was, no worktree or repository inside, and
/// its uncommitted work (if any) unchanged.
fn remove_checked(git: &Git, c: &Candidate, path: &Path) -> Result<()> {
    if let (Some(branch), Some(target)) = (&c.branch, c.target)
        && moved(git, branch, target)
    {
        bail!("its branch {branch} moved since the scan (new commits?), so both were kept.");
    }
    if snapshot::load_worktrees(git, git.cwd()).map_or(true, |all| holds_worktree(&all, path)) {
        bail!("another worktree is inside its folder, so it was kept with its branch.");
    }
    // git removes a clean worktree with a repository in an ignored folder,
    // and any worktree with `--force`. A folder deleted since is git's to
    // forget.
    if path.exists() {
        match must_keep(&git.at(path)) {
            Ok(None) => {}
            Ok(Some(why)) => bail!("{why}, so it was kept with its branch."),
            Err(_) => bail!("its worktree could not be checked, so it was kept with its branch."),
        }
    }
    match &c.unsaved {
        // Uncommitted work goes only as the user saw it: anything changed
        // since (an agent still working there) keeps it.
        Some(unsaved) => {
            if !unsaved_state(git, path).is_ok_and(|now| now.state == unsaved.state) {
                bail!(
                    "it changed since the scan, so it was kept with its branch. \
                     Close Slash and open it again to see it as it is now."
                );
            }
            worktree::remove(git, path, true)
        }
        None => {
            // git refuses to remove a changed worktree, not one where a
            // merge or rebase started since the scan...
            if repo::in_progress(path).is_some() {
                bail!(
                    "a merge or rebase started there since the scan, so it was kept with its branch."
                );
            }
            // ...nor one that went on with another branch.
            if path.exists()
                && c.branch.as_ref().is_some_and(|b| {
                    git.at(path).current_branch().ok().flatten().as_ref() != Some(b)
                })
            {
                bail!(
                    "another branch or commit was checked out there since the scan, \
                     so it was kept with its branch."
                );
            }
            worktree::remove(git, path, false)
        }
    }
}

/// What removing a worktree with `changed` files and `op` in progress
/// (which `stashed` changes) would lose, for the dialog.
fn unsaved_what(changed: usize, op: Option<&InProgress>, stashed: bool) -> String {
    let changes = match changed {
        0 => None,
        1 => Some("1 file with uncommitted changes".to_owned()),
        n => Some(format!("{n} files with uncommitted changes")),
    };
    let unfinished = op.map(|op| {
        let what = match op.kind {
            crate::model::Operation::Merge => "merge",
            crate::model::Operation::Rebase => "rebase",
            crate::model::Operation::CherryPick => "cherry-pick",
            crate::model::Operation::Revert => "revert",
        };
        format!("an unfinished {what}")
    });
    let aside = (unfinished.is_some() && stashed).then(|| "changes it put aside".to_owned());
    let parts: Vec<String> = [unfinished, aside, changes].into_iter().flatten().collect();
    match parts.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// The files and folders in a git dir that hold an unfinished operation:
/// what it is about (the commit merged or picked), its message, the steps
/// still to do and the changes a merge put aside (`--autostash`).
const OPERATION_FILES: [&str; 9] = [
    "MERGE_HEAD",
    "MERGE_MSG",
    "MERGE_MODE",
    "MERGE_AUTOSTASH",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
];

/// The uncommitted work in the worktree at `path`: what removing it would
/// lose, and its state, to tell whether it changed. The state is any
/// operation in progress with the files that hold it, git's status (the
/// branch and commit, every changed, new and conflicted file, and what is
/// staged of each) and each such file's size, time of last change, content
/// and link target. Ahead and behind are left out: a fetch changes them,
/// not the work. A file that can't be read is an error: Slash can't tell
/// whether it changed.
fn unsaved_state(git: &Git, path: &Path) -> Result<Unsaved> {
    let at = git.at(path);
    let raw = status::porcelain(&at)?;
    let status = status::parse(&raw);
    let op = repo::in_progress(at.cwd());
    let dir = repo::git_dir(at.cwd());
    let mut state = format!("{op:?}");
    if op.is_some()
        && let Some(dir) = &dir
    {
        for name in OPERATION_FILES {
            state.push_str(&format!("\n{name} {:?}", tree_hashes(&dir.join(name))?));
        }
    }
    let mut branch = op.as_ref().and_then(|op| op.branch.clone());
    for record in raw.split(|&b| b == 0) {
        if let Some(head) = record.strip_prefix(b"# branch.head ")
            && head != b"(detached)"
        {
            branch = Some(String::from_utf8_lossy(head).into_owned());
        }
        if !record.starts_with(b"# branch.ab ") {
            state.push('\n');
            state.push_str(&String::from_utf8_lossy(record));
        }
    }
    for entry in &status.entries {
        let file = at.cwd().join(&entry.path);
        let meta = present(std::fs::symlink_metadata(&file), &file)?;
        let seen = match &meta {
            Some(m) => {
                let link = if m.is_symlink() {
                    Some(
                        std::fs::read_link(&file)
                            .with_context(|| format!("could not read {}", display(&file)))?,
                    )
                } else {
                    None
                };
                let content = if m.is_file() {
                    Some(file_hash(&file)?)
                } else {
                    None
                };
                Some((m.len(), m.modified().ok(), link, content))
            }
            None => None,
        };
        state.push_str(&format!("\n{} {seen:?}", entry.path));
    }
    // Changes a merge or rebase put aside (`--autostash`) live in the git
    // dir until it ends: removing the worktree loses them too.
    let stashed = op.is_some()
        && dir.as_ref().is_some_and(|d| {
            [
                "MERGE_AUTOSTASH",
                "rebase-merge/autostash",
                "rebase-apply/autostash",
            ]
            .iter()
            .any(|f| d.join(f).exists())
        });
    Ok(Unsaved {
        what: unsaved_what(status.entries.len(), op.as_ref(), stashed),
        state,
        branch,
        never_pushed: false,
    })
}

/// Whether the worktree `at` holds another git repository, whose commits
/// may be nowhere else: removing the worktree would take it along. That is
/// a submodule (its history lives in the worktree's git dir), a repository
/// added as a folder (`git add` of one with its own `.git`), or one cloned
/// into a new or ignored folder (which git's status may not show).
fn holds_repository(at: &Git, index: &[IndexEntry]) -> Result<bool> {
    let root = at.cwd();
    if repo::git_dir(root).is_some_and(|d| d.join("modules").exists()) {
        return Ok(true);
    }
    // A new or ignored folder that is a repository itself (a bare one too,
    // or one just inside it, like `tmp/remote.git`)...
    let others = at.read(["ls-files", "-z", "--others", "--directory"])?;
    for folder in others.split('\0').filter(|p| p.ends_with('/')) {
        let folder = root.join(folder);
        if folder.join(".git").exists() || is_bare(&folder) {
            return Ok(true);
        }
        if let Ok(children) = std::fs::read_dir(&folder)
            && children.flatten().any(|c| is_bare(&c.path()))
        {
            return Ok(true);
        }
    }
    // ...or holds one: `clean -n` only lists, and names each repository
    // inside such a folder that it would leave alone.
    let clean = at.read(["clean", "-n", "-d", "-x"])?;
    if clean
        .lines()
        .any(|l| l.starts_with("Would skip repository "))
    {
        return Ok(true);
    }
    // A submodule's or added repository's folder, or any folder with
    // tracked files: git's own walk skips a `.git` there (`git init` in
    // a tracked folder).
    let mut folders = std::collections::BTreeSet::new();
    for entry in index {
        if entry.mode == "160000" {
            folders.insert(entry.path.as_str());
        }
        let mut path = entry.path.as_str();
        while let Some((parent, _)) = path.rsplit_once('/') {
            if !folders.insert(parent) {
                break;
            }
            path = parent;
        }
    }
    Ok(folders
        .iter()
        .any(|folder| root.join(folder).join(".git").exists()))
}

/// Whether `folder` is a bare repository (no working folder).
fn is_bare(folder: &Path) -> bool {
    folder.join("HEAD").is_file() && folder.join("objects").is_dir() && folder.join("refs").is_dir()
}

/// One file in a worktree's index, as `git ls-files -v -s` lists it.
struct IndexEntry {
    /// git's tag: `S` for skip-worktree, lowercase for assume-unchanged.
    tag: char,
    mode: String,
    blob: String,
    path: String,
}

fn read_index(at: &Git) -> Result<Vec<IndexEntry>> {
    let out = at.read(["ls-files", "-v", "-s", "-z"])?;
    Ok(out
        .split('\0')
        .filter_map(|record| {
            let (info, path) = record.split_once('\t')?;
            let mut parts = info.split(' ');
            let tag = parts.next()?.chars().next()?;
            let mode = parts.next()?.to_owned();
            let blob = parts.next()?.to_owned();
            Some(IndexEntry {
                tag,
                mode,
                blob,
                path: path.to_owned(),
            })
        })
        .collect())
}

/// Whether a file git is told not to look at (skip-worktree or
/// assume-unchanged, e.g. a local config) was edited: git's status shows
/// it as clean and `git worktree remove` deletes it.
fn hidden_edits(at: &Git, index: &[IndexEntry]) -> Result<bool> {
    let flagged: Vec<&IndexEntry> = index
        .iter()
        .filter(|e| e.tag == 'S' || e.tag.is_ascii_lowercase())
        .filter(|e| e.mode != "160000" && at.cwd().join(&e.path).exists())
        .collect();
    if flagged.is_empty() {
        return Ok(false);
    }
    let paths: String = flagged.iter().map(|e| format!("{}\n", e.path)).collect();
    // As git would store the file now, and as it is: a file committed
    // with CRLF that `core.autocrlf` would now convert still matches as
    // it is.
    let hashes = |extra: &[&str]| -> Result<Vec<String>> {
        let args = [&["hash-object", "--stdin-paths"][..], extra].concat();
        let out = at.run_input(args, paths.as_bytes())?.stdout_str();
        Ok(out.lines().map(|l| l.trim().to_owned()).collect())
    };
    let filtered = hashes(&[])?;
    let raw = hashes(&["--no-filters"])?;
    Ok(flagged
        .iter()
        .enumerate()
        .any(|(i, e)| filtered.get(i) != Some(&e.blob) && raw.get(i) != Some(&e.blob)))
}

/// Why the worktree `at` must stay, if it must: it holds another
/// repository or edits git's status doesn't show.
fn must_keep(at: &Git) -> Result<Option<&'static str>> {
    let index = read_index(at)?;
    if holds_repository(at, &index)? {
        return Ok(Some(HOLDS_REPOSITORY));
    }
    if hidden_edits(at, &index)? {
        return Ok(Some(HIDDEN_EDITS));
    }
    Ok(None)
}

/// Whether another worktree of `all` (one whose folder is there) lies
/// inside the folder `path`.
fn holds_worktree(all: &[Worktree], path: &Path) -> bool {
    all.iter()
        .any(|wt| !wt.prunable && is_inside(&wt.path, path))
}

/// What reading `path`'s details gave: nothing if it is not there, an
/// error if it is but can't be read.
fn present(
    read: std::io::Result<std::fs::Metadata>,
    path: &Path,
) -> Result<Option<std::fs::Metadata>> {
    match read {
        Ok(meta) => Ok(Some(meta)),
        // A deleted file, or one whose folder became a file.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(anyhow!(e).context(format!("could not read {}", display(path)))),
    }
}

/// A fingerprint of the file at `path`'s content, read in pieces.
fn file_hash(path: &Path) -> Result<u64> {
    use std::hash::Hasher;
    use std::io::Read;
    let mut file =
        std::fs::File::open(path).with_context(|| format!("could not read {}", display(path)))?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return Ok(hasher.finish());
        }
        hasher.write(&buffer[..n]);
    }
}

/// Each file under `path` (or `path` itself, if it is a file) with the
/// fingerprint of its content; nothing if it does not exist.
fn tree_hashes(path: &Path) -> Result<Vec<(String, u64)>> {
    let Some(meta) = present(std::fs::metadata(path), path)? else {
        return Ok(Vec::new());
    };
    if meta.is_file() {
        return Ok(vec![(String::new(), file_hash(path)?)]);
    }
    let mut out = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(path)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        for (inner, hash) in tree_hashes(&entry.path())? {
            out.push((format!("{name}/{inner}"), hash));
        }
    }
    Ok(out)
}

/// Whether `branch` no longer points at `target`, the commit the scan saw
/// (or cannot be read).
fn moved(git: &Git, branch: &str, target: Oid) -> bool {
    !matches!(git.rev(&local_ref(branch)), Ok(Some(at)) if at == target)
}

const HIDDEN_EDITS: &str =
    "its worktree has edited files git is told to skip (skip-worktree or assume-unchanged)";

const HOLDS_REPOSITORY: &str = "its worktree holds another git repository (a submodule or a clone)";

const MOVED: &str = "it moved since the scan (new commits?), so it was kept.";

/// Delete `branch` only while it is still at `target` (git checks and
/// deletes in one step) and no worktree has it checked out or is rebasing
/// it, then drop its settings (upstream and the like) as `git branch -D`
/// would.
fn delete_branch(git: &Git, branch: &str, target: Oid) -> Result<()> {
    if moved(git, branch, target) {
        bail!(MOVED);
    }
    let full = local_ref(branch);
    let checked_out = git.read(["for-each-ref", "--format=%(worktreepath)", &full])?;
    let checked_out = checked_out.trim();
    if !checked_out.is_empty() {
        if !git.native_path(checked_out).exists() {
            bail!(
                "its worktree folder is missing and was not forgotten, so it was kept. \
                 Check it under Missing worktrees too."
            );
        }
        bail!("it is checked out in a worktree, so it was kept.");
    }
    // Git sees a worktree detached while it rebases the branch.
    let worktrees = snapshot::load_worktrees(git, git.cwd())?;
    let rebased = |wt: &Worktree| repo::in_progress(&wt.path)?.branch;
    if worktrees
        .iter()
        .any(|wt| rebased(wt).as_deref() == Some(branch))
    {
        bail!("a worktree is rebasing it, so it was kept.");
    }
    if let Err(e) = git.run(["update-ref", "-d", &full, &target.to_string()]) {
        if moved(git, branch, target) {
            bail!(MOVED);
        }
        return Err(e);
    }
    let section = format!("branch.{branch}");
    git.run_accepting(["config", "--remove-section", &section], None, |_| true)?;
    Ok(())
}

/// Bring back a slashed branch at its old commit.
pub fn restore(git: &Git, slashed: &Slashed) -> Result<()> {
    refs::create_branch(git, &slashed.branch, &slashed.target.to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_patterns_in_every_list_form() {
        for list in ["main, release/*", "main; release/*", "main\nrelease/*"] {
            assert!(protected("release/1", list), "{list:?}");
            assert!(protected("main", list), "{list:?}");
        }
        assert!(!protected("feature/x", "main; release/*"));
    }
}
