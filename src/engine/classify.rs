//! Bloat classification, ported from upstream `bloat.blood`.
//!
//! A folder is bloat when a tool can build or download it again. The rules
//! look at the folder name, its parent and grandparent names, marker files
//! inside the folder (`own`) and beside it (`beside`), and whether the
//! enclosing folder can hold projects (`project`).

use std::path::{Component, Path, PathBuf};

/// Cleanup category of a folder. Order matches upstream `KINDS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Node,
    Rust,
    Web,
    Python,
    Go,
    Java,
    Flutter,
    Cpp,
    Terraform,
    Packages,
    Xcode,
    Models,
    Caches,
    Trash,
    Tree,
}

pub const KINDS: [Kind; 15] = [
    Kind::Node,
    Kind::Rust,
    Kind::Web,
    Kind::Python,
    Kind::Go,
    Kind::Java,
    Kind::Flutter,
    Kind::Cpp,
    Kind::Terraform,
    Kind::Packages,
    Kind::Xcode,
    Kind::Models,
    Kind::Caches,
    Kind::Trash,
    Kind::Tree,
];

impl Kind {
    pub fn index(self) -> usize {
        KINDS.iter().position(|k| *k == self).unwrap_or(0)
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Node => "node_modules",
            Kind::Rust => "Rust builds",
            Kind::Web => "Web builds",
            Kind::Python => "Python envs",
            Kind::Go => "Go caches",
            Kind::Java => "Java builds",
            Kind::Flutter => "Flutter builds",
            Kind::Cpp => "CMake builds",
            Kind::Terraform => "Terraform",
            Kind::Packages => "Package downloads",
            Kind::Xcode => "Xcode",
            Kind::Models => "AI models",
            Kind::Caches => "App caches",
            Kind::Trash => "Trash",
            Kind::Tree => "Git worktrees",
        }
    }

    /// What brings the folder back, as the end of a sentence.
    pub fn remedy(self) -> &'static str {
        match self {
            Kind::Node => "Comes back with npm install",
            Kind::Rust => "Comes back with cargo build",
            Kind::Web => "Comes back with the next build",
            Kind::Python => "Comes back with a new venv",
            Kind::Go => "Comes back with go build",
            Kind::Java => "Comes back with the next build",
            Kind::Flutter => "Comes back with flutter build",
            Kind::Cpp => "Comes back with cmake",
            Kind::Terraform => "Comes back with terraform init",
            Kind::Packages => "Comes back with the next install",
            Kind::Xcode => "Comes back with the next build",
            Kind::Models => "Comes back with a new download",
            Kind::Caches => "The app makes it again",
            Kind::Trash => "Empty the Trash to free the space",
            Kind::Tree => "Check local changes and the pull request",
        }
    }

    /// Whether the project around the folder says when it was last used.
    pub fn in_project(self) -> bool {
        matches!(
            self,
            Kind::Node
                | Kind::Rust
                | Kind::Web
                | Kind::Python
                | Kind::Java
                | Kind::Flutter
                | Kind::Cpp
                | Kind::Terraform
        )
    }

    /// Whether Leech can move the folder to the Trash.
    pub fn drains(self) -> bool {
        !matches!(self, Kind::Trash | Kind::Tree)
    }
}

// Files and folders that say what the folder around them is.
pub const MARK_GIT: u16 = 1;
pub const MARK_CARGO: u16 = 2;
pub const MARK_PACKAGE: u16 = 4;
pub const MARK_VENV: u16 = 8;
pub const MARK_CACHE_TAG: u16 = 16;
pub const MARK_PUBSPEC: u16 = 32;
pub const MARK_GRADLE: u16 = 64;
pub const MARK_MAVEN: u16 = 128;
pub const MARK_PODFILE: u16 = 256;
pub const MARK_CMAKE_CACHE: u16 = 512;
// Bare repositories have no .git child. Require the three markers together.
pub const MARK_GIT_HEAD: u16 = 2048;
pub const MARK_GIT_REFS: u16 = 4096;
pub const MARK_GIT_OBJECTS: u16 = 8192;
pub const MARK_BARE: u16 = MARK_GIT_HEAD | MARK_GIT_REFS | MARK_GIT_OBJECTS;
pub const MARK_CARGO_NON_FILE: u16 = 16384;
/// Upstream `WIN_CARGO_TARGET`: a `TARGET`-style alias beside a Cargo
/// file in a directory proven case-insensitive (Windows only; the
/// promotion rule lives in [`super::cargo::win_cargo_alias_marks`]).
pub const MARK_WIN_CARGO_TARGET: u16 = 0x8000;

