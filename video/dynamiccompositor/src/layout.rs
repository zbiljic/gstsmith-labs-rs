//! Layouts and what they resolve to: the operator's intent (a [`Layout`])
//! and the inputs' state go in, a [`Composition`] of pixel rectangles comes
//! out. Nothing here touches a pipeline.

use std::fmt;

use gst::glib;

/// Slots and inputs a layout may hold at most.
pub const MAX_SLOTS: usize = 64;

/// The longest slot or input ID, in bytes.
pub const MAX_ID_LEN: usize = 256;

/// Inputs the picture-in-picture preset shows: one full and nine insets in
/// three rows. Further inputs are left unassigned.
pub const MAX_PIP: usize = 10;

/// How one input's transport is doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, glib::Enum)]
#[enum_type(name = "GstDynamicCompositorAvailability")]
pub enum Availability {
    /// Attached, no frame yet.
    #[default]
    #[enum_value(name = "Attached, no frame yet", nick = "waiting")]
    Waiting,
    /// Frames are arriving.
    #[enum_value(name = "Frames are arriving", nick = "live")]
    Live,
    /// No frame for longer than the stall timeout.
    #[enum_value(name = "No frame for longer than the stall timeout", nick = "stalled")]
    Stalled,
    /// It sent EOS; a new pad is needed to come back.
    #[enum_value(name = "Ended; a new pad brings it back", nick = "ended")]
    Ended,
}

impl Availability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Live => "live",
            Self::Stalled => "stalled",
            Self::Ended => "ended",
        }
    }
}

/// What a slot shows when its input cannot be drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, glib::Enum)]
#[enum_type(name = "GstDynamicCompositorOfflinePolicy")]
pub enum Policy {
    /// Keep the slot and cover it with the background colour, hiding the
    /// layers under it.
    #[default]
    #[enum_value(
        name = "Cover the slot with the background colour",
        nick = "placeholder"
    )]
    Placeholder,
    /// Draw nothing there: the layers under it show.
    #[enum_value(name = "Draw nothing; the layers under it show", nick = "hide")]
    Hide,
}

impl Policy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Placeholder => "placeholder",
            Self::Hide => "hide",
        }
    }
}

/// How a picture of another shape fills its rectangle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Fit {
    /// Scaled to fit inside, keeping its aspect ratio, centred.
    #[default]
    Contain,
    /// Scaled to the rectangle's shape.
    Stretch,
}

impl Fit {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Contain => "fit",
            Self::Stretch => "stretch",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "fit" => Some(Self::Contain),
            "stretch" => Some(Self::Stretch),
            _ => None,
        }
    }
}

/// The arrangements made from the inputs themselves, in their order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Preset {
    /// Rows of equal cells, as square as the count allows.
    #[default]
    Grid,
    /// Side by side, widths by weight.
    Row,
    /// Top to bottom, heights by weight.
    Column,
    /// The first input on the left three quarters, the rest in a column on
    /// the right.
    Spotlight,
    /// The first input on the whole canvas, the rest as small pictures over
    /// its bottom right.
    PictureInPicture,
}

impl Preset {
    pub const ALL: [Self; 5] = [
        Self::Grid,
        Self::Row,
        Self::Column,
        Self::Spotlight,
        Self::PictureInPicture,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Grid => "grid",
            Self::Row => "row",
            Self::Column => "column",
            Self::Spotlight => "spotlight",
            Self::PictureInPicture => "pip",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|preset| preset.as_str() == text)
    }
}

/// A rectangle in canvas fractions: 0 to 1 across and down.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Area {
    pub const FULL: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    /// Its pixels on a `width` × `height` canvas. Each edge rounds on its
    /// own, so rectangles that share an edge in fractions share it in
    /// pixels too.
    pub fn pixels(&self, width: u32, height: u32) -> Rect {
        let edge = |fraction: f64, size: u32| -> i64 {
            let value = (fraction * f64::from(size)).round();
            #[expect(
                clippy::cast_possible_truncation,
                reason = "validated fractions of a canvas size fit in i64"
            )]
            let value = value as i64;
            value
        };
        let left = edge(self.x, width);
        let top = edge(self.y, height);
        let right = edge(self.x + self.width, width);
        let bottom = edge(self.y + self.height, height);
        Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }
}

/// A rectangle in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}

