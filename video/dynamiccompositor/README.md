# GStreamer dynamic compositor plugin

The `dynamiccompositor` plugin provides `dynamiccompositor`, one live video
canvas whose inputs come and go while it plays. It starts with no inputs and
keeps producing frames of a fixed size and rate. Feeds attach on request pads
and leave by releasing them. A feed that goes quiet or ends changes what is
drawn but not the layout. A feed that comes back on a new pad with the same
input ID takes its old place.

Inputs are live sources of decoded raw video in system memory. The element
needs the `compositor`, `videotestsrc`, `videoconvert`, `tee`, `queue` and
`capsfilter` elements of the core and base plugins at run time. Decoding,
retrying sources, audio, encoding and transport are left to the
application.

## Model

| Term | Meaning |
|---|---|
| Input | A feed, named by a stable, case-sensitive `input-id` |
| Pad | A request pad carrying an input for a while; a reconnect gets a new one |
| Slot | A named place on the canvas that may name an input |
| Layout | What the operator wants: a preset, slots, or manual placement |
| Composition | What is drawn: pixel rectangles, which input each slot shows, and why not |

A layout says where things go. A composition says what is drawn. When a feed
stalls, ends or leaves, the composition changes and the layout does not. A
slot may name an input that is not attached yet. An attached input that no
slot names still receives frames.

## Inside

```text
videotestsrc (background) ! capsfilter ! tee ─┬─ compositor sink, zorder 0
                                              └─ placeholder layers
sink_%u ! queue (2 buffers, leaky) ! videoconvert ─ compositor sink
fallback ! queue (2 buffers, leaky) ! videoconvert ─ compositor sink, top
compositor ! capsfilter (output-caps) ! src
```

A live background on the bottom layer keeps the canvas producing frames
with no inputs. Each `sink_%u` request pad leads to a two-buffer queue that
drops the oldest frame, so a slow input never holds the canvas back. The
`videoconvert` passes frames through unless the mixer cannot take the
input's format. On an opaque output an input's transparency is lost; give
`output-caps` a format with alpha when it matters.

## Properties

| Property | Type | Default | Description |
|---|---|---|---|
| `output-caps` | caps | `video/x-raw, width=1280, height=720, framerate=30/1, pixel-aspect-ratio=1/1` | Raw video caps with a fixed size and rate; set before playback |
| `layout` | enum | `grid` | A preset (`grid`, `row`, `column`, `spotlight`, `pip`), `manual`, or `slots` after `apply-layout` applied slots |
| `offline-policy` | enum | `placeholder` | What a slot shows when its input cannot be drawn: `placeholder` or `hide` |
| `stall-timeout` | uint64 | `2000000000` | Nanoseconds without a frame before an input is `stalled`, at least 10 ms |
| `background` | uint | `0xff000000` | Colour of the canvas and of placeholders, ARGB |

All but `output-caps` can change while playing. Square pixels are added to
`output-caps` when left out. Format and colorimetry may be given; otherwise
the first ones negotiated stay for the session, so inputs coming and going
do not change them. Fields the mixer adds later, such as `chroma-site`, may
still change once.

### Pad properties

| Property | Type | Default | Description |
|---|---|---|---|
| `input-id` | string | the pad's name | The input this pad carries, 1 to 256 bytes. Set it before linking: linking fixes it. |
| `label` | string | none | Display text |
| `enabled` | boolean | true | A disabled input is not drawn but still receives frames |
| `priority` | int | 0 | Presets place higher priority first, then by input ID |
| `weight` | double | 1 | The input's share in `row` and `column`, 0.001 to 1000 |
| `availability` | enum, read only | `waiting` | `waiting`, `live`, `stalled` or `ended` |
| `xpos`, `ypos`, `width`, `height` | int | 0 | Placement in `manual` mode, in pixels. A width or height of 0 keeps the input's own size. |
| `alpha` | double | 1 | Opacity in `manual` mode, 0 to 1 |
| `zorder` | uint | 0 | Stacking in `manual` mode, higher on top |

## Inputs

An application requests a pad, sets `input-id`, then links its source and
brings that source to the pipeline's state. Without `input-id`, the pad's
name is the ID. That is enough for `gst-launch-1.0`, but only an explicit ID
survives a reconnect. A second pad linked with an ID that another linked pad
holds is refused with `GST_PAD_LINK_REFUSED`, and an `input-rejected`
message names it. A source pad with its own link function bypasses that
check; such a pad is linked but stays unbound and is never drawn.

To remove an input, quiet its branch first: stop the source elements, or
block them with an idle probe, which fires at once on a silent branch. Then
unlink, release the request pad with `gst_element_release_request_pad()` and
remove the source elements. When the input was drawn, release first waits
for a frame drawn without it, so no frame shows its slot empty before the
placeholder or the reflow arrives. The wait lasts three output frames,
clamped to between half a second and two seconds. If no frame is drawn in
that time, for example because downstream is blocked, release goes ahead
and the layers under the input may show for a frame.

