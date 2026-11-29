# One-off port of the naTiVeFS audio player's sound rack and parametric EQ (ui/audio.slint) into TVIMP's
# crates/tvimp/ui/deck.slint: the components are copied as they are; the rack and the EQ card become standalone
# components that read and write a global `Deck` (the player window's properties), so the Rust side keeps the
# naTiVeFS names. Usage: python tools/port-deck.py <naTiVeFS audio.slint> <naTiVeFS common.slint> <out deck.slint>
import re
import sys

src, common, out = sys.argv[1], sys.argv[2], sys.argv[3]
L = open(src, encoding='utf-8').read().split('\n')
text = '\n'.join(L)


def block_from(start_pat, start_line=0):
    """Text of the element starting at the first line matching start_pat (from start_line), braces matched."""
    for n in range(start_line, len(L)):
        if re.search(start_pat, L[n]):
            break
    else:
        raise SystemExit('not found: ' + start_pat)
    depth = 0
    buf = []
    for m in range(n, len(L)):
        buf.append(L[m])
        depth += L[m].count('{') - L[m].count('}')
        if depth == 0 and '{' in ''.join(buf):
            return n, m, '\n'.join(buf)
    raise SystemExit('unbalanced')


# 1. components (everything before the window)
win = next(i for i, l in enumerate(L) if l.startswith('export component AudioWindow'))
comps = '\n'.join(L[6:win])
comps = comps.replace('export global Motion {', 'export global NaMotion {')
comps = re.sub(r'\bMotion\.', 'NaMotion.', comps)

# 2. the window's public interface -> global Deck
decl_end = next(i for i in range(win, len(L)) if 'property <bool> wide:' in L[i])
decls = []
names = set()
for l in L[win + 1:decl_end]:
    s = l.strip()
    m = re.match(r'(in|out|in-out) property <[^>]+> ([a-z0-9-]+)', s)
    c = re.match(r'callback ([a-z0-9-]+)', s)
    if m:
        decls.append('    ' + s)
        names.add(m.group(2))
    elif c:
        decls.append('    ' + s)
        names.add(c.group(1))
deck = 'export global Deck {\n' + '\n'.join(decls) + '\n}\n'


def to_deck(t):
    return re.sub(r'\broot\.([a-z0-9-]+)', lambda m: ('Deck.' if m.group(1) in names else 'root.') + m.group(1), t)


# 3. the rack: the outer box without its window placement
r0, r1, rack = block_from(r'^\s+rack := Rectangle \{')
rack_lines = rack.split('\n')
rack_lines = [l for l in rack_lines if not re.match(r'\s+(x|y|width): ', l)]
rack_lines[0] = 'export component SoundRack inherits Rectangle {'
rack = to_deck('\n'.join(rack_lines))

# 4. the EQ card: the panel without the dimmed backdrop and its centring
e0, e1, eq = block_from(r'^\s+eqpanel := Rectangle \{')
eq_lines = eq.split('\n')
eq_lines = [l for i, l in enumerate(eq_lines) if not (i < 8 and re.match(r'\s+(x|y|width): ', l))]
eq_lines[0] = 'export component EqCard inherits Rectangle {'
eq = to_deck('\n'.join(eq_lines))

# 5. the EQ shape menu (window coordinates): two `if` elements after the panel
m0, m1, menu_a = block_from(r'^\s+if root\.eq-menu-open : Rectangle \{', e1)
m2, m3, menu_b = block_from(r'^\s+if root\.eq-menu-open : Rectangle \{', m1 + 1)
menu = 'export component EqShapeMenu inherits Rectangle {\n' + to_deck(menu_a + '\n' + menu_b) + '\n}\n'

# 6. Palette (naTiVeFS colours) from common.slint
C = open(common, encoding='utf-8').read()
p0 = C.index('export global Palette {')
p1 = C.index('\n}\n', p0) + 3
palette = C[p0:p1]

head = '''// Sound rack and parametric EQ, ported from the naTiVeFS audio player (ui/audio.slint) by tools/port-deck.py,
// then adjusted by hand. The player window's interface lives in the global `Deck`.

import { Theme } from "theme.slint";
import { Icons } from "icons.slint";

'''
body = head + palette + '\n' + comps + '\n' + deck + '\n' + rack + '\n\n' + eq + '\n\n' + menu
# one font family for the whole app: headings Chakra Petch, everything else Onest
body = re.sub(r'font-family: "Space Grotesk"', 'font-family: Theme.head', body)
body = re.sub(r'font-family: "(JetBrains Mono|Inter)"', 'font-family: Theme.body', body)
body = body.replace('import { Palette, LocalBadge } from "common.slint";', '')
open(out, 'w', encoding='utf-8').write(body)
print('names', len(names), 'rack lines', r1 - r0, 'eq lines', e1 - e0, 'menu', m3 - m0)
