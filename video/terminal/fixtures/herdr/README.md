# Herdr fixtures

Synthetic payloads in the shape of the Herdr TUI socket API, protocol 22.
They come from a disposable pane running a demo script, with identifiers,
paths and titles replaced. No real user capture is kept here.

| File | What it shows |
|---|---|
| `pane-read-before-erase.json` | `pane.read` of the visible viewport as ANSI: SGR colours, accented Latin and Cyrillic, a wide CJK pair and a line about to be erased |
| `pane-read-after-erase.json` | The same pane after `ESC[2K` on row 4 and a counter update: the erased row is an empty line, not a missing one |
| `pane-read-fullscreen.json` | A full-screen program on the alternate screen: leading blank rows are kept |
| `pane-get.json` | `pane.get`: terminal ID, agent status, viewport rows, and a title that must stay private |
| `pane-layout-split.json` | `pane.layout` of a split tab: pane rectangles include the border |
| `pane-not-found.json` | The error for an unknown pane |
| `session-snapshot.json` | A trimmed `session.snapshot` for listing panes |
| `events.jsonl` | `events.subscribe`: start, agent status changes, and pane exit and close |

## What Herdr exposes

Checked against the TUI socket API at protocol 22, and against Herdr Core at
protocol generation 1 with disposable terminals in a core session of their
own.

| Question | Herdr TUI socket API | Herdr Core (`hc`) |
|---|---|---|
| Owns the user's panes | Yes | Only terminals started through it (`hc run`). Unless started with a size, one that no person has attached to has the configured headless size, by default 200×120 |
| Transport | Unix socket, one JSON request and one JSON line reply per connection | JSON-RPC 2.0 at protocol generation 1, one JSON line per message on the hc socket, OpenRPC 1.3.2 schema from `hc schema`. After `hello` with `framed: true`, frames of a channel (u32, little-endian), a kind (u8) and a length (u32, little-endian). The schema names data, RESIZE, FOCUS, FACTS, CREDIT, CLOSE and AUTOMATIC_INPUT (kind 6) frames but not this layout; the kinds seen on the wire were 0 data, 1 credit and 2 close |
| List terminals | `session.snapshot`, `pane.list` | `terminal.list` |
| Stable identity | `pane_id` such as `w1:p1` to address it, `terminal_id` such as `term_…` for the terminal behind it | `t7`, never reused on its core; a name; or `machine/t7` |
| Capture | `pane.read` with `source: visible`, `format: ansi`, `strip_ansi: false`: one complete formatted viewport | `terminal.read`: screen and history as text only. `terminal.attach` with `observe: true`: a first paint of the whole screen, then the program's raw output on the same channel. After a resize the schema promises a replacement paint, preceded by a RESIZE frame only when `resize_notifications` was asked for and granted; not probed |
| Capture content | Rows joined by CRLF, SGR only, colours normalised to 256-colour and RGB forms. Trailing blank rows and trailing spaces are trimmed; erased rows stay as empty lines | The first paint resets modes, clears the screen and sets tab stops, then writes the rows with SGR, joined by CRLF; leading and erased blank rows are kept, trailing blank rows can be left out. The source's decoder reads it unchanged. The schema marks no end. Each captured paint ended with a cursor position, `CSI 0 m` and `CSI ? 9001 l`, then the root OSC 7501 record if one was reported, which is undocumented. In the probe the program's output came a few milliseconds later, but nothing promises a gap |
| Cursor | Not reported | Placed at the end of the first paint |
| Dimensions | Rows from `pane.get` `scroll.viewport_rows`. Columns are not reported: the `pane.layout` rectangle includes the border of a split pane (82×46 for an 80×44 terminal) and one extra column when alone (164 for 163). Later the same 163×46 terminal reported a 120×40 rectangle, so the rectangle can be stale | Exact `cols` and `rows` from `terminal.get` and `size` events. `attach` takes the viewer's size in cells, but an observer's is ignored: the paint has the terminal's own size |
| Content revision | None: `revision` stayed 0 while the screen changed | None |
| Status | `agent_status` of `idle`, `working`, `blocked`, `done`, `unknown`, plus the agent label | OSC 7501: the root record as `status` and the others by ID as `records`, with `state`, `app`, `progress`, `kind`, and a `title` and `msg` that must stay private. Also a `turn` count |
| Events | `events.subscribe` on a held connection: `pane.agent_status_changed` (per pane), `pane_exited`, `pane_closed`, `layout_updated` (session-wide, a whole workspace layout each). No repaint event. The server ends a subscription that falls more than 512 events behind its event history with an `events_lost` error line, and logs every end of a subscription, by either side, as `stream_closed`. No `missed` notice | `events.subscribe`: a snapshot with a `seq`, then numbered events such as `created`, `status` (the whole record set each time), `turn`, `foreground`, `size`, `lost`, `finished` and `removed`. No repaint event. Heartbeat every 15 s, and `missed` plus a fresh snapshot for a subscriber that fell behind |
| Passive read | `pane.read` left focus, scroll and size unchanged | With a person attached, an observing attach left the size unchanged. With none, it gave a terminal started with its own size the headless size, although the schema says an observer never resizes |

A read is a complete viewport, so the adapter decodes each one into a fresh
grid and never keeps an emulator between reads. Status and scroll events do
not announce repaints; the source polls `pane.read`.

The source does not subscribe to `layout_updated`: in a busy session it
is the most frequent event. It reads `pane.layout` at most once a second
instead. A closed subscription is an event gap: the source subscribes
again and reads the pane at once, in the same generation.

Herdr closes each request connection right after writing its reply, so a
complete reply can arrive on a connection whose peer has already closed. On
macOS, setting a read timeout on such a socket fails with `EINVAL`; the
client reads on rather than counting the connection as lost. Herdr ends a
subscription only when the client closes it, a write fails, or the client
falls behind the retained history, and it logs every end, by either side,
as `stream_closed`.

## Cost of a read

A read of a shell pane takes a few milliseconds and a few hundred bytes, so
polling several times a second is cheap. A screen that has not changed reads
back identical. A full-screen program returns every row, leading blank rows
included, and after a split resized a pane the next read had its new size.

In Herdr Core, on one held connection, the first paint of an observing
attach arrived within a few milliseconds of the request. The paint was under
a kilobyte for a short shell screen and about 21 kB for a full coloured
200×120 screen, which arrived in more than one data frame.

Reproduce the opt-in live check with a pane you own and are willing to
show:

```sh
herdr pane read "$PANE_ID" --source visible --format ansi
```
