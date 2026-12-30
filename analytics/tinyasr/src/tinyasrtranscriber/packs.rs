//! The published models: which file has which languages, and a directory of
//! them that downloads what is missing.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use flate2::read::GzDecoder;
use sha2::{Digest as _, Sha256};

/// The upstream commit the files and their checksums are from, the one
/// `Cargo.toml` pins the library to.
pub const REVISION: &str = "c2e03f26442ab2e4b9e14c3919a85eede2f86d84";
const SOURCE: &str = "https://raw.githubusercontent.com/dkaraush/tinyasr";
/// Limits on what a download can be, well above the largest file.
const MAX_COMPRESSED: u64 = 64 << 20;
const MAX_UNPACKED: u64 = 256 << 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// A published file, stored unpacked under `name`.
#[derive(Debug, PartialEq, Eq)]
pub struct File {
    pub name: &'static str,
    /// Of the gzipped file, as published.
    sha256: &'static str,
}

/// A recognizer and the languages it has, in its spelling.
#[derive(Debug, PartialEq, Eq)]
pub struct Pack {
    pub file: File,
    pub languages: &'static [&'static str],
}

const fn pack(
    name: &'static str,
    sha256: &'static str,
    languages: &'static [&'static str],
) -> Pack {
    Pack {
        file: File { name, sha256 },
        languages,
    }
}

/// Finds speech; every recognizer needs it.
pub const VAD: File = File {
    name: "silero_vad.onnx",
    sha256: "4f4fd094f7d05a852d037c5c190c91fd2c0b87047f4f788da63ad7322e7fbc13",
};
/// Identifies the spoken language.
pub const LID: File = File {
    name: "tinylid.bin",
    sha256: "3c5a84e8ef21c8245f07a9fe1f3ea2c0bf1366b2a2db7ecc26668d491ecf8e79",
};

