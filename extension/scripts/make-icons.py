"""Renders the extension icon (two sync arrows on a rounded square) into public/icon/.

    python3 scripts/make-icons.py
"""

import math
from pathlib import Path

from PIL import Image, ImageDraw

OUT = Path(__file__).resolve().parent.parent / "public" / "icon"
BG = (47, 111, 219, 255)
FG = (255, 255, 255, 255)
SS = 8  # supersampling factor for smooth edges


def arrow_arc(draw: ImageDraw.ImageDraw, c: float, r: float, start: float, end: float, w: float) -> None:
    box = (c - r, c - r, c + r, c + r)
    draw.arc(box, start, end, fill=FG, width=int(w))
    # Arrowhead: base across the stroke at the arc's end, point ahead along the
    # direction of travel (angles grow clockwise on screen).
    a = math.radians(end)
    base = (c + r * math.cos(a), c + r * math.sin(a))
    radial = (math.cos(a), math.sin(a))
    tangent = (-math.sin(a), math.cos(a))
    half, length = w * 1.25, w * 1.6
    left = (base[0] + half * radial[0], base[1] + half * radial[1])
    right = (base[0] - half * radial[0], base[1] - half * radial[1])
    point = (base[0] + length * tangent[0], base[1] + length * tangent[1])
    draw.polygon([left, point, right], fill=FG)


def render(size: int) -> Image.Image:
    s = size * SS
    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle((0, 0, s - 1, s - 1), radius=s * 0.22, fill=BG)
    c, r, w = s / 2, s * 0.26, s * 0.085
    arrow_arc(d, c, r, 195, 310, w)
    arrow_arc(d, c, r, 15, 130, w)
    return img.resize((size, size), Image.LANCZOS)


if __name__ == "__main__":
    OUT.mkdir(parents=True, exist_ok=True)
    for size in (16, 32, 48, 128):
        render(size).save(OUT / f"{size}.png")
        print(OUT / f"{size}.png")
