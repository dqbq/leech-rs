//! Mounted volumes, ported from upstream `desktop.blood`
//! (`parse_mounts` / `mount_path` / `mount_visible` / `linux_location` /
//! `mount_id`) and `main.blood` (`space_of`).
//!
//! On Linux the list comes from `/proc/self/mountinfo`: the mount points
//! visible to this process, not the host's fstab or all attached devices.
//! macOS has no mountinfo, so it reports the root volume plus the entries
//! under `/Volumes`. Windows reports its drive roots from the
//! `GetLogicalDrives` bitmask. Other platforms report nothing.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::engine::format::size_text;

/// One mounted volume. `id` is the kernel mount id from mountinfo on
/// Linux (used upstream to detect a volume unplugged mid-navigation);
/// it is 0 where the platform has no such id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    pub id: u64,
    pub path: PathBuf,
}

/// Parse `/proc/self/mountinfo` text into the visible volumes.
///
/// Pseudo-filesystems under `/dev`, `/proc`, `/sys` and `/run` are hidden,
/// except `/run/media` where removable media mounts. If a newer mount
/// covers an older one at the same path, only the newest entry is kept.
/// The result is sorted by path.
///
/// Compiled on every platform (and unit-tested there) even though only
/// Linux feeds it real mountinfo, hence the `dead_code` allowance.
#[allow(dead_code)]
pub fn parse_mountinfo(info: &str) -> Vec<Volume> {
    let mut mounts = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    // Reversed: the last mount at a path wins, first-seen in this order.
    for line in info.lines().rev() {
        let fields: Vec<&str> = line.split(' ').collect();
        if fields.len() < 10 {
            continue;
        }
        let Ok(id) = fields[0].parse::<u64>() else {
            continue;
        };
        if id == 0 {
            continue;
        }
        let path = mount_path(fields[4]);
        if !mount_visible(&path) || !seen.insert(path.clone()) {
            continue;
        }
        mounts.push(Volume {
            id,
            path: PathBuf::from(path),
        });
    }
    // Upstream sorts by path string; OsStr order matches it on Unix,
    // unlike PathBuf's component-wise order.
    mounts.sort_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
    mounts
}

