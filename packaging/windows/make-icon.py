"""Generate the Crossover Windows icon (.ico) from the vector design.

Replicates the geometry of crossover-ui/packaging/crossover-ui.svg
(dark rounded square, two screens, two teal arrows crossing between
them) at high resolution with Pillow, then downscales into a
multi-size .ico.

Usage: python make-icon.py crossover.ico
Requires: pillow  (pip install pillow)
"""

import sys
from pathlib import Path

from PIL import Image, ImageDraw

# SVG viewBox is 128x128; draw at 4x and antialias down.
S = 4
W = 128 * S

BG = (0x16, 0x16, 0x1A, 255)
BG_EDGE = (0x26, 0x26, 0x2E, 255)
SCREEN = (0x0D, 0x0D, 0x0F, 255)
SCREEN_EDGE = (0x8A, 0x8A, 0x93, 255)
ARROW = (0x00, 0xC8, 0xA0, 255)


def s(v: float) -> float:
    """Scale an SVG coordinate."""
    return v * S


def line(draw: ImageDraw.ImageDraw, pts, width: float, color) -> None:
    """A polyline with round caps and joins (SVG stroke-linecap/linejoin)."""
    xy = [(s(x), s(y)) for x, y in pts]
    draw.line(xy, fill=color, width=int(width), joint="curve")
    r = width / 2
    for px, py in (xy[0], xy[-1]):
        draw.ellipse(
            (px - r, py - r, px + r, py + r), fill=color
        )


def main() -> None:
    out = sys.argv[1] if len(sys.argv) > 1 else "crossover.ico"
    img = Image.new("RGBA", (W, W), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)

    # rounded background plate + subtle edge
    d.rounded_rectangle(
        (s(4), s(4), s(124), s(124)), radius=s(24), fill=BG, outline=BG_EDGE, width=s(2)
    )

    # the two screens
    d.rounded_rectangle(
        (s(14), s(40), s(40), s(88)), radius=s(4), fill=SCREEN, outline=SCREEN_EDGE, width=s(2)
    )
    d.rounded_rectangle(
        (s(88), s(40), s(114), s(88)), radius=s(4), fill=SCREEN, outline=SCREEN_EDGE, width=s(2)
    )

    # crossing arrows (X) between the screens
    line(d, [(46, 74), (82, 54)], s(7), ARROW)
    line(d, [(46, 54), (82, 74)], s(7), ARROW)

    # arrowheads: short bent strokes at each end (from the SVG paths)
    line(d, [(74, 46), (84, 54), (72, 60)], s(7), ARROW)
    line(d, [(54, 82), (44, 74), (56, 68)], s(7), ARROW)

    img.save(out, sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])
    app_icon = Path(__file__).resolve().parents[2] / "crossover-ui/assets/crossover.png"
    img.resize((64, 64), Image.Resampling.LANCZOS).save(app_icon)
    print(f"wrote {out} and {app_icon}")


if __name__ == "__main__":
    main()
