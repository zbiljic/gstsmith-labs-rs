"""Capture one still per registered pattern for a local preview."""

from pathlib import Path

import gi

gi.require_version("Gst", "1.0")
gi.require_version("GdkPixbuf", "2.0")
from gi.repository import GdkPixbuf, Gst


def capture(pattern):
    pipeline = Gst.parse_launch(
        f"standbysrc pattern={pattern} num-buffers=1 ! videoconvert ! "
        "gdkpixbufsink name=sink sync=false"
    )
    try:
        pipeline.set_state(Gst.State.PLAYING)
        message = pipeline.get_bus().timed_pop_filtered(
            10 * Gst.SECOND, Gst.MessageType.ERROR | Gst.MessageType.EOS
        )
        if not message or message.type != Gst.MessageType.EOS:
            raise RuntimeError(f"Failed to capture {pattern}")
        return pipeline.get_by_name("sink").props.last_pixbuf
    finally:
        pipeline.set_state(Gst.State.NULL)


Gst.init(None)
src = Gst.ElementFactory.make("standbysrc")
patterns = list(src.find_property("pattern").enum_class.__enum_values__.values())
patterns.insert(0, patterns.pop())  # Feature the newest scene first.
width, gap = 1540, 4
rows = (len(patterns) + 2) // 3
small, extra = divmod(len(patterns), rows)
counts = [small] * (rows - extra) + [small + 1] * extra
sizes = [(width - gap * (n - 1)) // n for n in counts]
height = sum(w * 9 // 16 for w in sizes) + gap * (rows - 1)
gallery = GdkPixbuf.Pixbuf.new(GdkPixbuf.Colorspace.RGB, False, 8, width, height)
gallery.fill(0xFFFFFFFF)
y = 0
for count, w in zip(counts, sizes, strict=True):
    h = w * 9 // 16
    for col in range(count):
        frame = capture(patterns.pop(0).value_nick)
        tile = frame.scale_simple(w, h, GdkPixbuf.InterpType.HYPER)
        tile.copy_area(0, 0, w, h, gallery, col * (w + gap), y)
    y += h + gap
assert not patterns and y == height + gap
output = Path(__file__).resolve().parents[1] / "assets" / "patterns.jpg"
gallery.savev(str(output), "jpeg", ["quality"], ["92"])
