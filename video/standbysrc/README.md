# standbysrc

A live video source with five animated standby scenes. It produces
1280 × 720 I420 video at 12 fps and requires GStreamer 1.24 or newer.
Build and preview from the repository root.

```sh
cargo build -p gst-plugin-standbysrc
export GST_PLUGIN_PATH="$PWD/target/debug"
gst-launch-1.0 \
  standbysrc pattern=singularity status=reconnecting \
  ! videoconvert \
  ! autovideosink
```

| Pattern | Scene |
| --- | --- |
| `globe` | Rotating wireframe globe with an orbiting beacon |
| `sunset` | Sailboat on a lake at sunset |
| `aurora` | Northern lights over snowy mountains |
| `prism` | Iridescent knot |
| `singularity` | Black hole with a glowing accretion disk |

All three properties can change while playing.

| Property | Default | Behavior |
| --- | --- | --- |
| `pattern` | `globe` | Select a scene from the table above. Changing scenes restarts the loop. |
| `status` | `connecting` | Display `connecting`, `reconnecting` or `signal-lost`. The application chooses the message. |
| `animate` | `true` | Play a three-second loop. With `false`, send a still at startup, after a flush and on status or pattern changes, then wait without sending EOS. |

Turning animation off sends any pending status or pattern change, then
leaves the last picture downstream. Use this mode with a sink or mixer that
holds its last frame. Resuming uses current running time and skips the time
spent idle.

## Artwork

[build.rs](build.rs) runs [render.py](scripts/render.py) to generate the
compressed scenes in Cargo's `OUT_DIR`. Keep `.z` files out of Git. Playback
uses the embedded scenes and needs no Python, SVG plugin, video decoder or GPU.

Building requires Python 3.10+ with Pycairo, PyGObject and the GStreamer
Python bindings, plus `rsvgdec` from GStreamer Bad Plug-ins and a sans-serif
font. See the [workspace setup](../../README.md#building). Set
`STANDBYSRC_PYTHON` to select an interpreter with these bindings.

When adding a pattern, update `Pattern`, the renderer, the cache and tests.
Match the patch rectangle in [art.rs](src/standbysrc/art.rs) to the renderer.
Keep the title near neutral over a low-saturation background at rows 480–559.
Only the title's luminance changes, so its color comes from the background.

Run `mise run standbysrc:gallery` from the repository root to preview all
registered patterns in `video/standbysrc/assets/patterns.jpg`. Git ignores
this local preview. Generating it requires `gdkpixbufsink` and the GdkPixbuf
Python bindings.
