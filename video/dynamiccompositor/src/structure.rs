//! Layouts, compositions and results as `GstStructure`s, the form the
//! element's action signals take and return.
//!
//! A layout, in the bracket syntax of `GStreamer` 1.20 and later:
//!
//! ```text
//! layout, type=slots, fit=fit, slots=<
//!     [slot, id=main, input=camera-1, x=0.0, y=0.0, width=0.5, height=1.0],
//!     [slot, id=side, x=0.5, y=0.0, width=0.5, height=1.0] >
//! layout, type=grid
//! ```
//!
//! A request wraps one with an optional expected revision:
//!
//! ```text
//! request, layout=[layout, type=row], expected-revision=(guint64)3
//! ```

use gst::glib;
use gst::prelude::*;

use crate::layout::{Area, Arrangement, Composition, Fit, Layout, Preset, Rejection, Slot};

fn number(structure: &gst::StructureRef, field: &str, path: &str) -> Result<f64, Rejection> {
    let value = structure.value(field).map_err(|_err| {
        Rejection::new(
            "missing-field",
            format!("{path}.{field}"),
            "a number is required",
        )
    })?;
    if let Ok(number) = value.get::<f64>() {
        return Ok(number);
    }
    if let Ok(number) = value.get::<i32>() {
        return Ok(f64::from(number));
    }
    if let Ok(number) = value.get::<f32>() {
        return Ok(f64::from(number));
    }
    Err(Rejection::new(
        "invalid-type",
        format!("{path}.{field}"),
        "a number is required",
    ))
}

fn string(
    structure: &gst::StructureRef,
    field: &str,
    path: &str,
) -> Result<Option<String>, Rejection> {
    match structure.value(field) {
        Err(_) => Ok(None),
        Ok(value) => value.get::<Option<String>>().map_err(|_err| {
            Rejection::new(
                "invalid-type",
                format!("{path}{field}"),
                "a string is required",
            )
        }),
    }
}

fn fit(structure: &gst::StructureRef, path: &str) -> Result<Option<Fit>, Rejection> {
    let Some(text) = string(structure, "fit", path)? else {
        return Ok(None);
    };
    Fit::parse(&text).map(Some).ok_or_else(|| {
        Rejection::new(
            "unsupported-fit",
            format!("{path}fit"),
            format!("fit is fit or stretch, not {text:?}"),
        )
    })
}

fn reject_unknown(
    structure: &gst::StructureRef,
    known: &[&str],
    path: &str,
) -> Result<(), Rejection> {
    match structure
        .fields()
        .find(|field| !known.contains(&field.as_str()))
    {
        Some(field) => Err(Rejection::new(
            "unknown-field",
            format!("{path}{field}"),
            format!("{field:?} is not one of {known:?}"),
        )),
        None => Ok(()),
    }
}

fn slot(structure: &gst::StructureRef, path: &str) -> Result<Slot, Rejection> {
    reject_unknown(
        structure,
        &["id", "input", "x", "y", "width", "height", "fit"],
        &format!("{path}."),
    )?;
    let id = string(structure, "id", &format!("{path}."))?
        .ok_or_else(|| Rejection::new("missing-field", format!("{path}.id"), "a slot has an ID"))?;
    Ok(Slot {
        id,
        input: string(structure, "input", &format!("{path}."))?,
        area: Area {
            x: number(structure, "x", path)?,
            y: number(structure, "y", path)?,
            width: number(structure, "width", path)?,
            height: number(structure, "height", path)?,
        },
        fit: fit(structure, &format!("{path}."))?,
    })
}

