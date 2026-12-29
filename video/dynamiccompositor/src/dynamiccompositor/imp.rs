use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::time::Duration;

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;

use super::{Availability, CAT, DynamicCompositorPad, LayoutKind, Policy};
use crate::layout::{
    self, Arrangement, Composition, Fit, Layout, Preset, Rejection, Shows, alpha_of,
};
use crate::structure;

const DEFAULT_WIDTH: i32 = 1280;
const DEFAULT_HEIGHT: i32 = 720;
const DEFAULT_STALL_TIMEOUT: u64 = 2_000_000_000;
const DEFAULT_BACKGROUND: u32 = 0xff00_0000;

/// Frames an input's queue holds; older ones are dropped, as live
/// monitoring wants the newest.
const QUEUE_BUFFERS: u32 = 2;

/// How long a frame waits for another thread to finish applying a plan.
const APPLY_WAIT: Duration = Duration::from_millis(100);

/// The bottom layer, under every slot.
const BACKGROUND_ZORDER: u32 = 0;

/// The fallback's layer, over everything, shown only while no input is.
/// The mixer orders layers by a signed difference: higher wraps around.
const FALLBACK_ZORDER: u32 = 0x7fff_ffff;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn default_output_caps() -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .field("width", DEFAULT_WIDTH)
        .field("height", DEFAULT_HEIGHT)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build()
}

/// Canvas size and rate of fixed raw video caps; square pixels are added
/// when the caps leave them out.
fn canvas(caps: &gst::Caps) -> Result<(gst::Caps, u32, u32), String> {
    let structure = caps
        .structure(0)
        .filter(|_| caps.size() == 1)
        .ok_or("output-caps has one structure")?;
    if structure.name() != "video/x-raw" {
        return Err("output-caps is video/x-raw".to_owned());
    }
    if caps
        .features(0)
        .is_some_and(|features| !features.is_equal(&gst::CapsFeatures::new_empty()))
    {
        return Err("output-caps is in system memory".to_owned());
    }
    let size = |field: &str| {
        structure
            .get::<i32>(field)
            .ok()
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| format!("output-caps has a fixed {field} above 0"))
    };
    let width = size("width")?;
    let height = size("height")?;
    let rate = structure
        .get::<gst::Fraction>("framerate")
        .ok()
        .filter(|rate| rate.numer() > 0 && rate.denom() > 0)
        .ok_or("output-caps has a fixed frame rate above 0")?;
    let mut caps = caps.clone();
    if let Some(structure) = caps.make_mut().structure_mut(0) {
        if !structure.has_field("pixel-aspect-ratio") {
            structure.set("pixel-aspect-ratio", gst::Fraction::new(1, 1));
        }
        structure.set("framerate", rate);
    }
    Ok((caps, width, height))
}

struct Settings {
    output_caps: gst::Caps,
    width: u32,
    height: u32,
    policy: Policy,
    stall_timeout: u64,
    background: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            output_caps: default_output_caps(),
            width: DEFAULT_WIDTH.unsigned_abs(),
            height: DEFAULT_HEIGHT.unsigned_abs(),
            policy: Policy::default(),
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            background: DEFAULT_BACKGROUND,
        }
    }
}

/// What the probes of one attachment saw. Each attachment has its own, so
/// a late callback of a released pad changes nothing that is still used.
#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts a probe and the worker exchange"
)]
struct Observed {
    /// Running time of the last valid frame.
    last: Option<u64>,
    /// `last` is to be reset to the current running time: after a resume, a
    /// flush, or a frame seen while no clock ran.
    rebase: bool,
    ended: bool,
    /// The worker last judged the input live.
    live: bool,
    /// A probe woke the worker, which has not looked yet.
    woken: bool,
    /// The input's picture size, from its caps.
    size: Option<(i64, i64)>,
    /// A valid frame came since the worker last looked.
    fresh: bool,
}

/// One request pad and what it drives.
struct Attached {
    pad: DynamicCompositorPad,
    generation: u64,
    branch: Branch,
    observed: Arc<Mutex<Observed>>,
    availability: Availability,
    /// The picture size the composition was resolved with.
    size: Option<(i64, i64)>,
    /// The input ID, once linked.
    id: Option<String>,
}

/// A layer showing the background colour over a slot whose input cannot
/// be drawn, fed by the background's `tee`.
struct Cover {
    feed: gst::Pad,
    mixer_pad: gst::Pad,
}

/// What a request pad drives: a queue that keeps the newest frames, a
/// converter for formats the mixer cannot take, and a mixer pad.
struct Branch {
    queue: gst::Element,
    convert: gst::Element,
    mixer_pad: gst::Pad,
}

/// The fallback pad and its branch.
struct Fallback {
    pad: gst::GhostPad,
    branch: Branch,
}

/// One mixer pad's properties.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Props {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    alpha: f64,
    zorder: u32,
    keep_aspect: bool,
}

impl Props {
    fn hidden(zorder: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            alpha: 0.0,
            zorder,
            keep_aspect: true,
        }
    }

    fn set_on(&self, pad: &gst::Pad) {
        pad.set_property("xpos", self.x);
        pad.set_property("ypos", self.y);
        pad.set_property("width", self.width);
        pad.set_property("height", self.height);
        pad.set_property("alpha", self.alpha);
        pad.set_property("zorder", self.zorder);
        pad.set_property_from_str(
            "sizing-policy",
            if self.keep_aspect {
                "keep-aspect-ratio"
            } else {
                "none"
            },
        );
    }
}

/// A composition to draw and the mixer pads of the inputs it was resolved
/// for, taken under the state lock so the plan can be made without it.
struct Snapshot {
    sequence: u64,
    composition: Composition,
    inputs: Vec<(Option<String>, gst::Pad)>,
    /// The fallback's mixer pad, when there is one.
    fallback: Option<gst::Pad>,
}

/// Every mixer pad's properties for one composition.
struct Plan {
    sequence: u64,
    pads: Vec<(gst::Pad, Props)>,
    /// Placeholder layers it uses, from the first.
    covers: usize,
}

/// Plans waiting for a frame boundary, and what each mixer pad has.
#[derive(Default)]
struct Applier {
    pending: Option<Plan>,
    applied: HashMap<gst::Pad, Props>,
    /// The newest plan scheduled; older ones arriving late are dropped.
    latest: u64,
    /// Placeholder layers the newest plan uses.
    covers: usize,
    /// A plan applied after the last frame: the next frame is its first.
    awaiting: Option<u64>,
    /// The thread drawing frames: it cannot wait for one.
    drawing: Option<std::thread::ThreadId>,
    /// The sequence of the newest plan drawn, and the PTS of its first
    /// frame when one was drawn.
    shown: (u64, Option<gst::ClockTime>),
    /// Mixer pads of inputs being released: hidden by every plan until
    /// they are gone, whichever plan is drawn first.
    retiring: Vec<gst::Pad>,
    /// A thread is setting a plan's properties; others leave their plans
    /// pending for it, so plans apply one at a time and in order.
    applying: bool,
}

impl Applier {
    /// What `plan` changes, recorded as applied. The caller sets the
    /// properties once no lock is held, as their notifications may call
    /// back into the element. Released pads are left alone.
    fn changes(&mut self, plan: Plan) -> Vec<(gst::Pad, Props)> {
        let mut changes = Vec::new();
        let retiring = self
            .retiring
            .iter()
            .map(|pad| (pad.clone(), Props::hidden(1)));
        let pads = plan.pads.into_iter().chain(retiring.collect::<Vec<_>>());
        for (pad, props) in pads {
            if pad.parent().is_some() && self.applied.get(&pad) != Some(&props) {
                self.applied.insert(pad.clone(), props);
                changes.push((pad, props));
            }
        }
        changes
    }
}

fn set_all(changes: &[(gst::Pad, Props)]) {
    for (pad, props) in changes {
        props.set_on(pad);
    }
}

#[derive(Default)]
struct State {
    inputs: Vec<Attached>,
    layout: Layout,
    revision: u64,
    composition: Composition,
    sequence: u64,
    next_generation: u64,
    /// Goes up with every new session, so a health check still running
    /// from the old one publishes nothing.
    session: u64,
    /// The next pad gets this number, so a released pad's name is not
    /// reused by a later one.
    next_pad: u32,
    fallback: Option<Fallback>,
    /// Whether the composition last resolved was planned with a fallback.
    planned_fallback: bool,
}

struct Children {
    background: gst::Element,
    background_caps: gst::Element,
    tee: gst::Element,
    mixer: gst::Element,
    output: gst::Element,
}

enum Wake {
    Look,
    Stop,
}

