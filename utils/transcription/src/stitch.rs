//! Commits words from overlapping transcription windows and groups them into
//! cues.
//!
//! Each window repeats some already committed audio as left context, so the
//! model hears every word with what came before it. Words ending before the
//! window's holdback margin are committed; words still being spoken near its
//! end are transcribed again with the next window, with their full audio.
//! Words close to that margin can be required to come out alike from two
//! consecutive windows first (local agreement, as in whisper-streaming).
//! Context words that repeat committed ones are dropped. The last cue stays
//! open across windows until a pause, a sentence end or the cue limits close
//! it, so sentences are not cut at window boundaries.

/// Alignment jitter between two transcriptions of the same audio; Whistle
/// times words in 80 ms steps.
const TOLERANCE_MS: i64 = 100;
/// A transcribed word this close to a committed word with the same text is
/// a duplicate.
const DUPLICATE_MS: i64 = 250;

/// A word on the stream timeline, in milliseconds since its first sample.
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    /// The word as written in running text, with its punctuation.
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
    /// Written right after the word before it, with no space, as the
    /// model's text has it (Chinese and Japanese pieces, digits).
    pub joined: bool,
}

/// Cue boundaries, in milliseconds and characters.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_duration_ms: i64,
    pub max_chars: usize,
    /// A longer silence between two words starts a new cue.
    pub max_pause_ms: i64,
    /// Sentence punctuation ends a cue once it lasts this long.
    pub min_sentence_ms: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_duration_ms: 7000,
            max_chars: 84,
            max_pause_ms: 1000,
            min_sentence_ms: 1200,
        }
    }
}

