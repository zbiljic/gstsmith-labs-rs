use std::sync::atomic::{AtomicU32, Ordering};

use super::*;
use crate::speakers::{Outcome, Rules};

const RULES: Rules = Rules {
    matching: 0.5,
    short_matching: 0.5,
    min_new_ms: 1000,
    min_update_ms: 1000,
    max_speakers: 0,
};

/// A directory of its own, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "diarization-store-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        let _stale = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch directory");
        Self(dir)
    }

    fn store(&self) -> PathBuf {
        self.0.join("speakers.json")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _removed = fs::remove_dir_all(&self.0);
    }
}

/// A unit vector along `axis`, leaning towards the next axis by `lean`.
fn voice(axis: usize, lean: f32) -> Vec<f32> {
    let mut v = vec![0.0; 8];
    if let Some(value) = v.get_mut(axis) {
        *value = 1.0;
    }
    if let Some(value) = v.get_mut((axis + 1) % 8) {
        *value = lean;
    }
    normalized(&v)
}

fn open(path: &Path) -> Store {
    Store::open(path, "test", "abc", Policy::new(0.7, 0.65)).expect("open")
}

/// Assigns `count` cues of `ms` and `embedding` in the session, showing each
/// to the store, and returns the last cue's speaker and change.
fn speak(
    store: &mut Store,
    registry: &mut Registry,
    embedding: &[f32],
    ms: u64,
    count: u32,
) -> (u32, Change) {
    let mut last = (0, Change::None);
    for _ in 0..count {
        let Outcome::Speaker { n, .. } = registry.assign(embedding, ms) else {
            panic!("a speaker");
        };
        let change = store.observe(registry, n, embedding, ms);
        last = (registry.current(n), change);
    }
    last
}