### Health

Every input has a transport state of its own, apart from `enabled` and
from whether a slot shows it:

```text
waiting ──first frame──▶ live ──no frame for stall-timeout──▶ stalled
                          ▲                                     │
                          └─────────────next frame──────────────┘
any ──EOS──▶ ended (a new pad with the same input-id brings it back)
```

Frames are watched where they enter, on the pipeline clock's running time.
GAP buffers do not count as frames. A still picture that keeps sending
frames stays `live`. Checks run in PLAYING every tenth of a second, or every
eighth of the timeout when that is shorter, so a stall is reported up to
one check after the timeout. No GLib main loop is needed. A pause or a flush
restarts a live input's timer. A stalled input stays stalled until a frame
comes. An ended input stays ended through a flush. Going back to READY
starts a new session: every input waits for its first frame again. Each
change posts one `input-availability` message.

One input's EOS ends that attachment only. The canvas keeps playing after
the last input ends. The application stops the program by setting it to
NULL. A fatal error in an input's source elements is still an error of the
pipeline. To recover from one, run the source in a separate pipeline.

### Offline policies

| Policy | A slot whose input is waiting, stalled, ended, disabled or detached |
|---|---|
| `placeholder` | Keeps its place and shows the background colour, covering inputs drawn under it |
| `hide` | Draws nothing, so the layers under it show |

### Fallback

