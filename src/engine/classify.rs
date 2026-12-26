//! Bloat classification, ported from upstream `bloat.blood`.
//!
//! A folder is bloat when a tool can build or download it again. The rules
//! look at the folder name, its parent and grandparent names, marker files
//! inside the folder (`own`) and beside it (`beside`), and whether the
//! enclosing folder can hold projects (`project`).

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
/// Ported rule-for-rule from upstream `classify` in `bloat.blood`
/// (the Windows-only case-insensitive target alias is omitted).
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
/// bloat itself has lost its project.
pub fn holds_projects(name: &str, own: u16, parent: bool) -> bool {
    if own & MARK_GIT != 0 {
        return true;
    }
    if !parent {
        return false;
    }
    !name.starts_with('.')
        && name != "Library"
        && name != "System"
        && name != "extensions"
        && name != "node_modules"
        && !name.ends_with(".app")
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
}
