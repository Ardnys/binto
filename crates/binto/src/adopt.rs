use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::Utc;

use crate::appimage;
use crate::config::Config;
use crate::installer::checksum::sha256_file;
use crate::installer::extract::is_executable;
use crate::installer::extras::{self, Extras};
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

    // An AppImage someone downloaded by hand is exactly the one missing from the menu. The
    // tool may already have a manifest row (adopted on another machine, say) whose options
    // count here as they would for an install.
    let options = Manifest::load()?.options(&repo, None);
    let appimage = appimage::kind(&install_path);
    let ctx = extras::Context {
        installed: &install_path,
        appimage,
        install_name: &binary_name,
        repo: &repo,
        tag: UNKNOWN_TAG,
        desktop: options.wants_desktop(config.desktop_integration),
    };
    let extras = extras::apply(&ctx, &Extras::new());

    // No asset was involved, so there is no stem, asset pattern or release date to record;
    // the first update fills them in.
    let entry = ToolEntry {
        repo: repo.clone(),
        installed_tag: UNKNOWN_TAG.to_string(),
        install_path,
        binary_name: binary_name.clone(),
        kind: InstalledKind::from(appimage),
        installed_sha256: sha256,
        last_checked: Some(Utc::now()),
        extras,
        ..ToolEntry::default()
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
