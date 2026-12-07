//! AppImage desktop integration: putting an installed AppImage in the application menu.
//!
//! An AppImage carries its own `.desktop` file and icon. Integration copies the icon to
//! `$XDG_DATA_HOME/binto/icons/<name>.<ext>` and writes the entry, rewritten to launch the
//! installed file, to `$XDG_DATA_HOME/applications/binto-<name>.desktop`. Launchers watch
//! that directory, so the app shows up without a logout. Both paths are recorded in the
//! tool's state entry and removed with it.
//!
//! The icon goes in by absolute path rather than into the hicolor theme: one file, the same
//! path across updates, no icon cache to refresh, and every launcher honours it.

mod desktop_entry;
mod image;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Once, OnceLock};

use anyhow::{Context, Result};

pub use image::{Kind, kind};

use crate::installer::extras::Outcome;
use crate::output::{print_info, print_warning};

/// Where integration writes.
pub struct Dirs {
    pub applications: PathBuf,
    pub icons: PathBuf,
}

impl Dirs {
    /// The user's XDG data directories.
    pub fn user() -> Result<Self> {
        let data = dirs::data_dir().context("can't find your data directory ($XDG_DATA_HOME)")?;
        Ok(Self {
            applications: data.join("applications"),
            icons: data.join("binto/icons"),
        })
    }
}

/// Add the AppImage at `appimage` to the application menu.
///
/// Never fails the install: the AppImage runs whether or not it's in the menu, so problems
/// are reported, not returned. Even a panic on a malformed image is caught, so the install
/// is still recorded.
pub fn integrate(appimage: &Path, install_name: &str, repo: &str, tag: &str) -> Outcome {
    if opted_out() {
        return Outcome::Declined;
    }
    let attempt = std::panic::catch_unwind(|| {
        Dirs::user().and_then(|dirs| integrate_into(&dirs, appimage, install_name, repo, tag))
    });
    let error = match attempt {
        Ok(Ok(Some(files))) => {
            print_info(&format!("Added {install_name} to the application menu"));
            return Outcome::Added(files);
        }
        Ok(Ok(None)) => {
            print_info(&format!(
                "{install_name} asks not to be added to the application menu"
            ));
            return Outcome::Declined;
        }
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => "reading the AppImage crashed".to_string(),
    };
    print_warning(&format!(
        "{install_name} is installed, but couldn't be added to the application menu: {error}"
    ));
    Outcome::Failed
}

/// [`integrate`] into `dirs`, with errors returned. `None` when the app's desktop file opts
/// out of integration. On an error it leaves no new file behind. A file an earlier install
/// wrote at the same path may be overwritten, but is never removed: that install's entry
/// still points at it.
pub fn integrate_into(
    dirs: &Dirs,
    appimage: &Path,
    install_name: &str,
    repo: &str,
    tag: &str,
) -> Result<Option<Vec<PathBuf>>> {
    let contents = image::read_contents(appimage, install_name)?;
    // `Exec=` and `TryExec=` must be absolute: launchers don't run from the install dir.
    let appimage = std::path::absolute(appimage).context("failed to resolve the install path")?;
    let exec = appimage
        .to_str()
        .context("the install path isn't valid UTF-8")?;

    let icon = contents.icon.as_ref().map(|icon| {
        let path = dirs
            .icons
            .join(format!("{install_name}.{}", icon.format.extension()));
        (path, &icon.bytes)
    });
    let icon_str = icon
        .as_ref()
        .map(|(path, _)| path.to_str().context("the icon path isn't valid UTF-8"))
        .transpose()?;

    let rewrite = desktop_entry::Rewrite {
        exec,
        icon: icon_str,
        version: tag,
        repo,
    };
    let Some(entry) = desktop_entry::rewrite(&contents.desktop, &rewrite) else {
        return Ok(None);
    };

    let mut written = Vec::new();
    // Only an icon this call created is rolled back. One that was already there belongs
    // to the install being replaced, which stays recorded when this one fails.
    let mut created = Vec::new();
    if let Some((path, bytes)) = icon {
        let existed = path.exists();
        write_atomic(&path, bytes)?;
        if !existed {
            created.push(path.clone());
        }
        written.push(path);
    }
    let desktop_path = dirs
        .applications
        .join(format!("binto-{install_name}.desktop"));
    if let Err(e) = write_atomic(&desktop_path, entry.as_bytes()) {
        // An icon with no entry would be recorded nowhere, and never cleaned up.
        remove_files(&created);
        return Err(e);
    }
    written.push(desktop_path);

    // Only the MIME cache needs rebuilding; launchers pick the entry up on their own.
    if entry.lines().any(|l| l.starts_with("MimeType=")) {
        refresh_desktop_database(&dirs.applications);
    }
    Ok(Some(written))
}

