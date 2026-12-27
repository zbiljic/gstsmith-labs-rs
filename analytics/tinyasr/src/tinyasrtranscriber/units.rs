//! Japanese and Cantonese are written without spaces, but unlike the
//! Chinese pack, theirs do not say so: a whole sentence comes back as one
//! word, too long for a window to commit. What the Chinese pack says is added
//! to them as they are loaded, and each character is timed on its own.

/// What the Chinese pack says of how its languages are written, apart from
/// their quotes.
const UNSPACED: [(&str, &str); 4] = [
    ("units", "char"),
    ("full_stop", "。"),
    ("ends", "。？！"),
    ("trim", "，、；："),
];

/// Whether the pack of `languages` lacks the settings of a language written
/// without spaces.
pub fn missing(languages: &[&str]) -> bool {
    languages.contains(&"ja") || languages.contains(&"yue")
}

/// Adds the settings to the unpacked model `file` for its first `languages`
/// languages; `None` if it is not laid out as expected.
pub fn add(file: &mut Vec<u8>, languages: usize) -> Option<()> {
    // The magic, then integer settings: a count, and names with values.
    let mut at = 4;
    for _ in 0..number(file, &mut at)? {
        skip_text(file, &mut at)?;
        at += 4;
    }
    // Text settings, likewise.
    let count_at = at;
    let count = number(file, &mut at)?;
    for _ in 0..count {
        skip_text(file, &mut at)?;
        skip_text(file, &mut at)?;
    }
    let mut added = Vec::new();
    for language in 0..languages {
        for (name, value) in UNSPACED {
            push_text(&mut added, &format!("lang.{language}.{name}"))?;
            push_text(&mut added, value)?;
        }
    }
    // The tensors after this are aligned to four bytes.
    push_text(&mut added, "pad")?;
    let pad = (4 - (added.len() + 2) % 4) % 4;
    push_text(&mut added, " ".repeat(pad).as_str())?;
    let count = count + u32::try_from(languages * UNSPACED.len() + 1).ok()?;
    file.get_mut(count_at..count_at + 4)?
        .copy_from_slice(&count.to_le_bytes());
    file.splice(at..at, added);
    Some(())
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
        assert_eq!(add(&mut file, 1), Some(()));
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
    fn refuses_a_file_that_ends_early() {
        assert_eq!(add(&mut b"TZF7\x01\0\0\0\x05\0chu".to_vec(), 1), None);
        assert_eq!(add(&mut Vec::new(), 1), None);
    }

    #[test]
    fn knows_the_packs_that_lack_them() {
        let packs: Vec<_> = super::super::packs::PACKS
            .iter()
            .filter(|pack| missing(pack.languages))
            .map(|pack| pack.file.name)
            .collect();
        assert_eq!(packs, ["ja.tzf", "yue.tzf"]);
    }
}
