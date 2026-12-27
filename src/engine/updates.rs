//! Update check against GitHub releases of `turjaun985123/leech-rs`.
//!
//! Ports the update state machine of upstream `updates.blood` (v0.1.10)
//! and its `transfusion` fixtures in `leech_tests.blood`: the
//! [`Snapshot`] / [`Status`] / [`Installation`] / [`Action`] / [`Policy`]
//! taxonomy, [`update_panel`] with upstream's verbatim heading / detail /
//! notes / exact-tag URL / command / `can_opt_in` strings and rules,
//! [`installable`], the error taxonomy (including rate-limit seconds and
//! HTTP status), automatic opt-in policy (opt-out cancels a pending
//! automatic check, busy defers automatic install, cancel during
//! installing is refused), the single-use / vetoable / expirable
//! [`QuitRequest`], and the Homebrew provider (installation classified
//! from the executable path, `brew info --json=v2` probed only when a
//! newer release exists, `brew upgrade` as the install command).
//!
//! The legacy notify-and-link surface ([`check`], [`panel`],
//! [`UpdateStatus`], the throttle cache) is kept working on top of the
//! same release fetch / parse / semver code so existing UI call sites do
//! not break; [`panel`] now renders through [`update_panel`] with an
//! `Unknown` installation, so its strings are upstream's manual-update
//! strings. There is still no Sparkle provider: a `Direct` installation
//! is panel-installable exactly as upstream, but completing that install
//! is the coordinator's provider work, not this module's.
//!
//! Std only, no new crates: the release JSON is hand-parsed (top-level
//! fields only, so a nested `author.html_url` cannot shadow the release
//! URL and escaped quotes inside `body` cannot fake a `tag_name`), and
//! the network fetch shells out without a shell — std has no HTTP client.
//!
//! Source-command decision ([`SystemReleaseSource`]): try `gh api
//! repos/turjaun985123/leech-rs/releases/latest` first, then
//! `curl -fsSL https://api.github.com/repos/turjaun985123/leech-rs/releases/latest`.
//! `gh` is already an optional dependency of the worktree PR check and,
//! when authenticated, avoids GitHub's low unauthenticated rate limit;
//! prompts are disabled so an unauthenticated `gh` fails fast instead of
//! hanging. `curl` needs no auth for a public repo (GitHub only requires
//! a `User-Agent`, which we send) and ships with macOS and most Linux
//! installs, so it covers machines without `gh`. Each attempt has a
//! timeout and a response-size cap; the first response that parses as a
//! release wins, anything else is `None` (offline = silent).

use std::cmp::Ordering;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Version of this build, from `Cargo.toml`.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// GitHub repository whose releases are checked.
pub const REPO: &str = "turjaun985123/leech-rs";

/// Homebrew formula token (upstream `FORMULA`, retargeted to this repo's
/// tap; see `packaging/homebrew/Formula/leech-rs.rb`).
pub const FORMULA: &str = "turjaun985123/tap/leech-rs";

/// Homebrew cask token (see `packaging/homebrew/Casks/leech-rs.rb`).
pub const CASK: &str = "turjaun985123/tap/leech-rs";

/// Bundle identifier of the macOS app (upstream `bundle_id` in
/// `update_config`, retargeted; matches `packaging/macos/Info.plist`).
pub const BUNDLE_ID: &str = "com.github.turjaun985123.leech-rs";

/// Panel command values shared with the UI (upstream `CHECK` / `CANCEL` /
/// `INSTALL` / `RESTART` in `updates.blood`, `PreferenceChanged` in
/// `packaging/updates.m`). No release data is a command.
pub const COMMAND_NONE: u32 = 0;
/// Start a manual check.
pub const COMMAND_CHECK: u32 = 1;
/// Cancel an in-flight check.
pub const COMMAND_CANCEL: u32 = 2;
/// Install the available update (panel primary action).
pub const COMMAND_INSTALL: u32 = 3;
/// Restart to use the installed update (panel primary action).
pub const COMMAND_RESTART: u32 = 4;
/// The automatic-updates preference changed.
pub const COMMAND_PREFERENCE_CHANGED: u32 = 5;

/// Minimum seconds between automatic checks (24 hours).
pub const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// Per-attempt timeout for one source command (`gh` or `curl`).
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest release JSON accepted; real payloads are far below this.
const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

/// One published GitHub release, reduced to what the panel shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// Version with any leading `v` stripped, e.g. `"0.2.0"`.
    pub version: String,
    /// Tag exactly as published, e.g. `"v0.2.0"`.
    pub tag: String,
    /// Release title (`name`), empty when GitHub has none.
    pub name: String,
    /// Release notes (`body`), empty when GitHub has none.
    pub notes: String,
    /// Release page (`html_url`); falls back to the constructed
    /// `https://github.com/{REPO}/releases/tag/{tag}` when absent, so it
    /// is always usable as a link.
    pub url: String,
    /// `published_at` timestamp as GitHub sent it, empty when absent.
    pub published_at: String,
}

/// Outcome of an update check, mirroring upstream's panel statuses.
/// [`check`] only ever returns `Current`, `Available` or `Unknown`;
/// `Checking` and `Cancelled` exist so the UI can render the same panel
/// while a check runs or after the user cancels it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    /// A check is in flight (UI-set, never returned by [`check`]).
    Checking,
    /// The user cancelled the check (UI-set, never returned by [`check`]).
    Cancelled,
    /// The latest stable release is not newer than the running version.
    Current,
    /// A newer stable release exists.
    Available(Release),
    /// The check could not complete: offline, no `gh`/`curl`, HTTP or
    /// parse failure. Deliberately indistinguishable, like upstream's
    /// silent failure — the panel just says the check is unavailable.
    Unknown,
}

/// One completed check: its status and when it ran (Unix seconds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheck {
    /// What the check found.
    pub status: UpdateStatus,
    /// When the check ran, Unix seconds (as passed to [`check`]).
    pub checked_at_unix: u64,
}

/// Panel text for one snapshot, mirroring upstream `UpdatePanel`
/// field-for-field, including the command / opt-in fields.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdatePanel {
    /// Panel heading, e.g. `"Leech 0.2.0 is available"`.
    pub heading: String,
    /// Panel detail line under the heading.
    pub detail: String,
    /// Release notes, `"No release notes."` when the release has none,
    /// empty when there is no release to show.
    pub notes: String,
    /// Exact-tag release page to open, empty when there is no release.
    pub url: String,
    /// Primary-action command ([`COMMAND_INSTALL`] / [`COMMAND_RESTART`]
    /// / [`COMMAND_NONE`]).
    pub command: u32,
    /// Whether the automatic-updates opt-in may be offered for this
    /// snapshot (upstream `can_opt_in` rules in [`update_panel`]).
    pub can_opt_in: bool,
}

/// Where the latest-release JSON comes from. Production is
/// [`SystemReleaseSource`]; tests inject a fake.
pub trait ReleaseSource {
    /// Raw JSON of `GET /repos/{REPO}/releases/latest`, or `None` on any
    /// failure (offline, missing tool, HTTP error, timeout).
    fn latest_release_json(&self) -> Option<String>;
}

/// The production [`ReleaseSource`]: `gh api` first, `curl` as fallback,
/// no shell, each attempt timed out and size-capped. See the module docs
/// for why both, in that order. A response only counts when it parses as
/// a release, so an error payload from one tool still lets the other try.
pub struct SystemReleaseSource;

impl ReleaseSource for SystemReleaseSource {
    fn latest_release_json(&self) -> Option<String> {
        // Fixed GitHub CLI install path on Windows, consistent with
        // the worktree PR check (`worktrees::SystemGh`): a `gh` found
        // through PATH could be any program a hostile folder planted.
        #[cfg(windows)]
        let mut gh = Command::new("C:\\Program Files\\GitHub CLI\\gh.exe");
        #[cfg(not(windows))]
        let mut gh = Command::new("gh");
        gh.args(["api", &format!("repos/{REPO}/releases/latest")])
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1");
        if let Some(json) = run_capture(&mut gh)
            && parse_release_json(&json).is_some()
        {
            return Some(json);
        }

        let mut curl = Command::new("curl");
        curl.args([
            "-fsSL",
            "--connect-timeout",
            "5",
            "--max-time",
            "8",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            &format!("User-Agent: leech-rs/{CURRENT_VERSION}"),
            &format!("https://api.github.com/repos/{REPO}/releases/latest"),
        ]);
        let json = run_capture(&mut curl)?;
        parse_release_json(&json).map(|_| json)
    }
}

/// Run one source command, capturing stdout. `None` on spawn failure,
/// non-zero exit, timeout (the child is killed), oversize output or
/// non-UTF-8 output. Stderr is discarded: failure is silent by design.
fn run_capture(cmd: &mut Command) -> Option<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Drain stdout on its own thread, capped, so a chatty tool cannot
    // deadlock against a full pipe buffer while we poll for exit.
    let stdout_thread = child.stdout.take().map(|pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.take(MAX_RESPONSE_BYTES + 1).read_to_end(&mut buf);
            buf
        })
    });
    let deadline = std::time::Instant::now() + ATTEMPT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = stdout_thread
                    .map(|t| t.join().unwrap_or_default())
                    .unwrap_or_default();
                if !status.success() || stdout.len() as u64 > MAX_RESPONSE_BYTES {
                    return None;
                }
                return String::from_utf8(stdout).ok();
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    // Kill and reap, but do not join the reader thread: a
                    // grandchild holding the pipe open must not stretch
                    // the timeout.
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

/// Run one check: fetch from `source`, parse, and compare against
/// `current`. Any failure is [`UpdateStatus::Unknown`]. Blocking — the UI
/// should call this off the main thread and show
/// [`UpdateStatus::Checking`] meanwhile.
pub fn check(source: &dyn ReleaseSource, current: &str, now_unix: u64) -> UpdateCheck {
    let status = match source.latest_release_json() {
        Some(json) => match parse_release_json(&json) {
            Some(release) => {
                if parse_version(current).is_none() {
                    UpdateStatus::Unknown
                } else if version_newer(&release.version, current) {
                    UpdateStatus::Available(release)
                } else {
                    UpdateStatus::Current
                }
            }
            None => UpdateStatus::Unknown,
        },
        None => UpdateStatus::Unknown,
    };
    UpdateCheck {
        status,
        checked_at_unix: now_unix,
    }
}

/// [`check`] against [`CURRENT_VERSION`] at the current time: the call the
/// UI makes, e.g. `check_latest(&SystemReleaseSource)`.
pub fn check_latest(source: &dyn ReleaseSource) -> UpdateCheck {
    check(source, CURRENT_VERSION, now_unix())
}

/// Current time as Unix seconds, `0` if the clock is before the epoch.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Why an update failed (upstream `transfusion` error taxonomy, as
/// matched in `update_panel`'s `.Failed(error)` arm). Every kind has a
/// verbatim panel string; kinds not named there fall through to the
/// connection string, exactly as upstream's `_` arm does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// The updater is misconfigured (e.g. empty repo).
    Configuration,
    /// This copy cannot check for updates at all.
    Unsupported,
    /// The network could not be reached (upstream's fall-through arm).
    Network,
    /// GitHub rate limit; see [`Snapshot::retry_after_seconds`].
    RateLimit,
    /// GitHub returned invalid release data.
    Response,
    /// GitHub returned an HTTP error; see [`Snapshot::http_status`].
    Http,
    /// The provider upgrade command failed.
    Upgrade,
    /// The update provider failed.
    Provider,
    /// The update failed signature verification.
    Signature,
    /// Leech could not restart after installing.
    Relaunch,
}

/// Update state (upstream `transfusion.Status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Status {
    /// No check has run (or none is pending).
    #[default]
    Idle,
    /// A check is in flight.
    Checking,
    /// The pending check was cancelled (manually or by opting out).
    Cancelled,
    /// The latest stable release is not newer than the running version.
    Current,
    /// A newer stable release exists.
    Available,
    /// An install is in flight; cancelling is refused.
    Installing,
    /// Installed; a separate idle restart is required.
    RestartRequired,
    /// Restarting into the installed update.
    Restarting,
    /// The check / install / restart failed.
    Failed(ErrorKind),
}

/// Homebrew provider state (upstream `transfusion` Homebrew payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HomebrewState {
    /// Probed and verified: installed == current, stable == release,
    /// not pinned. The only state that may install.
    Ready,
    /// Homebrew has pinned this version.
    Pinned,
    /// Homebrew copy with no verified upgrade path (not probed yet, not
    /// installed from the tap, or the tap has no matching stable yet).
    Unavailable,
    /// The `brew info` probe itself failed.
    InspectionFailed,
}

/// How this copy of Leech was installed (upstream
/// `transfusion.Installation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Installation {
    /// Not classified (or not classifiable).
    #[default]
    Unknown,
    /// Direct download / app bundle (upstream's Sparkle provider).
    Direct,
    /// Installed through Homebrew, with the provider state.
    Homebrew(HomebrewState),
}

/// Which Homebrew provider owns this copy, when [`Installation`] is
/// `Homebrew`. Kept beside the snapshot because upstream's
/// `Installation` payload carries only the state; the install command
/// differs (`brew upgrade` vs `brew upgrade --cask`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HomebrewKind {
    /// Formula install (`Cellar` / `opt` path).
    Formula,
    /// Cask install (`Caskroom` path).
    Cask,
}

/// What the snapshot authorizes next (upstream `transfusion.Action`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Action {
    /// Nothing authorized (idle / checking / failed snapshots).
    #[default]
    None,
    /// Only show the release; installation is manual.
    ShowRelease,
    /// `brew upgrade` the formula.
    UpgradeFormula,
    /// `brew upgrade --cask` the cask.
    UpgradeCask,
    /// Ask the direct-download provider (upstream Sparkle) to install.
    AskSparkle,
    /// Automatic install is deferred until Leech is idle.
    Defer,
}

/// Automatic-update policy for one poll (upstream `transfusion.Policy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Policy {
    /// The user opted in to automatic checks / installs.
    pub automatic: bool,
    /// A scan, worktree check or cleanup is running; automatic install
    /// and restart must wait.
    pub busy: bool,
}

