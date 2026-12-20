//! Path helpers shared by every tool that shows a filesystem path to the model or the user.

use std::io;
use std::path::{Path, PathBuf};

/// `Path::canonicalize` without the Windows verbatim prefix (`\\?\C:\x` becomes `C:\x`,
/// `\\?\UNC\host\share` becomes `\\host\share`). Identical to `canonicalize` on other systems.
pub trait PathExt {
    fn canonical(&self) -> io::Result<PathBuf>;
}

impl PathExt for Path {
    fn canonical(&self) -> io::Result<PathBuf> {
        let resolved = self.canonicalize()?;
        Ok(if cfg!(windows) {
            simplify(resolved)
        } else {
            resolved
        })
    }
}

/// The user's home directory as `os.path.expanduser` finds it: `$HOME` on Unix, the account
/// profile (`USERPROFILE`) on Windows, where `HOME` is normally unset and ignored by the reference.
pub fn home_dir() -> Option<PathBuf> {
    let home = if cfg!(windows) {
        std::env::home_dir()
    } else {
        std::env::var_os("HOME").map(PathBuf::from)
    };
    home.filter(|path| !path.as_os_str().is_empty())
}

/// Normalize a path for case-insensitive comparison on Windows and exact comparison on Unix.
pub(crate) fn normalized_compare_key(path: &Path) -> String {
    let resolved = canonical_lenient(path);
    let raw = simplify(resolved).display().to_string();
    if cfg!(windows) {
        raw.trim_end_matches(['/', '\\'])
            .replace('/', "\\")
            .to_ascii_lowercase()
    } else {
        let trimmed = raw.trim_end_matches('/');
        if trimmed.is_empty() && raw.starts_with('/') {
            "/".to_owned()
        } else {
            trimmed.to_owned()
        }
    }
}

/// Canonicalize and simplify a project working directory so saved session `cwd` values and
/// per-project lookups agree across symlinks, relative components, and Windows verbatim prefixes.
pub fn normalize_project_dir(path: &Path) -> PathBuf {
    simplify(canonical_lenient(path))
}

/// True when two paths identify the same project directory (accounting for symlinks, trailing
/// separators, Windows verbatim prefixes, and Windows case-insensitivity).
pub fn same_project_dir(a: &Path, b: &Path) -> bool {
    let ka = normalized_compare_key(a);
    let kb = normalized_compare_key(b);
    !ka.is_empty() && ka == kb
}

/// Stable, filesystem-safe key identifying a project directory under `<profile>/projects/<key>/`.
/// Uses a short sanitized folder basename plus a 16-hex SHA-256 prefix of the normalized path so
/// keys stay short on Windows while remaining collision-free across directories with the same name.
pub fn project_dir_key(path: &Path) -> String {
    let key = normalized_compare_key(path);
    let hash = crate::sha256_hex(key.as_bytes());
    let slug: String = Path::new(&key)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(32)
        .collect();
    if slug.is_empty() {
        format!("dir-{}", &hash[..16])
    } else {
        format!("{slug}-{}", &hash[..16])
    }
}

/// Compact display label for a project directory (its final component, or the full path for roots).
pub fn short_project_label(path: &Path) -> String {
    let norm = normalize_project_dir(path);
    norm.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| norm.display().to_string())
}

/// True when `path` is too broad/dangerous to use as an automatic workspace root (filesystem root,
/// Windows drive root, system directory, or the user's home directory / `Users` parent).
pub fn is_broad_unsafe_workspace(path: &Path) -> bool {
    let home = home_dir();
    let userprofile = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty());
    is_broad_unsafe_workspace_with_homes(path, home.as_deref(), userprofile.as_deref())
}

