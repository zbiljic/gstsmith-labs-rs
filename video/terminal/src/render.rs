//! Draws a [`Screen`] into an opaque BGRA canvas: one monospace font,
//! integer cell sizes, aspect-preserving fit with padding, and box-drawing
//! and block characters drawn as geometry so they join across cells.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ab_glyph::{Font as _, FontVec, PxScale, ScaleFont as _};

use crate::screen::{Attrs, Cell, Color, Screen};

/// Monospace fonts tried in order when no font is configured. The second
/// path of a pair is the bold face; `#n` selects a face in a collection.
const SYSTEM_FONTS: &[(&str, &str)] = &[
    (
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf",
    ),
    (
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
        "/usr/share/fonts/TTF/DejaVuSansMono-Bold.ttf",
    ),
    (
        "/usr/share/fonts/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/dejavu/DejaVuSansMono-Bold.ttf",
    ),
    (
        "/usr/share/fonts/dejavu-sans-mono-fonts/DejaVuSansMono.ttf",
        "/usr/share/fonts/dejavu-sans-mono-fonts/DejaVuSansMono-Bold.ttf",
    ),
    (
        "/System/Library/Fonts/Menlo.ttc#0",
        "/System/Library/Fonts/Menlo.ttc#1",
    ),
    (
        "C:\\Windows\\Fonts\\consola.ttf",
        "C:\\Windows\\Fonts\\consolab.ttf",
    ),
];

/// Glyphs kept rasterised; the cache starts over when it fills.
const MAX_GLYPHS: usize = 2048;

/// Padding around the grid, in canvas pixels per side.
pub const PADDING: u32 = 8;

const DEFAULT_FG: [u8; 3] = [0xe5, 0xe5, 0xe5];

/// The xterm palette for the first 16 indexed colours.
const ANSI: [[u8; 3]; 16] = [
    [0x00, 0x00, 0x00],
    [0xcd, 0x00, 0x00],
    [0x00, 0xcd, 0x00],
    [0xcd, 0xcd, 0x00],
    [0x00, 0x00, 0xee],
    [0xcd, 0x00, 0xcd],
    [0x00, 0xcd, 0xcd],
    [0xe5, 0xe5, 0xe5],
    [0x7f, 0x7f, 0x7f],
    [0xff, 0x00, 0x00],
    [0x00, 0xff, 0x00],
    [0xff, 0xff, 0x00],
    [0x5c, 0x5c, 0xff],
    [0xff, 0x00, 0xff],
    [0x00, 0xff, 0xff],
    [0xff, 0xff, 0xff],
];

/// The RGB value of an indexed colour.
#[must_use]
pub fn indexed_rgb(index: u8) -> [u8; 3] {
    match index {
        0..=15 => ANSI.get(usize::from(index)).copied().unwrap_or(DEFAULT_FG),
        16..=231 => {
            let value = index - 16;
            let level = |step: u8| if step == 0 { 0 } else { 55 + step * 40 };
            [level(value / 36), level(value / 6 % 6), level(value % 6)]
        }
        232..=255 => {
            let grey = 8 + (index - 232) * 10;
            [grey, grey, grey]
        }
    }
}

/// A font face and its optional bold companion.
pub struct Fonts {
    regular: FontVec,
    bold: Option<FontVec>,
    name: String,
}

fn load_face(spec: &str) -> Result<FontVec, String> {
    let (path, index) = match spec.rsplit_once('#') {
        Some((path, index)) if index.chars().all(|c| c.is_ascii_digit()) && !index.is_empty() => {
            (path, index.parse::<u32>().unwrap_or(0))
        }
        _ => (spec, 0),
    };
    let data = std::fs::read(path).map_err(|err| format!("cannot read font {path}: {err}"))?;
    FontVec::try_from_vec_and_index(data, index)
        .map_err(|err| format!("cannot parse font {spec}: {err}"))
}

