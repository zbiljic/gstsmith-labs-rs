# Bus messages

The element messages of `terminalsrc`, and its exact behaviour around a
lost or ended connection as they show it. The [README](../README.md) gives
a summary.

| Name | Fields |
| --- | --- |
| `terminal-connection` | `generation` (guint64), `state` (`connecting`, `live`, `disconnected`, `ended`), and `reason` for the last two |
| `terminal-status` | `generation`, `revision` (guint64) and `records`: the complete current set as `record` structures with `status` (`idle`, `working`, `blocked`, `done`, `error`) and optional `id`, `app` and `progress`. An empty array means no report. |

## Connections

Every change of the record set is posted on its own, in order, as soon as
the host pushes it or a read shows it. Each connection attempt starts a
new generation. A screen is shown only after a fresh read of the current
generation. On loss the source drops the screen at once, then posts the
connection change and an empty record set, shows the slate and retries
after 250 ms, doubling to at most 5 s with ±20 % jitter. `ended` is final:
the terminal exited or closed, was never there (`not-found`), or another
terminal now has its pane ID (`replaced`). A read is checked against the
terminal's identity before it is shown, and a truncated read counts as a
loss. A host that drops only the event stream is not a loss: the source
subscribes again and reads the terminal at once, in the same generation.
Bad configuration fails the change to PAUSED.

A mixer that composes several terminals should hide or detach an input on
`disconnected` or `ended` rather than relying on the slate.

## Privacy

Titles, status messages, working directories and command lines are never
read into messages. A terminal can still show secrets on screen: show only
terminals you have chosen to share.