/// Marker bit for a child entry name, or 0. `regular` is true for files.
pub fn mark_of(name: &str, regular: bool) -> u16 {
    // .git matching is ASCII case-insensitive upstream.
    if name.eq_ignore_ascii_case(".git") {
        return MARK_GIT;
    }
    match name {
        "HEAD" => MARK_GIT_HEAD,
        "refs" => MARK_GIT_REFS,
        "objects" => MARK_GIT_OBJECTS,
        "pom.xml" => MARK_MAVEN,
        "Podfile" => MARK_PODFILE,
        "Cargo.toml" => {
            if regular {
                MARK_CARGO
            } else {
                MARK_CARGO_NON_FILE
            }
        }
        "pyvenv.cfg" => MARK_VENV,
        "package.json" => MARK_PACKAGE,
        "pubspec.yaml" => MARK_PUBSPEC,
        "CACHEDIR.TAG" => MARK_CACHE_TAG,
        "build.gradle" | "build.gradle.kts" => MARK_GRADLE,
        "CMakeCache.txt" => MARK_CMAKE_CACHE,
        _ => 0,
    }
}

/// The bloat rule for the folder `name` in `parent` in `grand`.
/// Ported rule-for-rule from upstream `classify` in `bloat.blood`,
/// including the Windows case-insensitive target alias: a folder
/// named like `target` in any ASCII case is a Rust build only when
/// the beside marks carry [`MARK_WIN_CARGO_TARGET`], which the scan
/// promotes solely in a directory proven case-insensitive.
pub fn classify(
    name: &str,
    parent: &str,
    grand: &str,
    own: u16,
    beside: u16,
    project: bool,
) -> Option<Kind> {
    if (name == "packages" && parent == ".nuget") || (name == "_cacache" && parent == "npm-cache") {
        return Some(Kind::Packages);
    }
    if name == "go-build" && parent == "Local" && grand == "AppData" {
        return Some(Kind::Go);
    }
    if project {
        if name == "node_modules" && beside & MARK_PACKAGE != 0 {
            return Some(Kind::Node);
        }
        if name == "target" && (beside & MARK_CARGO != 0 || own & MARK_CACHE_TAG != 0) {
            return Some(Kind::Rust);
        }
        if beside & MARK_WIN_CARGO_TARGET != 0 && name.eq_ignore_ascii_case("target") {
            return Some(Kind::Rust);
        }
        if (name == "build" && beside & MARK_PUBSPEC != 0) || name == ".dart_tool" {
            return Some(Kind::Flutter);
        }
        if (name == "build" && beside & MARK_GRADLE != 0)
            || (name == "target" && beside & MARK_MAVEN != 0)
            || (name == ".gradle" && beside & (MARK_GIT | MARK_GRADLE) != 0)
        {
            return Some(Kind::Java);
        }
        if name == "Pods" && beside & MARK_PODFILE != 0 {
            return Some(Kind::Xcode);
        }
        if own & MARK_CMAKE_CACHE != 0
            && own & (MARK_GIT | MARK_PACKAGE | MARK_CARGO | MARK_CARGO_NON_FILE) == 0
        {
            return Some(Kind::Cpp);
        }
        if matches!(
            name,
            ".next" | ".nuxt" | ".turbo" | ".svelte-kit" | ".parcel-cache" | ".angular"
        ) {
            return Some(Kind::Web);
        }
        if own & MARK_VENV != 0
            || matches!(
                name,
                "__pycache__" | ".mypy_cache" | ".pytest_cache" | ".ruff_cache" | ".tox"
            )
        {
            return Some(Kind::Python);
        }
        if name == ".terraform" {
            return Some(Kind::Terraform);
        }
    }
    if name == ".Trash" && grand == "Users" {
        return Some(Kind::Trash);
    }
    if name == "mod" && parent == "pkg" && grand == "go" {
        return Some(Kind::Go);
    }
    if (name == "registry" || name == "git") && parent == ".cargo" {
        return Some(Kind::Packages);
    }
    if (name == "caches" && parent == ".gradle") || (name == "repository" && parent == ".m2") {
        return Some(Kind::Java);
    }
    if (name == "_cacache" && parent == ".npm")
        || (name == "store" && parent == "pnpm")
        || name == ".pnpm-store"
        || (name == "cache" && parent == "install" && grand == ".bun")
        || name == ".pub-cache"
    {
        return Some(Kind::Packages);
    }
    if (name == "DerivedData" && parent == "Xcode")
        || (name == "iOS DeviceSupport" && parent == "Xcode")
        || (name == "Caches" && parent == "CoreSimulator")
    {
        return Some(Kind::Xcode);
    }
    if (name == "models" && (parent == ".ollama" || parent == ".lmstudio"))
        || (name == "huggingface" && parent == ".cache")
    {
        return Some(Kind::Models);
    }
    if (parent == "Caches" && grand == "Library") || parent == ".cache" {
        return Some(match name {
            "go-build" => Kind::Go,
            "Homebrew" | "pnpm" | "Yarn" | "pip" | "uv" | "node-gyp" | "ms-playwright" => {
                Kind::Packages
            }
            _ => Kind::Caches,
        });
    }
    if own & MARK_CACHE_TAG != 0
        || matches!(
            name,
            "Code Cache" | "GPUCache" | "Cache_Data" | "CachedData" | "CacheStorage"
        )
    {
        return Some(Kind::Caches);
    }
    None
}

