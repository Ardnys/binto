//! What the user asked for about one tool.

use serde::{Deserialize, Serialize};

/// How the user wants one tool installed. It's intent, not a record of what happened
/// (that's [`ToolEntry`](crate::state::ToolEntry) in state): it comes from `binto install`'s
/// flags, is written to the manifest, and is read back for every update and `sync`.
///
/// Which release to install isn't part of it: that's the pin, which sits beside it in the
/// manifest and becomes a target's [`ReleaseSource`](crate::installer::plan::ReleaseSource).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOptions {
    /// Install the binary under this name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Install the release's AppImage, not the archive that would outrank it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub appimage: bool,
    /// Keep an AppImage out of the application menu.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_desktop: bool,
}

impl ToolOptions {
    /// Add the on/off flags from `binto install` to what is recorded for a tracked tool. A
    /// flag can turn a setting on, never off. The alias isn't merged: for a tracked tool
    /// it names which one, it doesn't rename it.
    pub fn merge_flags(&mut self, flags: &ToolOptions) {
        self.appimage |= flags.appimage;
        self.no_desktop |= flags.no_desktop;
    }

    /// Whether an AppImage should go in the application menu: the config allows it and
    /// this tool doesn't opt out.
    pub fn wants_desktop(&self, enabled_in_config: bool) -> bool {
        enabled_in_config && !self.no_desktop
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_turn_settings_on_and_never_rename() {
        let mut recorded = ToolOptions {
            alias: Some("rg".into()),
            appimage: true,
            no_desktop: false,
        };
        recorded.merge_flags(&ToolOptions {
            alias: Some("ripgrep".into()),
            appimage: false,
            no_desktop: true,
        });
        assert_eq!(
            recorded,
            ToolOptions {
                alias: Some("rg".into()),
                appimage: true,
                no_desktop: true,
            }
        );
    }

    #[test]
    fn the_menu_needs_both_the_config_and_the_tool_to_agree() {
        let plain = ToolOptions::default();
        let opted_out = ToolOptions {
            no_desktop: true,
            ..ToolOptions::default()
        };
        assert!(plain.wants_desktop(true));
        assert!(!plain.wants_desktop(false));
        assert!(!opted_out.wants_desktop(true));
    }
}
