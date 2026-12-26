//! Update check against GitHub releases of `turjaun985123/leech-rs`.
//!
//! Ports the panel semantics of upstream `updates.blood` (v0.1.10):
//! heading / detail / notes / url, the Current / Available / Checking /
//! Cancelled statuses, "Leech X is available", "Leech is up to date /
//! You have Leech V", "No release notes.", and silent-ish failure (any
//! network or parse problem is [`UpdateStatus::Unknown`], never an error
//! surfaced to the user). Transfusion, Homebrew and Sparkle are *not*
//! ported: there is no in-app install, upgrade or restart here, only
//! notification plus a link to review the release on GitHub.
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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Version of this build, from `Cargo.toml`.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// GitHub repository whose releases are checked.
pub const REPO: &str = "turjaun985123/leech-rs";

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

/// Panel text for one status, mirroring upstream `UpdatePanel` minus the
/// Transfusion command / opt-in fields, which have no port here.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdatePanel {
    /// Panel heading, e.g. `"Leech 0.2.0 is available"`.
    pub heading: String,
    /// Panel detail line under the heading.
    pub detail: String,
    /// Release notes, `"No release notes."` when the release has none,
    /// empty when there is no release to show.
    pub notes: String,
    /// Release page to open, empty when there is nothing to link to.
    pub url: String,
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

/// Panel text for `status` running version `current`, with upstream's
/// strings adapted to a notify-and-link flow (no Homebrew/Sparkle hints).
pub fn panel(status: &UpdateStatus, current: &str) -> UpdatePanel {
    match status {
        UpdateStatus::Checking => UpdatePanel {
            heading: "Checking for updates…".to_owned(),
            detail: "Checking GitHub for the latest release.".to_owned(),
            ..UpdatePanel::default()
        },
        UpdateStatus::Cancelled => UpdatePanel {
            heading: "Update check cancelled".to_owned(),
            detail: "Choose Check for Updates to try again.".to_owned(),
            ..UpdatePanel::default()
        },
        UpdateStatus::Current => UpdatePanel {
            heading: "Leech is up to date".to_owned(),
            detail: format!("You have Leech {current}."),
            ..UpdatePanel::default()
        },
        UpdateStatus::Available(release) => UpdatePanel {
            heading: format!("Leech {} is available", release.version),
            detail: format!("You have Leech {current}. Review the release on GitHub to update."),
            notes: if release.notes.trim().is_empty() {
                "No release notes.".to_owned()
            } else {
                release.notes.clone()
            },
            url: release.url.clone(),
        },
        UpdateStatus::Unknown => UpdatePanel {
            heading: "Update check unavailable".to_owned(),
            detail: "Leech could not reach GitHub. Check your connection and try again.".to_owned(),
            ..UpdatePanel::default()
        },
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

    /// Parse one JSON value. `depth` caps nesting so adversarial input
    /// cannot overflow the stack while skipping nested structures.
    fn parse_value(&mut self, depth: usize) -> Option<Field> {
        if depth > 64 {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'"' => self.parse_string().map(Field::Str),
            b'{' => {
                self.pos += 1;
                self.skip_ws();
                if self.eat(b'}') {
                    return Some(Field::Other);
                }
                loop {
                    self.skip_ws();
                    self.parse_string()?;
                    self.skip_ws();
                    self.expect(b':')?;
                    self.parse_value(depth + 1)?;
                    self.skip_ws();
                    if self.eat(b',') {
                        continue;
                    }
                    self.expect(b'}')?;
                    return Some(Field::Other);
                }
            }
            b'[' => {
                self.pos += 1;
                self.skip_ws();
                if self.eat(b']') {
                    return Some(Field::Other);
                }
                loop {
                    self.parse_value(depth + 1)?;
                    self.skip_ws();
                    if self.eat(b',') {
                        continue;
                    }
                    self.expect(b']')?;
                    return Some(Field::Other);
                }
            }
            b't' => self.literal("true").map(|()| Field::Bool(true)),
            b'f' => self.literal("false").map(|()| Field::Bool(false)),
            b'n' => self.literal("null").map(|()| Field::Other),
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
                Some(Field::Num(token.to_owned()))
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
            "You have Leech 0.1.0. Review the release on GitHub to update."
        );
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
        assert_eq!(unknown.heading, "Update check unavailable");
        assert!(unknown.detail.contains("could not reach GitHub"));

        assert_eq!(
            panel(&UpdateStatus::Checking, "0.1.0").heading,
            "Checking for updates…"
        );
        assert_eq!(
            panel(&UpdateStatus::Cancelled, "0.1.0").heading,
            "Update check cancelled"
        );
        assert_eq!(
            panel(&UpdateStatus::Cancelled, "0.1.0").detail,
            "Choose Check for Updates to try again."
        );

        // Empty notes fall back to upstream's placeholder.
        let bare =
            parse_release_json(r#"{"tag_name":"v0.2.0","body":"  "}"#).expect("fixture parses");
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
            windows_cache_path_from(
                Some("C:\\Users\\u\\AppData\\Local"),
                Some("C:\\Users\\u")
            ),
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
}