/// Decode the octal escapes the kernel uses in mountinfo paths.
/// Backslashes decode last: a literal backslash followed by digits is
/// not another escape (upstream replace order).
fn mount_path(encoded: &str) -> String {
    encoded
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn mount_visible(path: &str) -> bool {
    if !path.starts_with('/') || path.contains('\u{fffd}') {
        return false;
    }
    for system in ["/dev", "/proc", "/sys", "/run"] {
        if path == system || path.starts_with(&format!("{system}/")) {
            return path == "/run/media" || path.starts_with("/run/media/");
        }
    }
    true
}

/// The volumes visible to this process right now.
#[cfg(target_os = "linux")]
pub fn list_volumes() -> Vec<Volume> {
    match std::fs::read("/proc/self/mountinfo") {
        // Lossy like upstream: a path that is not valid UTF-8 gains a
        // U+FFFD and is then hidden by `mount_visible`.
        Ok(raw) => parse_mountinfo(&String::from_utf8_lossy(&raw)),
        Err(_) => Vec::new(),
    }
}

/// Which `/Volumes` entries are volumes worth listing, given a
/// canonicalizer: directories only, hidden entries (`.timemachine`
/// and friends) skipped, and duplicates by canonical target
/// dropped — in particular the boot volume's own symlink
/// (`/Volumes/Macintosh HD` -> `/`), which would otherwise list
/// This Mac twice. First spelling in sorted order wins. Pure
/// apart from the injected canonicalizer, so it is tested on
/// every runner.
#[cfg(any(target_os = "macos", test))]
fn mac_volume_paths(
    mut entries: Vec<PathBuf>,
    canonical: impl Fn(&Path) -> Option<PathBuf>,
) -> Vec<PathBuf> {
    entries.sort();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    seen.insert(PathBuf::from("/"));
    let mut volumes = Vec::new();
    for path in entries {
        let hidden = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'));
        if hidden || !path.is_dir() {
            continue;
        }
        // Unresolvable entries dedupe on their own spelling.
        let key = canonical(&path).unwrap_or_else(|| path.clone());
        if seen.insert(key) {
            volumes.push(path);
        }
    }
    volumes
}

/// The volumes visible to this process right now: the root volume plus
/// every non-hidden directory under `/Volumes` that is not another
/// spelling of a volume already listed, if that folder is readable.
#[cfg(target_os = "macos")]
pub fn list_volumes() -> Vec<Volume> {
    let mut volumes = vec![Volume {
        id: 0,
        path: PathBuf::from("/"),
    }];
    if let Ok(entries) = std::fs::read_dir("/Volumes") {
        let paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        let extra = mac_volume_paths(paths, |path| path.canonicalize().ok());
        volumes.extend(extra.into_iter().map(|path| Volume { id: 0, path }));
    }
    volumes
}

/// Drive roots from a `GetLogicalDrives` bitmask: bit 0 is `A:\`,
/// bit 25 is `Z:\`. Pure, so the mapping is tested everywhere;
/// compiled on other platforms only for its test, hence the cfg.
#[cfg(any(windows, test))]
pub fn drive_roots(mask: u32) -> Vec<PathBuf> {
    (0..26u32)
        .filter(|bit| mask & (1u32 << bit) != 0)
        .map(|bit| PathBuf::from(format!("{}:\\", (b'A' + bit as u8) as char)))
        .collect()
}

/// The volumes visible to this process right now: every drive root
/// `GetLogicalDrives` reports that can actually be read as a folder.
/// The readability filter hides empty card readers and unready
/// removable drives the bitmask still lists; [`validate_mount`]
/// re-checks before a scan replaces the current one. Windows has no
/// mount ids, so `id` is 0.
#[cfg(windows)]
pub fn list_volumes() -> Vec<Volume> {
    // SAFETY: `GetLogicalDrives` takes no arguments and only reads
    // the process's drive table; the returned bitmask is plain data.
    let mask = unsafe { win32::GetLogicalDrives() };
    drive_roots(mask)
        .into_iter()
        .filter(|path| path.is_dir())
        .map(|path| Volume { id: 0, path })
        .collect()
}

/// The volumes visible to this process right now. This platform has no
/// mount list we know how to read, so it reports none.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn list_volumes() -> Vec<Volume> {
    Vec::new()
}

/// The two kernel32 entry points Windows volumes need, declared
/// directly: std-only FFI, no new crate. Both are `system` ABI and
/// link from kernel32, which every Windows Rust binary already links.
#[cfg(windows)]
mod win32 {
    unsafe extern "system" {
        pub fn GetLogicalDrives() -> u32;
        pub fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_available: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }
}

/// Filesystem size and the space available to an unprivileged user
/// (upstream `Space` in `main.blood`). Zero total means unknown: the
/// platform could not or would not say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

impl Space {
    /// Fraction of the filesystem in use, for the volume gauge. `None`
    /// when the size is unknown; clamped to `0.0..=1.0` so a `free`
    /// larger than `total` (reserved-block accounting) reads as empty
    /// rather than negative.
    #[allow(dead_code)]
    pub fn used_fraction(&self) -> Option<f64> {
        if self.total == 0 {
            return None;
        }
        let used = self.total.saturating_sub(self.free);
        Some((used as f64 / self.total as f64).clamp(0.0, 1.0))
    }

    /// Gauge caption like `50.0 GB free of 100.0 GB`, or empty when the
    /// size is unknown.
    pub fn gauge_text(&self) -> String {
        if self.total == 0 {
            return String::new();
        }
        format!("{} free of {}", size_text(self.free), size_text(self.total))
    }
}

/// Reads the filesystem size and the space available to an unprivileged
/// user for the filesystem holding `path` (upstream `space_of`, via
/// `statvfs` here instead of raw `statfs` offsets). `free` is
/// `f_bavail`, not `f_bfree`: blocks reserved for root are not space
/// the user can spend. Any failure reports unknown (zero).
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // statvfs field widths differ per platform
pub fn space_of(path: &Path) -> Space {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return Space::default();
    };
    // SAFETY: `statvfs` is plain integers and spare arrays on every Unix
    // libc defines it for, so the zeroed value is valid to hand over;
    // `c_path` is NUL-terminated and outlives the call, and `stat` is a
    // live, writable buffer for its duration.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return Space::default();
    }
    let fragment = stat.f_frsize as u64;
    Space {
        total: fragment.saturating_mul(stat.f_blocks as u64),
        free: fragment.saturating_mul(stat.f_bavail as u64),
    }
}