impl Fonts {
    /// Load a configured font file, or the first monospace system font
    /// found. A collection face is chosen with a `#index` suffix. A
    /// configured font sits beside its bold face when that is named with
    /// a `-Bold` suffix.
    pub fn load(configured: Option<&str>) -> Result<Option<Self>, String> {
        if let Some(spec) = configured.filter(|spec| !spec.is_empty()) {
            let regular = load_face(spec)?;
            let bold = bold_sibling(spec).and_then(|path| load_face(&path).ok());
            return Ok(Some(Self {
                regular,
                bold,
                name: spec.to_owned(),
            }));
        }
        for (regular, bold) in SYSTEM_FONTS {
            if let Ok(face) = load_face(regular) {
                return Ok(Some(Self {
                    regular: face,
                    bold: load_face(bold).ok(),
                    name: (*regular).to_owned(),
                }));
            }
        }
        Ok(None)
    }

    /// Where the regular face came from.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

fn bold_sibling(spec: &str) -> Option<String> {
    let path = Path::new(spec);
    let stem = path.file_stem()?.to_str()?;
    let extension = path.extension()?.to_str()?;
    let sibling: PathBuf = path.with_file_name(format!("{stem}-Bold.{extension}"));
    sibling.is_file().then(|| sibling.display().to_string())
}

/// A pixel count as a float; canvases are far below 2^24 pixels wide.
fn to_f32(value: u32) -> f32 {
    f32::from(u16::try_from(value).unwrap_or(u16::MAX))
}

/// A canvas to draw into: opaque BGRA rows `stride` bytes apart.
pub struct Canvas<'a> {
    pub data: &'a mut [u8],
    pub width: u32,
    pub height: u32,
    pub stride: usize,
}

impl Canvas<'_> {
    fn fill(&mut self, x: u32, y: u32, width: u32, height: u32, color: [u8; 3]) {
        let x_end = x.saturating_add(width).min(self.width);
        let y_end = y.saturating_add(height).min(self.height);
        let pixel = [color[2], color[1], color[0], 0xff];
        for row in y..y_end {
            let start = row as usize * self.stride + x as usize * 4;
            let end = row as usize * self.stride + x_end as usize * 4;
            if let Some(line) = self.data.get_mut(start..end) {
                for chunk in line.as_chunks_mut::<4>().0 {
                    *chunk = pixel;
                }
            }
        }
    }

    /// Blend `color` over a pixel with `coverage` from 0 to 255.
    fn blend(&mut self, x: u32, y: u32, color: [u8; 3], coverage: u8) {
        if x >= self.width || y >= self.height || coverage == 0 {
            return;
        }
        let offset = y as usize * self.stride + x as usize * 4;
        if let Some(pixel) = self.data.get_mut(offset..offset + 3) {
            let alpha = u16::from(coverage);
            for (channel, value) in pixel.iter_mut().zip([color[2], color[1], color[0]]) {
                let mixed = (u16::from(value) * alpha + u16::from(*channel) * (255 - alpha)) / 255;
                *channel = u8::try_from(mixed).unwrap_or(u8::MAX);
            }
        }
    }
}

/// A rasterised glyph: coverage relative to the cell's top-left corner.
struct Mask {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    coverage: Vec<u8>,
}

/// Where the grid sits on the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub cell_width: u32,
    pub cell_height: u32,
    pub left: u32,
    pub top: u32,
    scale: u32,
}

pub struct Renderer {
    fonts: Option<Fonts>,
    max_font_size: f32,
    background: [u8; 3],
    glyphs: HashMap<(char, bool), Option<Mask>>,
    cached_for: Option<(u32, u32, u32)>,
}

impl Renderer {
    /// `max_font_size` in pixels caps the line height; 0 fits the grid.
    /// `background` is RGB.
    #[must_use]
    pub fn new(fonts: Option<Fonts>, max_font_size: f32, background: [u8; 3]) -> Self {
        Self {
            fonts,
            max_font_size,
            background,
            glyphs: HashMap::new(),
            cached_for: None,
        }
    }

    #[must_use]
    pub fn font_name(&self) -> Option<&str> {
        self.fonts.as_ref().map(Fonts::name)
    }

