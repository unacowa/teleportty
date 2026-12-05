//! Colour themes: files in Ghostty's theme format, chosen by `[theme] name`
//! in the config.
//!
//! A name is looked up in these directories, in this order; the first file
//! with exactly that name wins (case sensitive):
//!
//! 1. `$XDG_CONFIG_HOME/teleportty/themes/` (`~/.config` by default)
//! 2. `$XDG_CONFIG_HOME/ghostty/themes/`
//! 3. `ghostty/themes/` under each directory of `$XDG_DATA_DIRS`
//!    (`/usr/local/share:/usr/share` by default)
//!
//! An absolute path is read as that file. The lookup does not depend on
//! `TELEPORTTY_CONFIG`.
//!
//! A Ghostty theme file is a whole Ghostty configuration file and may set
//! anything. Only the colour keys below are read here; every other line is
//! ignored, so a theme file can change colours and nothing else.
//!
//! ```text
//! palette = N=#rrggbb         N = 0..15 (16..255 are ignored)
//! background, foreground
//! cursor-color, cursor-text
//! selection-background, selection-foreground
//! ```
//!
//! A colour is 6 (or 3) hex digits, with or without `#`.

use std::path::{Path, PathBuf};

pub type Rgb = (u8, u8, u8);

#[derive(Default, Debug, PartialEq)]
pub struct Theme {
    pub palette: [Option<Rgb>; 16],
    pub background: Option<Rgb>,
    pub foreground: Option<Rgb>,
    pub cursor: Option<Rgb>,
    pub cursor_text: Option<Rgb>,
    pub selection_background: Option<Rgb>,
    pub selection_foreground: Option<Rgb>,
}