impl Limits {
    /// How long after its first word a cue can stay open: up to its longest
    /// duration, or just under it and then a pause.
    #[must_use]
    pub fn max_open_ms(&self) -> i64 {
        self.max_duration_ms + self.max_pause_ms
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cue {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

/// Whether a cue of two or more words is spoken faster than `max_rate`
/// words per second, timed to at least one 80 ms step. Whistle invents
/// short phrases such as "Thank you." in noise, crammed into a step or two;
/// people say at most about six words a second. `max_rate` 0 never drops.
/// Words are counted between spaces, so a stray punctuation token counts.
#[must_use]
pub fn too_fast(cue: &Cue, max_rate: u32) -> bool {
    let words = cue.text.split_whitespace().count();
    let duration_ms = (cue.end_ms - cue.start_ms).max(80);
    max_rate > 0
        && words >= 2
        && i64::try_from(words)
            .unwrap_or(i64::MAX)
            .saturating_mul(1000)
            > i64::from(max_rate).saturating_mul(duration_ms)
}

/// Groups time-ordered words into cues.
#[must_use]
pub fn group(words: &[Word], limits: Limits) -> Vec<Cue> {
    let words: Vec<_> = words.iter().filter(|word| !word.text.is_empty()).collect();
    let mut rest = words.as_slice();
    let mut cues = Vec::new();
    while let Some((cue, after)) = first_cue(rest, limits) {
        cues.push(cue);
        rest = after;
    }
    cues
}

/// The first cue of `words`, and the words after it. A cue that is full
/// inside a phrase ends before that phrase, unless little is left of it.
/// Chinese and Japanese have spaces only between foreign words, so there it
/// ends where it is full.
fn first_cue<'a>(words: &'a [&'a Word], limits: Limits) -> Option<(Cue, &'a [&'a Word])> {
    let first = words.first()?;
    let mut cue = Cue {
        start_ms: first.start_ms,
        end_ms: first.end_ms,
        text: String::new(),
    };
    // The cue's length, its end and its words, before its last space.
    let mut space = None;
    for (index, word) in words.iter().enumerate() {
        let spaced = index > 0 && spaced(&cue.text, word);
        if index > 0 {
            let paused = word.start_ms - cue.end_ms > limits.max_pause_ms;
            if spaced && cue.end_ms - cue.start_ms >= limits.min_sentence_ms {
                space = Some((cue.text.len(), cue.end_ms, index));
            }
            let full = word.end_ms - cue.start_ms > limits.max_duration_ms
                || cue.text.chars().count() + usize::from(spaced) + word.text.chars().count()
                    > limits.max_chars;
            if paused || full {
                let mut taken = index;
                if let Some((length, end_ms, before)) = space
                    && !paused
                    && !spaced
                    && !word.text.starts_with(unspaced)
                {
                    cue.text.truncate(length);
                    cue.end_ms = end_ms;
                    taken = before;
                }
                return Some((cue, words.get(taken..)?));
            }
        }
        if spaced {
            cue.text.push(' ');
        }
        cue.text.push_str(&word.text);
        cue.end_ms = cue.end_ms.max(word.end_ms);
        if ends_sentence(&word.text) && cue.end_ms - cue.start_ms >= limits.min_sentence_ms {
            return Some((cue, words.get(index + 1..)?));
        }
    }
    Some((cue, &[]))
}

#[must_use]
pub fn ends_sentence(text: &str) -> bool {
    text.trim_end_matches(['"', '\'', ')', '»', '”', '’', '」', '』'])
        .ends_with(['.', '?', '!', '…', '。', '？', '！'])
}

/// Chinese characters, kana and their punctuation, which are written
/// without spaces between words.
fn unspaced(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x30FF
        | 0x31F0..=0x31FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0xFF00..=0xFFEF
        | 0x20000..=0x2FA1F)
}

/// Whether a space goes between `before` and `word`: not when the model
/// joined the word to the one before, and not next to Chinese or Japanese,
/// which are written without spaces.
fn spaced(before: &str, word: &Word) -> bool {
    !(word.joined
        || before.chars().next_back().is_some_and(unspaced)
        || word.text.chars().next().is_some_and(unspaced))
}

/// Compares two transcriptions of a word, ignoring case and punctuation.
fn same_text(a: &str, b: &str) -> bool {
    // Thai and Lao tones and other marks, which make another word but are not
    // alphanumeric.
    let mark = |c: char| matches!(c, '\u{e47}'..='\u{e4e}' | '\u{ec8}'..='\u{ece}');
    let letters = |text: &str| {
        text.chars()
            .filter(|c| c.is_alphanumeric() || mark(*c))
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    letters(a) == letters(b)
}

/// For each of `heard`, the index of the word of `known` it is, heard again:
/// the same text, starting at most `within_ms` apart. Both are in the order
/// spoken, and so are the pairs: as many as possible, then the closest in
/// time. A word said twice thus stays, even if both move.
#[must_use]
pub fn align(known: &[&Word], heard: &[Word], within_ms: i64) -> Vec<Option<usize>> {
    let apart = |old: &Word, new: &Word| {
        let apart = (old.start_ms - new.start_ms).abs();
        (apart <= within_ms && same_text(&old.text, &new.text)).then_some(apart)
    };
    // The best pairing of the first words of both: how many pairs, and how
    // far apart they are in all, negated.
    let mut best = vec![vec![(0_usize, 0_i64); heard.len() + 1]];
    let at = |best: &[Vec<(usize, i64)>], old: usize, new: usize| {
        best.get(old)
            .and_then(|row| row.get(new))
            .copied()
            .unwrap_or_default()
    };
    for (old, before) in known.iter().enumerate() {
        let mut row = vec![(0, 0)];
        for (new, again) in heard.iter().enumerate() {
            let left = row.last().copied().unwrap_or_default();
            let skipped = at(&best, old, new + 1).max(left);
            row.push(apart(before, again).map_or(skipped, |apart| {
                let (pairs, close) = at(&best, old, new);
                skipped.max((pairs + 1, close - apart))
            }));
        }
        best.push(row);
    }
    let mut pairs = vec![None; heard.len()];
    let mut old = known.len();
    for (new, pair) in pairs.iter_mut().enumerate().rev() {
        let here = at(&best, old, new + 1);
        if here == at(&best, old, new) {
            continue;
        }
        while old > 0 && here == at(&best, old - 1, new + 1) {
            old -= 1;
        }
        old = old.saturating_sub(1);
        *pair = Some(old);
    }
    pairs
}

/// The words a window committed and the cues that closed.
#[derive(Debug, Default)]
pub struct Committed {
    pub words: Vec<Word>,
    pub cues: Vec<Cue>,
    /// The window was the last one or had stalled, so its words committed
    /// as heard, without holdback or agreement.
    pub forced: bool,
}

/// Audio covered by one transcription, on the stream timeline.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub end_ms: i64,
    /// No more audio follows; commit everything.
    pub last: bool,
}

#[derive(Debug)]
pub struct Stitcher {
    context_ms: i64,
    holdback_ms: i64,
    /// Commits everything once this much audio is waiting, so one long word
    /// cannot stall the stream.
    max_pending_ms: i64,
    agreement_ms: i64,
    /// The words are final (the engine's stream): commit them all, as they
    /// come, and only group them into cues.
    trusted: bool,
    limits: Limits,
    committed_until: i64,
    /// Where a stall counts from: the commit point, had silence not waited
    /// for agreement.
    waiting_since: i64,
    /// Recently committed words, to recognize them in later context.
    history: Vec<Word>,
    /// The previous window's uncommitted words, for agreement.
    tentative: Vec<Word>,
    /// Committed words whose cue is still open.
    open: Vec<Word>,
}

impl Stitcher {
    #[must_use]
    pub fn new(context_ms: i64, holdback_ms: i64, max_pending_ms: i64, limits: Limits) -> Self {
        Self {
            context_ms,
            holdback_ms,
            max_pending_ms,
            agreement_ms: 0,
            trusted: false,
            limits,
            committed_until: 0,
            waiting_since: 0,
            history: Vec::new(),
            tentative: Vec::new(),
            open: Vec::new(),
        }
    }

    /// Words ending within this much before the commit point wait until two
    /// consecutive windows transcribe them alike.
    #[must_use]
    pub fn with_agreement_ms(mut self, agreement_ms: i64) -> Self {
        self.agreement_ms = agreement_ms;
        self
    }

    /// For final words, such as the engine stream's: none is held back or
    /// dropped, and a window's end only says how far silence is settled.
    #[must_use]
    pub fn trusted(limits: Limits) -> Self {
        Self {
            trusted: true,
            ..Self::new(0, 0, i64::MAX, limits)
        }
    }

    /// Everything before this time has been committed.
    #[must_use]
    pub fn committed_until(&self) -> i64 {
        self.committed_until
    }

    /// Where the next window starts, to include the configured context.
    #[must_use]
    pub fn context_start(&self) -> i64 {
        (self.committed_until - self.context_ms).max(0)
    }

    /// The start of the open cue, before which no cue can follow.
    #[must_use]
    pub fn open_since(&self) -> Option<i64> {
        self.open.first().map(|word| word.start_ms)
    }

    /// Commits a window's words, given on the stream timeline in time order,
    /// and returns them with the cues that closed, in start order.
    pub fn accept(&mut self, words: Vec<Word>, window: Window) -> Committed {
        let stalled = window.end_ms - self.waiting_since >= self.max_pending_ms;
        let forced = window.last || stalled;
        let horizon = if forced {
            window.end_ms
        } else {
            window.end_ms - self.holdback_ms
        };
        // Each word is one committed before, one held before, or new.
        let known: Vec<_> = self.history.iter().chain(&self.tentative).collect();
        let pairs = if self.trusted {
            vec![None; words.len()]
        } else {
            align(&known, &words, DUPLICATE_MS)
        };
        let mut candidates: Vec<(Word, bool)> = words
            .into_iter()
            .zip(pairs)
            .filter(|(_, pair)| pair.is_none_or(|known| known >= self.history.len()))
            .map(|(word, held)| (word, held.is_some()))
            // A held word's next transcription may start a little before the
            // committed point, which that word itself set. One that is all
            // before it is a committed word heard as another.
            .filter(|(word, agrees)| {
                self.trusted
                    || *agrees
                    || word.start_ms >= self.committed_until
                    || (word.start_ms >= self.committed_until - TOLERANCE_MS
                        && word.end_ms > self.committed_until)
            })
            .collect();
        candidates.sort_by_key(|(word, _)| word.start_ms);
        // Commit a time-ordered prefix; the first word that is not ready
        // holds everything after it.
        let ready = candidates
            .iter()
            .position(|(word, agrees)| {
                !self.trusted
                    && (word.end_ms > horizon
                        || !(forced || word.end_ms <= horizon - self.agreement_ms || *agrees))
            })
            .unwrap_or(candidates.len());
        let mut fresh: Vec<_> = candidates.into_iter().map(|(word, _)| word).collect();
        let held = fresh.split_off(ready);
        let committed = fresh.iter().map(|word| word.end_ms).max().unwrap_or(0);
        // Silence needs a second window as much as words do: a window can miss
        // a phrase that the next one hears.
        let settled = if forced || self.trusted {
            horizon
        } else {
            horizon - self.agreement_ms
        };
        let floor = self.committed_until.max(committed);
        let advance = |silence: i64| {
            held.first()
                .map_or(silence, |word| word.start_ms.min(silence))
                .max(floor)
        };
        self.waiting_since = advance(horizon);
        self.committed_until = advance(settled);
        self.tentative = held;
        self.history.extend(fresh.iter().cloned());
        let keep_from = self.committed_until - self.context_ms - 1000;
        self.history.retain(|word| word.end_ms >= keep_from);
        let cues = self.close_cues(&fresh, forced);
        Committed {
            words: fresh,
            cues,
            forced,
        }
    }

    /// Groups the open and newly committed words into cues and returns those
    /// that can no longer grow, which is all but possibly the last.
    fn close_cues(&mut self, fresh: &[Word], forced: bool) -> Vec<Cue> {
        let mut pending = std::mem::take(&mut self.open);
        // Words are committed in the order they are spoken, though a window can
        // time a fresh one a little before the last one committed.
        for word in fresh {
            let mut word = word.clone();
            if let Some(last) = pending.last() {
                word.start_ms = word.start_ms.max(last.start_ms + 1);
                word.end_ms = word.end_ms.max(word.start_ms);
            }
            pending.push(word);
        }
        let mut cues = group(&pending, self.limits);
        let Some(last) = cues.last() else {
            return cues;
        };
        let limits = self.limits;
        let committed = self.committed_until;
        let closed = forced
            || (ends_sentence(&last.text) && last.end_ms - last.start_ms >= limits.min_sentence_ms)
            || committed - last.end_ms > limits.max_pause_ms
            || committed - last.start_ms >= limits.max_duration_ms;
        if !closed {
            let start = last.start_ms;
            self.open = pending
                .into_iter()
                .filter(|word| word.start_ms >= start)
                .collect();
            cues.pop();
        }
        cues
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, start_ms: i64, end_ms: i64) -> Word {
        Word {
            text: text.into(),
            start_ms,
            end_ms,
            joined: false,
        }
    }

    fn texts(cues: &[Cue]) -> Vec<(i64, &str)> {
        cues.iter()
            .map(|cue| (cue.start_ms, cue.text.as_str()))
            .collect()
    }

    fn window(end_ms: i64, last: bool) -> Window {
        Window { end_ms, last }
    }

    fn stitcher() -> Stitcher {
        Stitcher::new(5000, 1000, 30_000, Limits::default())
    }

    #[test]
    fn drops_phrases_spoken_too_fast() {
        let cue = |text: &str, start_ms, end_ms| Cue {
            start_ms,
            end_ms,
            text: text.to_owned(),
        };
        assert!(too_fast(&cue("Thank you.", 0, 80), 10));
        assert!(too_fast(&cue("Thank you.", 0, 0), 10));
        assert!(!too_fast(&cue("Thank you.", 0, 80), 0));
        assert!(!too_fast(&cue("Thank you.", 0, 240), 10));
        assert!(!too_fast(&cue("Yes.", 0, 0), 10));
        // A fast cue measured in clean speech (the fastest was 5 words a
        // second).
        assert!(!too_fast(
            &cue("where are we with the new cluster?", 0, 1520),
            10
        ));
    }

    #[test]
    fn groups_at_sentences_pauses_and_limits() {
        let words = [
            word("Okay,", 0, 400),
            word("Houston.", 400, 1400),
            word("Say", 1500, 1900),
            word("again.", 1900, 2600),
            word("We", 5000, 5200),
            word("have", 5200, 5400),
        ];
        assert_eq!(
            texts(&group(&words, Limits::default())),
            [
                (0, "Okay, Houston."),
                (1500, "Say again."),
                (5000, "We have")
            ]
        );
        let words: Vec<_> = (0..12)
            .map(|i| word("word", i * 1000, i * 1000 + 900))
            .collect();
        let cues = group(&words, Limits::default());
        assert_eq!(cues.len(), 2);
        assert!(cues.iter().all(|cue| cue.end_ms - cue.start_ms <= 7000));
        let words: Vec<_> = (0..30)
            .map(|i| word("abcdefghi", i * 100, i * 100 + 90))
            .collect();
        assert!(
            group(&words, Limits::default())
                .iter()
                .all(|cue| cue.text.chars().count() <= 84)
        );
    }

    #[test]
    fn a_tone_makes_another_word() {
        assert!(same_text("ป่า", "ป่า."));
        assert!(!same_text("ป่า", "ป้า"));
        assert!(!same_text("ຂ່າ", "ຂ້າ"));
    }

    #[test]
    fn does_not_add_a_committed_word_heard_as_another() {
        let heard = |second: &str| {
            let joined = |text: &str, start_ms, end_ms| Word {
                joined: true,
                ..word(text, start_ms, end_ms)
            };
            vec![
                word("มา", 4700, 4900),
                joined(second, 4920, 5000),
                joined("ไม้", 5000, 5200),
            ]
        };
        let mut stitcher = stitcher();
        let mut words = stitcher.accept(heard("ป่า"), window(6000, false)).words;
        words.extend(stitcher.accept(heard("ป้า"), window(8000, true)).words);
        let text: String = words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(text, "มาป่าไม้");
    }

    #[test]
    fn ends_a_full_cue_at_a_space() {
        let limits = Limits {
            max_chars: 8,
            ..Limits::default()
        };
        let phrase = |text: &str, start_ms: i64| -> Vec<_> {
            text.chars()
                .zip(0..)
                .map(|(c, index)| Word {
                    joined: index > 0,
                    ..word(
                        &c.to_string(),
                        start_ms + index * 400,
                        start_ms + index * 400 + 400,
                    )
                })
                .collect()
        };
        let words = [phrase("กขคง", 0), phrase("จฉชซ", 1600)].concat();
        assert_eq!(texts(&group(&words, limits)), [(0, "กขคง"), (1600, "จฉชซ")]);
        // Little would be left before this space.
        let words = [phrase("กข", 0), phrase("จฉชซฌญ", 800)].concat();
        assert_eq!(
            texts(&group(&words, limits)),
            [(0, "กข จฉชซฌ"), (2800, "ญ")]
        );
        // Without a space it ends where it is full.
        let words = phrase("กขคงจฉชซฌญ", 0);
        assert_eq!(
            texts(&group(&words, limits)),
            [(0, "กขคงจฉชซ"), (3200, "ฌญ")]
        );
        // Chinese does so whatever spaces it has.
        let words = [phrase("买了AB", 0), phrase("15手机很好", 1600)].concat();
        assert_eq!(
            texts(&group(&words, limits)),
            [(0, "买了AB 15手"), (2800, "机很好")]
        );
    }

    #[test]
    fn keeps_the_order_of_words_whose_times_move() {
        let mut stitcher = stitcher();
        stitcher.accept(
            vec![
                word("国連", 2440, 2640),
                word("で", 2920, 2960),
                word("は", 2960, 3080),
            ],
            window(4000, false),
        );
        // The next window hears both a little earlier.
        let committed = stitcher.accept(
            vec![
                word("で", 2840, 2880),
                word("は", 2880, 2920),
                word("地球。", 3160, 3920),
            ],
            window(5000, false),
        );
        assert_eq!(texts(&committed.cues), [(2440, "国連では地球。")]);
    }

    /// The text of all cues when windows ending at `ends` each hear the
    /// `words` that end in them.
    fn heard_every_second(words: &[Word], ends: &[i64]) -> Vec<String> {
        let mut stitcher =
            Stitcher::new(10_000, 1000, 5000, Limits::default()).with_agreement_ms(2000);
        let mut cues = Vec::new();
        for (index, &end_ms) in ends.iter().enumerate() {
            let heard = words.iter().filter(|word| word.end_ms <= end_ms).cloned();
            let last = index + 1 == ends.len();
            cues.extend(stitcher.accept(heard.collect(), window(end_ms, last)).cues);
        }
        cues.into_iter().map(|cue| cue.text).collect()
    }

    #[test]
    fn keeps_a_character_said_twice() {
        let words = [
            word("こ", 1840, 2000),
            word("こ", 2000, 2160),
            word("だ。", 2160, 2320),
        ];
        assert_eq!(
            heard_every_second(&words, &[2000, 3000, 4000, 5000]),
            ["ここだ。"]
        );
    }

    #[test]
    fn keeps_a_character_said_twice_when_its_times_move() {
        let spoken = |at| {
            vec![
                word("こ", at, at + 160),
                word("こ", at + 160, at + 320),
                word("だ。", at + 320, at + 480),
            ]
        };
        // One is committed before both are heard earlier, or both are before
        // they are heard later.
        for (at, moved) in [(1840, 1720), (1680, 1800)] {
            let mut stitcher =
                Stitcher::new(10_000, 1000, 5000, Limits::default()).with_agreement_ms(2000);
            let mut cues = Vec::new();
            for (at, end_ms) in [(at, 2000), (at, 3000), (moved, 4000)] {
                let mut heard = spoken(at);
                heard.retain(|word| word.end_ms <= end_ms);
                cues.extend(stitcher.accept(heard, window(end_ms, end_ms == 4000)).cues);
            }
            let texts: Vec<_> = cues.iter().map(|cue| cue.text.as_str()).collect();
            assert_eq!(texts, ["ここだ。"], "from {at} to {moved}");
        }
    }

    #[test]
    fn splits_a_long_cue_between_words_whose_times_move() {
        let mut stitcher =
            Stitcher::new(10_000, 1000, 5000, Limits::default()).with_agreement_ms(2000);
        let spoken = "この文章には七秒を超える長さの音声が含まれているのでそこが最後の部";
        let mut cues = Vec::new();
        for end_ms in (2000..=10_000).step_by(1000) {
            let mut heard: Vec<_> = (0..)
                .zip(spoken.chars())
                .map(|(i, c)| word(&c.to_string(), 80 + i * 200, 280 + i * 200))
                .collect();
            // The last window that hears them hears them earlier.
            let moved = if end_ms < 9000 { 0 } else { 80 };
            heard.push(word("で", 6880 - moved, 6920 - moved));
            heard.push(word("は", 6920 - moved, 7120));
            heard.retain(|word| word.end_ms <= end_ms && end_ms < 10_000);
            cues.extend(
                stitcher
                    .accept(heard, window(end_ms, end_ms == 10_000))
                    .cues,
            );
        }
        let texts: Vec<_> = cues.iter().map(|cue| cue.text.as_str()).collect();
        assert_eq!(texts.concat(), format!("{spoken}では"));
    }

    #[test]
    fn joins_chinese_and_japanese_without_spaces() {
        let word = |text: &str, start_ms| Word {
            text: text.into(),
            start_ms,
            end_ms: start_ms + 300,
            joined: false,
        };
        let cues = group(
            &[
                word("今日は", 0),
                word("いい", 300),
                word("天気です。", 600),
                word("第", 3000),
                word("3", 3300),
                word("章", 3600),
                word("OK", 6000),
                word("then", 6300),
            ],
            Limits::default(),
        );
        let texts: Vec<_> = cues.iter().map(|cue| cue.text.as_str()).collect();
        assert_eq!(texts, ["今日はいい天気です。", "第3章", "OK then"]);
        // Only the spaces the cue will hold count towards its length.
        let limits = Limits {
            max_chars: 4,
            ..Limits::default()
        };
        let texts: Vec<_> = group(&[word("今日", 0), word("天気", 300)], limits)
            .into_iter()
            .map(|cue| cue.text)
            .collect();
        assert_eq!(texts, ["今日天気"]);
        // Digits the tokenizer split, joined as the model's text has them.
        let joined = |text: &str, start_ms| Word {
            joined: true,
            ..word(text, start_ms)
        };
        let cues = group(
            &[
                word("今天是", 0),
                joined("20", 300),
                joined("2", 400),
                joined("6", 500),
                joined("年", 600),
            ],
            Limits::default(),
        );
        assert_eq!(
            cues.first().map(|cue| cue.text.as_str()),
            Some("今天是2026年")
        );
    }

    #[test]
    fn defers_words_near_the_window_end() {
        let mut stitcher = stitcher();
        let committed = stitcher.accept(
            vec![word("Hello.", 5000, 6400), word("There", 9200, 9900)],
            window(10_000, false),
        );
        assert_eq!(texts(&committed.cues), [(5000, "Hello.")]);
        assert_eq!(stitcher.committed_until(), 9000);
        assert_eq!(stitcher.context_start(), 4000);
        // The next window repeats context and transcribes the held word with
        // its full audio.
        let committed = stitcher.accept(
            vec![
                word("Hello.", 5030, 6420),
                word("There", 9210, 9950),
                word("friend.", 10_000, 10_500),
            ],
            window(20_000, false),
        );
        assert_eq!(texts(&committed.cues), [(9210, "There friend.")]);
        assert_eq!(stitcher.committed_until(), 19_000);
    }

    #[test]
    fn continues_a_sentence_across_windows() {
        let mut stitcher = stitcher();
        let committed = stitcher.accept(
            vec![word("We", 3000, 3300), word("have", 3300, 3700)],
            window(5000, false),
        );
        assert_eq!(texts(&committed.cues), []);
        assert_eq!(stitcher.open_since(), Some(3000));
        let committed = stitcher.accept(
            vec![
                word("We", 3010, 3300),
                word("have", 3300, 3700),
                word("a", 4100, 4200),
                word("problem.", 4200, 4900),
            ],
            window(10_000, false),
        );
        assert_eq!(texts(&committed.cues), [(3000, "We have a problem.")]);
        assert_eq!(stitcher.open_since(), None);
    }

    #[test]
    fn agreement_waits_for_a_second_transcription() {
        let mut stitcher = stitcher().with_agreement_ms(3000);
        let committed = stitcher.accept(
            vec![word("Early.", 1000, 2300), word("Maybe", 7000, 7400)],
            window(10_000, false),
        );
        assert_eq!(texts(&committed.cues), [(1000, "Early.")]);
        // The silence before the held word waits for agreement too.
        assert_eq!(stitcher.committed_until(), 6000);
        // The next transcription changes the tentative word; only the agreed
        // one commits.
        let committed = stitcher.accept(
            vec![
                word("Early.", 1000, 2300),
                word("Maybe,", 7010, 7400),
                word("yes.", 7500, 8800),
            ],
            window(12_000, false),
        );
        assert_eq!(texts(&committed.cues), []);
        assert_eq!(stitcher.committed_until(), 7500);
        let committed = stitcher.accept(
            vec![word("Maybe,", 7000, 7400), word("yes.", 7520, 8800)],
            window(15_000, false),
        );
        assert_eq!(texts(&committed.cues), [(7010, "Maybe, yes.")]);
    }

    #[test]
    fn keeps_words_an_earlier_window_missed() {
        let mut stitcher = stitcher().with_agreement_ms(2000);
        let full = [
            word("sata", 5000, 6000),
            word("mesta", 7600, 8000),
            word("do", 8000, 8400),
            word("18", 8500, 8900),
        ];
        // The first window misses the two words before the one it holds.
        let missed = vec![word("sata", 5000, 6000), word("18", 8500, 8900)];
        let mut heard = Vec::new();
        for (end_ms, words) in [
            (10_000, missed),
            (11_000, full.to_vec()),
            (12_000, full.to_vec()),
        ] {
            heard.extend(stitcher.accept(words, window(end_ms, false)).words);
        }
        assert_eq!(heard, full);
    }

    #[test]
    fn silence_waits_for_a_second_window() {
        let mut stitcher = stitcher().with_agreement_ms(2000);
        let _silent = stitcher.accept(Vec::new(), window(10_000, false));
        // The holdback and the agreement margin before the window's end.
        assert_eq!(stitcher.committed_until(), 7000);
        let committed = stitcher.accept(vec![word("Da.", 7200, 7900)], window(11_000, false));
        assert_eq!(committed.words, [word("Da.", 7200, 7900)]);
    }

    #[test]
    fn waiting_silence_does_not_stall_large_buffers() {
        // The default limits, with audio arriving 2 s at a time.
        let mut stitcher =
            Stitcher::new(10_000, 1000, 5000, Limits::default()).with_agreement_ms(2000);
        for end_ms in [2000, 4000, 6000] {
            assert!(!stitcher.accept(Vec::new(), window(end_ms, false)).forced);
        }
        // The window ending at 6 s missed this word.
        let committed = stitcher.accept(vec![word("Da.", 5250, 5650)], window(8000, false));
        assert_eq!(committed.words, []);
        let committed = stitcher.accept(vec![word("Da.", 5250, 5650)], window(10_000, false));
        assert_eq!(committed.words, [word("Da.", 5250, 5650)]);
    }

    #[test]
    fn keeps_a_held_word_whose_alignment_moves_earlier() {
        let mut stitcher = stitcher();
        let _committed = stitcher.accept(
            vec![word("Okay.", 3000, 5400), word("there", 8700, 9900)],
            window(10_000, false),
        );
        assert_eq!(stitcher.committed_until(), 8700);
        let committed = stitcher.accept(
            vec![word("Okay.", 3000, 5400), word("there.", 8550, 9900)],
            window(20_000, true),
        );
        assert_eq!(texts(&committed.cues), [(8550, "there.")]);
    }

    #[test]
    fn skips_duplicates_and_advances_through_silence() {
        let mut stitcher = stitcher();
        let _committed = stitcher.accept(vec![word("One", 8800, 8990)], window(10_000, false));
        let committed = stitcher.accept(vec![word("One", 8850, 9050)], window(20_000, false));
        // Only the first transcription's cue, which waited for a possible
        // continuation.
        assert_eq!(texts(&committed.cues), [(8800, "One")]);
        assert_eq!(stitcher.committed_until(), 19_000);
    }

    #[test]
    fn commits_a_stalled_window() {
        let mut stitcher = Stitcher::new(5000, 1000, 15_000, Limits::default());
        let committed = stitcher.accept(vec![word("Long", 100, 15_900)], window(16_000, false));
        assert_eq!(texts(&committed.cues), [(100, "Long")]);
        assert_eq!(stitcher.committed_until(), 16_000);
    }

    #[test]
    fn trusted_words_commit_even_behind_the_settled_point() {
        let mut stitcher = Stitcher::trusted(Limits::default());
        let committed = stitcher.accept(vec![word("Hello.", 0, 1300)], window(3000, false));
        assert_eq!(texts(&committed.cues), [(0, "Hello.")]);
        assert_eq!(stitcher.committed_until(), 3000);
        // Confirmed late, starting before the point silence was settled to,
        // and repeated: still committed, in order.
        let committed = stitcher.accept(
            vec![
                word("No,", 2500, 2700),
                word("no,", 2750, 2900),
                word("no.", 2950, 4000),
            ],
            window(4000, false),
        );
        assert_eq!(texts(&committed.cues), [(2500, "No, no, no.")]);
    }

    #[test]
    fn the_last_window_closes_everything() {
        let mut stitcher = stitcher();
        let committed = stitcher.accept(
            vec![word("No", 1000, 1200), word("end", 1300, 1500)],
            window(1600, true),
        );
        assert_eq!(texts(&committed.cues), [(1000, "No end")]);
        assert_eq!(stitcher.open_since(), None);
    }
}