/// Whether projects can live in the folder `name`, given the answer for its
/// parent. A git checkout is always a project. A `node_modules` that is not
/// bloat itself has lost its project. On Windows the name table is
/// upstream `windows_project_folder` (case-insensitive, because the
/// filesystem usually is): the system trees never hold projects.
pub fn holds_projects(name: &str, own: u16, parent: bool) -> bool {
    if own & MARK_GIT != 0 {
        return true;
    }
    if !parent {
        return false;
    }
    #[cfg(windows)]
    {
        windows_project_folder(name)
    }
    #[cfg(not(windows))]
    {
        !name.starts_with('.')
            && name != "Library"
            && name != "System"
            && name != "extensions"
            && name != "node_modules"
            && !name.ends_with(".app")
    }
}

/// Upstream `windows_project_folder`: the same names judge a selected
/// Windows path and its enumerated folders. Hidden folders, app bundles
/// and the Windows system trees do not hold projects. Compiled on every
/// platform because the Cargo declared-target rule judges its target
/// with it even in pure tests off Windows.
pub fn windows_project_folder(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with('.') || lower.ends_with(".app") {
        return false;
    }
    !matches!(
        lower.as_str(),
        "library"
            | "system"
            | "extensions"
            | "node_modules"
            | "appdata"
            | "windows"
            | "program files"
            | "program files (x86)"
            | "programdata"
    )
}

/// Upstream `windows_project_root`: a scan root holds projects only when
/// every named component of its path does, so scanning inside
/// `C:\\Users\\me\\AppData` never treats its contents as projects. The
/// drive prefix and root are not names and do not vote.
pub fn windows_project_root(path: &Path) -> bool {
    path.components().all(|component| match component {
        Component::Normal(name) => windows_project_folder(&name.to_string_lossy()),
        _ => true,
    })
}

