use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gst::prelude::*;

use crate::stitch::{Cue, Limits, Stitcher, Window, too_fast};
use crate::{RATE, Transcriber, Transcript};

const SAMPLES_PER_MS: usize = RATE / 1000;
/// Offline input is capped at an hour (230 MB of samples).
const MAX_SAMPLES: usize = 3600 * RATE;
/// Later input within this distance of the expected position is contiguous.
const JITTER_SAMPLES: usize = RATE / 50;
/// A stream can confirm a word that started up to about a step and 0.75 s
/// before the audio it had received (measured on Cactus Whistle at 0.5–2 s
/// steps), so silence is settled this much and a step behind it.
const STREAM_SETTLE_MS: i64 = 1000;

/// How the audio reaches the transcriber.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Stateless transcriptions of overlapping windows, stitched here.
    #[default]
    Windows,
    /// The transcriber's own stream, fed a chunk at a time.
    Stream,
}

/// What a runner does with the audio, fixed when it starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub mode: Mode,
    /// New audio per window or stream step in milliseconds; 0 transcribes
    /// the whole recording at EOS (windows only).
    pub chunk_duration: u32,
    /// Committed audio repeated before each window's new audio.
    pub context_duration: u32,
    /// Words ending this close to a window's end wait for the next window.
    pub holdback: u32,
    /// Words ending this close to the commit point wait until two
    /// consecutive windows transcribe them alike; 0 disables.
    pub agreement: u32,
    /// Words per second above which a cue of two or more words is dropped;
    /// 0 keeps every cue.
    pub max_word_rate: u32,
    /// Reported latency in milliseconds; 0 is the automatic one.
    pub latency: u32,
    /// Added to the automatic latency for transcription time.
    pub processing_ms: i64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Windows,
            chunk_duration: 2000,
            context_duration: 10_000,
            holdback: 1000,
            agreement: 2000,
            max_word_rate: 10,
            latency: 0,
            processing_ms: 2000,
        }
    }
}

impl Config {
    #[must_use]
    pub fn live(&self) -> bool {
        self.chunk_duration > 0
    }

    /// The longest a cue's PTS can be behind its push: the cue stays open
    /// for up to `max_open_ms`, its last word is committed a chunk (with
    /// agreement, the agreement margin or a stalled window) later, or for
    /// the stream two steps and the settle margin later, then processing.
    #[must_use]
    pub fn latency(&self) -> gst::ClockTime {
        let ms = match self.latency {
            0 if self.live() => {
                let chunk = i64::from(self.chunk_duration);
                let commit = match self.mode {
                    // Words two windows disagree on wait until the window
                    // stalls and commits them as heard.
                    Mode::Windows if self.agreement > 0 => (chunk + i64::from(self.agreement))
                        .max(2 * chunk + i64::from(self.holdback)),
                    Mode::Windows => chunk,
                    Mode::Stream => 2 * chunk + STREAM_SETTLE_MS,
                };
                Limits::default().max_open_ms() + commit + self.processing_ms
            }
            latency => i64::from(latency),
        };
        gst::ClockTime::from_mseconds(u64::try_from(ms).unwrap_or(0))
    }

    /// Checks the settings that need no model.
    pub fn check(&self) -> Result<(), String> {
        match self.mode {
            Mode::Windows if self.live() && self.holdback >= self.chunk_duration => {
                Err("holdback must be shorter than chunk-duration".to_owned())
            }
            Mode::Stream if !self.live() => Err("mode=stream needs a chunk-duration".to_owned()),
            Mode::Windows | Mode::Stream => Ok(()),
        }
    }

    fn stitcher(&self) -> Stitcher {
        if self.mode == Mode::Stream {
            // The stream commits each word once; only cues are left to do.
            return Stitcher::trusted(Limits::default());
        }
        let pending = if self.live() {
            2 * i64::from(self.chunk_duration) + i64::from(self.holdback)
        } else {
            i64::MAX
        };
        Stitcher::new(
            i64::from(self.context_duration),
            i64::from(self.holdback),
            pending,
            Limits::default(),
        )
        .with_agreement_ms(i64::from(self.agreement))
    }
}

