//! The screen model: a complete grid of styled cells, and a decoder that
//! turns one formatted viewport into a fresh grid.
//!
//! The decoder understands printing, carriage return, line feed, tab,
//! backspace, SGR and a few cursor and erase sequences. It ignores
//! everything else, OSC and DCS included: it never answers the terminal,
//! follows a link or touches a clipboard.

use unicode_width::UnicodeWidthChar;

/// The largest grid accepted. Larger captures are clipped.
pub const MAX_COLUMNS: u16 = 1000;
pub const MAX_ROWS: u16 = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Color {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Attrs(u8);

impl Attrs {
    pub const BOLD: Self = Self(1);
    pub const DIM: Self = Self(1 << 1);
    pub const ITALIC: Self = Self(1 << 2);
    pub const UNDERLINE: Self = Self(1 << 3);
    pub const INVERSE: Self = Self(1 << 4);
    pub const HIDDEN: Self = Self(1 << 5);
    pub const STRIKE: Self = Self(1 << 6);

    #[must_use]
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    fn set(&mut self, other: Self, on: bool) {
        if on {
            self.0 |= other.0;
        } else {
            self.0 &= !other.0;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
}

/// One grid cell. A wide character takes its cell and the next, which
/// holds a continuation with the same style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    /// Combining marks drawn over `ch`.
    pub marks: Option<Box<str>>,
    pub style: Style,
    /// 1 for a normal cell, 2 for the start of a wide character, 0 for
    /// the continuation of one.
    pub width: u8,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            marks: None,
            style: Style::default(),
            width: 1,
        }
    }
}

/// A complete screen: every row and column, blank ones included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Screen {
    columns: u16,
    rows: u16,
    cells: Vec<Cell>,
    /// Zero-based (column, row), when the provider reports it.
    pub cursor: Option<(u16, u16)>,
}

impl Screen {
    /// A blank screen, clipped to [`MAX_COLUMNS`] × [`MAX_ROWS`] and at
    /// least one cell.
    #[must_use]
    pub fn blank(columns: u16, rows: u16) -> Self {
        let columns = columns.clamp(1, MAX_COLUMNS);
        let rows = rows.clamp(1, MAX_ROWS);
        Self {
            columns,
            rows,
            cells: vec![Cell::default(); usize::from(columns) * usize::from(rows)],
            cursor: None,
        }
    }

    #[must_use]
    pub fn columns(&self) -> u16 {
        self.columns
    }

    #[must_use]
    pub fn rows(&self) -> u16 {
        self.rows
    }

    fn index(&self, column: u16, row: u16) -> Option<usize> {
        (column < self.columns && row < self.rows)
            .then(|| usize::from(row) * usize::from(self.columns) + usize::from(column))
    }

    #[must_use]
    pub fn cell(&self, column: u16, row: u16) -> Option<&Cell> {
        self.cells.get(self.index(column, row)?)
    }

    fn cell_mut(&mut self, column: u16, row: u16) -> Option<&mut Cell> {
        let index = self.index(column, row)?;
        self.cells.get_mut(index)
    }

    /// The number of columns up to the last one written to on any row,
    /// blanks with a background included.
    #[must_use]
    pub fn used_columns(&self) -> u16 {
        let blank = Cell::default();
        (0..self.rows)
            .filter_map(|row| {
                (0..self.columns)
                    .rev()
                    .find(|column| self.cell(*column, row).is_some_and(|cell| *cell != blank))
            })
            .max()
            .map_or(0, |column| column + 1)
    }

    /// The characters of a row, continuations skipped and trailing blanks
    /// trimmed.
    #[must_use]
    pub fn row_text(&self, row: u16) -> String {
        let mut text = String::new();
        for column in 0..self.columns {
            if let Some(cell) = self.cell(column, row).filter(|cell| cell.width > 0) {
                text.push(cell.ch);
                if let Some(marks) = &cell.marks {
                    text.push_str(marks);
                }
            }
        }
        text.truncate(text.trim_end().len());
        text
    }

