#!/usr/bin/env python3
"""afactory brand assets, derived from the four source SVGs in logo/source/.

The source files are the design (CorelDRAW exports, kept verbatim). Everything
else in brand/ is generated from them by this script, so a change to the design
is a change to logo/source/ followed by `python3 brand/gen.py`.

Derived files:
  logo/wordmark.svg            letters in currentColor, workers in brand colour (inline use)
  logo/wordmark-on-dark.svg    letters in paper, for <img> on an ink ground (README, OG)
  logo/wordmark-on-light.svg   letters in ink, for <img> on a paper ground
  logo/wordmark-mono.svg       letters currentColor, workers grey, eyes ink (one-colour print)
  logo/wordmark-one-ink.svg    everything currentColor, eyes cut out (stamps, etching)
  worker/worker-{pink,green,blue}.svg   one worker, cropped, exact vector
  worker/worker.svg            body currentColor, eyes ink (tintable)
  worker/worker-{pink,green,blue}.png   202 px rasters
  mark/mark-{pink,green,blue}.svg       the 16-cell pixel worker: favicons, app icons
  mark/mark.svg                = mark-pink.svg
  mark/mark-tile.svg           pink worker on an ink tile (opaque icon contexts)
  mark/favicon-{16,32,180,512}.png
  banner/banner-{dark,light}.svg        1200x380, accessible README banners
  banner/social-preview.{svg,png}       1280x640, GitHub social preview
  banner/og.{svg,png}                   1200x630, website Open Graph card
  ascii.txt                    the ASCII worker and wordmark for terminals

Needs `rsvg-convert` (librsvg with Fontconfig backend), `fc-match` (fontconfig),
and Python 3 standard library only — no Pillow or system-installed fonts are
required. All PNG rasterisation runs at 96 DPI under an isolated Fontconfig
environment (`PANGOCAIRO_BACKEND=fc`, hinting off, `rgba=none`) pinned to
`fonts/FiraCode-VF.ttf` (SHA-256 verified, empirically probed before rendering).
Pass `--banners-only` to regenerate only `brand/banner/*`.
"""

from __future__ import annotations

import argparse
import hashlib
import html
import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

HERE = Path(__file__).parent
SRC = HERE / "logo" / "source"
FONTS = HERE / "fonts"
PINNED_FONT_NAME = "FiraCode-VF.ttf"
PINNED_FONT_SHA256 = "04149681350f161aca538858b88d17443c586cacca83c165939a13423fe91a26"

# ---- palette: the seven colours the logo files use ---------------------------
INK = "#0F0F0F"
PAPER = "#F6EDE4"
WHITE = "#FFFFFF"
BLUE = "#5195F5"
PINK = "#EE366A"
GREEN = "#36EEA8"
GREY = "#999999"

WORKERS = {"pink": PINK, "green": GREEN, "blue": BLUE}
TAGLINE = "Write autonomous multi-agent workflows in AFL"
LEAD_LINE_1 = "Write autonomous multi-agent workflows in AFL."
LEAD_LINE_2 = "AFactory runs them on your machine or across workers,"
LEAD_LINE_3 = "keeps their state and asks for approval when required."
MONO = "'Fira Code', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace"


# ---- reading the source ----------------------------------------------------
def read_source(name: str) -> tuple[str, list[tuple[str, str, str]]]:
    """viewBox and the (tag, fill, geometry) list of one source SVG."""
    text = (SRC / name).read_text()
    viewbox = re.search(r'viewBox="([^"]+)"', text).group(1)
    classes = {
        m.group(1): m.group(2).lower()
        for m in re.finditer(r"\.(fil\d+)\s*\{fill:([^}]+)\}", text)
    }
    elements = []
    for m in re.finditer(r'<(path|polygon) class="(fil\d+)" (?:d|points)="([^"]+)"', text):
        tag, cls, geom = m.groups()
        elements.append((tag, classes[cls], geom.strip()))
    return viewbox, elements


def element(tag: str, geom: str, fill: str, extra: str = "") -> str:
    attr = "d" if tag == "path" else "points"
    return f'<{tag} {attr}="{geom}" fill="{fill}"{extra}/>'


