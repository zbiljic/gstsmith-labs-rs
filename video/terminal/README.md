# terminal

The `terminal` plugin provides `terminalsrc`, a live, read-only video source
showing one terminal. It reads the terminal's screen through its terminal
host, draws it with a monospace font and produces BGRA video at a fixed size
and rate, 1280 × 720 at 15 fps unless downstream asks for another. It
requires GStreamer 1.24 or newer.

Build and preview a built-in replay from the repository root:

```sh
cargo build -p gst-plugin-terminal
export GST_PLUGIN_PATH="$PWD/target/debug"
gst-launch-1.0 \
  terminalsrc provider=fixture endpoint=demo \
  ! videoconvert \
  ! autovideosink
```

Show a [Herdr](https://herdr.dev/) pane you choose. List the panes first:

```sh
herdr pane list
gst-launch-1.0 -m \
  terminalsrc provider=herdr terminal-id="$PANE_ID" \
  ! videoconvert \
  ! autovideosink
```

Show a [Herdr Core](https://herdr.dev/) terminal by its address or name,
such as one from `hc ls`:

```sh
gst-launch-1.0 -m \
  terminalsrc provider=herdr-core terminal-id=t3 \
  ! videoconvert \
  ! autovideosink
```

Show a [Rex](https://www.superlogical.com/rex/) terminal by its full block
ID, such as one from `rex block ls -q`:

```sh
gst-launch-1.0 -m \
  terminalsrc provider=rex terminal-id="$BLOCK_ID" \
  ! videoconvert \
  ! autovideosink
```

The source never types into, focuses, scrolls or resizes the terminal,
except that Herdr Core gives a terminal started with a size of its own the
core's headless size when the source reads it while no person is attached.
It does not answer terminal queries, follow links or touch the clipboard.

## Providers

| `provider` | `endpoint` | `terminal-id` |
| --- | --- | --- |
| `fixture` | A built-in script, `demo`, `idle` or `flaky`, or an absolute path to a script in the same JSON form as [fixtures/replay](fixtures/replay/) | A terminal of the script; empty selects the first |
| `herdr` | Empty or `default` for the Herdr session this process runs in (`HERDR_SOCKET_PATH`, else `~/.config/herdr/herdr.sock`), or an absolute socket path | A pane ID such as `w1:p3` |
| `herdr-core` | Empty or `default` for `HC_SOCKET`, else the socket of the Herdr Core session in `HC_SESSION` (`default` when unset); or an absolute socket path | An address such as `t3`, or a name |
| `rex` | Empty or `default` for the server in `REX_SERVER`, else the user's own server; or an absolute socket path or `unix://` URL | A full block ID such as `block:01a2…`, never a label |

A script step's `"kind"` gives a `blocked` status its kind. A step with
`"drop": true` loses the connection; adding
`"down_ms": N` keeps the host unreachable for N milliseconds, as when it
restarts.

Herdr reports one agent state per pane, as the default record. Rex reports
the [OSC 7501](https://www.superlogical.com/rex/docs/build/program-status)
records of the programs in a terminal by ID, with app, progress and, for
`blocked`, what the program waits for: a `terminal-status` record then also
has `kind` (`permission`, `question` or `auth`). Rex never reuses a block
ID and restores its blocks under the same IDs when its server restarts, so
the source reconnects to the same block, which then runs whatever Rex
started in it.

Herdr Core reports the same records as Rex, from its events. It never
reuses an address such as `t3` while it runs; a terminal selected by name is
followed by the address it had at the first connection. A core that stops
finishes the terminals it does not keep: the source stays disconnected
until the core runs again, then ends as `stopped`.

See [what Herdr and Herdr Core expose](fixtures/herdr/), the
[Herdr Core payloads](fixtures/herdr-core/) and
[what Rex exposes](fixtures/rex/). All three providers pass the same
conformance scenario against mocks built from those payloads.

## Properties

All but `stats` are set before playback.

| Property | Default | Behavior |
| --- | --- | --- |
| `provider` | `none` | The terminal host. Starting or listing terminals without one fails. |
| `endpoint` | empty | Where the host is, as above |
| `terminal-id` | empty | The terminal to show; required for `herdr`, `herdr-core` and `rex` |
| `capture-rate` | 5 | Most reads per second, from 0.1 to 30. A slow read delays the next one rather than queueing more. |
| `font` | empty | A monospace font file, with `#N` for a face of a collection. Empty tries DejaVu Sans Mono, Menlo and Consolas at their usual paths. A `-Bold` sibling becomes the bold face. |
| `font-size` | 0 | Largest line height in pixels. 0 fits the terminal to the frame. |
| `background` | `0xff101418` | ARGB colour of the padding, the default background and the slate |
| `disconnect-grace-ms` | 1000 | How long the last screen stays shown after a transient loss, from 0 to 10000. 0 shows the slate at once. |
| `stats` | | `captures` (reads), `revisions` (screen changes), `redraws` (renders), `frames` sent, `skipped` frames, `holds` begun and `hold-expiries` (holds that ended in the slate), connection `generation` and `state`, and the `font` in use |

The grid keeps its aspect ratio, centred with at least 8 pixels of padding.
Each frame waits for its time on the pipeline clock, then shows the newest
screen. An unchanged screen is not redrawn: each frame shares the last
rendered memory with fresh timestamps. A missed frame deadline is skipped,
not caught up.

## Discovery

The `list-terminals` action takes a timeout in milliseconds (0 means 2 s)
and returns a `terminals` structure. Its `terminals` array holds one
`terminal` structure per terminal with `id`, `columns`, `rows` and, when
known, `label`, `app` and `status`. On failure it has an `error` string
instead. The element does not need to be started.

## Bus messages

The source posts `terminal-connection` (`connecting`, `live`,
`disconnected`, `ended`), `terminal-hold` (how a held screen ended) and
`terminal-status` (the program records of the terminal). After a
transient loss it can keep showing the last screen for up to
`disconnect-grace-ms`, until a fresh screen replaces it, and shows the
slate if the hold expires; `ended` is final.
[Bus messages](docs/connection.md) gives the fields, the order of messages
and when a mixer should hide an input.

Titles, status messages, working directories and command lines are never
read into messages. A terminal can still show secrets on screen: show only
terminals you have chosen to share.

## Fidelity

Each read is decoded into a fresh grid and drawn with its colours, bold,
dim, inverse, underline and strikethrough; box-drawing characters join
across cells. Italic is drawn upright, and there is no shaping or fallback
font. [Fidelity](docs/fidelity.md) gives what each provider reports and
its limits.
