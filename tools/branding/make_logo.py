"""Veylith logo generator: one geometry, every format.

Mark: a bold "V" chevron in two coral tones (a folded ribbon) on the app's dark rounded tile,
with a small warm "power LED" dot (the console nod). Wordmark: "VEYLITH" in a geometric stroke font.

Outputs (repo-relative, run from the repo root: `python tools/branding/make_logo.py`):
  assets/logo/veylith-mark.svg, veylith-wordmark.svg, veylith-256.png, veylith-512.png, veylith.ico
  host/assets/veylith.ico (exe + tray icon), host/assets/icon-64.rgba (dashboard window icon, raw RGBA), host/assets/tray-32.png
  client/android-tv/app/src/main/res/drawable/{ic_launcher,banner,logo_mark}.xml
"""
import os
from PIL import Image, ImageDraw

BG = "#0D0F13"
TILE = "#15181E"
CORAL_L = "#FF8A5C"
CORAL_R = "#FF5B57"
LED = "#FFC29A"
TEXT = "#E8EAEF"

# Mark geometry on a 96x96 grid.
TILE_R = 22
STROKE = 13
LEFT = ((27, 28), (48, 70))
RIGHT = ((69, 28), (48, 70))
DOT = (80, 15, 5.5)  # cx, cy, r

# Wordmark: stroke letters in a 32x56 cell, advance 44, stroke 7 (paths in SVG/Android syntax).
LETTERS = {
    "V": "M0,0 L16,56 L32,0",
    "E": "M28,0 H0 V56 H28 M0,28 H22",
    "Y": "M0,0 L16,26 L32,0 M16,26 V56",
    "R": "M0,56 V0 H17 A14,14 0 0 1 17,28 H0 M13,28 L30,56",
    "A": "M0,56 L16,0 L32,56 M6,38 H26",
    "L": "M0,0 V56 H26",
    "I": "M0,0 V56",
    "T": "M0,0 H32 M16,0 V56",
    "H": "M0,0 V56 M28,0 V56 M0,28 H28",
}
WIDTH = {"V": 32, "E": 28, "Y": 32, "R": 30, "A": 32, "L": 26, "I": 0, "T": 32, "H": 28}
WORD = "VEYLITH"
GAP = 13
WSTROKE = 7


def letter_x():
    """Left x of each wordmark letter (proportional: narrow I, L)."""
    xs, x = [], 0
    for ch in WORD:
        xs.append(x)
        x += WIDTH[ch] + GAP
    return xs


WORD_W = letter_x()[-1] + WIDTH[WORD[-1]]


def svg_mark(size=96):
    (lx1, ly1), (lx2, ly2) = LEFT
    (rx1, ry1), (rx2, ry2) = RIGHT
    cx, cy, r = DOT
    return f'''<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="0 0 96 96">
  <rect width="96" height="96" rx="{TILE_R}" fill="{TILE}"/>
  <path d="M{lx1},{ly1} L{lx2},{ly2}" stroke="{CORAL_L}" stroke-width="{STROKE}" stroke-linecap="round" fill="none"/>
  <path d="M{rx1},{ry1} L{rx2},{ry2}" stroke="{CORAL_R}" stroke-width="{STROKE}" stroke-linecap="round" fill="none"/>
  <circle cx="{cx}" cy="{cy}" r="{r}" fill="{LED}"/>
</svg>
'''


def svg_wordmark():
    w = 96 + 24 + WORD_W + 8
    parts = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="96" viewBox="0 0 {w} 96">',
             svg_mark().split("\n", 1)[1].rsplit("</svg>", 1)[0]]
    for ch, lx in zip(WORD, letter_x()):
        x = 96 + 24 + lx
        parts.append(f'  <path transform="translate({x},20)" d="{LETTERS[ch]}" stroke="{TEXT}" stroke-width="{WSTROKE}" '
                     f'stroke-linecap="round" stroke-linejoin="round" fill="none"/>')
    parts.append("</svg>\n")
    return "\n".join(parts)