/// "#rrggbb", "rrggbb", "#rgb" or "rgb".
fn color(text: &str) -> Option<Rgb> {
    let text = text.trim();
    let hex = text.strip_prefix('#').unwrap_or(text);
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let hex: String = match hex.len() {
        3 => hex.chars().flat_map(|c| [c, c]).collect(),
        6 => hex.to_string(),
        _ => return None,
    };
    let n = u32::from_str_radix(&hex, 16).ok()?;
    Some(((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

/// The colours of a theme file, and the lines (1-based) whose colour could
/// not be read (those are skipped).
pub fn parse(text: &str) -> (Theme, Vec<usize>) {
    let mut theme = Theme::default();
    let mut bad = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        // Ghostty allows a value in double quotes
        let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
        let slot = match key.trim() {
            "palette" => {
                let Some((index, value)) = value.split_once('=') else {
                    bad.push(i + 1);
                    continue;
                };
                match index.trim().parse::<usize>() {
                    Ok(n) if n < 16 => match color(value) {
                        Some(c) => theme.palette[n] = Some(c),
                        None => bad.push(i + 1),
                    },
                    Ok(n) if n < 256 => {}
                    _ => bad.push(i + 1),
                }
                continue;
            }
            "background" => &mut theme.background,
            "foreground" => &mut theme.foreground,
            "cursor-color" => &mut theme.cursor,
            "cursor-text" => &mut theme.cursor_text,
            "selection-background" => &mut theme.selection_background,
            "selection-foreground" => &mut theme.selection_foreground,
            _ => continue,
        };
        match color(value) {
            Some(c) => *slot = Some(c),
            None => bad.push(i + 1),
        }
    }
    (theme, bad)
}

/// The directories themes are looked up in, first to last.
pub fn dirs() -> Vec<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let config = var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    let mut dirs = vec![config.join("teleportty/themes"), config.join("ghostty/themes")];
    let data = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for dir in std::env::split_paths(&data).filter(|p| p.is_absolute()) {
        let dir = dir.join("ghostty/themes");
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The file of the theme `name`: an absolute path, or a file of that name in
/// the first of `dirs` that has one.
pub fn find(name: &str, dirs: &[PathBuf]) -> Result<PathBuf, String> {
    let path = Path::new(name);
    if path.is_absolute() {
        return if path.is_file() { Ok(path.to_path_buf()) } else { Err("no such file".to_string()) };
    }
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        return Err("write a theme name, or an absolute path".to_string());
    }
    dirs.iter().map(|d| d.join(name)).find(|p| p.is_file()).ok_or_else(|| {
        format!(
            "not found in {} (see teleportty --list-themes)",
            dirs.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(", ")
        )
    })
}

/// Reads the theme `name`. The second value is the file and the lines that
/// were skipped.
pub fn load(name: &str) -> Result<(Theme, PathBuf, Vec<usize>), String> {
    let path = find(name, &dirs())?;
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (theme, bad) = parse(&text);
    Ok((theme, path, bad))
}

/// The names `[theme] name` can take: sorted, each once.
pub fn names(dirs: &[PathBuf]) -> Vec<String> {
    let mut names: Vec<String> = dirs
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flat_map(|entries| entries.flatten())
        .filter(|e| e.path().is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// WCAG relative luminance, 0 to 1.
fn luminance(c: Rgb) -> f64 {
    let f = |v: u8| {
        let v = v as f64 / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * f(c.0) + 0.7152 * f(c.1) + 0.0722 * f(c.2)
}

/// WCAG contrast ratio, 1 to 21.
pub fn contrast(a: Rgb, b: Rgb) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

impl Theme {
    /// The accent a theme gives when none is configured: its bright blue
    /// (12), else its blue (4); the first of the two that stands out against
    /// `background` (contrast of 3 or more).
    pub fn accent(&self, background: Rgb) -> Option<Rgb> {
        [self.palette[12], self.palette[4]].into_iter().flatten().find(|&c| contrast(c, background) >= 3.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRACULA: &str = "palette = 0=#21222c\npalette = 1=#ff5555\npalette = 2=#50fa7b\npalette = 3=#f1fa8c\n\
        palette = 4=#bd93f9\npalette = 5=#ff79c6\npalette = 6=#8be9fd\npalette = 7=#f8f8f2\n\
        palette = 8=#6272a4\npalette = 9=#ff6e6e\npalette = 10=#69ff94\npalette = 11=#ffffa5\n\
        palette = 12=#d6acff\npalette = 13=#ff92df\npalette = 14=#a4ffff\npalette = 15=#ffffff\n\
        background = #282a36\nforeground = #f8f8f2\ncursor-color = #f8f8f2\ncursor-text = #282a36\n\
        selection-background = #44475a\nselection-foreground = #ffffff\n";

    #[test]
    fn reads_a_theme() {
        let (t, bad) = parse(DRACULA);
        assert!(bad.is_empty());
        assert!(t.palette.iter().all(|c| c.is_some()));
        assert_eq!(t.palette[0], Some((0x21, 0x22, 0x2c)));
        assert_eq!(t.palette[15], Some((0xff, 0xff, 0xff)));
        assert_eq!(t.background, Some((0x28, 0x2a, 0x36)));
        assert_eq!(t.foreground, Some((0xf8, 0xf8, 0xf2)));
        assert_eq!(t.cursor, Some((0xf8, 0xf8, 0xf2)));
        assert_eq!(t.cursor_text, Some((0x28, 0x2a, 0x36)));
        assert_eq!(t.selection_background, Some((0x44, 0x47, 0x5a)));
        assert_eq!(t.selection_foreground, Some((0xff, 0xff, 0xff)));
    }

    #[test]
    fn accepts_the_variants() {
        let (t, bad) = parse(
            "# a comment\n\n  background=FFAA00\nforeground = \"#abc\"\npalette=3=0a0B0c\r\npalette = 4 = #010203\n",
        );
        assert!(bad.is_empty());
        assert_eq!(t.background, Some((0xff, 0xaa, 0x00)));
        assert_eq!(t.foreground, Some((0xaa, 0xbb, 0xcc)));
        assert_eq!(t.palette[3], Some((0x0a, 0x0b, 0x0c)));
        assert_eq!(t.palette[4], Some((1, 2, 3)));
    }

    #[test]
    fn ignores_everything_else() {
        let (t, bad) = parse(
            "font-size = 30\ncommand = rm -rf /\npalette = 16=#111111\npalette = 255=#222222\n\
             cursor-style = block\nbackground-opacity = 0.5\nkeybind = ctrl+a=quit\nnot a line\n",
        );
        assert!(bad.is_empty());
        assert_eq!(t, Theme::default());
    }

    #[test]
    fn skips_what_is_not_a_colour() {
        let (t, bad) = parse(
            "background = red\nforeground = #12345\npalette = 1=#gggggg\npalette = x=#000000\n\
             palette = 256=#000000\npalette = #000000\ncursor-color = cell-foreground\nselection-background = #010101\n",
        );
        assert_eq!(bad, vec![1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(t, Theme { selection_background: Some((1, 1, 1)), ..Theme::default() });
    }

    #[test]
    fn finds_by_order() {
        let base = std::env::temp_dir().join(format!("teleportty-theme-test-{}", std::process::id()));
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("One"), "").unwrap();
        std::fs::write(b.join("One"), "").unwrap();
        std::fs::write(b.join("Two"), "").unwrap();
        let dirs = vec![a.clone(), base.join("missing"), b.clone()];
        assert_eq!(find("One", &dirs), Ok(a.join("One")));
        assert_eq!(find("Two", &dirs), Ok(b.join("Two")));
        assert!(find("one", &dirs).is_err());
        assert!(find("../b/Two", &dirs).is_err());
        assert!(find("a/One", &dirs).is_err());
        assert!(find("", &dirs).is_err());
        assert_eq!(find(b.join("Two").to_str().unwrap(), &[]), Ok(b.join("Two")));
        assert!(find(base.join("nothing").to_str().unwrap(), &dirs).is_err());
        assert_eq!(names(&dirs), vec!["One".to_string(), "Two".to_string()]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn contrast_and_accent() {
        assert!((contrast((0, 0, 0), (255, 255, 255)) - 21.0).abs() < 1e-9);
        assert!((contrast((9, 9, 9), (9, 9, 9)) - 1.0).abs() < 1e-9);
        let (t, _) = parse(DRACULA);
        assert_eq!(t.accent(t.background.unwrap()), Some((0xd6, 0xac, 0xff)));
        // too close to the background: no accent from the theme
        assert_eq!(t.accent((0xd0, 0xb0, 0xf0)), None);
        // 12 too close to the background, 4 not: 4
        let (t, _) = parse("palette = 12=#729fcf\npalette = 4=#3465a4\n");
        assert_eq!(t.accent((255, 255, 255)), Some((0x34, 0x65, 0xa4)));
        let (t, _) = parse("palette = 4=#0000ff\n");
        assert_eq!(t.accent((255, 255, 255)), Some((0, 0, 255)));
        assert_eq!(Theme::default().accent((0, 0, 0)), None);
    }

    /// Every theme file of an installed Ghostty, when there is one. A report,
    /// not a check (the files are not ours): run with
    /// `cargo test -- --nocapture` to see it.
    #[test]
    fn reads_the_installed_ghostty_themes() {
        let Ok(entries) = std::fs::read_dir("/usr/share/ghostty/themes") else { return };
        let (mut files, mut full, mut with_bad) = (0, 0, Vec::new());
        for path in entries.flatten().map(|e| e.path()).filter(|p| p.is_file()) {
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let (t, bad) = parse(&text);
            files += 1;
            if t.palette.iter().all(|c| c.is_some()) && t.background.is_some() && t.foreground.is_some() {
                full += 1;
            }
            for line in bad {
                with_bad.push(format!("{}:{line}: {}", path.display(), text.lines().nth(line - 1).unwrap_or("")));
            }
        }
        println!("ghostty themes: {files} files, {full} complete, {} unreadable lines", with_bad.len());
        for line in &with_bad {
            println!("  {line}");
        }
    }
}
