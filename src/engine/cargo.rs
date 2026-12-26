//! Cargo `build.target-dir` configured targets, ported from upstream
//! `cargo_target.blood` and the Cargo parts of `windows.blood`.
//!
//! Upstream this is Windows-only: the scan enumerates a project's
//! exact `.cargo` folder, the legacy `config` beats the modern
//! `config.toml` (whose use additionally proves `config` absent), the
//! config file must be 1..=16384 bytes, the `.cargo` directory must be
//! proven case-insensitive before any alias name is trusted, and the
//! declared target is only ever compared with already inventoried
//! items — never opened or added to the scan. A configured target
//! renames an existing cache item (exact, handle-validated
//! CACHEDIR.TAG) to a Rust build; see `scan::apply_configured_targets`.
//!
//! On Unix there is no rename, exactly as upstream: [`declared_target`]
//! stays a pure function with its tests, and [`configured_target`]
//! always answers `None`.

use std::path::{Path, PathBuf};

use super::classify::{MARK_CARGO, windows_project_root};

/// Largest config file upstream reads (`size <= 16384` in
/// `list_windows`, `win_read_local` exact mode).
pub const MAX_CONFIG_BYTES: u64 = 16_384;

/// The target directory declared in a `.cargo/config[.toml]` document
/// for the project at `project`, or `None` when the document does not
/// declare a recognizable one.
///
/// Upstream `declared_target` rules: no `include`, `build.target-dir`
/// must be a single path component or `../<component>`, the leaf must
/// not be empty, `.`, `..`, or contain `:` or `{` (no drive letters,
/// no template variables), and the resulting target must itself be a
/// Windows project root (`windows_project_root`), so `../AppData` or a
/// hidden leaf never promotes. The TOML reading is deliberately
/// minimal — section headers, dotted keys and quoted strings — because
/// anything it cannot read simply yields `None`, never a wrong path.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn declared_target(project: &Path, bytes: &[u8]) -> Option<PathBuf> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut in_build = false;
    let mut raw: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(section) = line.strip_prefix('[') {
            let section = section.split(']').next()?.trim();
            if section == "include" || section.starts_with("include.") {
                return None;
            }
            in_build = section == "build";
            continue;
        }
        let (key, value) = line.split_once('=')?;
        let key = key.trim();
        if key == "include" && !in_build {
            return None;
        }
        let wanted = (in_build && key == "target-dir") || key == "build.target-dir";
        if wanted {
            // A duplicate key is a TOML error upstream; never let the
            // second declaration silently win.
            if raw.is_some() {
                return None;
            }
            raw = Some(parse_toml_string(value.trim())?);
        }
    }
    let raw = raw?;
    let normalized = raw.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    let (base, leaf) = match parts.as_slice() {
        [leaf] => (project.to_path_buf(), *leaf),
        ["..", leaf] => (project.parent()?.to_path_buf(), *leaf),
        _ => return None,
    };
    if leaf.is_empty() || leaf == "." || leaf == ".." || leaf.contains(':') || leaf.contains('{') {
        return None;
    }
    let target = base.join(leaf);
    if windows_project_root(&target) {
        Some(target)
    } else {
        None
    }
}

/// A TOML basic (`"…"`) or literal (`'…'`) string, with trailing
/// comment allowed. Anything else (array, number, table) is `None`.
fn parse_toml_string(value: &str) -> Option<String> {
    let mut chars = value.chars();
    match chars.next()? {
        '\'' => {
            let rest = chars.as_str();
            let end = rest.find('\'')?;
            Some(rest[..end].to_string())
        }
        '"' => {
            let mut out = String::new();
            let mut escaped = false;
            for c in chars {
                if escaped {
                    match c {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        _ => return None,
                    }
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    return Some(out);
                } else {
                    out.push(c);
                }
            }
            None
        }
        _ => None,
    }
}

/// Upstream `win_cargo_alias_marks`: alias marks (`TARGET`-style
/// folder, `cargo.toml`-style file) are promoted only when the
/// containing directory is proven case-insensitive — `case_flags` is
/// `Some(0)` from `FileCaseSensitiveInfo`. A case-sensitive directory
/// (`Some(nonzero)`) or a failed query (`None`) keeps exact-name
/// behavior only. Promotion also needs a Cargo file: either the exact
/// `Cargo.toml` mark beside the alias (`cargo_file`) or the alias
/// Cargo mark itself.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn win_cargo_alias_marks(aliases: u16, cargo_file: bool, case_flags: Option<u32>) -> u16 {
    if case_flags != Some(0) {
        return 0;
    }
    if cargo_file || aliases & MARK_CARGO != 0 {
        aliases
    } else {
        0
    }
}