def render_mark(px):
    """Anti-aliased PNG of the mark (4x supersampling)."""
    ss = 4
    s = px * ss / 96.0
    img = Image.new("RGBA", (px * ss, px * ss), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle([0, 0, px * ss - 1, px * ss - 1], radius=TILE_R * s, fill=TILE)

    def stroke(a, b, color):
        w = STROKE * s
        d.line([a[0] * s, a[1] * s, b[0] * s, b[1] * s], fill=color, width=int(round(w)))
        for (x, y) in (a, b):
            d.ellipse([x * s - w / 2, y * s - w / 2, x * s + w / 2, y * s + w / 2], fill=color)

    stroke(*LEFT, CORAL_L)
    stroke(*RIGHT, CORAL_R)
    cx, cy, r = DOT
    d.ellipse([(cx - r) * s, (cy - r) * s, (cx + r) * s, (cy + r) * s], fill=LED)
    return img.resize((px, px), Image.LANCZOS)


def android_mark_paths(prefix="    "):
    (lx1, ly1), (lx2, ly2) = LEFT
    (rx1, ry1), (rx2, ry2) = RIGHT
    cx, cy, r = DOT
    return (f'{prefix}<path android:strokeColor="{CORAL_L}" android:strokeWidth="{STROKE}" android:strokeLineCap="round"\n'
            f'{prefix}    android:pathData="M{lx1},{ly1} L{lx2},{ly2}" />\n'
            f'{prefix}<path android:strokeColor="{CORAL_R}" android:strokeWidth="{STROKE}" android:strokeLineCap="round"\n'
            f'{prefix}    android:pathData="M{rx1},{ry1} L{rx2},{ry2}" />\n'
            f'{prefix}<path android:fillColor="{LED}"\n'
            f'{prefix}    android:pathData="M{cx - r},{cy} a{r},{r} 0 1,0 {2 * r},0 a{r},{r} 0 1,0 {-2 * r},0" />\n')


def tile_path(w, h, r):
    return f"M{r},0 H{w - r} A{r},{r} 0 0 1 {w},{r} V{h - r} A{r},{r} 0 0 1 {w - r},{h} H{r} A{r},{r} 0 0 1 0,{h - r} V{r} A{r},{r} 0 0 1 {r},0 Z"


def android_icon():
    return f'''<?xml version="1.0" encoding="utf-8"?>
<!-- Veylith mark (tools/branding/make_logo.py). -->
<vector xmlns:android="http://schemas.android.com/apk/res/android"
    android:width="96dp" android:height="96dp" android:viewportWidth="96" android:viewportHeight="96">
    <path android:fillColor="{TILE}" android:pathData="{tile_path(96, 96, TILE_R)}" />
{android_mark_paths()}</vector>
'''


def android_mark_only():
    """The mark without its tile (for in-app badges on dark backgrounds)."""
    return f'''<?xml version="1.0" encoding="utf-8"?>
<!-- Veylith mark without tile (tools/branding/make_logo.py). -->
<vector xmlns:android="http://schemas.android.com/apk/res/android"
    android:width="96dp" android:height="96dp" android:viewportWidth="96" android:viewportHeight="96">
{android_mark_paths()}</vector>
'''


BANNER_SCALE = round(180 / WORD_W, 3)


def android_banner():
    # 320x180 TV banner: dark background, mark at left, wordmark to its right.
    letters = []
    for ch, lx in zip(WORD, letter_x()):
        letters.append(
            f'        <path android:strokeColor="{TEXT}" android:strokeWidth="{WSTROKE}" android:strokeLineCap="round"\n'
            f'            android:strokeLineJoin="round" android:pathData="{" ".join(_offset(LETTERS[ch], lx))}" />')
    return f'''<?xml version="1.0" encoding="utf-8"?>
<!-- Veylith TV banner (tools/branding/make_logo.py). -->
<vector xmlns:android="http://schemas.android.com/apk/res/android"
    android:width="320dp" android:height="180dp" android:viewportWidth="320" android:viewportHeight="180">
    <path android:fillColor="{BG}" android:pathData="M0,0h320v180h-320z" />
    <group android:translateX="20" android:translateY="44" android:scaleX="0.95" android:scaleY="0.95">
        <path android:fillColor="{TILE}" android:pathData="{tile_path(96, 96, TILE_R)}" />
{android_mark_paths("        ")}    </group>
    <group android:translateX="124" android:translateY="{90 - 28 * BANNER_SCALE:g}" android:scaleX="{BANNER_SCALE:g}" android:scaleY="{BANNER_SCALE:g}">
{chr(10).join(letters)}
    </group>
</vector>
'''


def _offset(path, dx):
    """Shifts absolute x coordinates of a letter path (M/L/H/A end point) by dx."""
    out, toks, i = [], path.replace(",", " , ").split(), 0
    cmd = None
    nums = []
    # Simple tokenizer for the letter subset: M x,y  L x,y  H x  V y  A rx,ry rot large sweep x,y
    import re
    for m in re.finditer(r"([MLHVA])([^MLHVA]*)", path):
        c, args = m.group(1), [a for a in re.split(r"[ ,]+", m.group(2).strip()) if a]
        a = [float(v) for v in args]
        if c in "ML":
            a = [a[0] + dx, a[1]]
        elif c == "H":
            a = [a[0] + dx]
        elif c == "A":
            a = a[:5] + [a[5] + dx, a[6]]
        out.append(c + ",".join(f"{v:g}" for v in a))
    return out


def main():
    os.makedirs("assets/logo", exist_ok=True)
    os.makedirs("host/assets", exist_ok=True)
    open("assets/logo/veylith-mark.svg", "w").write(svg_mark())
    open("assets/logo/veylith-wordmark.svg", "w").write(svg_wordmark())
    render_mark(256).save("assets/logo/veylith-256.png")
    render_mark(512).save("assets/logo/veylith-512.png")
    sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
    big = render_mark(256)
    big.save("assets/logo/veylith.ico", sizes=[(s, s) for s in sizes])
    big.save("host/assets/veylith.ico", sizes=[(s, s) for s in sizes])
    open("host/assets/icon-64.rgba", "wb").write(render_mark(64).tobytes())
    render_mark(32).save("host/assets/tray-32.png")
    res = "client/android-tv/app/src/main/res/drawable"
    open(f"{res}/ic_launcher.xml", "w", newline="\n").write(android_icon())
    open(f"{res}/banner.xml", "w", newline="\n").write(android_banner())
    open(f"{res}/logo_mark.xml", "w", newline="\n").write(android_mark_only())
    print("logo files written")


if __name__ == "__main__":
    main()
