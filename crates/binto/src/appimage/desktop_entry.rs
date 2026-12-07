//! Rewriting an AppImage's `.desktop` file so it launches the installed copy.
//!
//! Inside the image, `Exec=` names the app relative to the AppDir and `Icon=` names an icon
//! the host has never heard of. Both are pointed at what binto installed. Everything else —
//! names in every language, categories, MIME types, comments — is kept line for line.
//!
//! Format: <https://specifications.freedesktop.org/desktop-entry-spec/latest/>.

const ENTRY_GROUP: &str = "[Desktop Entry]";

/// Keys binto sets itself in `[Desktop Entry]`; the packager's versions are dropped.
const REPLACED_KEYS: &[&str] = &["TryExec", "X-AppImage-Version", "X-Binto-Repo"];

/// What to point the entry at.
pub struct Rewrite<'a> {
    /// The installed AppImage.
    pub exec: &'a str,
    /// The installed icon. `None` keeps the packager's `Icon=`, which the host's icon theme
    /// may still resolve.
    pub icon: Option<&'a str>,
    pub version: &'a str,
    pub repo: &'a str,
}

/// The entry rewritten for the installed AppImage, or `None` when it must not be integrated:
/// there's no `[Desktop Entry]` group, or the packager set `X-AppImage-Integrate=false`.
pub fn rewrite(src: &str, to: &Rewrite) -> Option<String> {
    let mut out = Vec::new();
    let mut group = Group::Other;
    let mut saw_entry = false;

    for line in src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            group = Group::of(trimmed);
            out.push(line.to_string());
            if group == Group::Entry && !saw_entry {
                saw_entry = true;
                out.push(format!("TryExec={}", escape_value(to.exec)));
                if let Some(icon) = to.icon {
                    out.push(format!("Icon={}", escape_value(icon)));
                }
                out.push(format!("X-AppImage-Version={}", escape_value(to.version)));
                out.push(format!("X-Binto-Repo={}", escape_value(to.repo)));
            }
            continue;
        }

        let Some((key, value)) = trimmed.split_once('=') else {
            out.push(line.to_string());
            continue;
        };
        let (key, value) = (key.trim_end(), value.trim_start());

        match group {
            Group::Entry => {
                if key == "X-AppImage-Integrate" && value.eq_ignore_ascii_case("false") {
                    return None;
                }
                let is_icon = key == "Icon" || key.starts_with("Icon[");
                // No D-Bus service file is installed, so activation would fail to launch.
                let dbus = key == "DBusActivatable";
                if REPLACED_KEYS.contains(&key) || dbus || (is_icon && to.icon.is_some()) {
                    continue;
                }
                if key == "Exec" {
                    out.push(format!("Exec={}", rewrite_exec(value, to.exec)));
                    continue;
                }
            }
            Group::Action if key == "Exec" => {
                out.push(format!("Exec={}", rewrite_exec(value, to.exec)));
                continue;
            }
            _ => {}
        }
        out.push(line.to_string());
    }

    saw_entry.then(|| {
        let mut text = out.join("\n");
        text.push('\n');
        text
    })
}

/// The `Icon=` of the `[Desktop Entry]` group, unescaped enough to look up a file name.
pub fn icon_name(src: &str) -> Option<String> {
    let mut group = Group::Other;
    for line in src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            group = Group::of(trimmed);
        } else if group == Group::Entry
            && let Some((key, value)) = trimmed.split_once('=')
            && key.trim_end() == "Icon"
        {
            let value = value.trim();
            return (!value.is_empty()).then(|| value.to_string());
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Entry,
    /// `[Desktop Action <name>]`: a launcher's right-click actions, each with its own `Exec`.
    Action,
    Other,
}

impl Group {
    fn of(header: &str) -> Self {
        if header == ENTRY_GROUP {
            Group::Entry
        } else if header.starts_with("[Desktop Action ") {
            Group::Action
        } else {
            Group::Other
        }
    }
}