/// What the scan inventory found under one exact config name in a
/// project's `.cargo` folder. `Other` is anything that is not a plain
/// regular file the scan counted: a directory, a skipped reparse or
/// offline entry, a special file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))] // Windows inventory constructs these
pub enum ConfigEntry {
    Absent,
    File(u64),
    Other,
}

/// Which config file upstream reads, given the inventoried legacy
/// `config` and modern `config.toml` entries: legacy beats modern, a
/// present-but-unusable legacy file (wrong kind, or size outside
/// 1..=16384) blocks the modern one entirely — upstream's absence
/// proof for `config` would fail — and the modern file is read only
/// when the legacy name is absent and its own size is in range.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn config_choice(legacy: ConfigEntry, modern: ConfigEntry) -> Option<&'static str> {
    let usable = |entry: ConfigEntry| matches!(entry, ConfigEntry::File(size) if (1..=MAX_CONFIG_BYTES).contains(&size));
    match legacy {
        ConfigEntry::File(_) if usable(legacy) => Some("config"),
        ConfigEntry::Absent if usable(modern) => Some("config.toml"),
        _ => None,
    }
}

/// The configured target for `project`, from the scan inventory of
/// its exact `.cargo` folder (`cargo_dir`, with the legacy/modern
/// entries the scan counted there). Windows-only, as upstream: the
/// `.cargo` directory must be proven case-insensitive, the chosen
/// config is read through the handle walk in [`win_read_local`]
/// (modern additionally proving `config` absent at read time), and
/// the declared path is returned for comparison with inventoried
/// items, never opened.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn configured_target_exact(
    project: &Path,
    cargo_dir: &Path,
    legacy: ConfigEntry,
    modern: ConfigEntry,
) -> Option<PathBuf> {
    #[cfg(not(windows))]
    {
        let _ = (project, cargo_dir, legacy, modern);
        None
    }
    #[cfg(windows)]
    {
        let name = config_choice(legacy, modern)?;
        if win_case_flags(cargo_dir) != Some(0) {
            return None;
        }
        let absent = if name == "config.toml" {
            Some("config")
        } else {
            None
        };
        let bytes = win_read_local(cargo_dir, name, absent, true)?;
        declared_target(project, &bytes)
    }
}

/// Read the configured target for the project at `project` from its
/// exact `.cargo` folder, inventorying that folder by exact name
/// first. Windows-only; on Unix this always answers `None` and no
/// cache item is renamed, exactly as upstream. The scan itself uses
/// [`configured_target_exact`] with its own inventory, so a config
/// created after the scan can never rename an item.
#[cfg_attr(not(windows), allow(dead_code))]
#[allow(dead_code)] // pure rule, scan uses exact inventory
pub fn configured_target(project: &Path) -> Option<PathBuf> {
    #[cfg(not(windows))]
    {
        let _ = project;
        None
    }
    #[cfg(windows)]
    {
        let cargo_dir = project.join(".cargo");
        let (mut legacy, mut modern) = (ConfigEntry::Absent, ConfigEntry::Absent);
        for entry in std::fs::read_dir(&cargo_dir).ok()?.filter_map(|e| e.ok()) {
            let slot = match entry.file_name().to_str() {
                Some("config") => &mut legacy,
                Some("config.toml") => &mut modern,
                _ => continue,
            };
            *slot = inventoried_entry(&entry);
        }
        configured_target_exact(project, &cargo_dir, legacy, modern)
    }
}

/// Classify one `.cargo` directory entry the way the scan inventory
/// does: a plain regular file with its logical size, anything else
/// (including a reparse/offline entry the scan would skip) as
/// [`ConfigEntry::Other`].
#[cfg(windows)]
#[cfg_attr(not(windows), allow(dead_code))]
fn inventoried_entry(entry: &std::fs::DirEntry) -> ConfigEntry {
    use std::os::windows::fs::MetadataExt;
    match entry.metadata() {
        Ok(meta) if meta.is_file() && meta.file_attributes() & WIN_SKIP_MASK == 0 => {
            ConfigEntry::File(meta.len())
        }
        _ => ConfigEntry::Other,
    }
}