impl Rect {
    fn overlaps(&self, other: &Self) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }
}

impl fmt::Display for Rect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({},{},{},{})", self.x, self.y, self.width, self.height)
    }
}

/// A named place on the canvas for one input.
#[derive(Clone, Debug, PartialEq)]
pub struct Slot {
    pub id: String,
    /// The input it shows; it may not be attached yet.
    pub input: Option<String>,
    pub area: Area,
    /// Overrides the layout's fit.
    pub fit: Option<Fit>,
}

/// The operator's intent.
#[derive(Clone, Debug, PartialEq)]
pub enum Arrangement {
    /// Every eligible input, arranged by a preset.
    Preset(Preset),
    /// Named rectangles, bottom to top.
    Slots(Vec<Slot>),
    /// Each input where its pad's placement properties put it.
    Manual,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub arrangement: Arrangement,
    pub fit: Fit,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            arrangement: Arrangement::Preset(Preset::Grid),
            fit: Fit::Contain,
        }
    }
}

/// Why a layout was refused: a code, the field at fault and a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    pub code: &'static str,
    pub field: String,
    pub message: String,
}

impl Rejection {
    pub fn new(code: &'static str, field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code,
            field: field.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.field.is_empty() {
            write!(f, "{}: {}", self.code, self.message)
        } else {
            write!(f, "{} at {}: {}", self.code, self.field, self.message)
        }
    }
}

fn check_id(id: &str, field: &str) -> Result<(), Rejection> {
    if id.is_empty() || id.len() > MAX_ID_LEN {
        return Err(Rejection::new(
            "invalid-id",
            field,
            format!("an ID has 1 to {MAX_ID_LEN} bytes"),
        ));
    }
    Ok(())
}

fn check_area(area: &Area, field: &str, canvas: (u32, u32)) -> Result<(), Rejection> {
    let values = [
        ("x", area.x),
        ("y", area.y),
        ("width", area.width),
        ("height", area.height),
    ];
    for (name, value) in values {
        if !value.is_finite() {
            return Err(Rejection::new(
                "non-finite",
                format!("{field}.{name}"),
                "coordinates are finite numbers",
            ));
        }
    }
    // A hair of tolerance for fractions such as 1/3 + 2/3.
    let tolerance = 1e-9;
    let fits = |start: f64, size: f64| {
        start >= -tolerance && size > 0.0 && start + size <= 1.0 + tolerance
    };
    if !fits(area.x, area.width) {
        return Err(Rejection::new(
            "invalid-dimensions",
            format!("{field}.width"),
            "x and width stay within 0 to 1 and width is above 0",
        ));
    }
    if !fits(area.y, area.height) {
        return Err(Rejection::new(
            "invalid-dimensions",
            format!("{field}.height"),
            "y and height stay within 0 to 1 and height is above 0",
        ));
    }
    let rect = area.pixels(canvas.0, canvas.1);
    if rect.width < 1 || rect.height < 1 {
        return Err(Rejection::new(
            "invalid-dimensions",
            field,
            format!(
                "it is under one pixel on the {}x{} canvas",
                canvas.0, canvas.1
            ),
        ));
    }
    Ok(())
}

impl Layout {
    /// Refuse what cannot be resolved on a `canvas`: repeated slot IDs,
    /// an input in two slots, rectangles off the canvas or under a pixel,
    /// non-finite numbers. Slots may name inputs that are not attached.
    pub fn validate(&self, canvas: (u32, u32)) -> Result<(), Rejection> {
        let Arrangement::Slots(slots) = &self.arrangement else {
            return Ok(());
        };
        if slots.len() > MAX_SLOTS {
            return Err(Rejection::new(
                "too-many-slots",
                "slots",
                format!("a layout has at most {MAX_SLOTS} slots"),
            ));
        }
        for (index, slot) in slots.iter().enumerate() {
            let field = format!("slots[{index}]");
            check_id(&slot.id, &format!("{field}.id"))?;
            if let Some(input) = &slot.input {
                check_id(input, &format!("{field}.input"))?;
            }
            check_area(&slot.area, &field, canvas)?;
            let earlier = slots.get(..index).unwrap_or_default();
            if earlier.iter().any(|other| other.id == slot.id) {
                return Err(Rejection::new(
                    "duplicate-slot",
                    format!("{field}.id"),
                    format!("slot {:?} appears twice", slot.id),
                ));
            }
            if let Some(input) = &slot.input
                && earlier
                    .iter()
                    .any(|other| other.input.as_ref() == Some(input))
            {
                return Err(Rejection::new(
                    "duplicate-input",
                    format!("{field}.input"),
                    format!("input {input:?} is in two slots; an input has one place"),
                ));
            }
        }
        Ok(())
    }
}