/// One point-in-time view of the updater (upstream
/// `transfusion.Snapshot`, plus the running version the panel prints and
/// the Homebrew kind the install command needs; upstream reads the
/// version from its `VERSION` constant instead).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Current state.
    pub status: Status,
    /// The latest stable release seen, when a check produced one.
    /// Retained across Installing / RestartRequired / Failed so the
    /// panel keeps the notes and exact-tag link.
    pub release: Option<Release>,
    /// How this copy was installed.
    pub installation: Installation,
    /// What this snapshot authorizes next.
    pub action: Action,
    /// Install progress percent, when the provider reports one.
    pub progress: Option<u8>,
    /// HTTP status of the last release fetch (`200` on success).
    pub http_status: u16,
    /// Rate-limit retry delay in seconds, when GitHub sent one.
    pub retry_after_seconds: Option<u64>,
    /// Running version, printed by the panel ("You have Leech V.").
    pub current_version: String,
    /// Formula vs cask, when `installation` is `Homebrew`.
    pub homebrew_kind: Option<HomebrewKind>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Snapshot {
            status: Status::Idle,
            release: None,
            installation: Installation::Unknown,
            action: Action::None,
            progress: None,
            http_status: 0,
            retry_after_seconds: None,
            current_version: CURRENT_VERSION.to_owned(),
            homebrew_kind: None,
        }
    }
}

impl Snapshot {
    /// An idle snapshot for running version `current`.
    pub fn new(current: &str) -> Self {
        Snapshot {
            current_version: current.to_owned(),
            ..Snapshot::default()
        }
    }

    /// Whether this snapshot may install; see [`installable`].
    pub fn installable(&self) -> bool {
        installable(self)
    }
}

/// Whether `snapshot` may install (upstream `installable` verbatim, plus
/// the cask twin of `UpgradeFormula`): only an `Available` snapshot whose
/// action matches its verified provider — Homebrew `Ready` with an
/// upgrade action, or `Direct` with `AskSparkle`. Every other pairing
/// (pinned, unavailable, inspection-failed, unknown, mismatched action)
/// stays manual.
pub fn installable(snapshot: &Snapshot) -> bool {
    if snapshot.status != Status::Available {
        return false;
    }
    match snapshot.installation {
        Installation::Homebrew(HomebrewState::Ready) => {
            matches!(
                snapshot.action,
                Action::UpgradeFormula | Action::UpgradeCask
            )
        }
        Installation::Direct => snapshot.action == Action::AskSparkle,
        _ => false,
    }
}

/// Exact-tag release URL (upstream `transfusion.release_url`): built
/// from the repository and the tag exactly as published, never from the
/// payload's `html_url`, so a hostile or stale payload cannot redirect
/// the panel link. `None` for a malformed repo or tag.
pub fn release_url(repo: &str, tag: &str) -> Option<String> {
    let (owner, name) = repo.split_once('/')?;
    let valid_part = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid_part(owner) || !valid_part(name) || name.contains('/') {
        return None;
    }
    if tag.is_empty()
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
    {
        return None;
    }
    Some(format!("https://github.com/{repo}/releases/tag/{tag}"))
}

/// Panel text for `snapshot`, ported from upstream `update_panel`
/// string-for-string. `busy` is the caller's live busy flag (scan /
/// worktree check / cleanup running): while busy, an installable or
/// restart-required snapshot offers no command and says to wait.
///
/// `can_opt_in` (upstream rules): a `Current` snapshot may offer the
/// opt-in only for `Direct` or Homebrew-`Unavailable` copies (a current
/// Homebrew install has a verified receipt but no newer version to
/// probe); an `Available` snapshot only for `Direct` or
/// Homebrew-`Ready`. Pinned / inspection-failed / unknown copies are
/// never offered automatic updates.
pub fn update_panel(snapshot: &Snapshot, busy: bool) -> UpdatePanel {
    let current = &snapshot.current_version;
    let mut panel = UpdatePanel {
        heading: "Leech is up to date".to_owned(),
        detail: format!("You have Leech {current}."),
        ..UpdatePanel::default()
    };
    panel.can_opt_in = (snapshot.status == Status::Current
        && matches!(
            snapshot.installation,
            Installation::Direct | Installation::Homebrew(HomebrewState::Unavailable)
        ))
        || (snapshot.status == Status::Available
            && matches!(
                snapshot.installation,
                Installation::Direct | Installation::Homebrew(HomebrewState::Ready)
            ));
    if let Some(release) = &snapshot.release {
        panel.notes = if release.notes.is_empty() {
            "No release notes.".to_owned()
        } else {
            release.notes.clone()
        };
        panel.url = release_url(REPO, &release.tag).unwrap_or_default();
    }
    match snapshot.status {
        Status::Cancelled => {
            panel.heading = "Update check cancelled".to_owned();
            panel.detail = "Choose Check for Updates to try again.".to_owned();
        }
        Status::Checking => {
            panel.heading = "Checking for updates…".to_owned();
            panel.detail = "Checking GitHub and your installation.".to_owned();
        }
        Status::Available => {
            if let Some(release) = &snapshot.release {
                panel.heading = format!("Leech {} is available", release.version);
            }
            let hint = if snapshot.action == Action::Defer || (busy && installable(snapshot)) {
                "Wait for the scan, worktree check or cleanup to finish.".to_owned()
            } else if installable(snapshot) {
                panel.command = COMMAND_INSTALL;
                if snapshot.installation == Installation::Direct {
                    "Sparkle will verify the signed update.".to_owned()
                } else {
                    "Homebrew will update this copy of Leech.".to_owned()
                }
            } else if snapshot.installation == Installation::Homebrew(HomebrewState::Pinned) {
                "Homebrew has pinned this version.".to_owned()
            } else if snapshot.installation
                == Installation::Homebrew(HomebrewState::InspectionFailed)
            {
                "Leech could not check Homebrew. Review the release on GitHub.".to_owned()
            } else if matches!(snapshot.installation, Installation::Homebrew(_)) {
                "The Homebrew update is not available yet.".to_owned()
            } else {
                "Review the release on GitHub to update manually.".to_owned()
            };
            panel.detail.push_str(&format!(" {hint}"));
        }
        Status::Installing => {
            panel.heading = "Updating Leech…".to_owned();
            panel.detail = match snapshot.progress {
                Some(percent) => format!("Progress: {percent}%"),
                None => "You can close this panel. Keep Leech open.".to_owned(),
            };
        }
        Status::RestartRequired => {
            panel.heading = "Ready to restart".to_owned();
            panel.detail = if busy {
                "Finish the scan, worktree check or cleanup before restarting.".to_owned()
            } else {
                panel.command = COMMAND_RESTART;
                "Restart Leech to use the update.".to_owned()
            };
        }
        Status::Restarting => {
            panel.heading = "Restarting Leech…".to_owned();
            panel.detail = "Waiting for the update provider.".to_owned();
        }
        Status::Failed(error) => {
            panel.heading = "Couldn’t update Leech".to_owned();
            panel.detail = match error {
                ErrorKind::Configuration | ErrorKind::Unsupported => {
                    "This copy of Leech cannot check for updates.".to_owned()
                }
                ErrorKind::RateLimit => match snapshot.retry_after_seconds {
                    Some(seconds) => {
                        let unit = if seconds == 1 { "second" } else { "seconds" };
                        format!("GitHub rate limit reached. Try again after {seconds} {unit}.")
                    }
                    None => "GitHub reached its request limit. Try again later.".to_owned(),
                },
                ErrorKind::Response => "GitHub returned invalid release data.".to_owned(),
                ErrorKind::Http => {
                    format!(
                        "GitHub returned HTTP {}. Try again later.",
                        snapshot.http_status
                    )
                }
                ErrorKind::Upgrade | ErrorKind::Provider => {
                    "The provider could not complete the update. Check the release and try again."
                        .to_owned()
                }
                ErrorKind::Signature => {
                    "The update failed verification. Leech will not install it.".to_owned()
                }
                ErrorKind::Relaunch => "Leech could not restart. Reopen it manually.".to_owned(),
                _ => "Check your connection and try again.".to_owned(),
            };
        }
        Status::Current => {
            if let Some(release) = &snapshot.release
                && release.version != *current
            {
                panel.detail.push_str(&format!(
                    " The latest stable release is {}.",
                    release.version
                ));
            }
        }
        Status::Idle => {}
    }
    panel
}

/// Panel text for a legacy [`UpdateStatus`] running version `current`:
/// rendered through [`update_panel`] as an `Unknown`-installation
/// snapshot, so the strings are upstream's manual-update strings and the
/// URL is the exact-tag URL, not the payload's `html_url`. `Unknown`
/// (the legacy silent failure) renders as `Failed(Network)`.
pub fn panel(status: &UpdateStatus, current: &str) -> UpdatePanel {
    let snapshot = match status {
        UpdateStatus::Checking => Snapshot {
            status: Status::Checking,
            ..Snapshot::new(current)
        },
        UpdateStatus::Cancelled => Snapshot {
            status: Status::Cancelled,
            ..Snapshot::new(current)
        },
        UpdateStatus::Current => Snapshot {
            status: Status::Current,
            ..Snapshot::new(current)
        },
        UpdateStatus::Available(release) => Snapshot {
            status: Status::Available,
            release: Some(release.clone()),
            action: Action::ShowRelease,
            ..Snapshot::new(current)
        },
        UpdateStatus::Unknown => Snapshot {
            status: Status::Failed(ErrorKind::Network),
            ..Snapshot::new(current)
        },
    };
    update_panel(&snapshot, false)
}

/// Updater configuration (upstream `update_config` /
/// `transfusion.Config`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// GitHub repository whose releases are checked.
    pub repo: String,
    /// Running version.
    pub current: String,
    /// Homebrew formula token.
    pub formula: String,
    /// Homebrew cask token.
    pub cask: String,
    /// Bundle identifier of the app copy.
    pub bundle_id: String,
    /// Probe Homebrew (`brew info`) when a newer release exists.
    pub probe_formula: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            repo: REPO.to_owned(),
            current: CURRENT_VERSION.to_owned(),
            formula: FORMULA.to_owned(),
            cask: CASK.to_owned(),
            bundle_id: BUNDLE_ID.to_owned(),
            probe_formula: true,
        }
    }
}

impl Config {
    /// Whether the configuration can check at all. An invalid config
    /// still accepts [`Updater::check`] and surfaces
    /// `Failed(Configuration)` on the next poll, as upstream's fixture
    /// does, rather than refusing to start.
    fn is_valid(&self) -> bool {
        release_url(&self.repo, "v0.0.0").is_some() && parse_version(&self.current).is_some()
    }
}

/// A failed release fetch, carrying what the panel prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckFailure {
    /// Failure taxonomy.
    pub kind: ErrorKind,
    /// HTTP status, `0` when no response arrived.
    pub http_status: u16,
    /// Rate-limit retry delay in seconds, when known.
    pub retry_after_seconds: Option<u64>,
}

impl CheckFailure {
    /// A failure with no HTTP status or retry delay.
    pub fn new(kind: ErrorKind) -> Self {
        CheckFailure {
            kind,
            http_status: 0,
            retry_after_seconds: None,
        }
    }

    /// GitHub rate limit, optionally with its retry delay in seconds.
    pub fn rate_limit(retry_after_seconds: Option<u64>) -> Self {
        CheckFailure {
            kind: ErrorKind::RateLimit,
            http_status: 429,
            retry_after_seconds,
        }
    }

    /// An HTTP error response.
    pub fn http(http_status: u16) -> Self {
        CheckFailure {
            kind: ErrorKind::Http,
            http_status,
            retry_after_seconds: None,
        }
    }
}

/// Outcome of [`Updater::restart`] (upstream `transfusion` restart
/// result). Only `Homebrew` hands the caller a quit decision; failures
/// never authorize quit.
#[derive(Debug)]
pub enum RestartOutcome {
    /// Homebrew install: the caller owns the final quit decision via
    /// the single-use [`QuitRequest`].
    Homebrew(QuitRequest),
    /// Direct install: the provider sends its own quit event (upstream
    /// Sparkle); keep the loop alive until then.
    Direct,
    /// Restart was vetoed because Leech is busy; state is unchanged.
    Vetoed,
    /// No restart is pending (or one is already outstanding).
    NotReady,
    /// The update already failed; restart stays failed.
    Failed(ErrorKind),
}

/// Shared updater state. Behind an `Arc<Mutex<…>>` so a [`QuitRequest`]
/// can settle the state it was issued from, exactly once.
struct Inner {
    config: Config,
    snapshot: Snapshot,
    /// The in-flight check was started automatically; opting out
    /// cancels it. Manual checks are never cancelled by opt-out.
    pending_automatic_check: bool,
    /// An automatic check found an installable release; the install
    /// runs on the first idle automatic poll, is deferred while busy,
    /// and is disarmed by opting out (a manual poll).
    pending_automatic_install: bool,
    /// Unix seconds of the last check start, manual or automatic
    /// (automatic-check throttle).
    last_check_unix: u64,
    /// Next quit-request generation.
    next_quit_id: u64,
    /// Generation of the outstanding quit request, if any.
    outstanding_quit: Option<u64>,
}

impl Inner {
    fn provider_action(&self) -> Action {
        match self.snapshot.installation {
            Installation::Homebrew(HomebrewState::Ready) => match self.snapshot.homebrew_kind {
                Some(HomebrewKind::Cask) => Action::UpgradeCask,
                _ => Action::UpgradeFormula,
            },
            Installation::Direct => Action::AskSparkle,
            _ => Action::ShowRelease,
        }
    }

    fn begin_check(&mut self, automatic: bool, now_unix: u64) -> bool {
        if matches!(
            self.snapshot.status,
            Status::Checking | Status::Installing | Status::RestartRequired | Status::Restarting
        ) {
            return false;
        }
        self.snapshot.status = Status::Checking;
        self.snapshot.action = Action::None;
        self.snapshot.progress = None;
        self.pending_automatic_check = automatic;
        self.pending_automatic_install = false;
        if now_unix > 0 {
            self.last_check_unix = now_unix;
        }
        true
    }

    fn cancel_pending_automatic(&mut self) {
        if self.pending_automatic_check && self.snapshot.status == Status::Checking {
            self.snapshot.status = Status::Cancelled;
            self.snapshot.action = Action::None;
            self.snapshot.release = None;
        }
        self.pending_automatic_check = false;
        // Opting out also disarms a deferred automatic install; the
        // release stays Available for a manual install.
        if self.pending_automatic_install {
            self.pending_automatic_install = false;
            if self.snapshot.status == Status::Available {
                self.snapshot.action = self.provider_action();
            }
        }
    }
}