/// Upstream `protected_folder` (`bulk.blood`): names manual cleanup
/// never moves, matched ASCII case-insensitively. The scan applies
/// it to a folder under a project parent (`disk.blood` judge).
pub fn protected_folder_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(lower.as_str(), "library" | "system" | "applications")
        || lower.ends_with(".app")
        || lower.ends_with(".photoslibrary")
        || lower.ends_with(".bundle")
        || lower.ends_with(".framework")
}

/// How a Linux package manager owns a folder tree, ported from upstream
/// `CLEANUP_*` in `bloat.blood`. A managed tree is measured as a whole
/// and never offered to the generic folder rules; protected state is not
/// a cleanup suggestion at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cleanup {
    Normal,
    Managed,
    Protected,
}

// Suffixes match whole components and need a component before them, like
// upstream's leading slash: `.cargo/registry` alone does not match,
// `/home/me/.cargo/registry` and `/.cargo/registry` do.
const MANAGED_SUFFIXES: &[&str] = &[
    ".cargo/registry",
    ".cargo/git",
    ".local/share/flatpak",
    ".cache/flatpak",
];
const PROTECTED_SUFFIXES: &[&str] = &[".var/app", ".cargo/bin"];
// Exact paths only: a sibling like `/var/cache/apt-backup` is ordinary.
const MANAGED_EXACT: &[&str] = &[
    "/var/lib/flatpak",
    "/var/cache/flatpak",
    "/var/cache/apt",
    "/var/cache/pacman/pkg",
    "/var/cache/dnf",
    "/var/cache/libdnf5",
    "/var/cache/zypp/packages",
    "/var/cache/PackageKit",
    "/var/cache/xbps",
    "/var/cache/apk",
    "/nix/store",
];
const PROTECTED_EXACT: &[&str] = &[
    "/var/lib/dpkg",
    "/var/lib/apt",
    "/var/lib/pacman",
    "/var/lib/rpm",
    "/var/lib/dnf",
    "/var/lib/libdnf5",
    "/var/lib/zypp",
    "/var/lib/PackageKit",
    "/nix/var/nix",
];

fn ends_with_components(path: &Path, suffix: &str) -> bool {
    path.components().count() > Path::new(suffix).components().count() && path.ends_with(suffix)
}

fn has_suffix(path: &Path, suffixes: &[&str]) -> bool {
    for suffix in suffixes {
        if ends_with_components(path, suffix) {
            return true;
        }
    }
    false
}

/// Match a complete directory path, not a name like `store` in an
/// unrelated project. `extra` holds manager roots configured in the
/// environment (see [`linux_extra_roots`]); an exact match is managed,
/// unless a protected rule already claimed the path, as upstream.
pub fn linux_cleanup(path: &Path, extra: &[PathBuf]) -> Cleanup {
    if has_suffix(path, MANAGED_SUFFIXES) {
        return Cleanup::Managed;
    }
    if has_suffix(path, PROTECTED_SUFFIXES) {
        return Cleanup::Protected;
    }
    if MANAGED_EXACT.iter().any(|root| path == Path::new(root)) {
        return Cleanup::Managed;
    }
    if PROTECTED_EXACT.iter().any(|root| path == Path::new(root)) {
        return Cleanup::Protected;
    }
    if extra.iter().any(|root| path == root.as_path()) {
        return Cleanup::Managed;
    }
    Cleanup::Normal
}

/// A scan may start below a manager root. Walk `path` and its ancestors,
/// first non-normal verdict wins, so the boundary survives even without
/// those ancestors in the scan. Upstream stops above a one-byte path, so
/// `/` itself (and a one-letter relative folder) is never matched.
///
/// Only the Linux scan calls this; it stays compiled and tested on other
/// platforms, hence the `dead_code` allowance.
#[allow(dead_code)]
pub fn linux_cleanup_start(path: &Path, extra: &[PathBuf]) -> Cleanup {
    for ancestor in path.ancestors() {
        if ancestor.as_os_str().len() <= 1 {
            continue;
        }
        let kind = linux_cleanup(ancestor, extra);
        if kind != Cleanup::Normal {
            return kind;
        }
    }
    Cleanup::Normal
}