/// The health thread, reached through its channel. It is never joined:
/// it may be the thread stopping the element, from a notification, and it
/// holds only a weak reference, so it ends on its own.
struct Worker {
    wake: mpsc::Sender<Wake>,
}

/// Messages to post once no lock is held.
type Notes = Vec<gst::Structure>;

#[derive(Default)]
pub struct DynamicCompositor {
    settings: Mutex<Settings>,
    state: Mutex<State>,
    children: OnceLock<Result<Children, String>>,
    applier: Arc<(Mutex<Applier>, Condvar)>,
    covers: Mutex<Vec<Cover>>,
    /// Held while a pad of the background's tee is requested, and while its
    /// pads are listed.
    tee_pads: Arc<Mutex<()>>,
    /// The background's EOS once it ended: nothing follows it, so a layer
    /// added later is given it.
    background_eos: Arc<Mutex<Option<gst::Event>>>,
    /// Plans being made; placeholder layers are not released meanwhile.
    building: AtomicUsize,
    /// A trim was skipped while a plan was being made; the last one to
    /// finish does it.
    trim_deferred: AtomicBool,
    worker: Mutex<Option<Worker>>,
}

fn make(factory: &str, name: &str) -> Result<gst::Element, String> {
    gst::ElementFactory::make(factory)
        .name(name)
        .build()
        .map_err(|_err| format!("no {factory} element; is its plugin installed?"))
}

/// The background's caps: the canvas in the output format, or in I420
/// when the output names none, so the mixer starts from a cheap opaque
/// format rather than the widest it knows.
fn canvas_caps(caps: &gst::Caps) -> gst::Caps {
    let mut background = caps.clone();
    if let Some(structure) = background.make_mut().structure_mut(0)
        && !structure.has_field("format")
    {
        structure.set("format", "I420");
    }
    background
}

/// Running time on `element`'s clock, while it has one.
fn running_time(element: &gst::Element) -> Option<u64> {
    let clock = element.clock()?;
    let base = element.base_time()?;
    clock.time().checked_sub(base).map(gst::ClockTime::nseconds)
}

impl DynamicCompositor {
    fn children(&self) -> Result<&Children, String> {
        self.children
            .get()
            .ok_or_else(|| "not constructed".to_owned())?
            .as_ref()
            .map_err(Clone::clone)
    }

