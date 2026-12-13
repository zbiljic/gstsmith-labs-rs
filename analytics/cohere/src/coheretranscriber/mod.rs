//! `coheretranscriber`: speech to text with a Cohere Transcribe 2.0 model on
//! rolling windows.
//!
//! The element takes 16 kHz mono F32LE. Whenever `chunk-duration` of new
//! audio has arrived, it transcribes a window of `context-duration` of
//! already committed audio plus the new audio, with word times, and stitches
//! the windows into `text/x-raw,format=utf8` cues on the input's timeline.
//! With `chunk-duration=0` the whole recording is transcribed at EOS.

use gst::glib;
use gst::prelude::*;

mod imp;
mod model;

glib::wrapper! {
    pub struct CohereTranscriber(ObjectSubclass<imp::CohereTranscriber>)
        @extends gst::Element, gst::Object;
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    gst::Element::register(
        Some(plugin),
        "coheretranscriber",
        gst::Rank::NONE,
        CohereTranscriber::static_type(),
    )
}