    /// The cell size and grid placement for a grid on a canvas.
    #[must_use]
    pub fn geometry(&self, columns: u16, rows: u16, width: u32, height: u32) -> Geometry {
        // Advance and line height of the font at a 1 px scale.
        let (advance, line) = self.fonts.as_ref().map_or((0.5, 1.0), |fonts| {
            let font = fonts.regular.as_scaled(PxScale::from(1.0));
            let advance = font.h_advance(font.glyph_id('M'));
            let line = font.ascent() - font.descent();
            if advance > 0.0 && line > 0.0 {
                (advance, line)
            } else {
                (0.5, 1.0)
            }
        });
        let available_width = to_f32(width.saturating_sub(2 * PADDING).max(1));
        let available_height = to_f32(height.saturating_sub(2 * PADDING).max(1));
        let mut scale = (available_width / (f32::from(columns.max(1)) * advance))
            .min(available_height / (f32::from(rows.max(1)) * line));
        if self.max_font_size > 0.0 {
            scale = scale.min(self.max_font_size / line);
        }
        let to_pixels = |value: f32| {
            // Truncation is intended: cells never exceed the available area.
            #[expect(
                clippy::cast_possible_truncation,
                reason = "bounded by the canvas size"
            )]
            #[expect(clippy::cast_sign_loss, reason = "clamped to at least 1")]
            let pixels = value.floor().max(1.0) as u32;
            pixels
        };
        let cell_width = to_pixels(advance * scale);
        let cell_height = to_pixels(line * scale);
        let grid_width = cell_width * u32::from(columns.max(1));
        let grid_height = cell_height * u32::from(rows.max(1));
        Geometry {
            cell_width,
            cell_height,
            left: width.saturating_sub(grid_width) / 2,
            top: height.saturating_sub(grid_height) / 2,
            scale: to_pixels(scale * 64.0),
        }
    }

    /// Fill the canvas with the background: the neutral slate shown while
    /// no valid screen is available.
    pub fn slate(&self, canvas: &mut Canvas<'_>) {
        let (width, height) = (canvas.width, canvas.height);
        canvas.fill(0, 0, width, height, self.background);
    }

    /// Draw a complete screen over a fresh background.
    pub fn render(&mut self, screen: &Screen, canvas: &mut Canvas<'_>) {
        self.slate(canvas);
        let geometry = self.geometry(screen.columns(), screen.rows(), canvas.width, canvas.height);
        let key = (geometry.cell_width, geometry.cell_height, geometry.scale);
        if self.cached_for != Some(key) {
            self.glyphs.clear();
            self.cached_for = Some(key);
        }
        for row in 0..screen.rows() {
            for column in 0..screen.columns() {
                if let Some(cell) = screen.cell(column, row).filter(|cell| cell.width > 0) {
                    let x = geometry.left + u32::from(column) * geometry.cell_width;
                    let y = geometry.top + u32::from(row) * geometry.cell_height;
                    self.draw_cell(canvas, &geometry, cell, x, y);
                }
            }
        }
    }

    fn colours(&self, cell: &Cell) -> ([u8; 3], [u8; 3]) {
        let resolve = |color: Color, default: [u8; 3]| match color {
            Color::Default => default,
            Color::Indexed(index) => indexed_rgb(index),
            Color::Rgb(r, g, b) => [r, g, b],
        };
        let attrs = cell.style.attrs;
        let mut fg = resolve(cell.style.fg, DEFAULT_FG);
        let mut bg = resolve(cell.style.bg, self.background);
        if attrs.contains(Attrs::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        if attrs.contains(Attrs::DIM) {
            for (channel, back) in fg.iter_mut().zip(bg) {
                *channel = u8::try_from(u16::midpoint(u16::from(*channel), u16::from(back)))
                    .unwrap_or(u8::MAX);
            }
        }
        if attrs.contains(Attrs::HIDDEN) {
            fg = bg;
        }
        (fg, bg)
    }

    fn draw_cell(
        &mut self,
        canvas: &mut Canvas<'_>,
        geometry: &Geometry,
        cell: &Cell,
        x: u32,
        y: u32,
    ) {
        let (fg, bg) = self.colours(cell);
        let (cw, ch) = (geometry.cell_width, geometry.cell_height);
        let width = cw * u32::from(cell.width);
        if bg != self.background {
            canvas.fill(x, y, width, ch, bg);
        }
        let attrs = cell.style.attrs;
        if cell.ch != ' ' && !draw_geometric(canvas, cell.ch, x, y, cw, ch, fg, bg) {
            let bold = attrs.contains(Attrs::BOLD);
            if !self.draw_glyph(canvas, geometry, cell.ch, bold, x, y, fg) {
                draw_missing(canvas, x, y, width, ch, fg);
            }
            for mark in cell.marks.as_deref().unwrap_or_default().chars() {
                self.draw_glyph(canvas, geometry, mark, bold, x, y, fg);
            }
        }
        let thickness = (ch / 14).max(1);
        if attrs.contains(Attrs::UNDERLINE) {
            canvas.fill(
                x,
                y + ch.saturating_sub(thickness * 2),
                width,
                thickness,
                fg,
            );
        }
        if attrs.contains(Attrs::STRIKE) {
            canvas.fill(x, y + ch / 2, width, thickness, fg);
        }
    }

    /// Draw a glyph from the font; false when the font has none for `ch`.
    #[expect(clippy::too_many_arguments, reason = "a cell's position and colour")]
    fn draw_glyph(
        &mut self,
        canvas: &mut Canvas<'_>,
        geometry: &Geometry,
        ch: char,
        bold: bool,
        x: u32,
        y: u32,
        fg: [u8; 3],
    ) -> bool {
        let Some(fonts) = &self.fonts else {
            return false;
        };
        if self.glyphs.len() >= MAX_GLYPHS && !self.glyphs.contains_key(&(ch, bold)) {
            self.glyphs.clear();
        }
        let mask = self
            .glyphs
            .entry((ch, bold))
            .or_insert_with(|| rasterize(fonts, geometry, ch, bold));
        let Some(mask) = mask else {
            return false;
        };
        let synthetic_bold = bold && fonts.bold.is_none();
        for row in 0..mask.height {
            for column in 0..mask.width {
                let index = (row * mask.width + column) as usize;
                let coverage = mask.coverage.get(index).copied().unwrap_or(0);
                let px = i64::from(x) + i64::from(mask.left) + i64::from(column);
                let py = i64::from(y) + i64::from(mask.top) + i64::from(row);
                if let (Ok(px), Ok(py)) = (u32::try_from(px), u32::try_from(py)) {
                    canvas.blend(px, py, fg, coverage);
                    if synthetic_bold {
                        canvas.blend(px + 1, py, fg, coverage);
                    }
                }
            }
        }
        true
    }
}