/// A language in several packs is taken from the first: English from the
/// pack upstream benchmarks it with, others from their own pack.
pub const PACKS: &[Pack] = &[
    pack(
        "en-ru-uk.tzf",
        "5215d4e6c90b9c119f1267862d83833ba5b6ea9c28c5df4ebefe4265e26f2f53",
        &["en", "ru", "uk"],
    ),
    pack(
        "bn.tzf",
        "acf676cdf33b97072f83224a5af7af105f1a4d86d7e448b6a4afc5d387cba791",
        &["bn"],
    ),
    pack(
        "fa.tzf",
        "aaec798b1752cac92070a21f76ade1eb5773d118990345006f92891978a81514",
        &["fa"],
    ),
    pack(
        "am.tzf",
        "51a75b6df8bdc1b1d220015c5a9849499dfe63b8e1c59b7e9d4fa5777f6bb827",
        &["am"],
    ),
    pack(
        "ar.tzf",
        "5fe1ead077de58c3ad899b9ca8f25bf64797872ca8f8a380d41a8ed927e8cbb4",
        &[
            "ar",
            "ar-EG",
            "ar-Levantine",
            "ar-Gulf",
            "ar-IQ",
            "ar-MA",
            "ar-DZ",
            "ar-TN",
            "ar-LY",
            "ar-SD",
            "ar-YE",
            "ar-MR",
        ],
    ),
    pack(
        "be.tzf",
        "550c75a2e67f7d9a8f9a294a30d174ea3d4e6823035ce7905581f034c406f744",
        &["be"],
    ),
    pack(
        "bg-sr-hr-bs-sl-mk.tzf",
        "633afa5ce0d5f8395bf340c40d74135e8c688e9039d7a29b2f3793ceb1fe55a9",
        &["bg", "sr", "sr_latn", "hr", "bs", "sl", "mk"],
    ),
    pack(
        "el.tzf",
        "d3f8672c1908d2bcc34c92ee33b32ea89deea0c0e94559b923d5b4a7f3cc2361",
        &["el"],
    ),
    pack(
        "en-es-it-pt.tzf",
        "7f2dcfcf16abd076769291aff538afa48ae08697c1ec69b90c7b9896f28b2e20",
        &["en", "es", "it", "pt"],
    ),
    pack(
        "en-fa.tzf",
        "026ec5da9f9eede7619f2c18e1fe2766a389dd6368f998572d2edc7cb9e36411",
        &["en", "fa"],
    ),
    pack(
        "en-km.tzf",
        "3c967ecf85208ef859f8610084df306b844f01a82f072aeda1413f960774d590",
        &["en", "km"],
    ),
    pack(
        "fr-de.tzf",
        "bad824503ae2250abab9004e36e863746e540209e01200a2294314e185a6b226",
        &["fr", "de"],
    ),
    pack(
        "gu-bn-pa-si-or-as.tzf",
        "5199fb8981ed019731d7baa1b078043607814b9c10ee76f0ef741a4583d9c83d",
        &["gu", "bn", "pa", "si", "or", "as"],
    ),
    pack(
        "he.tzf",
        "dcda824d137c690816796803af6dfccaab82beb3a1d9387e446803b12aa2d365",
        &["he"],
    ),
    pack(
        "hi-mr-ur.tzf",
        "5f537351717b1770462a9d5b5c073e02a8f861b7610afcf517f7b7127cff3840",
        &["hi", "hi-Deva", "mr", "mr-Deva", "ur"],
    ),
    pack(
        "hu-fi-et.tzf",
        "1a9748a89206e1dd0d34111d36e9c26e6ce81118da9258287601adcaaebca353",
        &["hu", "fi", "et"],
    ),
    pack(
        "id-ms.tzf",
        "6182c427226c7ac59e92690fb86cde8414eba8ecb41af1d048bfb19d0e552756",
        &["id", "ms"],
    ),
    pack(
        "ja.tzf",
        "a45ae9ceefd835f445129186d305162ee40a2c7603b2c8bd762e4a51cbb303d7",
        &["ja", "ja-Hira", "ja-Kana"],
    ),
    pack(
        "ka-hy.tzf",
        "28977ea8f4dae34968e1bc8f717dc8c34773fdbad97e5991c4fa369e22e5d73b",
        &["ka", "hy"],
    ),
    pack(
        "kk-ky.tzf",
        "8cebf29c2f128fbbeed46a93681f47303dc80d0418a723671ba56fe2c2da1f06",
        &["kk", "ky"],
    ),
    pack(
        "ko.tzf",
        "90628502ceb88b0d06f7d47a0d01f2a2c5be7ff5df940050c8a58837396a24f0",
        &["ko"],
    ),
    pack(
        "ku.tzf",
        "9036cad19914bbdef6e57e75632c397bfea8a38fa2c247ac07098deb73e4b04a",
        &["ku-Kurmanji", "ku-Sorani"],
    ),
    pack(
        "lt-lv.tzf",
        "908d833e27a77289c20ff114b9567e45836d33eb7b79af037df649906b7d6991",
        &["lt", "lv"],
    ),
    pack(
        "mn.tzf",
        "4ad0c074a4996f2e7de27a96504b5967fb53dc218b1c701c7c7b34d87f50f295",
        &["mn"],
    ),
    pack(
        "my.tzf",
        "d0deec7b8c745e5f66424c3b98e745d300b0c5f881372a040216dfcbdffda7ce",
        &["my"],
    ),
    pack(
        "nl-sv-no-da-is-af.tzf",
        "f3953e13b986071c11fc333ae6d9ca973fc0a67e9364fb5203e4ac7082e8d234",
        &["nl", "sv", "no-Bokmål", "no-Nynorsk", "da", "is", "af"],
    ),
    pack(
        "pl-cs-sk.tzf",
        "571550b959e5214de3d8426db75cf108eda63bb532795200c32f0838fbb91849",
        &["pl", "cs", "sk"],
    ),
    pack(
        "ro-sq.tzf",
        "3ded1e7a2330cf38ebabbf1521d90f91ab6f3c32fbf01be009910fc190546d91",
        &["ro", "sq"],
    ),
    pack(
        "ta-te-kn-ml.tzf",
        "650a602c38c3472f0edc7aed79419fa059dc1b8887dc2e49e2333503add04853",
        &["ta", "te", "kn", "ml"],
    ),
    pack(
        "tg.tzf",
        "33eaf337b15c98673606e8865be06aa5847c329aed16fd623ac80cdf46592785",
        &["tg"],
    ),
    pack(
        "th-lo.tzf",
        "eb8454822468b5d6b84846cd51ad92b1714278d435cefb818f8b43de68916e5c",
        &["th", "lo"],
    ),
    pack(
        "tk.tzf",
        "17c8a03f92f6a80f3d20536fea81b685b8fe801f7b2226c767cf0f27fb27c967",
        &["tk"],
    ),
    pack(
        "tr-az.tzf",
        "84120b4649fa4d0d44888ef149d03cac9e4cdfd895d3dd17739f07cc63c85f67",
        &["tr", "az"],
    ),
    pack(
        "tt-ba.tzf",
        "ef115fb5378a2dfed47504c39383fb64a57561fdc417044e1732a2959b7feb7c",
        &["tt", "ba"],
    ),
    pack(
        "uz.tzf",
        "525696fb30a35ca5adb5615faec55553f451b9c2aa5401b33fa15bec2ae833b6",
        &["en", "uz-Latn", "uz-Latin-Russian", "uz-Cyrl"],
    ),
    pack(
        "vi.tzf",
        "3181dd5e2382c447fb09e204b90dd43f5cf93d44dab32ee20bb2b162cee139bb",
        &["vi"],
    ),
    pack(
        "yue.tzf",
        "8e7cce5aed5c546930259bb7f0eb5073b72194c2a403775b5b30e00c32fec29e",
        &["yue"],
    ),
    pack(
        "zh.tzf",
        "5c381dab6ed388ac485c957835e3fe0d67edaebf00c98163b0666dabab478eea",
        &["zh-Hans", "zh-Hant"],
    ),
];