/// The update state machine (upstream `transfusion.Updater`).
///
/// Pure transitions only: fetching, probing and upgrading are driven by
/// the caller through [`Updater::complete_check`],
/// [`Updater::complete_install`] and the provider helpers below
/// ([`check_snapshot`], [`Updater::install_with`]), so every transition
/// is testable without a network or a `brew` binary. Only the main
/// thread should drive it, as upstream notes; the interior lock exists
/// for [`QuitRequest`], not for concurrent drivers.
pub struct Updater {
    inner: Arc<Mutex<Inner>>,
}

impl Default for Updater {
    fn default() -> Self {
        Updater::new(Config::default())
    }
}

impl Updater {
    /// An idle updater for `config`.
    pub fn new(config: Config) -> Self {
        let snapshot = Snapshot::new(&config.current);
        Updater {
            inner: Arc::new(Mutex::new(Inner {
                config,
                snapshot,
                pending_automatic_check: false,
                pending_automatic_install: false,
                last_check_unix: 0,
                next_quit_id: 0,
                outstanding_quit: None,
            })),
        }
    }

    /// The current snapshot, without advancing policy.
    pub fn snapshot(&self) -> Snapshot {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .clone()
    }

    /// Start a manual check. Refused while checking, installing, or
    /// waiting to restart / restarting (upstream tick guard).
    pub fn check(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin_check(false, now_unix())
    }

    /// Cancel an in-flight check. Refused in every other state —
    /// in particular cancel during `Installing` is refused, so an
    /// install is never interrupted halfway.
    pub fn cancel(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.snapshot.status != Status::Checking {
            return false;
        }
        inner.snapshot.status = Status::Cancelled;
        inner.snapshot.action = Action::None;
        inner.pending_automatic_check = false;
        // A cancelled check still counts for the automatic throttle,
        // so the next automatic poll does not immediately restart it.
        inner.last_check_unix = now_unix();
        true
    }

    /// Record the automatic-updates preference changing. Opting out
    /// cancels a pending automatic check and disarms a deferred
    /// automatic install; manual checks and installs are preserved.
    pub fn set_automatic(&self, automatic: bool) {
        if !automatic {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancel_pending_automatic();
        }
    }

    /// Advance policy and return the snapshot (upstream `poll`).
    ///
    /// - Invalid configuration surfaces as `Failed(Configuration)` once
    ///   a check is pending.
    /// - `automatic` from Idle / Current / Cancelled / Failed starts a
    ///   check when the daily throttle allows; `!automatic` cancels a
    ///   pending automatic check (opt-out) and disarms a deferred
    ///   automatic install.
    /// - A deferred automatic install shows `Action::Defer` while
    ///   `busy` and starts (`Installing`) on the first idle automatic
    ///   poll.
    /// - Polling while `busy` expires an outstanding [`QuitRequest`]:
    ///   work started after the restart decision voids it.
    pub fn poll(&self, policy: Policy) -> Snapshot {
        self.poll_at(policy, now_unix())
    }

    /// [`Updater::poll`] at an explicit time (Unix seconds), for tests
    /// and for callers with their own clock.
    pub fn poll_at(&self, policy: Policy, now_unix: u64) -> Snapshot {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if policy.busy && inner.outstanding_quit.is_some() {
            inner.outstanding_quit = None;
        }
        if !inner.config.is_valid() {
            if inner.snapshot.status == Status::Checking {
                inner.snapshot.status = Status::Failed(ErrorKind::Configuration);
                inner.snapshot.action = Action::None;
                inner.pending_automatic_check = false;
            }
            return inner.snapshot.clone();
        }
        if policy.automatic {
            match inner.snapshot.status {
                Status::Idle | Status::Current | Status::Cancelled | Status::Failed(_) => {
                    if should_check(inner.last_check_unix, now_unix) {
                        inner.begin_check(true, now_unix);
                    }
                }
                Status::Available if inner.pending_automatic_install => {
                    if policy.busy {
                        inner.snapshot.action = Action::Defer;
                    } else {
                        // Busy polls overwrote the provider action
                        // with Defer; restore it before the
                        // installable pairing check.
                        inner.snapshot.action = inner.provider_action();
                        inner.pending_automatic_install = false;
                        if installable(&inner.snapshot) {
                            inner.snapshot.status = Status::Installing;
                            inner.snapshot.action = Action::None;
                            inner.snapshot.progress = None;
                        }
                    }
                }
                _ => {}
            }
        } else {
            inner.cancel_pending_automatic();
        }
        inner.snapshot.clone()
    }

    /// Complete an in-flight check with the fetched release and the
    /// resolved installation. A release newer than the running version
    /// is `Available` (arming automatic install when the check was
    /// automatic and the snapshot is installable); anything else is
    /// `Current`, retaining the release so the panel can show its notes
    /// and exact-tag link. Returns `false` when no check is in flight.
    pub fn complete_check(
        &self,
        release: Release,
        installation: Installation,
        homebrew_kind: Option<HomebrewKind>,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.snapshot.status != Status::Checking {
            return false;
        }
        let automatic = inner.pending_automatic_check;
        inner.pending_automatic_check = false;
        inner.snapshot.http_status = 200;
        inner.snapshot.retry_after_seconds = None;
        inner.snapshot.installation = installation;
        inner.snapshot.homebrew_kind = homebrew_kind;
        let newer = version_newer(&release.version, &inner.config.current);
        inner.snapshot.release = Some(release);
        if newer {
            inner.snapshot.status = Status::Available;
            inner.snapshot.action = inner.provider_action();
            inner.pending_automatic_install = automatic && installable(&inner.snapshot);
        } else {
            inner.snapshot.status = Status::Current;
            inner.snapshot.action = Action::ShowRelease;
            inner.pending_automatic_install = false;
        }
        true
    }

    /// Fail an in-flight check. The previous release (if any) is
    /// retained so the failure panel keeps its link, as upstream's
    /// failure fixtures require. Returns `false` when no check is in
    /// flight.
    pub fn fail_check(&self, failure: CheckFailure) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.snapshot.status != Status::Checking {
            return false;
        }
        inner.pending_automatic_check = false;
        inner.pending_automatic_install = false;
        inner.snapshot.status = Status::Failed(failure.kind);
        inner.snapshot.action = Action::None;
        inner.snapshot.http_status = failure.http_status;
        inner.snapshot.retry_after_seconds = failure.retry_after_seconds;
        true
    }

    /// Start installing the available update manually. Refused while
    /// `busy`, when the snapshot is not [`installable`], and under an
    /// invalid configuration.
    pub fn install(&self, busy: bool) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if busy || !inner.config.is_valid() || !installable(&inner.snapshot) {
            return false;
        }
        inner.pending_automatic_install = false;
        inner.snapshot.status = Status::Installing;
        inner.snapshot.action = Action::None;
        inner.snapshot.progress = None;
        true
    }

    /// Report install progress percent. Ignored unless `Installing`.
    pub fn set_progress(&self, percent: u8) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.snapshot.status == Status::Installing {
            inner.snapshot.progress = Some(percent.min(100));
        }
    }

    /// Complete an install: success waits for a separate idle restart
    /// (`RestartRequired`); failure is `Failed(kind)` and never
    /// authorizes quit. Returns `false` when not installing.
    pub fn complete_install(&self, result: Result<(), ErrorKind>) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.snapshot.status != Status::Installing {
            return false;
        }
        inner.snapshot.progress = None;
        inner.snapshot.action = Action::None;
        inner.snapshot.status = match result {
            Ok(()) => Status::RestartRequired,
            Err(kind) => Status::Failed(kind),
        };
        true
    }

    /// Ask to restart into the installed update.
    ///
    /// - `busy` while `RestartRequired` is [`RestartOutcome::Vetoed`];
    ///   state is unchanged and no quit is authorized.
    /// - Homebrew hands back a single-use [`QuitRequest`]; a second
    ///   restart while one is outstanding is `NotReady`.
    /// - Direct is [`RestartOutcome::Direct`] and moves to
    ///   `Restarting` (the provider sends its own quit event).
    /// - A failed update stays `Failed`; anything else is `NotReady`.
    pub fn restart(&self, busy: bool) -> RestartOutcome {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.config.is_valid() {
            return RestartOutcome::Failed(ErrorKind::Configuration);
        }
        match inner.snapshot.status {
            Status::RestartRequired => {
                if busy {
                    return RestartOutcome::Vetoed;
                }
                match inner.snapshot.installation {
                    Installation::Homebrew(_) => {
                        if inner.outstanding_quit.is_some() {
                            return RestartOutcome::NotReady;
                        }
                        inner.next_quit_id += 1;
                        let id = inner.next_quit_id;
                        inner.outstanding_quit = Some(id);
                        RestartOutcome::Homebrew(QuitRequest {
                            id,
                            inner: Arc::clone(&self.inner),
                        })
                    }
                    Installation::Direct => {
                        inner.snapshot.status = Status::Restarting;
                        RestartOutcome::Direct
                    }
                    Installation::Unknown => RestartOutcome::NotReady,
                }
            }
            Status::Failed(kind) => RestartOutcome::Failed(kind),
            _ => RestartOutcome::NotReady,
        }
    }

    /// Expire any outstanding [`QuitRequest`] without authorizing quit
    /// (the restart decision window closed). The snapshot stays
    /// `RestartRequired`, so a fresh request can be issued.
    pub fn expire_quit_request(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .outstanding_quit = None;
    }
}

/// A single-use quit decision for a Homebrew restart (upstream
/// `transfusion.QuitRequest`). Exactly one [`QuitRequest::finish`] on
/// the outstanding request settles it:
///
/// - `finish(true)` authorizes quit, moves to `Restarting`, and
///   returns `true` — once. A second call returns `false`.
/// - `finish(false)` is a veto: quit is not authorized, the snapshot
///   returns to `RestartRequired`, and it returns `false`.
/// - A request that was vetoed, expired (busy poll or
///   [`Updater::expire_quit_request`]), or superseded can never
///   authorize quit afterwards.
pub struct QuitRequest {
    id: u64,
    inner: Arc<Mutex<Inner>>,
}

impl std::fmt::Debug for QuitRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuitRequest").field("id", &self.id).finish()
    }
}

impl QuitRequest {
    /// Settle the quit decision; see the type docs. `approve` is the
    /// caller's final quit decision after processing pending work.
    pub fn finish(&self, approve: bool) -> bool {
        self.finish_with(approve, true)
    }

    /// [`QuitRequest::finish`] with the relaunch outcome: approving a
    /// quit whose relaunch then fails lands in `Failed(Relaunch)` and
    /// returns `false` — a failed restart never authorizes quit.
    pub fn finish_with(&self, approve: bool, relaunch_ok: bool) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.outstanding_quit != Some(self.id)
            || inner.snapshot.status != Status::RestartRequired
        {
            return false;
        }
        inner.outstanding_quit = None;
        if !approve {
            // Veto: stay RestartRequired, quit not authorized.
            return false;
        }
        if !relaunch_ok {
            inner.snapshot.status = Status::Failed(ErrorKind::Relaunch);
            inner.snapshot.action = Action::None;
            return false;
        }
        inner.snapshot.status = Status::Restarting;
        inner.snapshot.action = Action::None;
        true
    }
}

/// Whether `candidate` is a strictly newer version than `current`.
/// Semver ordering: numeric `x.y.z` core (1–3 components, missing ones
/// count as 0, leading `v` ignored, `+build` metadata ignored), and a
/// prerelease sorts before its release (`0.2.0-alpha < 0.2.0`), with
/// dot-separated prerelease identifiers compared per semver rules
/// (numeric identifiers numerically and before alphanumeric ones).
/// Malformed input on either side is `false`, never a panic.
pub fn version_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(candidate), Some(current)) => cmp_version(&candidate, &current) == Ordering::Greater,
        _ => false,
    }
}

/// Parsed semver-ish version; see [`version_newer`] for the accepted shape.
struct Version {
    core: [u64; 3],
    prerelease: Vec<PrereleaseId>,
}

enum PrereleaseId {
    Numeric(u64),
    Text(String),
}

fn parse_version(text: &str) -> Option<Version> {
    let text = text.trim();
    // Strip one leading v/V, but only when a digit follows ("v1.2.3").
    let text = match text.strip_prefix(['v', 'V']) {
        Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => rest,
        _ => text,
    };
    // Build metadata does not affect ordering.
    let text = text.split('+').next().unwrap_or(text);
    let (core_text, prerelease_text) = match text.split_once('-') {
        Some((core, prerelease)) => (core, Some(prerelease)),
        None => (text, None),
    };

    let parts: Vec<&str> = core_text.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut core = [0u64; 3];
    for (slot, part) in core.iter_mut().zip(&parts) {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *slot = part.parse().ok()?;
    }

    let mut prerelease = Vec::new();
    if let Some(prerelease_text) = prerelease_text {
        if prerelease_text.is_empty() {
            return None;
        }
        for id in prerelease_text.split('.') {
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return None;
            }
            if id.bytes().all(|b| b.is_ascii_digit()) {
                match id.parse::<u64>() {
                    Ok(n) => prerelease.push(PrereleaseId::Numeric(n)),
                    // Absurdly long numeric identifier: keep it as text
                    // rather than rejecting the whole version.
                    Err(_) => prerelease.push(PrereleaseId::Text(id.to_owned())),
                }
            } else {
                prerelease.push(PrereleaseId::Text(id.to_owned()));
            }
        }
    }

    Some(Version { core, prerelease })
}

