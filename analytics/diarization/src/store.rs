//! Persistent speaker profiles: the file `profile-store` names.
//!
//! Speakers are stored apart from models. Each has a stable id, a number,
//! an optional name, and a voice for each model it was heard with. A
//! session speaker becomes a stored one only on strong evidence, and only
//! long, close cues refine a stored voice.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::embedder::cosine;
use crate::speakers::{Registry, normalized, parse_number_key};

/// The file format this code reads and writes.
const VERSION: u32 = 1;
/// The shortest time between two writes of a changing store.
const WRITE_EVERY: Duration = Duration::from_secs(30);

/// When session speakers become stored ones, and stored voices change.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Policy {
    /// A session speaker this close to a stored voice is that speaker,
    pub bind: f32,
    /// if every rival is at least this much further.
    pub margin: f32,
    /// A stored voice this close to another is the same speaker stored
    /// twice (say, by stores kept apart), not its rival.
    pub same: f32,
    /// A session speaker binds only with this much refining audio, from
    /// at least this many cues,
    pub bind_ms: u64,
    pub bind_cues: u32,
    /// and is stored as a new speaker with this much, from this many.
    pub create_ms: u64,
    pub create_cues: u32,
    /// A cue of a stored speaker refines its voice if it is at least this
    /// long and this close to it.
    pub update_ms: u64,
    pub update: f32,
    /// A stored voice outweighs a new cue at most this many times.
    pub max_evidence: u32,
}

impl Policy {
    /// The policy for a model's bind and update thresholds.
    #[must_use]
    pub fn new(bind: f32, update: f32) -> Self {
        Self {
            bind,
            margin: 0.1,
            same: bind,
            bind_ms: 5000,
            bind_cues: 2,
            create_ms: 20_000,
            create_cues: 5,
            update_ms: 2000,
            update,
            max_evidence: 200,
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// Another pipeline has the store open.
    Busy(PathBuf),
    Invalid {
        path: PathBuf,
        detail: String,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Busy(path) => write!(f, "{} is in use by another element", path.display()),
            Self::Invalid { path, detail } => write!(f, "{}: {detail}", path.display()),
        }
    }
}

impl std::error::Error for Error {}

/// A stored speaker.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stored {
    pub id: String,
    pub n: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Seconds since the Unix epoch.
    pub created: u64,
    pub updated: u64,
    #[serde(default)]
    pub voices: Vec<Voice>,
}

/// What one model learned of a speaker.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Voice {
    /// The profile's name and the model file's SHA-256.
    pub model: String,
    pub sha256: String,
    /// The unit-length mean of the cues that refined the voice.
    pub centroid: Vec<f32>,
    pub cues: u32,
    pub seconds: f64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Contents {
    version: u32,
    /// The number the next new speaker gets; numbers are not reused.
    next: u32,
    speakers: Vec<Stored>,
}

/// What a cue changed in the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    None,
    /// The cue's speaker was recognized as a stored one, whose number and
    /// id it now has.
    Bound,
    /// The cue's speaker was stored as a new one.
    Created,
    /// The cue refined its stored speaker's voice.
    Updated,
}

/// An open store, locked against other elements.
#[derive(Debug)]
pub struct Store {
    path: PathBuf,
    /// Held for the advisory lock.
    _lock: File,
    contents: Contents,
    model: String,
    sha256: String,
    policy: Policy,
    /// Forgotten this session: these ids neither bind nor are stored again.
    forgotten: HashSet<String>,
    /// Forgotten, by id and number, but not written out yet.
    unwritten: Vec<(String, u32)>,
    dirty: bool,
    written: Option<Instant>,
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

/// Options that create a file only its owner can read.
fn private() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// `path` with its directory resolved, and the file too if it exists, so
/// that a link and its target share one lock and a write replaces the
/// target.
fn resolve(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Err(_) if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) => {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a link to a missing file",
            ))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let name = path.file_name().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "the path names no file")
            })?;
            let directory = path.parent().filter(|dir| !dir.as_os_str().is_empty());
            Ok(fs::canonicalize(directory.unwrap_or(Path::new(".")))?.join(name))
        }
        resolved => resolved,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// `centroid` weighted by `weight`, plus `other` weighted by `other_weight`,