/// Common tags the packs spell another way.
const ALIASES: &[(&str, &str)] = &[
    ("ckb", "ku-sorani"),
    ("kmr", "ku-kurmanji"),
    ("nb", "no-bokmål"),
    ("nn", "no-nynorsk"),
    ("sh", "sr-latn"),
    ("zh-hk", "zh-hant"),
    ("zh-mo", "zh-hant"),
    ("zh-tw", "zh-hant"),
];

/// A language and the pack that has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choice {
    pub pack: &'static Pack,
    /// In the pack's spelling.
    pub language: &'static str,
}

impl Choice {
    /// The language alone, without script or region: `sr` for `sr_latn`.
    pub fn primary(&self) -> &'static str {
        primary(self.language)
    }
}

fn primary(code: &str) -> &str {
    code.split(['-', '_']).next().unwrap_or(code)
}

fn normal(tag: &str) -> String {
    tag.trim().to_lowercase().replace('_', "-")
}

/// Every language of every pack, each once.
pub fn all() -> impl Iterator<Item = Choice> {
    PACKS.iter().enumerate().flat_map(|(index, pack)| {
        pack.languages
            .iter()
            .filter(move |language| {
                !PACKS
                    .iter()
                    .take(index)
                    .any(|earlier| earlier.languages.contains(language))
            })
            .map(move |language| Choice { pack, language })
    })
}

/// The language `tag` names, ignoring case and `-` against `_`: the tag
/// itself, or else what is left after dropping subtags from its end
/// (`sr-Latn-RS` is `sr-Latn`), or else its primary language's first variant
/// (`uz` is `uz-Latn`).
pub fn resolve(tag: &str) -> Result<Choice, String> {
    let tag = normal(tag);
    let mut rest = Some(tag.as_str());
    while let Some(part) = rest {
        let code = ALIASES
            .iter()
            .find(|(alias, _)| *alias == part)
            .map_or(part, |(_, code)| code);
        if let Some(choice) = all().find(|choice| normal(choice.language) == code) {
            return Ok(choice);
        }
        rest = part.rsplit_once('-').map(|(shorter, _)| shorter);
    }
    all()
        .find(|choice| choice.primary() == primary(&tag))
        .ok_or_else(|| {
            let known: Vec<_> = all().map(|choice| choice.language).collect();
            format!("language {tag} is not one of {}", known.join(", "))
        })
}

