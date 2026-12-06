//! What binto installs alongside a tool's binary: today an AppImage's menu entry and icon.
//!
//! Every install, update and adopt ends with [`apply`], and every removal with [`remove`],
//! so an extra is written, replaced and cleaned up the same way wherever the tool came
//! from. A new kind of extra is a variant of [`ExtraKind`] plus the two functions its
//! `match`es call.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::appimage;

/// One kind of file binto writes for a tool besides its binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtraKind {
    /// An AppImage's `.desktop` entry and its icon.
    Desktop,
}

/// The files a tool owns besides its binary, by the extra that wrote them. Recorded in
/// state, so each extra knows which of the files it wrote last time are its own.
pub type Extras = BTreeMap<ExtraKind, Vec<PathBuf>>;

/// How adding one extra went.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Written; these are its files now.
    Added(Vec<PathBuf>),
    /// Deliberately left out: not wanted, not applicable, or the system or the app opted
    /// out.
    Declined,
    /// Something went wrong, and was reported. Whatever an earlier install wrote is still
    /// the best there is: it points at the same path, now holding the new version.
    Failed,
}

/// The installed tool the extras are for.
pub struct Context<'a> {
    /// The installed binary.
    pub installed: &'a Path,
    /// What [`appimage::kind`] read off `installed`.
    pub appimage: Option<appimage::Kind>,
    /// The name the tool is installed and tracked under.
    pub install_name: &'a str,
    pub repo: &'a str,
    pub tag: &'a str,
    /// Add it to the application menu: the config allows it and the tool's options don't
    /// opt out (see [`crate::options::ToolOptions::wants_desktop`]).
    pub desktop: bool,
}

impl ExtraKind {
    /// Every kind, in the order they are applied. Keep in step with the enum.
    const ALL: [Self; 1] = [Self::Desktop];

    fn add(self, ctx: &Context) -> Outcome {
        match self {
            Self::Desktop => desktop(ctx),
        }
    }

    fn remove(self, files: &[PathBuf]) {
        match self {
            Self::Desktop => appimage::remove_files(files),
        }
    }
}

/// Write the extras for a freshly installed tool, replacing those of the install it
/// replaces (`previous`; empty for a new tool). Returns what the tool owns now.
pub fn apply(ctx: &Context, previous: &Extras) -> Extras {
    ExtraKind::ALL
        .into_iter()
        .filter_map(|kind| {
            let before = previous.get(&kind).map_or(&[][..], Vec::as_slice);
            let files = settle(before, kind.add(ctx), |stale| kind.remove(stale));
            (!files.is_empty()).then_some((kind, files))
        })
        .collect()
}

/// Delete a tool's extras. Files already gone are fine: the user may have removed them.
pub fn remove(extras: &Extras) {
    for (kind, files) in extras {
        kind.remove(files);
    }
}

/// The files one extra owns after `outcome`, given those it owned before. Deletes, through
/// `remove`, the ones it no longer owns.
fn settle(previous: &[PathBuf], outcome: Outcome, remove: impl FnOnce(&[PathBuf])) -> Vec<PathBuf> {
    let (kept, stale): (Vec<PathBuf>, Vec<PathBuf>) = match outcome {
        // An icon that went from svg to png leaves the svg behind.
        Outcome::Added(files) => {
            let stale = previous
                .iter()
                .filter(|p| !files.contains(p))
                .cloned()
                .collect();
            (files, stale)
        }
        // A menu entry the tool no longer gets.
        Outcome::Declined => (Vec::new(), previous.to_vec()),
        Outcome::Failed => (previous.to_vec(), Vec::new()),
    };
    if !stale.is_empty() {
        remove(&stale);
    }
    kept
}

/// Put a type 2 AppImage in the application menu. Type 1 is obsolete and has no reader.
fn desktop(ctx: &Context) -> Outcome {
    if ctx.appimage.is_some() {
        appimage::fuse_hint();
    }
    match ctx.appimage {
        Some(appimage::Kind::Type2) if ctx.desktop => {
            appimage::integrate(ctx.installed, ctx.install_name, ctx.repo, ctx.tag)
        }
        _ => Outcome::Declined,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    /// Run `settle`, returning what it kept and what it asked to remove.
    fn settled(previous: &[&str], outcome: Outcome) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let removed = RefCell::new(Vec::new());
        let kept = settle(&paths(previous), outcome, |stale| {
            removed.borrow_mut().extend_from_slice(stale)
        });
        (kept, removed.into_inner())
    }

    #[test]
    fn an_added_extra_drops_only_the_files_it_no_longer_writes() {
        let (kept, removed) = settled(
            &["app.desktop", "app.svg"],
            Outcome::Added(paths(&["app.png", "app.desktop"])),
        );
        assert_eq!(kept, paths(&["app.png", "app.desktop"]));
        assert_eq!(removed, paths(&["app.svg"]));
    }

    #[test]
    fn a_declined_extra_removes_what_an_earlier_install_wrote() {
        let (kept, removed) = settled(&["app.desktop", "app.png"], Outcome::Declined);
        assert!(kept.is_empty());
        assert_eq!(removed, paths(&["app.desktop", "app.png"]));
    }

    #[test]
    fn a_failed_extra_keeps_what_an_earlier_install_wrote() {
        let (kept, removed) = settled(&["app.desktop", "app.png"], Outcome::Failed);
        assert_eq!(kept, paths(&["app.desktop", "app.png"]));
        assert!(removed.is_empty());
    }

    #[test]
    fn a_first_install_has_nothing_to_remove() {
        let (kept, removed) = settled(&[], Outcome::Added(paths(&["app.desktop"])));
        assert_eq!(kept, paths(&["app.desktop"]));
        assert!(removed.is_empty());
    }

    fn ctx(appimage: Option<appimage::Kind>, desktop: bool) -> Context<'static> {
        Context {
            installed: Path::new("/nonexistent/app"),
            appimage,
            install_name: "app",
            repo: "owner/app",
            tag: "v1",
            desktop,
        }
    }

    /// Adopt and install decide the same way, so `desktop_integration = false` or
    /// `no_desktop` keeps an adopted AppImage out of the menu too.
    #[test]
    fn only_a_wanted_type_2_appimage_goes_in_the_menu() {
        assert_eq!(desktop(&ctx(None, true)), Outcome::Declined);
        assert_eq!(
            desktop(&ctx(Some(appimage::Kind::Type1), true)),
            Outcome::Declined
        );
        assert_eq!(
            desktop(&ctx(Some(appimage::Kind::Type2), false)),
            Outcome::Declined
        );
    }

    #[test]
    fn extras_without_files_are_not_recorded() {
        let previous = Extras::from([(ExtraKind::Desktop, Vec::new())]);
        assert!(apply(&ctx(None, true), &previous).is_empty());
    }
}
