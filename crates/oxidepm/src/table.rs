//! Borderless tables: aligned columns, two spaces apart, a dim header and nothing else.
//!
//! Widths are display widths, so wide characters and emoji keep the columns straight, and
//! colour is added after the padding, so it can never shift a column. On a narrow terminal the
//! flexible columns are cut first and then whole columns are left out, least important first.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::style::{Role, Theme};

/// The space between two columns.
const GAP: usize = 2;

pub struct Column {
    pub header: &'static str,
    /// Numbers are right-aligned.
    pub right: bool,
    /// When the table is too wide: 0 is never left out, and the highest number goes first.
    pub drop: u8,
    /// The column may be cut down to this width before any column is left out (0: never cut).
    pub min: usize,
}

impl Column {
    pub const fn left(header: &'static str, drop: u8) -> Column {
        Column {
            header,
            right: false,
            drop,
            min: 0,
        }
    }

    pub const fn right(header: &'static str, drop: u8) -> Column {
        Column {
            header,
            right: true,
            drop,
            min: 0,
        }
    }

    pub const fn flexible(mut self, min: usize) -> Column {
        self.min = min;
        self
    }
}

pub struct Cell {
    pub text: String,
    pub role: Option<Role>,
}

impl Cell {
    pub fn plain(text: impl Into<String>) -> Cell {
        Cell {
            text: text.into(),
            role: None,
        }
    }

    pub fn styled(text: impl Into<String>, role: Role) -> Cell {
        Cell {
            text: text.into(),
            role: Some(role),
        }
    }
}

pub fn width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// `text` cut to at most `max` columns, ending in `ellipsis` when something was cut.
pub fn fit(text: &str, max: usize, ellipsis: &str) -> String {
    if width(text) <= max {
        return text.to_string();
    }
    let room = max.saturating_sub(width(ellipsis));
    let mut kept = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > room {
            break;
        }
        used += w;
        kept.push(c);
    }
    if max >= width(ellipsis) {
        kept.push_str(ellipsis);
    }
    kept
}

/// The widths of the columns that are shown (`None`: left out), fitted into `max` columns.
fn layout(columns: &[Column], rows: &[Vec<Cell>], max: Option<usize>) -> Vec<Option<usize>> {
    let natural: Vec<usize> = columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            rows.iter()
                .filter_map(|row| row.get(i))
                .map(|cell| width(&cell.text))
                .chain([width(column.header)])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut widths: Vec<Option<usize>> = natural.iter().copied().map(Some).collect();
    let Some(max) = max else {
        return widths;
    };
    let total = |widths: &[Option<usize>]| {
        let shown = widths.iter().flatten().count();
        widths.iter().flatten().sum::<usize>() + GAP * shown.saturating_sub(1)
    };
    loop {
        // cut the flexible columns, the widest first, as far as they go
        loop {
            let over = total(&widths).saturating_sub(max);
            let floor = |i: usize| columns[i].min.max(width(columns[i].header));
            let widest = (0..columns.len())
                .filter(|&i| columns[i].min > 0 && widths[i].is_some_and(|w| w > floor(i)))
                .max_by_key(|&i| widths[i]);
            let (Some(i), true) = (widest, over > 0) else {
                break;
            };
            let w = widths[i].unwrap_or(0);
            widths[i] = Some(w - over.min(w - floor(i)));
        }
        if total(&widths) <= max {
            return widths;
        }
        // still too wide: leave the least important column out and start again
        let Some(out) = (0..columns.len())
            .filter(|&i| columns[i].drop > 0 && widths[i].is_some())
            .max_by_key(|&i| columns[i].drop)
        else {
            return widths;
        };
        for (i, w) in widths.iter_mut().enumerate() {
            if w.is_some() {
                *w = Some(natural[i]);
            }
        }
        widths[out] = None;
    }
}