fn cmp_version(a: &Version, b: &Version) -> Ordering {
    match a.core.cmp(&b.core) {
        Ordering::Equal => {}
        ordering => return ordering,
    }
    // A release outranks every prerelease of the same core version.
    match (a.prerelease.is_empty(), b.prerelease.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    for (x, y) in a.prerelease.iter().zip(&b.prerelease) {
        let ordering = match (x, y) {
            (PrereleaseId::Numeric(m), PrereleaseId::Numeric(n)) => m.cmp(n),
            (PrereleaseId::Numeric(_), PrereleaseId::Text(_)) => Ordering::Less,
            (PrereleaseId::Text(_), PrereleaseId::Numeric(_)) => Ordering::Greater,
            (PrereleaseId::Text(s), PrereleaseId::Text(t)) => s.cmp(t),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    a.prerelease.len().cmp(&b.prerelease.len())
}

/// Parse a GitHub `releases/latest` payload into a [`Release`].
///
/// Only top-level fields are read (`tag_name`, `name`, `body`,
/// `html_url`, `published_at`, `draft`, `prerelease`); nested objects
/// and arrays are skipped correctly, string escapes (`\"`, `\\`, `\/`,
/// `\n`, `\uXXXX` including surrogate pairs, …) are decoded, and a
/// `body` containing escaped quotes cannot smuggle in a fake field.
/// Returns `None` for malformed JSON, a missing/empty/unparseable
/// `tag_name`, or a draft/prerelease payload (`draft`/`prerelease`
/// present and `true` — `releases/latest` should never send those, but
/// a hand-fed or future payload must not announce one).
pub fn parse_release_json(json: &str) -> Option<Release> {
    let fields = top_level_fields(json)?;
    if field_bool(&fields, "draft") == Some(true) || field_bool(&fields, "prerelease") == Some(true)
    {
        return None;
    }
    let tag = field_str(&fields, "tag_name")?.trim().to_owned();
    if tag.is_empty() {
        return None;
    }
    let version = tag
        .strip_prefix('v')
        .filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(&tag)
        .to_owned();
    parse_version(&version)?;
    let url = field_str(&fields, "html_url")
        .filter(|url| !url.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("https://github.com/{REPO}/releases/tag/{tag}"));
    Some(Release {
        version,
        tag,
        name: field_str(&fields, "name").unwrap_or_default().to_owned(),
        notes: field_str(&fields, "body").unwrap_or_default().to_owned(),
        url,
        published_at: field_str(&fields, "published_at")
            .unwrap_or_default()
            .to_owned(),
    })
}

/// One top-level JSON value, reduced to what this module reads. Numbers
/// keep their raw token; `null`, objects and arrays collapse to `Other`
/// (their contents were still validated while skipping).
enum Field {
    Str(String),
    Bool(bool),
    Num(String),
    Other,
}

fn field_str<'a>(fields: &'a [(String, Field)], key: &str) -> Option<&'a str> {
    fields.iter().find_map(|(name, field)| match field {
        Field::Str(value) if name == key => Some(value.as_str()),
        _ => None,
    })
}

fn field_bool(fields: &[(String, Field)], key: &str) -> Option<bool> {
    fields.iter().find_map(|(name, field)| match field {
        Field::Bool(value) if name == key => Some(*value),
        _ => None,
    })
}

/// Parse a JSON object and return its top-level `(key, value)` pairs in
/// order. `None` unless the input is exactly one JSON object (plus
/// surrounding whitespace). Duplicate keys keep the first occurrence for
/// the `field_*` lookups above.
fn top_level_fields(json: &str) -> Option<Vec<(String, Field)>> {
    let mut scanner = Scanner {
        bytes: json.as_bytes(),
        pos: 0,
    };
    scanner.skip_ws();
    scanner.expect(b'{')?;
    let mut fields = Vec::new();
    scanner.skip_ws();
    if scanner.eat(b'}') {
        scanner.skip_ws();
        return (scanner.pos == scanner.bytes.len()).then_some(fields);
    }
    loop {
        scanner.skip_ws();
        let key = scanner.parse_string()?;
        scanner.skip_ws();
        scanner.expect(b':')?;
        let value = scanner.parse_value(0)?;
        fields.push((key, value));
        scanner.skip_ws();
        if scanner.eat(b',') {
            continue;
        }
        scanner.expect(b'}')?;
        break;
    }
    scanner.skip_ws();
    (scanner.pos == scanner.bytes.len()).then_some(fields)
}

/// A parsed JSON document, for the nested `brew info --json=v2`
/// payload. Numbers keep their raw token; only structure, strings and
/// booleans are read.
enum Json {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(fields) => fields
                .iter()
                .find_map(|(name, value)| (name == key).then_some(value)),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(value) => Some(value),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(value) => Some(*value),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[Json]> {
        match self {
            Json::Array(values) => Some(values),
            _ => None,
        }
    }
}

/// Parse a whole JSON document (exactly one value plus surrounding
/// whitespace). `None` on malformed input.
fn parse_json_document(json: &str) -> Option<Json> {
    let mut scanner = Scanner {
        bytes: json.as_bytes(),
        pos: 0,
    };
    let value = scanner.parse_json(0)?;
    scanner.skip_ws();
    (scanner.pos == scanner.bytes.len()).then_some(value)
}

/// Byte scanner for the small JSON subset above. Input is `&str`, so
/// string bytes copied verbatim stay valid UTF-8; `\uXXXX` escapes are
/// decoded to chars and re-encoded.
struct Scanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Scanner<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, byte: u8) -> Option<()> {
        self.eat(byte).then_some(())
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn literal(&mut self, text: &str) -> Option<()> {
        if self.bytes[self.pos..].starts_with(text.as_bytes()) {
            self.pos += text.len();
            Some(())
        } else {
            None
        }
    }

    /// Parse one JSON value, reduced to a top-level [`Field`].
    fn parse_value(&mut self, depth: usize) -> Option<Field> {
        Some(match self.parse_json(depth)? {
            Json::Str(value) => Field::Str(value),
            Json::Bool(value) => Field::Bool(value),
            Json::Num(token) => Field::Num(token),
            Json::Null | Json::Array(_) | Json::Object(_) => Field::Other,
        })
    }

    /// Parse one JSON value into a [`Json`] tree. `depth` caps nesting
    /// so adversarial input cannot overflow the stack.
    fn parse_json(&mut self, depth: usize) -> Option<Json> {
        if depth > 64 {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'"' => self.parse_string().map(Json::Str),
            b'{' => {
                self.pos += 1;
                let mut fields = Vec::new();
                self.skip_ws();
                if self.eat(b'}') {
                    return Some(Json::Object(fields));
                }
                loop {
                    self.skip_ws();
                    let key = self.parse_string()?;
                    self.skip_ws();
                    self.expect(b':')?;
                    let value = self.parse_json(depth + 1)?;
                    fields.push((key, value));
                    self.skip_ws();
                    if self.eat(b',') {
                        continue;
                    }
                    self.expect(b'}')?;
                    return Some(Json::Object(fields));
                }
            }
            b'[' => {
                self.pos += 1;
                let mut values = Vec::new();
                self.skip_ws();
                if self.eat(b']') {
                    return Some(Json::Array(values));
                }
                loop {
                    values.push(self.parse_json(depth + 1)?);
                    self.skip_ws();
                    if self.eat(b',') {
                        continue;
                    }
                    self.expect(b']')?;
                    return Some(Json::Array(values));
                }
            }
            b't' => self.literal("true").map(|()| Json::Bool(true)),
            b'f' => self.literal("false").map(|()| Json::Bool(false)),
            b'n' => self.literal("null").map(|()| Json::Null),
            b'-' | b'0'..=b'9' => {
                let start = self.pos;
                while matches!(
                    self.peek(),
                    Some(b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
                ) {
                    self.pos += 1;
                }
                let token = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                // Lenient number validation: shape errors that matter
                // (empty, lone "-", "1..2") fail the f64 parse.
                token.parse::<f64>().ok()?;
                Some(Json::Num(token.to_owned()))
            }
            _ => None,
        }
    }

    /// Parse a JSON string starting at the opening quote, decoding
    /// escapes. Unescaped control characters and bad escapes are
    /// malformed; a lone `\u` surrogate decodes to U+FFFD rather than
    /// rejecting the whole payload.
    fn parse_string(&mut self) -> Option<String> {
        self.expect(b'"')?;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let byte = self.peek()?;
            self.pos += 1;
            match byte {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let escape = self.peek()?;
                    self.pos += 1;
                    match escape {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0C),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let unit = self.parse_hex4()?;
                            let ch = if (0xD800..0xDC00).contains(&unit) {
                                // High surrogate: combine with a following
                                // \uDC00..\uDFFF when present.
                                let saved = self.pos;
                                let low = if self.eat(b'\\') && self.eat(b'u') {
                                    self.parse_hex4()
                                } else {
                                    None
                                };
                                match low {
                                    Some(low) if (0xDC00..0xE000).contains(&low) => {
                                        let scalar =
                                            0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                                        char::from_u32(scalar).unwrap_or('\u{FFFD}')
                                    }
                                    _ => {
                                        self.pos = saved;
                                        '\u{FFFD}'
                                    }
                                }
                            } else {
                                char::from_u32(unit).unwrap_or('\u{FFFD}')
                            };
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1F => return None,
                _ => out.push(byte),
            }
        }
    }

    fn parse_hex4(&mut self) -> Option<u32> {
        let digits = self.bytes.get(self.pos..self.pos + 4)?;
        let text = std::str::from_utf8(digits).ok()?;
        let value = u32::from_str_radix(text, 16).ok()?;
        self.pos += 4;
        Some(value)
    }
}

/// Output of one provider command, captured without a shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// Process exit code (`-1` when killed / unknown).
    pub status: i32,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
}

impl CommandOutput {
    /// Whether the command exited successfully.
    pub fn success(&self) -> bool {
        self.status == 0
    }
}

/// Runs one provider command by argv (never through a shell).
/// Production is [`SystemRunner`]; tests inject a fake that records
/// argv and replays fixtures.
pub trait CommandRunner {
    /// Run `argv[0]` with `argv[1..]`; `Err` on spawn failure or
    /// timeout, otherwise the captured output (any exit code).
    fn run(&self, argv: &[&str]) -> Result<CommandOutput, String>;
}

/// The production [`CommandRunner`]: direct spawn, stdin closed, both
/// streams captured with a size cap and a timeout.
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, argv: &[&str]) -> Result<CommandOutput, String> {
        let (program, args) = argv.split_first().ok_or("empty argv")?;
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())?;
        let drain = |pipe: Option<std::process::ChildStdout>| {
            pipe.map(|pipe| {
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let _ = pipe.take(MAX_RESPONSE_BYTES + 1).read_to_end(&mut buf);
                    buf
                })
            })
        };
        let stdout_thread = drain(child.stdout.take());
        let stderr_thread = child.stderr.take().map(|pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.take(MAX_RESPONSE_BYTES + 1).read_to_end(&mut buf);
                buf
            })
        });
        let deadline = std::time::Instant::now() + BREW_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let collect = |thread: Option<std::thread::JoinHandle<Vec<u8>>>| {
                        thread
                            .map(|t| t.join().unwrap_or_default())
                            .unwrap_or_default()
                    };
                    let stdout = collect(stdout_thread);
                    let stderr = collect(stderr_thread);
                    if stdout.len() as u64 > MAX_RESPONSE_BYTES
                        || stderr.len() as u64 > MAX_RESPONSE_BYTES
                    {
                        return Err("provider output too large".to_owned());
                    }
                    return Ok(CommandOutput {
                        status: status.code().unwrap_or(-1),
                        stdout: String::from_utf8_lossy(&stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&stderr).into_owned(),
                    });
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("provider command timed out".to_owned());
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error.to_string());
                }
            }
        }
    }
}

/// Timeout for one `brew` probe / upgrade command. Upgrades download,
/// so this is far above the release-fetch timeout.
const BREW_TIMEOUT: Duration = Duration::from_secs(600);

/// Classify how this copy was installed from the executable path, and
/// which Homebrew provider owns it when applicable:
///
/// - `…/Cellar/leech-rs/<version>/…` → Homebrew formula
/// - `…/Caskroom/leech-rs/<version>/…` → Homebrew cask
/// - `…/opt/leech-rs/…` → Homebrew formula (the `opt` symlink target
///   layout; casks do not install under `opt`)
/// - `…/Leech.app/Contents/MacOS/…` → `Direct`
/// - anything else → `Unknown`
///
/// A Homebrew copy starts as `Homebrew(Unavailable)`: classified, with a
/// verified receipt, but not probed. Only [`probe_homebrew`] — run only
/// when a newer release exists — can move it to `Ready` / `Pinned` /
/// `InspectionFailed`. Pure: both `/` and `\` separators are accepted
/// so fixtures classify identically on every platform.
pub fn classify_installation(exe_path: &Path) -> (Installation, Option<HomebrewKind>) {
    let text = exe_path.to_string_lossy();
    let parts: Vec<&str> = text
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    for pair in parts.windows(2) {
        if pair[1] != "leech-rs" {
            continue;
        }
        match pair[0] {
            "Cellar" | "opt" => {
                return (
                    Installation::Homebrew(HomebrewState::Unavailable),
                    Some(HomebrewKind::Formula),
                );
            }
            "Caskroom" => {
                return (
                    Installation::Homebrew(HomebrewState::Unavailable),
                    Some(HomebrewKind::Cask),
                );
            }
            _ => {}
        }
    }
    if parts
        .windows(3)
        .any(|w| w[0].ends_with(".app") && w[1] == "Contents" && w[2] == "MacOS")
    {
        return (Installation::Direct, None);
    }
    (Installation::Unknown, None)
}

/// `brew info` argv for probing one provider token.
pub fn brew_info_argv(kind: HomebrewKind, token: &str) -> Vec<String> {
    match kind {
        HomebrewKind::Formula => vec![
            "brew".to_owned(),
            "info".to_owned(),
            "--json=v2".to_owned(),
            token.to_owned(),
        ],
        HomebrewKind::Cask => vec![
            "brew".to_owned(),
            "info".to_owned(),
            "--json=v2".to_owned(),
            "--cask".to_owned(),
            token.to_owned(),
        ],
    }
}

/// `brew upgrade` argv for installing through one provider token.
pub fn brew_upgrade_argv(kind: HomebrewKind, token: &str) -> Vec<String> {
    match kind {
        HomebrewKind::Formula => vec!["brew".to_owned(), "upgrade".to_owned(), token.to_owned()],
        HomebrewKind::Cask => vec![
            "brew".to_owned(),
            "upgrade".to_owned(),
            "--cask".to_owned(),
            token.to_owned(),
        ],
    }
}