/// Validate a cache tag for Cargo promotion only (upstream
/// `win_cache_tag`): the exact `CACHEDIR.TAG` in `folder`, read
/// through the handle walk, must start with the fixed 43-byte
/// header. Windows-only; elsewhere `false`, so no promotion happens.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn win_cache_tag_exact(folder: &Path) -> bool {
    #[cfg(not(windows))]
    {
        let _ = folder;
        false
    }
    #[cfg(windows)]
    {
        match win_read_local(folder, "CACHEDIR.TAG", None, false) {
            Some(bytes) => bytes == super::scan::CACHE_TAG_HEADER,
            None => false,
        }
    }
}

/// `FileCaseSensitiveInfo` flags for the directory at `path`
/// (upstream `win_case_flags`): `Some(0)` proves the directory is
/// case-insensitive, `Some(nonzero)` proves it case-sensitive, and
/// `None` is a failed query, which keeps exact-name behavior.
/// Windows-only; elsewhere always `None`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn win_case_flags(path: &Path) -> Option<u32> {
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
    #[cfg(windows)]
    {
        // READ_ATTRIBUTES, share all, OPEN_EXISTING,
        // BACKUP_SEMANTICS | OPEN_REPARSE_POINT (upstream).
        let handle = win_open(path, 0x80)?;
        let mut info = [0u8; 4];
        let ok = win_info(&handle, FILE_CASE_SENSITIVE_INFO, &mut info);
        ok.then(|| u32::from_ne_bytes(info))
    }
}

/// Upstream `win_skip` mask: reparse point, offline, recall-on-open,
/// recall-on-data-access. Kept in step with `scan::win_skip`.
#[cfg(windows)]
const WIN_SKIP_MASK: u32 = 0x0044_1400;

/// `GetFileInformationByHandleEx` class for `FileAttributeTagInfo`
/// (`{ FileAttributes, ReparseTag }`), upstream `win_present`.
#[cfg(windows)]
const FILE_ATTRIBUTE_TAG_INFO: u32 = 9;
/// `GetFileInformationByHandleEx` class for `FileStandardInfo`
/// (allocation size, end of file, link count, delete-pending,
/// directory), for the exact config size.
#[cfg(windows)]
const FILE_STANDARD_INFO: u32 = 1;
/// `GetFileInformationByHandleEx` class for `FileCaseSensitiveInfo`.
#[cfg(windows)]
const FILE_CASE_SENSITIVE_INFO: u32 = 23;