/// Reads the filesystem size and the space available to this user
/// for the volume holding `path` (upstream `space_of` on Windows, via
/// `GetDiskFreeSpaceExW`). `free` is the available-to-caller figure,
/// not total free: quota and reserved space are not the user's to
/// spend. Any failure reports unknown (zero).
#[cfg(windows)]
pub fn space_of(path: &Path) -> Space {
    use std::os::windows::ffi::OsStrExt;

    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    // An interior NUL would silently truncate the path the API sees.
    if wide.contains(&0) {
        return Space::default();
    }
    let mut wide = wide;
    wide.push(0);
    let (mut available, mut total, mut total_free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated and outlives the call; the
    // three out-pointers are live, writable `u64`s for its duration,
    // exactly the `ULARGE_INTEGER` outputs the API writes.
    let ok = unsafe {
        win32::GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut total_free)
    };
    if ok == 0 {
        return Space::default();
    }
    Space {
        total,
        free: available,
    }
}

/// Reads the filesystem size and free space for `path`. This platform
/// has neither `statvfs` nor `GetDiskFreeSpaceExW` we know how to
/// call, so it reports unknown (zero).
#[cfg(not(any(unix, windows)))]
pub fn space_of(_path: &Path) -> Space {
    Space::default()
}

/// The kernel mount id from `/proc/self/fdinfo/<fd>` text (upstream
/// `mount_id`), or 0 when the text has no usable `mnt_id:` line.
///
/// Only Linux mount validation calls this; it stays compiled and tested
/// on other platforms, hence the `dead_code` allowance.
#[allow(dead_code)]
pub fn parse_mount_id(fdinfo: &str) -> u64 {
    for line in fdinfo.lines() {
        if let Some(rest) = line.strip_prefix("mnt_id:") {
            return rest.trim().parse().unwrap_or(0);
        }
    }
    0
}

/// Validate a volume before replacing the scan with it (upstream
/// `linux_location`): open the folder, take the kernel's resolved path
/// for the open directory, and, when the volume carries a mount id,
/// check the open directory still sits on that mount. An unplugged
/// volume can leave a perfectly valid but unrelated directory behind.
/// Returns the resolved path, which may differ from `volume.path` when
/// that was a symlink.
#[cfg(target_os = "linux")]
pub fn validate_mount(volume: &Volume) -> Result<PathBuf, String> {
    use std::os::unix::io::AsRawFd;

    let Ok(dir) = std::fs::File::open(&volume.path) else {
        return Err("The selected folder is not available or cannot be read.".to_string());
    };
    let fd = dir.as_raw_fd();
    let Ok(resolved) = std::fs::read_link(format!("/proc/self/fd/{fd}")) else {
        return Err("Could not resolve the selected folder.".to_string());
    };
    if !resolved.is_absolute()
        || resolved.to_string_lossy().ends_with(" (deleted)")
        || !resolved.is_dir()
    {
        return Err("Could not resolve the selected folder.".to_string());
    }
    if volume.id != 0 {
        let Ok(fdinfo) = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")) else {
            return Err("Could not verify the mounted volume.".to_string());
        };
        if parse_mount_id(&fdinfo) != volume.id {
            return Err("That volume is no longer mounted. Open Volumes to refresh.".to_string());
        }
    }
    Ok(resolved)
}

/// Windows file attributes that disqualify a volume root:
/// `FILE_ATTRIBUTE_REPARSE_POINT` (junction/symlink — scanning it
/// would scan wherever it points), `FILE_ATTRIBUTE_DEVICE`, and
/// `FILE_ATTRIBUTE_OFFLINE` (a placeholder whose contents are not
/// really there).
#[cfg(any(windows, test))]
const WINDOWS_VOLUME_REJECT_ATTRS: u32 = 0x400 | 0x40 | 0x1000;