/// The table as lines, header first. `max` is the terminal width, when there is one to fit.
pub fn render(
    theme: &Theme,
    columns: &[Column],
    rows: &[Vec<Cell>],
    max: Option<usize>,
) -> Vec<String> {
    let widths = layout(columns, rows, max);
    let last = widths.iter().rposition(Option::is_some);
    let line = |cells: &mut dyn Iterator<Item = (usize, &str, Option<Role>)>| {
        let mut out = String::new();
        for (i, text, role) in cells {
            let Some(w) = widths[i] else { continue };
            let text = fit(text, w, theme.ellipsis());
            let pad = " ".repeat(w.saturating_sub(width(&text)));
            let painted = match role {
                Some(role) => theme.paint(role, &text),
                None => text,
            };
            if columns[i].right {
                out.push_str(&pad);
                out.push_str(&painted);
            } else {
                out.push_str(&painted);
                if Some(i) != last {
                    out.push_str(&pad);
                }
            }
            if Some(i) != last {
                out.push_str(&" ".repeat(GAP));
            }
        }
        out
    };
    let mut lines = vec![line(
        &mut columns
            .iter()
            .enumerate()
            .map(|(i, column)| (i, column.header, Some(Role::Dim))),
    )];
    for row in rows {
        lines.push(line(
            &mut row
                .iter()
                .enumerate()
                .take(columns.len())
                .map(|(i, cell)| (i, cell.text.as_str(), cell.role)),
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns() -> Vec<Column> {
        vec![
            Column::right("ID", 9),
            Column::left("NAME", 0).flexible(6),
            Column::left("MODE", 10),
            Column::left("STATUS", 0),
            Column::right("CPU", 5),
        ]
    }

    fn rows() -> Vec<Vec<Cell>> {
        vec![
            vec![
                Cell::plain("2"),
                Cell::styled("web", Role::Strong),
                Cell::plain("cmd"),
                Cell::styled("online", Role::Ok),
                Cell::plain("15.5%"),
            ],
            vec![
                Cell::plain("123"),
                Cell::styled("report-worker", Role::Strong),
                Cell::plain("node"),
                Cell::styled("errored", Role::BadStrong),
                Cell::plain("0.0%"),
            ],
        ]
    }

    #[test]
    fn columns_align_and_no_line_ends_in_a_space() {
        let lines = render(&Theme::PLAIN, &columns(), &rows(), None);
        assert_eq!(
            lines,
            [
                " ID  NAME           MODE  STATUS     CPU",
                "  2  web            cmd   online   15.5%",
                "123  report-worker  node  errored   0.0%",
            ]
        );
    }

    #[test]
    fn a_left_aligned_last_column_is_not_padded() {
        let columns = [Column::left("NAME", 0), Column::left("STATE", 0)];
        let rows = [
            vec![Cell::plain("a"), Cell::plain("on")],
            vec![Cell::plain("bcdef"), Cell::plain("stopped")],
        ];
        let lines = render(&Theme::PLAIN, &columns, &rows, None);
        assert_eq!(lines, ["NAME   STATE", "a      on", "bcdef  stopped"]);
    }

    #[test]
    fn colour_is_added_after_the_padding() {
        let theme = Theme::detect(&|_| None, true);
        let styled = render(&theme, &columns(), &rows(), None);
        let plain = render(&Theme::PLAIN, &columns(), &rows(), None);
        for (styled, plain) in styled.iter().zip(&plain) {
            let mut stripped = String::new();
            let mut rest = styled.as_str();
            while let Some(start) = rest.find('\x1b') {
                stripped.push_str(&rest[..start]);
                rest = &rest[start..];
                rest = &rest[rest.find('m').unwrap() + 1..];
            }
            stripped.push_str(rest);
            assert_eq!(&stripped, plain);
        }
        assert!(styled[0].starts_with(" \x1b[2mID\x1b[0m  \x1b[2mNAME\x1b[0m"));
    }

    #[test]
    fn wide_characters_keep_the_columns_straight() {
        let columns = [Column::left("NAME", 0), Column::right("N", 0)];
        let rows = [
            vec![Cell::plain("日本語"), Cell::plain("1")],
            vec![Cell::plain("abc"), Cell::plain("22")],
        ];
        let lines = render(&Theme::PLAIN, &columns, &rows, None);
        assert_eq!(lines, ["NAME     N", "日本語   1", "abc     22"]);
    }

    #[test]
    fn a_narrow_terminal_cuts_the_name_then_leaves_columns_out() {
        // the natural width is 40
        let all = render(&Theme::PLAIN, &columns(), &rows(), Some(40));
        assert_eq!(all[2], "123  report-worker  node  errored   0.0%");
        // the name gives way first
        let cut = render(&Theme::PLAIN, &columns(), &rows(), Some(35));
        assert_eq!(cut[0], " ID  NAME      MODE  STATUS     CPU");
        assert_eq!(cut[2], "123  report-…  node  errored   0.0%");
        // when that is not enough the mode column goes, and the name gets its room back
        let dropped = render(&Theme::PLAIN, &columns(), &rows(), Some(30));
        assert_eq!(dropped[0], " ID  NAME       STATUS     CPU");
        assert_eq!(dropped[2], "123  report-w…  errored   0.0%");
        // name and status never go
        let least = render(&Theme::PLAIN, &columns(), &rows(), Some(5));
        assert_eq!(
            least,
            ["NAME    STATUS", "web     online", "repor…  errored"]
        );
        for max in 0..60 {
            for line in render(&Theme::PLAIN, &columns(), &rows(), Some(max)) {
                assert!(width(&line) <= max.max(15), "{max}: {line:?}");
            }
        }
    }

    #[test]
    fn fit_cuts_on_display_width() {
        assert_eq!(fit("short", 16, "…"), "short");
        assert_eq!(fit("report-worker", 8, "…"), "report-…");
        assert_eq!(fit("日本語のプロセス", 5, "…"), "日本…");
        assert_eq!(fit("abcdef", 3, "~"), "ab~");
        assert_eq!(fit("abc", 0, "…"), "");
    }
}
