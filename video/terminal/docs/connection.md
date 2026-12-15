# Bus messages

The element messages of `terminalsrc`, and its exact behaviour around a
lost or ended connection as they show it. The [README](../README.md) gives
a summary.

| Name | Fields |
| --- | --- |
| `terminal-connection` | `generation` (guint64), `state` (`connecting`, `live`, `disconnected`, `ended`), and `reason` for the last two. `disconnected` also has `hold-ms` (guint64): how long the last screen stays shown, 0 when it is dropped now. |
| `terminal-hold` | `generation` (guint64) of the held screen and `outcome`: `recovered` (a fresh screen replaced it), `expired` (the grace period passed and the slate is shown) or `cleared` (the terminal ended, or the configuration failed) |
| `terminal-status` | `generation`, `revision` (guint64) and `records`: the complete current set as `record` structures with `status` (`idle`, `working`, `blocked`, `done`, `error`) and optional `id`, `app` and `progress`. An empty array means no report. During a hold, the set of the held screen. |

## Connections and holds

Every change of the record set is posted on its own, in order, as soon as
the host pushes it or a read shows it, except during a hold. Each connection
attempt starts a new generation. A screen is shown only after a fresh read of
the terminal, checked against the terminal's identity.

On a transient loss the source posts `disconnected` and retries after 250 ms,
doubling to at most 5 s with ±20 % jitter. It keeps showing the last screen
until a fresh screen of the same terminal arrives or `disconnect-grace-ms`
passes, whichever comes first, then shows the slate. Its record set stays
posted with it. The grace period runs from the first loss since the last fresh
screen, so repeated losses do not extend it. After a recovery the new
generation's record set comes before its screen, posted even when it equals a
held set that is not empty, then `live`, then `terminal-hold` `recovered`.
When a hold expires or is cleared, the current set, usually empty, follows
`terminal-hold`. With `disconnect-grace-ms=0`, with no screen yet, or when the
host pushed a status change after the last read, so that the screen and its
records may not match, the slate is shown from the next frame and an empty
record set follows `disconnected`. The reason says what failed: `closed` is a
request connection that ended before its reply, `events-closed` an event
stream that closed again within a second of being replaced, and `timeout`,
`connect-failed`, `busy` and `truncated` (a read the host cut short) are among
the others. A host that drops only the event stream once is not a loss: the
source subscribes again and reads the terminal at once, in the same
generation.

`ended` is final and shows the slate from the next frame whatever the grace
period, after `terminal-hold` `cleared` when it ends a hold: the terminal
exited or closed, was never there (`not-found`), another terminal now has its
ID (`replaced`), or its host stopped it (`stopped`). Stopping the element also
drops a held screen. Bad configuration fails the change to PAUSED.

A mixer that composes several terminals should hide or detach an input when
its hold ends without a recovery (`terminal-hold` `expired` or `cleared`, or
`hold-ms` passed with no `live`), at once on a `disconnected` with `hold-ms`
0, and on `ended`. Hiding it on every `disconnected` brings back the blank
flash the hold avoids.

## Privacy

Titles, status messages, working directories and command lines are never
read into messages. A terminal can still show secrets on screen: show only
terminals you have chosen to share. A mixer that hides an input by its
records keeps hiding it while its screen is held. While the host is
unreachable, a held screen can stay on show up to the grace period after the
terminal itself has gone.