A `fallback` request pad takes a picture to show while no input is drawn:
none is attached, or every one is waiting, stalled, ended, disabled or
outside the layout. It covers the whole canvas, fitted, over the
background and the placeholders, and gives way once an input is judged
ready again (see [Applying a composition](#applying-a-composition)). It is
not an input: `list-inputs` leaves it out, and `get-composition` says in
`fallback` whether it is shown. Like an input, it takes a live source. For
a still image, `imagefreeze is-live=true` makes one; for a video file that
loops, `fallbacksrc` with `restart-on-eos=true` does (see
[Examples](#examples)). When its source ends, its last picture stays.

There is one fallback pad at most. Release it before asking for another:
asking while one exists is refused, and GStreamer warns about the name.

## Layouts

`apply-layout` takes a request and returns a result structure. Requests use
GStreamer's bracket syntax for nested structures. `expected-revision` is
optional, and a bare `layout` structure is accepted as a request:

```text
request, expected-revision=(guint64)0, layout=[layout, type=slots, slots=<
    [slot, id=main, input=camera-1, x=0.0, y=0.0, width=0.6666666666666666, height=1.0],
    [slot, id=upper, input=camera-2, x=0.6666666666666666, y=0.0, width=0.3333333333333333, height=0.5],
    [slot, id=lower, input=slides, x=0.6666666666666666, y=0.5, width=0.3333333333333333, height=0.5] >]
```

| Layout `type` | Arrangement |
|---|---|
| `grid` | Rows of equal cells, as square as the count allows |
| `row`, `column` | Side by side or top to bottom, by each input's `weight` |
| `spotlight` | The first input on the left three quarters, the rest in a column on the right |
| `pip` | The first input full, up to nine more as quarter-size insets from the bottom right, three to a row; further inputs are unassigned |
| `slots` | Named rectangles in canvas fractions, listed bottom to top |
| `manual` | Each input's pad placement properties |

Presets take every enabled, linked input, ordered by `priority` (higher
first) and then by input ID, and name each slot after its input. They
reflow as inputs come and go; named slots keep their place. Slots that
share an edge in fractions share it in pixels, with no seams. A preset slot
is at least one pixel wide and tall, whatever the weights. `fit`, the
default on the layout or on one slot, scales the input to fit inside,
centred, keeping its aspect ratio. `stretch` fills the rectangle.

The result's `status` is one of these:

| `status` | Meaning |
|---|---|
| `applied` | A different layout was accepted; `revision` is one higher. |
| `unchanged` | The layout equals the current one; nothing changed. |
| `rejected` | Invalid; `code` and `field` (such as `layout.slots[1].id`) say why, and nothing changed. |
| `conflict` | `expected-revision` is not the current `revision`; nothing changed. |
| `resolved` | From `resolve-layout`, a dry run: `composition` holds what would be drawn. |

Rejection codes: `duplicate-slot`, `duplicate-input` (an input may be in one
slot), `invalid-dimensions` (zero, negative, off the canvas or under a
pixel), `non-finite`, `invalid-id`, `invalid-type`, `missing-field`,
`unknown-field`, `unsupported-type`, `unsupported-fit`, `too-many-slots` (64
at most) and `stale-revision`. The layout starts at revision 0. Setting the
`layout` property goes through the same path.

### Action signals

| Signal | Returns |
|---|---|
| `get-layout` | The current layout, with its `revision` |
| `get-composition` | Every slot's pixel rectangle, `layer`, `fit`, `shows` (`input`, `placeholder` or `nothing`) and `reason`; the `unassigned` inputs; `fallback`; `layout-revision`; `sequence`; `shown-sequence` and `shown-pts` |
| `list-inputs` | Every pad: `input-id`, `pad`, `linked` (to a peer now), `bound` (its ID fixed), `generation`, `label`, `availability`, `enabled`, `priority`, `weight`, `slot`, `visible` |
| `resolve-layout` | A dry run of a request |
| `apply-layout` | The result of a request |

`sequence` goes up by one each time the composition changes, whether from a
layout, an input, the fallback pad or the policy. Health changes leave the
layout revision alone. Messages from changes made at the same time on
several threads may reach the bus out of order. Their `sequence` and
`revision` fields give the order.

### Applying a composition

A new composition is accepted at once and drawn whole, from one output
frame on. Compositions made at the same time on several threads apply in
order of their `sequence`; an older one that arrives late is dropped.
`shown-sequence` and `shown-pts` give the newest composition drawn and the
PTS of its first frame. Outside PLAYING, compositions apply at once.

Three cases can still draw a frame that is not one whole composition:

- A newly visible input is judged ready when its first frame enters the
  element. The mixer draws that frame once its output reaches the frame's
  time, so the slot, or the whole canvas when the fallback gives way, shows
  the layers under it meanwhile: about one output frame, or longer when
  another source has raised the mixer's latency above this input's.
- Playback resumes while a composition is still being applied, for example
  because a notification handler blocks. The next frame waits up to 100 ms,
  then is drawn with the properties set so far.
- A release times out waiting for the frame without the input (see
  [Inputs](#inputs)).

### Messages

All are element messages from the compositor.

| Name | Fields |
|---|---|
| `dynamiccompositor-input-attached` | `input-id`, `pad`, `generation`, `running-time` |
| `dynamiccompositor-input-detached` | the same |
| `dynamiccompositor-input-rejected` | the same, `reason` |
| `dynamiccompositor-input-availability` | the same, `availability`, `previous` |
| `dynamiccompositor-layout-applied` | `revision` |
| `dynamiccompositor-layout-rejected` | `revision`, `code`, `field`, `message` |
| `dynamiccompositor-composition-changed` | `sequence`, `layout-revision` |

## Examples

An empty canvas with one moving input; another pad and source can attach
while it plays:

```sh
gst-launch-1.0 \
  dynamiccompositor name=program \
    output-caps=video/x-raw,width=960,height=540,framerate=30/1 \
  ! videoconvert \
  ! autovideosink \
  videotestsrc is-live=true pattern=ball \
  ! program.
```

The same in a terminal, headless, printing the element's messages. The
canvas keeps playing after the input's 60 frames end; stop it with Ctrl-C:

```sh
gst-launch-1.0 -m \
  dynamiccompositor name=program \
  ! fakesink \
  videotestsrc is-live=true num-buffers=60 \
  ! program.
```

A still image while no input is drawn, and a looping clip; each also works
with inputs attached later:

```sh
gst-launch-1.0 \
  dynamiccompositor name=program \
  ! videoconvert \
  ! autovideosink \
  filesrc location=slate.png ! pngdec ! imagefreeze is-live=true \
  ! program.fallback
```

```sh
gst-launch-1.0 \
  dynamiccompositor name=program \
  ! videoconvert \
  ! autovideosink \
  fallbacksrc uri=file:///path/to/slate.mp4 restart-on-eos=true \
    enable-audio=false \
  ! program.fallback
```

`fallbacksrc` comes from the GStreamer Rust plugins.

## Limitations

- Inputs must be live sources. A non-live source's buffers are late against
  the live canvas and are dropped.
- Only system-memory raw video.
- `fit` and `stretch` only; no crop.
- One input has one place: the same input in two slots is refused.
- Cuts only; no timed transitions.
- The background and placeholders share one colour.
- Output PTS advance by one frame each, but frames reach a sink that does
  not sync to the clock in bursts that follow the slowest input.

## Development

```sh
cargo test -p gst-plugin-dynamiccompositor
cargo build -p gst-plugin-dynamiccompositor
GST_PLUGIN_PATH="$PWD/target/debug" gst-inspect-1.0 dynamiccompositor
```

`tests/mixer.rs` checks the stock `compositor` underneath. Its ignored
tests show why the element keeps a live background instead of using
`force-live`: the output PTS restart when the first input joins, and output
is no longer paced after an input's EOS.