/// Walk `folder` component by component from its drive root, opening
/// each prefix and proving it a plain local directory (upstream
/// `win_read_local` + `win_present`: no reparse/offline/recall
/// attributes, no device attribute, directory-ness as expected),
/// optionally prove `absent` does not exist in it, then read the
/// exact `name` file without following links. With `exact`, the
/// whole file is read and its size must be 1..=16384, unchanged
/// while reading; otherwise at most the first 43 bytes are read and
/// exactly 43 must be there. Any doubt is `None`.
///
/// Deviation from upstream, stated plainly: upstream walks by
/// directory handle (`openat`), so a component swapped mid-walk is
/// still the opened one; std FFI has no relative open, so each
/// prefix is opened by its absolute path. Every component is still
/// attribute-checked on its own handle before the next is opened,
/// and the file itself is checked and read on one handle.
#[cfg(windows)]
fn win_read_local(folder: &Path, name: &str, absent: Option<&str>, exact: bool) -> Option<Vec<u8>> {
    use std::path::Component;

    // Upstream requires a local drive path (`X:/...`); UNC, verbatim
    // and relative folders never promote.
    let mut components = folder.components();
    let drive = match components.next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            std::path::Prefix::Disk(drive) => drive,
            _ => return None,
        },
        _ => return None,
    };
    if !matches!(components.next()?, Component::RootDir) {
        return None;
    }
    let mut prefix = PathBuf::from(format!("{}:\\", drive as char));
    if !win_present_path(&prefix, true) {
        return None;
    }
    for component in components {
        let Component::Normal(part) = component else {
            return None;
        };
        let part = part.to_str()?;
        if part.is_empty() || part == "." || part == ".." || part.contains(':') {
            return None;
        }
        prefix.push(part);
        if !win_present_path(&prefix, true) {
            return None;
        }
    }
    if prefix != folder {
        return None;
    }
    if let Some(absent) = absent {
        // Absence proof: only a plain not-found counts; an existing
        // entry of any kind, or an error we cannot read, refuses.
        match std::fs::symlink_metadata(folder.join(absent)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    // GENERIC_READ, share all, OPEN_EXISTING,
    // BACKUP_SEMANTICS | OPEN_REPARSE_POINT: a reparse config is
    // opened as itself and then refused by `win_present`, never
    // followed to its target.
    let handle = win_open(&folder.join(name), 0x8000_0000)?;
    if !win_present(&handle, false) {
        return None;
    }
    let want: usize = if exact {
        let mut info = [0u8; 24];
        if !win_info(&handle, FILE_STANDARD_INFO, &mut info) {
            return None;
        }
        let size = i64::from_ne_bytes(info[8..16].try_into().ok()?);
        if !(1..=MAX_CONFIG_BYTES as i64).contains(&size) {
            return None;
        }
        size as usize
    } else {
        43
    };
    let mut bytes = Vec::with_capacity(want);
    let mut chunk = [0u8; 4096];
    while bytes.len() < want {
        let take = (want - bytes.len()).min(chunk.len());
        let got = win_read(&handle, &mut chunk[..take])?;
        if got == 0 {
            return None; // shrank while reading
        }
        bytes.extend_from_slice(&chunk[..got]);
    }
    if exact {
        // Grew while reading: upstream reads one byte past the size
        // and refuses when it is there.
        let mut extra = [0u8; 1];
        if win_read(&handle, &mut extra)? != 0 {
            return None;
        }
    }
    Some(bytes)
}

/// Open `path` with the given access, sharing everything, existing
/// only, reparse points opened as themselves (upstream
/// `Folder.open_dir` arguments). `None` on any failure.
#[cfg(windows)]
fn win_open(path: &Path, access: u32) -> Option<WinHandle> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is NUL-terminated and lives for the call; the
    // remaining arguments are the documented constants (share all,
    // no security descriptor, OPEN_EXISTING, BACKUP_SEMANTICS |
    // OPEN_REPARSE_POINT, no template).
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            7,
            std::ptr::null_mut(),
            3,
            0x0220_0000,
            0,
        )
    };
    if handle == -1 {
        None
    } else {
        Some(WinHandle(handle))
    }
}

/// Upstream `win_present` on an open handle: attribute-tag info must
/// answer, with no skip attributes, no device attribute, and
/// directory-ness matching `directory`.
#[cfg(windows)]
fn win_present(handle: &WinHandle, directory: bool) -> bool {
    let mut info = [0u8; 8];
    if !win_info(handle, FILE_ATTRIBUTE_TAG_INFO, &mut info) {
        return false;
    }
    let flags = u32::from_ne_bytes(info[..4].try_into().unwrap_or([0; 4]));
    flags & WIN_SKIP_MASK == 0 && flags & 0x40 == 0 && (flags & 0x10 != 0) == directory
}

/// [`win_present`] for a path, opening it for attributes only.
#[cfg(windows)]
fn win_present_path(path: &Path, directory: bool) -> bool {
    match win_open(path, 0x80) {
        Some(handle) => win_present(&handle, directory),
        None => false,
    }
}

/// One `GetFileInformationByHandleEx` query into `info`.
#[cfg(windows)]
fn win_info(handle: &WinHandle, class: u32, info: &mut [u8]) -> bool {
    // SAFETY: `handle` is a live Win32 handle owned by the caller and
    // `info` is a writable buffer of the length passed.
    unsafe {
        GetFileInformationByHandleEx(handle.0, class, info.as_mut_ptr(), info.len() as u32) != 0
    }
}

