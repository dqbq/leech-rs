//! Linked Git worktree detection and local-only review.
//!
//! Ports upstream `linked_tree` (`scan.blood`) and the local half of
//! `review_tree` / `git_command` (`worktrees.blood`, v0.1.10). The online
//! GitHub PR check is out of scope here: `Review::pr` always stays
//! "PR not checked", so a clean tree keeps the default
//! "Keep · incomplete checks" verdict instead of "Review for removal".
//!
//! Review is read-only and offline by construction: git runs with no
//! shell, lazy fetch disabled, an empty allowed-protocol list, optional
//! locks off, fsmonitor off, hooks pointed at `/dev/null`, and a 6 second
//! timeout. Nothing here fetches, pushes, or deletes.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long one git invocation may run before it is killed (upstream
/// `std.sys.timeout(cmd, 6_000_000_000)`).
const GIT_TIMEOUT: Duration = Duration::from_secs(6);

/// Parse the contents of a `.git` *file* and return the linked worktree's
/// gitdir, or `None` if it is not one.
///
/// Upstream rule (`linked_tree` in `scan.blood`): the trimmed content is a
/// single line starting with `"gitdir: "`, and splitting that line on `/`
/// (after turning backslashes into slashes, for Windows paths) gives at
/// least three parts whose second-to-last part is exactly `"worktrees"`.
/// That shape — `<repo>/.git/worktrees/<name>` — is what distinguishes a
/// linked worktree from a submodule (`<repo>/.git/modules/<name>`) and
/// from a main checkout (which has a `.git` directory, not a file).
///
/// The returned path is as written in the file (after the prefix,
/// trimmed); backslashes are preserved. Resolving a relative path is the
/// caller's job (see [`linked_gitdir`]).
pub fn parse_gitdir_file(content: &str) -> Option<PathBuf> {
    let line = content.trim();
    if line.contains('\n') {
        return None;
    }
    let path = line.strip_prefix("gitdir: ")?.trim();
    if path.is_empty() {
        return None;
    }
    let normalized = line.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.len() < 3 || parts[parts.len() - 2] != "worktrees" {
        return None;
    }
    Some(PathBuf::from(path))
}

/// If `folder` is a linked Git worktree, return its gitdir.
///
/// Reads `folder/.git` only when it is a regular file — a directory (main
/// checkout), a symlink, or anything else yields `None` — at most 4096
/// bytes, lossy UTF-8, parsed by [`parse_gitdir_file`]. A relative gitdir
/// is resolved against `folder` (joined as written, `..` not normalized).
///
/// Deviation from upstream: `linked_tree` opens `.git` with `O_NOFOLLOW`
/// relative to the directory it just listed and rejects dataless files on
/// macOS. Std-only Rust has no portable `O_NOFOLLOW`, so this checks
/// `symlink_metadata` before opening; a swap between the check and the
/// open is not defended against. The scan calls this only when `.git` was
/// already seen as a regular file, which narrows that window further.
pub fn linked_gitdir(folder: &Path) -> Option<PathBuf> {
    let git_file = folder.join(".git");
    let metadata = fs::symlink_metadata(&git_file).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let file = fs::File::open(&git_file).ok()?;
    let mut bytes = Vec::new();
    file.take(4096).read_to_end(&mut bytes).ok()?;
    let content = String::from_utf8_lossy(&bytes);
    let gitdir = parse_gitdir_file(&content)?;
    if gitdir.is_absolute() {
        Some(gitdir)
    } else {
        Some(folder.join(gitdir))
    }
}

/// Local review of one linked worktree. Field defaults are upstream's:
/// every check that could not run leaves its "unknown" text in place, and
/// the verdict only ever moves away from "Keep" toward a more specific
/// "Keep" reason in this local-only port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub branch: String,
    pub local: String,
    pub remote: String,
    pub pr: String,
    pub verdict: String,
}