pub(crate) fn is_broad_unsafe_workspace_with_homes(
    path: &Path,
    home: Option<&Path>,
    userprofile: Option<&Path>,
) -> bool {
    let resolved = simplify(canonical_lenient(path));
    if resolved.parent().is_none() {
        // `/` on Unix or `C:\` on Windows
        return true;
    }
    let key = normalized_compare_key(&resolved);
    if key == "/" || key.is_empty() {
        return true;
    }
    let lower_slash = resolved
        .display()
        .to_string()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let lower_trimmed = lower_slash.trim_end_matches('/');
    if (lower_trimmed.len() == 2
        && lower_trimmed.as_bytes()[0].is_ascii_alphabetic()
        && lower_trimmed.as_bytes()[1] == b':')
        || matches!(
            lower_trimmed,
            "/home"
                | "/users"
                | "/root"
                | "/etc"
                | "/usr"
                | "/var"
                | "/bin"
                | "/sbin"
                | "/opt"
                | "/system"
                | "/library"
        )
    {
        return true;
    }
    if lower_trimmed.len() >= 3
        && lower_trimmed.as_bytes()[0].is_ascii_alphabetic()
        && lower_trimmed.as_bytes()[1] == b':'
        && lower_trimmed.as_bytes()[2] == b'/'
    {
        let tail = &lower_trimmed[3..];
        if matches!(
            tail,
            "" | "users"
                | "windows"
                | "windows/system32"
                | "program files"
                | "program files (x86)"
                | "programdata"
        ) {
            return true;
        }
    }
    for candidate in [home, userprofile].into_iter().flatten() {
        if key == normalized_compare_key(candidate) {
            return true;
        }
    }
    false
}

/// Dedicated safe default working folder (`<HOME>/HermesWorkspace`) used when launching the GUI
/// without a previously selected project folder and the process CWD is broad/unsafe (such as
/// `%USERPROFILE%` or `C:\Windows\System32`).
pub fn default_safe_workspace_dir() -> Option<PathBuf> {
    home_dir()
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
        })
        .map(|home| simplify(home.join("HermesWorkspace")))
}

/// `canonical` for a path that may not exist yet: the deepest existing ancestor is resolved and
/// the missing tail is appended, so the result is comparable with resolved directories (Windows
/// short `RUNNER~1` names and symlinked temp directories included). Relative paths are returned as is.
pub fn canonical_lenient(path: &Path) -> PathBuf {
    if let Ok(resolved) = path.canonical() {
        return resolved;
    }
    if !path.is_absolute() {
        return path.to_path_buf();
    }
    let mut existing = path;
    let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
    while let Some(parent) = existing.parent() {
        if let Some(name) = existing.file_name() {
            missing.push(name);
        }
        existing = parent;
        if let Ok(mut resolved) = existing.canonical() {
            resolved.extend(missing.iter().rev());
            return resolved;
        }
    }
    path.to_path_buf()
}

/// `std::fs::canonicalize` with the verbatim prefix removed on Windows.
pub fn canonical(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    path.as_ref().canonical()
}

/// Drop a Windows verbatim prefix when the plain form names the same file.
pub fn simplify(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(simplify_verbatim) {
        Some(plain) => PathBuf::from(plain),
        None => path,
    }
}

/// The non-verbatim spelling of a verbatim path, or `None` when it has none or must stay verbatim
/// (too long for `MAX_PATH`, reserved device names, trailing dots or spaces).
fn simplify_verbatim(text: &str) -> Option<String> {
    let plain = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        let rest = text.strip_prefix(r"\\?\")?;
        let bytes = rest.as_bytes();
        let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        if !drive || (bytes.len() > 2 && bytes[2] != b'\\') {
            return None;
        }
        rest.to_owned()
    };
    if plain.len() >= 260 || plain.contains('/') {
        return None;
    }
    let drive_len = if plain.starts_with(r"\\") { 2 } else { 3 };
    let unsafe_component = plain.get(drive_len.min(plain.len())..).is_some_and(|tail| {
        tail.split('\\').any(|part| {
            if part == "." || part == ".." || part.ends_with('.') || part.ends_with(' ') {
                return true;
            }
            let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
            matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || ((stem.starts_with("COM") || stem.starts_with("LPT"))
                    && stem.len() == 4
                    && stem.as_bytes()[3].is_ascii_digit())
        })
    });
    (!unsafe_component).then_some(plain)
}

