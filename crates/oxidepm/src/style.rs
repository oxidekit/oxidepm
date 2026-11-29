//! How human output looks: colour, weight and glyphs, decided once per stream.
//!
//! Two modes. *Plain* is for pipes, files, `NO_COLOR`, `CLICOLOR=0` and `TERM=dumb`: no escape
//! sequence is ever written, and the text is the same on every machine (the locale is not even
//! read). *Styled* is for a terminal: the 16 ANSI colours by default, so the terminal's own theme
//! picks the shades, or the brand palette in RGB when the terminal says it has truecolour.
//!
//! `--json` output never comes through here.

use std::io::IsTerminal;
use std::sync::OnceLock;

/// How much colour a stream takes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Depth {
    /// No escape sequences at all.
    Plain,
    /// The 16 ANSI colours plus bold and faint.
    Ansi16,
    /// 24-bit colour (`COLORTERM=truecolor` or `24bit`).
    TrueColor,
}

/// What a piece of text is, not what colour it has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    /// Headings, command names, titles.
    Accent,
    /// An accent heading: accent and bold.
    Heading,
    /// The brand name, the thing being acted on.
    Highlight,
    Ok,
    Warn,
    Bad,
    /// A fault that must not be missed: bad and bold.
    BadStrong,
    /// Secondary text: headers, ids, units, hints.
    Dim,
    /// The value the reader came for.
    Strong,
}

#[derive(Clone, Copy)]
enum Hue {
    Accent,
    Highlight,
    Ok,
    Warn,
    Bad,
}

impl Hue {
    fn ansi16(self) -> &'static str {
        match self {
            Hue::Accent => "34",
            Hue::Highlight | Hue::Warn => "33",
            Hue::Ok => "32",
            Hue::Bad => "31",
        }
    }

    /// The brand palette: steel blue, oxide orange and the site's green, amber and red.
    fn rgb(self, light: bool) -> (u8, u8, u8) {
        match (self, light) {
            (Hue::Accent, false) => (0x74, 0x9d, 0xc4),
            (Hue::Accent, true) => (0x48, 0x6d, 0x94),
            (Hue::Highlight, false) => (0xd9, 0x8a, 0x4e),
            (Hue::Highlight, true) => (0xb3, 0x64, 0x2b),
            (Hue::Ok, false) => (0x91, 0xd2, 0xad),
            (Hue::Ok, true) => (0x23, 0x64, 0x42),
            (Hue::Warn, false) => (0xe5, 0xbd, 0x7f),
            (Hue::Warn, true) => (0x79, 0x50, 0x1d),
            (Hue::Bad, false) => (0xe6, 0x83, 0x83),
            (Hue::Bad, true) => (0x9e, 0x33, 0x33),
        }
    }
}

impl Role {
    /// (bold, faint, hue)
    fn parts(self) -> (bool, bool, Option<Hue>) {
        match self {
            Role::Accent => (false, false, Some(Hue::Accent)),
            Role::Heading => (true, false, Some(Hue::Accent)),
            Role::Highlight => (true, false, Some(Hue::Highlight)),
            Role::Ok => (false, false, Some(Hue::Ok)),
            Role::Warn => (false, false, Some(Hue::Warn)),
            Role::Bad => (false, false, Some(Hue::Bad)),
            Role::BadStrong => (true, false, Some(Hue::Bad)),
            Role::Dim => (false, true, None),
            Role::Strong => (true, false, None),
        }
    }
}

/// The look of one output stream.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Theme {
    depth: Depth,
    /// A light background (only matters for truecolour).
    light: bool,
    /// Glyphs beyond ASCII may be drawn. Always true in plain mode, which keeps the characters
    /// it always had and never reads the locale.
    unicode: bool,
}

impl Theme {
    /// The theme of pipes and files: nothing but text.
    pub const PLAIN: Theme = Theme {
        depth: Depth::Plain,
        light: false,
        unicode: true,
    };

