//! Speech a transcription left out. With long audio before it, the model can
//! write nothing for a phrase, or a whole sentence, that it hears well in
//! shorter audio; so the stretches where the voice detector hears speech and
//! no word was written are transcribed once more, each on its own.

use tinyasr::{Vad, VadState};
use transcription::stitch::{Word, align};
use transcription::{ms_sample, sample_ms};

/// Samples the voice detector takes at a time.
const FRAME: usize = 512;
/// The probability above which a frame is speech.
const SPEECH: f32 = 0.5;
/// Word times are this rough: speech this close to a word belongs to it.
const EDGE_MS: i64 = 150;
/// Pauses up to this long do not split a gap.
const PAUSE_MS: i64 = 400;
/// Less speech than this is not worth another look.
const MIN_SPEECH_MS: i64 = 400;
/// Audio heard on either side of a gap.
const PAD_MS: i64 = 1000;
/// How far outside its gap the middle of a new word may be.
const SLACK_MS: i64 = 100;
/// A word written this close to the same word heard again can be that word.
const REPEAT_MS: i64 = 700;

/// A gap this far before the commit point has no word left to commit: more
/// than the stitcher's tolerances and `SLACK_MS` together.
const COMMITTED_MS: i64 = 1000;

/// A stretch of speech without words, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    from: i64,
    to: i64,
}

impl Gap {
    /// Whether words found in the gap would be dropped, as the first
    /// `committed_ms` are already committed.
    pub fn is_committed(self, committed_ms: i64) -> bool {
        self.to + COMMITTED_MS <= committed_ms
    }

    /// The samples to transcribe again, out of `len`; `None` if they are all
    /// of them, which would give the same words again.
    pub fn samples(self, len: usize) -> Option<std::ops::Range<usize>> {
        let start = ms_sample((self.from - PAD_MS).max(0));
        let end = ms_sample(self.to + PAD_MS).min(len);
        (start < end && (start, end) != (0, len)).then_some(start..end)
    }
}

/// Whether each frame of `pcm` is speech.
pub fn speech(vad: &Vad, pcm: &[f32]) -> Vec<bool> {
    let mut state = VadState::new();
    pcm.as_chunks::<FRAME>()
        .0
        .iter()
        .map(|frame| vad.chunk(&mut state, frame) > SPEECH)
        .collect()
}

/// The stretches of `speech` that none of `words` covers.
pub fn unheard(speech: &[bool], words: &[Word]) -> Vec<Gap> {
    let mut gaps: Vec<(Gap, i64)> = Vec::new();
    for (index, _) in speech.iter().enumerate().filter(|(_, speech)| **speech) {
        let (from, to) = (sample_ms(index * FRAME), sample_ms((index + 1) * FRAME));
        if words
            .iter()
            .any(|word| from >= word.start_ms - EDGE_MS && from <= word.end_ms + EDGE_MS)
        {
            continue;
        }
        match gaps.last_mut() {
            Some((gap, spoken))
                if from - gap.to <= PAUSE_MS
                    && !words
                        .iter()
                        .any(|word| (gap.to..from).contains(&word.start_ms)) =>
            {
                gap.to = to;
                *spoken += to - from;
            }
            _ => gaps.push((Gap { from, to }, to - from)),
        }
    }
    gaps.into_iter()
        .filter(|(_, spoken)| *spoken >= MIN_SPEECH_MS)
        .map(|(gap, _)| gap)
        .collect()
}