/// Where an input's pad properties place it in manual mode.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Placement {
    pub x: i64,
    pub y: i64,
    /// 0 for the input's own size.
    pub width: i64,
    pub height: i64,
    pub alpha: f64,
    pub zorder: u32,
}

/// What the resolver needs to know about one attached input.
#[derive(Clone, Debug, PartialEq)]
pub struct Input {
    pub id: String,
    pub availability: Availability,
    pub enabled: bool,
    pub priority: i32,
    pub weight: f64,
    pub placement: Placement,
}

/// Why a slot does not show its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    /// The slot names no input.
    Unassigned,
    /// No pad carries the input.
    Detached,
    Waiting,
    Stalled,
    Ended,
    Disabled,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unassigned => "unassigned",
            Self::Detached => "detached",
            Self::Waiting => "waiting",
            Self::Stalled => "stalled",
            Self::Ended => "ended",
            Self::Disabled => "disabled",
        }
    }
}

/// What a slot shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Shows {
    Input,
    Placeholder(Reason),
    Nothing(Reason),
}

impl Shows {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Placeholder(_) => "placeholder",
            Self::Nothing(_) => "nothing",
        }
    }

    pub fn reason(self) -> Option<Reason> {
        match self {
            Self::Input => None,
            Self::Placeholder(reason) | Self::Nothing(reason) => Some(reason),
        }
    }
}

/// One slot as drawn.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Placed {
    pub slot: String,
    pub input: Option<String>,
    pub rect: Rect,
    /// Its place in the stack, 0 at the bottom.
    pub layer: u32,
    pub fit: Fit,
    pub alpha: AlphaKey,
    pub shows: Shows,
}

/// An alpha in thousandths, so compositions compare exactly.
pub type AlphaKey = u16;

fn alpha_key(alpha: f64) -> AlphaKey {
    let clamped = alpha.clamp(0.0, 1.0) * 1000.0;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0..=1000"
    )]
    let key = clamped.round() as u16;
    key
}

pub fn alpha_of(key: AlphaKey) -> f64 {
    f64::from(key) / 1000.0
}

/// What is drawn: every slot, bottom to top, and the inputs no slot shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Composition {
    pub width: u32,
    pub height: u32,
    pub slots: Vec<Placed>,
    /// Attached inputs no slot takes; they still receive frames.
    pub unassigned: Vec<String>,
}

impl Composition {
    #[cfg(test)]
    pub fn slot(&self, id: &str) -> Option<&Placed> {
        self.slots.iter().find(|placed| placed.slot == id)
    }

    /// Whether another slot lies under this one. Such a slot keeps a
    /// placeholder layer ready, so the layer has frames when it shows.
    pub fn overlaps_below(&self, index: usize) -> bool {
        let Some(placed) = self.slots.get(index) else {
            return false;
        };
        self.slots
            .get(..index)
            .unwrap_or_default()
            .iter()
            .any(|lower| lower.rect.overlaps(&placed.rect))
    }

    /// Whether a slot that cannot show its input must cover what is under
    /// it: only when an input is drawn below it. Placeholders below show
    /// the background colour already.
    pub fn covers(&self, index: usize) -> bool {
        let Some(placed) = self.slots.get(index) else {
            return false;
        };
        let below = self.slots.get(..index).unwrap_or_default();
        matches!(placed.shows, Shows::Placeholder(_))
            && below
                .iter()
                .any(|lower| lower.shows == Shows::Input && lower.rect.overlaps(&placed.rect))
    }
}

/// Order inputs for presets: higher priority first, then by ID.
fn preset_order(inputs: &[Input]) -> Vec<&Input> {
    let mut eligible = inputs
        .iter()
        .filter(|input| input.enabled)
        .collect::<Vec<_>>();
    eligible.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));
    eligible
}