/// Delete files an integration wrote. Missing files are fine — the user may have removed
/// them already.
pub fn remove_files(files: &[PathBuf]) {
    let mut refresh = BTreeSet::new();
    for file in files {
        match std::fs::remove_file(file) {
            Ok(()) => {
                if file.extension().is_some_and(|e| e == "desktop")
                    && let Some(dir) = file.parent()
                    && dir.join("mimeinfo.cache").exists()
                {
                    refresh.insert(dir.to_path_buf());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => print_warning(&format!("failed to remove {}: {e}", file.display())),
        }
    }
    for dir in refresh {
        refresh_desktop_database(&dir);
    }
}

/// Whether the system asks AppImages not to integrate themselves, per the AppImage spec: a
/// `no_desktopintegration` marker file, or `appimaged` running (it integrates AppImages
/// itself, and the app would show up twice). Says why once per run.
fn opted_out() -> bool {
    static REASON: OnceLock<Option<String>> = OnceLock::new();
    REASON
        .get_or_init(|| {
            let reason = opt_out_reason();
            if let Some(reason) = &reason {
                print_info(&format!(
                    "Not adding AppImages to the application menu: {reason}"
                ));
            }
            reason
        })
        .is_some()
}

fn opt_out_reason() -> Option<String> {
    let markers = dirs::data_dir()
        .into_iter()
        .chain([PathBuf::from("/usr/share"), PathBuf::from("/etc")])
        .map(|dir| dir.join("appimagekit/no_desktopintegration"));
    for marker in markers {
        if marker.exists() {
            return Some(format!("{} exists", marker.display()));
        }
    }
    appimaged_running().then(|| "appimaged is running and handles it".to_string())
}

fn appimaged_running() -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return false;
    };
    procs.flatten().any(|p| {
        std::fs::read_to_string(p.path().join("comm")).is_ok_and(|comm| comm.trim() == "appimaged")
    })
}

/// Warn, once per run, when nothing on `$PATH` can mount FUSE filesystems: AppImages mount
/// themselves to run, and fail with a cryptic error without it.
pub fn fuse_hint() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let found = std::env::split_paths(&path).any(|dir| {
            ["fusermount3", "fusermount"]
                .iter()
                .any(|b| dir.join(b).exists())
        });
        if !found {
            print_warning(
                "AppImages need FUSE to run, and fusermount isn't on your PATH. Install your \
                 distribution's fuse3 package, or run the app with APPIMAGE_EXTRACT_AND_RUN=1.",
            );
        }
    });
}

