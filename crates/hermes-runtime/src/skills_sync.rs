//! Sync and seed bundled Hermes skills into `<profile>/skills/`.
//!
//! Supports:
//! - Extracting bundled or custom skills from a local `.zip` archive or directory completely
//!   offline (including auto-discovering `bundled-skills.zip`, `skills/`, `custom-skills/`, or
//!   `custom-skills.zip` next to the running executable or via `HERMES_SKILLS_BUNDLE` /
//!   `HERMES_CUSTOM_SKILLS`).
//! - Layering corporate/custom skills on top of (or instead of) official bundled skills.
//! - Downloading the official upstream `NousResearch/hermes-agent` archive (or a custom URL via
//!   `HERMES_SKILLS_ARCHIVE_URL` / `--url`) using the crate's pure-Rust ZIP/DEFLATE reader (zero
//!   external dependencies).
//! - Respecting `<profile>/.no-bundled-skills` opt-out and `<profile>/skills/.bundled_manifest`
//!   so user edits and intentional deletions are never silently overwritten unless `force = true`.

use crate::paths::PathExt;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use crate::doc_extract::ZipArchive;

pub const DEFAULT_SKILLS_ARCHIVE_URL: &str =
    "https://github.com/NousResearch/hermes-agent/archive/refs/heads/main.zip";
pub const SKILLS_ARCHIVE_URL_ENV: &str = "HERMES_SKILLS_ARCHIVE_URL";
pub const SKILLS_BUNDLE_ENV: &str = "HERMES_SKILLS_BUNDLE";
pub const CUSTOM_SKILLS_ENV: &str = "HERMES_CUSTOM_SKILLS";
pub const BUNDLED_SKILLS_ZIP_NAME: &str = "bundled-skills.zip";
pub const CUSTOM_SKILLS_DIR_NAME: &str = "custom-skills";
pub const CUSTOM_SKILLS_ZIP_NAME: &str = "custom-skills.zip";
const BUNDLED_MANIFEST: &str = ".bundled_manifest";
const NO_BUNDLED_MARKER: &str = ".no-bundled-skills";
const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;
const MAX_SKILL_FILES: usize = 8192;

#[derive(Clone, Debug, Default, Serialize)]
pub struct SkillsSyncReport {
    pub source: String,
    pub installed: Vec<String>,
    pub updated: Vec<String>,
    pub skipped_existing: Vec<String>,
    pub skipped_deleted: Vec<String>,
    pub opted_out: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalSkillsSource {
    Zip(PathBuf),
    Dir(PathBuf),
}

impl LocalSkillsSource {
    pub fn from_path(path: PathBuf) -> Result<Self, String> {
        if path.is_dir() {
            Ok(Self::Dir(path))
        } else if path.is_file() {
            Ok(Self::Zip(path))
        } else {
            Err(format!("skills source does not exist: {}", path.display()))
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Zip(path) | Self::Dir(path) => path.as_path(),
        }
    }

    pub fn display_name(&self) -> String {
        self.path()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.path().display().to_string())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BundledSkillsPlan {
    pub official: Option<LocalSkillsSource>,
    pub custom: Option<LocalSkillsSource>,
}

impl BundledSkillsPlan {
    pub fn is_empty(&self) -> bool {
        self.official.is_none() && self.custom.is_none()
    }