/// Manager roots named by the environment, before any filesystem access:
/// the raw candidates upstream `linux_extra_roots` in `scan.blood`
/// feeds to `add_linux_root`, in its order. `CARGO_HOME` only needs to
/// be non-empty; the XDG and Flatpak variables must be absolute.
fn linux_extra_candidates(env: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(cargo) = env("CARGO_HOME").filter(|value| !value.is_empty()) {
        candidates.push(Path::new(&cargo).join("registry"));
        candidates.push(Path::new(&cargo).join("git"));
    }
    for name in ["XDG_DATA_HOME", "XDG_CACHE_HOME"] {
        if let Some(dir) = env(name).filter(|value| value.starts_with('/')) {
            candidates.push(Path::new(&dir).join("flatpak"));
        }
    }
    for name in ["FLATPAK_USER_DIR", "FLATPAK_SYSTEM_DIR"] {
        if let Some(dir) = env(name).filter(|value| value.starts_with('/')) {
            candidates.push(PathBuf::from(dir));
        }
    }
    candidates
}

/// Collapse `.` and `..` components lexically, without touching the
/// filesystem (upstream `std.path.normalize`). A `..` at the root stays
/// at the root; leading `..` in a relative path is kept.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push("..");
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

/// Keep a root only if it is absolute, is not `/` itself, and is new
/// (upstream `add_linux_root`'s lexical half).
fn push_linux_root(roots: &mut Vec<PathBuf>, root: PathBuf) {
    if root.is_absolute() && root != Path::new("/") && !roots.contains(&root) {
        roots.push(root);
    }
}

/// The lexical half of upstream `linux_extra_roots`: environment roots
/// normalized, with `/`, relative paths and duplicates dropped. A
/// relative `CARGO_HOME` therefore contributes nothing here; only its
/// canonical form (see [`linux_extra_roots`]) can still match.
///
/// Only the Linux entry point calls this; it stays compiled and tested
/// on other platforms, hence the `dead_code` allowance.
#[allow(dead_code)]
pub fn linux_extra_roots_from(env: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for candidate in linux_extra_candidates(env) {
        push_linux_root(&mut roots, normalize_lexical(&candidate));
    }
    roots
}

/// Manager roots configured in this process's environment, lexical and
/// canonical forms interleaved per root as upstream `add_linux_root`
/// adds them, so a symlinked `CARGO_HOME` protects the real tree too.
/// Non-Linux platforms report none: the rules above describe Linux
/// package managers, and the scan only asks there.
///
/// Only the Linux scan calls this; it stays compiled and tested on other
/// platforms, hence the `dead_code` allowance.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub fn linux_extra_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for candidate in linux_extra_candidates(&|name| std::env::var(name).ok()) {
        push_linux_root(&mut roots, normalize_lexical(&candidate));
        if let Ok(real) = std::fs::canonicalize(&candidate) {
            push_linux_root(&mut roots, real);
        }
    }
    roots
}