/// `value` with its program swapped for `exec`, the arguments (`%F`, flags) kept as written.
///
/// Two escaping layers apply: the file's string escapes (`\\` is one backslash), then Exec
/// quoting inside `"…"` (a backslash escapes the next character). So the string layer is
/// undone first, remembering where each character sits in `value`, to find the program's end.
fn rewrite_exec(value: &str, exec: &str) -> String {
    // (character after string unescaping, its start and end in `value`)
    let mut chars: Vec<(char, usize, usize)> = Vec::new();
    let mut raw = value.char_indices().peekable();
    while let Some((start, c)) = raw.next() {
        if c == '\\'
            && let Some((at, next)) = raw.next()
        {
            let real = match next {
                's' => ' ',
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                other => other,
            };
            chars.push((real, start, at + next.len_utf8()));
        } else {
            chars.push((c, start, start + c.len_utf8()));
        }
    }

    let rest_at = if chars.first().is_some_and(|c| c.0 == '"') {
        // A quoted program ends at the first quote not escaped by a backslash.
        let mut i = 1;
        let mut end = value.len();
        while i < chars.len() {
            match chars[i].0 {
                '\\' => i += 2,
                '"' => {
                    end = chars[i].2;
                    break;
                }
                _ => i += 1,
            }
        }
        end
    } else {
        chars
            .iter()
            .find(|c| c.0 == ' ' || c.0 == '\t')
            .map_or(value.len(), |c| c.1)
    };
    format!("{}{}", quote_program(exec), &value[rest_at..])
}

