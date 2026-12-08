//! Watching worktrees so the UI refreshes by itself when files or refs change.
//!
//! Events are debounced, and changes that cannot affect what Graft shows are
//! dropped: git's object store and logs, lock files, and anything gitignored
//! (build output churning in `target/` must not trigger a refresh every tick).
//!
//! Windows reports no changes at all for folders inside WSL, so those are
//! checked every few seconds by asking git inside the distro instead.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use anyhow::Result;
use notify_debouncer_full::notify::{self, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, Debouncer, NoCache, new_debouncer_opt};

use crate::cli::Git;
use crate::console::Console;
use crate::model::OPERATION_MARKERS;
use crate::wsl::Wsl;

const DEBOUNCE: Duration = Duration::from_millis(300);
/// More changed paths than this in one batch: refresh without asking git.
const MAX_CHECK: usize = 2_000;
/// How often worktrees inside WSL are checked for changes.
const POLL: Duration = Duration::from_secs(2);

pub struct Watcher {
    _debouncer: Option<Debouncer<RecommendedWatcher, NoCache>>,
    /// Dropping it stops the WSL checks.
    _poll: Option<mpsc::Sender<()>>,
}

impl Watcher {
    /// Watch the given worktree folders recursively (the main worktree's
    /// folder includes `.git`). `on_change` runs on a background thread.
    pub fn new(roots: Vec<PathBuf>, on_change: impl Fn() + Send + Sync + 'static) -> Result<Self> {
        let on_change = Arc::new(on_change);
        let (polled, watched): (Vec<PathBuf>, Vec<PathBuf>) =
            roots.into_iter().partition(|r| Wsl::of(r).is_some());
        let poll = (!polled.is_empty()).then(|| {
            let on_change = on_change.clone();
            let (stop, stopped) = mpsc::channel();
            std::thread::spawn(move || poll(&polled, &stopped, &*on_change));
            stop
        });
        let debouncer = if watched.is_empty() {
            None
        } else {
            Some(watch(watched, move || on_change())?)
        };
        Ok(Self {
            _debouncer: debouncer,
            _poll: poll,
        })
    }
}

fn watch(
    roots: Vec<PathBuf>,
    on_change: impl Fn() + Send + 'static,
) -> Result<Debouncer<RecommendedWatcher, NoCache>> {
    let mut filter = Filter::new(roots.clone());
    // No file id cache: building it walks every file under the roots
    // (node_modules included), which took 38 s on a big repo. It only
    // serves rename tracking, which Graft does not need.
    let handler = move |result: DebounceEventResult| {
        let Ok(events) = result else {
            // Overflowed or failed: refresh to be safe.
            on_change();
            return;
        };
        let paths: Vec<&Path> = events
            .iter()
            .flat_map(|e| e.paths.iter().map(PathBuf::as_path))
            .collect();
        if filter.relevant(&paths) {
            on_change();
        }
    };
    let mut debouncer = new_debouncer_opt::<_, RecommendedWatcher, _>(
        DEBOUNCE,
        None,
        handler,
        NoCache::new(),
        notify::Config::default(),
    )?;
    for root in &roots {
        // A worktree inside another one (e.g. `.claude/worktrees/x`) is
        // already covered by the outer recursive watch.
        let nested = roots.iter().any(|r| r != root && root.starts_with(r));
        if root.is_dir() && !nested {
            debouncer.watch(root, RecursiveMode::Recursive)?;
        }
    }
    Ok(debouncer)
}

/// Every [`POLL`], fingerprint each worktree inside WSL (status, size and
/// time of changed files, refs and git's marker files like `MERGE_HEAD`)
/// and call `on_change` when one differs from the last check. Runs until
/// `stop` is dropped.
fn poll(roots: &[PathBuf], stop: &mpsc::Receiver<()>, on_change: &dyn Fn()) {
    // Status alone hides a second edit of an already changed file: it lists
    // the HEAD and index versions, not what is on disk.
    const SCRIPT: &str = r#"git status --porcelain=v2 --branch -z --untracked-files=all \
        && git ls-files -z -m -o --exclude-standard | xargs -0 -r stat -c '%n %s %.9Y' -- \
        ; git for-each-ref --format='%(objectname) %(refname)' \
        && ls -a "$(git rev-parse --git-dir)" | grep -v '\.lock$'"#;
    let fingerprint = |root: &Path| {
        let mut cmd = unlogged(root).command("sh").ok()?;
        cmd.args(["-c", SCRIPT])
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        let out = cmd.output().ok()?;
        let mut hasher = DefaultHasher::new();
        out.stdout.hash(&mut hasher);
        out.status.code().hash(&mut hasher);
        Some(hasher.finish())
    };
    // No baseline: the first check refreshes once, so a change between the
    // caller's last load and this thread starting is not missed.
    let mut last: Vec<Option<u64>> = vec![None; roots.len()];
    loop {
        match stop.recv_timeout(POLL) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return,
        }
        let now: Vec<Option<u64>> = roots.iter().map(|r| fingerprint(r)).collect();
        if now != last {
            last = now;
            on_change();
        }
    }
}

