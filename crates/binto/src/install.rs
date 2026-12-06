use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::{self, Config};
use crate::installer::plan::{ReleaseSource, Target};
use crate::installer::run::{Ctx, Installed, run};
use crate::manifest::{Manifest, ToolSpec};
use crate::options::ToolOptions;
use crate::output::print_warning;
use crate::reporter::{self, DownloadReporter, report};
use crate::state::{InstalledKind, State};

/// `binto install`'s flags.
pub struct InstallOptions {
    pub tag: Option<String>,
    /// How the tool is installed: recorded in the manifest.
    pub tool: ToolOptions,
    pub to: Option<PathBuf>,
    pub include_prerelease: bool,
    pub assume_yes: bool,
}

/// `binto install <owner/repo> [-t <tag>]`. Pins to `tag` when given (and records the pin in
/// the manifest), otherwise shows the interactive release picker. Given a tag, an already
/// tracked tool is re-pinned in place.
pub async fn cmd_install(repo: &str, options: InstallOptions, config: &Config) -> Result<()> {
    let InstallOptions {
        tag,
        tool,
        to,
        include_prerelease,
        assume_yes,
    } = options;
    // A `--to` override (with `~` expanded) wins over the configured install_dir. The chosen
    // dir is stored in the tool's install_path, so future `binto update`s reinstall there too
    // — made absolute, as a relative one would mean wherever binto runs next (and a desktop
    // entry can't launch a relative path at all).
    let install_dir = match &to {
        Some(p) => std::path::absolute(config::expand_tilde(p))
            .with_context(|| format!("failed to resolve {}", p.display()))?,
        None => config.install_dir.clone(),
    };

    let include_prerelease = include_prerelease || config.include_prereleases;
    let source = match tag.clone() {
        Some(t) => ReleaseSource::Tag(t),
        None if assume_yes => ReleaseSource::Latest { include_prerelease },
        None => ReleaseSource::Pick { include_prerelease },
    };
    let target = Target::for_install(
        &State::load()?,
        &Manifest::load()?,
        repo,
        source,
        tool.clone(),
        install_dir.clone(),
        &config.install_dir,
    )?;

    let reporter = DownloadReporter::default();
    let ctx = Ctx::new(config, &reporter, reporter::prompter(assume_yes))?;
    for done in report(run(vec![target], &ctx).await?)? {
        record_in_manifest(repo, &done, tag.as_deref(), &tool)?;
        warn_if_not_on_path(done.result.installed_path.parent().unwrap_or(&install_dir));
    }
    Ok(())
}

/// Keep the declarative manifest in sync, so `binto sync` can replay this elsewhere. A fresh
/// install writes its row whole: the tag (`None` clears a pin) and the options it was given.
/// A re-pin moves the tag, adds the flags it was given, and keeps the rest of the row.
/// Format-preserving: comments elsewhere are kept.
fn record_in_manifest(
    repo: &str,
    done: &Installed,
    tag: Option<&str>,
    tool: &ToolOptions,
) -> Result<()> {
    // An AppImage is recorded as one, so `sync` elsewhere doesn't pick an archive that
    // happens to outrank it. A re-pin may have switched it either way (`--appimage`).
    let appimage = done.result.tool_entry.kind == InstalledKind::AppImage;
    if let Some(previous) = &done.replaced {
        // By the stem it was tracked under, which names its manifest row even if this
        // release spells its asset differently; on a plain one-binary row the manifest maps
        // it back to the row itself.
        Manifest::edit_and_save(repo, previous.binary(), |spec| {
            spec.tag = tag.map(str::to_string);
            spec.options.merge_flags(tool);
            spec.options.appimage = appimage;
        })
    } else {
        let spec = ToolSpec {
            tag: tag.map(str::to_string),
            options: ToolOptions {
                appimage,
                ..tool.clone()
            },
        };
        Manifest::record_and_save(repo, done.result.variant.as_deref(), &spec)
    }
}

fn warn_if_not_on_path(install_dir: &Path) {
    let Ok(path_var) = std::env::var("PATH") else {
        return;
    };
    if !path_var.split(':').any(|p| Path::new(p) == install_dir) {
        print_warning(&format!(
            "{} is not on your PATH. Add it: export PATH=\"{}:$PATH\"",
            install_dir.display(),
            install_dir.display()
        ));
    }
}
