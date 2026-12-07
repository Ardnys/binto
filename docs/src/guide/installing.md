# Installing tools

```sh
binto install BurntSushi/ripgrep
binto i https://github.com/cli/cli      # `i` is short for `install`
binto i sharkdp/fd --prerelease         # include pre-releases in the list
binto i sharkdp/bat -t v0.24.0          # install (and pin) an exact release
binto i junegunn/fzf --to ~/bin         # install into another directory
binto i sharkdp/fd -a fdfind            # install under another name
binto i sharkdp/fd -y                   # no questions: latest release, best asset
```

The repository can be written as `owner/repo` or as any `github.com` URL, with or without the
scheme. Anything after the repository in the URL is ignored.

## What happens

1. binto lists the repository's releases for you to pick from. With `-t` it takes that tag;
   with `-y` it takes the latest release.
2. It picks the asset built for your machine. When the release leaves a real choice, it asks.
   See [How binto picks an asset](../concepts/asset-selection.md).
3. It downloads the asset and verifies it against the release's checksum file, when the
   release publishes one.
4. It extracts the binary, installs it into the install directory, and records the tool in
   its state and in the [manifest](manifest.md).

If a binary of the same name that binto doesn't manage is already on your `PATH`, binto asks
before installing over it.

## What the tool is called

A tool is installed, and tracked, under the name of the binary itself:

1. the name of the executable inside the archive, so `BurntSushi/ripgrep` installs `rg` and
   `cli/cli` installs `gh`;
2. for an asset that is the binary itself, the asset's name without its version, platform
   and extension, so `jq-linux-amd64` installs `jq`;
3. only when neither says anything, the repository's name.

`--alias` overrides all of these. If another tool binto manages already has the name, the
install stops and asks you to pick an alias.

## Options

**`-t, --tag <TAG>`** installs that exact release and pins the tool to it. A pinned tool is
left alone by `binto update`; see [Updating and pinning](updating.md). Running
`binto install <repo> -t <other-tag>` on a tool binto already manages moves it to that tag in
place.

**`-a, --alias <NAME>`** installs the binary under `NAME` instead of its own name.
`binto install sharkdp/fd -a fdfind` installs `fdfind`. The alias is the name binto tracks the
tool by (`binto update fdfind`, `binto remove fdfind`), and it's recorded in the manifest so
`binto sync` reproduces it. The binary inside the archive is still found as usual; only the
installed file is renamed.

**`--to <PATH>`** installs into `PATH` instead of the configured
[`install_dir`](../reference/configuration.md). A leading `~` is expanded. Later updates
reinstall the tool in the same place. This choice belongs to this machine and isn't written to
the manifest.

**`--prerelease`** includes pre-releases in the release list. Set
[`include_prereleases`](../reference/configuration.md) to make that the default.

**`--appimage`** installs the release's AppImage even when an archive or plain binary would
normally win. It's an error if the release has no AppImage for your platform. Updates then stay
on the AppImage. See [AppImages](#appimages).

**`--no-desktop`** skips the application-menu entry for an AppImage. binto records the choice in
the [manifest](manifest.md) as `no_desktop = true`, so updates, and `binto sync` on another
machine, skip it too. To get the entry back, delete `no_desktop` from the tool's manifest entry.
The entry comes back the next time binto installs the tool: when `binto update` finds a newer
release, or when `binto sync` installs it on a machine that doesn't have it yet.

**`-y, --yes`** never asks: binto takes the latest release (unless `-t` is given), the best
asset, and installs over an unmanaged binary of the same name.

## AppImages

An archive or plain binary is preferred over an AppImage; binto picks the AppImage when it's the
only fit for your machine, or when you pass `--appimage`
(see [How binto picks an asset](../concepts/asset-selection.md)). A tool installed as an
AppImage stays an AppImage when updated. In the [manifest](manifest.md) it's recorded as
`{ appimage = true }`, so `binto sync` on another machine picks the AppImage again.

### Application menu entry

When binto installs an AppImage it also adds it to your application menu. The app's own
`.desktop` entry is copied to `~/.local/share/applications/binto-<name>.desktop`, rewritten so
it launches the installed file, and the app's icon is copied to
`~/.local/share/binto/icons/<name>.png` (or `.svg` / `.svgz`). Launchers pick the entry up
without logging out. If the entry declares MIME types, binto also runs `update-desktop-database`
(best effort) so "Open with" knows about the app. Both paths follow `XDG_DATA_HOME`.

Nothing is executed to do this: binto reads the AppImage's contents directly. Updates refresh
the entry and icon, and `binto remove`, `binto sync --prune` and `binto uninstall` delete them
along with the tool.

To turn the menu entry off for one tool use `--no-desktop`; to turn it off everywhere set
[`desktop_integration = false`](../reference/configuration.md) (this isn't remembered per tool).
Changing the setting applies the next time binto installs each tool, so entries already in the
menu stay until that tool's next update to a newer release.

binto also follows the AppImage opt-outs and skips the entry when:

- `$XDG_DATA_HOME/appimagekit/no_desktopintegration`, `/usr/share/appimagekit/no_desktopintegration`
  or `/etc/appimagekit/no_desktopintegration` exists;
- `appimaged` is running;
- the app's desktop file says `X-AppImage-Integrate=false`.

### Requirements

AppImages need FUSE to run. If neither `fusermount3` nor `fusermount` is on your `PATH`, binto
warns and suggests installing your distribution's `fuse3` package, or running the app with
`APPIMAGE_EXTRACT_AND_RUN=1`.

AppImage delta-update metadata (`.zsync` files) is never installed.

## Repositories with several binaries

Some releases ship more than one tool, like `ozwaldorf/lutgen-rs` with `lutgen-cli` and
`lutgen-studio`. Installing such a repository asks which one you want. Run the same
`binto install` again to add another: binto offers only the binaries you don't have yet. Each
one is tracked, pinned and updated on its own.