/// `path` as the program of an `Exec=` value: quoted when it holds a reserved character,
/// with the quoting escapes doubled for the file's own string escaping, and `%` doubled so
/// it isn't read as a field code.
fn quote_program(path: &str) -> String {
    const RESERVED: &str = " \t\n\"'\\><~|&;$*?#()`";
    let path = path.replace('%', "%%");
    if !path.chars().any(|c| RESERVED.contains(c)) {
        return path;
    }
    let mut out = String::from("\"");
    for c in path.chars() {
        match c {
            // `\"` once quoted, then `\` doubled by the string escaping.
            '"' | '`' | '$' => {
                out.push_str("\\\\");
                out.push(c);
            }
            '\\' => out.push_str("\\\\\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `s` as a plain string value: backslashes and control characters escaped.
fn escape_value(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
        .replace('\r', "\\r")
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXEC: &str = "/home/u/.local/share/binto/bin/app";

    fn to(icon: Option<&'static str>) -> Rewrite<'static> {
        Rewrite {
            exec: EXEC,
            icon,
            version: "v1.2.3",
            repo: "owner/app",
        }
    }

    fn line_of<'a>(text: &'a str, key: &str) -> Vec<&'a str> {
        text.lines()
            .filter(|l| l.starts_with(&format!("{key}=")))
            .collect()
    }

    #[test]
    fn exec_points_at_the_installed_appimage_and_keeps_its_arguments() {
        let src = "[Desktop Entry]\nName=App\nExec=AppRun --new-window %U\n";
        let out = rewrite(src, &to(None)).unwrap();
        assert_eq!(
            line_of(&out, "Exec"),
            [format!("Exec={EXEC} --new-window %U")]
        );
        assert_eq!(line_of(&out, "TryExec"), [format!("TryExec={EXEC}")]);
        assert_eq!(
            line_of(&out, "X-AppImage-Version"),
            ["X-AppImage-Version=v1.2.3"]
        );
        assert_eq!(line_of(&out, "X-Binto-Repo"), ["X-Binto-Repo=owner/app"]);
    }

    #[test]
    fn a_quoted_program_is_replaced_whole() {
        // A quote inside a quoted program is `\\"` in the file: both escaping layers.
        assert_eq!(
            rewrite_exec(r#""usr/bin/my \\"app\\"" %f"#, "/bin/x"),
            "/bin/x %f"
        );
        assert_eq!(
            rewrite_exec(r#""/opt/a b/app" --x"#, "/bin/x"),
            "/bin/x --x"
        );
        assert_eq!(rewrite_exec("app", "/bin/x"), "/bin/x");
        assert_eq!(rewrite_exec("app\\s%U", "/bin/x"), "/bin/x\\s%U");
    }

    /// What binto writes, it can read back: an entry rewritten twice stays correct.
    #[test]
    fn quoting_and_parsing_agree() {
        for path in [r#"/a "b"/c"#, "/a $b/c", r"/a\b c/d", "/plain/app"] {
            let value = format!("{} %f", quote_program(path));
            assert_eq!(rewrite_exec(&value, "/bin/x"), "/bin/x %f", "{value}");
        }
    }

    #[test]
    fn an_install_path_with_spaces_is_quoted() {
        assert_eq!(quote_program("/home/a b/app"), "\"/home/a b/app\"");
        assert_eq!(quote_program("/opt/100%/app"), "/opt/100%%/app");
        assert_eq!(quote_program("/a $b/app"), r#""/a \\$b/app""#);
    }

    #[test]
    fn the_icon_is_replaced_with_the_installed_one() {
        let src = "[Desktop Entry]\nIcon=org.app\nIcon[de]=org.app-de\nName=App\nExec=app\n";
        let out = rewrite(src, &to(Some("/icons/app.png"))).unwrap();
        assert_eq!(line_of(&out, "Icon"), ["Icon=/icons/app.png"]);
        assert!(!out.contains("Icon[de]"));
    }

    #[test]
    fn without_an_installed_icon_the_packagers_icon_stays() {
        let src = "[Desktop Entry]\nIcon=org.app\nExec=app\n";
        let out = rewrite(src, &to(None)).unwrap();
        assert_eq!(line_of(&out, "Icon"), ["Icon=org.app"]);
    }

    #[test]
    fn action_execs_are_rewritten_and_other_groups_left_alone() {
        let src = "[Desktop Entry]\nExec=app %F\nActions=new;\n\n\
                   [Desktop Action new]\nName=New\nExec=app --new\n\n\
                   [X-Other]\nExec=leave-me\n";
        let out = rewrite(src, &to(None)).unwrap();
        assert_eq!(
            line_of(&out, "Exec"),
            [
                format!("Exec={EXEC} %F"),
                format!("Exec={EXEC} --new"),
                "Exec=leave-me".to_string()
            ]
        );
    }

    #[test]
    fn packager_keys_binto_owns_are_dropped() {
        let src = "[Desktop Entry]\nTryExec=app\nX-AppImage-Version=0.1\n\
                   DBusActivatable=true\nExec=app\n";
        let out = rewrite(src, &to(None)).unwrap();
        assert_eq!(line_of(&out, "TryExec").len(), 1);
        assert_eq!(
            line_of(&out, "X-AppImage-Version"),
            ["X-AppImage-Version=v1.2.3"]
        );
        assert!(!out.contains("DBusActivatable"));
    }

    #[test]
    fn comments_and_translations_survive() {
        let src = "# packaged by someone\n[Desktop Entry]\nName=App\nName[fr]=Appli\n\
                   Categories=Graphics;\nExec=app\n";
        let out = rewrite(src, &to(None)).unwrap();
        for kept in [
            "# packaged by someone",
            "Name[fr]=Appli",
            "Categories=Graphics;",
        ] {
            assert!(out.lines().any(|l| l == kept), "{kept} in {out}");
        }
    }

    #[test]
    fn an_appimage_opting_out_of_integration_gets_none() {
        let src = "[Desktop Entry]\nExec=app\nX-AppImage-Integrate=false\n";
        assert!(rewrite(src, &to(None)).is_none());
        assert!(rewrite("[Something]\nExec=x\n", &to(None)).is_none());
    }

    #[test]
    fn icon_name_reads_the_main_group_only() {
        let src = "[Desktop Action a]\nIcon=nope\n[Desktop Entry]\nIcon = org.app \n";
        assert_eq!(icon_name(src).as_deref(), Some("org.app"));
        assert_eq!(icon_name("[Desktop Entry]\nIcon=\n"), None);
    }
}