    /// Decode one complete formatted viewport into a fresh grid. Rows are
    /// separated by line feeds. Text beyond the grid is clipped.
    #[must_use]
    pub fn decode(text: &str, columns: u16, rows: u16) -> Self {
        let mut decoder = Decoder {
            screen: Self::blank(columns, rows),
            column: 0,
            row: 0,
            style: Style::default(),
        };
        let mut parser = vte::Parser::new();
        parser.advance(&mut decoder, text.as_bytes());
        decoder.screen
    }
}

struct Decoder {
    screen: Screen,
    column: u16,
    row: u16,
    style: Style,
}

impl Decoder {
    /// Blank a cell, and the other half of a wide character it belongs to.
    fn clear(&mut self, column: u16, row: u16, style: Style) {
        let width = self.screen.cell(column, row).map_or(1, |cell| cell.width);
        if width == 0 && column > 0 {
            self.reset(column - 1, row, style);
        }
        if width == 2 {
            self.reset(column + 1, row, style);
        }
        self.reset(column, row, style);
    }

    fn reset(&mut self, column: u16, row: u16, style: Style) {
        if let Some(cell) = self.screen.cell_mut(column, row) {
            *cell = Cell {
                style: Style {
                    bg: style.bg,
                    ..Style::default()
                },
                ..Cell::default()
            };
        }
    }

    fn erase(&mut self, row: u16, from: u16, to: u16) {
        let style = self.style;
        for column in from..to.min(self.screen.columns) {
            self.clear(column, row, style);
        }
    }

    fn sgr(&mut self, params: &vte::Params) {
        let mut items = params.iter();
        if params.is_empty() {
            self.style = Style::default();
            return;
        }
        while let Some(param) = items.next() {
            let code = param.first().copied().unwrap_or(0);
            let attrs = &mut self.style.attrs;
            match code {
                0 => self.style = Style::default(),
                1 => attrs.set(Attrs::BOLD, true),
                2 => attrs.set(Attrs::DIM, true),
                3 => attrs.set(Attrs::ITALIC, true),
                4 => attrs.set(Attrs::UNDERLINE, param.get(1) != Some(&0)),
                7 => attrs.set(Attrs::INVERSE, true),
                8 => attrs.set(Attrs::HIDDEN, true),
                9 => attrs.set(Attrs::STRIKE, true),
                21 => attrs.set(Attrs::UNDERLINE, true),
                22 => {
                    attrs.set(Attrs::BOLD, false);
                    attrs.set(Attrs::DIM, false);
                }
                23 => attrs.set(Attrs::ITALIC, false),
                24 => attrs.set(Attrs::UNDERLINE, false),
                27 => attrs.set(Attrs::INVERSE, false),
                28 => attrs.set(Attrs::HIDDEN, false),
                29 => attrs.set(Attrs::STRIKE, false),
                30..=37 => self.style.fg = Color::Indexed(indexed(code - 30)),
                38 => self.style.fg = extended(param, &mut items),
                39 => self.style.fg = Color::Default,
                40..=47 => self.style.bg = Color::Indexed(indexed(code - 40)),
                48 => self.style.bg = extended(param, &mut items),
                49 => self.style.bg = Color::Default,
                90..=97 => self.style.fg = Color::Indexed(indexed(code - 90 + 8)),
                100..=107 => self.style.bg = Color::Indexed(indexed(code - 100 + 8)),
                _ => {}
            }
        }
    }

    fn print_wide(&mut self, ch: char, width: u8) {
        if self.column.saturating_add(u16::from(width)) > self.screen.columns {
            // Clipped; never wrap a complete viewport onto the next row.
            self.column = self.screen.columns;
            return;
        }
        let (column, row, style) = (self.column, self.row, self.style);
        self.clear(column, row, style);
        if width == 2 {
            self.clear(column + 1, row, style);
        }
        if let Some(cell) = self.screen.cell_mut(column, row) {
            *cell = Cell {
                ch,
                marks: None,
                style,
                width,
            };
        }
        if width == 2
            && let Some(cell) = self.screen.cell_mut(column + 1, row)
        {
            *cell = Cell {
                ch: ' ',
                marks: None,
                style,
                width: 0,
            };
        }
        self.column += u16::from(width);
    }