fn rasterize(fonts: &Fonts, geometry: &Geometry, ch: char, bold: bool) -> Option<Mask> {
    let face = if bold {
        fonts.bold.as_ref().unwrap_or(&fonts.regular)
    } else {
        &fonts.regular
    };
    let id = face.glyph_id(ch);
    if id.0 == 0 {
        return None;
    }
    let scale = to_f32(geometry.scale) / 64.0;
    let scaled = face.as_scaled(PxScale::from(scale));
    // Centre the line box in the cell.
    let line = scaled.ascent() - scaled.descent();
    let baseline = (to_f32(geometry.cell_height) - line) / 2.0 + scaled.ascent();
    let glyph = id.with_scale_and_position(PxScale::from(scale), ab_glyph::point(0.0, baseline));
    let Some(outline) = face.outline_glyph(glyph) else {
        // A glyph with no outline, such as a space: drawn, but nothing to draw.
        return Some(Mask {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            coverage: Vec::new(),
        });
    };
    let bounds = outline.px_bounds();
    #[expect(
        clippy::cast_possible_truncation,
        reason = "glyph bounds fit in a cell"
    )]
    let (left, top) = (bounds.min.x.floor() as i32, bounds.min.y.floor() as i32);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "glyph bounds fit in a cell"
    )]
    #[expect(clippy::cast_sign_loss, reason = "width and height are positive")]
    let (width, height) = (bounds.width().ceil() as u32, bounds.height().ceil() as u32);
    let mut coverage = vec![0_u8; (width * height) as usize];
    outline.draw(|column, row, value| {
        if let Some(pixel) = coverage.get_mut((row * width + column) as usize) {
            #[expect(clippy::cast_possible_truncation, reason = "coverage is 0 to 1")]
            #[expect(clippy::cast_sign_loss, reason = "coverage is 0 to 1")]
            let value = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
            *pixel = value;
        }
    });
    Some(Mask {
        left,
        top,
        width,
        height,
        coverage,
    })
}

