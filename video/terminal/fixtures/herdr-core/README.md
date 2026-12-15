# Herdr Core fixtures

Synthetic payloads in the shape of the Herdr Core socket API, protocol
generation 1. They come from disposable terminals running demo scripts in a
core session of their own, with paths, process IDs and the core's identity
replaced. No real user capture is kept here.

| File | What it shows |
|---|---|
| `hello.json` | `hello` with `framed: true`: the generation, methods and features |
| `terminal-get.json` | `terminal.get` of a live terminal: exact size and the root OSC 7501 record |
| `terminal-get-finished.json` | The same terminal after its program exited: `finished`, reason `exited`, no records |
| `terminal-list.json` | `terminal.list` of the demo terminal |
| `attach-reply.json` | `terminal.attach` with `observe: true`: the channel and the terminal's facts |
| `paint-before-erase.json` | The first paint on that channel: SGR colours, accented Latin and Cyrillic, a wide CJK pair and a line about to be erased |
| `paint-after-erase.json` | The same terminal after `ESC[2K` on that line and a counter update: the erased row is an empty line |
| `paint-fullscreen.json` | A pager on the alternate screen: leading blank rows are kept |
| `not-found.json` | The error for an unknown terminal |
| `events.jsonl` | `events.subscribe` on a plain connection: the snapshot, then creation, status reports for the root record, `build` and `build/test` with a title and a message that must stay private, a clear of `build`, a final `done`, the status cleared at exit, `finished`, `removed` and heartbeats |

What the core exposes, next to the Herdr TUI socket API, is in the
[Herdr notes](../herdr/). A paint is the whole screen, so each read is
decoded into a fresh grid and nothing is kept between reads. Status needs
no polling: it is read from the subscription's snapshot and then follows
its events.

## Size

A terminal that no person is attached to has the core's headless size, by
default 200×120, and its text is drawn small in a 1280 × 720 frame. A
terminal started with a size of its own keeps it only until a viewer
attaches: an observing attach gave such a terminal the headless size,
although the schema says an observer never resizes. With a person
attached, an observer left the size unchanged.

## Ends

A terminal whose program exits or is killed stays as `finished`, shown by
`hc ls --all`, until it is removed; an attach to it fails with the kind
`finished`. One started with `--rm` is removed as soon as it exits. A
core that stops finishes the terminals it does not keep, with the reason
`server_stop`; the source reports those as `stopped`.

Terminals a core keeps across a restart were not probed.

## Channels

Consecutive attaches on one connection were given channels 1, 2 and 3 in
order. Whether the core answers a closed channel with a `CLOSE` of its own
was not seen.