    fn print_mark(&mut self, mark: char) {
        let (mut column, row) = (self.column.min(self.screen.columns), self.row);
        if column == 0 {
            return;
        }
        column -= 1;
        if self
            .screen
            .cell(column, row)
            .is_some_and(|cell| cell.width == 0)
            && column > 0
        {
            column -= 1;
        }
        if let Some(cell) = self.screen.cell_mut(column, row) {
            let mut marks = cell.marks.take().map(String::from).unwrap_or_default();
            // A handful of marks is plenty; drop the rest of a long run.
            if marks.chars().count() < 4 {
                marks.push(mark);
            }
            cell.marks = Some(marks.into_boxed_str());
        }
    }
}

fn indexed(value: u16) -> u8 {
    u8::try_from(value).unwrap_or(u8::MAX)
}

/// The colour of `38`/`48`, in the colon form `38:5:n` and `38:2::r:g:b`
/// or the semicolon form `38;5;n` and `38;2;r;g;b`.
fn extended<'a>(param: &[u16], rest: &mut impl Iterator<Item = &'a [u16]>) -> Color {
    let channel = |value: Option<u16>| u8::try_from(value.unwrap_or(0)).unwrap_or(u8::MAX);
    if param.len() > 1 {
        let values = param.get(1..).unwrap_or_default();
        return match values {
            [5, index, ..] => Color::Indexed(channel(Some(*index))),
            // `38:2:<colour space>:r:g:b` or the common `38:2:r:g:b`.
            [2, _, r, g, b, ..] => {
                Color::Rgb(channel(Some(*r)), channel(Some(*g)), channel(Some(*b)))
            }
            [2, r, g, b] => Color::Rgb(channel(Some(*r)), channel(Some(*g)), channel(Some(*b))),
            _ => Color::Default,
        };
    }
    let mut next = || rest.next().and_then(|value| value.first().copied());
    match next() {
        Some(5) => Color::Indexed(channel(next())),
        Some(2) => {
            let (r, g, b) = (next(), next(), next());
            Color::Rgb(channel(r), channel(g), channel(b))
        }
        _ => Color::Default,
    }
}