    pub fn summary_label(&self) -> Option<String> {
        match (&self.official, &self.custom) {
            (Some(official), Some(custom)) => Some(format!(
                "{} + {}",
                official.display_name(),
                custom.display_name()
            )),
            (Some(official), None) => Some(official.display_name()),
            (None, Some(custom)) => Some(custom.display_name()),
            (None, None) => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SkillsSyncOptions {
    pub url: Option<String>,
    pub from_dir: Option<PathBuf>,
    pub from_zip: Option<PathBuf>,
    pub custom_from: Option<PathBuf>,
    pub offline: bool,
    pub prefer_remote: bool,
    pub force: bool,
}

/// Whether the profile has opted out of automatic bundled skills seeding.
pub fn is_opted_out(home: &Path) -> bool {
    home.join(NO_BUNDLED_MARKER).exists()
}

pub fn set_opt_out(home: &Path, opt_out: bool) -> Result<(), String> {
    fs::create_dir_all(home)
        .map_err(|error| format!("cannot create profile directory: {error}"))?;
    let marker = home.join(NO_BUNDLED_MARKER);
    if opt_out {
        fs::write(&marker, "opted out via hsr skills opt-out\n")
            .map_err(|error| format!("cannot write {NO_BUNDLED_MARKER}: {error}"))?;
    } else if marker.exists() {
        fs::remove_file(&marker)
            .map_err(|error| format!("cannot remove {NO_BUNDLED_MARKER}: {error}"))?;
    }
    Ok(())
}

/// List all installed skill relative paths (folders containing `SKILL.md`) under `<home>/skills/`.
pub fn list_installed_skills(home: &Path) -> Vec<String> {
    let root = home.join("skills");
    let mut found = BTreeSet::new();
    collect_skill_dirs(&root, &root, &mut found);
    found.into_iter().collect()
}

fn collect_skill_dirs(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if path.join("SKILL.md").is_file() {
                if let Ok(rel) = path.strip_prefix(root) {
                    let rel_str = rel
                        .components()
                        .filter_map(|c| match c {
                            Component::Normal(s) => s.to_str(),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("/");
                    if !rel_str.is_empty() {
                        out.insert(rel_str);
                    }
                }
            } else {
                collect_skill_dirs(root, &path, out);
            }
        }
    }
}

/// Detect an existing `~/.hermes/skills` (or `~/.hsr/skills`) directory with skills that differs
/// from `home`, so `hsr setup` can offer copying skills locally without network access.
pub fn detect_sibling_skills_dir(home: &Path) -> Option<(PathBuf, usize)> {
    let user_home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    let current_canon = home.canonical().ok();
    for candidate_root in [user_home.join(".hermes"), user_home.join(".hsr")] {
        if current_canon
            .as_ref()
            .is_some_and(|cur| candidate_root.canonical().ok().as_ref() == Some(cur))
        {
            continue;
        }
        if candidate_root == home {
            continue;
        }
        let skills_dir = candidate_root.join("skills");
        if skills_dir.is_dir() {
            let count = list_installed_skills(&candidate_root).len();
            if count > 0 {
                return Some((skills_dir, count));
            }
        }
    }
    None
}

/// Detect locally shipped bundled and corporate/custom skills sources (via env vars or next to
/// the running executable).
pub fn detect_bundled_skills() -> BundledSkillsPlan {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let bundle_env = non_empty_env_path(SKILLS_BUNDLE_ENV);
    let custom_env = non_empty_env_path(CUSTOM_SKILLS_ENV);
    detect_bundled_skills_in(
        exe_dir.as_deref(),
        bundle_env.as_deref(),
        custom_env.as_deref(),
    )
}

/// Whether at least one offline bundled or custom skills source is available locally.
pub fn has_bundled_skills_source() -> bool {
    !detect_bundled_skills().is_empty()
}

fn non_empty_env_path(name: &str) -> Option<PathBuf> {
    let val = std::env::var(name).ok()?;
    let trimmed = val.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

fn dir_contains_skills(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    if dir.join("SKILL.md").is_file() {
        return true;
    }
    let mut found = BTreeSet::new();
    collect_skill_dirs(dir, dir, &mut found);
    !found.is_empty()
}

fn detect_bundled_skills_in(
    exe_dir: Option<&Path>,
    bundle_env: Option<&Path>,
    custom_env: Option<&Path>,
) -> BundledSkillsPlan {
    let official = bundle_env
        .and_then(|p| LocalSkillsSource::from_path(p.to_path_buf()).ok())
        .or_else(|| {
            let dir = exe_dir?;
            let share_dir = dir.parent().map(|parent| parent.join("share/hermes-rs"));
            let mut candidates: Vec<PathBuf> = vec![
                dir.join(BUNDLED_SKILLS_ZIP_NAME),
                dir.join("skills.zip"),
                dir.join("skills"),
            ];
            if let Some(share) = share_dir {
                candidates.push(share.join(BUNDLED_SKILLS_ZIP_NAME));
                candidates.push(share.join("skills"));
            }
            for candidate in candidates {
                if candidate.is_file() {
                    return Some(LocalSkillsSource::Zip(candidate));
                }
                if dir_contains_skills(&candidate) {
                    return Some(LocalSkillsSource::Dir(candidate));
                }
            }
            None
        });

    let custom = custom_env
        .and_then(|p| LocalSkillsSource::from_path(p.to_path_buf()).ok())
        .or_else(|| {
            let dir = exe_dir?;
            let share_dir = dir.parent().map(|parent| parent.join("share/hermes-rs"));
            let mut candidates: Vec<PathBuf> = vec![
                dir.join(CUSTOM_SKILLS_DIR_NAME),
                dir.join(CUSTOM_SKILLS_ZIP_NAME),
            ];
            if let Some(share) = share_dir {
                candidates.push(share.join(CUSTOM_SKILLS_DIR_NAME));
                candidates.push(share.join(CUSTOM_SKILLS_ZIP_NAME));
            }
            for candidate in candidates {
                if dir_contains_skills(&candidate) {
                    return Some(LocalSkillsSource::Dir(candidate));
                }
                if candidate.is_file() {
                    return Some(LocalSkillsSource::Zip(candidate));
                }
            }
            None
        });

    BundledSkillsPlan { official, custom }
}

fn resolve_local_url_path(url: &str) -> Option<PathBuf> {
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let stripped = rest
            .strip_prefix("localhost/")
            .or_else(|| rest.strip_prefix("localhost"))
            .unwrap_or(rest);
        // Handle `file:///C:/path` on Windows.
        #[cfg(windows)]
        let path_str = stripped
            .strip_prefix('/')
            .filter(|s| s.as_bytes().get(1) == Some(&b':'))
            .unwrap_or(stripped);
        #[cfg(not(windows))]
        let path_str = stripped;
        return Some(PathBuf::from(path_str));
    }
    if !trimmed.contains("://") {
        let candidate = PathBuf::from(trimmed);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

/// Download or copy bundled skills into `<home>/skills/`.
pub async fn sync_skills(home: &Path, opts: SkillsSyncOptions) -> Result<SkillsSyncReport, String> {
    if is_opted_out(home) && !opts.force {
        return Ok(SkillsSyncReport {
            source: "opted-out".into(),
            opted_out: true,
            ..SkillsSyncReport::default()
        });
    }

    let explicit_custom = opts
        .custom_from
        .map(LocalSkillsSource::from_path)
        .transpose()?;

    if let Some(src_dir) = opts.from_dir {
        let primary = LocalSkillsSource::Dir(src_dir);
        return sync_layered_local_sources(
            home,
            Some(&primary),
            explicit_custom.as_ref(),
            opts.force,
        );
    }

    if let Some(zip_path) = opts.from_zip {
        let primary = LocalSkillsSource::Zip(zip_path);
        return sync_layered_local_sources(
            home,
            Some(&primary),
            explicit_custom.as_ref(),
            opts.force,
        );
    }

    let explicit_url = opts.url.or_else(|| {
        std::env::var(SKILLS_ARCHIVE_URL_ENV)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    });

    if let Some(url) = explicit_url {
        if let Some(local_path) = resolve_local_url_path(&url) {
            let primary = LocalSkillsSource::from_path(local_path)?;
            return sync_layered_local_sources(
                home,
                Some(&primary),
                explicit_custom.as_ref(),
                opts.force,
            );
        }
        if opts.offline {
            return Err(format!(
                "offline mode enabled; refusing to download skills from remote URL {url}"
            ));
        }
        let bytes = download_archive(&url).await?;
        return sync_remote_with_optional_custom(
            home,
            &bytes,
            &url,
            explicit_custom.as_ref(),
            opts.force,
        );
    }

    let bundled = detect_bundled_skills();
    let custom_source = explicit_custom.or(bundled.custom);
    let official_source = if opts.prefer_remote {
        None
    } else {
        bundled.official
    };

    if official_source.is_some() || custom_source.is_some() {
        return sync_layered_local_sources(
            home,
            official_source.as_ref(),
            custom_source.as_ref(),
            opts.force,
        );
    }

    if opts.offline {
        return Err(
            "no offline skills bundle found (place bundled-skills.zip, skills/, or custom-skills/ next to the executable, set HERMES_SKILLS_BUNDLE, or pass --from-zip / --from-dir)"
                .into(),
        );
    }

    let url = DEFAULT_SKILLS_ARCHIVE_URL.to_owned();
    let bytes = download_archive(&url).await?;
    sync_remote_with_optional_custom(home, &bytes, &url, None, opts.force)
}

fn sync_local_source(
    home: &Path,
    source: &LocalSkillsSource,
    force: bool,
) -> Result<SkillsSyncReport, String> {
    match source {
        LocalSkillsSource::Zip(path) => sync_skills_from_zip_file(home, path, force),
        LocalSkillsSource::Dir(path) => sync_skills_from_dir(home, path, force),
    }
}

/// Sync an optional official source plus an optional corporate/custom overlay so custom skills
/// always take precedence over identically named official skills while still preserving user edits
/// when `force == false`.
fn sync_layered_local_sources(
    home: &Path,
    official: Option<&LocalSkillsSource>,
    custom: Option<&LocalSkillsSource>,
    force: bool,
) -> Result<SkillsSyncReport, String> {
    match (official, custom) {
        (Some(official), None) => sync_local_source(home, official, force),
        (None, Some(custom)) => sync_local_source(home, custom, force),
        (Some(official), Some(custom)) => {
            if force {
                let first = sync_local_source(home, official, true)?;
                let second = sync_local_source(home, custom, true)?;
                Ok(merge_reports(first, second))
            } else {
                // Seed custom skills first so they claim their paths before official skills run.
                let first = sync_local_source(home, custom, false)?;
                let second = sync_local_source(home, official, false)?;
                Ok(merge_reports(first, second))
            }
        }
        (None, None) => Err("no skills source specified".into()),
    }
}

fn sync_remote_with_optional_custom(
    home: &Path,
    zip_bytes: &[u8],
    url: &str,
    custom: Option<&LocalSkillsSource>,
    force: bool,
) -> Result<SkillsSyncReport, String> {
    match custom {
        None => sync_skills_from_zip_bytes(home, zip_bytes, url, force),
        Some(custom) => {
            if force {
                let first = sync_skills_from_zip_bytes(home, zip_bytes, url, true)?;
                let second = sync_local_source(home, custom, true)?;
                Ok(merge_reports(first, second))
            } else {
                let first = sync_local_source(home, custom, false)?;
                let second = sync_skills_from_zip_bytes(home, zip_bytes, url, false)?;
                Ok(merge_reports(first, second))
            }
        }
    }
}

fn merge_reports(first: SkillsSyncReport, second: SkillsSyncReport) -> SkillsSyncReport {
    let mut installed: BTreeSet<String> = first.installed.into_iter().collect();
    let mut updated: BTreeSet<String> = first.updated.into_iter().collect();
    let mut skipped_existing: BTreeSet<String> = first.skipped_existing.into_iter().collect();
    let mut skipped_deleted: BTreeSet<String> = first.skipped_deleted.into_iter().collect();

    for skill in second.installed {
        skipped_existing.remove(&skill);
        skipped_deleted.remove(&skill);
        installed.insert(skill);
    }
    for skill in second.updated {
        skipped_existing.remove(&skill);
        skipped_deleted.remove(&skill);
        if !installed.contains(&skill) {
            updated.insert(skill);
        }
    }
    for skill in second.skipped_existing {
        if !installed.contains(&skill) && !updated.contains(&skill) {
            skipped_existing.insert(skill);
        }
    }
    for skill in second.skipped_deleted {
        if !installed.contains(&skill)
            && !updated.contains(&skill)
            && !skipped_existing.contains(&skill)
        {
            skipped_deleted.insert(skill);
        }
    }

    SkillsSyncReport {
        source: format!("{} + {}", first.source, second.source),
        installed: installed.into_iter().collect(),
        updated: updated.into_iter().collect(),
        skipped_existing: skipped_existing.into_iter().collect(),
        skipped_deleted: skipped_deleted.into_iter().collect(),
        opted_out: first.opted_out && second.opted_out,
    }
}

/// Extract skills from a local `.zip` archive file into `<home>/skills/` completely offline.
pub fn sync_skills_from_zip_file(
    home: &Path,
    zip_path: &Path,
    force: bool,
) -> Result<SkillsSyncReport, String> {
    if is_opted_out(home) && !force {
        return Ok(SkillsSyncReport {
            source: zip_path.display().to_string(),
            opted_out: true,
            ..SkillsSyncReport::default()
        });
    }
    let meta = fs::metadata(zip_path).map_err(|error| {
        format!(
            "cannot access skills archive {}: {error}",
            zip_path.display()
        )
    })?;
    if !meta.is_file() {
        return Err(format!(
            "skills archive is not a file: {}",
            zip_path.display()
        ));
    }
    if meta.len() > MAX_ARCHIVE_BYTES as u64 {
        return Err(format!(
            "skills archive ({} bytes) exceeds maximum allowed size ({MAX_ARCHIVE_BYTES} bytes)",
            meta.len()
        ));
    }
    let bytes = fs::read(zip_path)
        .map_err(|error| format!("cannot read skills archive {}: {error}", zip_path.display()))?;
    sync_skills_from_zip_bytes(home, &bytes, &zip_path.display().to_string(), force)
}

async fn download_archive(url: &str) -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .user_agent("hsr-skills-sync/1")
        .build()
        .map_err(|error| format!("cannot build HTTP client for skills sync: {error}"))?;

    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|error| format!("failed downloading skills archive from {url}: {error}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "skills archive download failed with HTTP {} from {url}",
            resp.status().as_u16()
        ));
    }

    if let Some(len) = resp.content_length() {
        if len > MAX_ARCHIVE_BYTES as u64 {
            return Err(format!(
                "skills archive ({len} bytes) exceeds maximum allowed size ({MAX_ARCHIVE_BYTES} bytes)"
            ));
        }
    }

    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|error| format!("failed reading skills archive body: {error}"))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_ARCHIVE_BYTES {
            return Err(format!(
                "skills archive exceeds maximum allowed size ({MAX_ARCHIVE_BYTES} bytes)"
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Extract skills under `skills/` from a ZIP archive byte slice into `<home>/skills/`.
pub fn sync_skills_from_zip_bytes(
    home: &Path,
    zip_bytes: &[u8],
    source_label: &str,
    force: bool,
) -> Result<SkillsSyncReport, String> {
    if is_opted_out(home) && !force {
        return Ok(SkillsSyncReport {
            source: source_label.to_owned(),
            opted_out: true,
            ..SkillsSyncReport::default()
        });
    }

    let archive = ZipArchive::from_bytes(zip_bytes, "skills ZIP archive")?;

    // Collect every normalized path under `skills/` (or `custom-skills/`), handling both
    // `<repo-root>/skills/...` and direct `skills/...` layouts. If a custom corporate archive has
    // no `skills/` prefix at all, fall back to root-level `<skill>/SKILL.md` entries.
    let mut files_by_rel: BTreeMap<String, String> = BTreeMap::new();
    for entry_name in archive.entry_names() {
        if entry_name.ends_with('/') {
            continue;
        }
        let Some(rel_under_skills) = strip_skills_prefix(entry_name) else {
            continue;
        };
        if !is_safe_rel_path(&rel_under_skills) {
            continue;
        }
        files_by_rel.insert(rel_under_skills, entry_name.clone());
        if files_by_rel.len() >= MAX_SKILL_FILES {
            break;
        }
    }

    // Group files by skill directory (any folder containing `SKILL.md`).
    let mut skill_dirs: BTreeSet<String> = files_by_rel
        .keys()
        .filter_map(|rel| rel.strip_suffix("/SKILL.md").map(str::to_owned))
        .filter(|dir| !dir.is_empty())
        .collect();

    if skill_dirs.is_empty() {
        files_by_rel.clear();
        for entry_name in archive.entry_names() {
            if entry_name.ends_with('/') {
                continue;
            }
            let normalized = entry_name.replace('\\', "/");
            let trimmed = normalized.trim_start_matches("./").trim_start_matches('/');
            if !is_safe_rel_path(trimmed) {
                continue;
            }
            files_by_rel.insert(trimmed.to_owned(), entry_name.clone());
            if files_by_rel.len() >= MAX_SKILL_FILES {
                break;
            }
        }
        skill_dirs = files_by_rel
            .keys()
            .filter_map(|rel| rel.strip_suffix("/SKILL.md").map(str::to_owned))
            .filter(|dir| !dir.is_empty())
            .collect();
    }

    if skill_dirs.is_empty() {
        return Err(format!("no skills (*/SKILL.md) found in {source_label}"));
    }

    let dest_root = home.join("skills");
    fs::create_dir_all(&dest_root)
        .map_err(|error| format!("cannot create skills directory: {error}"))?;
    let mut manifest = read_manifest(&dest_root);
    let mut report = SkillsSyncReport {
        source: source_label.to_owned(),
        ..SkillsSyncReport::default()
    };

    for skill in &skill_dirs {
        let skill_path = dest_root.join(skill);
        let exists = skill_path.join("SKILL.md").is_file();
        let in_manifest = manifest.contains(skill);

        if exists && !force {
            report.skipped_existing.push(skill.clone());
            manifest.insert(skill.clone());
            continue;
        }
        if !exists && in_manifest && !force {
            report.skipped_deleted.push(skill.clone());
            continue;
        }

        let prefix = format!("{skill}/");
        for (rel, zip_name) in files_by_rel.range(prefix.clone()..) {
            if !rel.starts_with(&prefix) {
                break;
            }
            let data = archive.read_entry(zip_name)?;
            write_skill_file(&dest_root, rel, &data)?;
        }

        manifest.insert(skill.clone());
        if exists {
            report.updated.push(skill.clone());
        } else {
            report.installed.push(skill.clone());
        }
    }

    write_manifest(&dest_root, &manifest)?;
    Ok(report)
}

/// Copy skills from an existing local directory (e.g. `~/.hermes/skills`) into `<home>/skills/`.
pub fn sync_skills_from_dir(
    home: &Path,
    src_root: &Path,
    force: bool,
) -> Result<SkillsSyncReport, String> {
    if is_opted_out(home) && !force {
        return Ok(SkillsSyncReport {
            source: src_root.display().to_string(),
            opted_out: true,
            ..SkillsSyncReport::default()
        });
    }
    if !src_root.is_dir() {
        return Err(format!(
            "skills source directory does not exist: {}",
            src_root.display()
        ));
    }

    // Also allow selecting a single skill directory directly (containing `SKILL.md` at its root).
    let single_skill_name = if src_root.join("SKILL.md").is_file() {
        src_root
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| is_safe_rel_path(name))
            .map(str::to_owned)
    } else {
        None
    };

    let mut skill_dirs = BTreeSet::new();
    if let Some(single_name) = &single_skill_name {
        skill_dirs.insert(single_name.clone());
    } else {
        collect_skill_dirs(src_root, src_root, &mut skill_dirs);
    }
    if skill_dirs.is_empty() {
        return Err(format!(
            "no skills (*/SKILL.md) found in {}",
            src_root.display()
        ));
    }

    let dest_root = home.join("skills");
    fs::create_dir_all(&dest_root)
        .map_err(|error| format!("cannot create skills directory: {error}"))?;
    let mut manifest = read_manifest(&dest_root);
    let mut report = SkillsSyncReport {
        source: src_root.display().to_string(),
        ..SkillsSyncReport::default()
    };

    for skill in &skill_dirs {
        let dst_skill = dest_root.join(skill);
        let exists = dst_skill.join("SKILL.md").is_file();
        let in_manifest = manifest.contains(skill);

        if exists && !force {
            report.skipped_existing.push(skill.clone());
            manifest.insert(skill.clone());
            continue;
        }
        if !exists && in_manifest && !force {
            report.skipped_deleted.push(skill.clone());
            continue;
        }

        let src_skill = if single_skill_name.as_deref() == Some(skill.as_str()) {
            src_root.to_path_buf()
        } else {
            src_root.join(skill)
        };
        copy_skill_tree(&src_skill, &dest_root, skill)?;
        manifest.insert(skill.clone());
        if exists {
            report.updated.push(skill.clone());
        } else {
            report.installed.push(skill.clone());
        }
    }

    write_manifest(&dest_root, &manifest)?;
    Ok(report)
}

fn copy_skill_tree(src_dir: &Path, dest_root: &Path, rel_prefix: &str) -> Result<(), String> {
    let entries = fs::read_dir(src_dir)
        .map_err(|error| format!("cannot read {}: {error}", src_dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let rel = format!("{rel_prefix}/{name_str}");
        if !is_safe_rel_path(&rel) {
            continue;
        }
        if meta.is_dir() {
            copy_skill_tree(&path, dest_root, &rel)?;
        } else if meta.is_file() {
            let bytes = fs::read(&path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            write_skill_file(dest_root, &rel, &bytes)?;
        }
    }
    Ok(())
}

fn write_skill_file(dest_root: &Path, rel: &str, data: &[u8]) -> Result<(), String> {
    if !is_safe_rel_path(rel) {
        return Err(format!("refusing unsafe skill relative path: {rel:?}"));
    }
    let rel_path = Path::new(rel);
    if !rel_path
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(format!("refusing non-normal skill relative path: {rel:?}"));
    }
    let target = dest_root.join(rel_path);
    if !target.starts_with(dest_root) {
        return Err(format!(
            "refusing skill path escaping skills directory: {rel:?}"
        ));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create skill directory {}: {error}",
                parent.display()
            )
        })?;
        if let (Ok(canon_root), Ok(canon_parent)) = (dest_root.canonical(), parent.canonical()) {
            if !canon_parent.starts_with(&canon_root) {
                return Err(format!(
                    "refusing skill directory outside skills root: {}",
                    parent.display()
                ));
            }
        }
    }
    let parent = target.parent().unwrap_or(dest_root);
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|error| format!("cannot stage skill file {rel}: {error}"))?;
    tmp.write_all(data)
        .and_then(|()| tmp.as_file().sync_all())
        .map_err(|error| format!("cannot write skill file {rel}: {error}"))?;
    tmp.persist(&target)
        .map_err(|error| format!("cannot save skill file {rel}: {}", error.error))?;
    Ok(())
}

fn strip_skills_prefix(entry_name: &str) -> Option<String> {
    let normalized = entry_name.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./").trim_start_matches('/');
    for prefix in ["skills/", "custom-skills/"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return (!rest.is_empty()).then(|| rest.to_owned());
        }
    }
    // GitHub or custom repo archives wrap files in `<repo>-<ref>/skills/...`
    let (_, after_root) = trimmed.split_once('/')?;
    for prefix in ["skills/", "custom-skills/"] {
        if let Some(rest) = after_root.strip_prefix(prefix) {
            return (!rest.is_empty()).then(|| rest.to_owned());
        }
    }
    None
}

fn is_windows_reserved_name(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = stem.as_bytes();
    bytes.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && matches!(bytes[3], b'1'..=b'9')
}

fn is_safe_rel_path(rel: &str) -> bool {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.contains('\\')
        || rel.contains('\0')
        || rel.contains(':')
    {
        return false;
    }
    let mut has_part = false;
    for part in rel.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.starts_with('.')
            || part.ends_with('.')
            || part.ends_with(' ')
            || is_windows_reserved_name(part)
        {
            return false;
        }
        has_part = true;
    }
    has_part
}

fn read_manifest(skills_dir: &Path) -> BTreeSet<String> {
    let Ok(raw) = fs::read_to_string(skills_dir.join(BUNDLED_MANIFEST)) else {
        return BTreeSet::new();
    };
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

fn write_manifest(skills_dir: &Path, entries: &BTreeSet<String>) -> Result<(), String> {
    let mut out = String::new();
    for entry in entries {
        out.push_str(entry);
        out.push('\n');
    }
    let mut tmp = tempfile::NamedTempFile::new_in(skills_dir)
        .map_err(|error| format!("cannot stage {BUNDLED_MANIFEST}: {error}"))?;
    tmp.write_all(out.as_bytes())
        .and_then(|()| tmp.as_file().sync_all())
        .map_err(|error| format!("cannot write {BUNDLED_MANIFEST}: {error}"))?;
    tmp.persist(skills_dir.join(BUNDLED_MANIFEST))
        .map_err(|error| format!("cannot save {BUNDLED_MANIFEST}: {}", error.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for &(name, data) in entries {
            let offset = out.len() as u32;
            let name_bytes = name.as_bytes();
            let size = data.len() as u32;
            // Local file header
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes()); // version
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method = stored
            out.extend_from_slice(&0u16.to_le_bytes()); // mtime
            out.extend_from_slice(&0u16.to_le_bytes()); // mdate
            out.extend_from_slice(&0u32.to_le_bytes()); // crc32 (not checked by reader)
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory header
            central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        // EOCD
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn extracts_zip_skills_blocks_traversal_and_respects_edits_and_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build_stored_zip(&[
            ("hermes-agent-main/README.md", b"ignored"),
            (
                "hermes-agent-main/skills/dev/rust/SKILL.md",
                b"---\nname: rust\ndescription: Rust helper\n---\nBody",
            ),
            (
                "hermes-agent-main/skills/dev/rust/references/tips.md",
                b"Tip 1",
            ),
            (
                "hermes-agent-main/skills/ops/deploy/SKILL.md",
                b"---\nname: deploy\ndescription: Deploy\n---\nGo",
            ),
            ("hermes-agent-main/skills/../escape/SKILL.md", b"evil"),
        ]);

        let first = sync_skills_from_zip_bytes(dir.path(), &zip, "test-zip", false).unwrap();
        assert_eq!(first.installed, vec!["dev/rust", "ops/deploy"]);
        assert!(!dir.path().join("escape").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("skills/dev/rust/references/tips.md")).unwrap(),
            "Tip 1"
        );
        assert_eq!(
            list_installed_skills(dir.path()),
            vec!["dev/rust", "ops/deploy"]
        );

        // Edit one skill and delete the other; re-sync must respect both!
        fs::write(dir.path().join("skills/dev/rust/SKILL.md"), "user edited").unwrap();
        fs::remove_dir_all(dir.path().join("skills/ops/deploy")).unwrap();

        let second = sync_skills_from_zip_bytes(dir.path(), &zip, "test-zip", false).unwrap();
        assert!(second.installed.is_empty());
        assert_eq!(second.skipped_existing, vec!["dev/rust"]);
        assert_eq!(second.skipped_deleted, vec!["ops/deploy"]);
        assert_eq!(
            fs::read_to_string(dir.path().join("skills/dev/rust/SKILL.md")).unwrap(),
            "user edited"
        );
        assert!(!dir.path().join("skills/ops/deploy").exists());

        // Force sync restores deleted and updates existing
        let forced = sync_skills_from_zip_bytes(dir.path(), &zip, "test-zip", true).unwrap();
        assert_eq!(forced.installed, vec!["ops/deploy"]);
        assert_eq!(forced.updated, vec!["dev/rust"]);
        assert!(dir.path().join("skills/ops/deploy/SKILL.md").is_file());
    }

    #[test]
    fn opt_out_skips_seeding_until_re_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build_stored_zip(&[("skills/sample/SKILL.md", b"---\nname: sample\n---\nHi")]);

        set_opt_out(dir.path(), true).unwrap();
        assert!(is_opted_out(dir.path()));
        let skipped = sync_skills_from_zip_bytes(dir.path(), &zip, "test-zip", false).unwrap();
        assert!(skipped.opted_out);
        assert!(skipped.installed.is_empty());

        set_opt_out(dir.path(), false).unwrap();
        let seeded = sync_skills_from_zip_bytes(dir.path(), &zip, "test-zip", false).unwrap();
        assert!(!seeded.opted_out);
        assert_eq!(seeded.installed, vec!["sample"]);
    }

    #[test]
    fn imports_root_level_corporate_zip_and_single_skill_folder() {
        let dir = tempfile::tempdir().unwrap();
        let corp_zip = build_stored_zip(&[
            (
                "corp-billing/SKILL.md",
                b"---\nname: corp-billing\ndescription: Billing\n---\nCorp rules",
            ),
            (
                "finance/audit/SKILL.md",
                b"---\nname: audit\ndescription: Audit\n---\nAudit steps",
            ),
            ("../escape/SKILL.md", b"evil"),
        ]);
        let zip_path = dir.path().join("corp.zip");
        fs::write(&zip_path, &corp_zip).unwrap();

        let home = dir.path().join("profile");
        let report = sync_skills_from_zip_file(&home, &zip_path, false).unwrap();
        assert_eq!(report.installed, vec!["corp-billing", "finance/audit"]);
        assert!(!home.join("escape").exists());

        // Single skill directory directly selected by the user
        let single_dir = dir.path().join("my-local-skill");
        fs::create_dir_all(&single_dir).unwrap();
        fs::write(
            single_dir.join("SKILL.md"),
            "---\nname: my-local-skill\n---\nHello",
        )
        .unwrap();
        let single = sync_skills_from_dir(&home, &single_dir, false).unwrap();
        assert_eq!(single.installed, vec!["my-local-skill"]);
        assert!(home.join("skills/my-local-skill/SKILL.md").is_file());
    }

    #[test]
    fn detects_bundled_and_custom_sources_and_layers_corporate_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let exe_dir = dir.path().join("install");
        fs::create_dir_all(&exe_dir).unwrap();

        let official_zip = build_stored_zip(&[
            ("skills/dev/git/SKILL.md", b"official git"),
            ("skills/ops/k8s/SKILL.md", b"official k8s"),
        ]);
        fs::write(exe_dir.join(BUNDLED_SKILLS_ZIP_NAME), &official_zip).unwrap();

        let custom_dir = exe_dir.join(CUSTOM_SKILLS_DIR_NAME);
        fs::create_dir_all(custom_dir.join("dev/git")).unwrap();
        fs::create_dir_all(custom_dir.join("corp/vpn")).unwrap();
        fs::write(custom_dir.join("dev/git/SKILL.md"), "corporate git").unwrap();
        fs::write(custom_dir.join("corp/vpn/SKILL.md"), "corporate vpn").unwrap();

        let plan = detect_bundled_skills_in(Some(&exe_dir), None, None);
        assert_eq!(
            plan.official,
            Some(LocalSkillsSource::Zip(
                exe_dir.join(BUNDLED_SKILLS_ZIP_NAME)
            ))
        );
        assert_eq!(
            plan.custom,
            Some(LocalSkillsSource::Dir(custom_dir.clone()))
        );
        assert_eq!(
            plan.summary_label().as_deref(),
            Some("bundled-skills.zip + custom-skills")
        );

        let home = dir.path().join("profile");
        let report =
            sync_layered_local_sources(&home, plan.official.as_ref(), plan.custom.as_ref(), false)
                .unwrap();
        assert_eq!(report.installed, vec!["corp/vpn", "dev/git", "ops/k8s"]);
        assert_eq!(
            fs::read_to_string(home.join("skills/dev/git/SKILL.md")).unwrap(),
            "corporate git"
        );
        assert_eq!(
            fs::read_to_string(home.join("skills/ops/k8s/SKILL.md")).unwrap(),
            "official k8s"
        );
        assert_eq!(
            fs::read_to_string(home.join("skills/corp/vpn/SKILL.md")).unwrap(),
            "corporate vpn"
        );

        // User edits a corporate skill: non-force re-sync preserves it.
        fs::write(home.join("skills/dev/git/SKILL.md"), "user custom git").unwrap();
        let resync =
            sync_layered_local_sources(&home, plan.official.as_ref(), plan.custom.as_ref(), false)
                .unwrap();
        assert!(resync.installed.is_empty());
        assert_eq!(
            fs::read_to_string(home.join("skills/dev/git/SKILL.md")).unwrap(),
            "user custom git"
        );

        // Force re-sync restores official + corporate overlay, and corporate STILL wins.
        let forced =
            sync_layered_local_sources(&home, plan.official.as_ref(), plan.custom.as_ref(), true)
                .unwrap();
        assert_eq!(forced.updated, vec!["corp/vpn", "dev/git", "ops/k8s"]);
        assert_eq!(
            fs::read_to_string(home.join("skills/dev/git/SKILL.md")).unwrap(),
            "corporate git"
        );
    }