    fn build_children(&self) -> Result<Children, String> {
        let obj = self.obj();
        let (caps, background) = {
            let settings = lock(&self.settings);
            (settings.output_caps.clone(), settings.background)
        };
        let source = make("videotestsrc", "background")?;
        source.set_property("is-live", true);
        source.set_property_from_str("pattern", "solid-color");
        source.set_property("foreground-color", background);
        let background_caps = make("capsfilter", "background-caps")?;
        background_caps.set_property("caps", canvas_caps(&caps));
        let tee = make("tee", "background-tee")?;
        tee.set_property("allow-not-linked", true);
        let mixer = make("compositor", "mixer")?;
        mixer.set_property_from_str("background", "black");
        let output = make("capsfilter", "output-caps")?;
        output.set_property("caps", &caps);
        obj.add_many([&source, &background_caps, &tee, &mixer, &output])
            .map_err(|err| err.to_string())?;
        gst::Element::link_many([&source, &background_caps, &tee])
            .map_err(|err| err.to_string())?;
        mixer.link(&output).map_err(|err| err.to_string())?;
        self.catch_up_layers(&tee)?;
        let feed = tee
            .request_pad_simple("src_%u")
            .ok_or("the tee gave no pad")?;
        let bottom = mixer
            .request_pad_simple("sink_%u")
            .ok_or("the compositor gave no pad")?;
        bottom.set_property("zorder", BACKGROUND_ZORDER);
        feed.link(&bottom).map_err(|err| err.to_string())?;
        let target = output.static_pad("src").ok_or("no output pad")?;
        let src = obj.static_pad("src").ok_or("no src pad")?;
        src.downcast_ref::<gst::GhostPad>()
            .ok_or("src is not a ghost pad")?
            .set_target(Some(&target))
            .map_err(|err| err.to_string())?;
        // The mixer picks the format and colorimetry that suit most input
        // pixels and changes them as inputs come and go. The first caps
        // negotiated stay for the session, so what follows is not
        // reconfigured.
        let weak = obj.downgrade();
        mixer
            .static_pad("src")
            .ok_or("no mixer src pad")?
            .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_pad, info| {
                if let Some(gst::PadProbeData::Event(event)) = &info.data
                    && let gst::EventView::Caps(caps) = event.view()
                    && let Some(obj) = weak.upgrade()
                {
                    obj.imp().pin_caps(caps.caps());
                }
                gst::PadProbeReturn::Ok
            });
        // Plans apply between frames: the mixer has drawn this buffer and
        // draws the next only after this push returns.
        let applier = Arc::clone(&self.applier);
        mixer
            .static_pad("src")
            .ok_or("no mixer src pad")?
            .add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
                if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data {
                    let (mutex, shown) = &*applier;
                    let changes = {
                        // Another thread is applying a plan, as the
                        // pipeline starts playing: let it finish before
                        // the next frame is drawn, within reason.
                        let (mut applier, _) = shown
                            .wait_timeout_while(lock(mutex), APPLY_WAIT, |applier| applier.applying)
                            .unwrap_or_else(PoisonError::into_inner);
                        applier.drawing = Some(std::thread::current().id());
                        if let Some(sequence) = applier.awaiting.take() {
                            applier.shown = (sequence, buffer.pts());
                            shown.notify_all();
                        }
                        if applier.applying {
                            None
                        } else {
                            let plan = applier.pending.take();
                            plan.map(|plan| {
                                applier.applying = true;
                                applier.awaiting = Some(plan.sequence);
                                applier.changes(plan)
                            })
                        }
                    };
                    if let Some(changes) = changes {
                        set_all(&changes);
                        lock(mutex).applying = false;
                        shown.notify_all();
                    }
                }
                gst::PadProbeReturn::Ok
            });
        Ok(Children {
            background: source,
            background_caps,
            tee,
            mixer,
            output,
        })
    }

    /// Give pads of the background's `tee` the events they missed. The tee
    /// passes an event on to the pads it has, and keeps it for later ones
    /// only afterwards: a pad requested in between misses it, and the mixer
    /// crashes once it shows a layer without a format.
    fn catch_up_layers(&self, tee: &gst::Element) -> Result<(), String> {
        let tee_pads = Arc::clone(&self.tee_pads);
        let background_eos = Arc::clone(&self.background_eos);
        let weak = tee.downgrade();
        tee.static_pad("sink").ok_or("no tee sink pad")?.add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM
                | gst::PadProbeType::EVENT_FLUSH
                | gst::PadProbeType::BUFFER,
            move |sink, info| {
                // Events out of band come from other threads.
                if let Some(gst::PadProbeData::Event(event)) = &info.data
                    && !event.is_serialized()
                {
                    return gst::PadProbeReturn::Ok;
                }
                // Before the tee passes it on: a layer linked too late to
                // get EOS from there finds it here.
                if let Some(gst::PadProbeData::Event(event)) = &info.data {
                    match event.type_() {
                        gst::EventType::Eos => {
                            *lock(&background_eos) = Some(event.clone());
                        }
                        gst::EventType::StreamStart => *lock(&background_eos) = None,
                        gst::EventType::FlushStop => {
                            *lock(&background_eos) = None;
                            return gst::PadProbeReturn::Ok;
                        }
                        _ => {}
                    }
                }
                // What passed before is kept by now, and what a pad missed
                // goes out ahead of what comes next.
                if let Some(tee) = weak.upgrade() {
                    let pads = {
                        let _requesting = lock(&tee_pads);
                        tee.src_pads()
                    };
                    // With no lock held: notifications may call back.
                    for pad in pads {
                        resend_missed::<gst::event::StreamStart>(sink, &pad);
                        resend_missed::<gst::event::Caps>(sink, &pad);
                        resend_missed::<gst::event::Segment>(sink, &pad);
                    }
                }
                gst::PadProbeReturn::Ok
            },
        );
        Ok(())
    }

    /// The resolver's view of the linked inputs.
    fn views(state: &State) -> Vec<layout::Input> {
        state
            .inputs
            .iter()
            .filter_map(|input| {
                let id = input.id.clone()?;
                let settings = input.pad.settings();
                let mut placement = settings.placement;
                // 0 means the input's own size, once its caps say it.
                if let Some((width, height)) = input.size {
                    if placement.width == 0 {
                        placement.width = width;
                    }
                    if placement.height == 0 {
                        placement.height = height;
                    }
                }
                Some(layout::Input {
                    id,
                    availability: input.availability,
                    enabled: settings.enabled,
                    priority: settings.priority,
                    weight: settings.weight,
                    placement,
                })
            })
            .collect()
    }

    /// Resolve the composition again; when it changed, note it and return
    /// what the plan to draw it needs.
    fn recompute(&self, state: &mut State, notes: &mut Notes) -> Option<Snapshot> {
        let (width, height, policy) = {
            let settings = lock(&self.settings);
            (settings.width, settings.height, settings.policy)
        };
        let composition =
            layout::resolve(&state.layout, &Self::views(state), width, height, policy);
        let fallback = state
            .fallback
            .as_ref()
            .map(|fallback| fallback.branch.mixer_pad.clone());
        if composition == state.composition
            && state.sequence > 0
            && fallback.is_some() == state.planned_fallback
        {
            return None;
        }
        state.composition = composition;
        state.planned_fallback = fallback.is_some();
        state.sequence += 1;
        notes.push(
            gst::Structure::builder("dynamiccompositor-composition-changed")
                .field("sequence", state.sequence)
                .field("layout-revision", state.revision)
                .build(),
        );
        Some(Snapshot {
            sequence: state.sequence,
            composition: state.composition.clone(),
            inputs: state
                .inputs
                .iter()
                .map(|input| (input.id.clone(), input.branch.mixer_pad.clone()))
                .collect(),
            fallback,
        })
    }

    /// The plan drawing `snapshot`, with as many placeholder layers as it
    /// needs. Made with no lock held: new layers are requested pads.
    fn plan(&self, snapshot: &Snapshot) -> Option<Plan> {
        let mixer = self.children().ok()?.mixer.clone();
        let tee = self.children().ok()?.tee.clone();
        let composition = &snapshot.composition;
        let zorder = |layer: u32, cover: bool| {
            let base = layer.saturating_mul(2).saturating_add(1);
            if cover { base } else { base.saturating_add(1) }
        };
        let mut pads = Vec::new();
        for (id, mixer_pad) in &snapshot.inputs {
            let placed = id.as_ref().and_then(|id| {
                composition
                    .slots
                    .iter()
                    .find(|placed| placed.input.as_ref() == Some(id))
            });
            let props = match placed {
                Some(placed) => Props {
                    x: clamp(placed.rect.x),
                    y: clamp(placed.rect.y),
                    width: clamp(placed.rect.width),
                    height: clamp(placed.rect.height),
                    alpha: if placed.shows == Shows::Input {
                        alpha_of(placed.alpha)
                    } else {
                        0.0
                    },
                    zorder: zorder(placed.layer, false),
                    keep_aspect: placed.fit == Fit::Contain,
                },
                None => Props::hidden(1),
            };
            pads.push((mixer_pad.clone(), props));
        }
        // One layer per slot with another under it, shown only while the
        // slot needs covering.
        let covered = composition
            .slots
            .iter()
            .enumerate()
            .filter(|(index, _)| composition.overlaps_below(*index))
            .map(|(index, placed)| (placed, composition.covers(index)))
            .collect::<Vec<_>>();
        while lock(&self.covers).len() < covered.len() {
            match self.add_cover(&tee, &mixer) {
                Ok(cover) => lock(&self.covers).push(cover),
                Err(err) => {
                    gst::warning!(CAT, imp = self, "adding a placeholder layer: {err}");
                    break;
                }
            }
        }
        let covers = lock(&self.covers)
            .iter()
            .map(|cover| cover.mixer_pad.clone())
            .collect::<Vec<_>>();
        for (index, cover) in covers.iter().enumerate() {
            let props = match covered.get(index) {
                Some((placed, shown)) => Props {
                    x: clamp(placed.rect.x),
                    y: clamp(placed.rect.y),
                    width: clamp(placed.rect.width),
                    height: clamp(placed.rect.height),
                    alpha: if *shown { 1.0 } else { 0.0 },
                    zorder: zorder(placed.layer, true),
                    keep_aspect: false,
                },
                None => Props::hidden(BACKGROUND_ZORDER),
            };
            pads.push((cover.clone(), props));
        }
        if let Some(fallback) = &snapshot.fallback {
            let (width, height) = {
                let settings = lock(&self.settings);
                (settings.width, settings.height)
            };
            let props = if draws_input(composition) {
                Props::hidden(FALLBACK_ZORDER)
            } else {
                Props {
                    x: 0,
                    y: 0,
                    width: clamp(i64::from(width)),
                    height: clamp(i64::from(height)),
                    alpha: 1.0,
                    zorder: FALLBACK_ZORDER,
                    keep_aspect: true,
                }
            };
            pads.push((fallback.clone(), props));
        }
        Some(Plan {
            sequence: snapshot.sequence,
            pads,
            covers: covered.len(),
        })
    }

    fn add_cover(&self, tee: &gst::Element, mixer: &gst::Element) -> Result<Cover, String> {
        let feed = {
            let _passing = lock(&self.tee_pads);
            tee.request_pad_simple("src_%u")
                .ok_or("the tee gave no pad")?
        };
        let Some(mixer_pad) = mixer.request_pad_simple("sink_%u") else {
            tee.release_request_pad(&feed);
            return Err("the compositor gave no pad".to_owned());
        };
        Props::hidden(BACKGROUND_ZORDER).set_on(&mixer_pad);
        if let Err(err) = feed.link(&mixer_pad) {
            tee.release_request_pad(&feed);
            mixer.release_request_pad(&mixer_pad);
            return Err(err.to_string());
        }
        // The mixer ends once all its layers did. Not through the tee's pad,
        // which would send STREAM_START first and wake an ended mixer.
        let ended = lock(&self.background_eos).is_some();
        if ended {
            // The pad's stream lock first: the background's thread may hold
            // it, in a notification that adds a layer too. With both held,
            // a background starting again clears the EOS afterwards.
            let _stream = mixer_pad.stream_lock();
            let eos = lock(&self.background_eos);
            if let Some(eos) = &*eos {
                mixer_pad.send_event(eos.clone());
            }
        }
        Ok(Cover { feed, mixer_pad })
    }

    /// Release placeholder layers the newest plan does not use. Called
    /// once that plan is drawn, so they are hidden already.
    fn trim_covers(&self) {
        let Ok(children) = self.children() else {
            return;
        };
        let playing = self.obj().current_state() == gst::State::Playing;
        let surplus = {
            // Checked under the layers' lock, which a plan takes to see
            // the layers after it counts itself as building; what the
            // newest plan uses is read after that check.
            let mut covers = lock(&self.covers);
            let building = self.building.load(Ordering::SeqCst) > 0;
            let (used, drawn) = {
                let applier = lock(&self.applier.0);
                (
                    applier.covers,
                    !playing || applier.shown.0 >= applier.latest,
                )
            };
            if building || !drawn {
                self.trim_deferred.store(true, Ordering::SeqCst);
                return;
            }
            let keep = used.min(covers.len());
            covers.split_off(keep)
        };
        for cover in surplus {
            children.tee.release_request_pad(&cover.feed);
            children.mixer.release_request_pad(&cover.mixer_pad);
            lock(&self.applier.0).applied.remove(&cover.mixer_pad);
        }
    }

    /// Draw `snapshot` from the next frame on, with `retired` hidden;
    /// while not playing, at once. Returns the sequence to wait for when
    /// it waits for a frame. A plan older than one scheduled already is
    /// dropped, so plans made on several threads apply in order.
    fn schedule(&self, snapshot: Option<Snapshot>, retired: Option<&gst::Pad>) -> Option<u64> {
        if let Some(retired) = retired {
            lock(&self.applier.0).retiring.push(retired.clone());
        }
        let snapshot = snapshot?;
        self.building.fetch_add(1, Ordering::SeqCst);
        let plan = self.plan(&snapshot);
        let playing = self.obj().current_state() == gst::State::Playing;
        let scheduled = plan.map(|plan| {
            let mut applier = lock(&self.applier.0);
            let sequence = plan.sequence;
            if sequence <= applier.latest {
                // A newer plan was scheduled meanwhile; it hides what this
                // one would have, so wait for that one instead.
                return applier.latest;
            }
            applier.latest = sequence;
            applier.covers = plan.covers;
            applier.pending = Some(plan);
            sequence
        });
        // Only once the plan and its layer count are published may layers
        // beyond it go.
        let last = self.building.fetch_sub(1, Ordering::SeqCst) == 1;
        if !playing {
            self.drain();
        }
        if last && self.trim_deferred.swap(false, Ordering::SeqCst) {
            if let Some(sequence) = scheduled.filter(|_| playing) {
                self.wait_shown(sequence);
            }
            self.trim_covers();
        }
        scheduled.filter(|_| playing)
    }

    /// Apply pending plans now, outside PLAYING. One thread applies at a
    /// time: a plan scheduled from a notification during it is applied by
    /// the same loop afterwards, so the newest plan is the one in place.
    fn drain(&self) {
        let (mutex, done) = &*self.applier;
        loop {
            let (sequence, changes) = {
                let mut applier = lock(mutex);
                if applier.applying {
                    return;
                }
                let Some(plan) = applier.pending.take() else {
                    return;
                };
                applier.applying = true;
                (plan.sequence, applier.changes(plan))
            };
            set_all(&changes);
            let mut applier = lock(mutex);
            applier.applying = false;
            // Complete now: the next frame, if one comes, is its first.
            applier.awaiting = Some(sequence);
            done.notify_all();
        }
    }

    /// Wait until the plan `sequence` is drawn, at most three frames or half
    /// a second, whichever is longer.
    fn wait_shown(&self, sequence: u64) {
        let period = {
            let settings = lock(&self.settings);
            settings
                .output_caps
                .structure(0)
                .and_then(|structure| structure.get::<gst::Fraction>("framerate").ok())
                .filter(|rate| rate.numer() > 0)
                .map_or(Duration::from_millis(100), |rate| {
                    let nanos = 1_000_000_000_u64
                        .saturating_mul(u64::from(rate.denom().unsigned_abs()))
                        / u64::from(rate.numer().unsigned_abs());
                    Duration::from_nanos(nanos)
                })
        };
        // Normally one frame; a busy machine or a slow input's latency
        // can hold frames back for a while.
        let limit = (period * 3).clamp(Duration::from_millis(500), Duration::from_secs(2));
        let (mutex, shown) = &*self.applier;
        let applier = lock(mutex);
        if applier.drawing == Some(std::thread::current().id()) {
            // Called from downstream of the mixer on its own thread: the
            // frame cannot come while this waits.
            return;
        }
        let (_applier, waited) = shown
            .wait_timeout_while(applier, limit, |applier| applier.shown.0 < sequence)
            .unwrap_or_else(PoisonError::into_inner);
        if waited.timed_out() {
            gst::debug!(
                CAT,
                imp = self,
                "plan {sequence} not drawn within {limit:?}"
            );
        }
    }

    fn post(&self, notes: Notes) {
        let obj = self.obj();
        for note in notes {
            let message = gst::message::Element::builder(note).src(&*obj).build();
            if obj.post_message(message).is_err() {
                gst::debug!(CAT, imp = self, "no bus for a message");
            }
        }
    }

    fn note(&self, name: &str, input: &Attached, id: &str) -> gst::Structure {
        let mut note = gst::Structure::builder(name)
            .field("input-id", id)
            .field("pad", input.pad.name().as_str())
            .field("generation", input.generation)
            .build();
        if let Some(time) = running_time(self.obj().upcast_ref()) {
            note.set("running-time", time);
        }
        note
    }

    /// A pad's property changed: its place may have too.
    pub fn input_changed(&self) {
        let mut notes = Notes::new();
        let plan = {
            let mut state = lock(&self.state);
            self.recompute(&mut state, &mut notes)
        };
        self.schedule(plan, None);
        self.post(notes);
    }

    fn wake(&self) {
        if let Some(worker) = lock(&self.worker).as_ref() {
            // A stopped worker needs no waking.
            let _sent = worker.wake.send(Wake::Look);
        }
    }

    /// Judge every input's availability from what its probes saw.
    fn check_health(&self) {
        let obj = self.obj();
        if obj.current_state() != gst::State::Playing {
            return;
        }
        let Some(now) = running_time(obj.upcast_ref()) else {
            return;
        };
        let timeout = lock(&self.settings).stall_timeout;
        let mut notes = Notes::new();
        let mut changed = Vec::new();
        let mut resized = false;
        let session;
        let plan = {
            let mut state = lock(&self.state);
            session = state.session;
            for index in 0..state.inputs.len() {
                let Some(input) = state.inputs.get_mut(index) else {
                    continue;
                };
                let availability = {
                    let mut observed = lock(&input.observed);
                    if observed.rebase {
                        observed.rebase = false;
                        if observed.last.is_some() {
                            observed.last = Some(now);
                        }
                    }
                    if observed.size != input.size {
                        input.size = observed.size;
                        resized = true;
                    }
                    let availability = if observed.ended {
                        Availability::Ended
                    } else {
                        match observed.last {
                            None => Availability::Waiting,
                            Some(last) if now.saturating_sub(last) > timeout => {
                                Availability::Stalled
                            }
                            // A stalled input recovers on a new frame
                            // only, not because the timeout grew.
                            Some(_)
                                if input.availability == Availability::Stalled
                                    && !observed.fresh =>
                            {
                                Availability::Stalled
                            }
                            Some(_) => Availability::Live,
                        }
                    };
                    observed.live = availability == Availability::Live;
                    observed.woken = false;
                    observed.fresh = false;
                    availability
                };
                if availability == input.availability {
                    continue;
                }
                let previous = input.availability;
                input.availability = availability;
                changed.push((input.pad.clone(), availability));
                if let Some(id) = input.id.clone() {
                    let mut note = self.note("dynamiccompositor-input-availability", input, &id);
                    note.set("availability", availability.as_str());
                    note.set("previous", previous.as_str());
                    notes.push(note);
                }
            }
            if changed.is_empty() && !resized {
                None
            } else {
                self.recompute(&mut state, &mut notes)
            }
        };
        self.schedule(plan, None);
        // A notification may stop the pipeline: what this check found then
        // belongs to the old session and is not published.
        let current = || lock(&self.state).session == session;
        for (pad, availability) in changed {
            if !current() {
                return;
            }
            pad.set_availability(availability);
        }
        for note in notes {
            if !current() {
                return;
            }
            self.post(vec![note]);
        }
    }

    fn start_worker(&self) -> Result<(), String> {
        let mut worker = lock(&self.worker);
        if worker.is_some() {
            return Ok(());
        }
        let (wake, wakes) = mpsc::channel();
        let weak = self.obj().downgrade();
        std::thread::Builder::new()
            .name("dynamiccompositor-health".to_owned())
            .spawn(move || {
                loop {
                    let tick = weak.upgrade().map_or(Duration::from_millis(100), |obj| {
                        let timeout = lock(&obj.imp().settings).stall_timeout;
                        Duration::from_nanos(timeout / 8)
                            .clamp(Duration::from_millis(10), Duration::from_millis(100))
                    });
                    match wakes.recv_timeout(tick) {
                        Ok(Wake::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Ok(Wake::Look) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    let Some(obj) = weak.upgrade() else {
                        break;
                    };
                    obj.imp().check_health();
                }
            })
            .map_err(|err| format!("starting the health thread: {err}"))?;
        *worker = Some(Worker { wake });
        Ok(())
    }

    fn stop_worker(&self) {
        let worker = lock(&self.worker).take();
        if let Some(worker) = worker {
            // It may have stopped already.
            let _sent = worker.wake.send(Wake::Stop);
        }
    }

    /// Expire nothing that went quiet only because the pipeline paused:
    /// live inputs start their timeout again. A stalled one stays stalled
    /// until a frame comes.
    fn rebase_all(&self) {
        for input in &lock(&self.state).inputs {
            let mut observed = lock(&input.observed);
            observed.rebase |= observed.live;
        }
    }

    /// A new session: every input waits for its first frame again, and
    /// no frame of the old one counts as drawn.
    fn reset_health(&self) {
        let mut notes = Notes::new();
        let (pads, plan) = {
            let mut state = lock(&self.state);
            state.session += 1;
            let mut pads = Vec::new();
            for index in 0..state.inputs.len() {
                let Some(input) = state.inputs.get_mut(index) else {
                    continue;
                };
                *lock(&input.observed) = Observed::default();
                let previous = input.availability;
                input.availability = Availability::Waiting;
                pads.push(input.pad.clone());
                if previous != Availability::Waiting
                    && let Some(id) = input.id.clone()
                {
                    let mut note = self.note("dynamiccompositor-input-availability", input, &id);
                    note.set("availability", Availability::Waiting.as_str());
                    note.set("previous", previous.as_str());
                    notes.push(note);
                }
            }
            (pads, self.recompute(&mut state, &mut notes))
        };
        {
            // Whatever is in place is drawn anew by the session's first
            // frame.
            let mut applier = lock(&self.applier.0);
            applier.awaiting = Some(applier.latest);
            applier.shown.1 = None;
        }
        self.schedule(plan, None);
        for pad in pads {
            pad.set_availability(Availability::Waiting);
        }
        self.post(notes);
    }

    /// Watch an input's frames and events near ingress.
    fn watch(&self, target: &gst::Pad, observed: &Arc<Mutex<Observed>>) {
        let weak = self.obj().downgrade();
        let observed = Arc::clone(observed);
        target.add_probe(
            gst::PadProbeType::BUFFER
                | gst::PadProbeType::BUFFER_LIST
                | gst::PadProbeType::EVENT_DOWNSTREAM
                | gst::PadProbeType::EVENT_FLUSH,
            move |_pad, info| {
                let Some(obj) = weak.upgrade() else {
                    return gst::PadProbeReturn::Ok;
                };
                let fresh = match &info.data {
                    Some(gst::PadProbeData::Buffer(buffer)) => {
                        !buffer.flags().contains(gst::BufferFlags::GAP)
                    }
                    Some(gst::PadProbeData::BufferList(list)) => list
                        .iter()
                        .any(|buffer| !buffer.flags().contains(gst::BufferFlags::GAP)),
                    _ => false,
                };
                let wake = {
                    let mut observed = lock(&observed);
                    if fresh {
                        observed.fresh = true;
                        let now = running_time(obj.upcast_ref());
                        // Seen while no clock ran: counted from the start.
                        observed.rebase |= now.is_none();
                        observed.last = Some(now.unwrap_or_default());
                    }
                    let mut news = fresh && !observed.live && !observed.ended;
                    if let Some(gst::PadProbeData::Event(event)) = &info.data {
                        match event.view() {
                            gst::EventView::Eos(_) => {
                                observed.ended = true;
                                news = true;
                            }
                            gst::EventView::FlushStop(_) => {
                                // A live input keeps going; any other waits
                                // for a frame after the flush. An ended one
                                // stays ended: a new pad brings it back.
                                if observed.live {
                                    observed.rebase = true;
                                } else {
                                    observed.last = None;
                                }
                                news = true;
                            }
                            gst::EventView::Caps(caps) => {
                                let size = caps.caps().structure(0).and_then(|structure| {
                                    let width = structure.get::<i32>("width").ok()?;
                                    let height = structure.get::<i32>("height").ok()?;
                                    Some((i64::from(width), i64::from(height)))
                                });
                                news |= size != observed.size;
                                observed.size = size;
                            }
                            _ => {}
                        }
                    }
                    // One wake until the worker looks.
                    let wake = news && !observed.woken;
                    observed.woken |= wake;
                    wake
                };
                if wake {
                    obj.imp().wake();
                }
                gst::PadProbeReturn::Ok
            },
        );
    }

    /// The name for a requested pad: the one asked for when free, or the
    /// next number, never one a released pad had.
    fn pad_name(&self, name: Option<&str>) -> Result<String, String> {
        let obj = self.obj();
        let mut state = lock(&self.state);
        let requested = name
            .and_then(|name| name.strip_prefix("sink_"))
            .map(str::parse::<u32>);
        let index = match requested {
            None => state.next_pad,
            Some(Ok(index)) if obj.static_pad(&format!("sink_{index}")).is_none() => index,
            Some(_) => return Err(format!("{name:?} is taken or not sink_N")),
        };
        state.next_pad = state.next_pad.max(index.saturating_add(1));
        Ok(format!("sink_{index}"))
    }

    /// A request pad's queue, converter and mixer pad, hidden at
    /// `zorder`. A failure leaves nothing behind.
    fn add_branch(&self, name: &str, zorder: u32) -> Result<Branch, String> {
        let obj = self.obj();
        let mixer = self.children()?.mixer.clone();
        let queue = gst::ElementFactory::make("queue")
            .name(format!("queue-{name}"))
            .property("max-size-buffers", QUEUE_BUFFERS)
            .property("max-size-bytes", 0_u32)
            .property("max-size-time", 0_u64)
            .property_from_str("leaky", "downstream")
            .build()
            .map_err(|_err| "no queue element".to_owned())?;
        // The mixer takes no alpha format once its output is opaque, and an
        // input may come in any format: convert only then, passing through
        // otherwise.
        let convert = make("videoconvert", &format!("convert-{name}"))?;
        if let Err(err) = obj.add_many([&queue, &convert]) {
            // One may be in already, such as when its name is taken.
            self.discard(&queue);
            self.discard(&convert);
            return Err(err.to_string());
        }
        let Some(mixer_pad) = mixer.request_pad_simple("sink_%u") else {
            self.discard(&queue);
            self.discard(&convert);
            return Err("the compositor gave no pad".to_owned());
        };
        Props::hidden(zorder).set_on(&mixer_pad);
        let branch = Branch {
            queue,
            convert,
            mixer_pad,
        };
        let linked = branch
            .queue
            .link(&branch.convert)
            .map_err(|err| err.to_string())
            .and_then(|()| {
                branch
                    .convert
                    .static_pad("src")
                    .ok_or_else(|| "no convert src pad".to_owned())?
                    .link(&branch.mixer_pad)
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            });
        if let Err(err) = linked {
            self.remove_branch(&branch);
            return Err(err);
        }
        Ok(branch)
    }

    /// Take a branch's mixer pad, queue and converter out.
    fn remove_branch(&self, branch: &Branch) {
        if let Ok(children) = self.children() {
            children.mixer.release_request_pad(&branch.mixer_pad);
        }
        {
            let mut applier = lock(&self.applier.0);
            applier.applied.remove(&branch.mixer_pad);
            applier.retiring.retain(|pad| pad != &branch.mixer_pad);
            if let Some(pending) = applier.pending.as_mut() {
                pending.pads.retain(|(pad, _)| pad != &branch.mixer_pad);
            }
        }
        self.discard(&branch.queue);
        self.discard(&branch.convert);
    }

    /// Add a request pad and its queue and mixer pad. Nothing is drawn
    /// from it until it is linked and its first frame arrives. A failure
    /// leaves nothing behind.
    fn add_input(
        &self,
        template: &gst::PadTemplate,
        name: Option<&str>,
    ) -> Result<gst::Pad, String> {
        let obj = self.obj();
        let name = self.pad_name(name)?;
        let branch = self.add_branch(&name, 1)?;
        let Branch { queue, convert, .. } = &branch;
        let rollback = |err: String| {
            self.remove_branch(&branch);
            err
        };
        let target = queue
            .static_pad("sink")
            .ok_or_else(|| rollback("no queue sink pad".to_owned()))?;
        let pad = gst::PadBuilder::<DynamicCompositorPad>::from_template(template)
            .name(name.as_str())
            .link_function(|pad, _parent, _peer| {
                let element = pad
                    .parent()
                    .and_then(|parent| parent.downcast::<super::DynamicCompositor>().ok())
                    .ok_or(gst::PadLinkError::Refused)?;
                element.imp().attach(pad)?;
                Ok(gst::PadLinkSuccess)
            })
            .build();
        // Linking calls only one side's link function: when the peer has
        // its own, this pad's is skipped, and the ID is fixed here.
        pad.connect_linked(|pad, _peer| {
            if let Some(element) = pad
                .parent()
                .and_then(|parent| parent.downcast::<super::DynamicCompositor>().ok())
                && let Some(pad) = pad.downcast_ref::<DynamicCompositorPad>()
            {
                // A refused duplicate stays unbound and is never drawn.
                let _bound = element.imp().attach(pad);
            }
        });
        pad.set_target(Some(&target))
            .map_err(|err| rollback(err.to_string()))?;
        let observed = Arc::new(Mutex::new(Observed::default()));
        self.watch(&target, &observed);
        answer_latency(&target, pad.upcast_ref());
        for element in [convert, queue] {
            element
                .sync_state_with_parent()
                .map_err(|err| rollback(err.to_string()))?;
        }
        if obj.current_state() > gst::State::Null {
            pad.set_active(true)
                .map_err(|err| rollback(err.to_string()))?;
        }
        {
            let mut state = lock(&self.state);
            state.next_generation += 1;
            let generation = state.next_generation;
            state.inputs.push(Attached {
                pad: pad.clone(),
                generation,
                branch,
                observed,
                availability: Availability::Waiting,
                size: None,
                id: None,
            });
        }
        if let Err(err) = obj.add_pad(&pad) {
            if let Some(input) = self.take_input(pad.upcast_ref()) {
                self.remove_input(&input);
            }
            return Err(err.to_string());
        }
        Ok(pad.upcast())
    }

    /// Add the fallback pad: what it carries covers the canvas while no
    /// input is drawn. There is one at most.
    fn add_fallback(&self, template: &gst::PadTemplate) -> Result<gst::Pad, String> {
        let obj = self.obj();
        if lock(&self.state).fallback.is_some() || obj.static_pad("fallback").is_some() {
            return Err("there is a fallback pad already".to_owned());
        }
        let branch = self.add_branch("fallback", FALLBACK_ZORDER)?;
        // A source that ends leaves its last picture, and the program can
        // still end.
        branch.mixer_pad.set_property("repeat-after-eos", true);
        let pad = gst::GhostPad::builder_from_template(template)
            .name("fallback")
            .build();
        let added = branch
            .queue
            .static_pad("sink")
            .ok_or_else(|| "no queue sink pad".to_owned())
            .and_then(|target| {
                pad.set_target(Some(&target))
                    .map_err(|err| err.to_string())?;
                answer_latency(&target, pad.upcast_ref());
                for element in [&branch.convert, &branch.queue] {
                    element
                        .sync_state_with_parent()
                        .map_err(|err| err.to_string())?;
                }
                if obj.current_state() > gst::State::Null {
                    pad.set_active(true).map_err(|err| err.to_string())?;
                }
                obj.add_pad(&pad).map_err(|err| err.to_string())
            });
        if let Err(err) = added {
            self.remove_pad_and_branch(&pad, &branch);
            return Err(err);
        }
        let mut notes = Notes::new();
        let plan = {
            let mut state = lock(&self.state);
            state.fallback = Some(Fallback {
                pad: pad.clone(),
                branch,
            });
            self.recompute(&mut state, &mut notes)
        };
        self.schedule(plan, None);
        self.post(notes);
        Ok(pad.upcast())
    }

    /// Release the fallback pad, once a frame without it is drawn.
    fn release_fallback(&self) {
        let mut notes = Notes::new();
        let (fallback, plan) = {
            let mut state = lock(&self.state);
            let Some(fallback) = state.fallback.take() else {
                return;
            };
            let plan = self.recompute(&mut state, &mut notes);
            (fallback, plan)
        };
        if let Some(sequence) = self.schedule(plan, Some(&fallback.branch.mixer_pad)) {
            self.wait_shown(sequence);
        }
        self.remove_pad_and_branch(&fallback.pad, &fallback.branch);
        self.post(notes);
    }

    /// The pad is being linked: fix its input ID, unless another linked
    /// input has it. The first holder keeps it.
    fn attach(&self, pad: &DynamicCompositorPad) -> Result<(), gst::PadLinkError> {
        let mut notes = Notes::new();
        let id = pad.input_id();
        let result = {
            let mut state = lock(&self.state);
            let taken = state
                .inputs
                .iter()
                .any(|input| &input.pad != pad && input.id.as_deref() == Some(id.as_str()));
            let index = state.inputs.iter().position(|input| &input.pad == pad);
            match (taken, index) {
                (_, None) => Err(gst::PadLinkError::Refused),
                (true, Some(index)) => {
                    if let Some(input) = state.inputs.get(index) {
                        let mut note = self.note("dynamiccompositor-input-rejected", input, &id);
                        note.set("reason", "duplicate-input-id");
                        notes.push(note);
                    }
                    Err(gst::PadLinkError::Refused)
                }
                (false, Some(index)) => {
                    let already = state.inputs.get(index).and_then(|input| input.id.clone());
                    if already.is_some() {
                        // Bound by the link function, now the linked signal.
                        Ok(None)
                    } else {
                        pad.fix(&id);
                        if let Some(input) = state.inputs.get_mut(index) {
                            input.id = Some(id.clone());
                            notes.push(self.note("dynamiccompositor-input-attached", input, &id));
                        }
                        Ok(self.recompute(&mut state, &mut notes))
                    }
                }
            }
        };
        let outcome = match result {
            Ok(plan) => {
                self.schedule(plan, None);
                Ok(())
            }
            Err(err) => {
                gst::warning!(
                    CAT,
                    imp = self,
                    "refusing {}: input {id:?} is linked already",
                    pad.name()
                );
                Err(err)
            }
        };
        self.post(notes);
        outcome
    }

    fn take_input(&self, pad: &gst::Pad) -> Option<Attached> {
        let mut state = lock(&self.state);
        let index = state
            .inputs
            .iter()
            .position(|input| input.pad.upcast_ref::<gst::Pad>() == pad)?;
        Some(state.inputs.remove(index))
    }

    /// Take an input's pad, queue and mixer pad out, all before returning.
    /// The application quiets whatever feeds the pad first, or a push in
    /// progress may hold this up.
    fn remove_input(&self, input: &Attached) {
        self.remove_pad_and_branch(input.pad.upcast_ref(), &input.branch);
    }

    fn remove_pad_and_branch(&self, pad: &gst::GhostPad, branch: &Branch) {
        let obj = self.obj();
        if let Err(err) = pad.set_target(None::<&gst::Pad>) {
            gst::debug!(
                CAT,
                imp = self,
                "clearing the target of {}: {err}",
                pad.name()
            );
        }
        if let Err(err) = pad.set_active(false) {
            gst::warning!(CAT, imp = self, "stopping {}: {err}", pad.name());
        }
        if pad.parent().as_ref() == Some(obj.upcast_ref::<gst::Object>())
            && let Err(err) = obj.remove_pad(pad)
        {
            gst::warning!(CAT, imp = self, "removing {}: {err}", pad.name());
        }
        self.remove_branch(branch);
    }

    /// Stop `element` and take it out of the bin, if it is still in it.
    fn discard(&self, element: &gst::Element) {
        let obj = self.obj();
        if let Err(err) = element.set_state(gst::State::Null) {
            gst::warning!(CAT, imp = self, "stopping {}: {err}", element.name());
        }
        if element.parent().as_ref() == Some(obj.upcast_ref::<gst::Object>())
            && let Err(err) = obj.remove(element)
        {
            gst::warning!(CAT, imp = self, "removing {}: {err}", element.name());
        }
    }

    fn release_input(&self, pad: &gst::Pad) {
        let Some(input) = self.take_input(pad) else {
            return;
        };
        let mut notes = Notes::new();
        if let Some(id) = &input.id {
            notes.push(self.note("dynamiccompositor-input-detached", &input, id));
        }
        let plan = {
            let mut state = lock(&self.state);
            self.recompute(&mut state, &mut notes)
        };
        // Its mixer pad goes once the frame without it is drawn, so no
        // frame shows the slot neither with it nor with its replacement.
        if let Some(sequence) = self.schedule(plan, Some(&input.branch.mixer_pad)) {
            self.wait_shown(sequence);
        }
        self.remove_input(&input);
        self.trim_covers();
        self.post(notes);
    }

    /// Validate and apply a layout request.
    fn apply(&self, request: Result<gst::Structure, Rejection>, dry_run: bool) -> gst::Structure {
        let mut notes = Notes::new();
        let (result, plan) = self.apply_locked(request, dry_run, &mut notes);
        let covers = lock(&self.applier.0).covers;
        if let Some(sequence) = self.schedule(plan, None)
            && lock(&self.applier.0).covers < covers
        {
            // Fewer placeholder layers: release the rest once hidden.
            self.wait_shown(sequence);
            self.trim_covers();
        }
        self.post(notes);
        result
    }

    fn apply_locked(
        &self,
        request: Result<gst::Structure, Rejection>,
        dry_run: bool,
        notes: &mut Notes,
    ) -> (gst::Structure, Option<Snapshot>) {
        let (width, height, policy) = {
            let settings = lock(&self.settings);
            (settings.width, settings.height, settings.policy)
        };
        let mut state = lock(&self.state);
        let parsed = request.and_then(|request| {
            let (layout, expected) = structure::request(&request)?;
            let wrapped = request.name() != "layout";
            if let Some(expected) = expected
                && expected != state.revision
            {
                return Err(Rejection::new(
                    "stale-revision",
                    "expected-revision",
                    format!("the layout is at revision {}", state.revision),
                ));
            }
            layout.validate((width, height)).map_err(|rejection| {
                if wrapped {
                    Rejection {
                        field: format!("layout.{}", rejection.field),
                        ..rejection
                    }
                } else {
                    rejection
                }
            })?;
            Ok(layout)
        });
        let layout = match parsed {
            Ok(layout) => layout,
            Err(rejection) => {
                let status = if rejection.code == "stale-revision" {
                    "conflict"
                } else {
                    "rejected"
                };
                if !dry_run {
                    gst::info!(CAT, imp = self, "layout refused: {rejection}");
                    notes.push(
                        gst::Structure::builder("dynamiccompositor-layout-rejected")
                            .field("revision", state.revision)
                            .field("code", rejection.code)
                            .field("field", &rejection.field)
                            .field("message", &rejection.message)
                            .build(),
                    );
                }
                return (
                    structure::rejected(status, state.revision, &rejection),
                    None,
                );
            }
        };
        if dry_run {
            let composition = layout::resolve(&layout, &Self::views(&state), width, height, policy);
            let mut result = structure::ok("resolved", state.revision);
            result.set("composition", structure::from_composition(&composition));
            return (result, None);
        }
        if layout == state.layout {
            return (structure::ok("unchanged", state.revision), None);
        }
        state.layout = layout;
        state.revision += 1;
        notes.push(
            gst::Structure::builder("dynamiccompositor-layout-applied")
                .field("revision", state.revision)
                .build(),
        );
        let plan = self.recompute(&mut state, notes);
        (structure::ok("applied", state.revision), plan)
    }

    fn get_layout(&self) -> gst::Structure {
        let state = lock(&self.state);
        let mut layout = structure::from_layout(&state.layout);
        layout.set("revision", state.revision);
        layout
    }

    fn get_composition(&self) -> gst::Structure {
        let policy = lock(&self.settings).policy;
        let (mut composition, sequence) = {
            let state = lock(&self.state);
            let mut composition = structure::from_composition(&state.composition);
            composition.set("layout-revision", state.revision);
            composition.set("sequence", state.sequence);
            composition.set(
                "fallback",
                state.fallback.is_some() && !draws_input(&state.composition),
            );
            (composition, state.sequence)
        };
        let (shown, pts) = lock(&self.applier.0).shown;
        composition.set("policy", policy.as_str());
        composition.set("shown-sequence", shown.min(sequence));
        if let Some(pts) = pts {
            composition.set("shown-pts", pts.nseconds());
        }
        composition
    }

    fn list_inputs(&self) -> gst::Structure {
        let state = lock(&self.state);
        let inputs = state
            .inputs
            .iter()
            .map(|input| {
                let settings = input.pad.settings();
                let placed = input.id.as_ref().and_then(|id| {
                    state
                        .composition
                        .slots
                        .iter()
                        .find(|placed| placed.input.as_ref() == Some(id))
                });
                gst::Structure::builder("input")
                    .field(
                        "input-id",
                        input.id.clone().unwrap_or_else(|| input.pad.input_id()),
                    )
                    .field("pad", input.pad.name().as_str())
                    .field("linked", input.pad.is_linked())
                    .field("bound", input.id.is_some())
                    .field("generation", input.generation)
                    .field_if_some("label", settings.label)
                    .field("availability", input.availability.as_str())
                    .field("enabled", settings.enabled)
                    .field("priority", settings.priority)
                    .field("weight", settings.weight)
                    .field_if_some("slot", placed.map(|placed| placed.slot.as_str()))
                    .field(
                        "visible",
                        placed.is_some_and(|placed| placed.shows == Shows::Input),
                    )
                    .build()
                    .to_send_value()
            })
            .collect::<Vec<_>>();
        gst::Structure::builder("inputs")
            .field("inputs", gst::Array::from_values(inputs))
            .build()
    }

    fn layout_kind(&self) -> LayoutKind {
        match lock(&self.state).layout.arrangement {
            Arrangement::Preset(Preset::Grid) => LayoutKind::Grid,
            Arrangement::Preset(Preset::Row) => LayoutKind::Row,
            Arrangement::Preset(Preset::Column) => LayoutKind::Column,
            Arrangement::Preset(Preset::Spotlight) => LayoutKind::Spotlight,
            Arrangement::Preset(Preset::PictureInPicture) => LayoutKind::PictureInPicture,
            Arrangement::Manual => LayoutKind::Manual,
            Arrangement::Slots(_) => LayoutKind::Slots,
        }
    }

    fn set_layout_kind(&self, kind: LayoutKind) {
        let arrangement = match kind {
            LayoutKind::Grid => Arrangement::Preset(Preset::Grid),
            LayoutKind::Row => Arrangement::Preset(Preset::Row),
            LayoutKind::Column => Arrangement::Preset(Preset::Column),
            LayoutKind::Spotlight => Arrangement::Preset(Preset::Spotlight),
            LayoutKind::PictureInPicture => Arrangement::Preset(Preset::PictureInPicture),
            LayoutKind::Manual => Arrangement::Manual,
            LayoutKind::Slots => {
                gst::warning!(CAT, imp = self, "apply slots with apply-layout");
                return;
            }
        };
        let fit = lock(&self.state).layout.fit;
        let layout = structure::from_layout(&Layout { arrangement, fit });
        let result = self.apply(Ok(layout), false);
        if result
            .get::<&str>("status")
            .is_ok_and(|status| status == "rejected")
        {
            gst::warning!(CAT, imp = self, "layout {kind:?} refused: {result}");
        }
    }

    /// Keep the session's output in the first caps negotiated, until a new
    /// session, which starts from `output-caps` again.
    fn pin_caps(&self, negotiated: &gst::CapsRef) {
        let Ok(children) = self.children() else {
            return;
        };
        let configured = lock(&self.settings).output_caps.clone();
        let current = children.output.property::<Option<gst::Caps>>("caps");
        if current.as_ref() == Some(&configured) && negotiated.is_fixed() {
            children.output.set_property("caps", negotiated.to_owned());
        }
    }

    /// Back to `output-caps` as set, for a new session.
    fn unpin_caps(&self) {
        if let Ok(children) = self.children() {
            let configured = lock(&self.settings).output_caps.clone();
            children.output.set_property("caps", &configured);
        }
    }

    fn set_output_caps(&self, caps: Option<gst::Caps>) {
        if self.obj().current_state() > gst::State::Ready {
            gst::warning!(
                CAT,
                imp = self,
                "output-caps is set before playback; ignoring it"
            );
            return;
        }
        let caps = caps.unwrap_or_else(default_output_caps);
        let checked = canvas(&caps).and_then(|(caps, width, height)| {
            lock(&self.state)
                .layout
                .validate((width, height))
                .map_err(|rejection| format!("the current layout does not fit: {rejection}"))?;
            Ok((caps, width, height))
        });
        let (caps, width, height) = match checked {
            Ok(canvas) => canvas,
            Err(err) => {
                gst::warning!(CAT, imp = self, "{err}; keeping the current output-caps");
                return;
            }
        };
        {
            let mut settings = lock(&self.settings);
            settings.output_caps = caps.clone();
            settings.width = width;
            settings.height = height;
        }
        if let Ok(children) = self.children() {
            children
                .background_caps
                .set_property("caps", canvas_caps(&caps));
            children.output.set_property("caps", &caps);
        }
        self.input_changed();
    }
}

/// Answer the mixer's latency queries for an input whose upstream cannot:
/// not linked yet, stopped by the application before the pad is released,
/// or a source that has not negotiated yet. Such an input counts as live
/// with no latency. Unanswered, the query fails, and the mixer waits for
/// data on every pad, which a stopped input never sends.
fn answer_latency(target: &gst::Pad, public: &gst::Pad) {
    let public = public.downgrade();
    target.add_probe(gst::PadProbeType::QUERY_UPSTREAM, move |_pad, info| {
        let Some(gst::PadProbeData::Query(query)) = info.data.as_mut() else {
            return gst::PadProbeReturn::Ok;
        };
        if !matches!(query.view(), gst::QueryView::Latency(_)) {
            return gst::PadProbeReturn::Ok;
        }
        let answered = public
            .upgrade()
            .is_some_and(|public| public.peer_query(query));
        if !answered && let gst::QueryViewMut::Latency(latency) = query.view_mut() {
            latency.set(true, gst::ClockTime::ZERO, gst::ClockTime::NONE);
        }
        gst::PadProbeReturn::Handled
    });
}

/// Push the sticky event of a type that `sink` has to `pad`, if `pad` has
/// none. Read one by one: going through all of a pad's events while it is
/// being linked can lose that they are to be sent again.
fn resend_missed<T>(sink: &gst::Pad, pad: &gst::Pad)
where
    T: gst::event::StickyEventType,
    T::Owned: Into<gst::Event>,
{
    if pad.sticky_event::<T>(0).is_none()
        && let Some(event) = sink.sticky_event::<T>(0)
    {
        pad.push_event(event);
    }
}

/// Whether `composition` draws any input; the fallback shows when not.
fn draws_input(composition: &Composition) -> bool {
    composition
        .slots
        .iter()
        .any(|placed| placed.shows == Shows::Input)
}

fn clamp(value: i64) -> i32 {
    i32::try_from(value).unwrap_or(if value < 0 { i32::MIN } else { i32::MAX })
}

#[glib::object_subclass]
impl ObjectSubclass for DynamicCompositor {
    const NAME: &'static str = "GstDynamicCompositor";
    type Type = super::DynamicCompositor;
    type ParentType = gst::Bin;
}

impl ObjectImpl for DynamicCompositor {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecBoxed::builder::<gst::Caps>("output-caps")
                    .nick("Output caps")
                    .blurb(
                        "Raw video caps with a fixed width, height and frame rate for the whole \
                         session; set before playback",
                    )
                    .mutable_ready()
                    .build(),
                glib::ParamSpecEnum::builder_with_default("layout", LayoutKind::Grid)
                    .nick("Layout")
                    .blurb(
                        "A preset arranging the inputs, or manual for each pad's placement \
                         properties; reads slots after apply-layout applied slots",
                    )
                    .mutable_playing()
                    .build(),
                glib::ParamSpecEnum::builder_with_default("offline-policy", Policy::Placeholder)
                    .nick("Offline policy")
                    .blurb("What a slot shows when its input cannot be drawn")
                    .mutable_playing()
                    .build(),
                glib::ParamSpecUInt64::builder("stall-timeout")
                    .nick("Stall timeout")
                    .blurb("Nanoseconds without a frame after which an input is stalled")
                    .minimum(10_000_000)
                    .default_value(DEFAULT_STALL_TIMEOUT)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecUInt::builder("background")
                    .nick("Background")
                    .blurb(
                        "Colour of the canvas and of placeholders, as big-endian ARGB \
                         (0xAARRGGBB)",
                    )
                    .default_value(DEFAULT_BACKGROUND)
                    .mutable_playing()
                    .build(),
            ]
        });
        PROPERTIES.as_ref()
    }

    fn signals() -> &'static [glib::subclass::Signal] {
        static SIGNALS: LazyLock<Vec<glib::subclass::Signal>> = LazyLock::new(|| {
            let element = |args: &[glib::Value]| {
                args.first()
                    .and_then(|value| value.get::<super::DynamicCompositor>().ok())
            };
            vec![
                glib::subclass::Signal::builder("get-layout")
                    .return_type::<gst::Structure>()
                    .action()
                    .class_handler(move |args| {
                        element(args).map(|obj| obj.imp().get_layout().to_value())
                    })
                    .build(),
                glib::subclass::Signal::builder("get-composition")
                    .return_type::<gst::Structure>()
                    .action()
                    .class_handler(move |args| {
                        element(args).map(|obj| obj.imp().get_composition().to_value())
                    })
                    .build(),
                glib::subclass::Signal::builder("list-inputs")
                    .return_type::<gst::Structure>()
                    .action()
                    .class_handler(move |args| {
                        element(args).map(|obj| obj.imp().list_inputs().to_value())
                    })
                    .build(),
                glib::subclass::Signal::builder("resolve-layout")
                    .param_types([gst::Structure::static_type()])
                    .return_type::<gst::Structure>()
                    .action()
                    .class_handler(move |args| {
                        element(args).map(|obj| {
                            obj.imp()
                                .apply(structure::argument(args.get(1)), true)
                                .to_value()
                        })
                    })
                    .build(),
                glib::subclass::Signal::builder("apply-layout")
                    .param_types([gst::Structure::static_type()])
                    .return_type::<gst::Structure>()
                    .action()
                    .class_handler(move |args| {
                        element(args).map(|obj| {
                            obj.imp()
                                .apply(structure::argument(args.get(1)), false)
                                .to_value()
                        })
                    })
                    .build(),
            ]
        });
        SIGNALS.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        match pspec.name() {
            "output-caps" => self.set_output_caps(value.get().ok().flatten()),
            "layout" => self.set_layout_kind(value.get().unwrap_or_default()),
            "offline-policy" => {
                lock(&self.settings).policy = value.get().unwrap_or_default();
                self.input_changed();
            }
            "stall-timeout" => {
                lock(&self.settings).stall_timeout = value.get().unwrap_or(DEFAULT_STALL_TIMEOUT);
                self.wake();
            }
            "background" => {
                let background = value.get().unwrap_or(DEFAULT_BACKGROUND);
                lock(&self.settings).background = background;
                if let Ok(children) = self.children() {
                    children
                        .background
                        .set_property("foreground-color", background);
                }
            }
            other => gst::error!(CAT, imp = self, "unknown property {other}"),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        match pspec.name() {
            "layout" => self.layout_kind().to_value(),
            name => {
                let settings = lock(&self.settings);
                match name {
                    "output-caps" => settings.output_caps.to_value(),
                    "offline-policy" => settings.policy.to_value(),
                    "stall-timeout" => settings.stall_timeout.to_value(),
                    "background" => settings.background.to_value(),
                    other => {
                        gst::error!(CAT, imp = self, "unknown property {other}");
                        glib::Value::from_type(pspec.value_type())
                    }
                }
            }
        }
    }

    fn constructed(&self) {
        self.parent_constructed();
        let obj = self.obj();
        if let Some(template) = obj.pad_template("src") {
            let pad = gst::GhostPad::builder_from_template(&template).build();
            if let Err(err) = obj.add_pad(&pad) {
                gst::error!(CAT, imp = self, "adding the src pad: {err}");
            }
        }
        let children = self.build_children();
        if let Err(err) = &children {
            gst::error!(CAT, imp = self, "{err}");
        }
        let _set = self.children.set(children);
        let mut notes = Notes::new();
        let plan = {
            let mut state = lock(&self.state);
            self.recompute(&mut state, &mut notes)
        };
        self.schedule(plan, None);
    }

    fn dispose(&self) {
        self.stop_worker();
    }
}

