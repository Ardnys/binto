use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::Utc;

use crate::appimage;
use crate::config::Config;
use crate::installer::checksum::sha256_file;
use crate::installer::extract::is_executable;
use crate::manifest::Manifest;
use crate::output::{print_success, print_warning};
use crate::state::{InstalledKind, State, ToolEntry};

const UNKNOWN_TAG: &str = "unknown";

pub async fn cmd_adopt(path: String, repo: String, config: &Config) -> Result<()> {
    let bin_path = PathBuf::from(&path);

    if !bin_path.exists() {
        anyhow::bail!("path does not exist: {}", bin_path.display());
    }

    if !bin_path.is_file() {
        anyhow::bail!("path is not a file: {}", bin_path.display());
    }

    if !is_executable(&bin_path) {
        anyhow::bail!("{} is not executable", bin_path.display());
    }

    let binary_name = bin_path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| "could not determine binary name from path")?
        .to_string();

    let state = State::load()?;

    if state.contains(&binary_name) {
        print_warning(&format!(
            "{binary_name} is already managed by binto. Use `binto update {binary_name}` instead."
        ));
        return Ok(());
    }

    let sha256 = sha256_file(&bin_path).ok();
    let install_path = bin_path.canonicalize().unwrap_or(bin_path.clone());

    // An AppImage someone downloaded by hand is exactly the one missing from the menu.
    let kind = appimage::kind(&install_path);
    if kind.is_some() {
        appimage::fuse_hint();
    }
    let extra_files = match kind {
        Some(appimage::Kind::Type2) if config.desktop_integration => {
            match appimage::integrate(&install_path, &binary_name, &repo, UNKNOWN_TAG) {
                appimage::Integration::Added(files) => files,
                appimage::Integration::Declined | appimage::Integration::Failed => Vec::new(),
            }
        }
        _ => Vec::new(),
    };

    let entry = ToolEntry {
        repo: repo.clone(),
        installed_tag: UNKNOWN_TAG.to_string(),
        install_path,
        binary_name: binary_name.clone(),
        // No asset was involved, so there is no name to read a stem off. Like
        // `asset_pattern`, the first update fills it in.
        stem: String::new(),
        asset_pattern: String::new(),
        kind: InstalledKind::from(kind),
        installed_sha256: sha256,
        etag: None,
        last_checked: Some(Utc::now()),
        published_at: None,
        extra_files,
    };

    let is_appimage = entry.kind == InstalledKind::AppImage;
    State::mutate(|s| s.upsert(entry))?;

    // Record the adopted tool in the portable manifest (unpinned) so `binto sync` on another
    // machine reinstalls it from its GitHub releases.
    // An AppImage is marked as one, so that machine installs the AppImage too.
    Manifest::edit_and_save(&repo, None, |spec| {
        spec.tag = None;
        spec.options.appimage = is_appimage;
    })?;

    print_success(&format!(
        "Adopted {binary_name} ({repo}). Run `binto update {binary_name}` to detect the current version."
    ));

    Ok(())
}