/// Probe Homebrew for a newer `release` and resolve the provider state.
///
/// Runs `brew info --json=v2` through `runner` and parses both the
/// formula shape (`formulae[].versions.stable`,
/// `formulae[].installed[].version`, `formulae[].pinned`) and the cask
/// shape (`casks[].version`, `casks[].installed`, `casks[].pinned`).
/// `Ready` iff installed == `current` && stable == `release.version`
/// && not pinned; `Pinned` when pinned; `Unavailable` when the probe
/// succeeds but any equality fails or the entry is absent;
/// `InspectionFailed` when the command fails or its output does not
/// parse. Callers must only probe when a newer release exists — see
/// [`resolve_installation`], which enforces that.
pub fn probe_homebrew(
    runner: &dyn CommandRunner,
    kind: HomebrewKind,
    token: &str,
    current: &str,
    release: &Release,
) -> HomebrewState {
    let argv = brew_info_argv(kind, token);
    let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    let output = match runner.run(&argv_refs) {
        Ok(output) if output.success() => output,
        _ => return HomebrewState::InspectionFailed,
    };
    let Some(document) = parse_json_document(&output.stdout) else {
        return HomebrewState::InspectionFailed;
    };
    let (stable, installed, pinned) = match kind {
        HomebrewKind::Formula => {
            let Some(formulae) = document.get("formulae").and_then(Json::as_array) else {
                return HomebrewState::InspectionFailed;
            };
            let Some(entry) = formulae.iter().find(|entry| {
                entry.get("name").and_then(Json::as_str) == Some("leech-rs")
                    || entry.get("full_name").and_then(Json::as_str) == Some(token)
            }) else {
                return HomebrewState::Unavailable;
            };
            let stable = entry
                .get("versions")
                .and_then(|versions| versions.get("stable"))
                .and_then(Json::as_str);
            let installed = entry
                .get("installed")
                .and_then(Json::as_array)
                .and_then(|installed| installed.first())
                .and_then(|first| first.get("version"))
                .and_then(Json::as_str);
            let pinned = entry.get("pinned").and_then(Json::as_bool).unwrap_or(false);
            (stable, installed, pinned)
        }
        HomebrewKind::Cask => {
            let Some(casks) = document.get("casks").and_then(Json::as_array) else {
                return HomebrewState::InspectionFailed;
            };
            let Some(entry) = casks.iter().find(|entry| {
                entry.get("token").and_then(Json::as_str) == Some("leech-rs")
                    || entry.get("full_token").and_then(Json::as_str) == Some(token)
            }) else {
                return HomebrewState::Unavailable;
            };
            let stable = entry.get("version").and_then(Json::as_str);
            let installed = entry.get("installed").and_then(Json::as_str);
            let pinned = entry.get("pinned").and_then(Json::as_bool).unwrap_or(false);
            (stable, installed, pinned)
        }
    };
    if pinned {
        return HomebrewState::Pinned;
    }
    let versions_equal = |a: Option<&str>, b: &str| match (a, parse_version(b)) {
        (Some(a), Some(b)) => {
            parse_version(a).is_some_and(|a| cmp_version(&a, &b) == Ordering::Equal)
        }
        _ => false,
    };
    if versions_equal(installed, current) && versions_equal(stable, &release.version) {
        HomebrewState::Ready
    } else {
        HomebrewState::Unavailable
    }
}

/// Resolve the installation for a completed check: classify from
/// `exe_path`, and probe Homebrew **only** when `release` is newer than
/// `current` (a current Homebrew install has a verified receipt but no
/// newer version to probe, and must not spawn `brew`). Returns the
/// installation and provider kind for [`Updater::complete_check`].
pub fn resolve_installation(
    runner: &dyn CommandRunner,
    config: &Config,
    exe_path: &Path,
    release: &Release,
) -> (Installation, Option<HomebrewKind>) {
    let (installation, kind) = classify_installation(exe_path);
    if !config.probe_formula || !version_newer(&release.version, &config.current) {
        return (installation, kind);
    }
    match (installation, kind) {
        (Installation::Homebrew(_), Some(kind)) => {
            let token = match kind {
                HomebrewKind::Formula => &config.formula,
                HomebrewKind::Cask => &config.cask,
            };
            let state = probe_homebrew(runner, kind, token, &config.current, release);
            (Installation::Homebrew(state), Some(kind))
        }
        _ => (installation, kind),
    }
}

impl Updater {
    /// Install through the provider: for a Homebrew-`Ready` snapshot,
    /// run the `brew upgrade` argv through `runner` (blocking) and
    /// complete the install from its exit status; for `Direct`, start
    /// the install and leave completion to the provider via
    /// [`Updater::complete_install`]. Refused exactly like
    /// [`Updater::install`].
    pub fn install_with(&self, runner: &dyn CommandRunner, busy: bool) -> bool {
        let snapshot = self.snapshot();
        if !self.install(busy) {
            return false;
        }
        if let (Installation::Homebrew(HomebrewState::Ready), Some(kind)) =
            (snapshot.installation, snapshot.homebrew_kind)
        {
            let config = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .config
                .clone();
            let token = match kind {
                HomebrewKind::Formula => &config.formula,
                HomebrewKind::Cask => &config.cask,
            };
            let argv = brew_upgrade_argv(kind, token);
            let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            let result = match runner.run(&argv_refs) {
                Ok(output) if output.success() => Ok(()),
                _ => Err(ErrorKind::Upgrade),
            };
            self.complete_install(result);
        }
        true
    }
}

/// Run one full synchronous check into `updater`: fetch the latest
/// release from `source`, resolve the installation from `exe_path`
/// (probing Homebrew through `runner` only when newer), and complete
/// the check. The caller must have started the check
/// ([`Updater::check`] or an automatic [`Updater::poll`]); returns the
/// resulting snapshot. Fetch failure is `Failed(Network)`, unparseable
/// payload `Failed(Response)` — the legacy source surface cannot
/// distinguish rate-limit / HTTP failures, so those kinds are only
/// reachable through [`Updater::fail_check`] with a richer source.
pub fn run_check(
    updater: &Updater,
    source: &dyn ReleaseSource,
    runner: &dyn CommandRunner,
    exe_path: &Path,
) -> Snapshot {
    let config = updater
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .config
        .clone();
    match source.latest_release_json() {
        None => {
            updater.fail_check(CheckFailure::new(ErrorKind::Network));
        }
        Some(json) => match parse_release_json(&json) {
            None => {
                updater.fail_check(CheckFailure::new(ErrorKind::Response));
            }
            Some(release) => {
                let (installation, kind) =
                    resolve_installation(runner, &config, exe_path, &release);
                updater.complete_check(release, installation, kind);
            }
        },
    }
    updater.snapshot()
}

/// Automatic-updates preference file location from environment values:
/// `$XDG_CONFIG_HOME` when set, non-empty and absolute, else
/// `$HOME/.config`, always under `leech-rs/auto-updates.json`. Pure, so
/// tests do not mutate the process environment.
#[cfg_attr(windows, allow(dead_code))]
pub fn auto_updates_path_from(
    xdg_config_home: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    let base = match xdg_config_home {
        Some(dir) if !dir.is_empty() && Path::new(dir).is_absolute() => PathBuf::from(dir),
        _ => match home {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir).join(".config"),
            _ => return None,
        },
    };
    Some(base.join("leech-rs").join("auto-updates.json"))
}

/// Windows preference location: `%APPDATA%\\leech-rs\\auto-updates.json`,
/// falling back to `%USERPROFILE%\\AppData\\Roaming\\…`. Pure.
#[cfg(any(windows, test))]
pub fn windows_auto_updates_path_from(
    app_data: Option<&str>,
    user_profile: Option<&str>,
) -> Option<PathBuf> {
    let base = match app_data {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => match user_profile {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("AppData").join("Roaming"),
            _ => return None,
        },
    };
    Some(base.join("leech-rs").join("auto-updates.json"))
}

/// [`auto_updates_path_from`] reading the real environment (Windows:
/// `%APPDATA%`, see [`windows_auto_updates_path_from`]).
#[cfg(not(windows))]
pub fn auto_updates_path() -> Option<PathBuf> {
    auto_updates_path_from(
        std::env::var("XDG_CONFIG_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

/// The automatic-updates preference under `%APPDATA%`.
#[cfg(windows)]
pub fn auto_updates_path() -> Option<PathBuf> {
    windows_auto_updates_path_from(
        std::env::var("APPDATA").ok().as_deref(),
        std::env::var("USERPROFILE").ok().as_deref(),
    )
}

/// Load the automatic-updates opt-in at `path`. **Default OFF**: a
/// missing, unreadable or corrupt file, or anything but an explicit
/// `{"automatic":true}`, is opted out (upstream `NSUserDefaults`
/// `boolForKey` semantics).
pub fn load_auto_updates(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let Some(fields) = top_level_fields(&text) else {
        return false;
    };
    field_bool(&fields, "automatic") == Some(true)
}

/// Save the automatic-updates opt-in at `path`, creating parent
/// directories. Best-effort and silent, like the throttle cache; pair
/// with [`Updater::set_automatic`] so opting out also cancels a pending
/// automatic check.
pub fn save_auto_updates(path: &Path, automatic: bool) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, format!("{{\"automatic\":{automatic}}}"));
}

/// [`load_auto_updates`] at [`auto_updates_path`], OFF when there is no
/// path.
pub fn load_default_auto_updates() -> bool {
    auto_updates_path().is_some_and(|path| load_auto_updates(&path))
}

/// [`save_auto_updates`] at [`auto_updates_path`], silently skipped
/// when there is no path.
pub fn save_default_auto_updates(automatic: bool) {
    if let Some(path) = auto_updates_path() {
        save_auto_updates(&path, automatic);
    }
}

/// Whether an automatic check is due: opted in and the daily throttle
/// allows it. Opted out never checks automatically.
pub fn should_auto_check(automatic: bool, last_unix: u64, now_unix: u64) -> bool {
    automatic && should_check(last_unix, now_unix)
}

/// Throttle state persisted between runs: when the last check ran and
/// the newest version already seen (so the UI can avoid re-announcing
/// the same release). Stored as one small JSON object, hand-parsed by
/// the same scanner as the release payload:
/// `{"last_check_unix":123,"last_seen_version":"0.2.0"}`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateCache {
    /// Unix seconds of the last completed check, `0` if never.
    pub last_check_unix: u64,
    /// Newest available version already recorded, empty if none.
    pub last_seen_version: String,
}

/// Whether an automatic check is due: never checked, or at least
/// [`CHECK_INTERVAL_SECS`] since the last one. A last-check time more
/// than one interval in the future (corrupt cache, clock moved) also
/// counts as due instead of blocking checks indefinitely; a small
/// clock step backwards does not trigger a check.
pub fn should_check(last_unix: u64, now_unix: u64) -> bool {
    if last_unix == 0 {
        return true;
    }
    match now_unix.checked_sub(last_unix) {
        Some(elapsed) => elapsed >= CHECK_INTERVAL_SECS,
        None => last_unix - now_unix > CHECK_INTERVAL_SECS,
    }
}

/// Fold a completed check into the cache: always stamp the time, and
/// remember an available version so it is announced once.
pub fn record_check(cache: &mut UpdateCache, check: &UpdateCheck) {
    cache.last_check_unix = check.checked_at_unix;
    if let UpdateStatus::Available(release) = &check.status {
        cache.last_seen_version = release.version.clone();
    }
}

/// Whether `release` is worth announcing given the cache: newer than
/// `current` and not the version already recorded as seen.
pub fn should_notify(cache: &UpdateCache, release: &Release, current: &str) -> bool {
    version_newer(&release.version, current) && cache.last_seen_version != release.version
}

/// Cache file location from environment values: `$XDG_CACHE_HOME` when
/// set, non-empty and absolute, else `$HOME/.cache`, always under
/// `leech-rs/update-check.json`. `None` when neither yields a path.
/// Pure, so tests do not mutate the process environment. Windows
/// uses `windows_cache_path_from` instead, hence the allowance.
#[cfg_attr(windows, allow(dead_code))]
pub fn cache_path_from(xdg_cache_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    let base = match xdg_cache_home {
        Some(dir) if !dir.is_empty() && Path::new(dir).is_absolute() => PathBuf::from(dir),
        _ => match home {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir).join(".cache"),
            _ => return None,
        },
    };
    Some(base.join("leech-rs").join("update-check.json"))
}

/// Windows cache location from environment values:
/// `%LOCALAPPDATA%\\leech-rs\\update-check.json`, falling back to
/// `%USERPROFILE%\\AppData\\Local\\leech-rs\\update-check.json` when
/// `LOCALAPPDATA` is unset or empty. `None` when neither yields a
/// path. Pure, so tests do not mutate the process environment;
/// compiled on other platforms only for its test, hence the cfg.
#[cfg(any(windows, test))]
pub fn windows_cache_path_from(
    local_app_data: Option<&str>,
    user_profile: Option<&str>,
) -> Option<PathBuf> {
    let base = match local_app_data {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => match user_profile {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("AppData").join("Local"),
            _ => return None,
        },
    };
    Some(base.join("leech-rs").join("update-check.json"))
}