/// One `ReadFile` into `buf`; the byte count, or `None` on error.
#[cfg(windows)]
fn win_read(handle: &WinHandle, buf: &mut [u8]) -> Option<usize> {
    let mut got: u32 = 0;
    // SAFETY: `handle` is live, `buf` is writable for its length, and
    // `got` receives the count; no overlapped structure is used, so
    // the call is synchronous on this handle.
    let ok = unsafe {
        ReadFile(
            handle.0,
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut got,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(got as usize)
}

/// An owned Win32 handle, closed on drop.
#[cfg(windows)]
struct WinHandle(isize);

#[cfg(windows)]
impl Drop for WinHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateFileW and is closed once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        file_name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security_attributes: *mut u8,
        creation_disposition: u32,
        flags_and_attributes: u32,
        template_file: isize,
    ) -> isize;
    fn CloseHandle(handle: isize) -> i32;
    fn GetFileInformationByHandleEx(file: isize, info_class: u32, info: *mut u8, size: u32) -> i32;
    fn ReadFile(
        file: isize,
        buffer: *mut u8,
        bytes_to_read: u32,
        bytes_read: *mut u32,
        overlapped: *mut u8,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::classify::MARK_WIN_CARGO_TARGET;

    fn project() -> PathBuf {
        PathBuf::from("/work/demo")
    }

    #[test]
    fn declared_child_and_parent_targets() {
        // Upstream leech_tests cases, Unix paths.
        assert_eq!(
            declared_target(&project(), b"build.target-dir = 'build out'"),
            Some(PathBuf::from("/work/demo/build out"))
        );
        assert_eq!(
            declared_target(&project(), b"[build]\ntarget-dir = \"..\\\\shared\""),
            Some(PathBuf::from("/work/shared"))
        );
        assert_eq!(
            declared_target(&project(), b"[build]\ntarget-dir = \"../shared\""),
            Some(PathBuf::from("/work/shared"))
        );
        assert_eq!(
            declared_target(&project(), b"[build]\ntarget-dir = \"build-out\" # comment"),
            Some(PathBuf::from("/work/demo/build-out"))
        );
    }

    #[test]
    fn undeclared_or_unsafe_targets_are_none() {
        for doc in [
            &b""[..],
            b"[build]\njobs = 4",
            b"build.target-dir = '$HOME/target'",
            b"build.target-dir = '/abs/target'",
            b"build.target-dir = 'a/b'",
            b"build.target-dir = '../../escape'",
            b"build.target-dir = '..'",
            b"build.target-dir = '.'",
            b"build.target-dir = ''",
            b"build.target-dir = 'C:target'",
            b"build.target-dir = '{target}'",
            b"build.target-dir = 42",
            b"include = 'other.toml'\n[build]\ntarget-dir = 'out'",
            b"[include]\npath = 'other.toml'\n[build]\ntarget-dir = 'out'",
            b"[target.x]\ntarget-dir = 'out'",
            // The declared target must be a Windows project root:
            // system trees and hidden leaves never promote.
            b"build.target-dir = '../AppData'",
            b"build.target-dir = 'AppData'",
            b"build.target-dir = '.hidden-out'",
            b"build.target-dir = 'node_modules'",
            // A duplicate declaration is a TOML error, not last-wins.
            b"[build]\ntarget-dir = 'a'\ntarget-dir = 'b'",
        ] {
            assert_eq!(
                declared_target(&project(), doc),
                None,
                "{}",
                String::from_utf8_lossy(doc)
            );
        }
        // Upstream's own declared-target cases on a Windows project.
        let win = PathBuf::from("G:/work/demo");
        assert_eq!(
            declared_target(&win, b"build.target-dir = 'build out'"),
            Some(win.join("build out"))
        );
        for path in ["../../escape", "D:/external", "sub/cache", "../AppData"] {
            let doc = format!("build.target-dir = '{path}'");
            assert_eq!(declared_target(&win, doc.as_bytes()), None, "{path}");
        }
    }

    #[test]
    fn alias_marks_require_proven_insensitive_directory() {
        // Upstream leech_tests cases verbatim.
        let aliases = MARK_CARGO | MARK_WIN_CARGO_TARGET;
        assert_eq!(win_cargo_alias_marks(aliases, false, Some(0)), aliases);
        assert_eq!(
            win_cargo_alias_marks(MARK_WIN_CARGO_TARGET, true, Some(0)),
            MARK_WIN_CARGO_TARGET
        );
        assert_eq!(
            win_cargo_alias_marks(MARK_WIN_CARGO_TARGET, false, Some(0)),
            0
        );
        // Case-sensitive directory, and a failed query: exact only.
        assert_eq!(win_cargo_alias_marks(aliases, true, Some(1)), 0);
        assert_eq!(win_cargo_alias_marks(aliases, true, None), 0);
        assert_eq!(win_cargo_alias_marks(0, true, Some(0)), 0);
    }

    #[test]
    fn config_choice_legacy_beats_modern_with_absence_proof() {
        use ConfigEntry::{Absent, File, Other};
        // Legacy wins when usable, whatever the modern entry is.
        assert_eq!(config_choice(File(10), File(10)), Some("config"));
        assert_eq!(config_choice(File(1), Absent), Some("config"));
        assert_eq!(config_choice(File(MAX_CONFIG_BYTES), Other), Some("config"));
        // Modern only when legacy is absent and its size is in range.
        assert_eq!(config_choice(Absent, File(10)), Some("config.toml"));
        assert_eq!(
            config_choice(Absent, File(MAX_CONFIG_BYTES)),
            Some("config.toml")
        );
        // Size outside 1..=16384 is unusable on either side.
        assert_eq!(config_choice(File(0), Absent), None);
        assert_eq!(config_choice(File(MAX_CONFIG_BYTES + 1), Absent), None);
        assert_eq!(config_choice(Absent, File(0)), None);
        assert_eq!(config_choice(Absent, File(MAX_CONFIG_BYTES + 1)), None);
        // A present-but-unusable legacy entry blocks the modern file:
        // the absence proof for `config` would fail upstream.
        assert_eq!(config_choice(File(0), File(10)), None);
        assert_eq!(config_choice(File(MAX_CONFIG_BYTES + 1), File(10)), None);
        assert_eq!(config_choice(Other, File(10)), None);
        assert_eq!(config_choice(Absent, Other), None);
        assert_eq!(config_choice(Absent, Absent), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_never_renames_a_configured_target() {
        // Upstream is Windows-only here; the pure declared-target
        // rules above still run, but nothing is ever promoted.
        assert_eq!(configured_target(&project()), None);
        assert_eq!(
            configured_target_exact(
                &project(),
                &project().join(".cargo"),
                ConfigEntry::File(10),
                ConfigEntry::Absent,
            ),
            None
        );
        assert!(!win_cache_tag_exact(&project()));
        assert_eq!(win_case_flags(&project()), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_exact_config_and_cache_tag() {
        // Fixtures under the working directory: %TEMP% sits under
        // AppData, which `windows_project_root` rightly refuses.
        let base = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("target");
        let root = base.join(format!("leech-rs-cargo-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proj = root.join("proj");
        let cargo_dir = proj.join(".cargo");
        std::fs::create_dir_all(&cargo_dir).unwrap();
        std::fs::write(proj.join("Cargo.toml"), "[package]\n").unwrap();

        // Modern only: read, with the legacy absence proof.
        std::fs::write(
            cargo_dir.join("config.toml"),
            "[build]\ntarget-dir = \"modern-out\"\n",
        )
        .unwrap();
        assert_eq!(
            configured_target(&proj),
            Some(proj.join("modern-out")),
            "case flags {:?}",
            win_case_flags(&cargo_dir)
        );
        // Legacy beats modern when both are present and usable.
        std::fs::write(
            cargo_dir.join("config"),
            "[build]\ntarget-dir = \"legacy-out\"\n",
        )
        .unwrap();
        assert_eq!(configured_target(&proj), Some(proj.join("legacy-out")));
        // An oversize legacy file blocks the modern one entirely.
        std::fs::write(cargo_dir.join("config"), vec![b'#'; 16_385]).unwrap();
        assert_eq!(configured_target(&proj), None);
        // A directory named `config` blocks it too.
        std::fs::remove_file(cargo_dir.join("config")).unwrap();
        std::fs::create_dir(cargo_dir.join("config")).unwrap();
        assert_eq!(configured_target(&proj), None);
        std::fs::remove_dir(cargo_dir.join("config")).unwrap();
        assert_eq!(configured_target(&proj), Some(proj.join("modern-out")));

        // Cache tag exact validation: header, then a corrupted byte,
        // then a short tag.
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("CACHEDIR.TAG"),
            super::super::scan::CACHE_TAG_HEADER,
        )
        .unwrap();
        assert!(win_cache_tag_exact(&cache));
        std::fs::write(cache.join("CACHEDIR.TAG"), b"Signature: deadbeef").unwrap();
        assert!(!win_cache_tag_exact(&cache));
        std::fs::write(cache.join("CACHEDIR.TAG"), b"Sig").unwrap();
        assert!(!win_cache_tag_exact(&cache));

        let _ = std::fs::remove_dir_all(&root);
    }
}
