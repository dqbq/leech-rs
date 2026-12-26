//! Linked Git worktree detection and review.
//!
//! Ports upstream `linked_tree` (`scan.blood`) and `review_tree` /
//! `git_command` / `github_slug` / `github_at` / `pr_status`
//! (`worktrees.blood`, v0.1.10). [`review_tree`] is the offline half
//! (`online = false`): `Review::pr` stays "PR not checked", so a clean
//! tree keeps the default "Keep · incomplete checks" verdict instead of
//! "Review for removal". [`review_tree_online`] adds the GitHub leg
//! (`online = true`) through the `gh` CLI.
//!
//! Review is read-only: git runs with no shell, lazy fetch disabled, an
//! empty allowed-protocol list, optional locks off, fsmonitor off, hooks
//! pointed at `/dev/null`, and a 6 second timeout. The online leg never
//! fetches either; it only asks `gh` (10 second timeout, no shell) about
//! the exact HEAD commit. Nothing here pushes or deletes.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long one git invocation may run before it is killed (upstream
/// `std.sys.timeout(cmd, 6_000_000_000)`).
const GIT_TIMEOUT: Duration = Duration::from_secs(6);

/// How long one `gh` invocation may run before it is killed (upstream
/// `std.sys.timeout(cmd, 10_000_000_000)` in `github_at`).
const GH_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Review of one linked worktree. Field defaults are upstream's: every
/// check that could not run leaves its "unknown" text in place, and the
/// verdict only ever moves away from "Keep" for a merged PR with an
/// unchanged HEAD in the online review.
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

/// Run one command with no shell and a hard timeout, returning
/// `(stdout, stderr)` untrimmed on a zero exit. `None` on any failure:
/// spawn error, non-zero exit, or timeout (the child is killed and
/// reaped). Shared by [`SystemGit`] and [`SystemGh`]; upstream's
/// `run_output` / `output` pair.
fn run_command(mut cmd: Command, timeout: Duration) -> Option<(String, String)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout_thread = child.stdout.take().map(spawn_reader);
    let stderr_thread = child.stderr.take().map(spawn_reader);
    let deadline = Instant::now() + timeout;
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

impl GitRunner for SystemGit {
    fn git(&self, path: &Path, args: &[&str]) -> Option<String> {
        self.git_raw(path, args)
            .map(|(stdout, _)| stdout.trim().to_owned())
    }

    fn git_raw(&self, path: &Path, args: &[&str]) -> Option<(String, String)> {
        run_command(git_command(path, args), GIT_TIMEOUT)
    }
}

/// Runs the GitHub CLI. `gh` returns trimmed stdout on success and
/// `None` on any failure (spawn error, non-zero exit, timeout), exactly
/// like upstream `output` over `github_at`'s command. Arguments are
/// passed as an argv vector, never through a shell.
pub trait GhRunner {
    fn gh(&self, args: &[&str]) -> Option<String>;
}

/// The production [`GhRunner`]: the system `gh`, or the fixed GitHub CLI
/// install path on Windows, as upstream `github_at`. No shell, 10 second
/// timeout, killed on timeout; the caller supplies the full argv
/// (`api --hostname github.com repos/<slug>/commits/<head>/<endpoint>
/// --jq <query>`), so the hostname is pinned by the caller, not by
/// whatever host `gh` might default to.
pub struct SystemGh;

impl GhRunner for SystemGh {
    fn gh(&self, args: &[&str]) -> Option<String> {
        #[cfg(windows)]
        let mut cmd = Command::new("C:\\Program Files\\GitHub CLI\\gh.exe");
        #[cfg(not(windows))]
        let mut cmd = Command::new("gh");
        cmd.args(args);
        run_command(cmd, GH_TIMEOUT).map(|(stdout, _)| stdout.trim().to_owned())
    }
}