/// What one window or stream step did, for the log and element message.
struct Summary<'a> {
    start_ms: i64,
    end_ms: i64,
    elapsed: Duration,
    words: usize,
    committed: usize,
    cues: usize,
    dropped: usize,
    forced: bool,
    language: &'a str,
    pending: &'a str,
}

/// Drops cues spoken implausibly fast; returns the rest and how many went.
fn drop_too_fast(cues: Vec<Cue>, max_rate: u32) -> (Vec<Cue>, usize) {
    let total = cues.len();
    let kept: Vec<Cue> = cues
        .into_iter()
        .filter(|cue| !too_fast(cue, max_rate))
        .collect();
    let dropped = total - kept.len();
    (kept, dropped)
}

/// Recent audio on the stream timeline; `first` is the index of `samples[0]`.
#[derive(Default)]
struct Audio {
    first: usize,
    samples: Vec<f32>,
}

impl Audio {
    fn end(&self) -> usize {
        self.first + self.samples.len()
    }

    fn discard_before(&mut self, index: usize) {
        let count = index.saturating_sub(self.first).min(self.samples.len());
        self.samples.drain(..count);
        self.first += count;
    }
}

#[derive(Default)]
struct State {
    /// The config the runner started with; the streaming thread uses this,
    /// whatever the element's properties say later.
    config: Config,
    caps: bool,
    /// PTS of the stream timeline's first sample.
    start: Option<gst::ClockTime>,
    audio: Audio,
    /// In `mode=stream`, the first sample not yet given to the transcriber.
    sent: usize,
    /// In `mode=stream`, the transcriber holds audio of this stream.
    streaming: bool,
    /// In `mode=windows`, where the last window ended and the commit point
    /// it started from, in milliseconds.
    windowed_until: i64,
    windowed_committed: i64,
    stitcher: Option<Stitcher>,
    /// Output is complete up to here: the end of the last cue or gap.
    pushed_until: Option<gst::ClockTime>,
    /// The language of the last tag pushed.
    language: String,
}

impl State {
    fn reset_audio(&mut self) {
        self.start = None;
        self.audio = Audio::default();
        self.sent = 0;
        self.streaming = false;
        self.windowed_until = 0;
        self.windowed_committed = 0;
        self.stitcher = Some(self.config.stitcher());
        self.pushed_until = None;
    }

    /// Zero-fills up to `pts`, so a missing stretch keeps later words at
    /// their media time.
    fn fill_to(&mut self, pts: gst::ClockTime) -> Result<(), &'static str> {
        let start = *self.start.get_or_insert(pts);
        let target = pts
            .checked_sub(start)
            .map_or(0, |offset| sample_index(offset.nseconds()));
        if target > self.audio.end() + JITTER_SAMPLES {
            if !self.config.live() && target > MAX_SAMPLES {
                return Err("input exceeds an hour; set chunk-duration");
            }
            let missing = target - self.audio.end();
            self.audio
                .samples
                .resize(self.audio.samples.len() + missing, 0.0);
        }
        Ok(())
    }
}

fn sample_index(nanoseconds: u64) -> usize {
    usize::try_from(nanoseconds / (1_000_000_000 / RATE as u64)).unwrap_or(usize::MAX)
}

/// The time of a sample index, in whole milliseconds.
#[must_use]
pub fn sample_ms(index: usize) -> i64 {
    i64::try_from(index / SAMPLES_PER_MS).unwrap_or(i64::MAX)
}

/// The index of the sample at `ms`.
#[must_use]
pub fn ms_sample(ms: i64) -> usize {
    usize::try_from(ms.max(0)).unwrap_or(0) * SAMPLES_PER_MS
}