#[test]
fn speakers_are_stored_and_recognized_after_a_restart() {
    let scratch = Scratch::new();
    let path = scratch.store();
    let mut store = open(&path);
    let mut session = Registry::new(RULES);
    assert_eq!(
        speak(&mut store, &mut session, &voice(0, 0.0), 4000, 4),
        (1, Change::None),
        "16 s is too little to store"
    );
    assert_eq!(
        speak(&mut store, &mut session, &voice(0, 0.0), 4000, 1),
        (1, Change::Created)
    );
    let id = session.speaker(1).map(|s| s.id.clone()).expect("S1");
    assert!(store.is_stored(&id));
    assert!(store.set_name(&id, Some("Lousma")));
    // Files next to the store with temporary names are left alone.
    fs::write(with_suffix(&path, ".tmp"), "mine").expect("written");
    let taken = with_suffix(&path, &format!(".{}-0.tmp", std::process::id()));
    fs::write(&taken, "mine").expect("written");
    assert_eq!(store.save(Some(Instant::now())).ok(), Some(true));
    let files = fs::read_dir(&scratch.0).expect("listed").count();
    assert_eq!(files, 4, "the store, its lock and the other files");
    assert_eq!(fs::read_to_string(&taken).ok().as_deref(), Some("mine"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&path).expect("stored").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert!(matches!(
        Store::open(&path, "test", "abc", Policy::new(0.7, 0.65)),
        Err(Error::Busy(_))
    ));
    drop(store);

    // A write that never finished leaves its file, which opening removes.
    let mut store = open(&path);
    assert!(!taken.exists(), "an abandoned write");
    assert!(with_suffix(&path, ".tmp").exists(), "not one of ours");
    assert_eq!(store.highest(), 1);
    let mut session = Registry::new(RULES);
    session.reserve(store.highest());
    // Another voice first, so the stored speaker's session number differs.
    speak(&mut store, &mut session, &voice(4, 0.0), 2000, 1);
    let close = voice(0, 0.3);
    assert_eq!(
        speak(&mut store, &mut session, &close, 2000, 2),
        (3, Change::None),
        "4 s is too little to bind"
    );
    assert_eq!(
        speak(&mut store, &mut session, &close, 3000, 1),
        (1, Change::Bound)
    );
    assert_eq!(session.speaker(3).map(|s| s.n), Some(1), "S3 is now S1");
    assert_eq!(session.find(&id).map(|s| s.n), Some(1));
    assert_eq!(store.name(&id), Some("Lousma"));
    let numbers: Vec<_> = session.speakers().iter().map(|s| s.n).collect();
    assert_eq!(numbers, [2, 1]);
}

#[test]
fn stored_voices_learn_only_from_long_close_cues() {
    let scratch = Scratch::new();
    let mut store = open(&scratch.store());
    let mut session = Registry::new(RULES);
    speak(&mut store, &mut session, &voice(0, 0.0), 5000, 5);
    let stored = |store: &Store| store.speakers().first().map(|s| s.voices.clone());
    let before = stored(&store).expect("stored");
    let (_, change) = speak(&mut store, &mut session, &voice(0, 0.2), 1500, 1);
    assert_eq!(change, Change::None, "too short");
    // 0.6 close to the stored voice: the session takes it, the store not.
    let far = normalized(&[0.6, 0.8, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    assert_eq!(
        speak(&mut store, &mut session, &far, 3000, 1).1,
        Change::None
    );
    assert_eq!(stored(&store), Some(before.clone()));
    assert_eq!(
        speak(&mut store, &mut session, &voice(0, 0.2), 3000, 1).1,
        Change::Updated
    );
    let after = stored(&store).expect("stored");
    let (old, new) = (
        before.first().expect("voice"),
        after.first().expect("voice"),
    );
    assert_eq!((new.cues, new.seconds), (6, 28.0));
    assert!(new.centroid.get(1).is_some_and(|&v| v > 0.0));
    assert!(cosine(&old.centroid, &new.centroid).is_some_and(|c| c > 0.99));
}

#[test]
fn unclear_or_taken_matches_neither_bind_nor_store() {
    let scratch = Scratch::new();
    let path = scratch.store();
    let mut store = open(&path);
    let mut session = Registry::new(Rules {
        matching: 0.95,
        ..RULES
    });
    // Two stored voices 0.6 close, below the bind threshold.
    speak(&mut store, &mut session, &voice(0, 0.0), 5000, 5);
    let near = normalized(&[0.6, 0.8, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    speak(&mut store, &mut session, &near, 5000, 5);
    assert_eq!(store.speakers().len(), 2);
    assert_eq!(store.save(None).ok(), Some(true));
    drop(store);

    let mut store = open(&path);
    let mut session = Registry::new(RULES);
    session.reserve(store.highest());
    // Between the two: 0.89 close to each.
    let between = normalized(&[1.6, 0.8, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    assert_eq!(
        speak(&mut store, &mut session, &between, 5000, 5),
        (3, Change::None),
        "no margin: neither bound nor stored"
    );
    assert_eq!(store.speakers().len(), 2);

    // A speaker split in two binds once; the other half stays a session
    // speaker and is not stored.
    let mut store = {
        drop(store);
        open(&path)
    };
    let mut session = Registry::new(Rules {
        matching: 0.9999,
        ..RULES
    });
    session.reserve(store.highest());
    assert_eq!(
        speak(&mut store, &mut session, &voice(0, 0.0), 5000, 2).1,
        Change::Bound
    );
    let split = voice(0, 0.05);
    assert_eq!(
        speak(&mut store, &mut session, &split, 5000, 5),
        (4, Change::None)
    );
    assert_eq!(store.speakers().len(), 2);
}

#[test]
fn copies_of_a_voice_are_no_rivals() {
    let scratch = Scratch::new();
    let path = scratch.store();
    let (a, copy, rival) = (voice(0, 0.0), voice(0, 0.1), voice(2, 0.0));
    let write = |voices: &[&[f32]]| {
        let speakers: Vec<_> = voices
            .iter()
            .zip(1..)
            .map(|(v, n)| {
                format!(
                    r#"{{"id":"s{n}","n":{n},"created":0,"updated":0,"voices":[{{"model":"test","sha256":"abc","centroid":{v:?},"cues":5,"seconds":20.0}}]}}"#
                )
            })
            .collect();
        let file = format!(
            r#"{{"version":1,"next":{},"speakers":[{}]}}"#,
            voices.len() + 1,
            speakers.join(",")
        );
        fs::write(&path, file).expect("written");
        let store = open(&path);
        let mut session = Registry::new(Rules {
            matching: 0.9999,
            ..RULES
        });
        session.reserve(store.highest());
        (store, session)
    };

    let (mut store, mut session) = write(&[&a, &copy]);
    assert_eq!(
        speak(&mut store, &mut session, &voice(0, 0.12), 5000, 2),
        (2, Change::Bound),
        "the closer copy"
    );
    // A copy in the session takes the other copy too.
    assert_eq!(
        speak(&mut store, &mut session, &a, 5000, 2),
        (4, Change::None)
    );
    drop(store);

    // A rival behind a copy still counts: 0.74 close to a, 0.67 to the
    // rival.
    let (mut store, mut session) = write(&[&a, &copy, &rival]);
    let between = normalized(&[1.0, 0.0, 0.9, 0.0, 0.0, 0.0, 0.0, 0.0]);
    assert_eq!(
        speak(&mut store, &mut session, &between, 5000, 2),
        (4, Change::None)
    );
    drop(store);

    // A lowered bind threshold does not make voices 0.6 apart copies.
    let near = normalized(&[0.6, 0.8, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    write(&[&a, &near]);
    let policy = Policy {
        same: 0.7,
        ..Policy::new(0.5, 0.65)
    };
    let mut store = Store::open(&path, "test", "abc", policy).expect("open");
    let mut session = Registry::new(RULES);
    session.reserve(store.highest());
    let between = normalized(&[1.6, 0.8, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    assert_eq!(
        speak(&mut store, &mut session, &between, 5000, 2),
        (3, Change::None)
    );
}

#[test]
fn forgotten_speakers_are_not_stored_again() {
    let scratch = Scratch::new();
    let path = scratch.store();
    let mut store = open(&path);
    let mut session = Registry::new(RULES);
    speak(&mut store, &mut session, &voice(0, 0.0), 5000, 5);
    let id = session.speaker(1).map(|s| s.id.clone()).expect("S1");
    assert_eq!(store.find("S1").map(|s| s.id.as_str()), Some(id.as_str()));
    assert!(store.forget(&id));
    assert!(!store.forget(&id));
    assert!(store.was_forgotten(&id) && store.was_forgotten("S1"));
    speak(&mut store, &mut session, &voice(0, 0.0), 5000, 5);
    assert_eq!(store.save(None).ok(), Some(true));
    assert!(!store.was_forgotten(&id), "written out");
    // A later change does not make it pending again.
    store.dirty = true;
    assert!(!store.was_forgotten(&id));
    assert_eq!(store.speakers(), []);
    drop(store);
    let store = open(&path);
    assert_eq!(store.speakers(), []);
    assert_eq!(store.highest(), 1, "numbers are not reused");
}

#[test]
fn merges_combine_voices_and_adopting_binds_on_request() {
    let scratch = Scratch::new();
    let path = scratch.store();
    let mut store = open(&path);
    let mut session = Registry::new(RULES);
    speak(&mut store, &mut session, &voice(0, 0.0), 5000, 5);
    speak(&mut store, &mut session, &voice(2, 0.0), 5000, 5);
    let ids: Vec<_> = store.speakers().iter().map(|s| s.id.clone()).collect();
    let [one, two] = ids.as_slice() else {
        panic!("two stored");
    };
    assert!(store.set_name(two, Some("Haise")));
    assert!(store.merge(one, two));
    assert!(!store.merge(one, one));
    let merged = store.speakers().first().expect("one left");
    assert_eq!(store.speakers().len(), 1);
    assert_eq!(merged.name.as_deref(), Some("Haise"), "keep had no name");
    let voice_of = merged.voices.first().expect("voice");
    assert_eq!(voice_of.cues, 10);
    let expected = normalized(&[1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    assert!(cosine(&voice_of.centroid, &expected).is_some_and(|c| c > 0.999));
    assert_eq!(store.save(None).ok(), Some(true));
    drop(store);

    // A model the stored speaker was not heard with: nothing binds, until
    // the user says who it is.
    let mut store = Store::open(&path, "other", "def", Policy::new(0.7, 0.65)).expect("open");
    let mut session = Registry::new(RULES);
    session.reserve(store.highest());
    let (n, change) = speak(&mut store, &mut session, &voice(5, 0.0), 2000, 3);
    assert_eq!((n, change), (3, Change::None));
    assert!(store.adopt(&mut session, 3, one));
    assert!(!store.adopt(&mut session, 1, one), "already in the session");
    assert_eq!(session.speaker(3).map(|s| s.n), Some(1));
    let stored = store.speakers().first().expect("stored");
    assert_eq!(stored.voices.len(), 2);
    assert_eq!(
        speak(&mut store, &mut session, &voice(5, 0.0), 3000, 1),
        (1, Change::Updated)
    );
}

#[test]
fn unreadable_stores_are_refused() {
    let scratch = Scratch::new();
    let path = scratch.store();
    let refused = |text: &str| {
        fs::write(&path, text).expect("written");
        match Store::open(&path, "test", "abc", Policy::new(0.7, 0.65)) {
            Err(Error::Invalid { detail, .. }) => detail,
            other => panic!("{text}: {other:?}"),
        }
    };
    assert!(refused("{").contains("EOF"));
    assert!(refused(r#"{"version":2,"next":1,"speakers":[]}"#).contains("version 2"));
    let speaker = |id: &str, n: u32| {
        format!(r#"{{"id":"{id}","n":{n},"created":0,"updated":0,"voices":[]}}"#)
    };
    let two = |a: String, b: String| format!(r#"{{"version":1,"next":1,"speakers":[{a},{b}]}}"#);
    assert!(refused(&two(speaker("a", 1), speaker("a", 2))).contains("id"));
    assert!(refused(&two(speaker("a", 1), speaker("b", 1))).contains("number"));
    assert!(refused(&two(speaker("a", 0), speaker("b", 1))).contains("not valid"));
    fs::write(&path, "").expect("emptied");
    assert_eq!(
        open(&path).speakers(),
        [],
        "an empty file is an empty store"
    );
    fs::write(&path, two(speaker("a", 3), speaker("b", 1))).expect("written");
    let store = open(&path);
    assert_eq!(store.highest(), 3, "next follows the numbers in use");
}

#[cfg(unix)]
#[test]
fn a_link_shares_the_lock_and_the_file_of_its_target() {
    let scratch = Scratch::new();
    let path = scratch.store();
    let link = scratch.0.join("link.json");
    let mut store = open(&path);
    let mut session = Registry::new(RULES);
    speak(&mut store, &mut session, &voice(0, 0.0), 5000, 5);
    assert_eq!(store.save(None).ok(), Some(true));
    std::os::unix::fs::symlink(&path, &link).expect("linked");
    assert!(matches!(
        Store::open(&link, "test", "abc", Policy::new(0.7, 0.65)),
        Err(Error::Busy(_))
    ));
    drop(store);
    let mut store = open(&link);
    let id = store
        .speakers()
        .first()
        .map(|s| s.id.clone())
        .expect("stored");
    assert!(store.forget(&id));
    assert_eq!(store.save(None).ok(), Some(true));
    let link_type = fs::symlink_metadata(&link).expect("link").file_type();
    assert!(link_type.is_symlink(), "the link is kept");
    let text = fs::read_to_string(&path).expect("target");
    assert!(text.contains(r#""speakers":[]"#), "{text}");
    let dangling = scratch.0.join("dangling.json");
    std::os::unix::fs::symlink(scratch.0.join("missing.json"), &dangling).expect("linked");
    assert!(matches!(
        Store::open(&dangling, "test", "abc", Policy::new(0.7, 0.65)),
        Err(Error::Io { .. })
    ));
}
