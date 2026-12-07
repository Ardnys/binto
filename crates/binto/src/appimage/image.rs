//! Reading an AppImage without running it.
//!
//! A type 2 AppImage is an ELF runtime with a SquashFS image appended. The image starts where
//! the ELF file "ends" — right after its section header table — and holds the AppDir: a
//! `.desktop` file and an icon at its root, the app itself under `usr/`. Reading it in-process
//! means never executing untrusted code (`--appimage-extract` would).
//!
//! The image is untrusted input: symlinks are resolved inside it only, with a hop limit, and
//! every read is size-capped.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use backhand::{FilesystemReader, InnerNode, Node, SquashfsFileReader};

use super::desktop_entry;

const MAX_DESKTOP_BYTES: usize = 64 * 1024;
const MAX_ICON_BYTES: usize = 4 * 1024 * 1024;
const MAX_LINK_HOPS: usize = 8;

/// The AppImage format generation, from the magic at byte 8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// ISO 9660 image. Obsolete; installed as a plain binary, never integrated.
    Type1,
    /// ELF runtime plus SquashFS. Every AppImage built in the last several years.
    Type2,
}

/// What `path` is, read off its first bytes. The magic decides, not the extension: releases
/// spell it `.AppImage`, `.appimage`, or not at all.
pub fn kind(path: &Path) -> Option<Kind> {
    let mut head = [0u8; 11];
    File::open(path).ok()?.read_exact(&mut head).ok()?;
    kind_of(&head)
}

fn kind_of(head: &[u8]) -> Option<Kind> {
    if head.len() < 11 || &head[..4] != b"\x7fELF" {
        return None;
    }
    match &head[8..11] {
        b"AI\x01" => Some(Kind::Type1),
        b"AI\x02" => Some(Kind::Type2),
        _ => None,
    }
}

/// The byte offset of the SquashFS image: the end of the ELF section header table,
/// `e_shoff + e_shentsize * e_shnum`. Handles 32- and 64-bit, either endianness, so i686
/// and armhf AppImages read the same as x86_64 ones.
fn squashfs_offset(header: &[u8]) -> Result<u64> {
    ensure!(header.len() >= 52, "file too short for an ELF header");
    ensure!(&header[..4] == b"\x7fELF", "not an ELF file");
    let big_endian = match header[5] {
        1 => false,
        2 => true,
        other => bail!("unknown ELF byte order {other}"),
    };
    let int = |at: usize, len: usize| -> u64 {
        let bytes = &header[at..at + len];
        let fold = |acc: u64, b: &u8| (acc << 8) | u64::from(*b);
        if big_endian {
            bytes.iter().fold(0, fold)
        } else {
            bytes.iter().rev().fold(0, fold)
        }
    };
    let (shoff, shentsize, shnum) = match header[4] {
        1 => (int(0x20, 4), int(0x2E, 2), int(0x30, 2)),
        2 => {
            ensure!(header.len() >= 64, "file too short for an ELF64 header");
            (int(0x28, 8), int(0x3A, 2), int(0x3C, 2))
        }
        other => bail!("unknown ELF class {other}"),
    };
    shentsize
        .checked_mul(shnum)
        .and_then(|table| table.checked_add(shoff))
        .context("ELF section header table overflows")
}

/// An icon pulled out of an AppImage, with its format sniffed from its bytes.
#[derive(Debug)]
pub struct Icon {
    pub bytes: Vec<u8>,
    pub format: IconFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconFormat {
    Png,
    Svg,
    /// Gzipped SVG.
    Svgz,
}

impl IconFormat {
    pub fn extension(self) -> &'static str {
        match self {
            IconFormat::Png => "png",
            IconFormat::Svg => "svg",
            IconFormat::Svgz => "svgz",
        }
    }

    fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Some(IconFormat::Png);
        }
        if bytes.starts_with(&[0x1f, 0x8b]) {
            return Some(IconFormat::Svgz);
        }
        // Past any XML declaration, comment ("Created with Inkscape") or doctype, the root
        // element comes early.
        let head = &bytes[..bytes.len().min(1024)];
        head.windows(4)
            .any(|w| w == b"<svg")
            .then_some(IconFormat::Svg)
    }
}

/// What desktop integration needs from an AppImage.
#[derive(Debug)]
pub struct Contents {
    /// The `.desktop` file from the image root, as written by the app's packager.
    pub desktop: String,
    pub icon: Option<Icon>,
}

