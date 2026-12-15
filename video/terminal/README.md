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

The source never types into, focuses, scrolls or resizes the terminal. It
does not answer terminal queries, follow links or touch the clipboard.

## Providers

| `provider` | `endpoint` | `terminal-id` |
| --- | --- | --- |
| `fixture` | A built-in script, `demo`, `idle` or `flaky`, or an absolute path to a script in the same JSON form as [fixtures/replay](fixtures/replay/) | A terminal of the script; empty selects the first |
| `herdr` | Empty or `default` for the Herdr session this process runs in (`HERDR_SOCKET_PATH`, else `~/.config/herdr/herdr.sock`), or an absolute socket path | A pane ID such as `w1:p3` |

A script step with `"drop": true` loses the connection; adding
`"down_ms": N` keeps the host unreachable for N milliseconds, as when it
restarts.

Herdr Core is not supported yet. See [what Herdr exposes](fixtures/herdr/).

## Properties

All but `stats` are set before playback.

| Property | Default | Behavior |
| --- | --- | --- |
| `provider` | `none` | The terminal host. Starting or listing terminals without one fails. |
| `endpoint` | empty | Where the host is, as above |
| `terminal-id` | empty | The terminal to show; required for `herdr` |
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