/// Cumulative edges of weighted parts of 0..1, each edge computed once.
fn edges(weights: &[f64]) -> Vec<f64> {
    let total = weights.iter().sum::<f64>();
    let mut edges = Vec::with_capacity(weights.len() + 1);
    let mut sum = 0.0;
    edges.push(0.0);
    for weight in weights {
        sum += weight;
        edges.push(if total > 0.0 { sum / total } else { 0.0 });
    }
    if let Some(last) = edges.last_mut() {
        *last = 1.0;
    }
    edges
}

fn spans(weights: &[f64]) -> Vec<(f64, f64)> {
    edges(weights)
        .windows(2)
        .filter_map(|pair| match pair {
            [start, end] => Some((*start, end - start)),
            _ => None,
        })
        .collect()
}

/// Fractional edges in pixels, each part at least one pixel wide while the
/// size allows, the first at 0 and the last at `size`.
fn pixel_edges(edges: &[f64], size: u32) -> Vec<i64> {
    let fraction_of = f64::from(size);
    let size = i64::from(size);
    let mut pixels = edges
        .iter()
        .map(|edge| {
            let value = (edge * fraction_of).round();
            #[expect(
                clippy::cast_possible_truncation,
                reason = "fractions of a canvas size fit in i64"
            )]
            let value = value as i64;
            value
        })
        .collect::<Vec<_>>();
    let last = pixels.len().saturating_sub(1);
    for index in 1..last {
        let previous = pixels.get(index - 1).copied().unwrap_or_default();
        if let Some(edge) = pixels.get_mut(index) {
            *edge = (*edge).max(previous + 1);
        }
    }
    for index in (1..last).rev() {
        let next = pixels.get(index + 1).copied().unwrap_or(size);
        if let Some(edge) = pixels.get_mut(index) {
            *edge = (*edge).min(next - 1);
        }
    }
    if let Some(first) = pixels.first_mut() {
        *first = 0;
    }
    if let Some(end) = pixels.last_mut() {
        *end = size;
    }
    // More parts than pixels: some get none, but none leaves the canvas.
    for edge in &mut pixels {
        *edge = (*edge).clamp(0, size);
    }
    pixels
}

/// The start and end edge of part `index`.
fn pair(edges: &[i64], index: usize) -> Option<[i64; 2]> {
    Some([*edges.get(index)?, *edges.get(index + 1)?])
}

fn equal(count: usize) -> Vec<(f64, f64)> {
    spans(&vec![1.0; count])
}

fn usable_weight(weight: f64) -> f64 {
    if weight.is_finite() && weight > 0.0 {
        weight
    } else {
        1.0
    }
}

/// The areas of `count` inputs in a preset.
fn preset_areas(preset: Preset, inputs: &[&Input]) -> Vec<Area> {
    let count = inputs.len();
    match preset {
        Preset::Grid => {
            let columns = (1..=count).find(|c| c * c >= count).unwrap_or(1);
            let rows = count.div_ceil(columns.max(1));
            let across = equal(columns);
            let down = equal(rows);
            (0..count)
                .filter_map(|index| {
                    let (x, width) = across.get(index % columns)?;
                    let (y, height) = down.get(index / columns)?;
                    Some(Area {
                        x: *x,
                        y: *y,
                        width: *width,
                        height: *height,
                    })
                })
                .collect()
        }
        Preset::Row | Preset::Column => {
            let weights = inputs
                .iter()
                .map(|input| usable_weight(input.weight))
                .collect::<Vec<_>>();
            spans(&weights)
                .into_iter()
                .map(|(start, size)| {
                    if preset == Preset::Row {
                        Area {
                            x: start,
                            y: 0.0,
                            width: size,
                            height: 1.0,
                        }
                    } else {
                        Area {
                            x: 0.0,
                            y: start,
                            width: 1.0,
                            height: size,
                        }
                    }
                })
                .collect()
        }
        Preset::Spotlight => {
            if count <= 1 {
                return vec![Area::FULL; count];
            }
            let mut areas = vec![Area {
                x: 0.0,
                y: 0.0,
                width: 0.75,
                height: 1.0,
            }];
            areas.extend(equal(count - 1).into_iter().map(|(y, height)| Area {
                x: 0.75,
                y,
                width: 0.25,
                height,
            }));
            areas
        }
        Preset::PictureInPicture => {
            let count = count.min(MAX_PIP);
            let mut areas = Vec::with_capacity(count);
            if count > 0 {
                areas.push(Area::FULL);
            }
            let margin = 0.025;
            let size = 0.25;
            for index in 1..count {
                #[expect(clippy::cast_precision_loss, reason = "at most MAX_SLOTS insets")]
                let step = (index - 1) as f64;
                // Insets go right to left along the bottom, then up a row.
                let per_row = 3.0_f64;
                let column = step % per_row;
                let row = (step / per_row).floor();
                areas.push(Area {
                    x: 1.0 - margin - size - column * (size + margin),
                    y: 1.0 - margin - size - row * (size + margin),
                    width: size,
                    height: size,
                });
            }
            areas
                .into_iter()
                .map(|area| Area {
                    x: area.x.max(0.0),
                    y: area.y.max(0.0),
                    ..area
                })
                .collect()
        }
    }
}

