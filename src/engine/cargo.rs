//! Cargo `build.target-dir` configured targets, adapted from upstream
//! `cargo_target.blood` (which is Windows-only there; the declared-path
//! rules are the same here).
//!
//! Only a direct child of the project or of its parent is recognized.
//! The declared path is compared with already inventoried items, never
//! opened or added to the scan: a configured target only renames an
//! existing cache item (valid CACHEDIR.TAG) to a Rust build.

use std::path::{Path, PathBuf};

/// The target directory declared in a `.cargo/config[.toml]` document
/// for the project at `project`, or `None` when the document does not
/// declare a recognizable one.
///
/// Upstream `declared_target` rules: no `include`, `build.target-dir`
/// must be a single path component or `../<component>`, and the leaf
/// must not be empty, `.`, `..`, or contain `:` or `{` (no drive
/// letters, no template variables). The TOML reading is deliberately
/// minimal — section headers, dotted keys and quoted strings — because
/// anything it cannot read simply yields `None`, never a wrong path.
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
            if section == "include" {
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
    if leaf.is_empty() || leaf == "." || leaf == ".." || leaf.contains(':') || leaf.contains('{')
    {
        return None;
    }
    Some(base.join(leaf))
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

/// Read the configured target for the project at `project` from its
/// `.cargo/config.toml`, falling back to the legacy `.cargo/config`.
/// The config file itself is the only thing opened; the declared
/// target path is never touched here.
pub fn configured_target(project: &Path) -> Option<PathBuf> {
    let cargo_dir = project.join(".cargo");
    for name in ["config.toml", "config"] {
        let path = cargo_dir.join(name);
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.is_file()
            && meta.len() <= 16_384
            && let Ok(bytes) = std::fs::read(&path)
        {
            return declared_target(project, &bytes);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
            b"[target.x]\ntarget-dir = 'out'",
        ] {
            assert_eq!(
                declared_target(&project(), doc),
                None,
                "{}",
                String::from_utf8_lossy(doc)
            );
        }
    }
}