/// A hollow box the size of the character's cells, for a glyph the font
/// lacks.
fn draw_missing(canvas: &mut Canvas<'_>, x: u32, y: u32, width: u32, height: u32, fg: [u8; 3]) {
    let inset = (width / 6).max(1);
    let (left, top) = (x + inset, y + height / 6);
    let (w, h) = (
        width.saturating_sub(2 * inset).max(1),
        (height * 2 / 3).max(1),
    );
    canvas.fill(left, top, w, 1, fg);
    canvas.fill(left, top + h.saturating_sub(1), w, 1, fg);
    canvas.fill(left, top, 1, h, fg);
    canvas.fill(left + w.saturating_sub(1), top, 1, h, fg);
}

/// Line weights of a box-drawing character: up, right, down, left, with
/// 0 none, 1 light and 2 heavy. Double lines are drawn heavy.
fn box_lines(ch: char) -> Option<[u8; 4]> {
    Some(match ch {
        '─' | '┄' | '┈' | '╌' => [0, 1, 0, 1],
        '━' | '┅' | '┉' | '╍' | '═' => [0, 2, 0, 2],
        '│' | '┆' | '┊' | '╎' => [1, 0, 1, 0],
        '┃' | '┇' | '┋' | '╏' | '║' => [2, 0, 2, 0],
        '┌' | '╭' => [0, 1, 1, 0],
        '┏' | '╔' => [0, 2, 2, 0],
        '┐' | '╮' => [0, 0, 1, 1],
        '┓' | '╗' => [0, 0, 2, 2],
        '└' | '╰' => [1, 1, 0, 0],
        '┗' | '╚' => [2, 2, 0, 0],
        '┘' | '╯' => [1, 0, 0, 1],
        '┛' | '╝' => [2, 0, 0, 2],
        '├' => [1, 1, 1, 0],
        '┣' | '╠' => [2, 2, 2, 0],
        '┤' => [1, 0, 1, 1],
        '┫' | '╣' => [2, 0, 2, 2],
        '┬' => [0, 1, 1, 1],
        '┳' | '╦' => [0, 2, 2, 2],
        '┴' => [1, 1, 0, 1],
        '┻' | '╩' => [2, 2, 0, 2],
        '┼' => [1, 1, 1, 1],
        '╋' | '╬' => [2, 2, 2, 2],
        '╴' => [0, 0, 0, 1],
        '╵' => [1, 0, 0, 0],
        '╶' => [0, 1, 0, 0],
        '╷' => [0, 0, 1, 0],
        '╸' => [0, 0, 0, 2],
        '╹' => [2, 0, 0, 0],
        '╺' => [0, 2, 0, 0],
        '╻' => [0, 0, 2, 0],
        _ => return None,
    })
}