fn seconds(ms: i64) -> f64 {
    f64::from(i32::try_from(ms).unwrap_or(i32::MAX)) / 1000.0
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One window's audio, copied out of the buffer.
struct Job {
    start: gst::ClockTime,
    samples: Vec<f32>,
    /// Stream-timeline index of the first sample.
    first: usize,
    /// How much of a window is already committed.
    committed_ms: i64,
    window: Window,
}

/// The streaming side of a transcription element: buffers the audio, runs
/// the transcriber on windows or stream steps, and pushes cues and gaps.
pub struct Runner {
    cat: gst::DebugCategory,
    /// Name of the element message posted for each window.
    message: &'static str,
    sinkpad: gst::Pad,
    srcpad: gst::Pad,
    state: Mutex<State>,
    /// Held for each transcription, so stopping waits for one in progress.
    transcriber: Mutex<Option<Box<dyn Transcriber>>>,
    flushing: AtomicBool,
}

impl Runner {
    /// A stopped runner for the element's pads, which logs to `cat` and
    /// names its element messages `message`.
    #[must_use]
    pub fn new(
        cat: gst::DebugCategory,
        message: &'static str,
        sinkpad: gst::Pad,
        srcpad: gst::Pad,
    ) -> Self {
        Self {
            cat,
            message,
            sinkpad,
            srcpad,
            state: Mutex::new(State::default()),
            transcriber: Mutex::new(None),
            flushing: AtomicBool::new(true),
        }
    }

    pub fn sinkpad(&self) -> &gst::Pad {
        &self.sinkpad
    }

    pub fn srcpad(&self) -> &gst::Pad {
        &self.srcpad
    }

    /// The always pads such an element has: 16 kHz mono F32LE in, UTF-8
    /// text out.
    #[must_use]
    pub fn pad_templates() -> Vec<gst::PadTemplate> {
        let audio = gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .field("rate", i32::try_from(RATE).unwrap_or(16_000))
            .field("channels", 1_i32)
            .build();
        [
            ("sink", gst::PadDirection::Sink, audio),
            ("src", gst::PadDirection::Src, text_caps()),
        ]
        .into_iter()
        .filter_map(|(name, direction, caps)| {
            gst::PadTemplate::new(name, direction, gst::PadPresence::Always, &caps).ok()
        })
        .collect()
    }

    /// Starts on a new stream with `transcriber`, which is loaded and, for
    /// `Mode::Stream`, has its stream open.
    pub fn start(&self, config: Config, transcriber: Box<dyn Transcriber>) {
        *lock(&self.transcriber) = Some(transcriber);
        let mut state = State {
            config,
            ..State::default()
        };
        state.reset_audio();
        *lock(&self.state) = state;
        self.flushing.store(false, Ordering::SeqCst);
    }

    /// Stops, waiting for a transcription in progress, and drops the
    /// transcriber.
    pub fn stop(&self) {
        self.flushing.store(true, Ordering::SeqCst);
        *lock(&self.transcriber) = None;
        *lock(&self.state) = State::default();
    }

    fn error(element: &gst::Element, detail: &str) -> gst::FlowError {
        gst::element_error!(element, gst::StreamError::Failed, ["{detail}"]);
        gst::FlowError::Error
    }

    pub fn chain(
        &self,
        element: &gst::Element,
        buffer: &gst::BufferRef,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        if self.flushing.load(Ordering::SeqCst) {
            return Err(gst::FlowError::Flushing);
        }
        let live = {
            let mut state = lock(&self.state);
            if !state.caps {
                return Err(gst::FlowError::NotNegotiated);
            }
            match buffer.pts() {
                Some(pts) => state
                    .fill_to(pts)
                    .map_err(|err| Self::error(element, err))?,
                None if state.start.is_none() => {
                    return Err(Self::error(
                        element,
                        "the first audio buffer needs a timestamp",
                    ));
                }
                None => (),
            }
            // A GAP buffer's own duration is filled when the next buffer
            // or GAP event arrives; at EOS there is nothing left to fill.
            if !buffer.flags().contains(gst::BufferFlags::GAP) {
                let map = buffer
                    .map_readable()
                    .map_err(|err| Self::error(element, &err.to_string()))?;
                let (samples, _) = map.as_slice().as_chunks::<4>();
                if !state.config.live() && state.audio.end() + samples.len() > MAX_SAMPLES {
                    return Err(Self::error(
                        element,
                        "input exceeds an hour; set chunk-duration",
                    ));
                }
                state
                    .audio
                    .samples
                    .extend(samples.iter().map(|bytes| f32::from_le_bytes(*bytes)));
            }
            state.config.live()
        };
        self.announce_start();
        if live {
            while let Some(job) = self.next_job(false) {
                self.process(element, &job)?;
            }
        }
        Ok(gst::FlowSuccess::Ok)
    }

    /// Tells downstream, with an empty gap, where the text stream starts, so
    /// sinks preroll before the first cue (or a `tee` branch can stall).
    fn announce_start(&self) {
        let start = {
            let mut state = lock(&self.state);
            match (state.start, state.pushed_until) {
                (Some(start), None) => {
                    state.pushed_until = Some(start);
                    start
                }
                _ => return,
            }
        };
        let _pushed = self.srcpad.push_event(
            gst::event::Gap::builder(start)
                .duration(gst::ClockTime::ZERO)
                .build(),
        );
    }

    pub fn sink_event(&self, element: &gst::Element, event: gst::Event) -> bool {
        match event.view() {
            gst::EventView::FlushStart(_) => {
                self.flushing.store(true, Ordering::SeqCst);
            }
            gst::EventView::FlushStop(_) => {
                self.reset();
                self.flushing.store(false, Ordering::SeqCst);
            }
            gst::EventView::StreamStart(_) => {
                self.reset();
                let mut state = lock(&self.state);
                state.caps = false;
                state.language.clear();
            }
            gst::EventView::Caps(caps) => {
                let valid = caps.caps().is_fixed()
                    && caps.caps().is_subset(&self.sinkpad.pad_template_caps());
                lock(&self.state).caps = valid;
                return valid && self.srcpad.push_event(gst::event::Caps::new(&text_caps()));
            }
            gst::EventView::Segment(segment) => {
                let segment = segment.segment();
                if segment.format() != gst::Format::Time
                    || segment.rate().to_bits() != 1_f64.to_bits()
                {
                    gst::element_error!(
                        element,
                        gst::StreamError::Format,
                        ["needs a forward, unit-rate TIME segment"]
                    );
                    return false;
                }
                self.reset();
            }
            gst::EventView::Gap(gap) => {
                let (pts, duration) = gap.get();
                let end = duration.map_or(pts, |duration| pts.saturating_add(duration));
                let (filled, live) = {
                    let mut state = lock(&self.state);
                    state.start.get_or_insert(pts);
                    (state.fill_to(end), state.config.live())
                };
                if let Err(err) = filled {
                    let _flow = Self::error(element, err);
                    return false;
                }
                self.announce_start();
                if live {
                    while let Some(job) = self.next_job(false) {
                        if self.process(element, &job).is_err() {
                            return false;
                        }
                    }
                }
                return true;
            }
            gst::EventView::Eos(_) => {
                let result = match self.next_job(true) {
                    Some(job) => self.process(element, &job),
                    None => self.close_open_cue(),
                };
                if let Err(err) = result
                    && err != gst::FlowError::Flushing
                {
                    return false;
                }
            }
            _ => (),
        }
        self.srcpad.push_event(event)
    }

    /// Answers a latency query with upstream's latency plus `ours`.
    pub fn src_query(
        &self,
        element: &gst::Element,
        pad: &gst::Pad,
        query: &mut gst::QueryRef,
        ours: gst::ClockTime,
    ) -> bool {
        if let gst::QueryViewMut::Latency(latency) = query.view_mut() {
            let mut upstream = gst::query::Latency::new();
            if !self.sinkpad.peer_query(&mut upstream) {
                return false;
            }
            let (live, min, max) = upstream.result();
            latency.set(
                live,
                min.saturating_add(ours),
                max.map(|max| max.saturating_add(ours)),
            );
            true
        } else {
            gst::Pad::query_default(pad, Some(element), query)
        }
    }

    /// Starts the stream timeline again, dropping audio not yet transcribed.
    fn reset(&self) {
        let stream = lock(&self.state).config.mode == Mode::Stream;
        if stream && let Some(transcriber) = lock(&self.transcriber).as_mut() {
            transcriber.reset_stream();
        }
        lock(&self.state).reset_audio();
    }

    /// Copies out the next window once a chunk of audio past the commit point
    /// is buffered, or the rest at EOS. No window runs on the same audio
    /// twice, and after one that left the commit point where it was, such as
    /// when a word runs past the holdback, the next waits for a chunk less the
    /// holdback of new audio. With agreement every window does: the commit
    /// point trails by more than a chunk, so it alone would start a window on
    /// every buffer.
    fn next_job(&self, last: bool) -> Option<Job> {
        let mut state = lock(&self.state);
        if state.config.mode == Mode::Stream {
            return next_step(&mut state, last);
        }
        let stitcher = state.stitcher.as_ref()?;
        let committed = stitcher.committed_until();
        let context_start = stitcher.context_start();
        let end_ms = sample_ms(state.audio.end());
        let chunk = i64::from(state.config.chunk_duration);
        let ready = if last {
            end_ms > committed
        } else {
            end_ms - committed >= chunk
                && end_ms > state.windowed_until
                && ((state.config.agreement == 0 && committed > state.windowed_committed)
                    || end_ms - state.windowed_until >= chunk - i64::from(state.config.holdback))
        };
        if !ready {
            return None;
        }
        let first = ms_sample(context_start).max(state.audio.first);
        let samples = state
            .audio
            .samples
            .get(first - state.audio.first..)?
            .to_vec();
        state.windowed_until = end_ms;
        state.windowed_committed = committed;
        Some(Job {
            start: state.start?,
            samples,
            first,
            committed_ms: committed - sample_ms(first),
            window: Window { end_ms, last },
        })
    }

    /// Runs the transcriber on one window or stream step and returns its
    /// words on the stream timeline, with how long it took.
    fn transcribe(
        &self,
        element: &gst::Element,
        job: &Job,
        stream: bool,
    ) -> Result<(Transcript, Duration), gst::FlowError> {
        let begin = Instant::now();
        let replies = {
            let mut transcriber = lock(&self.transcriber);
            let transcriber = transcriber.as_mut().ok_or(gst::FlowError::Flushing)?;
            if stream {
                transcriber.stream(&job.samples, job.window.last)
            } else {
                transcriber.committed(job.committed_ms);
                transcriber
                    .transcribe(&job.samples)
                    .map(|reply| vec![reply])
            }
            .map_err(|err| Self::error(element, &format!("transcription failed: {err}")))?
        };
        let elapsed = begin.elapsed();
        if self.flushing.load(Ordering::SeqCst) {
            return Err(gst::FlowError::Flushing);
        }
        // Stream words are timed from the start of the stream, which is the
        // start of the timeline.
        let offset_ms = if stream { 0 } else { sample_ms(job.first) };
        let mut transcript = Transcript::default();
        for reply in replies {
            transcript
                .words
                .extend(reply.words.into_iter().map(|mut word| {
                    word.start_ms += offset_ms;
                    word.end_ms += offset_ms;
                    word
                }));
            if !reply.language.is_empty() {
                transcript.language = reply.language;
            }
            transcript.pending = reply.pending;
            transcript.received_ms = reply.received_ms;
        }
        Ok((transcript, elapsed))
    }

    /// Transcribes one window or stream step, commits its words, and pushes
    /// the cues that closed.
    fn process(&self, element: &gst::Element, job: &Job) -> Result<(), gst::FlowError> {
        let (stream, chunk_ms) = {
            let state = lock(&self.state);
            (
                state.config.mode == Mode::Stream,
                i64::from(state.config.chunk_duration),
            )
        };
        let (transcript, elapsed) = self.transcribe(element, job, stream)?;
        let window = if stream && !job.window.last {
            // A stream's words are final. Silence counts as settled up to its
            // last word, or, once nothing is pending, a step and a margin
            // behind the audio it received: a word can still be confirmed
            // later that started before `received`.
            let silence = transcript
                .pending
                .is_empty()
                .then(|| transcript.received_ms - chunk_ms - STREAM_SETTLE_MS);
            let last_word = transcript.words.last().map(|word| word.end_ms);
            Window {
                end_ms: silence.max(last_word).unwrap_or(0),
                last: false,
            }
        } else {
            job.window
        };
        let words = transcript.words.len();
        let (cues, dropped, forced, committed, safe_ms, language) = {
            let mut state = lock(&self.state);
            let max_word_rate = state.config.max_word_rate;
            let Some(stitcher) = state.stitcher.as_mut() else {
                return Err(gst::FlowError::Flushing);
            };
            let window = Window {
                end_ms: window.end_ms.max(stitcher.committed_until()),
                ..window
            };
            let committed = stitcher.accept(transcript.words, window);
            let safe_ms = stitcher
                .open_since()
                .unwrap_or(i64::MAX)
                .min(stitcher.committed_until());
            let language = (!transcript.language.is_empty()
                && transcript.language != state.language)
                .then(|| {
                    state.language.clone_from(&transcript.language);
                    transcript.language.clone()
                });
            let (cues, dropped) = if committed.forced {
                (committed.cues, 0)
            } else {
                drop_too_fast(committed.cues, max_word_rate)
            };
            let forced = committed.forced;
            (
                cues,
                dropped,
                forced,
                committed.words.len(),
                safe_ms,
                language,
            )
        };
        self.report(
            element,
            &Summary {
                start_ms: sample_ms(job.first),
                end_ms: job.window.end_ms,
                elapsed,
                words,
                committed,
                cues: cues.len(),
                dropped,
                forced,
                language: &transcript.language,
                pending: &transcript.pending,
            },
        );
        if let Some(language) = language {
            let mut tags = gst::TagList::new();
            tags.make_mut()
                .add::<gst::tags::LanguageCode>(&language.as_str(), gst::TagMergeMode::Replace);
            let _pushed = self.srcpad.push_event(gst::event::Tag::new(tags));
        }
        self.push(cues, safe_ms, job.start)?;
        let mut state = lock(&self.state);
        let keep = if stream {
            Some(state.sent)
        } else {
            state
                .stitcher
                .as_ref()
                .map(|stitcher| ms_sample(stitcher.context_start()))
        };
        if let Some(keep) = keep {
            state.audio.discard_before(keep);
        }
        Ok(())
    }

    /// Logs a window or step and posts its element message.
    fn report(&self, element: &gst::Element, summary: &Summary<'_>) {
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        gst::debug!(
            self.cat,
            obj = element,
            "{:.2}-{:.2} s in {:?}: {} words, {} committed, {} cues, {} dropped",
            seconds(summary.start_ms),
            seconds(summary.end_ms),
            summary.elapsed,
            summary.words,
            summary.committed,
            summary.cues,
            summary.dropped
        );
        let structure = gst::Structure::builder(self.message)
            .field("window-start", seconds(summary.start_ms))
            .field("window-end", seconds(summary.end_ms))
            .field("transcription-seconds", summary.elapsed.as_secs_f64())
            .field("words", count(summary.words))
            .field("committed", count(summary.committed))
            .field("cues", count(summary.cues))
            .field("dropped", count(summary.dropped))
            .field("forced", summary.forced)
            .field("language", summary.language)
            .field("pending", summary.pending)
            .build();
        let _posted = element.post_message(
            gst::message::Element::builder(structure)
                .src(element)
                .build(),
        );
    }

    /// Pushes the open cue at EOS when no audio is left to transcribe.
    fn close_open_cue(&self) -> Result<(), gst::FlowError> {
        let (cues, start) = {
            let mut state = lock(&self.state);
            let Some(start) = state.start else {
                return Ok(());
            };
            let Some(stitcher) = state.stitcher.as_mut() else {
                return Ok(());
            };
            let end_ms = stitcher.committed_until();
            // The last words commit as heard, and may be zero-length; the
            // rate rule is for phrases invented at a window's start.
            let committed = stitcher.accept(Vec::new(), Window { end_ms, last: true });
            (committed.cues, start)
        };
        self.push(cues, i64::MAX, start)
    }

    /// Pushes cues, then a gap up to `safe_ms`, before which no later cue
    /// can start.
    fn push(
        &self,
        cues: Vec<Cue>,
        safe_ms: i64,
        start: gst::ClockTime,
    ) -> Result<(), gst::FlowError> {
        let at = |ms: i64| {
            start.saturating_add(gst::ClockTime::from_mseconds(
                u64::try_from(ms).unwrap_or(0),
            ))
        };
        for cue in cues {
            if self.flushing.load(Ordering::SeqCst) {
                return Err(gst::FlowError::Flushing);
            }
            // A held word can come back a little earlier than the end of the
            // cue before it.
            let pushed = lock(&self.state).pushed_until.unwrap_or(start);
            let pts = at(cue.start_ms).max(pushed);
            let end = at(cue.end_ms).max(pts.saturating_add(gst::ClockTime::MSECOND));
            let mut buffer = gst::Buffer::from_slice(cue.text.into_bytes());
            {
                let buffer = buffer.make_mut();
                buffer.set_pts(pts);
                buffer.set_duration(end.saturating_sub(pts));
            }
            lock(&self.state).pushed_until = Some(end);
            self.srcpad.push(buffer)?;
        }
        if safe_ms < i64::MAX {
            let pushed = lock(&self.state).pushed_until.unwrap_or(start);
            let until = at(safe_ms);
            if until > pushed {
                lock(&self.state).pushed_until = Some(until);
                let gap = gst::event::Gap::builder(pushed)
                    .duration(until.saturating_sub(pushed))
                    .build();
                let _pushed = self.srcpad.push_event(gap);
            }
        }
        Ok(())
    }
}

/// Copies out the audio not yet given to the stream once a chunk of it is
/// buffered, or the rest at EOS, which also stops the stream.
fn next_step(state: &mut State, last: bool) -> Option<Job> {
    let end = state.audio.end();
    let new = end.saturating_sub(state.sent);
    let ready = if last {
        new > 0 || state.streaming
    } else {
        new >= ms_sample(i64::from(state.config.chunk_duration))
    };
    if !ready {
        return None;
    }
    let first = state.sent.max(state.audio.first);
    let samples = state
        .audio
        .samples
        .get(first - state.audio.first..)?
        .to_vec();
    state.sent = end;
    state.streaming = !last;
    Some(Job {
        start: state.start?,
        samples,
        first,
        committed_ms: 0,
        window: Window {
            end_ms: sample_ms(end),
            last,
        },
    })
}

fn text_caps() -> gst::Caps {
    gst::Caps::builder("text/x-raw")
        .field("format", "utf8")
        .build()
}