/// Read a layout.
pub fn layout(structure: &gst::StructureRef) -> Result<Layout, Rejection> {
    let kind = string(structure, "type", "")?
        .ok_or_else(|| Rejection::new("missing-field", "type", "a layout has a type"))?;
    let fit = fit(structure, "")?.unwrap_or_default();
    let arrangement = if let Some(preset) = Preset::parse(&kind) {
        reject_unknown(structure, &["type", "fit"], "")?;
        Arrangement::Preset(preset)
    } else if kind == "manual" {
        reject_unknown(structure, &["type", "fit"], "")?;
        Arrangement::Manual
    } else if kind == "slots" {
        reject_unknown(structure, &["type", "fit", "slots"], "")?;
        let value = structure
            .value("slots")
            .map_err(|_err| Rejection::new("missing-field", "slots", "a list of slots"))?;
        let slots = value.get::<gst::Array>().map_err(|_err| {
            Rejection::new("invalid-type", "slots", "slots is an array of structures")
        })?;
        let slots = slots
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let path = format!("slots[{index}]");
                let structure = value.get::<gst::Structure>().map_err(|_err| {
                    Rejection::new("invalid-type", path.clone(), "a slot is a structure")
                })?;
                slot(&structure, &path)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Arrangement::Slots(slots)
    } else {
        return Err(Rejection::new(
            "unsupported-type",
            "type",
            format!(
                "a layout's type is one of grid, row, column, spotlight, pip, manual or slots, \
                 not {kind:?}"
            ),
        ));
    };
    Ok(Layout { arrangement, fit })
}

/// Read a request: a layout and the revision it expects to replace. A
/// bare layout is a request that expects nothing.
pub fn request(structure: &gst::StructureRef) -> Result<(Layout, Option<u64>), Rejection> {
    if structure.name() == "layout" {
        return Ok((layout(structure)?, None));
    }
    reject_unknown(structure, &["layout", "expected-revision"], "")?;
    let inner = structure
        .get::<gst::Structure>("layout")
        .map_err(|_err| Rejection::new("missing-field", "layout", "a layout structure"))?;
    let layout = layout(&inner).map_err(|rejection| Rejection {
        field: if rejection.field.is_empty() {
            "layout".to_owned()
        } else {
            format!("layout.{}", rejection.field)
        },
        ..rejection
    })?;
    let expected = match structure.value("expected-revision") {
        Err(_) => None,
        Ok(value) => Some(
            value
                .get::<u64>()
                .ok()
                .or_else(|| value.get::<u32>().ok().map(u64::from))
                .or_else(|| value.get::<i64>().ok().and_then(|v| u64::try_from(v).ok()))
                .or_else(|| value.get::<i32>().ok().and_then(|v| u64::try_from(v).ok()))
                .ok_or_else(|| {
                    Rejection::new(
                        "invalid-type",
                        "expected-revision",
                        "a revision is a whole number from 0",
                    )
                })?,
        ),
    };
    Ok((layout, expected))
}

/// A layout as a structure, as [`layout`] reads it.
pub fn from_layout(layout: &Layout) -> gst::Structure {
    let kind = match &layout.arrangement {
        Arrangement::Preset(preset) => preset.as_str(),
        Arrangement::Manual => "manual",
        Arrangement::Slots(_) => "slots",
    };
    let mut structure = gst::Structure::builder("layout")
        .field("type", kind)
        .field("fit", layout.fit.as_str())
        .build();
    if let Arrangement::Slots(slots) = &layout.arrangement {
        let slots = slots
            .iter()
            .map(|slot| {
                gst::Structure::builder("slot")
                    .field("id", &slot.id)
                    .field_if_some("input", slot.input.as_ref())
                    .field("x", slot.area.x)
                    .field("y", slot.area.y)
                    .field("width", slot.area.width)
                    .field("height", slot.area.height)
                    .field_if_some("fit", slot.fit.map(Fit::as_str))
                    .build()
                    .to_send_value()
            })
            .collect::<Vec<_>>();
        structure.set("slots", gst::Array::from_values(slots));
    }
    structure
}

fn int(value: i64) -> i32 {
    i32::try_from(value).unwrap_or(if value < 0 { i32::MIN } else { i32::MAX })
}