impl GstObjectImpl for DynamicCompositor {}

impl ElementImpl for DynamicCompositor {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Dynamic compositor",
                "Filter/Editor/Video/Compositor",
                "A live video canvas whose inputs come and go and whose layout changes while it \
                 plays; it keeps playing with no inputs at all",
                "Nemanja Zbiljic <nemanja.zbiljic@gmail.com>",
            )
        });
        Some(&*METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let caps = gst::Caps::builder("video/x-raw")
                .field("width", gst::IntRange::new(1, i32::MAX))
                .field("height", gst::IntRange::new(1, i32::MAX))
                .field(
                    "framerate",
                    gst::FractionRange::new(
                        gst::Fraction::new(0, 1),
                        gst::Fraction::new(i32::MAX, 1),
                    ),
                )
                .build();
            let src = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &caps,
            );
            let sink = gst::PadTemplate::with_gtype(
                "sink_%u",
                gst::PadDirection::Sink,
                gst::PadPresence::Request,
                &caps,
                DynamicCompositorPad::static_type(),
            );
            let fallback = gst::PadTemplate::new(
                "fallback",
                gst::PadDirection::Sink,
                gst::PadPresence::Request,
                &caps,
            );
            [src, sink, fallback]
                .into_iter()
                .filter_map(Result::ok)
                .collect()
        });
        PAD_TEMPLATES.as_ref()
    }

    fn request_new_pad(
        &self,
        template: &gst::PadTemplate,
        name: Option<&str>,
        _caps: Option<&gst::Caps>,
    ) -> Option<gst::Pad> {
        if template.name_template() == "fallback" {
            return self
                .add_fallback(template)
                .inspect_err(|err| gst::error!(CAT, imp = self, "no fallback pad: {err}"))
                .ok();
        }
        self.add_input(template, name)
            .inspect_err(|err| gst::error!(CAT, imp = self, "no input pad: {err}"))
            .ok()
    }

    fn release_pad(&self, pad: &gst::Pad) {
        let fallback = lock(&self.state)
            .fallback
            .as_ref()
            .is_some_and(|fallback| fallback.pad.upcast_ref::<gst::Pad>() == pad);
        if fallback {
            self.release_fallback();
        } else {
            self.release_input(pad);
        }
    }

    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        if transition == gst::StateChange::NullToReady {
            if let Err(err) = self.children() {
                gst::element_imp_error!(self, gst::CoreError::MissingPlugin, ["{err}"]);
                return Err(gst::StateChangeError);
            }
            if let Err(err) = self.start_worker() {
                gst::element_imp_error!(self, gst::CoreError::Failed, ["{err}"]);
                return Err(gst::StateChangeError);
            }
        }
        let result = self.parent_change_state(transition);
        match transition {
            gst::StateChange::PausedToPlaying => {
                self.rebase_all();
                // A plan accepted while paused is drawn already; a pending
                // one is drawn with the first frame.
                self.wake();
            }
            gst::StateChange::PausedToReady => {
                self.reset_health();
                self.trim_covers();
                self.unpin_caps();
            }
            gst::StateChange::ReadyToNull => self.stop_worker(),
            _ => {}
        }
        result
    }
}

impl BinImpl for DynamicCompositor {}
