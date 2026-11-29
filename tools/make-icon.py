# Renders the TVIMP app icon (brand gradient tile with clipped corners + equalizer bars) into assets/.
# Usage: python tools/make-icon.py
import os
from PIL import Image, ImageDraw

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'assets')
S = 1024


def lerp(a, b, t):
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(3))


def render():
    grad = Image.new('RGB', (S, S))
    px = grad.load()
    a, b = (0, 230, 189), (132, 85, 255)
    for y in range(S):
        for x in range(S):
            px[x, y] = lerp(a, b, (x + y) / (2 * S - 2))
    mask = Image.new('L', (S, S), 0)
    m = ImageDraw.Draw(mask)
    c = int(S * 0.2)  # clipped corners (top-right and bottom-left), like the in-app mark
    pad = int(S * 0.04)
    m.rounded_rectangle([pad, pad, S - pad, S - pad], radius=int(S * 0.2), fill=255)
    m.polygon([(S - pad - c, pad), (S, pad), (S, pad + c)], fill=0)
    m.polygon([(pad, S - pad - c), (pad, S), (pad + c, S)], fill=0)
    img = Image.new('RGBA', (S, S), (0, 0, 0, 0))
    img.paste(grad, (0, 0), mask)
    d = ImageDraw.Draw(img)
    heights = [0.26, 0.52, 0.74, 0.44, 0.6, 0.3]
    w = int(S * 0.075)
    gap = int(S * 0.045)
    total = len(heights) * w + (len(heights) - 1) * gap
    x0 = (S - total) // 2
    for i, h in enumerate(heights):
        hh = int(S * h)
        x = x0 + i * (w + gap)
        d.rounded_rectangle([x, (S - hh) // 2, x + w, (S + hh) // 2], radius=w // 2, fill=(255, 255, 255, 255))
    return img


img = render()
for size in (32, 64, 128, 256, 512):
    img.resize((size, size), Image.LANCZOS).save(os.path.join(ROOT, f'app-{size}.png'))
img.resize((256, 256), Image.LANCZOS).save(os.path.join(ROOT, 'app.ico'), sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])
print('ok')
