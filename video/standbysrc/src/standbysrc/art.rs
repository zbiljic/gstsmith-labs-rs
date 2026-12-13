use std::sync::{Arc, Mutex, PoisonError, Weak};

use super::{Pattern, Status};

const WIDTH: usize = 1280;
const LUMA: usize = WIDTH * 720;
const FRAME: usize = LUMA * 3 / 2;
const TITLE: usize = WIDTH * 80;
pub const VIEWS: usize = 36;

pub struct Artwork {
    data: Vec<u8>,
    rect: [usize; 4],
}

impl Artwork {
    pub fn load(pattern: Pattern) -> Option<Arc<Self>> {
        // Share active patterns without retaining every pattern a pipeline has tried.
        static CACHE: [Mutex<Weak<Artwork>>; 5] = [const { Mutex::new(Weak::new()) }; 5];
        let mut slot = CACHE
            .get(pattern as usize)?
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(art) = slot.upgrade() {
            return Some(art);
        }
        let (source, rect): (&[u8], _) = match pattern {
            Pattern::Globe => (
                include_bytes!(concat!(env!("OUT_DIR"), "/standby.z")),
                [528, 188, 224, 224],
            ),
            Pattern::Sunset => (
                include_bytes!(concat!(env!("OUT_DIR"), "/sunset.z")),
                [408, 284, 496, 180],
            ),
            Pattern::Aurora => (
                include_bytes!(concat!(env!("OUT_DIR"), "/aurora.z")),
                [256, 48, 768, 248],
            ),
            Pattern::Prism => (
                include_bytes!(concat!(env!("OUT_DIR"), "/prism.z")),
                [464, 112, 352, 320],
            ),
            Pattern::Singularity => (
                include_bytes!(concat!(env!("OUT_DIR"), "/singularity.z")),
                [384, 124, 512, 268],
            ),
        };
        let [_, _, width, height] = rect;
        // Only the globe is monochrome. The other patches include I420 chroma.
        let patch = if pattern == Pattern::Globe {
            width * height
        } else {
            width * height * 3 / 2
        };
        let size = FRAME + 3 * TITLE + VIEWS * patch;
        // Growing this buffer in stages leaves large allocations behind on repeated switches.
        let mut data = vec![0; size];
        let written = miniz_oxide::inflate::decompress_slice_iter_to_slice(
            &mut data,
            std::iter::once(source),
            true,
            false,
        )
        .ok()?;
        if written != size {
            return None;
        }
        if pattern != Pattern::Globe {
            // Restore the color patches once so playback can read any view directly.
            let (_, views) = data.split_at_mut(FRAME + 3 * TITLE);
            let mut chunks = views.chunks_exact_mut(patch);
            let mut previous = chunks.next()?;
            for current in chunks {
                for (pixel, base) in current.iter_mut().zip(previous.iter()) {
                    *pixel = pixel.wrapping_add(*base);
                }
                previous = current;
            }
        }
        let art = Arc::new(Self { data, rect });
        *slot = Arc::downgrade(&art);
        Some(art)
    }

    pub fn render(&self, status: Status, view: usize) -> Option<Vec<u8>> {
        let (background, patches) = self.data.split_at_checked(FRAME)?;
        let (titles, views) = patches.split_at_checked(3 * TITLE)?;
        let mut pixels = background.to_vec();
        let title = titles.as_chunks::<TITLE>().0.get(status as usize)?;
        pixels
            .get_mut(480 * WIDTH..560 * WIDTH)?
            .copy_from_slice(title);

        let size = views.len() / VIEWS;
        let mut patch = views.get(view * size..(view + 1) * size)?;
        for (offset, scale) in [(0, 1), (LUMA, 2), (LUMA + LUMA / 4, 2)] {
            if patch.is_empty() {
                break;
            }
            let [x, y, w, h] = self.rect.map(|v| v / scale);
            let stride = WIDTH / scale;
            let (plane, rest) = patch.split_at_checked(w * h)?;
            let rows = pixels
                .get_mut(offset + y * stride..)?
                .chunks_exact_mut(stride);
            for (row, src) in rows.zip(plane.chunks_exact(w)) {
                row.get_mut(x..x + w)?.copy_from_slice(src);
            }
            patch = rest;
        }
        Some(pixels)
    }
}

#[test]
fn scenes_share_only_live_caches_and_have_distinct_frames() {
    use std::collections::HashSet;
    use std::hash::{DefaultHasher, Hasher};

    for pattern in [
        Pattern::Globe,
        Pattern::Sunset,
        Pattern::Aurora,
        Pattern::Prism,
        Pattern::Singularity,
    ] {
        let art = Artwork::load(pattern).expect("artwork");
        let shared = Artwork::load(pattern).expect("second source");
        assert!(Arc::ptr_eq(&art, &shared));
        let mut frames = HashSet::new();
        for view in 0..VIEWS {
            let frame = art.render(Status::Connecting, view).expect("frame");
            assert_eq!(frame.len(), FRAME);
            let mut hash = DefaultHasher::new();
            hash.write(&frame);
            assert!(frames.insert(hash.finish()), "{pattern:?} frame {view}");
        }
        let weak = Arc::downgrade(&art);
        drop((art, shared));
        assert!(weak.upgrade().is_none());
    }
}