impl Default for Review {
    fn default() -> Review {
        Review {
            branch: "Unknown branch".to_owned(),
            local: "Local state unknown".to_owned(),
            remote: "Remote state unknown".to_owned(),
            pr: "PR not checked".to_owned(),
            verdict: "Keep · incomplete checks".to_owned(),
        }
    }
}

/// Runs git in a worktree. `git` returns trimmed stdout on success;
/// `git_raw` returns `(stdout, stderr)` untrimmed on success. Both return
/// `None` on any failure (spawn error, non-zero exit, timeout).
///
/// The default `git_raw` delegates to `git` with empty stderr, which is
/// only correct for runners that cannot produce stderr separately; the
/// real runner overrides it because `review_tree` treats status stderr
/// as "local state incomplete".
pub trait GitRunner {
    fn git(&self, path: &Path, args: &[&str]) -> Option<String>;

    fn git_raw(&self, path: &Path, args: &[&str]) -> Option<(String, String)> {
        self.git(path, args).map(|out| (out, String::new()))
    }
}

/// The production [`GitRunner`]: the system git, invoked exactly as
/// upstream `git_command` does.
///
/// On Unix git runs through `env` so `GIT_NO_LAZY_FETCH=1` and
/// `GIT_ALLOW_PROTOCOL=` (empty: no transport protocols at all) are set
/// without a shell; git older than 2.45, including Apple Git, rejects the
/// `--no-lazy-fetch` flag and may ignore the variable, hence the env
/// route. macOS uses `/usr/bin/git` via `/usr/bin/env`, Linux uses plain
/// `git` via `env`. Windows uses the fixed Git for Windows path with
/// `--no-lazy-fetch`, as upstream. Every invocation then gets
/// `--no-optional-locks -c core.fsmonitor=false
/// -c core.hooksPath=/dev/null -C <path>` before the caller's args.
pub struct SystemGit;

fn git_command(path: &Path, args: &[&str]) -> Command {
    let mut cmd;
    #[cfg(windows)]
    {
        cmd = Command::new("C:\\Program Files\\Git\\cmd\\git.exe");
        cmd.arg("--no-lazy-fetch");
    }
    #[cfg(not(windows))]
    {
        let (env_bin, git_bin) = if cfg!(target_os = "macos") {
            ("/usr/bin/env", "/usr/bin/git")
        } else if cfg!(target_os = "linux") {
            ("env", "git")
        } else {
            ("/usr/bin/env", "git")
        };
        cmd = Command::new(env_bin);
        cmd.args(["GIT_NO_LAZY_FETCH=1", "GIT_ALLOW_PROTOCOL=", git_bin]);
    }
    cmd.args([
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-C",
    ]);
    cmd.arg(path);
    cmd.args(args);
    cmd
}

/// Drain a pipe on its own thread so a chatty git cannot deadlock against
/// a full pipe buffer while we poll for exit.
fn spawn_reader<R: Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

impl GitRunner for SystemGit {
    fn git(&self, path: &Path, args: &[&str]) -> Option<String> {
        self.git_raw(path, args)
            .map(|(stdout, _)| stdout.trim().to_owned())
    }