/// Read the desktop file and best icon out of the type 2 AppImage at `path`. When the root
/// holds several desktop files, the one named `<preferred>.desktop` wins, else the first.
pub fn read_contents(path: &Path, preferred: &str) -> Result<Contents> {
    let mut file =
        File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut header = [0u8; 64];
    file.read_exact(&mut header)
        .context("file too short to be an AppImage")?;
    let offset = squashfs_offset(&header)?;

    let fs = FilesystemReader::from_reader_with_offset(BufReader::new(file), offset)
        .map_err(|e| anyhow!("failed to read the AppImage's filesystem: {e}"))?;
    let image = Image::new(&fs);

    let desktop_path = image
        .desktop_file(preferred)
        .context("the AppImage has no .desktop file at its root")?;
    let desktop = image.read(&desktop_path, MAX_DESKTOP_BYTES)?;
    let desktop = String::from_utf8(desktop).context("the AppImage's .desktop file isn't UTF-8")?;

    let icon = desktop_entry::icon_name(&desktop)
        .and_then(|name| image.icon(&name))
        .or_else(|| image.icon_at(Path::new(".DirIcon")));

    Ok(Contents { desktop, icon })
}

/// The image's nodes by path, relative to its root (`usr/share/...`, no leading `/`).
struct Image<'a, 'b> {
    fs: &'a FilesystemReader<'b>,
    nodes: HashMap<PathBuf, &'a Node<SquashfsFileReader>>,
}

impl<'a, 'b> Image<'a, 'b> {
    fn new(fs: &'a FilesystemReader<'b>) -> Self {
        let nodes = fs
            .files()
            .map(|node| {
                let rel = node.fullpath.strip_prefix("/").unwrap_or(&node.fullpath);
                (rel.to_path_buf(), node)
            })
            .collect();
        Self { fs, nodes }
    }

    /// The root-level `.desktop` file to use.
    fn desktop_file(&self, preferred: &str) -> Option<PathBuf> {
        let mut found: Vec<&PathBuf> = self
            .nodes
            .keys()
            .filter(|p| p.components().count() == 1)
            .filter(|p| p.extension().is_some_and(|e| e == "desktop"))
            .collect();
        found.sort();
        let wanted = format!("{preferred}.desktop");
        found
            .iter()
            .find(|p| p.as_os_str() == wanted.as_str())
            .or(found.first())
            .map(|p| (*p).clone())
    }

    /// The best icon called `name`: scalable, then the largest themed PNG, then one at the
    /// root. Candidates that fail to read are skipped, not fatal.
    fn icon(&self, name: &str) -> Option<Icon> {
        // `Icon=` may be a path or carry an extension; inside an AppImage only the bare name
        // means anything. Not `file_stem`: names are often reverse-DNS (`org.kde.digikam`).
        let name = Path::new(name).file_name()?.to_str()?;
        let name = [".png", ".svg", ".svgz", ".xpm"]
            .iter()
            .find_map(|ext| name.strip_suffix(ext))
            .unwrap_or(name);
        let hicolor = Path::new("usr/share/icons/hicolor");

        let mut candidates = vec![
            hicolor.join(format!("scalable/apps/{name}.svg")),
            hicolor.join(format!("scalable/apps/{name}.svgz")),
        ];
        let png = format!("{name}.png");
        let mut sized: Vec<(u32, PathBuf)> = self
            .nodes
            .keys()
            .filter(|p| p.file_name().is_some_and(|f| f == png.as_str()))
            .filter_map(|p| {
                let rest = p.strip_prefix(hicolor).ok()?;
                let mut parts = rest.components().map(Component::as_os_str);
                let size = parts.next()?.to_str()?;
                (parts.next()? == "apps").then_some(())?;
                let (w, h) = size.split_once('x')?;
                (w == h).then_some(())?;
                Some((w.parse().ok()?, p.clone()))
            })
            .collect();
        sized.sort_by_key(|a| std::cmp::Reverse(a.0));
        candidates.extend(sized.into_iter().map(|(_, p)| p));
        candidates.extend(["svg", "png", "svgz"].map(|ext| PathBuf::from(format!("{name}.{ext}"))));

        candidates.iter().find_map(|p| self.icon_at(p))
    }

    fn icon_at(&self, path: &Path) -> Option<Icon> {
        let bytes = self.read(path, MAX_ICON_BYTES).ok()?;
        let format = IconFormat::sniff(&bytes)?;
        Some(Icon { bytes, format })
    }

    /// The contents of the file at `path`, following symlinks inside the image.
    fn read(&self, path: &Path, cap: usize) -> Result<Vec<u8>> {
        let file = self.resolve(path)?;
        let len = file.file_len();
        ensure!(len <= cap, "{} is too large ({len} bytes)", path.display());
        let mut bytes = Vec::with_capacity(len);
        self.fs
            .file(file)
            .reader()
            .take(cap as u64)
            .read_to_end(&mut bytes)
            .with_context(|| format!("failed to read {} from the AppImage", path.display()))?;
        Ok(bytes)
    }