/// Rebuild `mimeinfo.cache`, so "Open with" knows the app. Best effort: not every system
/// has the tool, and the entry works without it.
fn refresh_desktop_database(dir: &Path) {
    let status = std::process::Command::new("update-desktop-database")
        .arg(dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    tracing::debug!(?status, dir = %dir.display(), "update-desktop-database");
}

/// Write `bytes` to `path` through a temp file and rename, creating the directory.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let name = path.file_name().context("path has no file name")?;
    let tmp = dir.join(format!(".{}.tmp", name.to_string_lossy()));
    std::fs::write(&tmp, bytes).with_context(|| format!("failed to write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::image::tests::{Entry, write_appimage};
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n-icon";

    fn dirs_in(root: &Path) -> Dirs {
        Dirs {
            applications: root.join("applications"),
            icons: root.join("binto/icons"),
        }
    }

    #[test]
    fn integration_writes_the_entry_and_icon_and_removal_deletes_them() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs_in(root.path());
        let appimage = root.path().join("bin/app");
        std::fs::create_dir_all(appimage.parent().unwrap()).unwrap();
        write_appimage(
            &appimage,
            &[
                Entry::File(
                    "app.desktop",
                    b"[Desktop Entry]\nType=Application\nName=App\nExec=app %F\nIcon=app\n",
                ),
                Entry::File("app.png", PNG),
            ],
        );

        let files = integrate_into(&dirs, &appimage, "app", "owner/app", "v1")
            .unwrap()
            .unwrap();
        let icon = dirs.icons.join("app.png");
        let entry = dirs.applications.join("binto-app.desktop");
        assert_eq!(files, [icon.clone(), entry.clone()]);
        assert_eq!(std::fs::read(&icon).unwrap(), PNG);
        let text = std::fs::read_to_string(&entry).unwrap();
        assert!(
            text.contains(&format!("Exec={} %F", appimage.display())),
            "{text}"
        );
        assert!(text.contains(&format!("Icon={}", icon.display())), "{text}");

        remove_files(&files);
        assert!(!icon.exists() && !entry.exists());
        // A second removal finds nothing and is fine.
        remove_files(&files);
    }

    fn app_with_icon(root: &Path) -> PathBuf {
        let appimage = root.join("app");
        write_appimage(
            &appimage,
            &[
                Entry::File(
                    "app.desktop",
                    b"[Desktop Entry]\nType=Application\nName=App\nExec=app\nIcon=app\n",
                ),
                Entry::File("app.png", PNG),
            ],
        );
        appimage
    }

    /// Dirs whose applications directory can't be created: its parent is a file.
    fn dirs_without_applications(root: &Path) -> Dirs {
        std::fs::write(root.join("blocker"), b"").unwrap();
        Dirs {
            applications: root.join("blocker/applications"),
            ..dirs_in(root)
        }
    }

    #[test]
    fn a_failed_entry_write_leaves_no_new_icon_behind() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs_without_applications(root.path());
        let appimage = app_with_icon(root.path());

        assert!(integrate_into(&dirs, &appimage, "app", "owner/app", "v2").is_err());
        assert!(!dirs.icons.join("app.png").exists());
    }

    /// The earlier install stays recorded when this one fails, and its menu entry points at
    /// the icon.
    #[test]
    fn a_failed_entry_write_keeps_the_icon_an_earlier_install_wrote() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs_without_applications(root.path());
        let appimage = app_with_icon(root.path());
        let icon = dirs.icons.join("app.png");
        std::fs::create_dir_all(&dirs.icons).unwrap();
        std::fs::write(&icon, b"old icon").unwrap();

        assert!(integrate_into(&dirs, &appimage, "app", "owner/app", "v2").is_err());
        assert!(icon.exists());
    }

    #[test]
    fn an_appimage_opting_out_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs_in(root.path());
        let appimage = root.path().join("app");
        write_appimage(
            &appimage,
            &[
                Entry::File(
                    "app.desktop",
                    b"[Desktop Entry]\nExec=app\nX-AppImage-Integrate=false\n",
                ),
                Entry::File(".DirIcon", PNG),
            ],
        );
        let files = integrate_into(&dirs, &appimage, "app", "owner/app", "v1").unwrap();
        assert_eq!(files, None);
        assert!(!dirs.icons.exists() && !dirs.applications.exists());
    }
}