/// A composition as a structure.
pub fn from_composition(composition: &Composition) -> gst::Structure {
    let slots = composition
        .slots
        .iter()
        .map(|placed| {
            gst::Structure::builder("slot")
                .field("id", &placed.slot)
                .field_if_some("input", placed.input.as_ref())
                .field("x", int(placed.rect.x))
                .field("y", int(placed.rect.y))
                .field("width", int(placed.rect.width))
                .field("height", int(placed.rect.height))
                .field("layer", placed.layer)
                .field("fit", placed.fit.as_str())
                .field("alpha", crate::layout::alpha_of(placed.alpha))
                .field("shows", placed.shows.as_str())
                .field_if_some(
                    "reason",
                    placed.shows.reason().map(crate::layout::Reason::as_str),
                )
                .build()
                .to_send_value()
        })
        .collect::<Vec<_>>();
    gst::Structure::builder("composition")
        .field("width", composition.width)
        .field("height", composition.height)
        .field("slots", gst::Array::from_values(slots))
        .field(
            "unassigned",
            gst::Array::new(composition.unassigned.iter().map(String::as_str)),
        )
        .build()
}

/// A refused request's result.
pub fn rejected(status: &str, revision: u64, rejection: &Rejection) -> gst::Structure {
    gst::Structure::builder("result")
        .field("status", status)
        .field("revision", revision)
        .field("code", rejection.code)
        .field("field", &rejection.field)
        .field("message", &rejection.message)
        .build()
}

pub fn ok(status: &str, revision: u64) -> gst::Structure {
    gst::Structure::builder("result")
        .field("status", status)
        .field("revision", revision)
        .build()
}

/// Read a signal argument that should be a structure.
pub fn argument(value: Option<&glib::Value>) -> Result<gst::Structure, Rejection> {
    value
        .and_then(|value| value.get::<Option<gst::Structure>>().ok().flatten())
        .ok_or_else(|| Rejection::new("missing-request", "", "a request structure is required"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init() {
        gst::init().expect("GStreamer");
    }

    #[test]
    fn layouts_survive_a_round_trip() {
        init();
        let text = "layout, type=slots, fit=stretch, slots=< \
                    [slot, id=main, input=camera-1, x=0.0, y=0.0, width=0.5, height=1], \
                    [slot, id=side, x=0.5, y=0.0, width=0.5, height=1.0, fit=fit] >";
        let structure = text.parse::<gst::Structure>().expect("structure");
        let parsed = layout(&structure).expect("layout");
        assert!(matches!(&parsed.arrangement, Arrangement::Slots(slots) if slots.len() == 2));
        assert_eq!(parsed.fit, Fit::Stretch);
        assert_eq!(layout(&from_layout(&parsed)).expect("again"), parsed);
    }

    #[test]
    fn requests_carry_an_expected_revision() {
        init();
        let structure = "request, layout=[layout, type=row], expected-revision=(guint64)3"
            .parse::<gst::Structure>()
            .expect("structure");
        let (parsed, expected) = request(&structure).expect("request");
        assert_eq!(parsed.arrangement, Arrangement::Preset(Preset::Row));
        assert_eq!(expected, Some(3));
    }

    #[test]
    fn bad_fields_are_named() {
        init();
        let cases = [
            ("layout, type=(string)tree", ("unsupported-type", "type")),
            ("layout, fit=(string)fit", ("missing-field", "type")),
            (
                "layout, type=(string)grid, fit=(string)crop",
                ("unsupported-fit", "fit"),
            ),
            (
                "layout, type=(string)grid, colour=(int)1",
                ("unknown-field", "colour"),
            ),
            (
                "layout, type=slots, slots=<[slot, id=a, x=0.0, y=0.0, width=1.0]>",
                ("missing-field", "slots[0].height"),
            ),
            (
                "request, layout=[layout, type=slots]",
                ("missing-field", "layout.slots"),
            ),
        ];
        for (text, (code, field)) in cases {
            let structure = text.parse::<gst::Structure>().expect(text);
            let rejection = request(&structure).expect_err(text);
            assert_eq!(
                (rejection.code, rejection.field.as_str()),
                (code, field),
                "{text}"
            );
        }
    }
}
