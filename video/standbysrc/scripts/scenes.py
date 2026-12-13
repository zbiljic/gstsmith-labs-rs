"""Generate the moving layers in the SVG designs, one loop at 12 fps."""

from math import cos, exp, pi, sin, tau
from random import Random


def sunset(phase):
    rng = Random(2)
    water = []
    for _ in range(460):
        y = rng.uniform(307, 459)
        depth = (y - 306) / 154
        x = rng.uniform(0, 1280)
        if rng.random() < 0.55:
            x = rng.gauss(640, 40 + depth * 72)
        length = rng.uniform(3, 46) * (0.5 + depth)
        lit = abs(x - 640) < (63 + depth * 50) * rng.uniform(0.4, 1.4)
        color = "#fff8b2" if lit else "#ffb07d"
        wave = rng.uniform(0, tau) + phase * rng.choice([1, 2])
        strength = 0.4 if lit else 0.13
        if 422 < x < 850:
            x += 8 * sin(wave)
            length *= 0.8 + 0.45 * sin(wave)
            strength *= 1 + 0.76 * cos(wave)
        water.append(
            f'<path d="M{x:.1f} {y:.1f}l{length:.1f} 0" stroke="{color}" stroke-width="{1 + depth:.2f}" stroke-opacity="{strength:.2f}"/>'
        )
    return (
        "".join(water)
        + f"""
    <g transform="translate(656 {383 + 2 * sin(phase):.2f}) rotate({2 * cos(phase):.2f})">
      <path d="M-38 -6Q-7 -3 37 -8L26 2H-25Z" fill="#42213a"/>
      <path d="M2 -6V-92" stroke="#643044" stroke-width="2"/>
      <path d="M-1 -87Q-9 -57 -35 -11Q-17 -15 -1 -12Z" fill="#fff0c4"/>
      <path d="M6 -72L30 -15 6 -12Z" fill="#fff8d8"/>
      <path d="M3 -91Q12 {-87 + 3 * sin(phase * 2):.1f} 23 -86L3 -82Z" fill="#b53544"/>
      <path d="M-27 6H29L16 10H-18ZM-28 14H15L0 17ZM-14 23H17L-2 25Z" fill="#6a2d42" fill-opacity=".65"/>
    </g>"""
    )


def stars(seed):
    rng = Random(seed)
    return "".join(
        f'<circle cx="{rng.randrange(1280)}" cy="{rng.randrange(445)}" r="{rng.choice([0.5, 0.8, 1.2])}" fill="#e4efff" fill-opacity="{rng.uniform(0.25, 0.87):.2f}"/>'
        for _ in range(320)
    )


def forest():
    rng = Random(36)
    trees = []
    for i in range(300):
        x = rng.randrange(1280)
        edge = abs(x - 640) / 640
        y = 475 - 112 * edge**2
        height = rng.uniform(12, 38) * (1 + edge**5)
        trees.append(
            f'<path transform="translate({x} {y:.1f}) scale({height / 30:.2f})" d="M0 -30L-4 -17 -2 -18 -6 -9 -3 -10 -8 1 8 1 3 -10 6 -9 2 -18 4 -17Z"/>'
        )
    return (
        '<g fill="#091427"><path d="M0 362Q640 586 1280 362V720H0Z"/>'
        + "".join(trees)
        + "</g>"
    )


def aurora(phase):
    light = []
    for layer in (0, 1):
        for x in range(0, 1280, 2):
            fade = max(0, cos(pi * (x - 640) / 768)) ** 2
            u = x / 85 + layer * 2.8 + 0.55 * sin(x / 139 + layer)
            a = u + fade * 0.57 * sin(phase + u)
            y = 222 + 28 * layer + 30 * cos(a) + 12 * sin(2 * a)
            height = 132 + 22 * sin(a + 0.7) + 12 * cos(4 * a)
            strength = (
                0.46 + 0.36 * sin(a + 0.6) + 0.13 * sin(9 * a) + 0.055 * cos(23 * a)
            ) * (0.64 + 0.35 * layer)
            light.append(
                f'<rect x="{x}" y="{y - height:.1f}" width="2" height="{height:.1f}" fill-opacity="{max(0.01, strength):.2f}" fill="url(#light)"/>'
            )
    return "".join(light) + stars(17)