/// Adds to `words` those of `again`, on the same timeline, that are in `gap`.
pub fn fill(words: &mut Vec<Word>, again: Vec<Word>, gap: Gap) {
    // A whole recording has many words that cannot be in this audio.
    let near = gap.from - PAD_MS - REPEAT_MS..=gap.to + PAD_MS + REPEAT_MS;
    let known: Vec<_> = words
        .iter()
        .filter(|word| near.contains(&word.start_ms))
        .collect();
    let repeats = align(&known, &again, REPEAT_MS);
    let middle = |word: &Word| i64::midpoint(word.start_ms, word.end_ms);
    let on = |a: &Word, b: &Word| (a.start_ms..a.end_ms).contains(&middle(b));
    // Each new word, whether it is in the gap, and whether it can come along
    // with one that is: nothing is written where it is, and it is not in the
    // speech after the gap, which can be the next one.
    let pieces: Vec<_> = again
        .into_iter()
        .zip(repeats)
        .map(|(word, repeat)| {
            let at = middle(&word);
            let new = repeat.is_none();
            let inside = (gap.from - SLACK_MS..=gap.to + SLACK_MS).contains(&at);
            let free = at <= gap.to + PAUSE_MS
                && !known
                    .iter()
                    .any(|known| on(known, &word) || on(&word, known));
            (word, new && inside, new && free)
        })
        .collect();
    // A phrase written without spaces comes in many short pieces, and their
    // times can be off by more than the slack: if one is in the gap, the
    // others come along, up to what is already written.
    let together = |(before, _, free): &(Word, _, bool), (after, _, next): &(Word, _, bool)| {
        let between = middle(before)..middle(after);
        after.joined
            && *free
            && *next
            && !known.iter().any(|known| between.contains(&middle(known)))
    };
    let mut found = Vec::new();
    for phrase in pieces.chunk_by(together) {
        let whole = phrase.iter().any(|(_, inside, free)| *inside && *free);
        let taken = phrase
            .iter()
            .filter(|(_, inside, free)| *inside || (whole && *free));
        found.extend(taken.map(|(word, ..)| word.clone()));
    }
    words.extend(found);
    words.sort_by_key(|word| (word.start_ms, word.end_ms));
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

    /// Ten seconds of frames, with speech in the given stretches.
    fn frames(spoken: &[(i64, i64)]) -> Vec<bool> {
        (0..ms_sample(10_000) / FRAME)
            .map(|index| {
                let at = sample_ms(index * FRAME);
                spoken.iter().any(|&(from, to)| (from..to).contains(&at))
            })
            .collect()
    }

    #[test]
    fn finds_speech_without_words() {
        let words = [word("Dobar", 1000, 1400), word("dan.", 7000, 7400)];
        // The pause at 4 s is short enough to be inside one gap.
        let gaps = unheard(&frames(&[(1000, 1400), (3008, 4000), (4192, 5024)]), &words);
        assert_eq!(
            gaps,
            [Gap {
                from: 3008,
                to: 5024
            }]
        );
        assert_eq!(
            gaps.first().and_then(|gap| gap.samples(160_000)),
            Some(ms_sample(2008)..ms_sample(6024))
        );
    }

    #[test]
    fn leaves_words_silence_and_short_sounds_alone() {
        let words = [word("Dobar", 1000, 1400)];
        // Speech a little past a word's edges is that word's.
        assert_eq!(unheard(&frames(&[(900, 1500)]), &words), []);
        assert_eq!(unheard(&frames(&[(3000, 3300)]), &words), []);
        assert_eq!(unheard(&frames(&[]), &words), []);
    }

    #[test]
    fn does_not_repeat_the_whole_audio() {
        let gap = Gap {
            from: 500,
            to: 1500,
        };
        assert_eq!(gap.samples(ms_sample(2000)), None);
        assert_eq!(gap.samples(ms_sample(3000)), Some(0..ms_sample(2500)));
    }

    #[test]
    fn skips_gaps_well_before_the_commit_point() {
        let gap = Gap {
            from: 500,
            to: 1500,
        };
        assert!(!gap.is_committed(0));
        assert!(!gap.is_committed(2499));
        assert!(gap.is_committed(2500));
    }

    #[test]
    fn fills_a_gap_in_time_order() {
        let mut words = vec![word("sata", 1000, 1500), word("18", 4000, 4400)];
        let again = vec![
            // Heard before, with other punctuation and a little later.
            word("Sata,", 1300, 1600),
            word("biračkih", 2000, 2500),
            word("mesta", 2600, 3000),
            // Outside the gap.
            word("sati", 4500, 4800),
        ];
        fill(
            &mut words,
            again,
            Gap {
                from: 1400,
                to: 3000,
            },
        );
        let texts: Vec<_> = words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(texts, ["sata", "biračkih", "mesta", "18"]);
    }

    #[test]
    fn keeps_a_word_said_twice() {
        let mut words = vec![word("Very,", 1000, 1200)];
        let again = vec![
            word("very,", 1040, 1240),
            word("very", 1600, 1800),
            word("good.", 1840, 2240),
        ];
        fill(
            &mut words,
            again,
            Gap {
                from: 1376,
                to: 2240,
            },
        );
        let texts: Vec<_> = words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(texts, ["Very,", "very", "good."]);
    }

    #[test]
    fn does_not_repeat_words_whose_times_moved() {
        let mut words = vec![word("No,", 1000, 1160), word("no,", 1200, 1400)];
        let again = vec![
            word("no,", 1168, 1360),
            word("no,", 1368, 1580),
            word("stop.", 1700, 2100),
        ];
        fill(
            &mut words,
            again,
            Gap {
                from: 1568,
                to: 2112,
            },
        );
        let texts: Vec<_> = words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(texts, ["No,", "no,", "stop."]);
    }

    #[test]
    fn takes_the_whole_of_an_unspaced_phrase() {
        let joined = |text, start_ms, end_ms| Word {
            joined: true,
            ..word(text, start_ms, end_ms)
        };
        let mut words = vec![word("ที่", 3000, 3200)];
        let again = vec![
            word("ๆ", 1200, 1240),
            // Timed before the gap, as is the word before it.
            word("ก่", 1584, 1664),
            joined("อ", 1664, 1704),
            joined("น", 1744, 1784),
            joined("ใด", 2700, 2900),
            joined("ที่", 3040, 3240),
            joined("ทะ", 3240, 3400),
        ];
        fill(
            &mut words,
            again,
            Gap {
                from: 1824,
                to: 2600,
            },
        );
        let texts: Vec<_> = words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(texts, ["ก่", "อ", "น", "ใด", "ที่"]);
    }

    #[test]
    fn a_phrase_does_not_reach_across_a_written_word() {
        let joined = |text, start_ms, end_ms| Word {
            joined: true,
            ..word(text, start_ms, end_ms)
        };
        // The first piece is before the written word, or lies over it.
        for first in [word("มี", 1496, 1576), word("มี", 1576, 1816)] {
            let mut words = vec![word("ดี", 1600, 1680)];
            let again = vec![first, joined("มา", 1816, 1896), joined("ก", 2096, 2136)];
            fill(
                &mut words,
                again,
                Gap {
                    from: 1856,
                    to: 2368,
                },
            );
            let texts: Vec<_> = words.iter().map(|word| word.text.as_str()).collect();
            assert_eq!(texts, ["ดี", "มา", "ก"]);
        }
    }

    #[test]
    fn a_phrase_does_not_reach_into_the_next_gap() {
        let joined = |text, start_ms, end_ms| Word {
            joined: true,
            ..word(text, start_ms, end_ms)
        };
        let mut words = vec![word("好", 0, 200)];
        // The end of the audio cuts the last one, which is then misheard.
        let first = vec![
            word("我", 1040, 1240),
            joined("想", 1240, 1440),
            joined("去", 1440, 1600),
            joined("北", 2140, 2340),
            joined("井", 2340, 2600),
        ];
        let second = vec![
            word("想", 1240, 1440),
            joined("去", 1440, 1600),
            joined("北", 2140, 2340),
            joined("京", 2340, 2540),
            joined("吧", 2540, 2800),
        ];
        for (again, from, to) in [(first, 1000, 1600), (second, 2100, 2900)] {
            fill(&mut words, again, Gap { from, to });
        }
        let text: String = words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(text, "好我想去北京吧");
    }
}
