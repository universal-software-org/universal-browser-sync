"""Renders the extension icon (two sync arrows on a rounded square) into public/icon/.

    python3 scripts/make-icons.py

The design is drawn on a 32-unit grid: a cobalt top-down gradient, a faint inner highlight, and two
round-ended arcs, each ending in a chevron.
"""

import math
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw

OUT = Path(__file__).resolve().parent.parent / "public" / "icon"
TOP = (59, 130, 246)  # #3b82f6
BOTTOM = (29, 78, 216)  # #1d4ed8
FG = (255, 255, 255, 255)
SS = 8  # supersampling factor for smooth edges

Point = tuple[float, float]


def arc_points(start: Point, end: Point, r: float, steps: int = 96) -> list[Point]:
    """The short clockwise arc of radius r from start to end, as SVG's `A r r 0 0 1` draws it."""
    mx, my = (start[0] + end[0]) / 2, (start[1] + end[1]) / 2
    dx, dy = end[0] - start[0], end[1] - start[1]
    chord = math.hypot(dx, dy)
    h = math.sqrt(max(r * r - (chord / 2) ** 2, 0))
    cx, cy = mx - h * dy / chord, my + h * dx / chord
    a0 = math.atan2(start[1] - cy, start[0] - cx)
    sweep = (math.atan2(end[1] - cy, end[0] - cx) - a0) % (2 * math.pi)
    angles = (a0 + sweep * i / steps for i in range(steps + 1))
    return [(cx + r * math.cos(a), cy + r * math.sin(a)) for a in angles]


def stroke(draw: ImageDraw.ImageDraw, points: list[Point], width: float, scale: float) -> None:
    """A polyline with round ends and joins."""
    r = width * scale / 2
    scaled = [(x * scale, y * scale) for x, y in points]
    for (x0, y0), (x1, y1) in zip(scaled, scaled[1:]):
        draw.line((x0, y0, x1, y1), fill=FG, width=round(2 * r))
    for x, y in scaled:
        draw.ellipse((x - r, y - r, x + r, y + r), fill=FG)


def render(size: int) -> Image.Image:
    s = size * SS
    scale = s / 32
    ramp = Image.linear_gradient("L").resize((s, s))
    img = Image.composite(Image.new("RGBA", (s, s), (*BOTTOM, 255)), Image.new("RGBA", (s, s), (*TOP, 255)), ramp)

    # The inner highlight: a one-unit ring of faint white, at least a pixel wide.
    ring = max(scale, SS)
    highlight = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    ImageDraw.Draw(highlight).rounded_rectangle(
        (0, 0, s - 1, s - 1), radius=7.5 * scale, outline=(255, 255, 255, 46), width=round(ring)
    )
    img = Image.alpha_composite(img, highlight)

    d = ImageDraw.Draw(img)
    # Heavier strokes when small, so they survive 16px.
    width = 3.1 if size <= 16 else 2.7
    stroke(d, arc_points((9.8, 14.5), (20.6, 10.7), 6.6), width, scale)
    stroke(d, [(17.6, 10.7), (21.4, 11.3), (20.8, 7.4)], width, scale)
    stroke(d, arc_points((22.2, 17.5), (11.4, 21.3), 6.6), width, scale)
    stroke(d, [(14.4, 21.3), (10.6, 20.7), (11.2, 24.6)], width, scale)

    mask = Image.new("L", (s, s), 0)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, s - 1, s - 1), radius=7.5 * scale, fill=255)
    img.putalpha(ImageChops.multiply(img.getchannel("A"), mask))
    return img.resize((size, size), Image.LANCZOS)


if __name__ == "__main__":
    OUT.mkdir(parents=True, exist_ok=True)
    for size in (16, 32, 48, 128):
        render(size).save(OUT / f"{size}.png")
        print(OUT / f"{size}.png")