def bbox(tag: str, geom: str) -> tuple[float, float, float, float]:
    """Axis-aligned box of an absolute polygon or an M/m/L/l/z path (the only kinds here)."""
    xs, ys = [], []
    if tag == "polygon":
        for pair in geom.split():
            x, y = pair.split(",")
            xs.append(float(x))
            ys.append(float(y))
        return min(xs), min(ys), max(xs), max(ys)
    x = y = sx = sy = 0.0
    for cmd, args in re.findall(r"([MmLlZz])([^MmLlZz]*)", geom):
        if cmd in "Zz":
            x, y = sx, sy
            continue
        nums = [float(v) for v in args.replace(",", " ").split()]
        for i in range(0, len(nums), 2):
            dx, dy = nums[i], nums[i + 1]
            absolute = cmd in "ML"
            x, y = (dx, dy) if absolute else (x + dx, y + dy)
            if cmd in "Mm" and i == 0:
                sx, sy = x, y
            xs.append(x)
            ys.append(y)
    return min(xs), min(ys), max(xs), max(ys)


def classify(elements):
    """Split a colour source into letters, worker bodies (by colour) and eyes."""
    letters, bodies, eyes = [], {}, []
    for tag, fill, geom in elements:
        f = fill.upper()
        if f in {"BLACK", "#000000"}:
            eyes.append((tag, geom))
        elif f in {BLUE, PINK, GREEN, GREY}:
            bodies[{BLUE: "blue", PINK: "pink", GREEN: "green", GREY: "grey"}[f]] = (tag, geom)
        else:
            letters.append((tag, geom))
    return letters, bodies, eyes


def eyes_of(body_box, eyes):
    """The eye path that sits inside a body's box."""
    x0, y0, x1, y1 = body_box
    for tag, geom in eyes:
        ex0, ey0, ex1, ey1 = bbox(tag, geom)
        if x0 <= ex0 and ex1 <= x1 and y0 <= ey0 and ey1 <= y1:
            return tag, geom
    raise ValueError("no eyes inside body")


def svg(width, height, viewbox, body, title, extra_attrs=""):
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
        f'viewBox="{viewbox}"{extra_attrs}>\n  <title>{html.escape(title)}</title>\n{body}\n</svg>\n'
    )


def accessible_svg(width, height, viewbox, body, slug, title, desc):
    title_id = f"{slug}-title"
    desc_id = f"{slug}-desc"
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
        f'viewBox="{viewbox}" role="img" aria-labelledby="{title_id} {desc_id}">\n'
        f'  <title id="{title_id}">{html.escape(title)}</title>\n'
        f'  <desc id="{desc_id}">{html.escape(desc)}</desc>\n'
        f'{body}\n'
        f'</svg>\n'
    )


def num(v: float) -> str:
    return f"{v:.2f}".rstrip("0").rstrip(".")


# ---- wordmarks -------------------------------------------------------------
def wordmarks(out: Path):
    viewbox, elements = read_source("afactory_logo_white_color.svg")
    letters, bodies, eyes = classify(elements)
    vw, vh = (float(v) for v in viewbox.split()[2:])
    ratio = vh / vw
    w = 780
    h = round(w * ratio, 2)

    def letters_svg(fill):
        return "\n".join(f"  {element(t, g, fill)}" for t, g in letters)

    def workers_svg(colour_of):
        parts = []
        for name, (t, g) in bodies.items():
            parts.append(f"  {element(t, g, colour_of(name))}")
        for t, g in eyes:
            parts.append(f"  {element(t, g, INK)}")
        return "\n".join(parts)

    brand = lambda n: WORKERS[n]
    files = {
        "wordmark.svg": (letters_svg("currentColor"), workers_svg(brand)),
        "wordmark-on-dark.svg": (letters_svg(PAPER), workers_svg(brand)),
        "wordmark-on-light.svg": (letters_svg(INK), workers_svg(brand)),
        "wordmark-mono.svg": (letters_svg("currentColor"), workers_svg(lambda n: GREY)),
    }
    for name, (lt, wk) in files.items():
        (out / name).write_text(svg(w, h, viewbox, f"{lt}\n{wk}", "afactory"))

    # one ink: letters and bodies in currentColor, the eyes cut out through a mask
    mask = [f'  <mask id="eyes"><rect x="0" y="0" width="{vw}" height="{vh}" fill="white"/>']
    mask += [f"    {element(t, g, 'black')}" for t, g in eyes]
    mask.append("  </mask>")
    body = "\n".join(mask)
    body += f'\n  <g mask="url(#eyes)">\n{letters_svg("currentColor")}\n'
    body += "\n".join(f"    {element(t, g, 'currentColor')}" for t, g in bodies.values())
    body += "\n  </g>"
    (out / "wordmark-one-ink.svg").write_text(svg(w, h, viewbox, body, "afactory"))
    return viewbox, letters, bodies, eyes