    /// Decide from the environment (`lookup`) and whether the stream is a terminal.
    pub fn detect(lookup: &dyn Fn(&str) -> Option<String>, is_tty: bool) -> Theme {
        let forced = lookup("CLICOLOR_FORCE").is_some_and(|v| !v.is_empty() && v != "0");
        let refused = lookup("NO_COLOR").is_some()
            || lookup("CLICOLOR").is_some_and(|v| v == "0")
            || lookup("TERM").is_some_and(|v| v == "dumb")
            || !is_tty;
        if refused && !forced {
            return Theme::PLAIN;
        }
        let depth = match lookup("COLORTERM").as_deref() {
            Some("truecolor") | Some("24bit") => Depth::TrueColor,
            _ => Depth::Ansi16,
        };
        // COLORFGBG is "fg;bg" (sometimes "fg;default;bg"): a white background is 7 or 15
        let light = lookup("COLORFGBG")
            .and_then(|v| v.rsplit(';').next().map(str::to_string))
            .is_some_and(|bg| bg == "7" || bg == "15");
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|key| lookup(key).filter(|v| !v.is_empty()));
        let utf8 = locale.is_none_or(|l| {
            let l = l.to_ascii_lowercase();
            l.contains("utf-8") || l.contains("utf8")
        });
        let console = lookup("TERM").is_some_and(|v| v == "linux");
        Theme {
            depth,
            light,
            unicode: utf8 && !console,
        }
    }

    pub fn styled(&self) -> bool {
        self.depth != Depth::Plain
    }

    /// Glyphs beyond ASCII may be drawn.
    pub fn unicode(&self) -> bool {
        self.unicode
    }

    /// Styled, with glyphs: state dots and the like are shown.
    pub fn glyphs(&self) -> bool {
        self.styled() && self.unicode
    }

    fn sgr(&self, role: Role) -> Option<String> {
        if !self.styled() {
            return None;
        }
        let (bold, faint, hue) = role.parts();
        let mut codes: Vec<String> = Vec::new();
        if bold {
            codes.push("1".into());
        }
        if faint {
            codes.push("2".into());
        }
        if let Some(hue) = hue {
            codes.push(match self.depth {
                Depth::TrueColor => {
                    let (r, g, b) = hue.rgb(self.light);
                    format!("38;2;{r};{g};{b}")
                }
                _ => hue.ansi16().to_string(),
            });
        }
        Some(codes.join(";"))
    }

    /// `text` in the look of `role`; unchanged in plain mode and when there is nothing to paint.
    pub fn paint(&self, role: Role, text: &str) -> String {
        match self.sgr(role) {
            Some(codes) if !text.is_empty() => format!("\x1b[{codes}m{text}\x1b[0m"),
            _ => text.to_string(),
        }
    }

    /// The mark in front of a success line. Plain mode keeps the character it always had.
    pub fn mark_ok(&self) -> String {
        let mark = if self.unicode { "✓" } else { "ok" };
        self.paint(Role::Ok, mark)
    }

    /// The mark in front of an error line.
    pub fn mark_error(&self) -> String {
        if self.unicode {
            self.paint(Role::Bad, "✗")
        } else {
            self.paint(Role::BadStrong, "error:")
        }
    }

    /// The mark in front of a warning.
    pub fn mark_warn(&self) -> String {
        self.paint(Role::Warn, "!")
    }

    /// The mark in front of a note.
    pub fn mark_info(&self) -> String {
        let mark = match (self.styled(), self.unicode) {
            (false, _) => "ℹ",
            (true, true) => "•",
            (true, false) => "-",
        };
        self.paint(Role::Accent, mark)
    }

    /// What stands for cut-off text.
    pub fn ellipsis(&self) -> &'static str {
        if self.unicode {
            "…"
        } else {
            "~"
        }
    }

    /// `role` as a clap style.
    pub fn clap_style(&self, role: Role) -> clap::builder::styling::Style {
        use clap::builder::styling::{AnsiColor, Color, RgbColor, Style};
        let (bold, faint, hue) = role.parts();
        let colour = hue.map(|hue| match self.depth {
            Depth::TrueColor => {
                let (r, g, b) = hue.rgb(self.light);
                Color::Rgb(RgbColor(r, g, b))
            }
            _ => Color::Ansi(match hue {
                Hue::Accent => AnsiColor::Blue,
                Hue::Highlight | Hue::Warn => AnsiColor::Yellow,
                Hue::Ok => AnsiColor::Green,
                Hue::Bad => AnsiColor::Red,
            }),
        });
        let mut style = Style::new().fg_color(colour);
        if bold {
            style = style.bold();
        }
        if faint {
            style = style.dimmed();
        }
        style
    }

    /// The clap styles of this theme, so help and usage errors match everything else. clap
    /// itself drops them for pipes, `NO_COLOR` and `TERM=dumb`.
    pub fn clap_styles(&self) -> clap::builder::Styles {
        clap::builder::Styles::styled()
            .header(self.clap_style(Role::Heading))
            .usage(self.clap_style(Role::Heading))
            .literal(self.clap_style(Role::Strong))
            .placeholder(self.clap_style(Role::Dim))
            .error(self.clap_style(Role::BadStrong))
            .valid(self.clap_style(Role::Ok))
            .invalid(self.clap_style(Role::Warn))
    }
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// The theme of standard output.
pub fn out() -> Theme {
    static THEME: OnceLock<Theme> = OnceLock::new();
    *THEME.get_or_init(|| Theme::detect(&env, std::io::stdout().is_terminal()))
}

/// The theme of standard error.
pub fn err() -> Theme {
    static THEME: OnceLock<Theme> = OnceLock::new();
    *THEME.get_or_init(|| Theme::detect(&env, std::io::stderr().is_terminal()))
}

/// The theme for help text, which clap colours or strips by itself: never plain, so the palette
/// is there when clap decides to use it.
pub fn for_help() -> Theme {
    let theme = Theme::detect(&env, true);
    if theme.styled() {
        theme
    } else {
        Theme {
            depth: Depth::Ansi16,
            ..theme
        }
    }
}

