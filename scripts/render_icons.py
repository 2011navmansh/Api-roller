"""Render API Roller brand icon to assets/icon.ico and assets/icon.png.

Geometry matches gui.rs `icon_rgba` on a 28x28 viewBox:
- Rounded dark square (1,1)-(27,27), radius 6, fill #121211, border #34342e
- Lime (#D8FF3E) rounded bars at x=8,14,20 from y=8 to y=20, plus horizontal bridge y=14 from x=8 to 20
- Stroke width 2.4 (scaled slightly for small sizes for legibility), round caps
"""
from pathlib import Path
from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"
ASSETS.mkdir(parents=True, exist_ok=True)

LIME = (216, 255, 62, 255)
BG = (18, 18, 17, 255)
BORDER = (68, 68, 60, 255)


def draw_icon(size: int, supersample: int = 16) -> Image.Image:
    S = size * supersample
    u = S / 28.0
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)

    # Rounded square body
    box = (1 * u, 1 * u, 27 * u, 27 * u)
    radius = 6 * u
    d.rounded_rectangle(box, radius=radius, fill=BG, outline=BORDER, width=max(1, int(round(1.0 * u))))

    # Stroke width: keep 2.4 units, slightly thicker at tiny icon sizes so bars read clearly
    sw_units = 3.2 if size <= 20 else (2.8 if size <= 32 else 2.5)
    sw = sw_units * u

    def vbar(x: float):
        cx = x * u
        y0, y1 = 8 * u, 20 * u
        r = sw / 2.0
        # Draw rounded-cap line via thick line + circles at ends
        d.line([(cx, y0), (cx, y1)], fill=LIME, width=int(round(sw)))
        for yy in (y0, y1):
            d.ellipse([cx - r, yy - r, cx + r, yy + r], fill=LIME)

    for x in (8, 14, 20):
        vbar(x)

    # Horizontal bridge
    hx0, hx1, hy = 8 * u, 20 * u, 14 * u
    hr = sw / 2.0
    d.line([(hx0, hy), (hx1, hy)], fill=LIME, width=int(round(sw)))
    for xx in (hx0, hx1):
        d.ellipse([xx - hr, hy - hr, xx + hr, hy + hr], fill=LIME)

    return img.resize((size, size), Image.Resampling.LANCZOS)


def main():
    sizes = [16, 24, 32, 48, 64, 128, 256]
    icons = [draw_icon(s, supersample=16) for s in sizes]

    png_path = ASSETS / "icon.png"
    icons[-1].save(png_path, format="PNG")

    ico_path = ASSETS / "icon.ico"
    icons[-1].save(
        ico_path,
        format="ICO",
        sizes=[(s, s) for s in sizes],
        append_images=icons[:-1],
    )

    # Also save a 32x32 preview for inspection
    draw_icon(32, supersample=32).save(ASSETS / "icon_32_preview.png", format="PNG")
    print(f"Wrote {ico_path} ({ico_path.stat().st_size} bytes) and {png_path}")


if __name__ == "__main__":
    main()
