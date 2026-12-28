//! Some languages are written without spaces, but unlike the Chinese pack,
//! theirs do not say so: a whole phrase or sentence comes back as one word,
//! too long for a window to commit. The setting is added to these packs as
//! they are loaded, and each character is timed on its own.
//!
//! The library times only characters from the CJK blocks on, so Thai and Lao
//! letters are moved there in the pack, and back in the words it writes.

use transcription::stitch::Word;

/// What the Chinese pack says of how its languages are written, apart from
/// their quotes.
const CHINESE: &[(&str, &str)] = &[
    ("units", "char"),
    ("full_stop", "。"),
    ("ends", "。？！"),
    ("trim", "，、；："),
];

/// Thai and Lao end sentences as English does, if at all.
const THAI: &[(&str, &str)] = &[("units", "char")];

/// How far the Thai and Lao blocks are moved: onto CJK characters that take
/// as many bytes.
const MOVED: u32 = 0x4000;

/// What a pack lacks of a language written without spaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unspaced {
    Chinese,
    Thai,
}

impl Unspaced {
    /// What the pack of `languages` lacks, if anything.
    pub fn of(languages: &[&str]) -> Option<Self> {
        let any = |of: [&str; 2]| of.iter().any(|language| languages.contains(language));
        if any(["ja", "yue"]) {
            Some(Self::Chinese)
        } else {
            any(["th", "lo"]).then_some(Self::Thai)
        }
    }

    /// Adds it to the unpacked model `file` for its first `languages`
    /// languages; `None` if it is not laid out as expected.
    pub fn add(self, file: &mut Vec<u8>, languages: usize) -> Option<()> {
        match self {
            Self::Chinese => add(file, languages, CHINESE),
            Self::Thai => {
                move_letters(file)?;
                add(file, languages, THAI)
            }
        }
    }

    /// The words of a pack it was added to, as they are written.
    pub fn restore(self, words: Vec<Word>) -> Vec<Word> {
        if self == Self::Chinese {
            return words;
        }
        let mut restored: Vec<Word> = Vec::new();
        for mut word in words {
            word.text = word.text.chars().map(back).collect();
            match restored.last_mut() {
                Some(last) if word.joined && inseparable(&last.text, &word.text) => {
                    last.text.push_str(&word.text);
                    last.end_ms = last.end_ms.max(word.end_ms);
                }
                _ => restored.push(word),
            }
        }
        restored
    }
}

fn moved(c: char) -> char {
    match c {
        '\u{e00}'..='\u{eff}' => char::from_u32(c as u32 + MOVED).unwrap_or(c),
        _ => c,
    }
}

fn back(c: char) -> char {
    match c {
        '\u{4e00}'..='\u{4eff}' => char::from_u32(c as u32 - MOVED).unwrap_or(c),
        _ => c,
    }
}

/// Whether Thai or Lao `after` is written onto `before`: a vowel or a mark
/// belongs to the consonant before it, but some vowels to the one after.
fn inseparable(before: &str, after: &str) -> bool {
    before.ends_with(|c| matches!(c, '\u{e40}'..='\u{e44}' | '\u{ec0}'..='\u{ec4}'))
        || after.starts_with(|c| {
            matches!(c,
                '\u{e2f}'..='\u{e3a}' | '\u{e45}'..='\u{e4e}'
                | '\u{eaf}'..='\u{ebd}' | '\u{ec6}'..='\u{ece}')
        })
}

/// Moves the letters of the tokens, and of the text settings, which list the
/// letters of each language.
fn move_letters(file: &mut [u8]) -> Option<()> {
    let mut at = texts(file)?;
    for _ in 0..number(file, &mut at)? {
        skip_text(file, &mut at)?;
        move_text(file, &mut at)?;
    }
    // The tokens end the file, after a count.
    let first = b"\x05\0<blk>";
    let tokens = file.windows(first.len()).rposition(|text| text == first)?;
    let mut at = tokens.checked_sub(4)?;
    for _ in 0..number(file, &mut at)? {
        move_text(file, &mut at)?;
    }
    (at == file.len()).then_some(())
}

fn move_text(file: &mut [u8], at: &mut usize) -> Option<()> {
    let start = *at + 2;
    skip_text(file, at)?;
    let bytes = file.get_mut(start..*at)?;
    let text: String = std::str::from_utf8(bytes)
        .ok()?
        .chars()
        .map(moved)
        .collect();
    // Moved letters take as many bytes.
    if text.len() != bytes.len() {
        return None;
    }
    bytes.copy_from_slice(text.as_bytes());
    Some(())
}

/// Adds `settings` for the first `languages` languages.
fn add(file: &mut Vec<u8>, languages: usize, settings: &[(&str, &str)]) -> Option<()> {
    let count_at = texts(file)?;
    let mut at = count_at;
    let count = number(file, &mut at)?;
    for _ in 0..count {
        skip_text(file, &mut at)?;
        skip_text(file, &mut at)?;
    }
    let mut added = Vec::new();
    for language in 0..languages {
        for (name, value) in settings {
            push_text(&mut added, &format!("lang.{language}.{name}"))?;
            push_text(&mut added, value)?;
        }
    }
    // The tensors after this are aligned to four bytes.
    push_text(&mut added, "pad")?;
    let pad = (4 - (added.len() + 2) % 4) % 4;
    push_text(&mut added, " ".repeat(pad).as_str())?;
    let count = count + u32::try_from(languages * settings.len() + 1).ok()?;
    file.get_mut(count_at..count_at + 4)?
        .copy_from_slice(&count.to_le_bytes());
    file.splice(at..at, added);
    Some(())
}