    /// The regular file `path` names, after at most [`MAX_LINK_HOPS`] symlinks.
    fn resolve(&self, path: &Path) -> Result<&'a SquashfsFileReader> {
        let mut current = path.to_path_buf();
        for _ in 0..=MAX_LINK_HOPS {
            let node = self
                .nodes
                .get(&current)
                .with_context(|| format!("{} is not in the AppImage", current.display()))?;
            match &node.inner {
                InnerNode::File(file) => return Ok(file),
                InnerNode::Symlink(link) => {
                    let base = current.parent().unwrap_or(Path::new(""));
                    current = join_inside(base, &link.link)?;
                }
                _ => bail!("{} is not a file", current.display()),
            }
        }
        bail!("too many symlinks resolving {}", path.display())
    }
}

/// `link` taken relative to `base`, normalised, and refused if it leaves the image. An
/// absolute target would mean the host's filesystem once mounted, so it is refused too.
fn join_inside(base: &Path, link: &Path) -> Result<PathBuf> {
    ensure!(
        !link.has_root(),
        "symlink to {} points outside the AppImage",
        link.display()
    );
    let mut out = PathBuf::new();
    for part in base.components().chain(link.components()) {
        match part {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::ParentDir => {
                ensure!(
                    out.pop(),
                    "symlink to {} points outside the AppImage",
                    link.display()
                );
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("symlink to {} points outside the AppImage", link.display())
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{Cursor, Write};

    use backhand::{FilesystemWriter, NodeHeader};

    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n-small";
    const BIG_PNG: &[u8] = b"\x89PNG\r\n\x1a\n-big";
    const SVG: &[u8] = b"<?xml version=\"1.0\"?><svg/>";

    /// A 64-byte ELF64 LE header carrying the type 2 magic, with no section headers, so the
    /// SquashFS image starts right after it.
    fn elf_header() -> Vec<u8> {
        let mut h = vec![0u8; 64];
        h[..4].copy_from_slice(b"\x7fELF");
        h[4] = 2; // ELFCLASS64
        h[5] = 1; // little endian
        h[8..11].copy_from_slice(b"AI\x02");
        h[0x28..0x30].copy_from_slice(&64u64.to_le_bytes()); // e_shoff
        h[0x3A..0x3C].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
        // e_shnum stays 0
        h
    }

    pub enum Entry<'a> {
        File(&'a str, &'a [u8]),
        Link(&'a str, &'a str),
    }

    /// Write a fake AppImage holding `entries` to `path`.
    pub fn write_appimage(path: &Path, entries: &[Entry]) {
        let header = NodeHeader::new(0o755, 0, 0, 0);
        let mut fs = FilesystemWriter::default();
        for entry in entries {
            let name = match entry {
                Entry::File(name, _) | Entry::Link(name, _) => *name,
            };
            if let Some(parent) = Path::new(name).parent()
                && !parent.as_os_str().is_empty()
            {
                fs.push_dir_all(parent, header).unwrap();
            }
            match entry {
                Entry::File(name, bytes) => fs.push_file(Cursor::new(*bytes), name, header),
                Entry::Link(name, target) => fs.push_symlink(target, name, header),
            }
            .unwrap();
        }
        let mut image = Cursor::new(Vec::new());
        fs.write(&mut image).unwrap();

        let mut out = File::create(path).unwrap();
        out.write_all(&elf_header()).unwrap();
        out.write_all(image.get_ref()).unwrap();
    }

    fn desktop(icon: &str) -> String {
        format!("[Desktop Entry]\nType=Application\nName=App\nExec=app %F\nIcon={icon}\n")
    }

    #[test]
    fn the_magic_tells_the_appimage_type() {
        let mut head = elf_header();
        assert_eq!(kind_of(&head), Some(Kind::Type2));
        head[10] = 1;
        assert_eq!(kind_of(&head), Some(Kind::Type1));
        head[8..11].copy_from_slice(&[0, 0, 0]);
        assert_eq!(kind_of(&head), None, "a plain ELF binary");
        assert_eq!(kind_of(b"#!/bin/shAI\x02"), None, "not ELF");
    }

    #[test]
    fn the_image_starts_after_the_section_header_table() {
        let mut h = elf_header();
        h[0x28..0x30].copy_from_slice(&943_352u64.to_le_bytes());
        h[0x3C..0x3E].copy_from_slice(&20u16.to_le_bytes());
        assert_eq!(squashfs_offset(&h).unwrap(), 943_352 + 64 * 20);
    }

    #[test]
    fn elf32_and_big_endian_headers_are_read_too() {
        let mut h = vec![0u8; 52];
        h[..4].copy_from_slice(b"\x7fELF");
        h[4] = 1; // ELFCLASS32
        h[5] = 2; // big endian
        h[0x20..0x24].copy_from_slice(&1000u32.to_be_bytes());
        h[0x2E..0x30].copy_from_slice(&40u16.to_be_bytes());
        h[0x30..0x32].copy_from_slice(&3u16.to_be_bytes());
        assert_eq!(squashfs_offset(&h).unwrap(), 1120);
    }

    #[test]
    fn symlinks_resolve_inside_the_image_only() {
        let base = Path::new("usr/share");
        assert_eq!(
            join_inside(base, Path::new("../lib/./x")).unwrap(),
            Path::new("usr/lib/x")
        );
        assert!(join_inside(base, Path::new("../../../etc/passwd")).is_err());
        assert!(join_inside(base, Path::new("/etc/passwd")).is_err());
    }

    #[test]
    fn icons_are_told_apart_by_their_bytes() {
        assert_eq!(IconFormat::sniff(PNG), Some(IconFormat::Png));
        assert_eq!(IconFormat::sniff(SVG), Some(IconFormat::Svg));
        assert_eq!(
            IconFormat::sniff(b"\xEF\xBB\xBF\n  <svg/>"),
            Some(IconFormat::Svg)
        );
        assert_eq!(
            IconFormat::sniff(b"<!-- Created with Inkscape -->\n<!DOCTYPE svg>\n<svg/>"),
            Some(IconFormat::Svg)
        );
        assert_eq!(IconFormat::sniff(&[0x1f, 0x8b, 8]), Some(IconFormat::Svgz));
        assert_eq!(IconFormat::sniff(b"GIF89a"), None);
    }

    #[test]
    fn the_desktop_file_and_largest_themed_icon_are_found_through_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.AppImage");
        let entry = desktop("org.app");
        write_appimage(
            &path,
            &[
                Entry::File("usr/share/applications/org.app.desktop", entry.as_bytes()),
                Entry::Link("org.app.desktop", "usr/share/applications/org.app.desktop"),
                Entry::File("usr/share/icons/hicolor/48x48/apps/org.app.png", PNG),
                Entry::File("usr/share/icons/hicolor/256x256/apps/org.app.png", BIG_PNG),
                Entry::Link(".DirIcon", "usr/share/icons/hicolor/48x48/apps/org.app.png"),
            ],
        );

        assert_eq!(kind(&path), Some(Kind::Type2));
        let contents = read_contents(&path, "app").unwrap();
        assert_eq!(contents.desktop, entry);
        let icon = contents.icon.unwrap();
        assert_eq!(icon.format, IconFormat::Png);
        assert_eq!(icon.bytes, BIG_PNG);
    }

    #[test]
    fn a_scalable_icon_beats_any_png() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.AppImage");
        write_appimage(
            &path,
            &[
                Entry::File("app.desktop", desktop("app").as_bytes()),
                Entry::File("usr/share/icons/hicolor/512x512/apps/app.png", BIG_PNG),
                Entry::File("usr/share/icons/hicolor/scalable/apps/app.svg", SVG),
            ],
        );
        let icon = read_contents(&path, "app").unwrap().icon.unwrap();
        assert_eq!(icon.format, IconFormat::Svg);
    }

    #[test]
    fn dir_icon_is_the_fallback_when_the_named_icon_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.AppImage");
        write_appimage(
            &path,
            &[
                Entry::File("app.desktop", desktop("nowhere").as_bytes()),
                Entry::File(".DirIcon", PNG),
            ],
        );
        let icon = read_contents(&path, "app").unwrap().icon.unwrap();
        assert_eq!(icon.bytes, PNG);
    }

    #[test]
    fn a_symlink_loop_gives_no_icon_rather_than_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.AppImage");
        write_appimage(
            &path,
            &[
                Entry::File("app.desktop", desktop("app").as_bytes()),
                Entry::Link("app.png", "loop.png"),
                Entry::Link("loop.png", "app.png"),
                Entry::Link(".DirIcon", "../outside.png"),
            ],
        );
        assert!(read_contents(&path, "app").unwrap().icon.is_none());
    }

    #[test]
    fn the_desktop_file_named_like_the_tool_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.AppImage");
        write_appimage(
            &path,
            &[
                Entry::File("a-helper.desktop", desktop("helper").as_bytes()),
                Entry::File("tool.desktop", desktop("tool").as_bytes()),
            ],
        );
        assert!(
            read_contents(&path, "tool")
                .unwrap()
                .desktop
                .contains("Icon=tool")
        );
        assert!(
            read_contents(&path, "other")
                .unwrap()
                .desktop
                .contains("Icon=helper")
        );
    }

    #[test]
    fn an_appimage_without_a_desktop_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.AppImage");
        write_appimage(&path, &[Entry::File("AppRun", b"#!/bin/sh")]);
        let err = read_contents(&path, "app").unwrap_err();
        assert!(err.to_string().contains("no .desktop file"), "{err}");
    }
}
