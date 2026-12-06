use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::error::BintoError;
use crate::matcher::PreviousChoice;

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct State {
    #[serde(default)]
    pub tools: IndexMap<String, ToolEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToolEntry {
    pub repo: String,
    pub installed_tag: String,
    pub install_path: PathBuf,
    pub binary_name: String,
    /// Which binary of `repo` this entry is, as read off the asset name it was installed
    /// from: `tool-server` for `tool-server-1.2.3-x86_64-unknown-linux-musl.tar.xz`.
    ///
    /// Distinct from `binary_name`, which is the filename on disk and may be an `--alias`.
    /// A repo shipping several binaries needs both — the alias says what the user calls it,
    /// the stem says which one it is.
    ///
    /// Empty for entries written before this was recorded, and for adopted binaries, which
    /// have no asset to read. Both fill themselves in on the next install or update.
    #[serde(default)]
    pub stem: String,
    pub asset_pattern: String,
    /// What the installed file is, read off the file when it was installed. Lets an
    /// update keep an AppImage an AppImage without guessing from the asset name.
    ///
    /// Missing from entries written by binto 0.4 and earlier; [`State::load`] reads those
    /// off the file instead.
    #[serde(default)]
    pub kind: InstalledKind,
    pub installed_sha256: Option<String>,
    pub etag: Option<String>,
    pub last_checked: Option<DateTime<Utc>>,
    pub published_at: Option<DateTime<Utc>>,
    /// Files binto wrote for this tool besides the binary — an AppImage's desktop entry and
    /// icon. Removed with the tool, and replaced on update.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_files: Vec<PathBuf>,
    /// Installed with `--no-desktop`: keep it out of the application menu on every update.
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_desktop: bool,
}

fn is_false(b: &bool) -> bool {
    !b
}

/// What an installed tool's file is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InstalledKind {
    /// A plain executable.
    #[default]
    Executable,
    /// An AppImage, of either type. Only type 2 ones go in the application menu.
    AppImage,
}

impl InstalledKind {
    /// What the file at `path` is, by its magic bytes. A missing or unreadable file is an
    /// `Executable`: nothing about it says otherwise.
    pub fn of(path: &Path) -> Self {
        Self::from(crate::appimage::kind(path))
    }
}

impl From<Option<crate::appimage::Kind>> for InstalledKind {
    fn from(appimage: Option<crate::appimage::Kind>) -> Self {
        match appimage {
            Some(_) => Self::AppImage,
            None => Self::Executable,
        }
    }
}

impl ToolEntry {
    /// Whether a release published at `latest_published` is newer than what's installed.
    /// A missing local timestamp (e.g. freshly adopted) is treated as "always behind".
    pub fn is_behind(&self, latest_published: DateTime<Utc>) -> bool {
        self.published_at
            .map(|installed| latest_published > installed)
            .unwrap_or(true)
    }

    /// Directory the binary should be (re)installed into: the parent of the current
    /// install path, falling back to `fallback` for entries without a usable parent.
    /// Keeps adopted tools (which may live outside the default dir) in place.
    pub fn install_dir<'a>(&'a self, fallback: &'a Path) -> &'a Path {
        self.install_path.parent().unwrap_or(fallback)
    }

    /// Which binary of its repo this is, for manifest lookups. `None` when nothing was
    /// recorded — an entry written before stems existed, or an adopted binary. Both mean
    /// "the one binary this repo ships", which is what a manifest row naming none asks for.
    pub fn binary(&self) -> Option<&str> {
        (!self.stem.is_empty()).then_some(self.stem.as_str())
    }

    /// What this entry was installed from, for an update to pick the same binary again.
    pub fn previous_choice(&self) -> PreviousChoice<'_> {
        PreviousChoice {
            pattern: &self.asset_pattern,
            stem: &self.stem,
        }
    }
}

impl State {
    pub fn state_path() -> PathBuf {
        dirs::data_dir()
            .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/share"))
            .join("binto/state.toml")
    }