/// Test helper: on Windows, the separators after each `marker` (a scrubbed directory) become `/`, so
/// native paths compare with the reference output recorded on Linux. A no-op elsewhere.
#[doc(hidden)]
pub fn forward_slashes_after(text: &str, marker: &str) -> String {
    if !cfg!(windows) {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(marker) {
        let end_of_marker = at + marker.len();
        out.push_str(&rest[..end_of_marker]);
        rest = &rest[end_of_marker..];
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ','))
            .unwrap_or(rest.len());
        out.push_str(&rest[..end].replace('\\', "/"));
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::{is_broad_unsafe_workspace_with_homes, simplify_verbatim as simple};
    use std::path::Path;

    #[test]
    fn verbatim_prefixes_are_removed_when_safe() {
        assert_eq!(
            simple(r"\\?\C:\Users\me\a.txt").as_deref(),
            Some(r"C:\Users\me\a.txt")
        );
        assert_eq!(simple(r"\\?\C:\").as_deref(), Some(r"C:\"));
        assert_eq!(
            simple(r"\\?\UNC\host\share\a").as_deref(),
            Some(r"\\host\share\a")
        );
        assert_eq!(simple(r"C:\plain"), None);
        assert_eq!(simple(r"\\?\Volume{1234}\a"), None);
        assert_eq!(simple(r"\\?\C:\dir\NUL.txt"), None);
        assert_eq!(simple(r"\\?\C:\dir\trailing."), None);
        assert_eq!(simple(&format!(r"\\?\C:\{}", "a".repeat(300))), None);
    }

    #[test]
    fn broad_unsafe_workspace_detects_roots_system_dirs_and_home() {
        let unix_home = Path::new("/home/alice");
        assert!(is_broad_unsafe_workspace_with_homes(
            Path::new("/"),
            Some(unix_home),
            None
        ));
        assert!(is_broad_unsafe_workspace_with_homes(
            unix_home,
            Some(unix_home),
            None
        ));
        assert!(is_broad_unsafe_workspace_with_homes(
            Path::new(r"C:\"),
            None,
            Some(Path::new(r"C:\Users\alice"))
        ));
        assert!(is_broad_unsafe_workspace_with_homes(
            Path::new(r"C:\Users"),
            None,
            Some(Path::new(r"C:\Users\alice"))
        ));
        assert!(is_broad_unsafe_workspace_with_homes(
            Path::new(r"C:\Windows"),
            None,
            Some(Path::new(r"C:\Users\alice"))
        ));
        assert!(!is_broad_unsafe_workspace_with_homes(
            Path::new("/home/alice/HermesWorkspace"),
            Some(unix_home),
            None
        ));
        assert!(!is_broad_unsafe_workspace_with_homes(
            Path::new(r"C:\Users\alice\HermesWorkspace"),
            None,
            Some(Path::new(r"C:\Users\alice"))
        ));
    }

    #[test]
    fn project_dir_key_and_equality_are_stable_and_distinct_across_directories() {
        use super::{project_dir_key, same_project_dir, short_project_label};
        let a = Path::new("/tmp/workspace/app-a");
        let a_slash = Path::new("/tmp/workspace/app-a/");
        let b = Path::new("/tmp/workspace/app-b");
        let same_name_other_parent = Path::new("/tmp/other/app-a");

        assert!(same_project_dir(a, a_slash));
        assert!(!same_project_dir(a, b));
        assert!(!same_project_dir(a, same_name_other_parent));

        assert_eq!(project_dir_key(a), project_dir_key(a_slash));
        assert_ne!(project_dir_key(a), project_dir_key(b));
        assert_ne!(project_dir_key(a), project_dir_key(same_name_other_parent));
        assert!(project_dir_key(a).starts_with("app-a-"));
        assert_eq!(short_project_label(a), "app-a");
    }

    #[cfg(unix)]
    #[test]
    fn unix_trailing_backslash_directory_names_stay_distinct() {
        use super::{project_dir_key, same_project_dir};
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        let app_bs = dir.path().join("app\\");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&app_bs).unwrap();

        assert!(!same_project_dir(&app, &app_bs));
        assert_ne!(project_dir_key(&app), project_dir_key(&app_bs));
        assert!(same_project_dir(Path::new("/"), Path::new("///")));
    }
}