/// What a slot whose input is `input` shows.
fn shows(input: Option<&Input>, assigned: bool, policy: Policy) -> Shows {
    let reason = match input {
        _ if !assigned => Reason::Unassigned,
        None => Reason::Detached,
        Some(input) if !input.enabled => Reason::Disabled,
        Some(input) => match input.availability {
            Availability::Live => return Shows::Input,
            Availability::Waiting => Reason::Waiting,
            Availability::Stalled => Reason::Stalled,
            Availability::Ended => Reason::Ended,
        },
    };
    match policy {
        Policy::Placeholder => Shows::Placeholder(reason),
        Policy::Hide => Shows::Nothing(reason),
    }
}

/// Resolve `layout` for `inputs` on a `width` × `height` canvas.
pub fn resolve(
    layout: &Layout,
    inputs: &[Input],
    width: u32,
    height: u32,
    policy: Policy,
) -> Composition {
    let find = |id: &str| inputs.iter().find(|input| input.id == id);
    let mut slots = Vec::new();
    match &layout.arrangement {
        Arrangement::Preset(preset) => {
            let ordered = preset_order(inputs);
            let areas = preset_areas(*preset, &ordered);
            let weights = ordered
                .iter()
                .map(|input| usable_weight(input.weight))
                .collect::<Vec<_>>();
            let across = match preset {
                Preset::Row => Some(pixel_edges(&edges(&weights), width)),
                _ => None,
            };
            let down = match preset {
                Preset::Column => Some(pixel_edges(&edges(&weights), height)),
                _ => None,
            };
            for (layer, (input, area)) in ordered.iter().zip(areas).enumerate() {
                // An extreme weight may round to nothing; the mixer would
                // take a zero size as the input's own.
                let mut rect = area.pixels(width, height);
                if let Some([start, end]) = across.as_ref().and_then(|edges| pair(edges, layer)) {
                    rect.x = start;
                    rect.width = end - start;
                }
                if let Some([start, end]) = down.as_ref().and_then(|edges| pair(edges, layer)) {
                    rect.y = start;
                    rect.height = end - start;
                }
                rect.width = rect.width.max(1);
                rect.height = rect.height.max(1);
                slots.push(Placed {
                    slot: input.id.clone(),
                    input: Some(input.id.clone()),
                    rect,
                    layer: u32::try_from(layer).unwrap_or(u32::MAX),
                    fit: layout.fit,
                    alpha: alpha_key(1.0),
                    shows: shows(Some(input), true, policy),
                });
            }
        }
        Arrangement::Slots(list) => {
            for (layer, slot) in list.iter().enumerate() {
                let input = slot.input.as_deref().and_then(find);
                slots.push(Placed {
                    slot: slot.id.clone(),
                    input: slot.input.clone(),
                    rect: slot.area.pixels(width, height),
                    layer: u32::try_from(layer).unwrap_or(u32::MAX),
                    fit: slot.fit.unwrap_or(layout.fit),
                    alpha: alpha_key(1.0),
                    shows: shows(input, slot.input.is_some(), policy),
                });
            }
        }
        Arrangement::Manual => {
            let mut ordered = inputs.iter().collect::<Vec<_>>();
            ordered.sort_by(|a, b| {
                a.placement
                    .zorder
                    .cmp(&b.placement.zorder)
                    .then_with(|| a.id.cmp(&b.id))
            });
            for (layer, input) in ordered.into_iter().enumerate() {
                let placement = input.placement;
                slots.push(Placed {
                    slot: input.id.clone(),
                    input: Some(input.id.clone()),
                    rect: Rect {
                        x: placement.x,
                        y: placement.y,
                        width: placement.width,
                        height: placement.height,
                    },
                    layer: u32::try_from(layer).unwrap_or(u32::MAX),
                    fit: layout.fit,
                    alpha: alpha_key(placement.alpha),
                    shows: shows(Some(input), true, policy),
                });
            }
        }
    }
    let unassigned = inputs
        .iter()
        .filter(|input| {
            !slots
                .iter()
                .any(|placed| placed.input.as_deref() == Some(input.id.as_str()))
        })
        .map(|input| input.id.clone())
        .collect();
    Composition {
        width,
        height,
        slots,
        unassigned,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(id: &str, availability: Availability) -> Input {
        Input {
            id: id.to_owned(),
            availability,
            enabled: true,
            priority: 0,
            weight: 1.0,
            placement: Placement {
                alpha: 1.0,
                ..Placement::default()
            },
        }
    }

    fn slot(id: &str, input: Option<&str>, x: f64, y: f64, width: f64, height: f64) -> Slot {
        Slot {
            id: id.to_owned(),
            input: input.map(str::to_owned),
            area: Area {
                x,
                y,
                width,
                height,
            },
            fit: None,
        }
    }

    /// The three-slot fixture: main on the left two thirds, upper and
    /// lower stacked on the right third.
    fn three_slots() -> Layout {
        Layout {
            arrangement: Arrangement::Slots(vec![
                slot("main", Some("camera-1"), 0.0, 0.0, 2.0 / 3.0, 1.0),
                slot("upper", Some("camera-2"), 2.0 / 3.0, 0.0, 1.0 / 3.0, 0.5),
                slot("lower", Some("slides"), 2.0 / 3.0, 0.5, 1.0 / 3.0, 0.5),
            ]),
            fit: Fit::Contain,
        }
    }

    fn rect(x: i64, y: i64, width: i64, height: i64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn the_three_slot_fixture_resolves_to_exact_rectangles() {
        let layout = three_slots();
        layout.validate((960, 540)).expect("valid");
        let inputs = [
            input("camera-1", Availability::Live),
            input("camera-2", Availability::Live),
            input("slides", Availability::Live),
        ];
        let composition = resolve(&layout, &inputs, 960, 540, Policy::Placeholder);
        let rects = composition
            .slots
            .iter()
            .map(|placed| (placed.slot.as_str(), placed.rect))
            .collect::<Vec<_>>();
        assert_eq!(
            rects,
            [
                ("main", rect(0, 0, 640, 540)),
                ("upper", rect(640, 0, 320, 270)),
                ("lower", rect(640, 270, 320, 270)),
            ]
        );
    }

    #[test]
    fn a_stalled_input_changes_only_its_slot() {
        let layout = three_slots();
        let mut inputs = vec![
            input("camera-1", Availability::Live),
            input("camera-2", Availability::Live),
            input("slides", Availability::Live),
        ];
        let before = resolve(&layout, &inputs, 960, 540, Policy::Placeholder);
        if let Some(camera) = inputs.get_mut(1) {
            camera.availability = Availability::Stalled;
        }
        let after = resolve(&layout, &inputs, 960, 540, Policy::Placeholder);
        let changed = before
            .slots
            .iter()
            .zip(&after.slots)
            .filter(|(a, b)| a != b)
            .map(|(_, b)| (b.slot.as_str(), b.shows))
            .collect::<Vec<_>>();
        assert_eq!(changed, [("upper", Shows::Placeholder(Reason::Stalled))]);
        assert_eq!(
            after.slot("upper").map(|placed| placed.rect),
            Some(rect(640, 0, 320, 270))
        );
    }

    #[test]
    fn slots_may_name_inputs_that_are_not_attached() {
        let composition = resolve(&three_slots(), &[], 960, 540, Policy::Hide);
        assert!(
            composition
                .slots
                .iter()
                .all(|placed| placed.shows == Shows::Nothing(Reason::Detached))
        );
    }

    #[test]
    fn grids_are_as_square_as_the_count_allows_and_share_edges() {
        let inputs = ["a", "b", "c", "d", "e"]
            .map(|id| input(id, Availability::Live))
            .to_vec();
        let composition = resolve(&Layout::default(), &inputs, 1001, 601, Policy::Hide);
        let rects = composition
            .slots
            .iter()
            .map(|placed| placed.rect)
            .collect::<Vec<_>>();
        assert_eq!(
            rects,
            [
                rect(0, 0, 334, 301),
                rect(334, 0, 333, 301),
                rect(667, 0, 334, 301),
                rect(0, 301, 334, 300),
                rect(334, 301, 333, 300),
            ]
        );
    }

    #[test]
    fn presets_order_inputs_by_priority_then_id_and_skip_disabled_ones() {
        let mut inputs = vec![
            input("b", Availability::Live),
            input("a", Availability::Live),
            input("c", Availability::Live),
            input("d", Availability::Live),
        ];
        if let Some(c) = inputs.get_mut(2) {
            c.priority = 5;
        }
        if let Some(d) = inputs.get_mut(3) {
            d.enabled = false;
        }
        let layout = Layout {
            arrangement: Arrangement::Preset(Preset::Row),
            fit: Fit::Contain,
        };
        let composition = resolve(&layout, &inputs, 300, 100, Policy::Hide);
        let order = composition
            .slots
            .iter()
            .map(|placed| placed.slot.as_str())
            .collect::<Vec<_>>();
        assert_eq!(order, ["c", "a", "b"]);
        assert_eq!(composition.unassigned, ["d"]);
    }

    #[test]
    fn rows_divide_by_weight() {
        let mut inputs = vec![
            input("a", Availability::Live),
            input("b", Availability::Live),
        ];
        if let Some(a) = inputs.first_mut() {
            a.weight = 2.0;
        }
        let layout = Layout {
            arrangement: Arrangement::Preset(Preset::Row),
            fit: Fit::Contain,
        };
        let composition = resolve(&layout, &inputs, 960, 540, Policy::Hide);
        assert_eq!(
            composition.slot("a").map(|placed| placed.rect),
            Some(rect(0, 0, 640, 540))
        );
        assert_eq!(
            composition.slot("b").map(|placed| placed.rect),
            Some(rect(640, 0, 320, 540))
        );
    }

    #[test]
    fn spotlight_and_pip_place_the_first_input_large() {
        let inputs = ["a", "b", "c"]
            .map(|id| input(id, Availability::Live))
            .to_vec();
        let spotlight = Layout {
            arrangement: Arrangement::Preset(Preset::Spotlight),
            fit: Fit::Contain,
        };
        let composition = resolve(&spotlight, &inputs, 800, 600, Policy::Hide);
        let rects = composition
            .slots
            .iter()
            .map(|placed| placed.rect)
            .collect::<Vec<_>>();
        assert_eq!(
            rects,
            [
                rect(0, 0, 600, 600),
                rect(600, 0, 200, 300),
                rect(600, 300, 200, 300)
            ]
        );
        let pip = Layout {
            arrangement: Arrangement::Preset(Preset::PictureInPicture),
            fit: Fit::Contain,
        };
        let composition = resolve(&pip, &inputs, 800, 600, Policy::Hide);
        let rects = composition
            .slots
            .iter()
            .map(|placed| placed.rect)
            .collect::<Vec<_>>();
        assert_eq!(
            rects,
            [
                rect(0, 0, 800, 600),
                rect(580, 435, 200, 150),
                rect(360, 435, 200, 150)
            ]
        );
    }

    #[test]
    fn placeholders_cover_only_what_lies_under_them() {
        let pip = Layout {
            arrangement: Arrangement::Preset(Preset::PictureInPicture),
            fit: Fit::Contain,
        };
        let inputs = [
            input("a", Availability::Live),
            input("b", Availability::Stalled),
        ];
        let composition = resolve(&pip, &inputs, 800, 600, Policy::Placeholder);
        assert!(!composition.covers(0));
        assert!(
            composition.covers(1),
            "the stalled inset covers the main picture"
        );
        let inputs = [
            input("a", Availability::Stalled),
            input("b", Availability::Live),
        ];
        let composition = resolve(&pip, &inputs, 800, 600, Policy::Placeholder);
        assert!(
            !composition.covers(0),
            "nothing lies under the bottom layer"
        );
    }

    #[test]
    fn invalid_layouts_name_the_field_at_fault() {
        let cases = [
            (
                vec![
                    slot("a", None, 0.0, 0.0, 0.5, 1.0),
                    slot("a", None, 0.5, 0.0, 0.5, 1.0),
                ],
                ("duplicate-slot", "slots[1].id"),
            ),
            (
                vec![slot("a", None, 0.0, 0.0, 0.0, 1.0)],
                ("invalid-dimensions", "slots[0].width"),
            ),
            (
                vec![slot("a", None, 0.0, 0.0, 1.0, 1.1)],
                ("invalid-dimensions", "slots[0].height"),
            ),
            (
                vec![slot("a", None, f64::NAN, 0.0, 1.0, 1.0)],
                ("non-finite", "slots[0].x"),
            ),
            (
                vec![
                    slot("a", Some("cam"), 0.0, 0.0, 0.5, 1.0),
                    slot("b", Some("cam"), 0.5, 0.0, 0.5, 1.0),
                ],
                ("duplicate-input", "slots[1].input"),
            ),
            (
                vec![slot("", None, 0.0, 0.0, 1.0, 1.0)],
                ("invalid-id", "slots[0].id"),
            ),
            (
                vec![slot("a", None, 0.0, 0.0, 0.0001, 1.0)],
                ("invalid-dimensions", "slots[0]"),
            ),
        ];
        for (slots, (code, field)) in cases {
            let layout = Layout {
                arrangement: Arrangement::Slots(slots),
                fit: Fit::Contain,
            };
            let rejection = layout.validate((960, 540)).expect_err("invalid");
            assert_eq!((rejection.code, rejection.field.as_str()), (code, field));
        }
    }

    #[test]
    fn extreme_weights_keep_at_least_one_pixel() {
        let mut inputs = vec![
            input("a", Availability::Live),
            input("b", Availability::Live),
        ];
        if let Some(a) = inputs.first_mut() {
            a.weight = 0.001;
        }
        if let Some(b) = inputs.get_mut(1) {
            b.weight = 1000.0;
        }
        let layout = Layout {
            arrangement: Arrangement::Preset(Preset::Row),
            fit: Fit::Contain,
        };
        for reversed in [false, true] {
            let mut inputs = inputs.clone();
            if reversed {
                inputs.reverse();
                if let Some(first) = inputs.first_mut() {
                    first.priority = 1;
                }
            }
            let composition = resolve(&layout, &inputs, 320, 240, Policy::Hide);
            let mut right = 0;
            for placed in &composition.slots {
                assert!(placed.rect.width >= 1, "{:?}", composition.slots);
                assert_eq!(placed.rect.x, right, "adjacent: {:?}", composition.slots);
                right = placed.rect.x + placed.rect.width;
            }
            assert_eq!(right, 320, "the whole width: {:?}", composition.slots);
        }
    }

    #[test]
    fn picture_in_picture_shows_at_most_ten_inputs() {
        let inputs = (0..12)
            .map(|index| input(&format!("in-{index:02}"), Availability::Live))
            .collect::<Vec<_>>();
        let layout = Layout {
            arrangement: Arrangement::Preset(Preset::PictureInPicture),
            fit: Fit::Contain,
        };
        let composition = resolve(&layout, &inputs, 800, 600, Policy::Hide);
        assert_eq!(composition.slots.len(), MAX_PIP);
        assert_eq!(composition.unassigned, ["in-10", "in-11"]);
        let mut rects = composition
            .slots
            .iter()
            .map(|placed| placed.rect)
            .collect::<Vec<_>>();
        rects.dedup();
        assert_eq!(rects.len(), MAX_PIP, "no two insets share a place");
        assert!(composition.slots.iter().all(|placed| placed.rect.y >= 0));
    }

    #[test]
    fn odd_canvases_leave_no_seams() {
        let thirds = Layout {
            arrangement: Arrangement::Slots(vec![
                slot("a", None, 0.0, 0.0, 1.0 / 3.0, 1.0),
                slot("b", None, 1.0 / 3.0, 0.0, 1.0 / 3.0, 1.0),
                slot("c", None, 2.0 / 3.0, 0.0, 1.0 / 3.0, 1.0),
            ]),
            fit: Fit::Contain,
        };
        let composition = resolve(&thirds, &[], 1001, 7, Policy::Hide);
        let mut right = 0;
        for placed in &composition.slots {
            assert_eq!(
                placed.rect.x, right,
                "{} starts where the last ended",
                placed.slot
            );
            right = placed.rect.x + placed.rect.width;
        }
        assert_eq!(right, 1001);
    }
}