# ---- workers ---------------------------------------------------------------
def workers(out: Path, bodies, eyes):
    boxes = {}
    for name, (t, g) in bodies.items():
        x0, y0, x1, y1 = bbox(t, g)
        et, eg = eyes_of((x0, y0, x1, y1), eyes)
        w, h = x1 - x0, y1 - y0
        pad = w * 0.02
        viewbox = f"{num(x0 - pad)} {num(y0 - pad)} {num(w + 2 * pad)} {num(h + 2 * pad)}"
        boxes[name] = (x0, y0, x1, y1, et, eg)
        px_w = 202
        px_h = round(px_w * (h + 2 * pad) / (w + 2 * pad), 2)
        body = f"  {element(t, g, WORKERS[name])}\n  {element(et, eg, INK)}"
        (out / f"worker-{name}.svg").write_text(svg(px_w, px_h, viewbox, body, f"afactory worker, {name}"))
        if name == "pink":
            tint = f"  {element(t, g, 'currentColor')}\n  {element(et, eg, INK)}"
            (out / "worker.svg").write_text(svg(px_w, px_h, viewbox, tint, "afactory worker"))
    return boxes


# ---- the pixel mark (16-cell grid) -----------------------------------------
# Proportions from the vector worker: base 1.30x body, chimney 1/3 body, eyes 1/4 body,
# body 1.28:1, eye rows top 34% / eye 51% / bottom 15%.
MARK_ROWS = [
    "................",
    "................",
    "......XXXX......",
    "......XXXX......",
    "..XXXXXXXXXXXX..",
    "..XXXXXXXXXXXX..",
    "..XXXXXXXXXXXX..",
    "..XEEEXXXXEEEX..",
    "..XEEEXXXXEEEX..",
    "..XEEEXXXXEEEX..",
    "..XEEEXXXXEEEX..",
    "..XEEEXXXXEEEX..",
    "..XXXXXXXXXXXX..",
    "XXXXXXXXXXXXXXXX",
    "XXXXXXXXXXXXXXXX",
    "................",
]


def rects(rows, colours, ox=0, oy=0):
    """Horizontal runs of one colour become one rect each."""
    out = []
    for r, row in enumerate(rows):
        c = 0
        while c < len(row):
            ch = row[c]
            if ch not in colours:
                c += 1
                continue
            start = c
            while c < len(row) and row[c] == ch:
                c += 1
            out.append(
                f'  <rect x="{ox + start}" y="{oy + r}" width="{c - start}" height="1" fill="{colours[ch]}"/>'
            )
    return "\n".join(out)


def marks(out: Path):
    crisp = ' shape-rendering="crispEdges"'
    for name, colour in WORKERS.items():
        body = rects(MARK_ROWS, {"X": colour, "E": INK})
        (out / f"mark-{name}.svg").write_text(svg(16, 16, "0 0 16 16", body, "afactory", crisp))
    shutil.copy(out / "mark-pink.svg", out / "mark.svg")
    tile = (
        f'  <rect x="0" y="0" width="16" height="16" rx="3" fill="{INK}"/>\n'
        + rects(MARK_ROWS, {"X": PINK, "E": INK})
    )
    (out / "mark-tile.svg").write_text(svg(16, 16, "0 0 16 16", tile, "afactory", crisp))


# ---- banner ------------------------------------------------------------------
def wordmark_group(letters, bodies, eyes, letter_fill: str, x: float, y: float, scale: float) -> list[str]:
    parts = [f'  <g transform="translate({num(x)} {num(y)}) scale({scale:.6f})" aria-hidden="true">']
    parts += [f"    {element(t, g, letter_fill)}" for t, g in letters]
    parts += [f"    {element(t, g, WORKERS[n])}" for n, (t, g) in bodies.items()]
    parts += [f"    {element(t, g, INK)}" for t, g in eyes]
    parts.append("  </g>")
    return parts


def chip(x: float, y: float, w: float, h: float, fill: str, label: str) -> list[str]:
    cx = x + w / 2
    cy = y + h / 2 + 4.5
    return [
        f'  <rect x="{num(x)}" y="{num(y)}" width="{num(w)}" height="{num(h)}" rx="4" fill="{fill}"/>',
        f'  <text x="{num(cx)}" y="{num(cy)}" text-anchor="middle" font-family="{MONO}" '
        f'font-size="13" font-weight="600" fill="{INK}">{html.escape(label)}</text>',
    ]