impl vte::Perform for Decoder {
    fn print(&mut self, ch: char) {
        match ch.width() {
            Some(0) => self.print_mark(ch),
            Some(2) => self.print_wide(ch, 2),
            Some(_) => self.print_wide(ch, 1),
            None => {}
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\r' => self.column = 0,
            b'\n' => self.row = self.row.saturating_add(1),
            b'\t' => {
                self.column = (self.column / 8 + 1)
                    .saturating_mul(8)
                    .min(self.screen.columns);
            }
            0x08 => self.column = self.column.saturating_sub(1),
            _ => {}
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        _ignore: bool,
        action: char,
    ) {
        if !intermediates.is_empty() {
            return;
        }
        let mut values = params
            .iter()
            .map(|param| param.first().copied().unwrap_or(0));
        let mut first = values.next().unwrap_or(0);
        let second = values.next().unwrap_or(0);
        let (columns, rows) = (self.screen.columns, self.screen.rows);
        match action {
            'm' => self.sgr(params),
            'H' | 'f' => {
                self.row = first.max(1) - 1;
                self.column = second.max(1).min(columns) - 1;
            }
            'A' => self.row = self.row.saturating_sub(first.max(1)),
            'B' => self.row = self.row.saturating_add(first.max(1)),
            'C' => self.column = self.column.saturating_add(first.max(1)).min(columns),
            'D' => self.column = self.column.saturating_sub(first.max(1)),
            'G' => self.column = first.max(1).min(columns) - 1,
            'd' => self.row = first.max(1) - 1,
            'K' => {
                let row = self.row;
                match first {
                    0 => self.erase(row, self.column, columns),
                    1 => self.erase(row, 0, self.column.saturating_add(1)),
                    _ => self.erase(row, 0, columns),
                }
            }
            'J' => {
                let row = self.row;
                if first == 3 {
                    first = 2;
                }
                let (from, to) = match first {
                    0 => {
                        self.erase(row, self.column, columns);
                        (row.saturating_add(1), rows)
                    }
                    1 => {
                        self.erase(row, 0, self.column.saturating_add(1));
                        (0, row)
                    }
                    _ => (0, rows),
                };
                for row in from..to.min(rows) {
                    self.erase(row, 0, columns);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_blank_rows_and_spaces() {
        let screen = Screen::decode("a  b\r\n\r\n  c", 6, 4);
        assert_eq!(screen.row_text(0), "a  b");
        assert_eq!(screen.row_text(1), "");
        assert_eq!(screen.row_text(2), "  c");
        assert_eq!(screen.row_text(3), "");
        assert_eq!((screen.columns(), screen.rows()), (6, 4));
    }

    #[test]
    fn decodes_sgr_colours_and_attributes() {
        let screen = Screen::decode(
            "\x1b[1;38;5;1mR\x1b[0m\x1b[38;2;255;128;0mO\x1b[7mI\x1b[0m\x1b[44;97mB\x1b[38:2::1:2:3mC",
            8,
            1,
        );
        let style = |column| screen.cell(column, 0).expect("cell").style;
        assert_eq!(style(0).fg, Color::Indexed(1));
        assert!(style(0).attrs.contains(Attrs::BOLD));
        assert_eq!(style(1).fg, Color::Rgb(255, 128, 0));
        assert!(style(2).attrs.contains(Attrs::INVERSE));
        assert_eq!(style(3).bg, Color::Indexed(4));
        assert_eq!(style(3).fg, Color::Indexed(15));
        assert_eq!(style(4).fg, Color::Rgb(1, 2, 3));
    }

    #[test]
    fn places_wide_characters_and_marks() {
        let screen = Screen::decode("中x e\u{301}", 6, 1);
        let cell = |column| screen.cell(column, 0).expect("cell");
        assert_eq!((cell(0).ch, cell(0).width), ('中', 2));
        assert_eq!(cell(1).width, 0);
        assert_eq!(cell(2).ch, 'x');
        assert_eq!(cell(4).ch, 'e');
        assert_eq!(cell(4).marks.as_deref(), Some("\u{301}"));
        assert_eq!(screen.row_text(0), "中x e\u{301}");
    }

    #[test]
    fn clips_instead_of_wrapping() {
        let screen = Screen::decode("abcdef\r\n中中中", 4, 2);
        assert_eq!(screen.row_text(0), "abcd");
        assert_eq!(screen.row_text(1), "中中");
        let screen = Screen::decode("abc中", 4, 1);
        assert_eq!(screen.row_text(0), "abc");
    }

    #[test]
    fn serbian_latin_and_cyrillic_take_one_cell_each() {
        let sample = "Čačak Đurđevdan šž Ћирилица Љубав Џеп";
        let screen = Screen::decode(sample, 60, 1);
        assert_eq!(screen.row_text(0), sample);
        assert_eq!(screen.cell(0, 0).map(|cell| cell.ch), Some('Č'));
        assert_eq!(screen.cell(19, 0).map(|cell| cell.ch), Some('Ћ'));
    }

    #[test]
    fn erases_and_moves_the_cursor() {
        let screen = Screen::decode("hello\r\nworld\x1b[1;3H\x1b[K\x1b[2;2H\x1b[1K", 8, 2);
        assert_eq!(screen.row_text(0), "he");
        assert_eq!(screen.row_text(1), "  rld");
        let screen = Screen::decode("ab\r\ncd\x1b[2J", 4, 2);
        assert_eq!(screen.row_text(0), "");
        assert_eq!(screen.row_text(1), "");
    }

    #[test]
    fn ignores_osc_and_unknown_sequences() {
        let screen = Screen::decode(
            "\x1b]8;;https://example.com\x07link\x1b]8;;\x07\x1b]52;c;aGk=\x07\x1b[6n!",
            8,
            1,
        );
        assert_eq!(screen.row_text(0), "link!");
    }

    #[test]
    fn measures_the_widest_row() {
        let screen = Screen::decode("ab\r\n中x\r\n\x1b[41m \x1b[0m    ", 20, 4);
        assert_eq!(screen.used_columns(), 3);
        assert_eq!(Screen::blank(20, 4).used_columns(), 0);
    }

    #[test]
    fn bounds_the_grid() {
        let screen = Screen::blank(u16::MAX, 0);
        assert_eq!((screen.columns(), screen.rows()), (MAX_COLUMNS, 1));
    }
}
