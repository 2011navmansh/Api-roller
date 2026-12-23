"""Render API Roller brand icon ("Orbit R") to:
- assets/icon.ico  (multi-size 16..256)
- assets/icon.png  (256x256)
- assets/icon_32_preview.png
- assets/icon_32.rgba / assets/icon_64.rgba  (raw RGBA for tao window icon)

ui/index.html loads assets/icon.png (served as icon.png by src/gui.rs) in the titlebar
so the in-app brand mark, window icon, shortcut and installer icons all match.
"""
from __future__ import annotations

import math
from pathlib import Path
from PIL import Image, ImageDraw, ImageFilter

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"
ASSETS.mkdir(parents=True, exist_ok=True)

BG_TOP = (28, 36, 23)
BG_BOT = (12, 15, 11)
LIME = (216, 255, 62, 255)       # #D8FF3E
MINT = (120, 255, 170, 255)      # #78FFAA


def lerp(a, b, t):
    return tuple(int(round(a[i] + (b[i] - a[i]) * t)) for i in range(len(a)))


def draw_orbit_arc(d: ImageDraw.ImageDraw, cx, cy, r, start_deg, end_deg, width, color, head_len, head_w):
    """Single continuous polygon: curved body + rounded tail + swept arrowhead (zero seams/notches)."""
    r_out = r + width / 2.0
    r_in = r - width / 2.0
    hw_out = r + head_w / 2.0
    hw_in = r - head_w / 2.0

    # Arrowhead base angle and tip angle
    base_ang = end_deg - math.degrees(head_len / r)
    body_end = base_ang
    n = max(16, int(220 * (body_end - start_deg) / (end_deg - start_deg)))

    def pt(rad, deg):
        a = math.radians(deg)
        return (cx + rad * math.cos(a), cy + rad * math.sin(a))

    poly = []
    # Outer edge along band to arrowhead base
    for i in range(n + 1):
        poly.append(pt(r_out, start_deg + (body_end - start_deg) * i / n))
    # Out to arrowhead outer wing
    poly.append(pt(hw_out, base_ang))
    # Curved leading edge to tip (slight belly curve)
    for k in range(1, 6):
        t = k / 6.0
        rad = hw_out + (r - hw_out) * t
        deg = base_ang + (end_deg - base_ang) * t
        poly.append(pt(rad, deg))
    poly.append(pt(r, end_deg + 1.2))
    # Inner wing back to inner edge
    for k in range(1, 6):
        t = k / 6.0
        rad = r + (hw_in - r) * t
        deg = (end_deg + 1.2) + (base_ang - (end_deg + 1.2)) * t
        poly.append(pt(rad, deg))
    poly.append(pt(hw_in, base_ang))
    # Inner edge back to start
    for i in range(n, -1, -1):
        poly.append(pt(r_in, start_deg + (body_end - start_deg) * i / n))

    d.polygon(poly, fill=color)

    # Rounded tail cap at start_deg
    a0 = math.radians(start_deg)
    px, py = cx + r * math.cos(a0), cy + r * math.sin(a0)
    tx, ty = math.sin(a0), -math.cos(a0)
    nx, ny = math.cos(a0), math.sin(a0)
    rad = width / 2.0
    cap_pts = []
    for k in range(25):
        th = math.pi * k / 24.0
        dx = math.cos(th) * nx + math.sin(th) * tx
        dy = math.cos(th) * ny + math.sin(th) * ty
        cap_pts.append((px + rad * dx, py + rad * dy))
    d.polygon(cap_pts, fill=color)


def nx_dir(a):
    return (math.cos(a), math.sin(a))