def banners(out: Path, viewbox, letters, bodies, eyes):
    vw, vh = (float(v) for v in viewbox.split()[2:])
    W, H = 1200, 380
    mark_w = 720
    scale = mark_w / vw
    x = (W - mark_w) / 2
    y = 40
    themes = (
        ("dark", INK, "#181818", "#393735", PAPER, "#C3BCB5", "#9E9993", "dark"),
        ("light", PAPER, "#EDE4DB", "#CCC5BE", INK, "#42403E", "#676360", "light"),
    )
    for theme, bg, surface, border, text_col, text2_col, muted_col, theme_label in themes:
        parts = [f'  <rect width="{W}" height="{H}" fill="{bg}"/>']
        parts += wordmark_group(letters, bodies, eyes, text_col, x, y, scale)
        parts.append(
            f'  <text x="{W / 2}" y="216" text-anchor="middle" font-family="{MONO}" '
            f'font-size="22" font-weight="500" fill="{text2_col}">{html.escape(TAGLINE)}</text>'
        )

        # Left workflow card: Review a PR
        parts.append(
            f'  <rect x="72" y="248" width="516" height="96" rx="8" fill="{surface}" '
            f'stroke="{border}" stroke-width="1"/>'
        )
        parts += chip(92, 266, 128, 26, BLUE, "REVIEW A PR")
        parts.append(
            f'  <text x="568" y="284" text-anchor="end" font-family="{MONO}" '
            f'font-size="13" fill="{muted_col}">read-only · no auto-post</text>'
        )
        parts.append(
            f'  <text x="92" y="324" font-family="{MONO}" font-size="15" font-weight="500" '
            f'fill="{text_col}">{html.escape("pinned diff -> parallel review -> summary")}</text>'
        )

        # Right workflow card: Fix a GitHub issue -> PR
        parts.append(
            f'  <rect x="612" y="248" width="516" height="96" rx="8" fill="{surface}" '
            f'stroke="{border}" stroke-width="1"/>'
        )
        parts += chip(632, 266, 122, 26, GREEN, "ISSUE -> PR")
        parts += chip(764, 266, 96, 26, PINK, "APPROVAL")
        parts.append(
            f'  <text x="1108" y="284" text-anchor="end" font-family="{MONO}" '
            f'font-size="13" fill="{muted_col}">pre-PR checks · no merge</text>'
        )
        parts.append(
            f'  <text x="632" y="324" font-family="{MONO}" font-size="15" font-weight="500" '
            f'fill="{text_col}">{html.escape("patch -> checks & review -> decide -> open PR")}</text>'
        )

        title = f"AFactory and AFL — {TAGLINE}"
        desc = (
            f"AFactory wordmark with three pixel workers (pink, green, and blue) on a {theme_label} "
            f"background, paired with AFL positioning and two everyday developer workflows: "
            f"Review a PR (pinned diff, parallel review, structured blocker count and summary; "
            f"read-only and no auto-post by default) and Issue to PR (patch, pre-publication checks "
            f"and review, explicit human approval, and opening a PR with no automatic merge)."
        )
        (out / f"banner-{theme}.svg").write_text(
            accessible_svg(W, H, f"0 0 {W} {H}", "\n".join(parts), f"afactory-banner-{theme}", title, desc)
        )


def verify_pinned_font() -> Path:
    """Verify the vendored Fira Code variable font matches its pinned SHA-256."""
    font_path = (FONTS / PINNED_FONT_NAME).resolve()
    if not font_path.is_file():
        raise RuntimeError(f"missing pinned font: {font_path}")
    actual = hashlib.sha256(font_path.read_bytes()).hexdigest()
    if actual != PINNED_FONT_SHA256:
        raise RuntimeError(
            f"pinned font digest mismatch for {font_path}: expected {PINNED_FONT_SHA256}, got {actual}"
        )
    return font_path