/// at unit length.
fn blend(centroid: &[f32], weight: u32, other: &[f32], other_weight: u32) -> Vec<f32> {
    #[expect(clippy::cast_precision_loss, reason = "cue counts")]
    let (a, b) = (weight as f32, other_weight as f32);
    let sum: Vec<f32> = centroid
        .iter()
        .zip(other)
        .map(|(x, y)| x * a + y * b)
        .collect();
    normalized(&sum)
}

/// The stored voice closest to a session speaker.
struct Closest {
    index: usize,
    score: f32,
    /// How close the closest rival is (-1 if none).
    rival: f32,
    /// Voices within `Policy::same` of it: the same speaker stored again.
    copies: Vec<usize>,
}

impl Store {
    /// Opens the store at `path` for the model `model` (a profile name) with
    /// SHA-256 `sha256`. A missing file is an empty store, written when it
    /// first changes. Fails if another element holds it.
    pub fn open(path: &Path, model: &str, sha256: &str, policy: Policy) -> Result<Self, Error> {
        let io = |source| Error::Io {
            path: path.to_owned(),
            source,
        };
        let path = &resolve(path).map_err(io)?;
        // The store itself is replaced on every write, so the lock is a
        // file of its own.
        let lock = private()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(with_suffix(path, ".lock"))
            .map_err(io)?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(TryLockError::WouldBlock) => return Err(Error::Busy(path.to_owned())),
            Err(TryLockError::Error(err)) => return Err(io(err)),
        }
        Self::remove_abandoned(path);
        let contents = match fs::read(path) {
            // An empty file, created beforehand, is an empty store.
            Ok(bytes) if !bytes.is_empty() => Self::parse(path, &bytes)?,
            Ok(_) => Contents {
                version: VERSION,
                next: 1,
                speakers: Vec::new(),
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => Contents {
                version: VERSION,
                next: 1,
                speakers: Vec::new(),
            },
            Err(err) => return Err(io(err)),
        };
        Ok(Self {
            path: path.to_owned(),
            _lock: lock,
            contents,
            model: model.to_owned(),
            sha256: sha256.to_owned(),
            policy,
            forgotten: HashSet::new(),
            unwritten: Vec::new(),
            dirty: false,
            written: None,
        })
    }

