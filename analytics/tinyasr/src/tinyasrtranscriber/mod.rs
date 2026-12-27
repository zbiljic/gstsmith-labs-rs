//! `tinyasrtranscriber`: speech to text with `TinyASR` models on rolling
//! windows, with the model of each language downloaded when it is needed.
//!
//! The element takes 16 kHz mono F32LE. Whenever `chunk-duration` of new
//! audio has arrived, it transcribes a window of `context-duration` of
//! already committed audio plus the new audio, with word times, and stitches
//! the windows into `text/x-raw,format=utf8` cues on the input's timeline.
//! With `chunk-duration=0` the whole recording is transcribed at EOS.

use gst::glib;
use gst::prelude::*;

mod gaps;
mod imp;
mod model;
mod packs;
mod units;

glib::wrapper! {
    pub struct TinyAsrTranscriber(ObjectSubclass<imp::TinyAsrTranscriber>)
        @extends gst::Element, gst::Object;
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    gst::Element::register(
        Some(plugin),
        "tinyasrtranscriber",
        gst::Rank::NONE,
        TinyAsrTranscriber::static_type(),
    )
}
