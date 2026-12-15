# Rex fixtures

Synthetic payloads in the shape of the Rex control API, revision 31. They
come from disposable blocks running demo scripts on a Rex server of their
own, with process IDs, users, paths and host IDs replaced. No real user
capture is kept here.

| File | What it shows |
|---|---|
| `format-before-erase.json` | `com.superlogical.terminal.format` with `format: vt`: 30 rows of scrollback, then SGR colours, accented Latin and Cyrillic, a wide CJK pair and a line about to be erased |
| `format-after-erase.json` | The same block after `ESC[2K` on that line and a counter update: the erased row is an empty line, and the screen ends with an empty cursor row |
| `format-fullscreen.json` | A pager on the alternate screen: exactly one line per row, leading blank rows included, no scrollback |
| `size.json` | `size`: columns and rows, with no owner |
| `program-status.json` | `program_status`: the root record and a `blocked` record with `kind: auth`, a title and a message that must stay private |
| `target-resolve.json` | `target.resolve` of a block ID to its session, and of an unknown one |
| `session-list-blocks.json` | `session.list_blocks`: two placed terminals, a detached one and a block that is not a terminal |
| `events.jsonl` | Event messages after `session.attach`: process changes, status reports for the root record, `build` and `build/test`, a clear of `build` and its children, a clear of everything, a final `done`, and the program's exit. One status report comes from another block |
| `event-block-closed.json` | `block_closed` of the block |

## What Rex exposes

Checked against control API revision 31, with a server started by
`rex server run` on a socket and state directory of its own.

| Question | Rex |
|---|---|
| Transport | A WebSocket at `/api/control`, subprotocol `rex.control.v1`, on the server's Unix socket: a `hello`, a `welcome`, then JSON requests, replies and numbered events. The server describes the whole API at `/llms.txt` and `/api/help` |
| List terminals | `session.attach_all`, then `session.list_blocks` of each session: blocks whose `creator_name` is `com.superlogical.terminal`, detached ones included |
| Stable identity | `block:<uuid>`, never reused. `target.resolve` finds the session that holds a block, wherever it moved. A restarted server restores its sessions and blocks under the same IDs, with a new shell running in each |
| Capture | `format` with `format: vt`: the scrollback and then the screen, one line per terminal row joined by CRLF, wrapped rows on lines of their own. Each row starts and ends with an SGR reset. The last `rows` lines are the screen, blank rows included |
| Capture with `rex capture` | The same method; text, HTML or escape sequences, and `--trim` drops trailing blank lines |
| Cursor | With `extra_cursor`, a final cursor position; not used |
| Dimensions | `size`: exact columns and rows, the owner and each client's requested size. Size and screen are read side by side; a `size_changed` event between them drops that screen until the next read |
| Content revision | None; a delta stream exists (`data.connect`, a snapshot in Ghostty's format and then the program's output) but needs a terminal emulator |
| Status | OSC 7501 records: `program_status` for the current set, then `program_status_changed` (one record) and `program_status_removed` (a list of IDs, the root record as `""`) block events. Records carry `state`, `app`, `progress`, `kind`, and a `title` and `msg` that are not read. An unknown state counts as `idle` |
| Events | `session.attach` delivers every event of the session, block events included, numbered by `seq` without gaps. A reply carries the `seq` of the last event before it, so events a read already covers are skipped. An event too large to send arrives as `event_dropped` |
| End of a terminal | `child_exited` when its program exits, then `block_closed`. Its `reason` is `exit`, `request` when a client closed it, or `session` when the session ends or the server stops; `rex events` showed none. A close without `exit` or `request` is followed by a new connection, which finds the block or not |
| Passive read | Attaching makes the connection a client of the session, but `size` and the owner stay the same; it never owns or resizes the block. A connection closed with a close frame leaves at once; one that just drops stays listed for a minute |

A read is a complete screen, so each one is decoded into a fresh grid and
nothing is kept between reads. Status needs no polling: it is read once
on connect and then follows the events.

## Limitations

`format` always returns the whole scrollback, and the server sends at most
1 MiB in one message. A terminal whose scrollback is that large as escape
sequences cannot be read: tens of thousands of short coloured lines are
enough, while a longer scrollback of plain text can still fit. The source
then reports `disconnected` with reason `too-large` and keeps retrying.
Clearing the scrollback in that terminal brings it back. A screen without
scrollback, such as the alternate screen, is always small.

`format` can also return its first part with `max_bytes` and keep the
whole result for `blob_read`, but the server holds each such result for
about five minutes. Reading the end of a large scrollback that way five
times a second would leave hundreds of copies on the server, so the source
does not. A screen-only read in Rex would remove this limit.

## Cost of a read

Size and screen are sent together on one held connection. With a short
scrollback a read takes a few milliseconds and about a hundred bytes, and
a screen that has not changed reads back identical. Each read carries the
whole scrollback, so one near the 1 MiB limit takes tens of milliseconds.

Reproduce the opt-in live check with a block you own and are willing to
show:

```sh
rex capture -b "$BLOCK" --format=vt
```