def prism(phase):
    """An iridescent bundle of filaments wound around a trefoil knot."""
    strips = []
    for i in range(36):
        u = tau * i / 36
        points = []
        for step in range(241):
            t = tau * step / 240
            twist = u + 3 * t + phase
            r = 45 + 8 * cos(twist)
            x = r * (sin(t) + 2 * sin(2 * t))
            y = r * (cos(t) - 2 * cos(2 * t))
            z = 68 * sin(3 * t) + 24 * sin(twist)
            x += z * 0.44 * sin(phase)
            y += z * 0.36 * cos(phase)
            points.append((x, y, z))
        for j in range(0, 240, 2):
            t = tau * (j + 1) / 240
            z = points[j + 1][2]
            a = 2 * t - phase + 0.36 * cos(u)
            # A moving highlight along each family of curves.
            light = (0.5 + 0.5 * cos(3 * t + u + phase)) ** 4
            power = 0.66 + 0.32 * z / 100 + 0.28 * light
            color = (
                151 + 108 * cos(a),
                127 + 69 * cos(a + 2.3),
                197 + 58 * cos(a + 1.4),
            )
            rgb = "".join(
                f"{min(255, round(v * power + 74 * light)):02x}" for v in color
            )
            coords = " ".join(f"{x:.1f},{y:.1f}" for x, y, _ in points[j : j + 3])
            strips.append(
                (
                    z,
                    f'<polyline points="{coords}" stroke="#{rgb}" stroke-width="{1.3 + light * 0.65:.2f}"/>',
                )
            )
    return (
        stars(83)
        + '<g transform="translate(640 290)" fill="none" stroke-linecap="round">'
        + "".join(path for _, path in sorted(strips))
        + "</g>"
    )


def singularity(phase):
    """Project the disk as a foreground band and two curved images of its far side."""
    rng = Random(43)
    sky = []
    for _ in range(1450):
        x, y = rng.randrange(1280), rng.randrange(720)
        radius = 0.35 + 1.15 * rng.random() ** 6
        alpha = rng.uniform(0.16, 0.93) * min(1, max(0, (530 - y) / 140))
        if alpha > 0:
            sky.append(
                f'<circle cx="{x}" cy="{y}" r="{radius:.2f}" fill-opacity="{alpha:.2f}" fill="#dbe7ff"/>'
            )
    sky.append("""<g transform="translate(640 268) rotate(-10)">
        <ellipse rx="290" ry="226" fill="url(#corona)"/>
        <ellipse rx="630" ry="108" fill="url(#corona)"/>
        <circle r="104" fill="url(#rim)"/>""")
    for side in ("upper", "lower", "front"):
        disk = []
        for i in reversed(range(460)):
            r = 109 + i
            if side == "upper":
                w, h, sweep = r, 105 + i * 0.19, 1
            elif side == "lower":
                w, h, sweep = 106 + i * 0.41, 103 + i * 0.072, 0
            else:
                w, h, sweep = r, 15 + i * 0.13, 0
            gain = min(1, i / 17) * (1 - i / 460) ** 2.5
            if side == "lower":
                gain *= 0.35
            if side != "front":
                gain *= 0.66
            path = f"M{-w:.2f} 0A{w:.2f} {h:.2f} 0 0 {sweep} {w:.2f} 0"
            tone = rng.choice(["#822a0c", "#ff8129", "#ffb04a", "#ffe0a0", "#fffce5"])
            disk.append(
                f'<path d="{path}" stroke="{tone}" stroke-opacity="{gain * rng.uniform(0.09, 0.26):.3f}"/>'
            )
            hot = gain * (
                0.9 * exp(-(((i - 29) / 19) ** 2)) + 0.18 * exp(-(((i - 80) / 65) ** 2))
            )
            if hot > 0.002:
                disk.append(
                    f'<path d="{path}" stroke="url(#disk)" stroke-opacity="{hot * rng.uniform(0.44, 1):.3f}"/>'
                )
            if i < 144:
                period = 122 - i * 0.51 + 12 * sin(i * 0.35)
                offset = (
                    i * 6
                    + 27 * sin(i * 0.21)
                    + rng.uniform(-6, 6)
                    + (1 if sweep else -1) * phase / tau * period
                )
                glint = gain * min(1, (144 - i) / 69) * rng.uniform(0.12, 0.91)
                disk.append(
                    f'<path d="{path}" stroke="#fff5c9" stroke-dasharray="{period * 0.37:.2f} {period * 0.63:.2f}" stroke-dashoffset="{offset:.2f}" stroke-opacity="{glint:.3f}"/>'
                )
        sky.append('<g fill="none" stroke-width="1.25">' + "".join(disk) + "</g>")
    sky.append("</g>")
    return "".join(sky)