def build_fontconfig_env(tmp_dir: Path, font_dir: Path) -> dict[str, str]:
    """Build a hermetically isolated Fontconfig environment pointing only at `font_dir`."""
    fc_cache = tmp_dir / "fc-cache"
    empty_home = tmp_dir / "home"
    for d in (fc_cache, empty_home, tmp_dir / "config", tmp_dir / "data", tmp_dir / "cache"):
        d.mkdir(parents=True, exist_ok=True)

    aliases = "\n".join(
        f"  <alias><family>{fam}</family><prefer><family>Fira Code</family></prefer></alias>"
        for fam in ("monospace", "ui-monospace", "SFMono-Regular", "Menlo", "Consolas")
    )
    fc_conf = tmp_dir / "fonts.conf"
    fc_conf.write_text(
        '<?xml version="1.0"?>\n'
        '<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">\n'
        "<fontconfig>\n"
        f"  <dir>{html.escape(str(font_dir))}</dir>\n"
        f"  <cachedir>{html.escape(str(fc_cache))}</cachedir>\n"
        '  <match target="font">\n'
        '    <edit name="hinting" mode="assign"><bool>false</bool></edit>\n'
        '    <edit name="autohint" mode="assign"><bool>false</bool></edit>\n'
        '    <edit name="antialias" mode="assign"><bool>true</bool></edit>\n'
        '    <edit name="rgba" mode="assign"><const>none</const></edit>\n'
        "  </match>\n"
        f"{aliases}\n"
        "</fontconfig>\n"
    )

    return {
        "PATH": os.environ.get("PATH", ""),
        "LC_ALL": "C",
        "HOME": str(empty_home),
        "XDG_CONFIG_HOME": str(tmp_dir / "config"),
        "XDG_DATA_HOME": str(tmp_dir / "data"),
        "XDG_CACHE_HOME": str(tmp_dir / "cache"),
        "PANGOCAIRO_BACKEND": "fc",
        "FONTCONFIG_FILE": str(fc_conf),
        "FONTCONFIG_PATH": str(tmp_dir),
    }


def probe_rsvg_fontconfig(tmp_dir: Path, pinned_env: dict[str, str]) -> None:
    """Empirically verify `rsvg-convert` honours PANGOCAIRO_BACKEND=fc + FONTCONFIG_FILE."""
    probe_dir = tmp_dir / "fc-probe"
    empty_fonts = probe_dir / "empty-fonts"
    empty_fonts.mkdir(parents=True, exist_ok=True)
    probe_svg = probe_dir / "probe.svg"
    probe_svg.write_text(
        '<svg xmlns="http://www.w3.org/2000/svg" width="160" height="40" viewBox="0 0 160 40">\n'
        '  <rect width="160" height="40" fill="#0F0F0F"/>\n'
        '  <text x="8" y="28" font-family="\'Fira Code\', monospace" font-size="20" '
        'font-weight="600" fill="#F6EDE4">AF -&gt; 01</text>\n'
        "</svg>\n"
    )

    def run_probe(label: str, env: dict[str, str], out_png: Path) -> bytes:
        res = subprocess.run(
            [
                "rsvg-convert",
                "--dpi-x=96",
                "--dpi-y=96",
                "-w",
                "160",
                "-h",
                "40",
                str(probe_svg),
                "-o",
                str(out_png),
            ],
            env=env,
            capture_output=True,
            text=True,
        )
        if res.returncode != 0:
            detail = (res.stderr or res.stdout).strip()
            raise RuntimeError(
                f"rsvg-convert failed during {label} capability probe (exit {res.returncode})"
                + (f": {detail}" if detail else "")
            )
        if not out_png.is_file() or out_png.stat().st_size == 0:
            raise RuntimeError(
                f"rsvg-convert exited 0 without producing a non-empty PNG for {label} capability probe"
            )
        return out_png.read_bytes()

    pinned_bytes = run_probe("pinned-font", pinned_env, probe_dir / "pinned.png")
    empty_env = build_fontconfig_env(probe_dir / "empty-env", empty_fonts)
    empty_bytes = run_probe("empty-font", empty_env, probe_dir / "empty.png")
    if pinned_bytes == empty_bytes:
        raise RuntimeError(
            "rsvg-convert ignored PANGOCAIRO_BACKEND=fc / FONTCONFIG_FILE "
            "(identical probe output with pinned vs empty font directory); "
            "ensure librsvg is built with Fontconfig support"
        )


def pinned_font_env(tmp_dir: Path) -> dict[str, str]:
    """Build and empirically verify an isolated Fontconfig environment for the pinned font."""
    font_path = verify_pinned_font()
    path_env = os.environ.get("PATH", "")
    if not shutil.which("rsvg-convert", path=path_env):
        raise RuntimeError(
            "missing required tool `rsvg-convert` (install librsvg: "
            "`brew install librsvg fontconfig` on macOS, `sudo apt install librsvg2-bin fontconfig` on Debian/Ubuntu)"
        )
    subprocess.run(["rsvg-convert", "--version"], check=True, capture_output=True, text=True)

    if not shutil.which("fc-match", path=path_env):
        raise RuntimeError(
            "missing required tool `fc-match` (install fontconfig: "
            "`brew install fontconfig` on macOS, `sudo apt install fontconfig` on Debian/Ubuntu)"
        )

    env = build_fontconfig_env(tmp_dir, font_path.parent)

    for query in (
        "Fira Code:weight=regular",
        "Fira Code:weight=medium",
        "Fira Code:weight=semibold",
        "monospace",
    ):
        res = subprocess.run(
            ["fc-match", "--format=%{file}\n", query],
            check=True,
            capture_output=True,
            text=True,
            env=env,
        )
        matched_raw = res.stdout.strip()
        if not matched_raw:
            raise RuntimeError(f"isolated fontconfig returned no font for {query!r}")
        matched = Path(matched_raw).resolve()
        if matched != font_path:
            raise RuntimeError(
                f"isolated fontconfig resolved {query!r} to {matched}, expected {font_path}"
            )

    probe_rsvg_fontconfig(tmp_dir, env)
    return env