/// Manager roots configured in this process's environment. This platform
/// has no Linux package managers to protect, so it reports none; see the
/// Linux version for the real rules.
#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
pub fn linux_extra_roots() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_modules_needs_package_json_beside_it() {
        assert_eq!(
            classify("node_modules", "app", "dev", 0, MARK_PACKAGE, true),
            Some(Kind::Node)
        );
        assert_eq!(classify("node_modules", "app", "dev", 0, 0, true), None);
        // Inside a hidden/system folder it belongs to an installed program.
        assert_eq!(
            classify("node_modules", "app", "dev", 0, MARK_PACKAGE, false),
            None
        );
    }

    #[test]
    fn cargo_target_and_cache_tag() {
        assert_eq!(
            classify("target", "proj", "dev", 0, MARK_CARGO, true),
            Some(Kind::Rust)
        );
        assert_eq!(
            classify("target", "proj", "dev", MARK_CACHE_TAG, 0, true),
            Some(Kind::Rust)
        );
        assert_eq!(classify("target", "proj", "dev", 0, 0, true), None);
        // Maven target is Java, not Rust.
        assert_eq!(
            classify("target", "proj", "dev", 0, MARK_MAVEN, true),
            Some(Kind::Java)
        );
    }

    #[test]
    fn windows_target_alias_needs_the_promoted_mark() {
        // Upstream leech_tests alias cases: the alias mark alone
        // classifies any ASCII case of `target`; an exact Cargo mark
        // beside an alias folder does not, and neither does the alias
        // mark outside a project.
        let aliases = MARK_CARGO | MARK_WIN_CARGO_TARGET;
        assert_eq!(
            classify("TARGET", "app", "", 0, aliases, true),
            Some(Kind::Rust)
        );
        assert_eq!(
            classify("Target", "app", "", 0, MARK_WIN_CARGO_TARGET, true),
            Some(Kind::Rust)
        );
        assert_eq!(classify("TARGET", "app", "", 0, MARK_CARGO, true), None);
        assert_eq!(classify("TARGET", "app", "", 0, aliases, false), None);
        assert_eq!(classify("targets", "app", "", 0, aliases, true), None);
    }

    #[test]
    fn web_python_terraform_names() {
        for name in [
            ".next",
            ".nuxt",
            ".turbo",
            ".svelte-kit",
            ".parcel-cache",
            ".angular",
        ] {
            assert_eq!(
                classify(name, "app", "dev", 0, 0, true),
                Some(Kind::Web),
                "{name}"
            );
        }
        assert_eq!(
            classify("venv", "app", "dev", MARK_VENV, 0, true),
            Some(Kind::Python)
        );
        assert_eq!(
            classify("__pycache__", "app", "dev", 0, 0, true),
            Some(Kind::Python)
        );
        assert_eq!(
            classify(".terraform", "app", "dev", 0, 0, true),
            Some(Kind::Terraform)
        );
    }

    #[test]
    fn caches_and_packages_by_path() {
        assert_eq!(
            classify("registry", ".cargo", "home", 0, 0, false),
            Some(Kind::Packages)
        );
        assert_eq!(
            classify("huggingface", ".cache", "home", 0, 0, false),
            Some(Kind::Models)
        );
        assert_eq!(
            classify("go-build", ".cache", "home", 0, 0, false),
            Some(Kind::Go)
        );
        assert_eq!(
            classify("mozilla", ".cache", "home", 0, 0, false),
            Some(Kind::Caches)
        );
        assert_eq!(
            classify("anything", "proj", "dev", MARK_CACHE_TAG, 0, true),
            Some(Kind::Caches)
        );
    }

    #[test]
    fn cmake_build_dir() {
        assert_eq!(
            classify("build", "proj", "dev", MARK_CMAKE_CACHE, 0, true),
            Some(Kind::Cpp)
        );
        // A checkout with a CMake cache is not a build dir.
        assert_eq!(
            classify("build", "proj", "dev", MARK_CMAKE_CACHE | MARK_GIT, 0, true),
            None
        );
    }

    #[test]
    fn windows_project_folder_table() {
        for name in [
            "AppData",
            "appdata",
            "Windows",
            "Program Files",
            "Program Files (x86)",
            "ProgramData",
            "Library",
            "System",
            "extensions",
            "node_modules",
            ".hidden",
            "Thing.app",
            "THING.APP",
        ] {
            assert!(!windows_project_folder(name), "{name}");
        }
        for name in ["proj", "Users", "Documents", "target", "app"] {
            assert!(windows_project_folder(name), "{name}");
        }
        // Every component votes: a project folder under AppData is not
        // a project root, the drive prefix does not vote.
        assert!(windows_project_root(Path::new("Users/me/proj")));
        assert!(!windows_project_root(Path::new(
            "Users/me/AppData/Local/proj"
        )));
        assert!(!windows_project_root(Path::new("Windows/System32")));
    }

    #[test]
    fn holds_projects_rules() {
        assert!(holds_projects("proj", MARK_GIT, false));
        assert!(holds_projects("proj", 0, true));
        assert!(!holds_projects(".hidden", 0, true));
        assert!(!holds_projects("node_modules", 0, true));
        assert!(!holds_projects("Library", 0, true));
        assert!(!holds_projects("proj", 0, false));
    }

    #[test]
    fn marks() {
        assert_eq!(mark_of("Cargo.toml", true), MARK_CARGO);
        assert_eq!(mark_of("Cargo.toml", false), MARK_CARGO_NON_FILE);
        assert_eq!(mark_of(".git", false), MARK_GIT);
        assert_eq!(mark_of("random.txt", true), 0);
    }

    #[test]
    fn protected_folder_names_match_upstream() {
        for name in [
            "Library",
            "SYSTEM",
            "Applications",
            "Thing.app",
            "Photos.photoslibrary",
            "x.bundle",
            "y.framework",
        ] {
            assert!(protected_folder_name(name), "{name}");
        }
        for name in ["proj", "library2", "app", "my.app2"] {
            assert!(!protected_folder_name(name), "{name}");
        }
    }

    #[test]
    fn linux_cleanup_roots_match_upstream() {
        // The first upstream linux_cleanup_tests case, verbatim.
        for path in [
            "/nix/store",
            "/var/lib/flatpak",
            "/var/cache/apt",
            "/var/cache/pacman/pkg",
            "/var/cache/dnf",
            "/var/cache/libdnf5",
            "/var/cache/zypp/packages",
        ] {
            assert_eq!(
                linux_cleanup(Path::new(path), &[]),
                Cleanup::Managed,
                "{path}"
            );
            let child = format!("{path}/child");
            assert_eq!(
                linux_cleanup(Path::new(&child), &[]),
                Cleanup::Normal,
                "{child}"
            );
            let deep = format!("{path}/child/GPUCache");
            assert_eq!(
                linux_cleanup_start(Path::new(&deep), &[]),
                Cleanup::Managed,
                "{deep}"
            );
        }
        for path in [
            "/nix/var/nix",
            "/var/lib/dpkg",
            "/home/user/.var/app",
            "/home/user/.cargo/bin",
        ] {
            let deep = format!("{path}/child/GPUCache");
            assert_eq!(
                linux_cleanup_start(Path::new(&deep), &[]),
                Cleanup::Protected,
                "{deep}"
            );
        }
        for path in [
            "/nix/stores",
            "/var/cache/apt-backup",
            "/work/nix/store",
            "/work/var/lib/flatpak",
            "/work/flatpak",
            "/work/registry",
        ] {
            assert_eq!(
                linux_cleanup_start(Path::new(path), &[]),
                Cleanup::Normal,
                "{path}"
            );
        }
        let extra = [PathBuf::from("/data/cargo/registry")];
        assert_eq!(
            linux_cleanup_start(Path::new("/data/cargo/registry/src"), &extra),
            Cleanup::Managed
        );
        assert_eq!(
            linux_cleanup_start(Path::new("/data/cargo/registry-old"), &extra),
            Cleanup::Normal
        );
    }

    #[test]
    fn linux_cleanup_suffixes_need_whole_components() {
        for path in [
            "/home/user/.cargo/registry",
            "/home/user/.cargo/git",
            "/home/user/.local/share/flatpak",
            "/home/user/.cache/flatpak",
            "/.cargo/registry",
        ] {
            assert_eq!(
                linux_cleanup(Path::new(path), &[]),
                Cleanup::Managed,
                "{path}"
            );
        }
        // No component before the suffix: upstream's leading slash fails.
        assert_eq!(
            linux_cleanup(Path::new(".cargo/registry"), &[]),
            Cleanup::Normal
        );
        assert_eq!(
            linux_cleanup(Path::new("/home/user/.cargo/registry-old"), &[]),
            Cleanup::Normal
        );
        // A protected rule wins over an extra root naming the same path.
        let extra = [PathBuf::from("/home/user/.cargo/bin")];
        assert_eq!(
            linux_cleanup(Path::new("/home/user/.cargo/bin"), &extra),
            Cleanup::Protected
        );
        // `/` itself is never matched, even as an extra root.
        let extra = [PathBuf::from("/")];
        assert_eq!(linux_cleanup_start(Path::new("/"), &extra), Cleanup::Normal);
    }

    #[cfg(unix)]
    fn roots_from(pairs: &[(&str, &str)]) -> Vec<PathBuf> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        linux_extra_roots_from(&move |name| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        })
    }

    #[cfg(unix)]
    fn paths(list: &[&str]) -> Vec<PathBuf> {
        list.iter().map(PathBuf::from).collect()
    }

    // The fixtures are Unix-absolute paths; on Windows `/data/cargo` is
    // rooted but not absolute and every root is dropped, by design.
    #[cfg(unix)]
    #[test]
    fn linux_extra_roots_from_environment() {
        let roots = roots_from(&[
            ("CARGO_HOME", "/data/cargo"),
            ("XDG_DATA_HOME", "/data/share"),
            ("XDG_CACHE_HOME", "/data/cache"),
            ("FLATPAK_USER_DIR", "/data/flatpak-user"),
            ("FLATPAK_SYSTEM_DIR", "/var/lib/flatpak"),
        ]);
        assert_eq!(
            roots,
            paths(&[
                "/data/cargo/registry",
                "/data/cargo/git",
                "/data/share/flatpak",
                "/data/cache/flatpak",
                "/data/flatpak-user",
                "/var/lib/flatpak",
            ])
        );
    }

    #[cfg(unix)]
    #[test]
    fn linux_extra_roots_ignore_relative_and_empty() {
        // Relative XDG/Flatpak values are ignored outright; a relative
        // CARGO_HOME normalizes to a relative root and is dropped.
        let roots = roots_from(&[
            ("CARGO_HOME", "relative/cargo"),
            ("XDG_DATA_HOME", "relative/share"),
            ("XDG_CACHE_HOME", ""),
            ("FLATPAK_USER_DIR", "relative/flatpak"),
            ("FLATPAK_SYSTEM_DIR", ""),
        ]);
        assert_eq!(roots, Vec::<PathBuf>::new());
        assert_eq!(roots_from(&[("CARGO_HOME", "")]), Vec::<PathBuf>::new());
        assert_eq!(roots_from(&[]), Vec::<PathBuf>::new());
    }

    #[cfg(unix)]
    #[test]
    fn linux_extra_roots_normalize_and_dedupe() {
        let roots = roots_from(&[
            ("CARGO_HOME", "/data/./cargo/../cargo/"),
            ("XDG_DATA_HOME", "/data/share"),
            ("XDG_CACHE_HOME", "/data/cache/../cache"),
            // Same root the XDG data home already produced.
            ("FLATPAK_USER_DIR", "/data/share/flatpak"),
            // `/` is never a root; `..` at the root stays at the root.
            ("FLATPAK_SYSTEM_DIR", "/"),
        ]);
        assert_eq!(
            roots,
            paths(&[
                "/data/cargo/registry",
                "/data/cargo/git",
                "/data/share/flatpak",
                "/data/cache/flatpak",
            ])
        );
        let roots = roots_from(&[("FLATPAK_USER_DIR", "/../opt/flatpak")]);
        assert_eq!(roots, paths(&["/opt/flatpak"]));
    }

    #[test]
    fn linux_extra_roots_platform() {
        let roots = linux_extra_roots();
        #[cfg(not(target_os = "linux"))]
        assert!(roots.is_empty());
        for root in &roots {
            assert!(root.is_absolute() && root != Path::new("/"), "{root:?}");
        }
    }
}
