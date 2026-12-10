#!/usr/bin/env python3
"""Draw the README's charts and diagrams: docs/img/NAME-light.svg and NAME-dark.svg.

Usage: python3 docs/figures.py     (standard library only)

The numbers are the measured results in docs/findings.md; docs/data/ holds the per-second
series. GitHub shows the file that matches the reader's theme.
"""
import csv, pathlib
from xml.sax.saxutils import escape

HERE = pathlib.Path(__file__).parent
THEMES = {
    "light": dict(bg="#ffffff", ink="#191919", soft="#666666", grid="#e7e7e7", axis="#c2c2c2", gray="#b9b9b9",
                  blue="#257de0", orange="#f47230", box="#f9f9f9", edge="#c2c2c2", tint="#e8f1fd", zone="#fcfcfc"),
    "dark": dict(bg="#0d1117", ink="#efefef", soft="#9c9c9c", grid="#262c36", axis="#474f5a", gray="#5a626d",
                 blue="#338ced", orange="#e76624", box="#161b22", edge="#474f5a", tint="#12294a", zone="#10151c"),
}
FONT = "system-ui, -apple-system, 'Segoe UI', sans-serif"


class Svg:
    def __init__(self, name, width, height, alt):
        self.name, self.w, self.h, self.alt, self.parts = name, width, height, alt, []

    def add(self, s):
        self.parts.append(s)

    def text(self, x, y, s, size=14, fill="ink", anchor="start", weight=400):
        self.add(f'<text x="{x}" y="{y}" font-size="{size}" fill="{{{fill}}}" text-anchor="{anchor}" font-weight="{weight}">{escape(s)}</text>')

    def line(self, x1, y1, x2, y2, stroke="grid", width=1):
        self.add(f'<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="{{{stroke}}}" stroke-width="{width}"/>')

    def heading(self, title, sub):
        self.text(16, 30, title, 18, weight=600)
        self.text(16, 52, sub, 14, "soft")

    def box(self, x, y, w, h, title, *sub, new=False):
        """A component; `new` marks what the stage added."""
        fill, edge = ("tint", "blue") if new else ("box", "edge")
        self.add(f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="8" fill="{{{fill}}}" stroke="{{{edge}}}" stroke-width="1.5"/>')
        top = y + h / 2 - 9 * len(sub) + 5
        self.text(x + w / 2, top, title, 14, anchor="middle", weight=600)
        for i, s in enumerate(sub):
            self.text(x + w / 2, top + 18 * (i + 1), s, 13, "soft", "middle")

    def disk(self, x, y, w, h, title, *sub, new=False):
        fill, edge = ("tint", "blue") if new else ("box", "edge")
        r = 9
        self.add(f'<path d="M{x},{y+r} A{w/2},{r} 0 0 1 {x+w},{y+r} V{y+h-r} A{w/2},{r} 0 0 1 {x},{y+h-r} Z" fill="{{{fill}}}" stroke="{{{edge}}}" stroke-width="1.5"/>')
        self.add(f'<path d="M{x},{y+r} A{w/2},{r} 0 0 0 {x+w},{y+r}" fill="none" stroke="{{{edge}}}" stroke-width="1.5"/>')
        top = y + r / 2 + h / 2 - 9 * len(sub) + 7
        self.text(x + w / 2, top, title, 14, anchor="middle", weight=600)
        for i, s in enumerate(sub):
            self.text(x + w / 2, top + 18 * (i + 1), s, 13, "soft", "middle")

    def zone(self, x, y, w, h, label):
        self.add(f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="12" fill="{{zone}}" stroke="{{grid}}" stroke-width="1.5"/>')
        self.text(x + 14, y + 22, label, 13, "soft")

    def arrow(self, *pts, color="soft", both=False):
        d = "M" + " L".join(f"{x},{y}" for x, y in pts)
        start = f' marker-start="url(#s-{color})"' if both else ""
        self.add(f'<path d="{d}" fill="none" stroke="{{{color}}}" stroke-width="2" stroke-linejoin="round" marker-end="url(#e-{color})"{start}/>')

    def save(self):
        marks = "".join(
            f'<marker id="{i}-{c}" viewBox="0 0 10 10" refX="8.5" refY="5" markerWidth="7" markerHeight="7" orient="{o}"><path d="M0,0.8 L9,5 L0,9.2 Z" fill="{{{c}}}"/></marker>'
            for c in ("soft", "blue", "orange") for i, o in (("e", "auto"), ("s", "auto-start-reverse")))
        body = f'<title>{escape(self.alt)}</title><defs>{marks}</defs><rect width="{self.w}" height="{self.h}" fill="{{bg}}"/>' + "\n".join(self.parts)
        for theme, colors in THEMES.items():
            out = body
            for k, v in colors.items():
                out = out.replace("{" + k + "}", v)
            (HERE / "img" / f"{self.name}-{theme}.svg").write_text(
                f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {self.w} {self.h}" role="img" font-family="{FONT}">\n{out}\n</svg>\n')


def bars(name, title, sub, rows, strong, alt, note=None):
    """Horizontal bars, each under its label; `strong` indexes the emphasised ones."""
    g = Svg(name, 640, 76 + 48 * len(rows) + (24 if note else 0), alt)
    g.heading(title, sub)
    scale = 520 / max(v for _, v in rows)
    for i, (label, v) in enumerate(rows):
        y, w = 82 + 48 * i, v * scale
        g.text(16, y, label, 14)
        g.add(f'<path d="M16,{y+8} h{w-4:.1f} q4,0 4,4 v8 q0,4 -4,4 h-{w-4:.1f} Z" fill="{{{"blue" if i in strong else "gray"}}}"/>')
        g.text(round(16 + w + 8, 1), y + 21, f"{v:,}", 14, weight=600)
    if note:
        g.text(16, g.h - 12, note, 13, "soft")
    g.save()


def writes():
    bars("writes", "Orders saved per second, after each fix", "One app server, one database. Each step keeps the ones before it.",
         [("Start: one disk write per order", 1917), ("Save orders in batches", 3756), ("Give the database its own uncached disk", 4560),
          ("Reuse log files instead of creating new ones", 6934), ("Write to disk little and often, not every 30 s", 11562)], {4},
         "Bar chart of orders per second after each fix: 1,917 at the start, 3,756 with batching, 4,560 with an uncached disk, 6,934 reusing log files, 11,562 with smoother disk writes.")


def services():
    bars("services", "Reads per second on the same hardware", "Two small app servers with one core each, except the last bar.",
         [("The whole app on both servers", 116407), ("Split into services, no gateway", 93126), ("Split into services, behind a gateway", 38145),
          ("For comparison: the whole app on one server", 47681)], {0},
         "Bar chart of reads per second: whole app on two servers 116,407; services without a gateway 93,126; services behind a gateway 38,145; whole app on one server 47,681.",
         "One server: best of four runs; the other three held 38,145.")


def stalls():
    rows = list(csv.reader(open(HERE / "data" / "writeback.csv")))[1:]
    g = Svg("stalls", 640, 400, "Two line charts of the slowest order in each second over three minutes. With Linux's default settings it spikes to about 100 ms every 31 seconds; after the change it stays under 28 ms.")
    g.heading("The slowest order in each second", "6,000 orders per second for three minutes, before and after one Linux setting")
    x = lambda s: 68 + s * 536 / 180
    for k, (top, label, color) in enumerate([(104, "Before: Linux writes changes to disk once they are 30 s old", "orange"), (262, "After: once they are 5 s old", "blue")]):
        y = lambda ms: top + 96 - ms * 96 / 150
        g.add(f'<rect x="16" y="{top-27}" width="14" height="4" rx="2" fill="{{{color}}}"/>')
        g.text(38, top - 20, label, 14)
        for ms in (0, 50, 100, 150):
            g.line(68, y(ms), 604, y(ms), "axis" if ms == 0 else "grid")
            g.text(60, y(ms) + 4, str(ms) if ms < 150 else "150 ms", 12, "soft", "end")
        pts = " ".join(f"{x(int(r[0])):.1f},{y(float(r[k+1])):.1f}" for r in rows)
        g.add(f'<polyline points="{pts}" fill="none" stroke="{{{color}}}" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/>')
    for s in (0, 30, 60, 90, 120, 150, 180):
        g.text(x(s), 380, f"{s} s", 12, "soft", "middle")
    g.save()


def chat():
    g = Svg("chat-memory", 640, 372, "Line chart of server memory against open chat connections. With a 4 KB buffer memory grows slowly to 1,683 MB at 100,000 connections. With the default 128 KB buffer it is already 1,221 MB at 5,000.")
    g.heading("Server memory as people connect", "One chat server with one core and 2 GB of memory")
    x, y = (lambda c: 78 + c * 518 / 125000), (lambda mb: 330 - mb * 240 / 2000)
    for mb in (0, 500, 1000, 1500):
        g.line(78, y(mb), 610, y(mb), "axis" if mb == 0 else "grid")
        g.text(70, y(mb) + 4, f"{mb:,}" + (" MB" if mb == 1500 else ""), 12, "soft", "end")
    g.line(78, y(1893), 610, y(1893), "soft", 1.5)
    g.text(610, y(1893) - 7, "all the memory there is: 1,893 MB", 13, "soft", "end")
    for pts, color in (([(0, 561), (9996, 638), (24996, 839), (49998, 1136), (75000, 1405), (99996, 1683)], "blue"), ([(0, 608), (4998, 1225)], "orange")):
        g.add(f'<polyline points="{" ".join(f"{x(a):.1f},{y(b):.1f}" for a, b in pts)}" fill="none" stroke="{{{color}}}" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/>')
        for a, b in pts[1:]:
            g.add(f'<circle cx="{x(a):.1f}" cy="{y(b):.1f}" r="5" fill="{{{color}}}" stroke="{{bg}}" stroke-width="2"/>')
    g.text(x(4998) + 12, y(1225) - 12, "Default 128 KB buffer:", 14, weight=600)
    g.text(x(4998) + 12, y(1225) + 6, "crashed before 10,000", 14)
    g.text(x(62000), y(1000) + 8, "With a 4 KB buffer:", 14, weight=600)
    g.text(x(62000), y(1000) + 26, "held 100,000, crashed before 125,000", 14)
    for c in (0, 25000, 50000, 75000, 100000, 125000):
        g.text(x(c), 352, f"{c:,}", 12, "soft", "middle")
    g.save()


def arch_store():
    g = Svg("arch-store", 720, 300, "Architecture of stage 2. Clients send reads and orders to one app server. A read cache answers 93% of reads; the rest go to Postgres. An order batcher saves many orders to Postgres in one commit. Postgres writes to its own uncached disk.")
    g.box(16, 108, 100, 84, "Clients", "reads", "and orders")
    g.zone(164, 20, 232, 260, "App server: 1 core")
    g.box(182, 56, 196, 88, "Read cache", "popular products in", "memory, for 10 s", new=True)
    g.box(182, 170, 196, 88, "Order batcher", "orders that arrive together", "are saved together", new=True)
    g.zone(512, 20, 192, 260, "Database server: 2 vCPUs")
    g.box(532, 76, 152, 72, "Postgres", "checks stock")
    g.disk(532, 186, 152, 76, "Own disk", "no host cache", new=True)
    g.arrow((116, 136), (140, 136), (140, 100), (178, 100))
    g.arrow((116, 164), (140, 164), (140, 214), (178, 214))
    g.arrow((378, 100), (528, 100)); g.text(454, 90, "7% of reads", 13, "soft", "middle")
    g.arrow((378, 214), (424, 214), (424, 128), (528, 128)); g.text(432, 168, "one save", 13, "soft"); g.text(432, 185, "per batch", 13, "soft")
    g.arrow((608, 148), (608, 184))
    g.save()


def arch_two():
    g = Svg("arch-two-servers", 720, 300, "Architecture of stage 4. Clients reach a load balancer, which spreads connections over two app servers. Each has its own read cache and order batcher. Both use the same Postgres database.")
    g.box(16, 118, 100, 64, "Clients")
    g.box(160, 118, 120, 64, "Load balancer", new=True)
    g.zone(328, 16, 190, 126, "App server 1")
    g.box(344, 48, 158, 78, "The whole app", "own cache", "own batcher")
    g.zone(328, 158, 190, 126, "App server 2")
    g.box(344, 190, 158, 78, "The whole app", "own cache", "own batcher", new=True)
    g.disk(576, 104, 128, 92, "Postgres", "one database", "for both")
    g.arrow((116, 150), (156, 150))
    g.arrow((280, 136), (304, 136), (304, 87), (340, 87)); g.arrow((280, 164), (304, 164), (304, 229), (340, 229))
    g.arrow((502, 87), (546, 87), (546, 136), (572, 136)); g.arrow((502, 229), (546, 229), (546, 164), (572, 164))
    g.save()


def arch_services():
    g = Svg("arch-services", 720, 320, "Architecture of stage 5. A gateway forwards reads to a catalog service with its own products database, and orders to an orders service with its own orders database. The orders service first asks the catalog to reserve stock, then saves the order. A crash between the two leaves stock reserved with no order.")
    g.box(16, 128, 92, 64, "Clients")
    g.box(156, 120, 112, 80, "Gateway", "extra hop", new=True)
    g.box(352, 40, 160, 80, "Catalog service", "products, stock", "read cache", new=True)
    g.box(352, 208, 160, 80, "Orders service", "order batcher", new=True)
    g.disk(584, 40, 120, 80, "Products", "database")
    g.disk(584, 208, 120, 80, "Orders", "database", new=True)
    g.arrow((108, 160), (152, 160))
    g.arrow((268, 146), (304, 146), (304, 80), (348, 80)); g.text(296, 108, "reads", 13, "soft", "end")
    g.arrow((268, 174), (304, 174), (304, 248), (348, 248)); g.text(296, 222, "orders", 13, "soft", "end")
    g.arrow((432, 208), (432, 124), color="orange"); g.text(422, 168, "1. reserve stock", 13, "ink", "end")
    g.arrow((512, 80), (580, 80))
    g.arrow((512, 248), (580, 248), color="orange"); g.text(546, 238, "2. save", 13, "ink", "middle")
    g.text(446, 160, "A crash between 1 and 2 leaves", 13, "ink"); g.text(446, 178, "stock reserved for no order", 13, "ink")
    g.save()


def arch_chat():
    g = Svg("arch-chat", 720, 250, "Architecture of stage 6. A sender's message goes to the chat server, is saved to Postgres together with others, and only then is delivered to everyone connected to the room.")
    g.box(16, 36, 148, 60, "Sender")
    g.box(16, 154, 148, 60, "Room members", "including the sender")
    g.zone(240, 16, 236, 218, "Chat server: 1 core, 2 GB")
    g.box(258, 48, 200, 70, "Batcher", "messages saved together")
    g.box(258, 146, 200, 70, "Rooms, in memory", "who is connected where")
    g.disk(576, 40, 128, 88, "Postgres", "every message")
    g.arrow((164, 66), (254, 66)); g.text(202, 57, "1. send", 13, "ink", "middle")
    g.arrow((458, 83), (572, 83)); g.text(524, 74, "2. save", 13, "ink", "middle")
    g.arrow((358, 118), (358, 142)); g.text(368, 136, "saved", 13, "soft")
    g.arrow((258, 184), (168, 184)); g.text(202, 175, "3. deliver", 13, "ink", "middle")
    g.save()


(HERE / "img").mkdir(exist_ok=True)
for draw in (writes, services, stalls, chat, arch_store, arch_two, arch_services, arch_chat):
    draw()
print("drew", len(list((HERE / "img").glob("*.svg"))), "files")
