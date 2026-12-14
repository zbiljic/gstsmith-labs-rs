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

Glyphs are rasterised by [ab_glyph](https://docs.rs/ab_glyph/), in Rust,
with no shaping or fallback fonts.