/// Whether `path` with these file attributes may be a Windows
/// volume root: exactly a drive root (`<drive>:\`, nothing
/// below it) with none of [`WINDOWS_VOLUME_REJECT_ATTRS`] set.
/// Pure, so the mask is tested on every runner.
#[cfg(any(windows, test))]
fn windows_volume_path_ok(path: &Path, attributes: u32) -> bool {
    if attributes & WINDOWS_VOLUME_REJECT_ATTRS != 0 {
        return false;
    }
    let text = path.to_string_lossy();
    let bytes = text.as_bytes();
    bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// Validate a volume before replacing the scan with it (upstream
/// `windows_readable` / `windows_location`): the drive root must
/// still be a directory this process can list — a disconnected or
/// unready drive fails here instead of scanning as empty. Windows
/// has no mount ids, so the id is read and set aside; the path is
/// returned as given.
#[cfg(windows)]
pub fn validate_mount(volume: &Volume) -> Result<PathBuf, String> {
    use std::os::windows::fs::MetadataExt;

    let _ = volume.id;
    // A reparse point (junction/symlink) is not a volume root
    // upstream would scan; `windows_readable` refuses it too.
    // The symlink check is belt and braces beside the attribute
    // mask: either signal refusing is enough.
    let acceptable = std::fs::symlink_metadata(&volume.path).is_ok_and(|meta| {
        !meta.file_type().is_symlink()
            && windows_volume_path_ok(&volume.path, meta.file_attributes())
    });
    if acceptable && volume.path.is_dir() && std::fs::read_dir(&volume.path).is_ok() {
        Ok(volume.path.clone())
    } else {
        Err("The selected folder is not available or cannot be read.".to_string())
    }
}

/// Validate a volume before replacing the scan with it. This platform
/// has no mount ids to check against (the id is read and set aside), so
/// the folder merely has to still be a readable directory; the path is
/// returned as given.
#[cfg(not(any(target_os = "linux", windows)))]
pub fn validate_mount(volume: &Volume) -> Result<PathBuf, String> {
    let _ = volume.id;
    if volume.path.is_dir() && std::fs::read_dir(&volume.path).is_ok() {
        Ok(volume.path.clone())
    } else {
        Err("The selected folder is not available or cannot be read.".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: u64, mount_point: &str) -> String {
        format!("{id} 1 8:0 / {mount_point} rw - ext4 /dev/sda rw")
    }

    #[test]
    fn keeps_real_targets_and_decodes_kernel_path_escapes() {
        // The upstream desktop_tests fixture, verbatim.
        let mut info = String::from("1 0 8:0 / / rw - ext4 /dev/sda rw\n");
        info.push_str("2 1 0:1 / /proc rw - proc proc rw\n");
        info.push_str("3 1 0:2 / /run/user/1000 rw - tmpfs tmpfs rw\n");
        info.push_str(r"4 1 8:2 / /run/media/me/My\040Disk rw - ext4 /dev/sdb rw");
        info.push('\n');
        info.push_str(r"5 1 8:3 / /mnt/a\011b\012c\134040 rw - ext4 /dev/sdc rw");
        info.push_str("\n6 1 8:4 / /nix rw - btrfs /dev/sda rw\n");
        info.push_str("7 1 8:5 / /nix rw - btrfs /dev/sdd rw\n");

        let mounted = parse_mountinfo(&info);
        assert_eq!(mounted.len(), 4);
        assert_eq!(mounted[0].path, Path::new("/"));
        assert_eq!(mounted[0].id, 1);
        // \011 tab, \012 newline, \134 backslash decoded last, so the
        // trailing 040 stays literal instead of becoming a space.
        assert_eq!(mounted[1].path, Path::new("/mnt/a\tb\nc\\040"));
        // Dedupe by path: the later /nix mount (id 7) covers id 6.
        assert_eq!(mounted[2].path, Path::new("/nix"));
        assert_eq!(mounted[2].id, 7);
        assert_eq!(mounted[3].path, Path::new("/run/media/me/My Disk"));
    }

    #[test]
    fn hides_pseudo_filesystems_but_shows_run_media() {
        let mut info = String::new();
        for (id, mount_point) in [
            (1, "/dev"),
            (2, "/dev/pts"),
            (3, "/proc"),
            (4, "/proc/self"),
            (5, "/sys"),
            (6, "/sys/kernel"),
            (7, "/run"),
            (8, "/run/user/1000"),
            (9, "/run/media"),
            (10, "/run/media/me/USB"),
            // Merely sharing a prefix is not being under the system dir.
            (11, "/runmedia"),
            (12, "/development"),
        ] {
            info.push_str(&line(id, mount_point));
            info.push('\n');
        }

        let mounted = parse_mountinfo(&info);
        assert_eq!(mounted.len(), 4);
        assert_eq!(mounted[0].path, Path::new("/development"));
        assert_eq!(mounted[1].path, Path::new("/run/media"));
        assert_eq!(mounted[2].path, Path::new("/run/media/me/USB"));
        assert_eq!(mounted[3].path, Path::new("/runmedia"));
    }

    #[test]
    fn skips_malformed_lines() {
        let mut info = String::new();
        info.push_str("not a mountinfo line\n");
        info.push_str("1 0 8:0 / /too-few rw\n");
        info.push_str(&line(0, "/zero-id"));
        info.push('\n');
        info.push_str("x 1 8:0 / /bad-id rw - ext4 /dev/sda rw\n");
        info.push_str(&line(2, "relative/path"));
        info.push('\n');
        info.push_str(&line(3, "/bad\u{fffd}path"));
        info.push('\n');
        info.push_str(&line(4, "/good"));
        info.push('\n');

        let mounted = parse_mountinfo(&info);
        assert_eq!(mounted.len(), 1);
        assert_eq!(mounted[0].path, Path::new("/good"));
        assert_eq!(mounted[0].id, 4);
    }

    #[test]
    fn sorts_by_path() {
        let mut info = String::new();
        for (id, mount_point) in [(1, "/mnt/zeta"), (2, "/"), (3, "/home"), (4, "/mnt/alpha")] {
            info.push_str(&line(id, mount_point));
            info.push('\n');
        }

        let mounted = parse_mountinfo(&info);
        assert_eq!(mounted.len(), 4);
        assert_eq!(mounted[0].path, Path::new("/"));
        assert_eq!(mounted[1].path, Path::new("/home"));
        assert_eq!(mounted[2].path, Path::new("/mnt/alpha"));
        assert_eq!(mounted[3].path, Path::new("/mnt/zeta"));
    }

    #[test]
    fn parse_mount_id_reads_fdinfo() {
        // The upstream desktop_tests fixture, verbatim.
        assert_eq!(parse_mount_id("pos:\t0\nmnt_id:\t16\nino:\t97\n"), 16);
        assert_eq!(parse_mount_id("pos:\t0\nino:\t97\n"), 0);
        assert_eq!(parse_mount_id(""), 0);
        assert_eq!(parse_mount_id("mnt_id:\tnot-a-number\n"), 0);
        // A merely similar key is not the mount id.
        assert_eq!(parse_mount_id("mnt_idx:\t16\n"), 0);
    }

    #[test]
    fn space_gauge_and_fraction() {
        let unknown = Space::default();
        assert_eq!(unknown.used_fraction(), None);
        assert_eq!(unknown.gauge_text(), "");

        let half = Space {
            total: 100_000_000_000,
            free: 50_000_000_000,
        };
        assert_eq!(half.used_fraction(), Some(0.5));
        assert_eq!(half.gauge_text(), "50.0 GB free of 100.0 GB");

        let full = Space {
            total: 100,
            free: 0,
        };
        assert_eq!(full.used_fraction(), Some(1.0));

        // More free than total clamps to empty, never negative.
        let over = Space {
            total: 100,
            free: 250,
        };
        assert_eq!(over.used_fraction(), Some(0.0));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let name = format!("leech-rs-volumes-{}-{tag}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn space_of_temp_dir() {
        let dir = temp_dir("space");
        let space = space_of(&dir);
        assert!(space.total > 0, "total {}", space.total);
        assert!(
            space.free <= space.total,
            "free {} of {}",
            space.free,
            space.total
        );
        // A path that does not exist reports unknown, not a guess.
        assert_eq!(space_of(&dir.join("missing")), Space::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drive_roots_from_bitmask() {
        assert_eq!(drive_roots(0), Vec::<PathBuf>::new());
        // A: and C: and Z:.
        let mask = (1u32 << 0) | (1u32 << 2) | (1u32 << 25);
        let roots = drive_roots(mask);
        assert_eq!(roots.len(), 3);
        assert_eq!(roots[0], PathBuf::from("A:\\"));
        assert_eq!(roots[1], PathBuf::from("C:\\"));
        assert_eq!(roots[2], PathBuf::from("Z:\\"));
        assert_eq!(drive_roots(u32::MAX).len(), 26);
    }

    #[cfg(windows)]
    #[test]
    fn space_of_temp_dir_windows() {
        let dir = temp_dir("space-win");
        let space = space_of(&dir);
        assert!(space.total > 0, "total {}", space.total);
        assert!(
            space.free <= space.total,
            "free {} of {}",
            space.free,
            space.total
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mac_volumes_skip_hidden_and_dedupe_symlink_to_root() {
        let dir = temp_dir("mac-volumes");
        for name in ["Data", "USB", ".hidden"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        std::fs::write(dir.join("a-file"), b"x").unwrap();
        let entries = vec![
            dir.join("Macintosh HD"),
            dir.join(".hidden"),
            dir.join("USB"),
            dir.join("Data"),
            dir.join("a-file"),
            dir.join("DataAlias"),
        ];
        // "Macintosh HD" canonicalizes to the root already
        // listed; "DataAlias" to Data.
        let canonical = |path: &Path| match path.file_name().and_then(|n| n.to_str()) {
            Some("Macintosh HD") => Some(PathBuf::from("/")),
            Some("DataAlias") => Some(dir.join("Data")),
            _ => Some(path.to_path_buf()),
        };
        // DataAlias must exist as a directory to be considered.
        std::fs::create_dir_all(dir.join("DataAlias")).unwrap();
        std::fs::create_dir_all(dir.join("Macintosh HD")).unwrap();
        let volumes = mac_volume_paths(entries, canonical);
        assert_eq!(volumes, vec![dir.join("Data"), dir.join("USB")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_volume_mask_rejects_reparse_device_offline_and_subdirs() {
        assert!(windows_volume_path_ok(Path::new(r"C:\"), 0x10));
        assert!(windows_volume_path_ok(Path::new("D:/"), 0));
        // Reparse point, device, offline: each alone refuses.
        assert!(!windows_volume_path_ok(Path::new(r"C:\"), 0x400));
        assert!(!windows_volume_path_ok(Path::new(r"C:\"), 0x40));
        assert!(!windows_volume_path_ok(Path::new(r"C:\"), 0x1000));
        // Only an exact drive root is a volume.
        assert!(!windows_volume_path_ok(Path::new(r"C:\Users"), 0));
        assert!(!windows_volume_path_ok(Path::new(r"C:"), 0));
        assert!(!windows_volume_path_ok(Path::new(r"\\server\share"), 0));
        assert!(!windows_volume_path_ok(Path::new("/"), 0));
    }

    #[test]
    fn validate_mount_accepts_a_real_folder() {
        // Windows volumes are exact drive roots only (audit F12).
        #[cfg(windows)]
        let dir = PathBuf::from(r"C:\");
        #[cfg(not(windows))]
        let dir = temp_dir("validate");
        let volume = Volume {
            id: 0,
            path: dir.clone(),
        };
        let resolved = validate_mount(&volume).unwrap();
        assert!(resolved.is_dir());
        assert_eq!(
            resolved.canonicalize().unwrap(),
            dir.canonicalize().unwrap()
        );
        #[cfg(not(windows))]
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn validate_mount_rejects_a_foreign_mount_id() {
        let dir = temp_dir("foreign");
        // Upstream's bogus id: no live mount carries it.
        let volume = Volume {
            id: 0xFFFF_FFFF,
            path: dir.clone(),
        };
        assert_eq!(
            validate_mount(&volume).unwrap_err(),
            "That volume is no longer mounted. Open Volumes to refresh."
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_mount_rejects_missing_and_file_paths() {
        let dir = temp_dir("missing");
        let missing = Volume {
            id: 0,
            path: dir.join("no-such-folder"),
        };
        assert_eq!(
            validate_mount(&missing).unwrap_err(),
            "The selected folder is not available or cannot be read."
        );

        let file = dir.join("a-file");
        std::fs::write(&file, b"x").unwrap();
        let not_a_folder = Volume { id: 0, path: file };
        assert!(validate_mount(&not_a_folder).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