/// Only a literal github.com origin may supply an API path. Ported
/// exactly from upstream `github_slug`: the URL must start with one of
/// `https://github.com/`, `git@github.com:`, or
/// `ssh://git@github.com/` (no other host, no userinfo, no port, no
/// case folding); a single trailing `.git` is stripped; the remainder
/// must be exactly two `/`-separated parts, each non-empty, neither
/// `.` nor `..`, and made only of ASCII alphanumerics, `-`, `_`, `.`.
/// Anything else — `github.com.evil`, extra path segments, spaces,
/// query strings — is `None`, so a hostile or merely unusual origin URL
/// can never steer the `gh api` path.
pub fn github_slug(url: &str) -> Option<String> {
    for prefix in [
        "https://github.com/",
        "git@github.com:",
        "ssh://git@github.com/",
    ] {
        let Some(rest) = url.strip_prefix(prefix) else {
            continue;
        };
        let slug = rest.strip_suffix(".git").unwrap_or(rest);
        let parts: Vec<&str> = slug.split('/').collect();
        if parts.len() != 2 {
            return None;
        }
        for part in parts {
            if part.is_empty() || part == "." || part == ".." {
                return None;
            }
            if !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
            {
                return None;
            }
        }
        return Some(slug.to_owned());
    }
    None
}

/// Whether `remotes` (the output of `git remote`, one name per line)
/// lists `name`. Upstream `has_remote`.
fn has_remote(remotes: &str, name: &str) -> bool {
    remotes.lines().any(|line| line.trim() == name)
}

/// Ask GitHub about one commit: upstream `github_at`. The endpoint path
/// is built only from the validated `slug`, the resolved `head`, and a
/// fixed endpoint name; `--hostname github.com` pins the host.
fn github_at(
    gh: &dyn GhRunner,
    slug: &str,
    head: &str,
    endpoint: &str,
    query: &str,
) -> Option<String> {
    let path = format!("repos/{slug}/commits/{head}/{endpoint}");
    gh.gh(&["api", "--hostname", "github.com", &path, "--jq", query])
}