def social_card(out: Path, stem: str, W: int, H: int, viewbox, letters, bodies, eyes, font_env: dict[str, str]):
    """Generate a tailored accessible dark SVG card and rasterize it with the pinned font."""
    vw, _vh = (float(v) for v in viewbox.split()[2:])
    surface = "#181818"
    line = "#2B2A29"
    border = "#393735"
    text2 = "#C3BCB5"
    muted = "#9E9993"

    mark_w = 700 if W >= 1280 else 660
    scale = mark_w / vw
    mx = (W - mark_w) / 2
    my = 48 if H >= 640 else 44

    margin = 76 if W >= 1280 else 56
    gap = 32 if W >= 1280 else 28
    card_w = (W - 2 * margin - gap) / 2
    card_y = 326 if H >= 640 else 318
    card_h = 228
    left_x = margin
    right_x = margin + card_w + gap
    col_code = 224 if card_w >= 540 else 212

    parts = [f'  <rect width="{W}" height="{H}" fill="{INK}"/>']
    parts += wordmark_group(letters, bodies, eyes, PAPER, mx, my, scale)

    parts.append(
        f'  <text x="{W / 2}" y="{my + 174}" text-anchor="middle" font-family="{MONO}" '
        f'font-size="24" font-weight="600" fill="{PAPER}">{html.escape(LEAD_LINE_1)}</text>'
    )
    parts.append(
        f'  <text x="{W / 2}" y="{my + 208}" text-anchor="middle" font-family="{MONO}" '
        f'font-size="17" font-weight="400" fill="{text2}">{html.escape(LEAD_LINE_2)}</text>'
    )
    parts.append(
        f'  <text x="{W / 2}" y="{my + 234}" text-anchor="middle" font-family="{MONO}" '
        f'font-size="17" font-weight="400" fill="{text2}">{html.escape(LEAD_LINE_3)}</text>'
    )

    # Left card: Review a PR
    parts.append(
        f'  <rect x="{num(left_x)}" y="{card_y}" width="{num(card_w)}" height="{card_h}" '
        f'rx="8" fill="{surface}" stroke="{border}" stroke-width="1"/>'
    )
    parts += chip(left_x + 20, card_y + 18, 132, 28, BLUE, "REVIEW A PR")
    parts.append(
        f'  <text x="{num(left_x + card_w - 20)}" y="{card_y + 37}" text-anchor="end" '
        f'font-family="{MONO}" font-size="13" fill="{muted}">04-pr-review-gate.afl</text>'
    )
    parts.append(
        f'  <line x1="{num(left_x + 20)}" y1="{card_y + 62}" x2="{num(left_x + card_w - 20)}" '
        f'y2="{card_y + 62}" stroke="{line}" stroke-width="1"/>'
    )
    left_rows = (
        ("01", BLUE, "Pin PR diff", "git.fetch_pr@1"),
        ("02", BLUE, "Parallel review", "correctness + security"),
        ("03", BLUE, "Review summary", "blocker count + summaries"),
    )
    for idx, (step_num, num_col, label, detail) in enumerate(left_rows):
        ry = card_y + 94 + idx * 34
        parts.append(
            f'  <text x="{num(left_x + 20)}" y="{ry}" font-family="{MONO}" font-size="15" '
            f'font-weight="600" fill="{num_col}">{step_num}</text>'
        )
        parts.append(
            f'  <text x="{num(left_x + 50)}" y="{ry}" font-family="{MONO}" font-size="15" '
            f'font-weight="500" fill="{PAPER}">{html.escape(label)}</text>'
        )
        parts.append(
            f'  <text x="{num(left_x + col_code)}" y="{ry}" font-family="{MONO}" font-size="15" '
            f'fill="{text2}">{html.escape(detail)}</text>'
        )
    parts.append(
        f'  <line x1="{num(left_x + 20)}" y1="{card_y + 184}" x2="{num(left_x + card_w - 20)}" '
        f'y2="{card_y + 184}" stroke="{line}" stroke-width="1"/>'
    )
    parts.append(
        f'  <text x="{num(left_x + 20)}" y="{card_y + 210}" font-family="{MONO}" font-size="13" '
        f'fill="{muted}">read-only · no auto-posted comments</text>'
    )

    # Right card: Issue -> PR
    parts.append(
        f'  <rect x="{num(right_x)}" y="{card_y}" width="{num(card_w)}" height="{card_h}" '
        f'rx="8" fill="{surface}" stroke="{border}" stroke-width="1"/>'
    )
    parts += chip(right_x + 20, card_y + 18, 124, 28, GREEN, "ISSUE -> PR")
    parts += chip(right_x + 154, card_y + 18, 96, 28, PINK, "APPROVAL")
    parts.append(
        f'  <text x="{num(right_x + card_w - 20)}" y="{card_y + 37}" text-anchor="end" '
        f'font-family="{MONO}" font-size="13" fill="{muted}">05-dev-issue-to-pr.afl</text>'
    )
    parts.append(
        f'  <line x1="{num(right_x + 20)}" y1="{card_y + 62}" x2="{num(right_x + card_w - 20)}" '
        f'y2="{card_y + 62}" stroke="{line}" stroke-width="1"/>'
    )
    right_rows = (
        ("01", GREEN, "Patch & checks", "revise -> exec.run@1"),
        ("02", GREEN, "Review & eval", "bugs + correctness + eval"),
        ("03", PINK, "Approve & open", "decide -> git.open_pr@1"),
    )
    for idx, (step_num, num_col, label, detail) in enumerate(right_rows):
        ry = card_y + 94 + idx * 34
        parts.append(
            f'  <text x="{num(right_x + 20)}" y="{ry}" font-family="{MONO}" font-size="15" '
            f'font-weight="600" fill="{num_col}">{step_num}</text>'
        )
        parts.append(
            f'  <text x="{num(right_x + 50)}" y="{ry}" font-family="{MONO}" font-size="15" '
            f'font-weight="500" fill="{PAPER}">{html.escape(label)}</text>'
        )
        parts.append(
            f'  <text x="{num(right_x + col_code)}" y="{ry}" font-family="{MONO}" font-size="15" '
            f'fill="{text2}">{html.escape(detail)}</text>'
        )
    parts.append(
        f'  <line x1="{num(right_x + 20)}" y1="{card_y + 184}" x2="{num(right_x + card_w - 20)}" '
        f'y2="{card_y + 184}" stroke="{line}" stroke-width="1"/>'
    )
    parts.append(
        f'  <text x="{num(right_x + 20)}" y="{card_y + 210}" font-family="{MONO}" font-size="13" '
        f'fill="{muted}">pre-PR checks &amp; human approval · no automatic merge</text>'
    )

    # Bottom meta bar
    parts.append(
        f'  <text x="{W / 2}" y="{H - 36}" text-anchor="middle" font-family="{MONO}" '
        f'font-size="14" fill="{muted}">{html.escape("AFL language · AFactory runtime · macOS & Linux · Apache-2.0")}</text>'
    )

    title = f"AFactory and AFL — {TAGLINE}"
    desc = (
        f"AFactory wordmark with three pixel workers (pink, green, and blue) on an ink background. "
        f"{LEAD_LINE_1} {LEAD_LINE_2} {LEAD_LINE_3} "
        f"Shows two everyday AFL workflows: Review a PR (04-pr-review-gate.afl: pinned diff via "
        f"git.fetch_pr@1, parallel correctness and security review, structured blocker count and "
        f"reviewer summaries; read-only with no auto-posted comments) and Issue to PR "
        f"(05-dev-issue-to-pr.afl: bounded revise loop with pre-publication exec.run@1 checks, "
        f"parallel bugs and correctness review plus independent goal evaluation, explicit human "
        f"approval via decide, and opening a PR via git.open_pr@1 returning the PR URL while the "
        f"workflow outputs the candidate SHA from dev_loop.best_sha, with no automatic merge)."
    )
    svg_path = out / f"{stem}.svg"
    png_path = out / f"{stem}.png"
    svg_path.write_text(
        accessible_svg(W, H, f"0 0 {W} {H}", "\n".join(parts), f"afactory-{stem}", title, desc)
    )
    subprocess.run(
        [
            "rsvg-convert",
            "--dpi-x=96",
            "--dpi-y=96",
            "-w",
            str(W),
            "-h",
            str(H),
            str(svg_path),
            "-o",
            str(png_path),
        ],
        check=True,
        env=font_env,
    )