/// The languages of a comma-separated list.
pub fn resolve_list(tags: &str) -> Result<Vec<Choice>, String> {
    tags.split(',')
        .filter(|tag| !tag.trim().is_empty())
        .map(resolve)
        .collect()
}

/// What the element tells the transcriber while the streaming thread is in
/// it.
#[derive(Default)]
pub struct Control {
    /// The element is stopping.
    pub stopping: AtomicBool,
    /// Between `FLUSH_START` and `FLUSH_STOP`.
    pub flushing: AtomicBool,
    /// The next audio is another recording, maybe in another language.
    pub restarted: AtomicBool,
}

impl Control {
    /// Whether to give up on what is in progress.
    pub fn cancelled(&self) -> bool {
        self.stopping.load(Ordering::SeqCst) || self.flushing.load(Ordering::SeqCst)
    }
}

/// A directory of unpacked files.
#[derive(Clone)]
pub struct Store {
    pub dir: PathBuf,
    /// Whether missing files may be downloaded.
    pub download: bool,
    pub control: Arc<Control>,
}

impl Store {
    pub fn has(&self, file: &File) -> bool {
        self.dir.join(file.name).is_file()
    }

    /// Where `file` is, after downloading it if it is missing.
    pub fn path(&self, file: &'static File, log: impl Fn(&str)) -> Result<PathBuf, String> {
        let path = self.dir.join(file.name);
        if path.is_file() {
            return Ok(path);
        }
        if !self.download {
            return Err(format!("{} is missing and download is off", path.display()));
        }
        let url = format!("{SOURCE}/{REVISION}/models/{}.gz", file.name);
        log(&format!("downloading {url} to {}", path.display()));
        // On its own thread, so that stopping does not wait for the network.
        let (sender, receiver) = mpsc::sync_channel(1);
        let control = Arc::clone(&self.control);
        let target = path.clone();
        std::thread::Builder::new()
            .name("tinyasr-download".to_owned())
            .spawn(move || {
                let result = fetch(&url, &control)
                    .and_then(|packed| install(&packed, file.sha256, &target))
                    .map_err(|err| format!("{url}: {err}"));
                // Nobody listens after a cancel.
                drop(sender.send(result));
            })
            .map_err(|err| format!("starting a download: {err}"))?;
        loop {
            match receiver.recv_timeout(CANCEL_POLL) {
                Ok(result) => return result.map(|()| path),
                Err(RecvTimeoutError::Timeout) if self.control.cancelled() => {
                    return Err("download cancelled".to_owned());
                }
                Err(RecvTimeoutError::Timeout) => (),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("the download stopped".to_owned());
                }
            }
        }
    }
}

fn fetch(url: &str, control: &Control) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .build()
        .into();
    let mut response = agent.get(url).call().map_err(|err| err.to_string())?;
    let mut body = response
        .body_mut()
        .with_config()
        .limit(MAX_COMPRESSED)
        .reader();
    let mut packed = Vec::new();
    loop {
        if control.cancelled() {
            return Err("cancelled".to_owned());
        }
        let read = body
            .by_ref()
            .take(1 << 20)
            .read_to_end(&mut packed)
            .map_err(|err| err.to_string())?;
        if read == 0 {
            return Ok(packed);
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            for nibble in [byte >> 4, byte & 15] {
                hex.extend(char::from_digit(nibble.into(), 16));
            }
            hex
        })
}

