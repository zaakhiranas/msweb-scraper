#!/usr/bin/env python3
"""Draw the app icon (rounded navy tile + document + download badge).

Run from the repo root:  python3 scripts/make-icon.py
Writes assets/icon-*.png and assets/icon.ico. Needs Pillow.
"""
from PIL import Image, ImageDraw, ImageFilter

S = 1024          # master canvas, downscaled for every size
R = 220           # corner radius of the tile

NAVY = (11, 34, 58)
TEAL = (23, 96, 128)
ACCENT = (46, 168, 199)
PAPER = (255, 255, 255)
LINE = (176, 198, 216)
FOLD = (214, 228, 240)


def vertical_gradient(size, top, bottom):
    img = Image.new("RGB", (1, size[1]))
    d = ImageDraw.Draw(img)
    for y in range(size[1]):
        t = y / max(1, size[1] - 1)
        d.point((0, y), tuple(round(top[i] + (bottom[i] - top[i]) * t) for i in range(3)))
    return img.resize(size, Image.BILINEAR)


def rounded_mask(size, radius):
    m = Image.new("L", size, 0)
    ImageDraw.Draw(m).rounded_rectangle([0, 0, size[0] - 1, size[1] - 1], radius=radius, fill=255)
    return m


def build():
    icon = vertical_gradient((S, S), NAVY, TEAL).convert("RGBA")
    icon.putalpha(rounded_mask((S, S), R))
    d = ImageDraw.Draw(icon)

    # soft inner glow at the top for depth
    glow = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    ImageDraw.Draw(glow).ellipse([-S * 0.25, -S * 0.75, S * 1.25, S * 0.45], fill=(255, 255, 255, 26))
    icon = Image.alpha_composite(icon, Image.composite(glow, Image.new("RGBA", (S, S), (0, 0, 0, 0)), rounded_mask((S, S), R)))
    d = ImageDraw.Draw(icon)

    # document sheet
    x0, y0, x1, y1 = 292, 208, 690, 760
    d.rounded_rectangle([x0, y0, x1, y1], radius=34, fill=PAPER)
    # folded corner
    fold = 96
    d.polygon([(x1 - fold, y0), (x1, y0 + fold), (x1 - fold, y0 + fold)], fill=FOLD)
    # text lines
    for i, w in enumerate([250, 250, 170, 210]):
        y = y0 + 168 + i * 78
        d.rounded_rectangle([x0 + 56, y, x0 + 56 + w, y + 26], radius=13, fill=LINE)

    # download badge, bottom-right, sits over the sheet
    cx, cy, br = 706, 706, 168
    d.ellipse([cx - br - 18, cy - br - 18, cx + br + 18, cy + br + 18], fill=(11, 34, 58))
    d.ellipse([cx - br, cy - br, cx + br, cy + br], fill=ACCENT)
    # arrow inside the badge
    stem_w, stem_h = 46, 128
    d.rounded_rectangle([cx - stem_w // 2, cy - 108, cx + stem_w // 2, cy + 18], radius=23, fill=PAPER)
    d.polygon([(cx - 88, cy + 8), (cx + 88, cy + 8), (cx, cy + 108)], fill=PAPER)

    icon.save("assets/icon-1024.png")
    for px in (512, 256, 128, 64, 48, 32, 16):
        icon.resize((px, px), Image.LANCZOS).save(f"assets/icon-{px}.png")

    # Windows .ico: multi-size, 256 stays PNG-compressed inside the container
    sizes = [(256, 256), (128, 128), (64, 64), (48, 48), (32, 32), (24, 24), (16, 16)]
    icon.resize((256, 256), Image.LANCZOS).save("assets/icon.ico", sizes=sizes)


if __name__ == "__main__":
    build()
    print("wrote assets/icon-*.png and assets/icon.ico")