def draw_icon(size: int, supersample: int = 8) -> Image.Image:
    S = size * supersample
    u = S / 64.0
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))

    # Squircle background with diagonal gradient
    pad = 1.5 * u
    box = (pad, pad, S - pad, S - pad)
    rad = 15.0 * u
    grad = Image.new("RGBA", (S, S))
    gd = ImageDraw.Draw(grad)
    for y in range(S):
        t_y = y / max(1, S - 1)
        # Draw horizontal line segments in small steps for smooth diagonal gradient
        for x in range(0, S, 8):
            t = 0.7 * t_y + 0.3 * (x / max(1, S - 1))
            gd.rectangle([x, y, x + 7, y], fill=lerp(BG_TOP, BG_BOT, t) + (255,))

    mask = Image.new("L", (S, S), 0)
    md = ImageDraw.Draw(mask)
    md.rounded_rectangle(box, radius=rad, fill=255)
    img.paste(grad, (0, 0), mask)

    # Soft inner glow
    glow = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    g = ImageDraw.Draw(glow)
    g.ellipse([20 * u, 20 * u, 44 * u, 44 * u], fill=(216, 255, 62, 34))
    glow = glow.filter(ImageFilter.GaussianBlur(7 * u))
    img.alpha_composite(glow)

    d = ImageDraw.Draw(img)
    d.rounded_rectangle(box, radius=rad, outline=(216, 255, 62, 52), width=max(1, int(round(1.0 * u))))

    cx, cy = 32.0 * u, 32.0 * u
    r_orbit = 22.5 * u
    small = size < 48
    sw_orbit = (6.3 if small else 5.4) * u

    draw_orbit_arc(
        d, cx, cy, r_orbit, start_deg=205, end_deg=335, width=sw_orbit, color=LIME,
        head_len=(9.2 if small else 8.6) * u, head_w=(12.4 if small else 11.4) * u,
    )
    draw_orbit_arc(
        d, cx, cy, r_orbit, start_deg=25, end_deg=155, width=sw_orbit, color=MINT,
        head_len=(9.2 if small else 8.6) * u, head_w=(12.4 if small else 11.4) * u,
    )

    # Center geometric "R"
    w = (6.4 if small else 5.6) * u
    col = LIME

    def seg(p0, p1):
        d.line([p0, p1], fill=col, width=int(round(w)))
        rr = w / 2.0
        for px, py in (p0, p1):
            d.ellipse([px - rr, py - rr, px + rr, py + rr], fill=col)

    # Stem
    seg((24.5 * u, 22.5 * u), (24.5 * u, 41.5 * u))
    # Bowl
    seg((24.5 * u, 22.5 * u), (34.5 * u, 22.5 * u))
    seg((34.5 * u, 22.5 * u), (39.5 * u, 27.8 * u))
    seg((39.5 * u, 27.8 * u), (34.5 * u, 33 * u))
    seg((24.5 * u, 33 * u), (34.5 * u, 33 * u))
    # Leg
    seg((33 * u, 33 * u), (40 * u, 41.5 * u))

    return img.resize((size, size), Image.Resampling.LANCZOS)


def main():
    sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
    icons = {s: draw_icon(s, supersample=12) for s in sizes}

    icons[256].save(ASSETS / "icon.png", format="PNG")
    icons[256].save(ASSETS / "icon.ico", format="ICO", sizes=[(s, s) for s in sizes])
    icons[32].save(ASSETS / "icon_32_preview.png", format="PNG")

    for s in (32, 64):
        raw = icons[s].tobytes("raw", "RGBA")
        assert len(raw) == s * s * 4
        (ASSETS / f"icon_{s}.rgba").write_bytes(raw)

    # Preview sheet on neutral dark + light desktop strip to judge contrast
    sheet = Image.new("RGBA", (520, 320), (32, 34, 30, 255))
    sd = ImageDraw.Draw(sheet)
    sd.rectangle([0, 250, 520, 320], fill=(225, 228, 224, 255))  # taskbar-like light strip
    sheet.paste(icons[256], (20, 20), icons[256])
    sheet.paste(icons[64], (310, 20), icons[64])
    sheet.paste(icons[32], (400, 32), icons[32])
    sheet.paste(icons[24], (450, 36), icons[24])
    sheet.paste(icons[16], (480, 40), icons[16])
    sheet.paste(icons[32], (40, 268), icons[32])
    sheet.paste(icons[16], (100, 276), icons[16])
    sheet.convert("RGB").save(ASSETS / "icon_preview_sheet.png")


if __name__ == "__main__":
    main()
