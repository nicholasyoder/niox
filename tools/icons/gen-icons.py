#!/usr/bin/env python3
"""Generates niox's icons into dist/icons/ (or the directory given).

niox.svg is the full-color app icon. niox-symbolic.svg is the single-color
tray icon: KDE recolors it through the current-color-scheme stylesheet, GTK
through the -symbolic name. GTK's recoloring only fills shapes, so it must
have no strokes. The tray also shows two variants of it:
niox-focused-symbolic.svg (the arrows in the palette's highlight color,
through the stylesheet's ColorScheme-Highlight class) while the keyboard and
mouse in use drive this machine, and
niox-offline-symbolic.svg (all of it faint) while nioxd can't be reached, and
niox-disabled-symbolic.svg (the arrows' shafts only, without their
heads, and faint) while niox is turned off.
Edit this script, not the SVGs, and rerun it.
"""
import colorsys, math, os, sys
out = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../dist/icons")
SPREAD = 60   # upper arrows' angle from vertical
SWEEP = 0.22  # how far the head's back edge slopes toward the tip, as a fraction of head length
def hsl(h, s, l):
    r, g, b = colorsys.hls_to_rgb(h/360, l/100, s/100)
    return "#%02x%02x%02x" % tuple(round(v*255) for v in (r, g, b))
def arrow(c, tip, head_len, head_w, shaft_w, ang):
    # single-headed arrow from center c outward; ang 0 = up, clockwise. The head's
    # back edge runs from the barbs forward to the shaft, so the barbs sweep back.
    s = shaft_w/2; base = -tip+head_len; notch = base - head_len*SWEEP
    pts = [(0,-tip),(head_w/2,base),(s,notch),(s,s),(-s,s),(-s,notch),(-head_w/2,base)]
    a = math.radians(ang)
    return "M " + " L ".join(f"{c+x*math.cos(a)-y*math.sin(a):.3f},{c+x*math.sin(a)+y*math.cos(a):.3f}" for x,y in pts) + " Z"
def circ(c, r, sweep=0):
    return f"M {c},{c-r} A {r},{r} 0 1 {sweep} {c},{c+r} A {r},{r} 0 1 {sweep} {c},{c-r} Z"
def arrows(c, *a):
    return " ".join(arrow(c,*a,ang) for ang in (180,-SPREAD,SPREAD))
def spokes(c, tip, shaft_w, ang):
    # an arrow's shaft alone, flat-ended near where its head would start
    s = shaft_w/2
    pts = [(-s,-tip),(s,-tip),(s,s),(-s,s)]
    a = math.radians(ang)
    return "M " + " L ".join(f"{c+x*math.cos(a)-y*math.sin(a):.3f},{c+x*math.sin(a)+y*math.cos(a):.3f}" for x,y in pts) + " Z"
def blunt(c, *a):
    return " ".join(spokes(c,*a,ang) for ang in (180,-SPREAD,SPREAD))
def style(role):
    return f'class="ColorScheme-{role}" style="fill:currentColor"'
def symbolic(name, opacity=1, arrow_role="Text", disabled=False):
    # arrow_role: the stylesheet class the arrows take their color from
    if disabled:
        mark = f''' <path {style("Text")} d="{blunt(8,4.8,1.3)}"/>'''
    else:
        mark = f''' <path {style(arrow_role)} d="{arrows(8,5.4,3.1,4.8,1.3)}"/>'''
    body = f''' <path {style("Text")} fill-rule="evenodd" d="{circ(8,7.5)} {circ(8,6.1,1)}"/>
{mark}'''
    if opacity != 1:
        body = f' <g opacity="{opacity}">\n{body}\n </g>'
    open(f"{out}/{name}","w").write(f'''<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" version="1.1">
 <defs>
  <style id="current-color-scheme" type="text/css">
   .ColorScheme-Text {{ color:#444444; }}
   .ColorScheme-Highlight {{ color:#3daee9; }}
  </style>
 </defs>
{body}
</svg>
''')
symbolic("niox-symbolic.svg")
symbolic("niox-focused-symbolic.svg", arrow_role="Highlight")
symbolic("niox-offline-symbolic.svg", opacity=0.4)
symbolic("niox-disabled-symbolic.svg", opacity=0.4, disabled=True)
# app icon: ring HSL(220,100,30), disk HSL(220,100,85), black arrows; ring lit from the top left, disk the opposite way so it looks inset
open(f"{out}/niox.svg","w").write(f'''<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128" viewBox="0 0 128 128" version="1.1">
 <defs>
  <linearGradient id="disk" x1="34" y1="10" x2="94" y2="118" gradientUnits="userSpaceOnUse">
   <stop offset="0" stop-color="{hsl(220,100,81)}"/>
   <stop offset="1" stop-color="{hsl(220,100,90)}"/>
  </linearGradient>
  <linearGradient id="ring" x1="34" y1="10" x2="94" y2="118" gradientUnits="userSpaceOnUse">
   <stop offset="0" stop-color="{hsl(220,100,35)}"/>
   <stop offset="1" stop-color="{hsl(220,100,25)}"/>
  </linearGradient>
 </defs>
 <path style="fill:url(#disk)" d="{circ(64,58)}"/>
 <path style="fill:url(#ring)" fill-rule="evenodd" d="{circ(64,62)} {circ(64,53,1)}"/>
 <path style="fill:#000000" d="{arrows(64,43,22,34,7.5)}"/>
</svg>
''')