struct Filter {
    roots: Vec<PathBuf>,
    /// Each root with symlinks resolved, where that differs: macOS reports
    /// changes under the real path (`/private/var/...` for `/var/...`).
    real_roots: Vec<Option<PathBuf>>,
    /// Folders (root index, relative path) known to be gitignored.
    ignored: HashSet<(usize, PathBuf)>,
}

impl Filter {
    fn new(roots: Vec<PathBuf>) -> Self {
        let real_roots = roots
            .iter()
            .map(|root| std::fs::canonicalize(root).ok().filter(|real| real != root))
            .collect();
        Self {
            roots,
            real_roots,
            ignored: HashSet::new(),
        }
    }

    fn relevant(&mut self, paths: &[&Path]) -> bool {
        // Worktree files to ask git about, with the root they are in.
        let mut unknown: Vec<(usize, PathBuf)> = Vec::new();
        for path in paths {
            let Some((root, rel)) = self.locate(path) else {
                continue;
            };
            if let Some(inside) = inside_git_dir(&rel) {
                if git_file_matters(&inside) {
                    return true;
                }
                continue;
            }
            if rel.file_name().is_some_and(|n| n == ".gitignore") {
                self.ignored.clear();
                return true;
            }
            if rel
                .ancestors()
                .any(|a| self.ignored.contains(&(root, a.to_path_buf())))
            {
                continue;
            }
            unknown.push((root, rel));
        }
        if unknown.is_empty() {
            return false;
        }
        if unknown.len() > MAX_CHECK {
            return true;
        }
        let mut relevant = false;
        for root in 0..self.roots.len() {
            let files: Vec<&PathBuf> = unknown
                .iter()
                .filter(|(r, _)| *r == root)
                .map(|(_, p)| p)
                .collect();
            if files.is_empty() {
                continue;
            }
            // Ask about each file and its folders, so an ignored folder is
            // remembered and its churn never reaches git again.
            let mut queries: Vec<PathBuf> = Vec::new();
            for file in &files {
                for a in file.ancestors().filter(|a| !a.as_os_str().is_empty()) {
                    if !queries.iter().any(|q| q == a) {
                        queries.push(a.to_path_buf());
                    }
                }
            }
            let Some(ignored) = check_ignore(&self.roots[root], &queries) else {
                return true;
            };
            for file in &files {
                // The outermost ignored folder covers the most future churn.
                match file.ancestors().filter(|a| ignored.contains(*a)).last() {
                    Some(dir) if dir != file.as_path() => {
                        self.ignored.insert((root, dir.to_path_buf()));
                    }
                    Some(_) => {}
                    None => relevant = true,
                }
            }
        }
        relevant
    }

    /// The most specific watched root `path` is in, and the path relative to
    /// it. `path` may name the root as given or with symlinks resolved.
    fn locate(&self, path: &Path) -> Option<(usize, PathBuf)> {
        self.roots
            .iter()
            .zip(&self.real_roots)
            .enumerate()
            .filter_map(|(i, (root, real))| {
                let rel = path
                    .strip_prefix(root)
                    .ok()
                    .or_else(|| path.strip_prefix(real.as_ref()?).ok())?;
                Some((i, rel))
            })
            .min_by_key(|(_, rel)| rel.components().count())
            .map(|(i, rel)| (i, rel.to_path_buf()))
    }
}

/// The part of `rel` after a `.git` folder, if it is inside one.
fn inside_git_dir(rel: &Path) -> Option<PathBuf> {
    let mut components = rel.components();
    for c in components.by_ref() {
        if c == Component::Normal(".git".as_ref()) {
            return Some(components.as_path().to_path_buf());
        }
    }
    None
}

/// Whether a change inside `.git` can change what Graft shows.
fn git_file_matters(inside: &Path) -> bool {
    let text = inside.to_string_lossy().replace('\\', "/");
    if text.ends_with(".lock") {
        return false;
    }
    // Upstreams and remotes (`branch -u`, `remote add`, `remote set-url`).
    if text == "config" {
        return true;
    }
    // A linked worktree's own HEAD and index live in .git/worktrees/<name>/,
    // next to `locked`, which `worktree lock` and `unlock` add and remove.
    let text = match text.strip_prefix("worktrees/") {
        Some(rest) => {
            let rest = rest.split_once('/').map_or("", |(_, r)| r);
            if rest == "locked" {
                return true;
            }
            rest.to_owned()
        }
        None => text,
    };
    let in_progress = OPERATION_MARKERS.iter().any(|(marker, _)| {
        text.strip_prefix(marker)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    });
    in_progress
        || matches!(text.as_str(), "HEAD" | "index" | "packed-refs")
        || text.starts_with("refs/")
}

