//! Mounted volumes, ported from upstream `desktop.blood`
//! (`parse_mounts` / `mount_path` / `mount_visible`).
//!
//! On Linux the list comes from `/proc/self/mountinfo`: the mount points
//! visible to this process, not the host's fstab or all attached devices.
//! macOS has no mountinfo, so it reports the root volume plus the entries
//! under `/Volumes`. Other platforms report nothing.

use std::collections::HashSet;
use std::path::PathBuf;

/// One mounted volume. `id` is the kernel mount id from mountinfo on
/// Linux (used upstream to detect a volume unplugged mid-navigation);
/// it is 0 where the platform has no such id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    // Read by wave-3 mount validation; parsed and tested now.
    #[allow(dead_code)]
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

/// The volumes visible to this process right now: the root volume plus
/// every directory under `/Volumes`, if that folder is readable.
#[cfg(target_os = "macos")]
pub fn list_volumes() -> Vec<Volume> {
    let mut volumes = vec![Volume {
        id: 0,
        path: PathBuf::from("/"),
    }];
    if let Ok(entries) = std::fs::read_dir("/Volumes") {
        let mut extra: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        extra.sort();
        volumes.extend(extra.into_iter().map(|path| Volume { id: 0, path }));
    }
    volumes
}

/// The volumes visible to this process right now. This platform has no
/// mount list we know how to read, so it reports none.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn list_volumes() -> Vec<Volume> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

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
}
