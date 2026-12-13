import sys
import zlib
from concurrent.futures import ProcessPoolExecutor
from math import cos, pi, sin, tau
from pathlib import Path

import cairo
import gi
import scenes

gi.require_version("Gst", "1.0")
gi.require_version("GstApp", "1.0")
from gi.repository import Gst, GstApp  # noqa: F401

ASSETS = Path(__file__).resolve().parents[1] / "assets"
D = 224
X, Y = 640 - D // 2, 300 - D // 2
N = 36


def globe(index, black):
    """Orthographic globe with a tilted axis, rear grid and an orbiting beacon."""
    surface = cairo.ImageSurface(cairo.FORMAT_A8, D, D)
    cr = cairo.Context(surface)
    cr.translate(D / 2, D / 2)
    cr.rotate(-0.32)

    def color(y):
        cr.set_source_rgba(1, 1, 1, (y - black) / (255 - black))

    cr.set_line_join(cairo.LINE_JOIN_ROUND)
    cr.set_line_cap(cairo.LINE_CAP_ROUND)
    r = 85

    def pos(a, b, r=r):
        x, y, z = r * cos(b) * sin(a), r * sin(b), r * cos(b) * cos(a)
        return x, y * cos(0.28) - z * sin(0.28), z * cos(0.28) + y * sin(0.28)

    def dot(x, y, r, brightness):
        color(brightness)
        cr.arc(x, y, r, 0, tau)
        cr.fill()

    def grid(pts):
        front = None
        for x, y, z in pts:
            if front != (z >= 0):
                cr.stroke()
                front = z >= 0
                color(134 if front else 52)
                cr.set_line_width(1.15 if front else 0.8)
                cr.move_to(x, y)
            else:
                cr.line_to(x, y)
        cr.stroke()

    for j in range(-3, 4):
        grid(pos(tau * i / 144, j * pi / 8) for i in range(145))
    spin = tau * index / N / 4
    for j in range(16):
        grid(pos(spin + j * tau / 16, pi * (i / 72 - 0.5)) for i in range(73))
    cr.arc(0, 0, r, 0, tau)
    color(187)
    cr.set_line_width(1.65)
    cr.stroke()
    for j in range(4):
        x, y, z = pos(spin + j * pi / 2, pi / 8)
        if z > 0:
            dot(x, y, 3, 228)
    cr.rotate(0.78)
    a = tau * index / N
    for i in range(145):
        t = tau * i / 144
        cr.line_to(104 * cos(t), 38 * sin(t))
    color(110)
    cr.set_line_width(1.3)
    cr.stroke()
    for j in range(30, 0, -1):
        t = a - j * 0.024
        dot(104 * cos(t), 38 * sin(t), 1.9 - j * 0.04, 220 - 4 * j)
    dot(104 * cos(a), 38 * sin(a), 5.2, 235)
    surface.flush()
    lut = bytes(round(black + (255 - black) * i / 255) for i in range(256))
    data = bytes(surface.get_data()).translate(lut)
    assert len(data) == D * D
    return data


def render(svg):
    pipeline = Gst.parse_launch(
        "appsrc name=input format=time caps=image/svg+xml ! rsvgdec ! videoconvert ! "
        "video/x-raw,format=I420 ! appsink name=output sync=false"
    )
    try:
        pipeline.set_state(Gst.State.PLAYING)
        src = pipeline.get_by_name("input")
        src.push_buffer(Gst.Buffer.new_wrapped(svg.encode()))
        src.end_of_stream()
        sample = pipeline.get_by_name("output").try_pull_sample(30 * Gst.SECOND)
        assert sample, "Could not render SVG"
        buf = sample.get_buffer()
        assert buf.get_size() == 1280 * 720 * 3 // 2
        return buf.extract_dup(0, buf.get_size())
    finally:
        pipeline.set_state(Gst.State.NULL)


def crop(frame, base, x, y, width, height):
    restored = bytearray(base)
    patch = bytearray()
    for start, stride in [(0, 1280), (921600, 640), (1152000, 640)]:
        for row in range(y, y + height):
            offset = start + row * stride + x
            span = slice(offset, offset + width)
            patch.extend(frame[span])
            restored[span] = frame[span]
        if start == 0:
            x, y, width, height = x // 2, y // 2, width // 2, height // 2
    assert restored == frame, "Motion outside the cached rectangle"
    return patch


def build(output, name, motion=None, rect=None):
    Gst.init(None)
    template = (ASSETS / (name + ".svg")).read_text()
    trees = scenes.forest() if name == "aurora" else ""
    initial = motion(0) if motion else ""
    base = render(template.format(title="", motion=initial, trees=trees))
    data = bytearray(base)
    # Titles replace luminance only and inherit the color of the background.
    for title in ("Connecting", "Reconnecting", "Signal lost"):
        frame = render(template.format(title=title, motion=initial, trees=trees))
        band = slice(480 * 1280, 560 * 1280)
        assert frame[: band.start] == base[: band.start]
        assert frame[band.stop : 720 * 1280] == base[band.stop : 720 * 1280]
        assert frame[band] != base[band], f"Missing title {title!r} in {name}"
        data.extend(frame[band])
    if motion:
        previous = None
        for index in range(N):
            frame = (
                base
                if index == 0
                else render(
                    template.format(
                        title="", motion=motion(tau * index / N), trees=trees
                    )
                )
            )
            # Store color patches as byte differences so static detail compresses away.
            patch = crop(frame, base, *rect)
            if previous is None:
                data.extend(patch)
            else:
                data.extend((a - b) & 255 for a, b in zip(patch, previous, strict=True))
            previous = patch
    else:
        backdrop = crop(base, base, X, Y, D, D)[: D * D]
        black = min(backdrop)
        for index in range(N):
            data.extend(map(max, backdrop, globe(index, black)))
    (output / (name + ".z")).write_bytes(zlib.compress(data, 9))


if __name__ == "__main__":
    output = Path(sys.argv[1])
    patterns = [
        ("singularity", scenes.singularity, (384, 124, 512, 268)),
        ("aurora", scenes.aurora, (256, 48, 768, 248)),
        ("prism", scenes.prism, (464, 112, 352, 320)),
        ("sunset", scenes.sunset, (408, 284, 496, 180)),
        ("standby",),
    ]
    with ProcessPoolExecutor(max_workers=3) as pool:
        jobs = [pool.submit(build, output, *pattern) for pattern in patterns]
        for job in jobs:
            job.result()