/// [`cache_path_from`] reading the real environment. On Windows the
/// cache lives under `%LOCALAPPDATA%` instead (see
/// [`windows_cache_path_from`]).
#[cfg(not(windows))]
pub fn cache_path() -> Option<PathBuf> {
    cache_path_from(
        std::env::var("XDG_CACHE_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

/// The update-check cache under `%LOCALAPPDATA%` (see
/// [`windows_cache_path_from`]).
#[cfg(windows)]
pub fn cache_path() -> Option<PathBuf> {
    windows_cache_path_from(
        std::env::var("LOCALAPPDATA").ok().as_deref(),
        std::env::var("USERPROFILE").ok().as_deref(),
    )
}

/// Load the cache at `path`. Best-effort and silent: a missing, unreadable
/// or corrupt file is the default (never checked) cache.
pub fn load_cache(path: &Path) -> UpdateCache {
    let Ok(text) = fs::read_to_string(path) else {
        return UpdateCache::default();
    };
    let Some(fields) = top_level_fields(&text) else {
        return UpdateCache::default();
    };
    let last_check_unix = fields
        .iter()
        .find_map(|(name, field)| match field {
            Field::Num(token) if name == "last_check_unix" => token.parse().ok(),
            _ => None,
        })
        .unwrap_or(0);
    UpdateCache {
        last_check_unix,
        last_seen_version: field_str(&fields, "last_seen_version")
            .unwrap_or_default()
            .to_owned(),
    }
}

/// Save the cache at `path`, creating parent directories. Best-effort
/// and silent: every IO failure is ignored, the next run just checks
/// again sooner than the throttle would like.
pub fn save_cache(path: &Path, cache: &UpdateCache) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let text = format!(
        "{{\"last_check_unix\":{},\"last_seen_version\":\"{}\"}}",
        cache.last_check_unix,
        json_escape(&cache.last_seen_version)
    );
    let _ = fs::write(path, text);
}

/// [`load_cache`] at [`cache_path`], default cache when there is no path.
pub fn load_default_cache() -> UpdateCache {
    cache_path()
        .map(|path| load_cache(&path))
        .unwrap_or_default()
}

/// [`save_cache`] at [`cache_path`], silently skipped when there is no path.
pub fn save_default_cache(cache: &UpdateCache) {
    if let Some(path) = cache_path() {
        save_cache(&path, cache);
    }
}

/// Escape a string for inclusion in the cache JSON written by
/// [`save_cache`]. Versions are plain, but the cache must round-trip
/// whatever was recorded.
fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSource(Option<String>);

    impl ReleaseSource for FakeSource {
        fn latest_release_json(&self) -> Option<String> {
            self.0.clone()
        }
    }

    fn release_json(tag: &str) -> String {
        format!(
            r#"{{"tag_name":"{tag}","name":"Leech {tag}","body":"Notes.","html_url":"https://github.com/turjaun985123/leech-rs/releases/tag/{tag}","published_at":"2026-12-26T00:00:00Z","draft":false,"prerelease":false}}"#
        )
    }

    #[test]
    fn version_newer_table() {
        // (candidate, current, expected)
        let cases = [
            ("0.2.0", "0.1.0", true),
            ("0.1.0", "0.1.0", false),
            ("0.1.0", "0.2.0", false),
            ("v0.2.0", "0.1.9", true),
            ("0.2.0", "v0.1.9", true),
            ("0.10.0", "0.9.9", true),
            ("1.0.0", "0.99.99", true),
            ("0.2", "0.1.9", true),
            ("0.2.0", "0.2", false),
            ("2", "1.9.9", true),
            ("0.2.0-alpha", "0.1.0", true),
            ("0.2.0-alpha", "0.2.0", false),
            ("0.2.0", "0.2.0-alpha", true),
            ("0.2.0+build.5", "0.2.0", false),
            ("0.2.1+build", "0.2.0", true),
            // Malformed input is never newer.
            ("", "0.1.0", false),
            ("v", "0.1.0", false),
            ("latest", "0.1.0", false),
            ("1..2", "0.1.0", false),
            ("1.2.3.4", "0.1.0", false),
            ("1.2.3-", "0.1.0", false),
            ("1.2.x", "0.1.0", false),
            ("0.2.0", "garbage", false),
            ("0.2.0", "", false),
        ];
        for (candidate, current, expected) in cases {
            assert_eq!(
                version_newer(candidate, current),
                expected,
                "version_newer({candidate:?}, {current:?})"
            );
        }
    }

    #[test]
    fn prerelease_ordering_follows_semver() {
        // The ordering example from the semver specification.
        let chain = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        for pair in chain.windows(2) {
            assert!(version_newer(pair[1], pair[0]), "{} > {}", pair[1], pair[0]);
            assert!(
                !version_newer(pair[0], pair[1]),
                "{} !> {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn parse_release_fixture_with_escapes_and_nesting() {
        // Nested author fields come first and must not shadow the
        // top-level ones; the body carries escaped quotes, a fake
        // tag_name, \n, \/ and \u escapes.
        let json = r###"{
            "url": "https://api.github.com/repos/turjaun985123/leech-rs/releases/1",
            "author": {
                "login": "turjaun985123",
                "name": "Nested Name",
                "html_url": "https://github.com/turjaun985123",
                "tag_name": "v9.9.9"
            },
            "assets": [{"name": "leech-rs.tar.gz", "size": 12345}],
            "tag_name": "v0.2.0",
            "name": "Leech 0.2.0",
            "draft": false,
            "prerelease": false,
            "published_at": "2026-12-26T10:00:00Z",
            "html_url": "https://github.com/turjaun985123/leech-rs/releases/tag/v0.2.0",
            "body": "## Changes\n- Said \"tag_name\": \"v9.9.9\" in prose\n- Path a\/b, dash \u2014, emoji \ud83e\udd80, tab\tend"
        }"###;
        let release = parse_release_json(json).expect("fixture parses");
        assert_eq!(release.version, "0.2.0");
        assert_eq!(release.tag, "v0.2.0");
        assert_eq!(release.name, "Leech 0.2.0");
        assert_eq!(
            release.url,
            "https://github.com/turjaun985123/leech-rs/releases/tag/v0.2.0"
        );
        assert_eq!(release.published_at, "2026-12-26T10:00:00Z");
        assert_eq!(
            release.notes,
            "## Changes\n- Said \"tag_name\": \"v9.9.9\" in prose\n- Path a/b, dash \u{2014}, emoji \u{1F980}, tab\tend"
        );
    }

    #[test]
    fn parse_release_defaults_and_url_fallback() {
        let release = parse_release_json(r#"{"tag_name":"0.3.1","name":null,"body":null}"#)
            .expect("minimal payload parses");
        assert_eq!(release.version, "0.3.1");
        assert_eq!(release.name, "");
        assert_eq!(release.notes, "");
        assert_eq!(release.published_at, "");
        assert_eq!(
            release.url,
            "https://github.com/turjaun985123/leech-rs/releases/tag/0.3.1"
        );
    }

    #[test]
    fn parse_release_rejects_draft_prerelease_and_malformed() {
        let rejected = [
            r#"{"tag_name":"v0.2.0","draft":true}"#,
            r#"{"tag_name":"v0.2.0","prerelease":true}"#,
            r#"{"name":"No tag"}"#,
            r#"{"tag_name":""}"#,
            r#"{"tag_name":123}"#,
            r#"{"tag_name":"not-a-version"}"#,
            "",
            "not json",
            // Truncated, trailing garbage, trailing comma, bad escape,
            // array instead of object, and a GitHub error payload.
            r#"{"tag_name":"v0.2.0""#,
            r#"{"tag_name":"v0.2.0"} junk"#,
            r#"{"tag_name":"v0.2.0",}"#,
            r#"{"tag_name":"v0.2.0\q"}"#,
            r#"[{"tag_name":"v0.2.0"}]"#,
            r#"{"message":"Not Found"}"#,
        ];
        for json in rejected {
            assert_eq!(parse_release_json(json), None, "should reject {json:?}");
        }
    }

    #[test]
    fn check_with_fake_source() {
        let available = check(
            &FakeSource(Some(release_json("v0.2.0"))),
            "0.1.0",
            1_700_000_000,
        );
        assert_eq!(available.checked_at_unix, 1_700_000_000);
        match &available.status {
            UpdateStatus::Available(release) => assert_eq!(release.version, "0.2.0"),
            other => panic!("expected Available, got {other:?}"),
        }

        let current = check(&FakeSource(Some(release_json("v0.1.0"))), "0.1.0", 42);
        assert_eq!(current.status, UpdateStatus::Current);

        let older = check(&FakeSource(Some(release_json("v0.0.9"))), "0.1.0", 42);
        assert_eq!(older.status, UpdateStatus::Current);

        // Offline and garbage both land on Unknown, silently.
        let offline = check(&FakeSource(None), "0.1.0", 42);
        assert_eq!(offline.status, UpdateStatus::Unknown);
        let garbage = check(
            &FakeSource(Some("<html>nope</html>".to_owned())),
            "0.1.0",
            42,
        );
        assert_eq!(garbage.status, UpdateStatus::Unknown);
    }

    #[test]
    fn panel_strings_mirror_upstream() {
        let release = parse_release_json(&release_json("v0.2.0")).expect("fixture parses");
        let available = panel(&UpdateStatus::Available(release), "0.1.0");
        assert_eq!(available.heading, "Leech 0.2.0 is available");
        assert_eq!(
            available.detail,
            "You have Leech 0.1.0. Review the release on GitHub to update manually."
        );
        assert_eq!(available.command, COMMAND_NONE);
        assert!(!available.can_opt_in);
        assert_eq!(available.notes, "Notes.");
        assert_eq!(
            available.url,
            "https://github.com/turjaun985123/leech-rs/releases/tag/v0.2.0"
        );

        let current = panel(&UpdateStatus::Current, "0.1.0");
        assert_eq!(current.heading, "Leech is up to date");
        assert_eq!(current.detail, "You have Leech 0.1.0.");
        assert_eq!(current.notes, "");
        assert_eq!(current.url, "");

        let unknown = panel(&UpdateStatus::Unknown, "0.1.0");
        assert_eq!(unknown.heading, "Couldn’t update Leech");
        assert_eq!(unknown.detail, "Check your connection and try again.");

        assert_eq!(
            panel(&UpdateStatus::Checking, "0.1.0").heading,
            "Checking for updates…"
        );
        assert_eq!(
            panel(&UpdateStatus::Checking, "0.1.0").detail,
            "Checking GitHub and your installation."
        );
        assert_eq!(
            panel(&UpdateStatus::Cancelled, "0.1.0").heading,
            "Update check cancelled"
        );
        assert_eq!(
            panel(&UpdateStatus::Cancelled, "0.1.0").detail,
            "Choose Check for Updates to try again."
        );

        // Empty notes fall back to upstream's placeholder (is_empty,
        // not trimmed: whitespace notes are shown as-is).
        let bare =
            parse_release_json(r#"{"tag_name":"v0.2.0","body":""}"#).expect("fixture parses");
        assert_eq!(
            panel(&UpdateStatus::Available(bare), "0.1.0").notes,
            "No release notes."
        );
    }

    #[test]
    fn throttle_boundaries() {
        let day = CHECK_INTERVAL_SECS;
        assert!(should_check(0, 0));
        assert!(should_check(0, 1_700_000_000));
        assert!(!should_check(1_000, 1_000));
        assert!(!should_check(1_000, 1_000 + day - 1));
        assert!(should_check(1_000, 1_000 + day));
        assert!(should_check(1_000, 1_000 + day * 30));
        // Small clock step backwards: no check. Corrupt far-future
        // stamp: check instead of blocking forever.
        assert!(!should_check(2_000, 1_000));
        assert!(should_check(1_000 + day + 1, 1_000));
    }

    // The fixtures are Unix-absolute paths; on Windows `/xdg/cache`
    // is not absolute and the XDG branch never fires, by design.
    #[cfg(unix)]
    #[test]
    fn cache_path_resolution() {
        assert_eq!(
            cache_path_from(Some("/xdg/cache"), Some("/home/u")),
            Some(PathBuf::from("/xdg/cache/leech-rs/update-check.json"))
        );
        // Relative or empty XDG values are ignored, per the XDG spec.
        assert_eq!(
            cache_path_from(Some("relative/cache"), Some("/home/u")),
            Some(PathBuf::from("/home/u/.cache/leech-rs/update-check.json"))
        );
        assert_eq!(
            cache_path_from(Some(""), Some("/home/u")),
            Some(PathBuf::from("/home/u/.cache/leech-rs/update-check.json"))
        );
        assert_eq!(
            cache_path_from(None, Some("/home/u")),
            Some(PathBuf::from("/home/u/.cache/leech-rs/update-check.json"))
        );
        assert_eq!(cache_path_from(None, None), None);
        assert_eq!(cache_path_from(None, Some("")), None);
    }

    #[test]
    fn windows_cache_path_resolution() {
        assert_eq!(
            windows_cache_path_from(Some("C:\\Users\\u\\AppData\\Local"), Some("C:\\Users\\u")),
            Some(
                PathBuf::from("C:\\Users\\u\\AppData\\Local")
                    .join("leech-rs")
                    .join("update-check.json")
            )
        );
        // LOCALAPPDATA unset or empty falls back under USERPROFILE.
        for local in [None, Some("")] {
            assert_eq!(
                windows_cache_path_from(local, Some("C:\\Users\\u")),
                Some(
                    PathBuf::from("C:\\Users\\u")
                        .join("AppData")
                        .join("Local")
                        .join("leech-rs")
                        .join("update-check.json")
                )
            );
        }
        assert_eq!(windows_cache_path_from(None, None), None);
        assert_eq!(windows_cache_path_from(Some(""), Some("")), None);
    }

    #[test]
    fn cache_roundtrip_and_corruption() {
        let dir = std::env::temp_dir().join(format!(
            "leech-rs-updates-test-{}-cache",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("update-check.json");

        // Missing file is the default cache.
        assert_eq!(load_cache(&path), UpdateCache::default());

        let cache = UpdateCache {
            last_check_unix: 1_700_000_000,
            last_seen_version: "0.2.0".to_owned(),
        };
        save_cache(&path, &cache);
        assert_eq!(load_cache(&path), cache);

        // Corrupt content falls back to the default, silently.
        fs::write(&path, "not json at all").expect("write corrupt cache");
        assert_eq!(load_cache(&path), UpdateCache::default());
        fs::write(&path, r#"{"last_check_unix":"soon"}"#).expect("write typed-wrong cache");
        assert_eq!(load_cache(&path), UpdateCache::default());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_and_notify_once() {
        let mut cache = UpdateCache::default();
        let result = check(
            &FakeSource(Some(release_json("v0.2.0"))),
            "0.1.0",
            1_700_000_000,
        );
        let UpdateStatus::Available(release) = &result.status else {
            panic!("expected Available, got {:?}", result.status);
        };
        assert!(should_notify(&cache, release, "0.1.0"));
        record_check(&mut cache, &result);
        assert_eq!(cache.last_check_unix, 1_700_000_000);
        assert_eq!(cache.last_seen_version, "0.2.0");
        assert!(!should_notify(&cache, release, "0.1.0"));
        // Not newer than current never notifies, seen or not.
        assert!(!should_notify(&UpdateCache::default(), release, "0.2.0"));
    }
    // ---- Upstream fixture ports (leech_tests.blood ~1536-1761) ----

    fn snapshot(
        status: Status,
        current: &str,
        release: Option<Release>,
        installation: Installation,
        action: Action,
    ) -> Snapshot {
        Snapshot {
            status,
            release,
            installation,
            action,
            http_status: 200,
            ..Snapshot::new(current)
        }
    }

    fn release(version: &str, notes: &str) -> Release {
        parse_release_json(&format!(
            r#"{{"tag_name":"v{version}","body":{notes:?},"html_url":"https://example.org","draft":false,"prerelease":false}}"#
        ))
        .expect("fixture release parses")
    }

    #[test]
    fn panel_current_shows_changelog_and_exact_tag_link() {
        // Upstream: html_url is ignored; the link is the exact tag.
        let mut current = snapshot(
            Status::Current,
            "1.0.0",
            Some(release("1.0.0", "<b>Map</b>")),
            Installation::Unknown,
            Action::ShowRelease,
        );
        let panel = update_panel(&current, false);
        assert_eq!(panel.heading, "Leech is up to date");
        assert_eq!(panel.detail, "You have Leech 1.0.0.");
        assert_eq!(panel.notes, "<b>Map</b>");
        assert_eq!(
            panel.url,
            "https://github.com/turjaun985123/leech-rs/releases/tag/v1.0.0"
        );
        assert!(!panel.can_opt_in);
        current.installation = Installation::Homebrew(HomebrewState::Unavailable);
        assert!(update_panel(&current, false).can_opt_in);
        current.installation = Installation::Direct;
        assert!(update_panel(&current, false).can_opt_in);
        // Current with an older latest release names it.
        current.release = Some(release("0.9.0", ""));
        assert_eq!(
            update_panel(&current, false).detail,
            "You have Leech 1.0.0. The latest stable release is 0.9.0."
        );
        assert_eq!(update_panel(&current, false).notes, "No release notes.");
        // Failed rate-limit with no release: no notes, no link.
        current.release = None;
        current.status = Status::Failed(ErrorKind::RateLimit);
        let error = update_panel(&current, false);
        assert!(error.detail.contains("limit"));
        assert!(error.notes.is_empty() && error.url.is_empty());
    }

    #[test]
    fn panel_offers_install_only_for_matching_verified_provider() {
        let mut next = snapshot(
            Status::Available,
            "0.1.5",
            Some(release("1.0.0", "")),
            Installation::Homebrew(HomebrewState::Unavailable),
            Action::ShowRelease,
        );
        let brew = update_panel(&next, false);
        assert_eq!(brew.heading, "Leech 1.0.0 is available");
        assert_eq!(brew.command, COMMAND_NONE);
        assert!(!brew.can_opt_in);
        assert_eq!(brew.notes, "No release notes.");
        assert_eq!(
            brew.url,
            "https://github.com/turjaun985123/leech-rs/releases/tag/v1.0.0"
        );
        assert!(brew.detail.contains("not available yet"));

        next.installation = Installation::Homebrew(HomebrewState::Pinned);
        let pinned = update_panel(&next, false);
        assert!(pinned.detail.contains("pinned"));
        assert_eq!(pinned.command, COMMAND_NONE);
        assert!(!pinned.can_opt_in);

        next.installation = Installation::Homebrew(HomebrewState::InspectionFailed);
        let failed = update_panel(&next, false);
        assert!(failed.detail.contains("could not check Homebrew"));
        assert!(!failed.can_opt_in);

        next.installation = Installation::Unknown;
        let manual = update_panel(&next, true);
        assert!(manual.detail.contains("manually"));
        assert_eq!(manual.command, COMMAND_NONE);
        assert_eq!(manual.url, brew.url);

        // Mismatched action never installs.
        next.action = Action::UpgradeFormula;
        assert!(!installable(&next));
        next.installation = Installation::Homebrew(HomebrewState::Ready);
        let ready = update_panel(&next, false);
        assert_eq!(ready.command, COMMAND_INSTALL);
        assert!(ready.can_opt_in);
        assert!(ready.detail.contains("Homebrew will update"));
        // Busy and Defer both withhold the command.
        let busy = update_panel(&next, true);
        assert_eq!(busy.command, COMMAND_NONE);
        assert!(busy.detail.contains("Wait for the scan"));
        next.action = Action::Defer;
        assert_eq!(update_panel(&next, false).command, COMMAND_NONE);
        next.action = Action::AskSparkle;
        assert!(!installable(&next));
        next.installation = Installation::Direct;
        let direct = update_panel(&next, false);
        assert_eq!(direct.command, COMMAND_INSTALL);
        assert!(direct.can_opt_in);
        assert!(direct.detail.contains("Sparkle will verify"));
        next.action = Action::UpgradeFormula;
        assert!(!installable(&next));
        // Cask twin of UpgradeFormula installs for Ready Homebrew.
        next.installation = Installation::Homebrew(HomebrewState::Ready);
        next.action = Action::UpgradeCask;
        assert!(installable(&next));
    }

    #[test]
    fn panel_installing_restart_and_failure_retain_link() {
        let mut next = snapshot(
            Status::Installing,
            "0.1.5",
            Some(release("1.0.0", "Notes")),
            Installation::Homebrew(HomebrewState::Ready),
            Action::ShowRelease,
        );
        next.progress = Some(32);
        let progress = update_panel(&next, false);
        assert_eq!(progress.heading, "Updating Leech…");
        assert!(progress.detail.contains("32%"));
        assert_eq!(progress.command, COMMAND_NONE);
        next.progress = None;
        assert_eq!(
            update_panel(&next, false).detail,
            "You can close this panel. Keep Leech open."
        );
        next.status = Status::RestartRequired;
        assert_eq!(update_panel(&next, true).command, COMMAND_NONE);
        assert!(
            update_panel(&next, true)
                .detail
                .contains("before restarting")
        );
        assert_eq!(update_panel(&next, false).command, COMMAND_RESTART);
        next.status = Status::Restarting;
        assert_eq!(update_panel(&next, false).command, COMMAND_NONE);
        assert_eq!(update_panel(&next, false).heading, "Restarting Leech…");
        next.status = Status::Failed(ErrorKind::Relaunch);
        let failed = update_panel(&next, false);
        assert!(failed.detail.contains("manually"));
        assert_eq!(failed.command, COMMAND_NONE);
        assert!(!failed.url.is_empty());
    }

    #[test]
    fn panel_error_taxonomy_strings() {
        let base = snapshot(
            Status::Failed(ErrorKind::Network),
            "0.2.1",
            None,
            Installation::Unknown,
            Action::None,
        );
        let detail = |kind: ErrorKind, http: u16, retry: Option<u64>| {
            let mut snap = base.clone();
            snap.status = Status::Failed(kind);
            snap.http_status = http;
            snap.retry_after_seconds = retry;
            let panel = update_panel(&snap, false);
            assert_eq!(panel.heading, "Couldn’t update Leech");
            assert_eq!(panel.command, COMMAND_NONE);
            assert!(!panel.can_opt_in);
            panel.detail
        };
        assert_eq!(
            detail(ErrorKind::Configuration, 0, None),
            "This copy of Leech cannot check for updates."
        );
        assert_eq!(
            detail(ErrorKind::Unsupported, 0, None),
            "This copy of Leech cannot check for updates."
        );
        assert_eq!(
            detail(ErrorKind::RateLimit, 429, Some(300)),
            "GitHub rate limit reached. Try again after 300 seconds."
        );
        assert_eq!(
            detail(ErrorKind::RateLimit, 429, Some(1)),
            "GitHub rate limit reached. Try again after 1 second."
        );
        assert_eq!(
            detail(ErrorKind::RateLimit, 429, None),
            "GitHub reached its request limit. Try again later."
        );
        assert_eq!(
            detail(ErrorKind::Response, 200, None),
            "GitHub returned invalid release data."
        );
        assert_eq!(
            detail(ErrorKind::Http, 503, None),
            "GitHub returned HTTP 503. Try again later."
        );
        for kind in [ErrorKind::Upgrade, ErrorKind::Provider] {
            assert_eq!(
                detail(kind, 200, None),
                "The provider could not complete the update. Check the release and try again."
            );
        }
        assert_eq!(
            detail(ErrorKind::Signature, 200, None),
            "The update failed verification. Leech will not install it."
        );
        assert_eq!(
            detail(ErrorKind::Relaunch, 200, None),
            "Leech could not restart. Reopen it manually."
        );
        assert_eq!(
            detail(ErrorKind::Network, 0, None),
            "Check your connection and try again."
        );
    }

    #[test]
    fn release_url_is_exact_tag_and_validated() {
        assert_eq!(
            release_url(REPO, "v0.2.1").as_deref(),
            Some("https://github.com/turjaun985123/leech-rs/releases/tag/v0.2.1")
        );
        assert_eq!(
            release_url(REPO, "0.2.1").as_deref(),
            Some("https://github.com/turjaun985123/leech-rs/releases/tag/0.2.1")
        );
        for (repo, tag) in [
            ("", "v1.0.0"),
            ("noslash", "v1.0.0"),
            ("a/b/c", "v1.0.0"),
            (REPO, ""),
            (REPO, "v1.0.0/../x"),
            (REPO, "v1.0.0?x=1"),
            (REPO, "v1.0.0 x"),
        ] {
            assert_eq!(release_url(repo, tag), None, "{repo} {tag}");
        }
    }

    fn updater_at(current: &str) -> Updater {
        Updater::new(Config {
            current: current.to_owned(),
            ..Config::default()
        })
    }

    #[test]
    fn updater_idle_config_failure_and_retry() {
        let config = Config {
            repo: String::new(),
            ..Config::default()
        };
        assert!(config.probe_formula);
        assert_eq!(config.formula, "turjaun985123/tap/leech-rs");
        assert_eq!(config.bundle_id, "com.github.turjaun985123.leech-rs");
        let updater = Updater::new(config);
        assert_eq!(updater.poll(Policy::default()).status, Status::Idle);
        assert!(updater.check());
        let failed = updater.poll(Policy::default());
        assert_eq!(failed.status, Status::Failed(ErrorKind::Configuration));
        let panel = update_panel(&failed, false);
        assert_eq!(panel.command, COMMAND_NONE);
        assert!(!panel.can_opt_in);
        assert!(panel.url.is_empty());
        assert!(!updater.install(false));
        assert!(matches!(
            updater.restart(false),
            RestartOutcome::Failed(ErrorKind::Configuration)
        ));

        // Manual checks can cancel and retry; unsupported copies stay manual.
        for installation in [
            Installation::Unknown,
            Installation::Homebrew(HomebrewState::Pinned),
            Installation::Homebrew(HomebrewState::Unavailable),
            Installation::Homebrew(HomebrewState::InspectionFailed),
        ] {
            let updater = updater_at("1.0.0");
            assert!(updater.check() && updater.cancel());
            assert_eq!(updater.poll(Policy::default()).status, Status::Cancelled);
            assert!(updater.check());
            assert!(updater.complete_check(release("2.0.0", "<b>Notes</b>"), installation, None));
            let next = updater.poll(Policy::default());
            assert_eq!(next.status, Status::Available);
            let panel = update_panel(&next, false);
            assert_eq!(panel.notes, "<b>Notes</b>");
            assert_eq!(panel.command, COMMAND_NONE);
            assert!(!updater.install(false));
            assert!(matches!(updater.restart(false), RestartOutcome::NotReady));
        }
        // Invalid payload and rate limit through fail_check.
        let updater = updater_at("1.0.0");
        assert!(updater.check());
        assert!(updater.fail_check(CheckFailure::new(ErrorKind::Response)));
        assert!(
            update_panel(&updater.snapshot(), false)
                .detail
                .contains("invalid")
        );
        assert!(updater.check());
        assert!(updater.fail_check(CheckFailure::rate_limit(Some(300))));
        assert!(
            update_panel(&updater.snapshot(), false)
                .detail
                .contains("300 seconds")
        );
    }

    #[test]
    fn opt_out_cancels_pending_automatic_but_preserves_manual() {
        let updater = updater_at("0.2.1");
        let automatic = Policy {
            automatic: true,
            busy: false,
        };
        let manual = Policy::default();
        assert_eq!(updater.poll_at(automatic, 1_000).status, Status::Checking);
        let cancelled = updater.poll_at(manual, 1_001);
        assert_eq!(cancelled.status, Status::Cancelled);
        assert!(cancelled.release.is_none());
        assert!(!updater.install(false));
        assert!(
            update_panel(&cancelled, false)
                .heading
                .contains("cancelled")
        );
        // Manual check + install still work after opting out.
        assert!(updater.check());
        assert!(updater.complete_check(
            release("2.0.0", ""),
            Installation::Homebrew(HomebrewState::Ready),
            Some(HomebrewKind::Formula),
        ));
        assert_eq!(updater.poll_at(manual, 1_002).status, Status::Available);
        assert!(updater.install(false) && !updater.cancel());
        assert_eq!(updater.poll_at(manual, 1_003).status, Status::Installing);
        assert!(updater.complete_install(Ok(())));
        assert_eq!(
            updater.poll_at(manual, 1_004).status,
            Status::RestartRequired
        );
        let RestartOutcome::Homebrew(request) = updater.restart(false) else {
            panic!("expected Homebrew quit request");
        };
        assert!(request.finish(true));
        assert_eq!(updater.snapshot().status, Status::Restarting);
    }

    #[test]
    fn automatic_install_defers_while_busy_and_needs_idle_restart() {
        let busy = Policy {
            automatic: true,
            busy: true,
        };
        let idle = Policy {
            automatic: true,
            busy: false,
        };
        let manual = Policy::default();

        // Homebrew: busy defers, opting out (manual poll) disarms the
        // automatic install, manual install still works.
        let brew = updater_at("0.2.1");
        assert_eq!(brew.poll_at(busy, 1_000).status, Status::Checking);
        assert!(brew.complete_check(
            release("2.0.0", ""),
            Installation::Homebrew(HomebrewState::Ready),
            Some(HomebrewKind::Formula),
        ));
        let deferred = brew.poll_at(busy, 1_001);
        assert_eq!(deferred.action, Action::Defer);
        assert!(!brew.install(true));
        assert_eq!(brew.poll_at(manual, 1_002).status, Status::Available);
        assert_eq!(brew.poll_at(idle, 1_003).status, Status::Available);
        assert!(brew.install(false) && !brew.cancel());
        brew.set_progress(50);
        assert_eq!(brew.poll_at(manual, 1_004).progress, Some(50));
        assert!(brew.complete_install(Ok(())));
        assert_eq!(brew.snapshot().status, Status::RestartRequired);
        assert!(matches!(brew.restart(true), RestartOutcome::Vetoed));
        let RestartOutcome::Homebrew(cancelled) = brew.restart(false) else {
            panic!("expected Homebrew quit request");
        };
        assert!(matches!(brew.restart(false), RestartOutcome::NotReady));
        assert!(!cancelled.finish(false)); // veto: quit not authorized
        assert_eq!(brew.poll_at(manual, 1_005).status, Status::RestartRequired);
        let RestartOutcome::Homebrew(interrupted) = brew.restart(false) else {
            panic!("expected Homebrew quit request");
        };
        // A busy poll expires the outstanding request.
        assert_eq!(brew.poll_at(busy, 1_006).status, Status::RestartRequired);
        let RestartOutcome::Homebrew(fresh) = brew.restart(false) else {
            panic!("expected Homebrew quit request");
        };
        assert!(!cancelled.finish(true));
        assert!(!interrupted.finish(true));
        assert!(fresh.finish(true));
        assert!(!fresh.finish(true)); // single-use
        assert_eq!(brew.poll_at(manual, 1_007).status, Status::Restarting);

        // Direct: busy defers, first idle automatic poll installs.
        let direct = updater_at("0.2.1");
        assert_eq!(direct.poll_at(busy, 1_000).status, Status::Checking);
        assert!(direct.complete_check(release("2.0.0", ""), Installation::Direct, None));
        assert_eq!(direct.poll_at(busy, 1_001).action, Action::Defer);
        assert_eq!(direct.poll_at(idle, 1_002).status, Status::Installing);
        direct.set_progress(50);
        assert_eq!(direct.poll_at(manual, 1_003).progress, Some(50));
        assert!(direct.complete_install(Ok(())));
        assert!(matches!(direct.restart(true), RestartOutcome::Vetoed));
        assert!(matches!(direct.restart(false), RestartOutcome::Direct));
        assert_eq!(direct.poll_at(idle, 1_004).status, Status::Restarting);
    }

    #[test]
    fn update_failures_never_authorize_quit() {
        for (kind, installation) in [
            (
                ErrorKind::Upgrade,
                Installation::Homebrew(HomebrewState::Ready),
            ),
            (ErrorKind::Signature, Installation::Direct),
        ] {
            let updater = updater_at("0.2.1");
            assert!(updater.check());
            assert!(updater.complete_check(
                release("2.0.0", ""),
                installation,
                Some(HomebrewKind::Formula),
            ));
            assert!(installable(&updater.snapshot()));
            assert!(updater.install(false));
            updater.set_progress(50);
            assert!(updater.complete_install(Err(kind)));
            let result = updater.snapshot();
            assert_eq!(result.status, Status::Failed(kind));
            assert!(matches!(updater.restart(false), RestartOutcome::Failed(_)));
            let panel = update_panel(&result, false);
            assert_eq!(panel.command, COMMAND_NONE);
            assert!(!panel.url.is_empty());
        }
        // Relaunch failure: approving quit whose relaunch fails.
        let updater = updater_at("0.2.1");
        assert!(updater.check());
        assert!(updater.complete_check(
            release("2.0.0", ""),
            Installation::Homebrew(HomebrewState::Ready),
            Some(HomebrewKind::Formula),
        ));
        assert!(updater.install(false) && updater.complete_install(Ok(())));
        let RestartOutcome::Homebrew(request) = updater.restart(false) else {
            panic!("expected Homebrew quit request");
        };
        assert!(!request.finish_with(true, false));
        assert_eq!(
            updater.snapshot().status,
            Status::Failed(ErrorKind::Relaunch)
        );
        assert!(matches!(
            updater.restart(false),
            RestartOutcome::Failed(ErrorKind::Relaunch)
        ));
        // Explicit expiry also voids a request.
        let updater = updater_at("0.2.1");
        assert!(updater.check());
        assert!(updater.complete_check(
            release("2.0.0", ""),
            Installation::Homebrew(HomebrewState::Ready),
            Some(HomebrewKind::Formula),
        ));
        assert!(updater.install(false) && updater.complete_install(Ok(())));
        let RestartOutcome::Homebrew(request) = updater.restart(false) else {
            panic!("expected Homebrew quit request");
        };
        updater.expire_quit_request();
        assert!(!request.finish(true));
        assert_eq!(updater.snapshot().status, Status::RestartRequired);
    }

    // ---- Homebrew provider ----

    struct FakeRunner {
        calls: std::cell::RefCell<Vec<Vec<String>>>,
        outputs: std::cell::RefCell<Vec<Result<CommandOutput, String>>>,
    }

    impl FakeRunner {
        fn new(outputs: Vec<Result<CommandOutput, String>>) -> Self {
            FakeRunner {
                calls: std::cell::RefCell::new(Vec::new()),
                outputs: std::cell::RefCell::new(outputs),
            }
        }

        fn ok(stdout: &str) -> Result<CommandOutput, String> {
            Ok(CommandOutput {
                status: 0,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            })
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, argv: &[&str]) -> Result<CommandOutput, String> {
            self.calls
                .borrow_mut()
                .push(argv.iter().map(|arg| arg.to_string()).collect());
            let mut outputs = self.outputs.borrow_mut();
            if outputs.is_empty() {
                Err("no fixture output".to_owned())
            } else {
                outputs.remove(0)
            }
        }
    }

    const FORMULA_INFO: &str = r#"{"formulae":[{"name":"leech-rs","full_name":"turjaun985123/tap/leech-rs","versions":{"stable":"2.0.0"},"installed":[{"version":"0.2.1"}],"pinned":false}],"casks":[]}"#;
    const CASK_INFO: &str = r#"{"formulae":[],"casks":[{"token":"leech-rs","full_token":"turjaun985123/tap/leech-rs","version":"2.0.0","installed":"0.2.1","pinned":false}]}"#;

    #[test]
    fn classify_installation_from_exe_path() {
        let cases = [
            (
                "/opt/homebrew/Cellar/leech-rs/0.2.1/bin/leech-rs",
                Installation::Homebrew(HomebrewState::Unavailable),
                Some(HomebrewKind::Formula),
            ),
            (
                "/home/linuxbrew/.linuxbrew/Cellar/leech-rs/0.2.1/bin/leech-rs",
                Installation::Homebrew(HomebrewState::Unavailable),
                Some(HomebrewKind::Formula),
            ),
            (
                "/opt/homebrew/opt/leech-rs/bin/leech-rs",
                Installation::Homebrew(HomebrewState::Unavailable),
                Some(HomebrewKind::Formula),
            ),
            (
                "/opt/homebrew/Caskroom/leech-rs/0.2.1/Leech.app/Contents/MacOS/leech-rs",
                Installation::Homebrew(HomebrewState::Unavailable),
                Some(HomebrewKind::Cask),
            ),
            (
                "/Applications/Leech.app/Contents/MacOS/leech-rs",
                Installation::Direct,
                None,
            ),
            ("/usr/local/bin/leech-rs", Installation::Unknown, None),
            (
                "/opt/homebrew/Cellar/other/1.0/bin/other",
                Installation::Unknown,
                None,
            ),
        ];
        for (path, installation, kind) in cases {
            assert_eq!(
                classify_installation(Path::new(path)),
                (installation, kind),
                "{path}"
            );
        }
    }

    #[test]
    fn brew_probe_formula_and_cask_fixtures() {
        let next = release("2.0.0", "");
        // Formula ready, exact argv.
        let runner = FakeRunner::new(vec![FakeRunner::ok(FORMULA_INFO)]);
        assert_eq!(
            probe_homebrew(&runner, HomebrewKind::Formula, FORMULA, "0.2.1", &next),
            HomebrewState::Ready
        );
        assert_eq!(runner.calls.borrow().len(), 1);
        assert_eq!(
            runner.calls.borrow()[0],
            vec!["brew", "info", "--json=v2", "turjaun985123/tap/leech-rs"]
        );
        // Cask ready, exact argv.
        let runner = FakeRunner::new(vec![FakeRunner::ok(CASK_INFO)]);
        assert_eq!(
            probe_homebrew(&runner, HomebrewKind::Cask, CASK, "0.2.1", &next),
            HomebrewState::Ready
        );
        assert_eq!(
            runner.calls.borrow()[0],
            vec![
                "brew",
                "info",
                "--json=v2",
                "--cask",
                "turjaun985123/tap/leech-rs"
            ]
        );
        // Pinned formula / cask.
        for (kind, info) in [
            (
                HomebrewKind::Formula,
                FORMULA_INFO.replace("\"pinned\":false", "\"pinned\":true"),
            ),
            (
                HomebrewKind::Cask,
                CASK_INFO.replace("\"pinned\":false", "\"pinned\":true"),
            ),
        ] {
            let runner = FakeRunner::new(vec![FakeRunner::ok(&info)]);
            assert_eq!(
                probe_homebrew(&runner, kind, FORMULA, "0.2.1", &next),
                HomebrewState::Pinned
            );
        }
        // Stable not yet at the release, installed mismatch, absent
        // entry: Unavailable.
        for info in [
            FORMULA_INFO.replace("\"stable\":\"2.0.0\"", "\"stable\":\"0.2.1\""),
            FORMULA_INFO.replace("\"version\":\"0.2.1\"", "\"version\":\"0.2.0\""),
            r#"{"formulae":[],"casks":[]}"#.to_owned(),
            FORMULA_INFO.replace(
                "\"installed\":[{\"version\":\"0.2.1\"}]",
                "\"installed\":[]",
            ),
        ] {
            let runner = FakeRunner::new(vec![FakeRunner::ok(&info)]);
            assert_eq!(
                probe_homebrew(&runner, HomebrewKind::Formula, FORMULA, "0.2.1", &next),
                HomebrewState::Unavailable,
                "{info}"
            );
        }
        // Command failure / garbage output: InspectionFailed.
        for output in [
            Err("brew not found".to_owned()),
            Ok(CommandOutput {
                status: 1,
                stdout: String::new(),
                stderr: "nope".to_owned(),
            }),
            FakeRunner::ok("not json"),
            FakeRunner::ok("{}"),
        ] {
            let runner = FakeRunner::new(vec![output]);
            assert_eq!(
                probe_homebrew(&runner, HomebrewKind::Formula, FORMULA, "0.2.1", &next),
                HomebrewState::InspectionFailed
            );
        }
    }

    #[test]
    fn no_probe_when_current_and_upgrade_argv() {
        let config = Config {
            current: "0.2.1".to_owned(),
            ..Config::default()
        };
        let exe = Path::new("/opt/homebrew/Cellar/leech-rs/0.2.1/bin/leech-rs");
        // Current release: classified but never probed.
        let runner = FakeRunner::new(vec![]);
        let (installation, kind) =
            resolve_installation(&runner, &config, exe, &release("0.2.1", ""));
        assert_eq!(
            installation,
            Installation::Homebrew(HomebrewState::Unavailable)
        );
        assert_eq!(kind, Some(HomebrewKind::Formula));
        assert!(runner.calls.borrow().is_empty());
        // Older release: also no probe.
        let runner = FakeRunner::new(vec![]);
        resolve_installation(&runner, &config, exe, &release("0.2.0", ""));
        assert!(runner.calls.borrow().is_empty());
        // Newer release: probed once.
        let runner = FakeRunner::new(vec![FakeRunner::ok(FORMULA_INFO)]);
        let (installation, _) = resolve_installation(&runner, &config, exe, &release("2.0.0", ""));
        assert_eq!(installation, Installation::Homebrew(HomebrewState::Ready));
        assert_eq!(runner.calls.borrow().len(), 1);
        // Direct / unknown copies never probe.
        let runner = FakeRunner::new(vec![]);
        resolve_installation(
            &runner,
            &config,
            Path::new("/Applications/Leech.app/Contents/MacOS/leech-rs"),
            &release("2.0.0", ""),
        );
        assert!(runner.calls.borrow().is_empty());

        // Install runs the exact brew upgrade argv and completes.
        let updater = updater_at("0.2.1");
        assert!(updater.check());
        assert!(updater.complete_check(
            release("2.0.0", ""),
            Installation::Homebrew(HomebrewState::Ready),
            Some(HomebrewKind::Cask),
        ));
        let runner = FakeRunner::new(vec![FakeRunner::ok("upgraded")]);
        assert!(updater.install_with(&runner, false));
        assert_eq!(
            runner.calls.borrow()[0],
            vec!["brew", "upgrade", "--cask", "turjaun985123/tap/leech-rs"]
        );
        assert_eq!(updater.snapshot().status, Status::RestartRequired);
        // Formula argv and upgrade failure.
        assert_eq!(
            brew_upgrade_argv(HomebrewKind::Formula, FORMULA),
            vec!["brew", "upgrade", "turjaun985123/tap/leech-rs"]
        );
        let updater = updater_at("0.2.1");
        assert!(updater.check());
        assert!(updater.complete_check(
            release("2.0.0", ""),
            Installation::Homebrew(HomebrewState::Ready),
            Some(HomebrewKind::Formula),
        ));
        let runner = FakeRunner::new(vec![Ok(CommandOutput {
            status: 1,
            stdout: String::new(),
            stderr: "boom".to_owned(),
        })]);
        assert!(updater.install_with(&runner, false));
        assert_eq!(
            updater.snapshot().status,
            Status::Failed(ErrorKind::Upgrade)
        );
    }

    #[test]
    fn run_check_end_to_end_with_fake_source_and_runner() {
        let updater = updater_at("0.2.1");
        assert!(updater.check());
        let runner = FakeRunner::new(vec![FakeRunner::ok(FORMULA_INFO)]);
        let snapshot = run_check(
            &updater,
            &FakeSource(Some(release_json("v2.0.0"))),
            &runner,
            Path::new("/opt/homebrew/Cellar/leech-rs/0.2.1/bin/leech-rs"),
        );
        assert_eq!(snapshot.status, Status::Available);
        assert!(installable(&snapshot));
        assert_eq!(runner.calls.borrow().len(), 1);
        // Offline: Failed(Network), no probe.
        let updater = updater_at("0.2.1");
        assert!(updater.check());
        let runner = FakeRunner::new(vec![]);
        let snapshot = run_check(
            &updater,
            &FakeSource(None),
            &runner,
            Path::new("/usr/local/bin/leech-rs"),
        );
        assert_eq!(snapshot.status, Status::Failed(ErrorKind::Network));
        assert!(runner.calls.borrow().is_empty());
    }

    #[test]
    fn auto_updates_pref_defaults_off_and_roundtrips() {
        let dir =
            std::env::temp_dir().join(format!("leech-rs-updates-test-{}-pref", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("auto-updates.json");
        assert!(!load_auto_updates(&path)); // missing = OFF
        save_auto_updates(&path, true);
        assert!(load_auto_updates(&path));
        save_auto_updates(&path, false);
        assert!(!load_auto_updates(&path));
        fs::write(&path, "garbage").expect("write corrupt pref");
        assert!(!load_auto_updates(&path));
        fs::write(&path, r#"{"automatic":"yes"}"#).expect("write typed-wrong pref");
        assert!(!load_auto_updates(&path));
        let _ = fs::remove_dir_all(&dir);

        assert!(!should_auto_check(false, 0, 1_700_000_000));
        assert!(should_auto_check(true, 0, 1_700_000_000));
        #[cfg(unix)]
        {
            assert_eq!(
                auto_updates_path_from(Some("/xdg/config"), Some("/home/u")),
                Some(PathBuf::from("/xdg/config/leech-rs/auto-updates.json"))
            );
            assert_eq!(
                auto_updates_path_from(None, Some("/home/u")),
                Some(PathBuf::from("/home/u/.config/leech-rs/auto-updates.json"))
            );
            assert_eq!(auto_updates_path_from(None, None), None);
        }
        assert_eq!(
            windows_auto_updates_path_from(Some("C:\\Users\\u\\AppData\\Roaming"), None),
            Some(
                PathBuf::from("C:\\Users\\u\\AppData\\Roaming")
                    .join("leech-rs")
                    .join("auto-updates.json")
            )
        );
    }
}
