"""Draw the app icon: a blue tile with a phone and a two-way transfer arrow.

Writes assets/icon.ico (16-256 px), assets/icon.png (256 px) and
assets/icon-64.rgba (raw 64x64 RGBA for the window icon).
"""
import sys
from pathlib import Path
from PIL import Image, ImageDraw

out = Path(sys.argv[1])
S = 1024  # draw large, downsample for smooth edges
BLUE = (0x00, 0x67, 0xC0, 255)
WHITE = (255, 255, 255, 255)

img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
d = ImageDraw.Draw(img)
d.rounded_rectangle([40, 40, S - 40, S - 40], radius=200, fill=BLUE)

# Phone on the right.
px0, py0, px1, py1 = 560, 210, 820, 814
d.rounded_rectangle([px0, py0, px1, py1], radius=56, fill=WHITE)
d.rounded_rectangle([px0 + 34, py0 + 70, px1 - 34, py1 - 90], radius=14, fill=BLUE)
d.ellipse([(px0 + px1) / 2 - 22, py1 - 66, (px0 + px1) / 2 + 22, py1 - 22], fill=BLUE)

# Two arrows on the left: top one points right (to the phone), bottom one left.
def arrow(y, to_right):
    x0, x1, t, head = 190, 500, 44, 110
    if to_right:
        d.rectangle([x0, y - t, x1 - head + 10, y + t], fill=WHITE)
        d.polygon([(x1 - head, y - head), (x1, y), (x1 - head, y + head)], fill=WHITE)
    else:
        d.rectangle([x0 + head - 10, y - t, x1, y + t], fill=WHITE)
        d.polygon([(x0 + head, y - head), (x0, y), (x0 + head, y + head)], fill=WHITE)

arrow(400, True)
arrow(624, False)

big = img.resize((256, 256), Image.LANCZOS)
big.save(out / "icon.png")
big.save(out / "icon.ico", sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])
(out / "icon-64.rgba").write_bytes(img.resize((64, 64), Image.LANCZOS).tobytes())
print("ok")