    #[tokio::test]
    async fn offline_sync_works_with_local_zip_and_refuses_remote_url() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("bundled-skills.zip");
        fs::write(
            &zip_path,
            build_stored_zip(&[("skills/sample/SKILL.md", b"---\nname: sample\n---\nHi")]),
        )
        .unwrap();

        let home = dir.path().join("profile");
        let ok = sync_skills(
            &home,
            SkillsSyncOptions {
                from_zip: Some(zip_path),
                offline: true,
                ..SkillsSyncOptions::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(ok.installed, vec!["sample"]);

        let err = sync_skills(
            &home,
            SkillsSyncOptions {
                url: Some("https://example.invalid/skills.zip".into()),
                offline: true,
                ..SkillsSyncOptions::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("offline mode enabled"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_windows_drive_prefix_ads_and_reserved_names_in_zip() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build_stored_zip(&[
            ("skills/C:evil/SKILL.md", b"evil drive prefix"),
            ("skills/dev/foo:stream/SKILL.md", b"evil ntfs ads"),
            ("skills/CON/SKILL.md", b"reserved device"),
            ("skills/dev/NUL.txt/SKILL.md", b"reserved stem"),
            ("skills/dev/COM1/SKILL.md", b"reserved com1"),
            ("skills/dev/trailing./SKILL.md", b"trailing dot"),
            ("skills/dev/trailing /SKILL.md", b"trailing space"),
            (
                "skills/good/SKILL.md",
                b"---\nname: good\ndescription: Good skill\n---\nOK",
            ),
        ]);

        let report = sync_skills_from_zip_bytes(dir.path(), &zip, "audit-c2-zip", false).unwrap();
        assert_eq!(report.installed, vec!["good"]);
        assert_eq!(list_installed_skills(dir.path()), vec!["good"]);
        assert!(!is_safe_rel_path("C:evil/SKILL.md"));
        assert!(!is_safe_rel_path("dev/foo:bar/SKILL.md"));
        assert!(!is_safe_rel_path("CON/SKILL.md"));
        assert!(!is_safe_rel_path("LPT9.md"));
        assert!(write_skill_file(&dir.path().join("skills"), "C:evil/SKILL.md", b"x").is_err());
    }
}