/// Git for the watcher's own checks, which run all the time and would bury
/// the user's commands in the console.
fn unlogged(root: &Path) -> Git {
    Git::new(root, Console::default())
}

/// Which of `paths` (relative to `root`) git ignores, or `None` if git could
/// not tell.
fn check_ignore(root: &Path, paths: &[PathBuf]) -> Option<HashSet<PathBuf>> {
    let mut input = Vec::new();
    for p in paths {
        input.extend_from_slice(p.to_string_lossy().replace('\\', "/").as_bytes());
        input.push(0);
    }
    // check-ignore refuses literal pathspecs; it reads plain paths anyway.
    // Exit code 0: some ignored, 1: none ignored.
    let out = unlogged(root)
        .without_literal_pathspecs()
        .run_accepting(["check-ignore", "-z", "--stdin"], Some(&input), |o| {
            matches!(o.status, 0 | 1)
        })
        .ok()?;
    Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).split('/').collect::<PathBuf>())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_dir_filter() {
        let m = |s: &str| git_file_matters(Path::new(s));
        assert!(m("HEAD") && m("index") && m("refs/heads/main") && m("packed-refs"));
        assert!(m("worktrees/agent/HEAD") && m("worktrees/agent/index"));
        assert!(!m("objects/ab/cdef") && !m("index.lock") && !m("logs/HEAD"));
        assert!(!m("FETCH_HEAD") && !m("worktrees/agent/logs/HEAD"));
        assert!(m("config") && m("worktrees/agent/locked"));
        assert!(!m("config.lock") && !m("locked") && !m("worktrees/agent/gitdir"));
        assert_eq!(
            inside_git_dir(Path::new(".git/refs/heads/x")),
            Some(PathBuf::from("refs/heads/x"))
        );
        assert_eq!(inside_git_dir(Path::new("src/main.rs")), None);
    }

    #[test]
    fn ignored_folders_are_learned() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("target/debug/x.o"), "x").unwrap();
        std::fs::write(root.join("main.rs"), "x").unwrap();

        let mut f = Filter::new(vec![root.clone()]);
        let build = root.join("target").join("debug").join("x.o");
        assert!(!f.relevant(&[build.as_path()]));
        assert!(f.ignored.contains(&(0, PathBuf::from("target"))));
        assert!(f.relevant(&[root.join("main.rs").as_path()]));
        assert!(!f.relevant(&[root.join(".git").join("objects").join("ab").as_path()]));
        assert!(f.relevant(&[root.join(".git").join("HEAD").as_path()]));
    }

    /// macOS reports a change under the real path of a root opened through
    /// a symlink (`/var` is one to `/private/var`, where temp folders are).
    #[cfg(unix)]
    #[test]
    fn changes_under_a_root_opened_through_a_symlink_are_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&real)
            .output()
            .unwrap();
        assert!(git.status.success());
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real = std::fs::canonicalize(&real).unwrap();

        let mut f = Filter::new(vec![link.clone()]);
        assert!(f.relevant(&[real.join("main.rs").as_path()]));
        assert!(f.relevant(&[link.join("main.rs").as_path()]));
        assert!(f.relevant(&[real.join(".git").join("HEAD").as_path()]));
        assert!(!f.relevant(&[tmp.path().join("elsewhere.rs").as_path()]));
    }

    #[test]
    fn nested_worktree_changes_are_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("app");
        std::fs::create_dir(&root).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join(".gitignore"), ".claude/\n").unwrap();
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=A",
            "-c",
            "user.email=a@x",
            "commit",
            "-qm",
            "a",
        ]);
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent",
            ".claude/worktrees/agent",
        ]);
        let nested = root.join(".claude").join("worktrees").join("agent");

        let (tx, rx) = crossbeam_channel::unbounded();
        let _watcher = Watcher::new(vec![root.clone(), nested.clone()], move || {
            let _ = tx.send(());
        })
        .unwrap();
        // Write until a change is seen, in case the watch takes a moment
        // to start.
        let file = nested.join("new.txt");
        let seen = (0..20).any(|i| {
            std::fs::write(&file, i.to_string()).unwrap();
            rx.recv_timeout(Duration::from_millis(500)).is_ok()
        });
        assert!(seen);
    }
}