/// Draw box-drawing and block characters as geometry; false for others.
#[expect(
    clippy::too_many_arguments,
    reason = "a cell's position, size and colours"
)]
#[expect(
    clippy::many_single_char_names,
    reason = "x, y, width and height of a cell"
)]
fn draw_geometric(
    canvas: &mut Canvas<'_>,
    ch: char,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    fg: [u8; 3],
    bg: [u8; 3],
) -> bool {
    if let Some([up, right, down, left]) = box_lines(ch) {
        // Strokes stay inside the cell, however small it is.
        let mut fill = |fx: u32, fy: u32, fw: u32, fh: u32| {
            let (left, top) = (fx.max(x), fy.max(y));
            let right = fx.saturating_add(fw).min(x + w);
            let bottom = fy.saturating_add(fh).min(y + h);
            if right > left && bottom > top {
                canvas.fill(left, top, right - left, bottom - top, fg);
            }
        };
        let light = (h / 14).max(1);
        let stroke = |weight: u8| if weight == 2 { light * 2 + 1 } else { light };
        let (cx, cy) = (x + w / 2, y + h / 2);
        let thickest = stroke(up.max(right).max(down).max(left));
        if up > 0 {
            let s = stroke(up);
            fill(cx.saturating_sub(s / 2), y, s, h / 2 + thickest / 2 + 1);
        }
        if down > 0 {
            let s = stroke(down);
            let top = cy.saturating_sub(thickest / 2);
            fill(
                cx.saturating_sub(s / 2),
                top,
                s,
                (y + h).saturating_sub(top),
            );
        }
        if left > 0 {
            let s = stroke(left);
            fill(x, cy.saturating_sub(s / 2), w / 2 + thickest / 2 + 1, s);
        }
        if right > 0 {
            let s = stroke(right);
            let start = cx.saturating_sub(thickest / 2);
            fill(
                start,
                cy.saturating_sub(s / 2),
                (x + w).saturating_sub(start),
                s,
            );
        }
        return true;
    }
    let eighth_h = |n: u32| h * n / 8;
    let eighth_w = |n: u32| w * n / 8;
    let code = u32::from(ch);
    match code {
        // Upper half and lower eighths through full block.
        0x2580 => canvas.fill(x, y, w, h / 2, fg),
        0x2581..=0x2588 => {
            let n = code - 0x2580;
            canvas.fill(x, y + h - eighth_h(n), w, eighth_h(n), fg);
        }
        // Left seven eighths down to one eighth.
        0x2589..=0x258f => {
            let n = 8 - (code - 0x2588);
            canvas.fill(x, y, eighth_w(n), h, fg);
        }
        0x2590 => canvas.fill(x + w / 2, y, w - w / 2, h, fg),
        0x2591..=0x2593 => {
            let coverage = [64_u8, 128, 192]
                .get((code - 0x2591) as usize)
                .copied()
                .unwrap_or(128);
            canvas.fill(x, y, w, h, bg);
            for row in y..y + h {
                for column in x..x + w {
                    canvas.blend(column, row, fg, coverage);
                }
            }
        }
        0x2594 => canvas.fill(x, y, w, eighth_h(1).max(1), fg),
        0x2595 => canvas.fill(x + w - eighth_w(1).max(1), y, eighth_w(1).max(1), h, fg),
        0x2596..=0x259f => {
            // Quadrants: upper left, upper right, lower left, lower right.
            let quadrants: [u8; 10] = [
                0b0010, 0b0001, 0b1000, 0b1011, 0b1001, 0b1110, 0b1101, 0b0100, 0b0110, 0b0111,
            ];
            let bits = quadrants
                .get((code - 0x2596) as usize)
                .copied()
                .unwrap_or(0);
            let (hw, hh) = (w / 2, h / 2);
            for (bit, (qx, qy, qw, qh)) in [
                (0b1000, (x, y, hw, hh)),
                (0b0100, (x + hw, y, w - hw, hh)),
                (0b0010, (x, y + hh, hw, h - hh)),
                (0b0001, (x + hw, y + hh, w - hw, h - hh)),
            ] {
                if bits & bit != 0 {
                    canvas.fill(qx, qy, qw, qh, fg);
                }
            }
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u32 = 320;
    const H: u32 = 180;
    const BG: [u8; 3] = [0x10, 0x14, 0x18];

    fn render(renderer: &mut Renderer, screen: &Screen) -> Vec<u8> {
        let mut data = vec![0_u8; (W * H * 4) as usize];
        renderer.render(
            screen,
            &mut Canvas {
                data: &mut data,
                width: W,
                height: H,
                stride: W as usize * 4,
            },
        );
        data
    }

    #[expect(clippy::many_single_char_names, reason = "coordinates and channels")]
    fn pixel(data: &[u8], x: u32, y: u32) -> [u8; 3] {
        let offset = ((y * W + x) * 4) as usize;
        match data.get(offset..offset + 3) {
            Some([b, g, r]) => [*r, *g, *b],
            _ => [0, 0, 0],
        }
    }

    /// The share of a cell's pixels with exactly this colour.
    fn share(data: &[u8], geometry: &Geometry, column: u32, row: u32, colour: [u8; 3]) -> f32 {
        let (x0, y0) = (
            geometry.left + column * geometry.cell_width,
            geometry.top + row * geometry.cell_height,
        );
        let mut hits = 0_u32;
        for y in y0..y0 + geometry.cell_height {
            for x in x0..x0 + geometry.cell_width {
                if pixel(data, x, y) == colour {
                    hits += 1;
                }
            }
        }
        to_f32(hits) / to_f32(geometry.cell_width * geometry.cell_height)
    }

    fn renderer() -> Renderer {
        let fonts = Fonts::load(None).expect("system font lookup");
        Renderer::new(fonts, 0.0, BG)
    }

    #[test]
    fn foreground_background_and_inverse() {
        let mut renderer = renderer();
        let screen = Screen::decode("\x1b[32m█\x1b[0m\x1b[41m \x1b[0m\x1b[7;34m \x1b[0m ", 10, 4);
        let data = render(&mut renderer, &screen);
        let geometry = renderer.geometry(10, 4, W, H);
        assert!((share(&data, &geometry, 0, 0, indexed_rgb(2)) - 1.0).abs() < f32::EPSILON);
        assert!((share(&data, &geometry, 1, 0, indexed_rgb(1)) - 1.0).abs() < f32::EPSILON);
        // Inverse of blue on the default background: a blue cell.
        assert!((share(&data, &geometry, 2, 0, indexed_rgb(4)) - 1.0).abs() < f32::EPSILON);
        assert!((share(&data, &geometry, 3, 0, BG) - 1.0).abs() < f32::EPSILON);
        // Padding stays background.
        assert_eq!(pixel(&data, 0, 0), BG);
    }

    #[test]
    fn a_new_screen_replaces_old_cells() {
        let mut renderer = renderer();
        let geometry = renderer.geometry(10, 4, W, H);
        let old = render(
            &mut renderer,
            &Screen::decode("\x1b[42m    \r\n████", 10, 4),
        );
        assert!(share(&old, &geometry, 1, 0, indexed_rgb(2)) > 0.99);
        let new = render(
            &mut renderer,
            &Screen::decode("\x1b[42m \x1b[0m\r\n", 10, 4),
        );
        assert!(share(&new, &geometry, 0, 0, indexed_rgb(2)) > 0.99);
        for column in 1..4 {
            assert!(
                share(&new, &geometry, column, 0, BG) > 0.99,
                "column {column}"
            );
            assert!(
                share(&new, &geometry, column, 1, BG) > 0.99,
                "column {column}"
            );
        }
    }

    #[test]
    fn wide_characters_cover_two_cells() {
        let mut renderer = renderer();
        let geometry = renderer.geometry(8, 2, W, H);
        let data = render(&mut renderer, &Screen::decode("\x1b[44m中\x1b[0mx", 8, 2));
        let blue = indexed_rgb(4);
        // The glyph or its missing-glyph box covers part of each half.
        assert!(share(&data, &geometry, 0, 0, blue) > 0.4);
        assert!(share(&data, &geometry, 1, 0, blue) > 0.4);
        assert!(share(&data, &geometry, 2, 0, blue) < f32::EPSILON);
        assert!(
            share(&data, &geometry, 2, 0, BG) > 0.3,
            "x sits in the third cell"
        );
    }

    #[test]
    fn resizing_the_grid_keeps_the_canvas_and_aspect() {
        let renderer = renderer();
        for (columns, rows) in [(80, 24), (163, 46), (40, 60), (1, 1), (300, 160)] {
            let geometry = renderer.geometry(columns, rows, W, H);
            let grid_width = geometry.cell_width * u32::from(columns);
            let grid_height = geometry.cell_height * u32::from(rows);
            assert!(geometry.left + grid_width <= W, "{columns}x{rows}");
            assert!(geometry.top + grid_height <= H, "{columns}x{rows}");
            assert!(geometry.cell_width >= 1 && geometry.cell_height >= 1);
        }
        // A grid wider than the canvas in pixels is clipped, not wrapped.
        let mut renderer = renderer;
        let data = render(&mut renderer, &Screen::blank(1000, 500));
        assert_eq!(data.len(), (W * H * 4) as usize);
        let small = renderer.geometry(40, 12, W, H);
        let large = renderer.geometry(160, 48, W, H);
        assert!(small.cell_width > large.cell_width);
    }

    #[test]
    fn box_drawing_joins_across_cells() {
        let mut renderer = renderer();
        let geometry = renderer.geometry(4, 3, W, H);
        let data = render(&mut renderer, &Screen::decode("┌──┐\r\n│  │\r\n└──┘", 4, 3));
        let y = geometry.top + geometry.cell_height / 2;
        let x_end = geometry.left + 4 * geometry.cell_width - geometry.cell_width / 2;
        let top = geometry.top + geometry.cell_height / 2 - geometry.cell_height / 28;
        for x in geometry.left + geometry.cell_width / 2..x_end {
            let hit = (top..=y).any(|y| pixel(&data, x, y) == [0xe5, 0xe5, 0xe5]);
            assert!(hit, "gap at x={x}");
        }
    }

    #[test]
    fn geometric_characters_fit_tiny_cells() {
        let mut renderer = Renderer::new(None, 0.0, BG);
        let all: String = (0x2500..=0x259f_u32).filter_map(char::from_u32).collect();
        let screen = Screen::decode(&format!("┏━━━┓{all}"), 300, 2);
        for (width, height) in [(16, 16), (80, 60), (320, 180)] {
            let mut data = vec![0_u8; (width * height * 4) as usize];
            renderer.render(
                &screen,
                &mut Canvas {
                    data: &mut data,
                    width,
                    height,
                    stride: width as usize * 4,
                },
            );
        }
    }

    #[test]
    fn the_glyph_cache_is_bounded() {
        let mut renderer = renderer();
        if renderer.font_name().is_none() {
            println!("skipped: no monospace system font");
            return;
        }
        let text: String = (0x4e00..0x4e00 + 3000_u32)
            .filter_map(char::from_u32)
            .collect();
        let latin: String = ('!'..='~').cycle().take(3000).collect();
        for chunk in [text, latin] {
            for line in chunk.chars().collect::<Vec<_>>().chunks(1000) {
                let line: String = line.iter().collect();
                render(&mut renderer, &Screen::decode(&line, 1000, 1));
                assert!(renderer.glyphs.len() <= MAX_GLYPHS);
            }
        }
    }

    #[test]
    fn serbian_text_renders_when_a_font_is_found() {
        let mut renderer = renderer();
        let Some(name) = renderer.font_name().map(str::to_owned) else {
            println!("skipped: no monospace system font");
            return;
        };
        let sample = "Čačak Ђурђевдан";
        let geometry = renderer.geometry(16, 1, W, H);
        let data = render(&mut renderer, &Screen::decode(sample, 16, 1));
        for (column, ch) in sample.chars().enumerate() {
            let column = u32::try_from(column).expect("column");
            let ink = 1.0 - share(&data, &geometry, column, 0, BG);
            if ch == ' ' {
                assert!(ink < 0.05, "neighbours spill at most a pixel");
            } else {
                assert!(ink > 0.05, "{ch} has no ink in {name}");
            }
        }
    }

    #[test]
    fn missing_glyphs_get_a_box() {
        let mut renderer = Renderer::new(None, 0.0, BG);
        let geometry = renderer.geometry(4, 1, W, H);
        let data = render(&mut renderer, &Screen::decode("\u{e000}a", 4, 1));
        assert!(share(&data, &geometry, 0, 0, DEFAULT_FG) > 0.0);
        assert!(share(&data, &geometry, 0, 0, BG) > 0.3);
    }

    #[test]
    fn palette() {
        assert_eq!(indexed_rgb(16), [0, 0, 0]);
        assert_eq!(indexed_rgb(231), [255, 255, 255]);
        assert_eq!(indexed_rgb(196), [255, 0, 0]);
        assert_eq!(indexed_rgb(232), [8, 8, 8]);
        assert_eq!(indexed_rgb(255), [238, 238, 238]);
    }
}