/// Checks a gzipped file and unpacks it to `target`, which only ever exists
/// complete.
fn install(packed: &[u8], sha256: &str, target: &Path) -> Result<(), String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let actual = sha256_hex(packed);
    if actual != sha256 {
        return Err(format!("SHA-256 is {actual}, not {sha256}"));
    }
    let mut unpacked = Vec::new();
    GzDecoder::new(packed)
        .take(MAX_UNPACKED)
        .read_to_end(&mut unpacked)
        .map_err(|err| format!("unpacking: {err}"))?;
    let write = || {
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)?;
        }
        let part = target.with_extension(format!(
            "part-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&part, &unpacked)
            .and_then(|()| fs::rename(&part, target))
            .inspect_err(|_| drop(fs::remove_file(&part)))
    };
    write().map_err(|err: std::io::Error| format!("writing {}: {err}", target.display()))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use anyhow::{Result, ensure};
    use flate2::{Compression, write::GzEncoder};

    use super::*;

    fn language(tag: &str) -> Result<(&'static str, &'static str), String> {
        resolve(tag).map(|choice| (choice.language, choice.pack.file.name))
    }

    #[test]
    fn resolves_tags_to_packs() {
        const BALKAN: &str = "bg-sr-hr-bs-sl-mk.tzf";
        assert_eq!(language("sr"), Ok(("sr", BALKAN)));
        assert_eq!(language("sr-RS"), Ok(("sr", BALKAN)));
        assert_eq!(language("sr-Cyrl"), Ok(("sr", BALKAN)));
        assert_eq!(language(" sr-Latn "), Ok(("sr_latn", BALKAN)));
        assert_eq!(language("en-US"), Ok(("en", "en-ru-uk.tzf")));
        assert_eq!(language("fa"), Ok(("fa", "fa.tzf")));
        assert_eq!(language("bn"), Ok(("bn", "bn.tzf")));
        assert_eq!(language("uz"), Ok(("uz-Latn", "uz.tzf")));
        assert_eq!(language("nb"), Ok(("no-Bokmål", "nl-sv-no-da-is-af.tzf")));
        assert_eq!(language("zh_TW"), Ok(("zh-Hant", "zh.tzf")));
        // Subtags are dropped from the end, so a script outlives a region.
        assert_eq!(language("sr-Latn-RS"), Ok(("sr_latn", BALKAN)));
        assert_eq!(language("sh-RS"), Ok(("sr_latn", BALKAN)));
        assert_eq!(language("zh-Hant-TW"), Ok(("zh-Hant", "zh.tzf")));
        assert_eq!(language("ckb-IQ"), Ok(("ku-Sorani", "ku.tzf")));
        assert_eq!(
            language("nb-NO"),
            Ok(("no-Bokmål", "nl-sv-no-da-is-af.tzf"))
        );
        assert!(matches!(language("tlh"), Err(err) if err.contains("tlh is not one of en")));
        assert_eq!(language("").ok(), None);
        assert_eq!(resolve("sr-Latn").map(|choice| choice.primary()), Ok("sr"));
    }

    #[test]
    fn resolves_lists() {
        let languages = |tags| {
            resolve_list(tags).map(|list| list.iter().map(|c| c.language).collect::<Vec<_>>())
        };
        assert_eq!(languages("sr-Latn, en,"), Ok(vec!["sr_latn", "en"]));
        assert_eq!(languages(""), Ok(vec![]));
        assert_eq!(languages("sr,xx").ok(), None);
    }

    #[test]
    fn every_listed_language_resolves_to_itself() {
        for choice in all() {
            assert_eq!(resolve(choice.language), Ok(choice));
        }
    }

    #[test]
    fn installs_only_what_matches_the_checksum() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("tinyasr-install-{}", std::process::id()));
        let target = dir.join("model.tzf");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"weights")?;
        let packed = encoder.finish()?;
        let sha256 = sha256_hex(&packed);
        ensure!(install(&packed, VAD.sha256, &target).is_err());
        ensure!(!target.exists(), "a file with a wrong checksum was kept");
        install(&packed, &sha256, &target).map_err(anyhow::Error::msg)?;
        ensure!(fs::read(&target)? == b"weights");
        ensure!(fs::read_dir(&dir)?.count() == 1, "a partial file was left");
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn does_not_download_when_told_not_to() {
        let store = Store {
            dir: PathBuf::from("/nonexistent"),
            download: false,
            control: Arc::default(),
        };
        assert!(matches!(store.path(&VAD, |_| ()), Err(err) if err.contains("download is off")));
    }
}