# ---- rasters -----------------------------------------------------------------
def rasterise(mark_dir: Path, worker_dir: Path, font_env: dict[str, str]):
    src = mark_dir / "mark.svg"
    for size, scale in ((16, 1), (32, 2), (512, 32)):
        subprocess.run(
            [
                "rsvg-convert",
                "--dpi-x=96",
                "--dpi-y=96",
                "-w",
                str(16 * scale),
                "-h",
                str(16 * scale),
                str(src),
                "-o",
                str(mark_dir / f"favicon-{size}.png"),
            ],
            check=True,
            env=font_env,
        )
    # 180: an integer 11x render (176) padded to 180 keeps the pixels square without Pillow.
    tile_body = (
        f'  <rect width="180" height="180" fill="{INK}"/>\n'
        f'  <g transform="translate(2 2) scale(11)">\n'
        f'    <rect x="0" y="0" width="16" height="16" rx="3" fill="{INK}"/>\n'
        + "\n".join("  " + line for line in rects(MARK_ROWS, {"X": PINK, "E": INK}).splitlines())
        + "\n  </g>"
    )
    tmp_svg = mark_dir / ".favicon-180.svg"
    tmp_svg.write_text(svg(180, 180, "0 0 180 180", tile_body, "afactory", ' shape-rendering="crispEdges"'))
    try:
        subprocess.run(
            [
                "rsvg-convert",
                "--dpi-x=96",
                "--dpi-y=96",
                "-w",
                "180",
                "-h",
                "180",
                str(tmp_svg),
                "-o",
                str(mark_dir / "favicon-180.png"),
            ],
            check=True,
            env=font_env,
        )
    finally:
        tmp_svg.unlink(missing_ok=True)
    for name in WORKERS:
        subprocess.run(
            [
                "rsvg-convert",
                "--dpi-x=96",
                "--dpi-y=96",
                "-w",
                "202",
                str(worker_dir / f"worker-{name}.svg"),
                "-o",
                str(worker_dir / f"worker-{name}.png"),
            ],
            check=True,
            env=font_env,
        )