/// Where the text settings start, with their count: after the magic and the
/// integer settings, a count and names with values.
fn texts(file: &[u8]) -> Option<usize> {
    let mut at = 4;
    for _ in 0..number(file, &mut at)? {
        skip_text(file, &mut at)?;
        at += 4;
    }
    Some(at)
}

fn number(file: &[u8], at: &mut usize) -> Option<u32> {
    let bytes = file.get(*at..)?.first_chunk()?;
    *at += bytes.len();
    Some(u32::from_le_bytes(*bytes))
}

fn skip_text(file: &[u8], at: &mut usize) -> Option<()> {
    let length = file.get(*at..)?.first_chunk()?;
    *at += length.len() + usize::from(u16::from_le_bytes(*length));
    (*at <= file.len()).then_some(())
}

fn push_text(to: &mut Vec<u8>, text: &str) -> Option<()> {
    to.extend(u16::try_from(text.len()).ok()?.to_le_bytes());
    to.extend(text.as_bytes());
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_settings_and_keeps_the_alignment() {
        let mut file = b"TZF7".to_vec();
        file.extend(1u32.to_le_bytes());
        push_text(&mut file, "chunk");
        file.extend(16u32.to_le_bytes());
        file.extend(1u32.to_le_bytes());
        push_text(&mut file, "lang.0");
        push_text(&mut file, "ja");
        let before = file.len();
        file.extend(b"tensors");
        assert_eq!(Unspaced::Chinese.add(&mut file, 1), Some(()));
        assert!(file.ends_with(b"tensors"));
        assert_eq!((file.len() - before - 7) % 4, 0);

        let mut at = 4 + 4 + 7 + 4;
        assert_eq!(number(&file, &mut at), Some(6));
        let mut texts = Vec::new();
        for _ in 0..12 {
            let start = at + 2;
            assert_eq!(skip_text(&file, &mut at), Some(()));
            texts.push(String::from_utf8_lossy(
                file.get(start..at).unwrap_or_default(),
            ));
        }
        assert_eq!(
            texts.get(..4),
            Some(&["lang.0", "ja", "lang.0.units", "char"].map(Into::into)[..])
        );
        assert_eq!(at, file.len() - 7);
    }

    #[test]
    fn moves_thai_letters_in_tokens_and_settings() {
        let mut file = b"TZF7".to_vec();
        file.extend(0u32.to_le_bytes());
        file.extend(1u32.to_le_bytes());
        push_text(&mut file, "lang.0.own");
        push_text(&mut file, "กA");
        // Bytes that look like a letter in a tensor stay.
        file.extend("ก".as_bytes());
        file.extend(3u32.to_le_bytes());
        for token in ["<blk>", "▁t", "▁ນ້ำ"] {
            push_text(&mut file, token);
        }
        assert_eq!(move_letters(&mut file), Some(()));
        let text = String::from_utf8_lossy(&file);
        assert_eq!(text.matches('ก').count(), 1);
        assert!(text.contains("\u{4e01}A"));
        assert!(text.ends_with("▁\u{4e99}\u{4ec9}\u{4e33}"));
        assert_eq!(text.chars().map(back).filter(|c| *c == 'ก').count(), 2);

        // Something after the tokens is not what is expected.
        file.push(0);
        assert_eq!(move_letters(&mut file), None);
    }

    #[test]
    fn keeps_vowels_and_marks_with_their_consonant() {
        let heard = |text: &str| -> Vec<_> {
            text.split(' ')
                .flat_map(|phrase| phrase.chars().enumerate())
                .zip(0..)
                .map(|((index, c), at)| Word {
                    text: moved(c).to_string(),
                    start_ms: at * 40,
                    end_ms: at * 40 + 40,
                    joined: index > 0,
                })
                .collect()
        };
        let written = |text: &str| -> Vec<_> {
            Unspaced::Thai
                .restore(heard(text))
                .into_iter()
                .map(|word| (word.text, word.start_ms, word.end_ms, word.joined))
                .collect()
        };
        let word = |text: &str, start, end, joined| (text.to_owned(), start, end, joined);
        assert_eq!(
            written("เด็ก น้ำ"),
            [
                word("เด็", 0, 120, false),
                word("ก", 120, 160, true),
                word("น้ำ", 160, 280, false),
            ]
        );
        assert_eq!(
            written("ແມ່ນ"),
            [word("ແມ່", 0, 120, false), word("ນ", 120, 160, true)]
        );
    }

    #[test]
    fn refuses_a_file_that_ends_early() {
        for unspaced in [Unspaced::Chinese, Unspaced::Thai] {
            let mut file = b"TZF7\x01\0\0\0\x05\0chu".to_vec();
            assert_eq!(unspaced.add(&mut file, 1), None);
            assert_eq!(unspaced.add(&mut Vec::new(), 1), None);
        }
    }

    #[test]
    fn knows_the_packs_that_lack_them() {
        let packs: Vec<_> = super::super::packs::PACKS
            .iter()
            .filter_map(|pack| Some((pack.file.name, Unspaced::of(pack.languages)?)))
            .collect();
        assert_eq!(
            packs,
            [
                ("ja.tzf", Unspaced::Chinese),
                ("th-lo.tzf", Unspaced::Thai),
                ("yue.tzf", Unspaced::Chinese),
            ]
        );
    }
}
