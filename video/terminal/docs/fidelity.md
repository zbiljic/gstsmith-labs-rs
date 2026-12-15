# Fidelity

How `terminalsrc` reads and draws a terminal's screen, for each provider.
The [README](../README.md) gives a summary.

Herdr returns a complete formatted viewport, so each read is decoded into a
fresh grid with [vte](https://docs.rs/vte/). SGR colours (16, 256 and RGB),
bold, dim, inverse, hidden, underline and strikethrough are drawn. Italic is
drawn upright. Box-drawing and block characters are drawn as geometry so
they join across cells; double lines are drawn heavy. Wide characters take
two cells, and combining marks are drawn over their base. A glyph missing
from the font is drawn as a box. Herdr reports no cursor and no exact
column count: the grid can have one blank column too many.

Rex returns the scrollback and then the screen as escape sequences, one
line per row, and reports the exact size; the source decodes the last rows
into a fresh grid. Rex sends at most 1 MiB at once, and a terminal keeps
up to about 100,000 lines, so a long-lived terminal can become too large
to read: tens of thousands of short coloured lines are enough. It then
reports `disconnected` with reason `too-large` until its scrollback is
cleared.

Herdr Core sends the whole screen as escape sequences when an observer
attaches, in the same form as a Herdr read, and reports the exact size; each
read is such an attach, decoded into a fresh grid. A terminal read while no
person is attached has the core's headless size, by default 200×120, so its
text is small in a 1280 × 720 frame.

Glyphs are rasterised by [ab_glyph](https://docs.rs/ab_glyph/), in Rust,
with no shaping or fallback fonts.