# ---- ascii -------------------------------------------------------------------
ASCII = """\
afactory in printable ASCII, for terminals (the TUI paints only 0x20..0x7e).

The worker, 11 x 6:

     ###
  #########
  #  ###  #
  #  ###  #
  #########
 ###########

The wordmark, 5 rows, block capitals (never a figlet face):

 ####  ##### ####  ####  ##### ####  ####  #   #
 #  #  #     #  #  #       #   #  #  #  #  #   #
 ####  ####  ####  #       #   #  #  ####   ###
 #  #  #     #  #  #       #   #  #  # #     #
 #  #  #     #  #  ####    #   ####  #  #    #

`af` alone, 3 rows, for a status line or a version banner:

 ####  ####
 #  #  ##
 #  #  #
"""


def main():
    parser = argparse.ArgumentParser(description="Regenerate afactory brand assets from brand/logo/source/.")
    parser.add_argument(
        "--banners-only",
        action="store_true",
        help="Regenerate only brand/banner/* (README banners, social preview, and OG card).",
    )
    args = parser.parse_args()

    logo, worker, mark, banner = (HERE / d for d in ("logo", "worker", "mark", "banner"))
    for d in (logo, worker, mark, banner):
        d.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="afactory-brand-fc-") as tmp_dir:
        font_env = pinned_font_env(Path(tmp_dir))
        if args.banners_only:
            viewbox, elements = read_source("afactory_logo_white_color.svg")
            letters, bodies, eyes = classify(elements)
            banners(banner, viewbox, letters, bodies, eyes)
            social_card(banner, "social-preview", 1280, 640, viewbox, letters, bodies, eyes, font_env)
            social_card(banner, "og", 1200, 630, viewbox, letters, bodies, eyes, font_env)
            print("brand banners and social cards regenerated under", banner)
            return

        viewbox, letters, bodies, eyes = wordmarks(logo)
        workers(worker, bodies, eyes)
        marks(mark)
        banners(banner, viewbox, letters, bodies, eyes)
        social_card(banner, "social-preview", 1280, 640, viewbox, letters, bodies, eyes, font_env)
        social_card(banner, "og", 1200, 630, viewbox, letters, bodies, eyes, font_env)
        rasterise(mark, worker, font_env)
        (HERE / "ascii.txt").write_text(ASCII)
        print("brand assets regenerated under", HERE)


if __name__ == "__main__":
    main()