/// The size of the terminal on standard output, when it is one: (columns, rows).
pub fn stdout_size() -> Option<(usize, usize)> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    // SAFETY: TIOCGWINSZ fills a winsize the size of the struct we give it.
    let size = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        (libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) == 0).then_some(size)
    }?;
    (size.ws_col > 0 && size.ws_row > 0)
        .then(|| (usize::from(size.ws_col), usize::from(size.ws_row)))
}

/// The width of the terminal on standard output, when it is one.
pub fn stdout_width() -> Option<usize> {
    stdout_size().map(|(columns, _)| columns)
}

/// Standard output is a terminal that takes cursor movement (`TERM=dumb` does not).
pub fn stdout_is_screen() -> bool {
    std::io::stdout().is_terminal() && env("TERM").is_none_or(|term| term != "dumb")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn theme(vars: &[(&str, &str)], tty: bool) -> Theme {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Theme::detect(
            &move |key| vars.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()),
            tty,
        )
    }

    #[test]
    fn pipes_no_color_and_dumb_terminals_are_plain() {
        assert_eq!(theme(&[], false), Theme::PLAIN);
        assert_eq!(theme(&[("COLORTERM", "truecolor")], false), Theme::PLAIN);
        assert_eq!(theme(&[("NO_COLOR", "1")], true), Theme::PLAIN);
        assert_eq!(theme(&[("NO_COLOR", "")], true), Theme::PLAIN);
        assert_eq!(theme(&[("TERM", "dumb")], true), Theme::PLAIN);
        assert_eq!(theme(&[("CLICOLOR", "0")], true), Theme::PLAIN);
        assert_eq!(theme(&[("CLICOLOR_FORCE", "0")], false), Theme::PLAIN);
        // plain never reads the locale: the same bytes on every machine
        assert_eq!(theme(&[("LANG", "C")], false), Theme::PLAIN);
        assert!(Theme::PLAIN.unicode());
        assert!(!Theme::PLAIN.glyphs());
    }

    #[test]
    fn plain_writes_no_escape_sequences_and_keeps_the_old_marks() {
        let plain = Theme::PLAIN;
        for role in [
            Role::Accent,
            Role::Heading,
            Role::Highlight,
            Role::Ok,
            Role::Warn,
            Role::Bad,
            Role::BadStrong,
            Role::Dim,
            Role::Strong,
        ] {
            assert_eq!(plain.paint(role, "text"), "text");
        }
        assert_eq!(plain.mark_ok(), "✓");
        assert_eq!(plain.mark_error(), "✗");
        assert_eq!(plain.mark_warn(), "!");
        assert_eq!(plain.mark_info(), "ℹ");
    }

    #[test]
    fn a_terminal_gets_the_sixteen_colours_unless_it_names_truecolour() {
        let basic = theme(&[("TERM", "xterm-256color"), ("LANG", "en_US.UTF-8")], true);
        assert!(basic.styled() && basic.glyphs());
        assert_eq!(basic.paint(Role::Ok, "online"), "\x1b[32monline\x1b[0m");
        assert_eq!(
            basic.paint(Role::Heading, "Usage"),
            "\x1b[1;34mUsage\x1b[0m"
        );
        assert_eq!(basic.paint(Role::Dim, "id"), "\x1b[2mid\x1b[0m");
        assert_eq!(basic.paint(Role::Ok, ""), "", "nothing to paint");

        let rich = theme(&[("COLORTERM", "truecolor")], true);
        assert_eq!(
            rich.paint(Role::Accent, "x"),
            "\x1b[38;2;116;157;196mx\x1b[0m"
        );
        let light = theme(&[("COLORTERM", "24bit"), ("COLORFGBG", "0;15")], true);
        assert_eq!(
            light.paint(Role::Accent, "x"),
            "\x1b[38;2;72;109;148mx\x1b[0m"
        );
    }

    #[test]
    fn force_wins_over_no_color_and_pipes_as_it_did() {
        let forced = theme(&[("CLICOLOR_FORCE", "1"), ("NO_COLOR", "1")], false);
        assert!(forced.styled());
        assert_eq!(forced.paint(Role::Bad, "x"), "\x1b[31mx\x1b[0m");
    }

    #[test]
    fn a_locale_that_is_not_utf8_gets_ascii_marks() {
        for vars in [
            &[("LANG", "C")][..],
            &[("LANG", "en_US.UTF-8"), ("LC_ALL", "POSIX")],
            &[("LC_CTYPE", "en_US.ISO-8859-1")],
            &[("LANG", "en_US.UTF-8"), ("TERM", "linux")],
        ] {
            let ascii = theme(vars, true);
            assert!(ascii.styled() && !ascii.glyphs(), "{vars:?}");
            assert_eq!(ascii.mark_ok(), "\x1b[32mok\x1b[0m");
            assert_eq!(ascii.mark_error(), "\x1b[1;31merror:\x1b[0m");
            assert_eq!(ascii.mark_info(), "\x1b[34m-\x1b[0m");
            assert_eq!(ascii.ellipsis(), "~");
        }
        for vars in [
            &[][..],
            &[("LANG", "C.UTF-8")],
            &[("LANG", "C"), ("LC_ALL", "de_DE.utf8")],
        ] {
            assert!(theme(vars, true).glyphs(), "{vars:?}");
        }
    }
}