    /// Removes temporary files of writes that never finished, which can
    /// hold voiceprints since forgotten. Only the lock holder writes, so
    /// under the lock every one is abandoned.
    fn remove_abandoned(path: &Path) {
        let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
            return;
        };
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        let prefix = format!("{}.", name.to_string_lossy());
        for entry in entries.flatten() {
            let file = entry.file_name();
            let middle = file
                .to_str()
                .and_then(|file| file.strip_prefix(&prefix))
                .and_then(|rest| rest.strip_suffix(".tmp"));
            if let Some((pid, attempt)) = middle.and_then(|middle| middle.split_once('-'))
                && [pid, attempt]
                    .iter()
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            {
                let _removed = fs::remove_file(entry.path());
            }
        }
    }

    fn parse(path: &Path, bytes: &[u8]) -> Result<Contents, Error> {
        let invalid = |detail: String| Error::Invalid {
            path: path.to_owned(),
            detail,
        };
        let mut contents: Contents =
            serde_json::from_slice(bytes).map_err(|err| invalid(err.to_string()))?;
        if contents.version != VERSION {
            return Err(invalid(format!(
                "version {} is not {VERSION}",
                contents.version
            )));
        }
        let mut ids = HashSet::new();
        let mut numbers = HashSet::new();
        for speaker in &contents.speakers {
            if speaker.id.is_empty() || !ids.insert(speaker.id.as_str()) {
                return Err(invalid(format!("speaker id {:?} is repeated", speaker.id)));
            }
            if speaker.n == 0 {
                return Err(invalid("speaker number 0 is not valid".to_owned()));
            }
            if !numbers.insert(speaker.n) {
                return Err(invalid(format!("speaker number {} is repeated", speaker.n)));
            }
        }
        let highest = numbers.into_iter().max().unwrap_or(0);
        contents.next = contents.next.max(highest.saturating_add(1));
        Ok(contents)
    }

    /// The highest number a stored speaker has or had.
    #[must_use]
    pub fn highest(&self) -> u32 {
        self.contents.next.saturating_sub(1)
    }

    #[must_use]
    pub fn speakers(&self) -> &[Stored] {
        &self.contents.speakers
    }

    fn index(&self, id: &str) -> Option<usize> {
        self.contents
            .speakers
            .iter()
            .position(|speaker| speaker.id == id)
    }

    /// Whether `id` is a stored speaker's.
    #[must_use]
    pub fn is_stored(&self, id: &str) -> bool {
        self.index(id).is_some()
    }

    /// The stored speaker a key names: its id, or `S{n}`.
    #[must_use]
    pub fn find(&self, key: &str) -> Option<&Stored> {
        let n = parse_number_key(key);
        self.contents
            .speakers
            .iter()
            .find(|speaker| speaker.id == key || Some(speaker.n) == n)
    }

    #[must_use]
    pub fn name(&self, id: &str) -> Option<&str> {
        let index = self.index(id)?;
        self.contents.speakers.get(index)?.name.as_deref()
    }

    /// Names or, with `None`, unnames a stored speaker.
    pub fn set_name(&mut self, id: &str, name: Option<&str>) -> bool {
        let Some(speaker) = self.contents.speakers.iter_mut().find(|s| s.id == id) else {
            return false;
        };
        let name = name.filter(|name| !name.is_empty()).map(str::to_owned);
        if speaker.name != name {
            speaker.name = name;
            speaker.updated = unix_now();
            self.dirty = true;
        }
        true
    }

    fn voice<'a>(&self, speaker: &'a Stored) -> Option<&'a Voice> {
        speaker
            .voices
            .iter()
            .find(|voice| voice.model == self.model && voice.sha256 == self.sha256)
    }

    fn voice_mut<'a>(model: &str, sha256: &str, speaker: &'a mut Stored) -> Option<&'a mut Voice> {
        speaker
            .voices
            .iter_mut()
            .find(|voice| voice.model == model && voice.sha256 == sha256)
    }

    /// The closest stored voice to `centroid`, with its copies.
    fn closest(&self, centroid: &[f32]) -> Option<Closest> {
        let mut scores: Vec<(usize, f32, &[f32])> = self
            .contents
            .speakers
            .iter()
            .enumerate()
            .filter_map(|(index, speaker)| {
                let voice = &self.voice(speaker)?.centroid;
                Some((index, cosine(centroid, voice)?, voice.as_slice()))
            })
            .collect();
        scores.sort_by(|a, b| b.1.total_cmp(&a.1));
        let (&(index, score, voice), rest) = scores.split_first()?;
        let (copies, rivals): (Vec<_>, Vec<_>) = rest
            .iter()
            .partition(|(_, _, other)| cosine(voice, other).is_some_and(|c| c >= self.policy.same));
        Some(Closest {
            index,
            score,
            rival: rivals.first().map_or(-1.0, |&&(_, score, _)| score),
            copies: copies.iter().map(|&&(index, _, _)| index).collect(),
        })
    }

    /// Takes a cue of `duration_ms` that the session gave speaker `n`.
    /// A stored speaker's long, close cue refines its voice. A session
    /// speaker with enough audio is bound to the stored speaker it is
    /// clearly closest to, or stored as a new one if no stored voice is
    /// near it.
    pub fn observe(
        &mut self,
        registry: &mut Registry,
        n: u32,
        embedding: &[f32],
        duration_ms: u64,
    ) -> Change {
        let Some(speaker) = registry.speaker(n) else {
            return Change::None;
        };
        let policy = self.policy;
        if let Some(index) = self.index(&speaker.id) {
            let (model, sha256) = (self.model.clone(), self.sha256.clone());
            let Some(stored) = self.contents.speakers.get_mut(index) else {
                return Change::None;
            };
            let Some(voice) = Self::voice_mut(&model, &sha256, stored) else {
                return Change::None;
            };
            if duration_ms < policy.update_ms
                || cosine(embedding, &voice.centroid).is_none_or(|score| score < policy.update)
            {
                return Change::None;
            }
            voice.centroid = blend(
                &voice.centroid,
                voice.cues.min(policy.max_evidence),
                embedding,
                1,
            );
            voice.cues = voice.cues.saturating_add(1);
            #[expect(clippy::cast_precision_loss, reason = "milliseconds of a cue")]
            let seconds = duration_ms as f64 / 1000.0;
            voice.seconds += seconds;
            stored.updated = unix_now();
            self.dirty = true;
            return Change::Updated;
        }
        if self.forgotten.contains(&speaker.id)
            || speaker.cues < policy.bind_cues
            || speaker.ms < policy.bind_ms
        {
            return Change::None;
        }
        if let Some(closest) = self.closest(speaker.centroid())
            && closest.score >= policy.bind
        {
            // The stored speaker, or a copy of its voice, may already be in
            // the session, which then split one voice in two: a merge is for
            // the user to make.
            let in_session = |index: &usize| {
                self.contents
                    .speakers
                    .get(*index)
                    .is_none_or(|stored| registry.find(&stored.id).is_some())
            };
            if closest.score - closest.rival < policy.margin
                || in_session(&closest.index)
                || closest.copies.iter().any(in_session)
            {
                return Change::None;
            }
            let Some(stored) = self.contents.speakers.get(closest.index) else {
                return Change::None;
            };
            let (to, id) = (stored.n, stored.id.clone());
            return if registry.bind(n, to, &id) {
                Change::Bound
            } else {
                Change::None
            };
        }
        if speaker.cues < policy.create_cues || speaker.ms < policy.create_ms {
            return Change::None;
        }
        let now = unix_now();
        #[expect(clippy::cast_precision_loss, reason = "milliseconds of audio")]
        let seconds = speaker.ms as f64 / 1000.0;
        self.contents.speakers.push(Stored {
            id: speaker.id.clone(),
            n: speaker.n,
            name: None,
            created: now,
            updated: now,
            voices: vec![Voice {
                model: self.model.clone(),
                sha256: self.sha256.clone(),
                centroid: speaker.centroid().to_vec(),
                cues: speaker.cues,
                seconds,
            }],
        });
        self.contents.next = self.contents.next.max(speaker.n.saturating_add(1));
        self.dirty = true;
        Change::Created
    }

    /// Makes session speaker `n` the stored speaker `id`, which is not in
    /// the session, on the user's word: the stored speaker gets a voice for
    /// this model if it has none. If `n` is a stored speaker too, the two
    /// are merged into `id`.
    pub fn adopt(&mut self, registry: &mut Registry, n: u32, id: &str) -> bool {
        let Some(speaker) = registry.speaker(n) else {
            return false;
        };
        let (own, centroid, cues, ms) = (
            speaker.id.clone(),
            speaker.centroid().to_vec(),
            speaker.cues,
            speaker.ms,
        );
        if own == id || registry.find(id).is_some() || !self.is_stored(id) {
            return false;
        }
        if self.is_stored(&own) && !self.merge(id, &own) {
            return false;
        }
        let (model, sha256) = (self.model.clone(), self.sha256.clone());
        let Some(stored) = self.contents.speakers.iter_mut().find(|s| s.id == id) else {
            return false;
        };
        if Self::voice_mut(&model, &sha256, stored).is_none() {
            #[expect(clippy::cast_precision_loss, reason = "milliseconds of audio")]
            let seconds = ms as f64 / 1000.0;
            stored.voices.push(Voice {
                model,
                sha256,
                centroid,
                cues,
                seconds,
            });
        }
        stored.updated = unix_now();
        let to = stored.n;
        self.dirty = true;
        registry.bind(n, to, id)
    }

    /// Merges stored speaker `drop` into `keep`: each model's voices are
    /// combined by their evidence, and `keep`'s name wins if it has one.
    pub fn merge(&mut self, keep: &str, drop: &str) -> bool {
        if keep == drop || !self.is_stored(keep) {
            return false;
        }
        let Some(index) = self.index(drop) else {
            return false;
        };
        let dropped = self.contents.speakers.remove(index);
        let max = self.policy.max_evidence;
        let Some(kept) = self.contents.speakers.iter_mut().find(|s| s.id == keep) else {
            return false;
        };
        for voice in dropped.voices {
            if let Some(mine) = Self::voice_mut(&voice.model, &voice.sha256, kept) {
                mine.centroid = blend(
                    &mine.centroid,
                    mine.cues.min(max),
                    &voice.centroid,
                    voice.cues.min(max),
                );
                mine.cues = mine.cues.saturating_add(voice.cues);
                mine.seconds += voice.seconds;
            } else {
                kept.voices.push(voice);
            }
        }
        if kept.name.is_none() {
            kept.name = dropped.name;
        }
        kept.updated = unix_now();
        self.dirty = true;
        true
    }

    /// Deletes a stored speaker. In this session its id is neither bound
    /// nor stored again.
    pub fn forget(&mut self, id: &str) -> bool {
        let Some(index) = self.index(id) else {
            return false;
        };
        let forgotten = self.contents.speakers.remove(index);
        self.forgotten.insert(forgotten.id.clone());
        self.unwritten.push((forgotten.id, forgotten.n));
        self.dirty = true;
        true
    }

    /// Whether `key`, an id or `S{n}`, names a speaker forgotten this
    /// session that is not written out yet.
    #[must_use]
    pub fn was_forgotten(&self, key: &str) -> bool {
        let n = parse_number_key(key);
        self.unwritten
            .iter()
            .any(|(id, number)| id == key || Some(*number) == n)
    }

    /// Writes the store if it changed and the last write was at least 30 s
    /// ago, or with `now` set to `None`, whenever it changed.
    pub fn save(&mut self, now: Option<Instant>) -> Result<bool, Error> {
        let due = match (now, self.written) {
            (Some(now), Some(written)) => now.duration_since(written) >= WRITE_EVERY,
            _ => true,
        };
        if !self.dirty || !due {
            return Ok(false);
        }
        // A failed write too waits its turn before the next.
        self.written = now.or(self.written);
        self.write()?;
        self.dirty = false;
        self.unwritten.clear();
        self.written = Some(now.unwrap_or_else(Instant::now));
        Ok(true)
    }

    /// Replaces the file atomically: a temporary file, synced, renamed over
    /// it.
    fn write(&self) -> Result<(), Error> {
        let io = |source| Error::Io {
            path: self.path.clone(),
            source,
        };
        let mut json = serde_json::to_vec(&self.contents).map_err(|err| Error::Invalid {
            path: self.path.clone(),
            detail: err.to_string(),
        })?;
        json.push(b'\n');
        // A name no other file has: an existing file is never touched.
        let (temporary, mut file) = (0..100)
            .find_map(|attempt| {
                let name = format!(".{}-{attempt}.tmp", std::process::id());
                let temporary = with_suffix(&self.path, &name);
                match private().write(true).create_new(true).open(&temporary) {
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => None,
                    opened => Some(opened.map(|file| (temporary, file))),
                }
            })
            .unwrap_or_else(|| Err(io::ErrorKind::AlreadyExists.into()))
            .map_err(io)?;
        let written = file
            .write_all(&json)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                drop(file);
                fs::rename(&temporary, &self.path)
            });
        if let Err(err) = written {
            let _removed = fs::remove_file(&temporary);
            return Err(io(err));
        }
        #[cfg(unix)]
        if let Some(directory) = self.path.parent() {
            // The rename lasts once the directory is synced, which some
            // file systems do not support.
            match File::open(directory).and_then(|dir| dir.sync_all()) {
                Err(err)
                    if !matches!(
                        err.kind(),
                        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
                    ) =>
                {
                    return Err(io(err));
                }
                _ => (),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
