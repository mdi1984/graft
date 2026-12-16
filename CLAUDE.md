# Graft — a fast git GUI for Windows (Rust + egui)

Personal replacement for Sourcetree. Goals: fast on big repos, first-class
git worktree support (for parallel AI-agent work), pleasant code review.

## Stack
- UI: eframe/egui (custom dark theme, Inter for UI, JetBrains Mono for code)
- Git reads: gix (gitoxide) for the history walk, which must be fast on big
  repos. Everything else (status via porcelain v2, refs via for-each-ref,
  worktree list, diffs, commit details) parses git.exe's machine-readable
  output, so results always match git (fsmonitor, untracked cache, config).
- Git writes: shell out to git.exe (commit, stage via apply, push/pull/fetch,
  merge, rebase, stash, worktree add/remove). Keeps hooks, config and
  Git Credential Manager working.
- File watching: notify + notify-debouncer-full (one watcher per worktree)
- Background jobs: std threads + crossbeam-channel; cancellable
- Diff: imara-diff (Histogram), word-level highlights; syntect for syntax
- Misc: serde + toml config, directories, rfd, open, tracing

## Architecture
1. UI thread: render only, never touches git/disk. Sends commands, receives results.
2. App state: Repo -> Worktrees -> status/branch/dirty/ahead-behind.
3. Job runner: background pool for git ops, graph layout, diffs.
4. Git engine: reads via gix, writes via git CLI; watcher triggers incremental refresh.

Where code goes:
- `crates/graft-core`: git and the disk, no UI. One module per area
  (`ops` stage/discard, `remote` push/pull/fetch, `slash`, `preview`,
  `conflicts`, `stash`, `worktree`, ...). `cli.rs` runs git.
- `crates/graft/src/project/`: one open repository's state and rules.
  Views send an `Action`; each feature starts its jobs and handles their
  results in its own file (`run_op`, `run_head_op` in `ops.rs`).
- `crates/graft/src/ui/`: drawing only. `ui/can.rs` answers "may this
  button act now, and if not, why".
- `crates/graft/src/app.rs`: the window, project tabs, settings, updates.

## Code rules
These kept a 129-commit cleanup busy; follow them so it isn't needed again.
1. One rule, one place. Whether an action may run, and why not, is decided
   in `ui/can.rs` or `project/`; views ask and show the reason, never
   re-check. Before adding an `if` that refuses something, search for the
   existing rule and extend it.
2. Every action carries its target. A confirm, dialog or job records the
   worktree / branch / file it is about when it is created (`Selection`),
   checks it again when it runs (`still_selected`), and never acts on
   "whatever is selected now". Follow-up questions queue through `ask`.
3. Destructive git operations re-check right before they run (delete
   branch, discard, force push, Restore): use commands that compare first
   (`update-ref -d <name> <old>`, `--force-with-lease`, applying the exact
   diff the user saw) so a change made meanwhile makes them fail, not
   destroy it.
4. git runs through one path. Every call goes through `cli.rs`; settings
   every call needs go in its `CONFIG` list, never at one call site. Pass
   refs in full (`refs/heads/x`), so a tag named like a branch can't be
   picked; pass many paths via stdin. Behavior that depends on git's
   config or version gets a test with that config.

## Windows rules
- Treat file content as bytes, not String. Respect core.autocrlf.
- Handle no-newline-at-EOF and binary files explicitly.
- Repos inside WSL (`\\wsl.localhost\<distro>\...`, see `wsl.rs`): git runs
  in the distro via `wsl.exe`; absolute paths go through `Git::path_arg` /
  `Git::native_path`; changes are polled (Windows sends no file events there).
  WSL's git can be older (Ubuntu 24.04: 2.43), e.g. `checkout`/`reset` reject
  `--end-of-options`.

## macOS
Windows comes first: a change for the Mac must not change what Windows does,
and nothing about the Mac may hold up a Windows build or release. Both are
built and tested on every commit (CI jobs `check`, `package` for Windows,
`check-macos`, `package-macos`). Windows-only code goes behind `cfg(windows)`,
and tests that spell Windows paths (`C:\...`, `\\server\share`) do so only
there. `tools/package-macos.sh` makes `dist/Graft-X.Y.Z-mac-arm64.dmg`.
- wgpu draws with Metal; programs on PATH have no extension, only an execute
  bit (`launch::find_program`).
- Started from Finder or the Dock, Graft takes PATH from the login shell
  (`native::take_login_shell_path`), so Homebrew tools and hooks work.
- What macOS would run is never opened with its default program: bundles
  (`.app`, `.pkg`, ...), `.command` and any file with an execute bit
  (`launch::MAC_RUNNABLE`, `would_run`).
- The Trash is used through NSFileManager, not Finder (no permission prompt).
- File events name the real path: a repo opened through a symlink (`/var` is
  one to `/private/var`) is matched by its resolved root too (`watch.rs`).
- Labels follow the system: Finder, Trash, Cmd, Option (`launch::FILE_MANAGER`,
  `paths::RECYCLE_BIN`, `keys::COMMAND_KEY`); saved shortcuts read on both.
- Never self-updating outside Windows (`update::SELF_UPDATING`): releases
  carry a Windows program.
- The window keeps macOS's own frame without its title bar, so the traffic
  lights are real; Graft only moves them level with the tabs, every frame
  (`window_frame::NATIVE`, `native::mac_window`). macOS drags a window by
  anything in its title bar: while the pointer is on a tab that is off.