/// Summarize the PRs associated with a commit from `gh` TSV rows of
/// `head<TAB>state<TAB>number`, where state is `open`, `merged`, or
/// `closed` (the jq query in [`review_tree_online`] maps `merged_at` to
/// `merged`). Ported exactly from upstream `pr_status`:
///
/// - only rows whose head is exactly `head` count — a PR that contains
///   the commit but has a different head is weaker evidence;
/// - an exact-head open PR wins immediately, wherever it appears;
/// - otherwise merged outranks closed, whichever order they appear in;
/// - malformed rows (not exactly three fields) are skipped;
/// - no rows at all is "No PR for this commit"; rows with no exact-head
///   match (or only an unrecognized state) is "No exact PR head".
pub fn pr_status(rows: &str, head: &str) -> String {
    let mut text = if rows.is_empty() {
        "No PR for this commit".to_owned()
    } else {
        "No exact PR head".to_owned()
    };
    for row in rows.split('\n') {
        let parts: Vec<&str> = row.split('\t').collect();
        if parts.len() != 3 || parts[0] != head {
            continue;
        }
        if parts[1] == "open" {
            return format!("Open PR #{}", parts[2]);
        }
        if parts[1] == "merged" {
            text = format!("Merged PR #{}", parts[2]);
        }
        if parts[1] == "closed" && !text.starts_with("Merged") {
            text = format!("Closed PR #{}", parts[2]);
        }
    }
    text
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
#[cfg(test)]
pub fn review_tree(path: &Path, runner: &dyn GitRunner) -> Review {
    review_tree_inner(path, runner, None)
}

/// Review one linked worktree with the online GitHub check — upstream
/// `review_tree(path, online = true)`. The local half is exactly
/// [`review_tree`]; the online leg then runs, in upstream order:
///
/// - `git remote` fails: `pr` is "GitHub origin unknown";
/// - no `origin` remote: `pr` is "No GitHub origin";
/// - `git remote get-url origin` fails: `pr` is "GitHub origin unknown";
/// - the origin URL is not a literal github.com URL ([`github_slug`]):
///   `pr` is "No GitHub origin";
/// - otherwise `gh` is asked, independently, for
///   `branches-where-head` (a non-empty answer replaces `remote` with
///   "At a GitHub branch tip · live", even over a cached "ahead" note —
///   the live tip is the fresher fact) and for `pulls` with the exact
///   upstream jq query, whose TSV rows [`pr_status`] summarizes. A
///   failed `pulls` query leaves `pr` as
///   "GitHub unavailable · check gh"; a failed branch-tip query simply
///   keeps the cached remote text. A deleted remote branch does not
///   disprove a merge, so the PR check never depends on the branch one.
///
/// Full verdict precedence, upstream: locked, Git operation in progress,
/// detached HEAD, local changes or ignored files, local state not clean,
/// open PR ("Keep · PR in progress"), commits ahead of upstream, branch
/// unknown, and finally a merged PR whose HEAD still resolves to the
/// exact commit that was checked (`git rev-parse HEAD` re-verified) —
/// "Review for removal · merged". Every other outcome keeps a "Keep"
/// verdict; in particular a merged PR with a moved HEAD, a closed PR,
/// or any GitHub failure never clears a worktree for removal.
pub fn review_tree_online(path: &Path, runner: &dyn GitRunner, gh: &dyn GhRunner) -> Review {
    review_tree_inner(path, runner, Some(gh))
}

/// Whether an absolute gitdir names a linked worktree's private dir
/// (`<repo>/.git/worktrees/<name>`). `git rev-parse
/// --absolute-git-dir` prints backslashes on Windows, so separators
/// are normalized before the `/worktrees/` check — without this every
/// Windows worktree reviewed as "not a worktree".
fn is_worktree_gitdir(dir: &str) -> bool {
    dir.replace('\\', "/").contains("/worktrees/")
}

/// Shared body of [`review_tree`] and [`review_tree_online`];
/// `gh = None` is upstream `online = false`.
fn review_tree_inner(path: &Path, runner: &dyn GitRunner, gh: Option<&dyn GhRunner>) -> Review {
    let mut r = Review::default();
    let Some(dir) = runner.git(path, &["rev-parse", "--absolute-git-dir"]) else {
        return r;
    };
    let gitdir = Path::new(&dir);
    if !is_worktree_gitdir(&dir) || !gitdir.join("commondir").exists() {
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

    if let Some(gh) = gh {
        match runner.git(path, &["remote"]) {
            None => r.pr = "GitHub origin unknown".to_owned(),
            Some(remotes) if !has_remote(&remotes, "origin") => {
                r.pr = "No GitHub origin".to_owned();
            }
            Some(_) => match runner.git(path, &["remote", "get-url", "origin"]) {
                None => r.pr = "GitHub origin unknown".to_owned(),
                Some(url) => match github_slug(&url) {
                    None => r.pr = "No GitHub origin".to_owned(),
                    Some(slug) => {
                        // A deleted remote branch does not disprove a
                        // merge. Check the PR independently.
                        if let Some(names) =
                            github_at(gh, &slug, &head, "branches-where-head", ".[].name")
                            && !names.is_empty()
                        {
                            r.remote = "At a GitHub branch tip · live".to_owned();
                        }
                        let query = ".[] | [.head.sha, (if .merged_at then \"merged\" else .state end), .number] | @tsv";
                        r.pr = match github_at(gh, &slug, &head, "pulls", query) {
                            Some(rows) => pr_status(&rows, &head),
                            None => "GitHub unavailable · check gh".to_owned(),
                        };
                    }
                },
            },
        }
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
    } else if r.pr.starts_with("Open") {
        r.verdict = "Keep · PR in progress".to_owned();
    } else if r.remote.contains("ahead") {
        r.verdict = "Keep · commits ahead".to_owned();
    } else if !branch_known {
        r.verdict = "Keep · incomplete checks".to_owned();
    } else if r.pr.starts_with("Merged")
        && runner.git(path, &["rev-parse", "HEAD"]).as_deref() == Some(head.as_str())
    {
        r.verdict = "Review for removal · merged".to_owned();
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
        calls: std::cell::RefCell<Vec<String>>,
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
            self.calls.borrow_mut().push(args.join(" "));
            self.responses.get(&args.join(" ")).cloned().flatten()
        }

        fn git_raw(&self, _path: &Path, args: &[&str]) -> Option<(String, String)> {
            self.calls.borrow_mut().push(args.join(" "));
            self.raw_responses.get(&args.join(" ")).cloned().flatten()
        }
    }

    /// Fake `gh`: canned answers keyed by the joined argument list.
    /// Tests never run real `gh` or touch the network.
    #[derive(Default)]
    struct FakeGh {
        responses: HashMap<String, Option<String>>,
        calls: std::cell::RefCell<Vec<String>>,
    }

    impl FakeGh {
        fn set(&mut self, args: &str, out: Option<&str>) {
            self.responses
                .insert(args.to_owned(), out.map(str::to_owned));
        }
    }

    impl GhRunner for FakeGh {
        fn gh(&self, args: &[&str]) -> Option<String> {
            self.calls.borrow_mut().push(args.join(" "));
            self.responses.get(&args.join(" ")).cloned().flatten()
        }
    }

    const BRANCHES_ARGS: &str = "api --hostname github.com repos/octo/hello/commits/abc123/branches-where-head --jq .[].name";
    const PULLS_ARGS: &str = "api --hostname github.com repos/octo/hello/commits/abc123/pulls --jq .[] | [.head.sha, (if .merged_at then \"merged\" else .state end), .number] | @tsv";

    /// [`clean_fake`] plus a github.com `origin` and an unchanged HEAD,
    /// ready for the online leg. Tests mutate one answer at a time.
    fn clean_online_fake(gitdir: &Path) -> FakeGit {
        let mut fake = clean_fake(gitdir);
        fake.set("remote", Some("origin"));
        fake.set(
            "remote get-url origin",
            Some("https://github.com/octo/hello.git"),
        );
        fake.set("rev-parse HEAD", Some("abc123"));
        fake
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
    fn worktree_gitdir_accepts_windows_separators() {
        assert!(is_worktree_gitdir("/repo/.git/worktrees/wt"));
        // `git rev-parse --absolute-git-dir` on Windows.
        assert!(is_worktree_gitdir("C:\\repo\\.git\\worktrees\\wt"));
        assert!(is_worktree_gitdir("C:/repo/.git\\worktrees/wt"));
        assert!(!is_worktree_gitdir("C:\\repo\\.git"));
        assert!(!is_worktree_gitdir("/repo/.git/modules/sub"));
        assert!(!is_worktree_gitdir("/repo/worktrees"));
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

        // An absolute gitdir is returned as written. On Windows a
        // leading-slash path is only root-relative (no drive), so
        // `is_absolute` is false and joining would graft it onto
        // the folder's drive; git writes a drive letter there.
        #[cfg(windows)]
        let (content, expected) = (
            "gitdir: C:/home/u/repo/.git/worktrees/feature\n",
            PathBuf::from("C:/home/u/repo/.git/worktrees/feature"),
        );
        #[cfg(not(windows))]
        let (content, expected) = (
            "gitdir: /home/u/repo/.git/worktrees/feature\n",
            PathBuf::from("/home/u/repo/.git/worktrees/feature"),
        );
        fs::write(folder.join(".git"), content).unwrap();
        assert_eq!(linked_gitdir(&folder), Some(expected));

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

    #[test]
    fn github_slug_accepts_literal_github_urls() {
        for (url, slug) in [
            ("https://github.com/octo/hello", "octo/hello"),
            ("https://github.com/octo/hello.git", "octo/hello"),
            ("git@github.com:octo/hello", "octo/hello"),
            ("git@github.com:octo/hello.git", "octo/hello"),
            ("ssh://git@github.com/octo/hello", "octo/hello"),
            ("ssh://git@github.com/octo/hello.git", "octo/hello"),
            // Dots, dashes and underscores are legal part characters.
            ("https://github.com/my-org/my_repo.js", "my-org/my_repo.js"),
            ("https://github.com/a/b", "a/b"),
            // Only one trailing ".git" is stripped (upstream exact).
            ("https://github.com/octo/hello.git.git", "octo/hello.git"),
        ] {
            assert_eq!(github_slug(url).as_deref(), Some(slug), "{url}");
        }
    }

    #[test]
    fn github_slug_rejects_hostile_and_unusual_urls() {
        for url in [
            // Look-alike hosts and userinfo tricks.
            "https://github.com.evil/octo/hello",
            "https://github.com@evil.example/octo/hello",
            "https://user@github.com/octo/hello",
            "git@github.com.evil:octo/hello",
            "ssh://git@github.com.evil/octo/hello",
            "ssh://git@github.com:22/octo/hello",
            "https://GitHub.com/octo/hello",
            "http://github.com/octo/hello",
            "git://github.com/octo/hello",
            // Path shape: extra segment, trailing slash, empty part,
            // dot segments, traversal.
            "https://github.com/octo/hello/extra",
            "https://github.com/octo/hello/",
            "https://github.com/octo/",
            "https://github.com//hello",
            "https://github.com/./hello",
            "https://github.com/octo/..",
            "https://github.com/../hello",
            "git@github.com:../hello",
            // Illegal characters: spaces, escapes, query, backslash.
            "https://github.com/octo/hel lo",
            "https://github.com/octo/hello%20world",
            "https://github.com/octo/hello?tab=readme",
            "https://github.com/octo\\hello",
            "https://github.com/octo/hello#readme",
            // Nothing after the prefix, or only ".git".
            "https://github.com/",
            "https://github.com/.git",
            "git@github.com:",
            "",
            "octo/hello",
        ] {
            assert_eq!(github_slug(url), None, "{url}");
        }
    }

    #[test]
    fn pr_status_precedence_and_exact_head() {
        // No rows at all vs rows with no exact-head match.
        assert_eq!(pr_status("", "abc123"), "No PR for this commit");
        assert_eq!(pr_status("def456\tmerged\t7", "abc123"), "No exact PR head");
        // Malformed rows are skipped, not matched.
        assert_eq!(pr_status("abc123 merged 7", "abc123"), "No exact PR head");
        assert_eq!(pr_status("abc123\tmerged", "abc123"), "No exact PR head");
        assert_eq!(
            pr_status("abc123\tmerged\t7\textra", "abc123"),
            "No exact PR head"
        );
        // An unrecognized state is not evidence either way.
        assert_eq!(pr_status("abc123\tdraft\t7", "abc123"), "No exact PR head");
        // Closed alone, merged alone.
        assert_eq!(pr_status("abc123\tclosed\t7", "abc123"), "Closed PR #7");
        assert_eq!(pr_status("abc123\tmerged\t7", "abc123"), "Merged PR #7");
        // Merged outranks closed in either order.
        assert_eq!(
            pr_status("abc123\tclosed\t8\nabc123\tmerged\t7", "abc123"),
            "Merged PR #7"
        );
        assert_eq!(
            pr_status("abc123\tmerged\t7\nabc123\tclosed\t8", "abc123"),
            "Merged PR #7"
        );
        // Open wins immediately, even after a merged row, and a later
        // merged row never replaces it.
        assert_eq!(
            pr_status("abc123\tmerged\t7\nabc123\topen\t9", "abc123"),
            "Open PR #9"
        );
        assert_eq!(
            pr_status("abc123\topen\t9\nabc123\tmerged\t7", "abc123"),
            "Open PR #9"
        );
        // A non-exact open PR does not block an exact merged one.
        assert_eq!(
            pr_status("def456\topen\t9\nabc123\tmerged\t7", "abc123"),
            "Merged PR #7"
        );
    }

    #[test]
    fn review_online_merged_pr_clears_removal() {
        let root = fixture("online-merged");
        let gitdir = make_gitdir(&root);
        let fake = clean_online_fake(&gitdir);
        let mut gh = FakeGh::default();
        gh.set(BRANCHES_ARGS, Some(""));
        gh.set(PULLS_ARGS, Some("abc123\tmerged\t7"));
        let r = review_tree_online(&root.join("wt"), &fake, &gh);
        assert_eq!(r.pr, "Merged PR #7");
        // No branch tip: the cached remote text stands.
        assert_eq!(r.remote, "On upstream · cached");
        assert_eq!(r.verdict, "Review for removal · merged");
        // The exact upstream endpoints and jq query were used, and HEAD
        // was re-verified after the merged answer.
        assert_eq!(*gh.calls.borrow(), [BRANCHES_ARGS, PULLS_ARGS]);
        assert!(fake.calls.borrow().iter().any(|c| c == "rev-parse HEAD"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_online_open_pr_keeps_even_when_ahead() {
        let root = fixture("online-open");
        let gitdir = make_gitdir(&root);
        let mut fake = clean_online_fake(&gitdir);
        fake.set("rev-list --count @{upstream}..HEAD", Some("3"));
        let mut gh = FakeGh::default();
        gh.set(BRANCHES_ARGS, Some(""));
        gh.set(PULLS_ARGS, Some("abc123\topen\t9"));
        let r = review_tree_online(&root.join("wt"), &fake, &gh);
        assert_eq!(r.pr, "Open PR #9");
        assert_eq!(r.remote, "3 ahead of upstream · cached");
        // The open-PR rung sits above the ahead rung.
        assert_eq!(r.verdict, "Keep · PR in progress");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_online_branch_tip_is_live() {
        let root = fixture("online-branch-tip");
        let gitdir = make_gitdir(&root);
        let mut fake = clean_online_fake(&gitdir);
        fake.set("rev-list --count @{upstream}..HEAD", Some("3"));
        let mut gh = FakeGh::default();
        gh.set(BRANCHES_ARGS, Some("feature"));
        gh.set(PULLS_ARGS, Some(""));
        let r = review_tree_online(&root.join("wt"), &fake, &gh);
        assert_eq!(r.remote, "At a GitHub branch tip · live");
        assert_eq!(r.pr, "No PR for this commit");
        // The live tip replaced the cached "ahead" note, so the ahead
        // rung does not fire; without a merged PR it still keeps.
        assert_eq!(r.verdict, "Keep · incomplete checks");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_online_gh_failure_keeps() {
        let root = fixture("online-gh-fail");
        let gitdir = make_gitdir(&root);
        let fake = clean_online_fake(&gitdir);
        // Both queries fail (no canned answers).
        let gh = FakeGh::default();
        let r = review_tree_online(&root.join("wt"), &fake, &gh);
        assert_eq!(r.pr, "GitHub unavailable · check gh");
        assert_eq!(r.remote, "On upstream · cached");
        assert_eq!(r.verdict, "Keep · incomplete checks");
        assert_eq!(gh.calls.borrow().len(), 2);

        // The branch-tip query failing does not block the PR check:
        // a deleted remote branch does not disprove a merge.
        let mut gh = FakeGh::default();
        gh.set(PULLS_ARGS, Some("abc123\tmerged\t7"));
        let r = review_tree_online(&root.join("wt"), &fake, &gh);
        assert_eq!(r.pr, "Merged PR #7");
        assert_eq!(r.verdict, "Review for removal · merged");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_online_origin_problems() {
        let root = fixture("online-origin");
        let gitdir = make_gitdir(&root);
        let gh = FakeGh::default();

        // No origin among the remotes.
        let mut fake = clean_online_fake(&gitdir);
        fake.set("remote", Some("upstream\nfork"));
        let r = review_tree_online(&root.join("wt"), &fake, &gh);
        assert_eq!(r.pr, "No GitHub origin");
        assert_eq!(r.verdict, "Keep · incomplete checks");

        // `git remote` itself fails.
        let mut fake = clean_online_fake(&gitdir);
        fake.set("remote", None);
        let r = review_tree_online(&root.join("wt"), &fake, &gh);
        assert_eq!(r.pr, "GitHub origin unknown");

        // Origin exists but its URL cannot be read.
        let mut fake = clean_online_fake(&gitdir);
        fake.set("remote get-url origin", None);
        let r = review_tree_online(&root.join("wt"), &fake, &gh);
        assert_eq!(r.pr, "GitHub origin unknown");

        // Origin is not github.com.
        let mut fake = clean_online_fake(&gitdir);
        fake.set(
            "remote get-url origin",
            Some("git@gitlab.com:octo/hello.git"),
        );
        let r = review_tree_online(&root.join("wt"), &fake, &gh);
        assert_eq!(r.pr, "No GitHub origin");
        assert_eq!(r.verdict, "Keep · incomplete checks");

        // `gh` was never consulted for any origin problem.
        assert!(gh.calls.borrow().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_online_merged_but_head_moved_keeps() {
        let root = fixture("online-head-moved");
        let gitdir = make_gitdir(&root);
        let mut fake = clean_online_fake(&gitdir);
        fake.set("rev-parse HEAD", Some("def456"));
        let mut gh = FakeGh::default();
        gh.set(BRANCHES_ARGS, Some(""));
        gh.set(PULLS_ARGS, Some("abc123\tmerged\t7"));
        let r = review_tree_online(&root.join("wt"), &fake, &gh);
        assert_eq!(r.pr, "Merged PR #7");
        // The merge evidence is for a commit HEAD no longer points at.
        assert_eq!(r.verdict, "Keep · incomplete checks");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn review_online_merged_but_dirty_keeps() {
        let root = fixture("online-merged-dirty");
        let gitdir = make_gitdir(&root);
        let mut fake = clean_online_fake(&gitdir);
        fake.set_raw(STATUS_ARGS, Some((" M src.rs\n", "")));
        let mut gh = FakeGh::default();
        gh.set(BRANCHES_ARGS, Some(""));
        gh.set(PULLS_ARGS, Some("abc123\tmerged\t7"));
        let r = review_tree_online(&root.join("wt"), &fake, &gh);
        assert_eq!(r.pr, "Merged PR #7");
        assert_eq!(r.verdict, "Keep · inspect local files");
        // Local rungs decide first: HEAD is not re-verified.
        assert!(!fake.calls.borrow().iter().any(|c| c == "rev-parse HEAD"));
        let _ = fs::remove_dir_all(&root);
    }
}