    pub fn load() -> Result<Self> {
        let path = Self::state_path();

        if !path.exists() {
            return Ok(State::default());
        }

        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;

        Self::parse(&raw)
    }

    /// Parse a state file. An entry written before `kind` was recorded gets it read off its
    /// file, once: the next save writes it down.
    fn parse(raw: &str) -> Result<Self> {
        let corrupted = |e: toml::de::Error| -> anyhow::Error {
            BintoError::StateCorrupted(e.to_string()).into()
        };
        let table: toml::Table = toml::from_str(raw).map_err(corrupted)?;
        let unrecorded: Vec<String> = table
            .get("tools")
            .and_then(toml::Value::as_table)
            .map(|tools| {
                tools
                    .iter()
                    .filter(|(_, entry)| entry.get("kind").is_none())
                    .map(|(name, _)| name.clone())
                    .collect()
            })
            .unwrap_or_default();

        let mut state: State = table.try_into().map_err(corrupted)?;
        for name in unrecorded {
            if let Some(entry) = state.tools.get_mut(&name) {
                entry.kind = InstalledKind::of(&entry.install_path);
            }
        }
        Ok(state)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::state_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }

        let raw = toml::to_string_pretty(self).context("failed to serialize state")?;

        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, raw).with_context(|| format!("failed to write {}", tmp.display()))?;
        std::fs::rename(&tmp, &path).with_context(|| "failed to rename state file".to_string())?;

        Ok(())
    }

    /// Apply `f` to the freshest on-disk state under the global cross-process lock, then persist.
    /// Re-reading inside the lock is what prevents lost updates: concurrent `binto` processes
    /// serialize *just* this short critical section, so a parallel install can't overwrite a
    /// sibling's entry. Slow work (downloads, extraction) must happen *before* this call, not
    /// inside `f`.
    pub fn mutate<R>(f: impl FnOnce(&mut State) -> R) -> Result<R> {
        let _guard = crate::lock::acquire()?;
        let mut state = State::load()?;
        let out = f(&mut state);
        state.save()?;
        Ok(out)
    }

    /// [`mutate`](Self::mutate) for a fallible `f`: state is saved only when `f` succeeds, so
    /// a failed edit leaves the file untouched.
    pub fn try_mutate<R>(f: impl FnOnce(&mut State) -> Result<R>) -> Result<R> {
        let _guard = crate::lock::acquire()?;
        let mut state = State::load()?;
        let out = f(&mut state)?;
        state.save()?;
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&ToolEntry> {
        self.tools.get(name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    /// Whether the binary a manifest row asks for is already installed.
    ///
    /// State is keyed by install name and the manifest by repo, so the lookup is by value.
    /// A `binary` of `None` is a row naming none, which any tool from that repo answers;
    /// naming one means only that binary counts, so `sync` still installs `tool-server`
    /// after `tool-cli` rather than seeing the repo and skipping the rest.
    pub fn has_binary(&self, repo: &str, binary: Option<&str>) -> bool {
        self.tools.values().any(|e| {
            e.repo == repo
                && match binary {
                    None => true,
                    Some(name) => e.stem == name,
                }
        })
    }

    /// Look up a tool, returning a typed `UnknownTool` error if it isn't managed.
    pub fn require(&self, name: &str) -> Result<&ToolEntry> {
        self.tools.get(name).ok_or_else(|| {
            BintoError::UnknownTool {
                name: name.to_string(),
            }
            .into()
        })
    }

    /// Insert or replace an entry, always keyed by its own `binary_name` so the map key
    /// and the entry can never drift apart.
    pub fn upsert(&mut self, entry: ToolEntry) {
        self.tools.insert(entry.binary_name.clone(), entry);
    }

    /// Stamp a tool's `last_checked` to now. No-op if the tool isn't present.
    pub fn touch_checked(&mut self, name: &str) {
        if let Some(e) = self.tools.get_mut(name) {
            e.last_checked = Some(Utc::now());
        }
    }

    pub fn remove(&mut self, name: &str) -> Option<ToolEntry> {
        self.tools.shift_remove(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &ToolEntry)> {
        self.tools.iter().map(|(k, v)| (k.as_str(), v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, published: Option<DateTime<Utc>>) -> ToolEntry {
        ToolEntry {
            repo: format!("owner/{name}"),
            installed_tag: "v1.0.0".to_string(),
            install_path: PathBuf::from(format!("/home/u/.local/bin/{name}")),
            binary_name: name.to_string(),
            stem: name.to_string(),
            asset_pattern: String::new(),
            kind: InstalledKind::Executable,
            installed_sha256: None,
            etag: None,
            last_checked: None,
            published_at: published,
            extra_files: Vec::new(),
            no_desktop: false,
        }
    }

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn is_behind_true_when_release_is_newer() {
        let e = entry("bat", Some(ts("2024-01-01T00:00:00Z")));
        assert!(e.is_behind(ts("2024-06-01T00:00:00Z")));
    }

    #[test]
    fn is_behind_false_when_release_is_same_or_older() {
        let e = entry("bat", Some(ts("2024-06-01T00:00:00Z")));
        assert!(!e.is_behind(ts("2024-06-01T00:00:00Z")));
        assert!(!e.is_behind(ts("2024-01-01T00:00:00Z")));
    }

    #[test]
    fn is_behind_true_when_no_local_timestamp() {
        let e = entry("bat", None);
        assert!(e.is_behind(ts("2000-01-01T00:00:00Z")));
    }

    #[test]
    fn install_dir_uses_parent_then_fallback() {
        let e = entry("bat", None);
        let fallback = Path::new("/fallback");
        assert_eq!(e.install_dir(fallback), Path::new("/home/u/.local/bin"));

        let mut rootless = entry("bat", None);
        rootless.install_path = PathBuf::from("bat");
        // parent of a bare filename is "" — still Some, not the fallback
        assert_eq!(rootless.install_dir(fallback), Path::new(""));
    }

    #[test]
    fn require_errors_for_unknown_tool() {
        let state = State::default();
        let err = state.require("nope").unwrap_err();
        assert!(matches!(
            err.downcast_ref::<BintoError>(),
            Some(BintoError::UnknownTool { .. })
        ));
    }

    #[test]
    fn upsert_keys_by_binary_name_and_replaces() {
        let mut state = State::default();
        state.upsert(entry("bat", None));
        assert!(state.contains("bat"));

        let updated = ToolEntry {
            etag: Some("abc".to_string()),
            ..entry("bat", None)
        };
        state.upsert(updated);
        assert_eq!(state.tools.len(), 1);
        assert_eq!(state.get("bat").unwrap().etag.as_deref(), Some("abc"));
    }

    /// Every `state.toml` written before stems existed lacks the key. Loading one must not
    /// fail — the entry simply does not know which binary of its repo it is until the next
    /// install or update rebuilds it.
    #[test]
    fn a_state_file_without_stems_still_loads() {
        let raw = r#"
[tools.bat]
repo = "sharkdp/bat"
installed_tag = "v0.24.0"
install_path = "/home/u/.local/bin/bat"
binary_name = "bat"
asset_pattern = "bat-*-x86_64-unknown-linux-gnu.tar.gz"
"#;
        let state: State = toml::from_str(raw).unwrap();
        let bat = state.get("bat").unwrap();
        assert_eq!(bat.binary_name, "bat");
        assert_eq!(bat.stem, "");
        assert!(bat.extra_files.is_empty() && !bat.no_desktop);
    }

    /// A tool with nothing besides its binary writes no `extra_files = []` noise.
    #[test]
    fn empty_desktop_fields_stay_out_of_the_file() {
        let raw = toml::to_string(&entry("bat", None)).unwrap();
        assert!(
            !raw.contains("extra_files") && !raw.contains("no_desktop"),
            "{raw}"
        );

        let mut appimage = entry("app", None);
        appimage.extra_files = vec![PathBuf::from("/data/applications/binto-app.desktop")];
        appimage.no_desktop = true;
        let back: ToolEntry = toml::from_str(&toml::to_string(&appimage).unwrap()).unwrap();
        assert_eq!(back.extra_files, appimage.extra_files);
        assert!(back.no_desktop);
    }

    fn tool_toml(name: &str, path: &Path, kind: Option<&str>) -> String {
        let kind = kind
            .map(|k| format!("kind = \"{k}\"\n"))
            .unwrap_or_default();
        format!(
            "[tools.{name}]\nrepo = \"o/{name}\"\ninstalled_tag = \"v1\"\n\
             install_path = \"{}\"\nbinary_name = \"{name}\"\nasset_pattern = \"\"\n{kind}",
            path.display()
        )
    }

    /// Entries written by binto 0.4 don't say what they are: the file does.
    #[test]
    fn an_entry_without_a_kind_is_classified_by_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::write(&app, b"\x7fELF\x02\x01\x01\0AI\x02 rest of the runtime").unwrap();
        let tool = dir.path().join("tool");
        std::fs::write(&tool, b"\x7fELF\x02\x01\x01\0\0\0\0 plain").unwrap();
        let gone = dir.path().join("gone");

        let raw = [
            tool_toml("app", &app, None),
            tool_toml("tool", &tool, None),
            tool_toml("gone", &gone, None),
        ]
        .concat();
        let state = State::parse(&raw).unwrap();
        assert_eq!(state.get("app").unwrap().kind, InstalledKind::AppImage);
        assert_eq!(state.get("tool").unwrap().kind, InstalledKind::Executable);
        assert_eq!(state.get("gone").unwrap().kind, InstalledKind::Executable);
    }

    /// Once recorded, the kind is what was installed; the file isn't read again.
    #[test]
    fn a_recorded_kind_is_kept_and_written_back() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::write(&app, b"\x7fELF\x02\x01\x01\0AI\x02 rest of the runtime").unwrap();

        let state = State::parse(&tool_toml("app", &app, Some("executable"))).unwrap();
        assert_eq!(state.get("app").unwrap().kind, InstalledKind::Executable);

        let mut appimage = entry("app", None);
        appimage.kind = InstalledKind::AppImage;
        let raw = toml::to_string(&appimage).unwrap();
        assert!(raw.contains("kind = \"appimage\""), "{raw}");
    }

    #[test]
    fn a_corrupted_state_file_says_so() {
        let err = State::parse("[tools.bat]\nrepo = 3\n").unwrap_err();
        assert!(matches!(
            err.downcast_ref::<BintoError>(),
            Some(BintoError::StateCorrupted(_))
        ));
    }

    /// The stem is the variant, `binary_name` is the filename — an alias moves one and
    /// leaves the other alone, which is what lets a repo ship several binaries.
    #[test]
    fn an_alias_renames_the_binary_without_changing_which_one_it_is() {
        let mut aliased = entry("rg", None);
        aliased.repo = "BurntSushi/ripgrep".to_string();
        aliased.stem = "ripgrep".to_string();

        let mut state = State::default();
        state.upsert(aliased);

        // Keyed by the name the user chose...
        assert!(state.contains("rg"));
        // ...while still recording which binary of the repo it actually is.
        assert_eq!(state.get("rg").unwrap().stem, "ripgrep");
    }

    #[test]
    fn touch_checked_sets_timestamp_and_ignores_missing() {
        let mut state = State::default();
        state.upsert(entry("bat", None));
        assert!(state.get("bat").unwrap().last_checked.is_none());
        state.touch_checked("bat");
        assert!(state.get("bat").unwrap().last_checked.is_some());
        // no panic for an absent tool
        state.touch_checked("ghost");
    }
}