- Still Windows-only: single instance (macOS keeps one app anyway), the job
  that stops a command's children on timeout. Cmd+Q quits without waiting
  for a running operation (the close button does wait).

## Product rules
Promises the code doesn't make obvious; keep them when changing a feature.
- Never fail silently: every git command shows in the console (Git output)
  with exit code and output; errors become readable notifications.
- Clone, fetch, push and pull show progress and can be cancelled.
- Slash never touches the current or default branch, protected patterns,
  locked worktrees, ones whose status can't be read, ones with another
  worktree inside their folder, ones that hold another repository (a
  submodule, a bare repository, or a clone even in an ignored or tracked
  folder) or edited files git is told to skip (skip-worktree,
  assume-unchanged); both checked again right before removing (these show
  under Kept, grouped by reason, never checkable); removes worktrees
  before their branches; forgets only the missing worktrees checked; "never pushed" and "no commits yet"
  start unchecked; worktrees with uncommitted work (changes, an unfinished
  merge or rebase) are only checked one by one (no "Check all") and removed
  only if unchanged since the scan (status, file content, the operation's
  files; a file it can't read keeps them); every deletion goes to the undo
  log ("Recently slashed").
- Push forces only as `--force-with-lease`; Pull follows the repo's pull
  settings, where the branch is checked out; a branch checked out nowhere
  (Pull in its menu) only fast-forwards. Reset hard asks first; Undo last commit is guarded by the reflog.
- Line staging builds a patch from the selected lines (unselected `-` become
  context, unselected `+` are dropped) and runs `git apply --cached --recount`.
  While "Ignore whitespace" hides changes (`git diff -w`), lines and hunks
  can't be staged, unstaged or discarded; whole files still can.
- Preview in main needs a clean main folder and always offers "Restore main".
- App icon "Splice": `crates/graft/assets/icon/` (SVG source; .ico + PNGs are
  generated by `cargo run -p icon-gen`).

## Working agreement
The owner does not read the code. Every change must be verified before it
lands: `cargo fmt`, `cargo clippy --workspace --all-targets` with no warnings,
`cargo test --workspace`, and launching Graft to check the screen. Git logic
gets tests against throwaway repos. One branch + PR per step, merged into
main once checks pass.
- Every bug fix comes with a test that fails without it. Before finishing,
  search for code doing the same thing: if the fix belongs there too, share
  the logic instead of fixing twice.
- Tests must not depend on the machine: throwaway repos, a test identity
  (`testing::git`), no global config where it matters. Before pushing, run
  the tests once with `GIT_CONFIG_GLOBAL` emptied (`NUL` on Windows),
  as CI has no git identity.

## Releases
- Semantic versions, one for the whole workspace (`[workspace.package] version`
  in Cargo.toml). Tags are `vX.Y.Z`; 1.0.0 is the first public release.
- To release: bump the version (plus `cargo update -w`) in a PR and merge it,
  then tag the merge commit and push the tag by hand:
  `git tag v1.2.3 <sha>` and `git push origin v1.2.3`.
- `.github/workflows/release.yml` runs on the tag: it fails unless the tag
  matches Cargo.toml, runs the tests, builds, and publishes a GitHub release
  with generated notes. `tools/package.ps1` makes the files:
  `Graft-X.Y.Z-x64.zip` (exe, LICENSE, README), `Graft-X.Y.Z-x64-setup.exe`
  (per-user Inno Setup installer from `installer/graft.iss`, used by winget),
  `graft-x64.exe` (stable name for the in-app updater) and `SHA256SUMS.txt`.
- The Mac's disk image is built beside that (`macos.yml`) and added to the
  release once it is published (`publish-macos`). It is signed and notarized
  with Philipp Pendelin's Developer ID, from the `MACOS_*` secrets listed in
  `macos.yml`; only pushes to main and version tags get them, and only the job
  that signs, never one that compiles. Without them a release has no Mac
  version, until "Re-run failed jobs".
- graft.exe links the C runtime in (`+crt-static` in `.cargo/config.toml`), so
  it runs without the Visual C++ Redistributable; winget's test machine has
  none (1.1.0 failed there with "DLL not found"). `package.ps1` fails if the
  exe still needs `VCRUNTIME140.dll` or similar. Don't set `RUSTFLAGS` for
  release builds: it replaces that setting.
- winget: the package is `mdi1984.Graft` (inno, per-user, depends on Git.Git).
  After publishing, the release workflow calls `winget.yml`, which opens the
  PR to microsoft/winget-pkgs (winget-releaser/komac, secret `WINGET_TOKEN`:
  classic token, scopes public_repo and workflow).
  Microsoft's bots and reviewers merge it, usually within days. komac copies
  the dependencies from the latest version merged there. To resend a
  release, run the Winget workflow by hand with its tag.
- In-app updater (`update.rs`): a Graft installed by the setup (its uninstall
  record names Graft's folder, see `installed.rs`) downloads the new setup
  and runs it with `/SILENT /WAITPID=<pid> /LAUNCH="<exe>"`; a zip copy swaps
  its exe. On start Graft corrects a stale DisplayVersion in that record.
  Never test the installer on the owner's machine with the real AppId: it
  replaces (and an uninstall removes) the owner's install record. CI's
  package job runs the real setup-to-setup update.
- `.github/workflows/ci.yml` checks fmt, clippy (-D warnings) and tests on
  every PR and push to main, and builds the packages (artifacts
  `graft-packages`, `graft-mac`). It also starts the built graft.exe and keeps
  a picture of its window (`graft-window`): look at it after UI changes made
  on a Mac.