    fn git_raw(&self, path: &Path, args: &[&str]) -> Option<(String, String)> {
        let mut child = git_command(path, args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        let stdout_thread = child.stdout.take().map(spawn_reader);
        let stderr_thread = child.stderr.take().map(spawn_reader);
        let deadline = Instant::now() + GIT_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let stdout = stdout_thread
                        .map(|t| t.join().unwrap_or_default())
                        .unwrap_or_default();
                    let stderr = stderr_thread
                        .map(|t| t.join().unwrap_or_default())
                        .unwrap_or_default();
                    if !status.success() {
                        return None;
                    }
                    return Some((
                        String::from_utf8_lossy(&stdout).into_owned(),
                        String::from_utf8_lossy(&stderr).into_owned(),
                    ));
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        // Timed out: kill and reap, but do not join the
                        // reader threads — a grandchild holding the pipe
                        // open must not stretch the timeout. The detached
                        // threads end when the pipe closes.
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
    }
}

/// Whether a gitdir marker file counts as present. Upstream writes
/// `Fs.exists(...) ?? true` for `locked` and the in-progress markers: an
/// error other than "not there" counts as present, so a marker we cannot
/// stat keeps the worktree. (`commondir` is the opposite upstream,
/// `?? false`, and uses plain `exists()` in [`review_tree`].)
fn marker_present(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Review one linked worktree with local, cached information only —
/// upstream `review_tree(path, online = false)`.
///
/// Anything that fails leaves the corresponding [`Review`] default in
/// place; a path whose absolute gitdir is not under a `worktrees/`
/// directory with a `commondir` file, or whose `HEAD` does not resolve,
/// returns the all-default review. Remote state comes from cached refs
/// only (`@{upstream}` / `branch -r --contains`), never the network, and
/// `pr` stays "PR not checked".
///
/// Verdict precedence, upstream minus the PR rungs: locked, Git operation
/// in progress, detached HEAD, local changes or ignored files, local
/// state not clean, commits ahead of upstream, branch unknown — otherwise
/// the default "Keep · incomplete checks" (the PR was never checked, so
/// local evidence alone never clears a worktree for removal).
pub fn review_tree(path: &Path, runner: &dyn GitRunner) -> Review {
    let mut r = Review::default();
    let Some(dir) = runner.git(path, &["rev-parse", "--absolute-git-dir"]) else {
        return r;
    };
    let gitdir = Path::new(&dir);
    if !dir.contains("/worktrees/") || !gitdir.join("commondir").exists() {
        return r;
    }
    let Some(head) = runner.git(path, &["rev-parse", "--verify", "HEAD"]) else {
        return r;
    };
    if head.is_empty() {
        return r;
    }

    let mut branch_known = false;
    let mut detached = false;
    if let Some(branch) = runner.git(path, &["branch", "--show-current"]) {
        branch_known = true;
        if branch.is_empty() {
            r.branch = "Detached HEAD".to_owned();
            detached = true;
        } else {
            r.branch = branch;
        }
    }

    let locked = marker_present(&gitdir.join("locked"));
    let mut in_progress = false;
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "index.lock",
    ] {
        if marker_present(&gitdir.join(marker)) {
            in_progress = true;
        }
    }

    if let Some((stdout, stderr)) = runner.git_raw(
        path,
        &[
            "status",
            "--porcelain=v1",
            "--untracked-files=normal",
            "--ignored=matching",
            "--ignore-submodules=none",
        ],
    ) {
        let incomplete = !stderr.trim().is_empty();
        r.local = if incomplete {
            "Local state incomplete".to_owned()
        } else {
            "Clean".to_owned()
        };
        for line in stdout.split('\n') {
            if line.trim().is_empty() {
                continue;
            }
            if line.starts_with("!! ") {
                if !incomplete {
                    r.local = "Ignored files present".to_owned();
                }
            } else {
                r.local = "Local changes or untracked files".to_owned();
                break;
            }
        }
    }

    let upstream = runner
        .git(path, &["rev-parse", "--symbolic-full-name", "@{upstream}"])
        .unwrap_or_default();
    let ahead = if upstream.starts_with("refs/remotes/") {
        runner.git(path, &["rev-list", "--count", "@{upstream}..HEAD"])
    } else {
        None
    };
    if let Some(n) = ahead {
        r.remote = if n == "0" {
            "On upstream · cached".to_owned()
        } else {
            format!("{n} ahead of upstream · cached")
        };
    } else if let Some(refs) = runner.git(path, &["branch", "-r", "--contains", &head]) {
        r.remote = if refs.is_empty() {
            "No cached remote contains HEAD".to_owned()
        } else {
            "On a remote branch · cached".to_owned()
        };
    }

    if locked {
        r.verdict = "Keep · locked worktree".to_owned();
    } else if in_progress {
        r.verdict = "Keep · Git operation in progress".to_owned();
    } else if detached {
        r.verdict = "Keep · detached HEAD".to_owned();
    } else if r.local == "Local changes or untracked files" || r.local == "Ignored files present" {
        r.verdict = "Keep · inspect local files".to_owned();
    } else if r.local != "Clean" {
        r.verdict = "Keep · incomplete checks".to_owned();
    } else if r.remote.contains("ahead") {
        r.verdict = "Keep · commits ahead".to_owned();
    } else if !branch_known {
        r.verdict = "Keep · incomplete checks".to_owned();
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const STATUS_ARGS: &str = "status --porcelain=v1 --untracked-files=normal --ignored=matching --ignore-submodules=none";

    fn fixture(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("leech-rs-worktrees-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Fake git: canned answers keyed by the joined argument list.
    /// Tests never run real git.
    #[derive(Default)]
    struct FakeGit {
        responses: HashMap<String, Option<String>>,
        raw_responses: HashMap<String, Option<(String, String)>>,
    }

    impl FakeGit {
        fn set(&mut self, args: &str, out: Option<&str>) {
            self.responses
                .insert(args.to_owned(), out.map(str::to_owned));
        }

        fn set_raw(&mut self, args: &str, out: Option<(&str, &str)>) {
            self.raw_responses.insert(
                args.to_owned(),
                out.map(|(stdout, stderr)| (stdout.to_owned(), stderr.to_owned())),
            );
        }
    }

    impl GitRunner for FakeGit {
        fn git(&self, _path: &Path, args: &[&str]) -> Option<String> {
            self.responses.get(&args.join(" ")).cloned().flatten()
        }

        fn git_raw(&self, _path: &Path, args: &[&str]) -> Option<(String, String)> {
            self.raw_responses.get(&args.join(" ")).cloned().flatten()
        }
    }

    /// A gitdir shaped like a linked worktree's, with its `commondir`.
    fn make_gitdir(root: &Path) -> PathBuf {
        let gitdir = root.join("repo/.git/worktrees/feature");
        fs::create_dir_all(&gitdir).unwrap();
        fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        gitdir
    }

    /// Fake answers for a clean worktree on branch `feature`, even with
    /// its cached upstream. Tests mutate one answer at a time.
    fn clean_fake(gitdir: &Path) -> FakeGit {
        let mut fake = FakeGit::default();
        fake.set(
            "rev-parse --absolute-git-dir",
            Some(&gitdir.to_string_lossy()),
        );
        fake.set("rev-parse --verify HEAD", Some("abc123"));
        fake.set("branch --show-current", Some("feature"));
        fake.set_raw(STATUS_ARGS, Some(("", "")));
        fake.set(
            "rev-parse --symbolic-full-name @{upstream}",
            Some("refs/remotes/origin/feature"),
        );
        fake.set("rev-list --count @{upstream}..HEAD", Some("0"));
        fake
    }

    #[test]
    fn parse_gitdir_file_accepts_linked_worktrees() {
        assert_eq!(
            parse_gitdir_file("gitdir: /home/u/repo/.git/worktrees/feature\n"),
            Some(PathBuf::from("/home/u/repo/.git/worktrees/feature"))
        );
        assert_eq!(
            parse_gitdir_file("gitdir: ../repo/.git/worktrees/feature"),
            Some(PathBuf::from("../repo/.git/worktrees/feature"))
        );
        // Windows separators pass the part check; the path is returned
        // exactly as written.
        assert_eq!(
            parse_gitdir_file("gitdir: C:\\repo\\.git\\worktrees\\feature\r\n"),
            Some(PathBuf::from("C:\\repo\\.git\\worktrees\\feature"))
        );
    }

    #[test]
    fn parse_gitdir_file_rejects_everything_else() {
        // Submodule: points into modules/, not worktrees/.
        assert_eq!(
            parse_gitdir_file("gitdir: /home/u/repo/.git/modules/sub"),
            None
        );
        // Main checkout shape and plain config content.
        assert_eq!(parse_gitdir_file("gitdir: /home/u/repo/.git"), None);
        assert_eq!(
            parse_gitdir_file("[core]\n\trepositoryformatversion = 0\n"),
            None
        );
        assert_eq!(parse_gitdir_file(""), None);
        // Prefix must be exactly "gitdir: ".
        assert_eq!(parse_gitdir_file("gitdir:/x/.git/worktrees/y"), None);
        // A second line disqualifies the file.
        assert_eq!(
            parse_gitdir_file("gitdir: /x/.git/worktrees/y\nextra"),
            None
        );
        // "worktrees" must be the second-to-last part.
        assert_eq!(parse_gitdir_file("gitdir: /x/.git/worktrees/y/sub"), None);
        assert_eq!(parse_gitdir_file("gitdir: worktrees/y"), None);
    }

    #[test]
    fn linked_gitdir_reads_git_file() {
        let root = fixture("linked-file");
        let folder = root.join("wt");
        fs::create_dir_all(&folder).unwrap();

        fs::write(
            folder.join(".git"),
            "gitdir: /home/u/repo/.git/worktrees/feature\n",
        )
        .unwrap();
        assert_eq!(
            linked_gitdir(&folder),
            Some(PathBuf::from("/home/u/repo/.git/worktrees/feature"))
        );

        // Relative gitdirs resolve against the folder.
        fs::write(
            folder.join(".git"),
            "gitdir: ../repo/.git/worktrees/feature\n",
        )
        .unwrap();
        assert_eq!(
            linked_gitdir(&folder),
            Some(folder.join("../repo/.git/worktrees/feature"))
        );

        // Submodule pointer: not a linked worktree.
        fs::write(folder.join(".git"), "gitdir: ../repo/.git/modules/sub\n").unwrap();
        assert_eq!(linked_gitdir(&folder), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn linked_gitdir_rejects_dir_missing_and_symlink() {
        let root = fixture("linked-rejects");
        let folder = root.join("wt");
        fs::create_dir_all(&folder).unwrap();

        // No .git at all.
        assert_eq!(linked_gitdir(&folder), None);

        // .git directory: a main checkout.
        fs::create_dir_all(folder.join(".git")).unwrap();
        assert_eq!(linked_gitdir(&folder), None);
        fs::remove_dir_all(folder.join(".git")).unwrap();

        // .git symlink to a valid marker file: still not followed.
        #[cfg(unix)]
        {
            let target = root.join("marker");
            fs::write(&target, "gitdir: /home/u/repo/.git/worktrees/feature\n").unwrap();
            std::os::unix::fs::symlink(&target, folder.join(".git")).unwrap();
            assert_eq!(linked_gitdir(&folder), None);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_clean_on_upstream_keeps_default_verdict() {
        let root = fixture("review-clean");
        let gitdir = make_gitdir(&root);
        let fake = clean_fake(&gitdir);
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.branch, "feature");
        assert_eq!(r.local, "Clean");
        assert_eq!(r.remote, "On upstream · cached");
        assert_eq!(r.pr, "PR not checked");
        // Local evidence alone never clears removal: the PR is unchecked.
        assert_eq!(r.verdict, "Keep · incomplete checks");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_dirty_and_ignored() {
        let root = fixture("review-dirty");
        let gitdir = make_gitdir(&root);

        let mut fake = clean_fake(&gitdir);
        fake.set_raw(STATUS_ARGS, Some((" M src.rs\n?? new.txt\n", "")));
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.local, "Local changes or untracked files");
        assert_eq!(r.verdict, "Keep · inspect local files");

        let mut fake = clean_fake(&gitdir);
        fake.set_raw(STATUS_ARGS, Some(("!! target/\n", "")));
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.local, "Ignored files present");
        assert_eq!(r.verdict, "Keep · inspect local files");

        // Ignored first, then a real change: the change wins (upstream
        // loop order).
        let mut fake = clean_fake(&gitdir);
        fake.set_raw(STATUS_ARGS, Some(("!! target/\n?? new.txt\n", "")));
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.local, "Local changes or untracked files");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_status_stderr_is_incomplete() {
        let root = fixture("review-stderr");
        let gitdir = make_gitdir(&root);

        let mut fake = clean_fake(&gitdir);
        fake.set_raw(
            STATUS_ARGS,
            Some(("", "warning: could not open directory\n")),
        );
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.local, "Local state incomplete");
        assert_eq!(r.verdict, "Keep · incomplete checks");

        // Ignored lines do not overwrite the incomplete state...
        let mut fake = clean_fake(&gitdir);
        fake.set_raw(STATUS_ARGS, Some(("!! target/\n", "warning: x\n")));
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.local, "Local state incomplete");

        // ...but a real change line does (upstream loop).
        let mut fake = clean_fake(&gitdir);
        fake.set_raw(STATUS_ARGS, Some((" M src.rs\n", "warning: x\n")));
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.local, "Local changes or untracked files");
        assert_eq!(r.verdict, "Keep · inspect local files");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_status_failure_leaves_local_unknown() {
        let root = fixture("review-status-fail");
        let gitdir = make_gitdir(&root);
        let mut fake = clean_fake(&gitdir);
        fake.set_raw(STATUS_ARGS, None);
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.local, "Local state unknown");
        assert_eq!(r.verdict, "Keep · incomplete checks");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_detached_locked_and_in_progress() {
        let root = fixture("review-markers");
        let gitdir = make_gitdir(&root);

        let mut fake = clean_fake(&gitdir);
        fake.set("branch --show-current", Some(""));
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.branch, "Detached HEAD");
        assert_eq!(r.verdict, "Keep · detached HEAD");

        // Locked outranks even a dirty tree.
        fs::write(gitdir.join("locked"), "").unwrap();
        let mut fake = clean_fake(&gitdir);
        fake.set_raw(STATUS_ARGS, Some((" M src.rs\n", "")));
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.verdict, "Keep · locked worktree");
        fs::remove_file(gitdir.join("locked")).unwrap();

        fs::write(gitdir.join("MERGE_HEAD"), "abc123\n").unwrap();
        let fake = clean_fake(&gitdir);
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.verdict, "Keep · Git operation in progress");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_ahead_of_upstream() {
        let root = fixture("review-ahead");
        let gitdir = make_gitdir(&root);
        let mut fake = clean_fake(&gitdir);
        fake.set("rev-list --count @{upstream}..HEAD", Some("3"));
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.remote, "3 ahead of upstream · cached");
        assert_eq!(r.verdict, "Keep · commits ahead");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_without_upstream_uses_cached_remote_branches() {
        let root = fixture("review-no-upstream");
        let gitdir = make_gitdir(&root);

        let mut fake = clean_fake(&gitdir);
        fake.set("rev-parse --symbolic-full-name @{upstream}", None);
        fake.set("branch -r --contains abc123", Some("origin/feature"));
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.remote, "On a remote branch · cached");

        let mut fake = clean_fake(&gitdir);
        fake.set("rev-parse --symbolic-full-name @{upstream}", None);
        fake.set("branch -r --contains abc123", Some(""));
        let r = review_tree(&root.join("wt"), &fake);
        assert_eq!(r.remote, "No cached remote contains HEAD");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_non_worktree_returns_defaults() {
        let root = fixture("review-non-worktree");
        let gitdir = make_gitdir(&root);

        // Main checkout gitdir: no "/worktrees/" in the path.
        let mut fake = clean_fake(&gitdir);
        fake.set(
            "rev-parse --absolute-git-dir",
            Some(&root.join("repo/.git").to_string_lossy()),
        );
        assert_eq!(review_tree(&root.join("wt"), &fake), Review::default());

        // Worktrees-shaped gitdir without commondir.
        fs::remove_file(gitdir.join("commondir")).unwrap();
        let fake = clean_fake(&gitdir);
        assert_eq!(review_tree(&root.join("wt"), &fake), Review::default());

        // git itself failing.
        let fake = FakeGit::default();
        assert_eq!(review_tree(&root.join("wt"), &fake), Review::default());

        let _ = fs::remove_dir_all(&root);
    }
}
