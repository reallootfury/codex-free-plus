"""Small, dependency-free Tk image elements; native ttk controls retain behavior."""
import base64
import math
import struct
import zlib
from functools import lru_cache


# Original 16-unit line icons, independent of installed symbol fonts.
ICONS = {
    "Workspace": (((2, 3), (14, 3), (14, 13), (2, 13), (2, 3)),
                  ((4, 6), (6, 8), (4, 10)), ((8, 10), (11, 10))),
    "Profiles": (((2, 2), (14, 2), (14, 7), (2, 7), (2, 2)),
                 ((2, 9), (14, 9), (14, 14), (2, 14), (2, 9)),
                 ((4, 4), (5, 4)), ((4, 11), (5, 11))),
    "Integrations": (((3, 6), (6, 3), (10, 3), (10, 6), (13, 6), (13, 10), (10, 13),
                      (6, 13), (6, 10), (3, 10), (3, 6)), ((6, 6), (10, 10))),
    "Performance": (((2, 12), (2, 8), (4, 4), (8, 2), (12, 4), (14, 8), (14, 12)),
                    ((8, 9), (11, 5)), ((2, 12), (14, 12))),
    "Memory": (((3, 2), (12, 2), (12, 14), (3, 14), (3, 2)),
               ((5, 5), (10, 5)), ((5, 8), (10, 8)), ((5, 11), (9, 11))),
    "Storage": (((2, 5), (4, 2), (12, 2), (14, 5), (14, 13), (2, 13), (2, 5), (14, 5)),
                ((4, 10), (5, 10)), ((8, 10), (12, 10))),
    "Diagnostics": (((1, 8), (4, 8), (6, 3), (9, 13), (11, 8), (15, 8)),),
    "Settings": (((2, 4), (14, 4)), ((2, 8), (14, 8)), ((2, 12), (14, 12)),
                 ((5, 2), (5, 6)), ((11, 6), (11, 10)), ((6, 10), (6, 14))),
}


def rgb(color):
    return tuple(int(color[i:i+2], 16) for i in (1, 3, 5))


def png_data(size, rows):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    return base64.b64encode(
        b"\x89PNG\r\n\x1a\n" +
        chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)) +
        chunk(b"IDAT", zlib.compress(b"".join(b"\0" + bytes(row) for row in rows))) +
        chunk(b"IEND", b"")
    ).decode("ascii")


@lru_cache(maxsize=8)
def rounded_mask(size, radius):
    def distance(x, y):
        return math.hypot(max(radius-x, x-(size-radius), 0),
                          max(radius-y, y-(size-radius), 0))
    mask = []
    for y in range(size):
        for x in range(size):
            border = inside = 0
            for dx, dy in ((.25,.25),(.75,.25),(.25,.75),(.75,.75)):
                px, py = x+dx, y+dy
                d = distance(px, py)
                if d <= radius:
                    if d <= radius-1 and 1 <= px <= size-1 and 1 <= py <= size-1:
                        inside += 1
                    else:
                        border += 1
            mask.append((inside,border))
    return tuple(mask)


@lru_cache(maxsize=96)
def rounded_data(size, radius, fill, outline, background=None):
    """Nine-slice sprite: antialiased alpha corners, one-pixel outline."""
    inner, outer = rgb(fill), rgb(outline)
    base = rgb(background) if background else None
    mask = rounded_mask(size,radius)
    # There are at most fifteen distinct combinations of four subsamples.
    # Compute RGBA once for each combination rather than once per pixel.
    colors = {}
    for inside,border in set(mask):
        count = inside+border
        if base:
            channels = [round((a*inside+b*border+c*(4-count))/4) for a,b,c in zip(inner,outer,base)]
            alpha = 255
        else:
            channels = [round((a*inside+b*border)/count) if count else 0 for a,b in zip(inner,outer)]
            alpha = round(count*255/4)
        colors[inside,border] = bytes((*channels,alpha))
    rows = []
    for y in range(size):
        rows.append(b"".join(colors[pixel] for pixel in mask[y*size:(y+1)*size]))
    return png_data(size, rows)


@lru_cache(maxsize=32)
def icon_mask(name, size):
    # Rasterize only each stroke's padded bounding box. Four bits record
    # the union of the four coverage samples; overlaps cannot darken a pixel.
    coverage = bytearray(size*size)
    samples = ((4,4),(12,4),(4,12),(12,12))
    # Coordinates are scaled by size; the radius is exactly 18/25.
    radius_sq = 324 * size * size
    denominator = 400
    for path in ICONS[name]:
        for (ax,ay),(bx,by) in zip(path,path[1:]):
            dx,dy=bx-ax,by-ay
            length_sq=dx*dx+dy*dy
            end_dot=length_sq*size
            line_radius_sq=radius_sq*length_sq
            ax_scaled,ay_scaled=ax*size,ay*size
            bx_scaled,by_scaled=dx*size,dy*size
            x0=max(0,((25*min(ax,bx)-18)*size)//denominator-1)
            x1=min(size,-(-((25*max(ax,bx)+18)*size)//denominator)+1)
            y0=max(0,((25*min(ay,by)-18)*size)//denominator-1)
            y1=min(size,-(-((25*max(ay,by)+18)*size)//denominator)+1)
            for py in range(y0,y1):
                row_y=16*py-ay_scaled
                for px in range(x0,x1):
                    index=py*size+px
                    bits=coverage[index]
                    if bits==15:
                        continue
                    for k,(sx,sy) in enumerate(samples):
                        bit=1<<k
                        if bits&bit:
                            continue
                        x,y=16*px+sx-ax_scaled,row_y+sy
                        dot=x*dx+y*dy
                        if dot<=0:
                            hit=625*(x*x+y*y)<=radius_sq
                        elif dot>=end_dot:
                            u,v=x-bx_scaled,y-by_scaled
                            hit=625*(u*u+v*v)<=radius_sq
                        else:
                            cross=x*dy-y*dx
                            hit=625*cross*cross<=line_radius_sq
                        if hit:
                            bits|=bit
                    coverage[index]=bits
    alpha=bytes(round(255/4*i.bit_count()) for i in range(16))
    return bytes(coverage).translate(alpha+bytes(240))


@lru_cache(maxsize=64)
def icon_data(name, size, color):
    ink = rgb(color)
    mask = icon_mask(name,size)
    pixels = {alpha:bytes((*ink,alpha)) for alpha in set(mask)}
    rows = [b"".join(pixels[alpha] for alpha in mask[y*size:(y+1)*size])
            for y in range(size)]
    return png_data(size, rows)


class DesktopStyle:
    """One fixed image set per interpreter, reused on theme changes.

    No Canvas-based replacement buttons or periodic drawing. All input,
    keyboard, focus and disabled behavior stays in ttk.
    """
    def __init__(self, root, style):
        import tkinter as tk
        self.root, self.style, self.tk = root, style, tk
        self.images = {}
        self.palette = None
        self.scale = max(1, min(2, float(root.tk.call("tk", "scaling"))/(4/3)))
        self.radius = max(5, round(7*self.scale))

    def image(self, key, data):
        if key not in self.images:
            self.images[key] = self.tk.PhotoImage(master=self.root, data=data)
        else:
            self.images[key].configure(data=data)
        return self.images[key]

    def apply(self, palette):
        if palette == self.palette:
            return
        first = self.palette is None
        p = palette
        # Native ttk borders are dramatically cheaper than nine-slice PNG
        # elements on Windows and WSLg. Keep the semantic style colors and
        # keyboard focus, but only rasterize the small navigation icons.
        if first:
            layout = self.style.layout("TButton")
            for name in ("Accent.TButton", "Nav.TButton", "Selected.Nav.TButton",
                         "Toolbar.TButton", "Toolbar.Accent.TButton"):
                self.style.layout(name, layout)
        # Stretching image elements over large cards and long scroll tracks
        # dominates WSLg first paint. Keep native, flat card borders and the
        # native scrollbar thumb. Remove only the legacy arrow buttons.
        if first:
            for orientation in ("Vertical","Horizontal"):
                self.style.layout(f"{orientation}.TScrollbar",[(f"{orientation}.Scrollbar.trough",
                    {"sticky":"nswe","children":[(f"{orientation}.Scrollbar.thumb",{"sticky":"nswe"})]})])
        for name in ICONS:
            for role, scale in (("nav",18),("selected",18)):
                color=p["muted"] if role=="nav" else p["accent"]
                self.image((name,role),icon_data(name,round(scale*self.scale),color))
        self.palette = dict(palette)

    def icon(self, name, role):
        return self.images[(name,role)]


def apply_combobox_palette(root, palette):
    """Theme native dropdowns, including listboxes Tk already created."""
    colors = {"background": palette["surface"], "foreground": palette["fg"],
              "selectBackground": palette["accent"], "selectForeground": palette["on_accent"]}
    for option, color in colors.items():
        root.option_add(f"*TCombobox*Listbox.{option}", color)

    # The option database applies only when a widget is created. Tk keeps
    # an opened combobox's popdown listbox for later use.
    options = tuple(value for name, color in colors.items() for value in (f"-{name.lower()}", color))
    pending = root.winfo_children()
    while pending:
        widget = pending.pop()
        pending.extend(widget.winfo_children())
        if widget.winfo_class() == "TCombobox":
            listbox = f"{widget}.popdown.f.l"
            if root.tk.getboolean(root.tk.call("winfo", "exists", listbox)):
                root.tk.call(listbox, "configure", *options)


def set_scrollbar(scrollbar, first, last):
    """Reserve the scroll gutter without painting a full-height idle thumb."""
    position = (float(first),float(last))
    if getattr(scrollbar,"_cfp_position",None)==position:
        return
    scrollbar.set(*position)
    scrollbar._cfp_position=position
    disabled = position[0] <= 0 and position[1] >= 1
    if scrollbar.instate(["disabled"]) != disabled:
        scrollbar.state(["disabled" if disabled else "!disabled"])


def configure_table_styles(style, palette, family, scale):
    """Apply the same legible palette to every native inventory table."""
    surface, inset, fg, line, selected = (
        palette[key] for key in ("surface", "inset", "fg", "line", "selected")
    )
    # Clam has its own body, empty field, and heading colors. The global
    # widget palette does not override these defaults.
    style.configure("Treeview", background=inset, fieldbackground=inset, foreground=fg,
                    bordercolor=line, lightcolor=line, darkcolor=line, font=(family, 11),
                    rowheight=round(22 * scale))
    style.map("Treeview", background=[("selected", selected)], foreground=[("selected", fg)])
    style.configure("Treeview.Heading", background=surface, foreground=fg,
                    bordercolor=line, lightcolor=line, darkcolor=line,
                    font=(family, 11, "bold"), padding=(6, 8))
    style.map("Treeview.Heading", background=[("pressed", selected), ("active", selected)],
              foreground=[("pressed", fg), ("active", fg)])
    style.configure("CommandInventory.Treeview", rowheight=max(26, round(26 * scale)))


def update_event_text(widget, previous, current, appended, *, initial=False):
    """Apply only the changed suffix of the bounded lifecycle ring.

    Use the monotonic event revision to detect eviction even when messages
    repeat. Fall back to rebuilding if the expected overlap is inconsistent.
    Keep the reader's selection and scroll position on ordinary appends.
    """
    if not initial and previous == current:
        return
    follow = widget.yview()[1] >= .999
    drop = max(0, len(previous) + appended - len(current))
    retained = len(previous) - drop
    incremental = (not initial and 0 < retained <= len(current)
                   and appended > 0 and previous[drop:] == current[:retained])
    widget.configure(state="normal")
    try:
        if incremental:
            if drop:
                widget.delete("1.0", f"{drop+1}.0")
            tail = current[retained:]
            if tail:
                widget.insert("end-1c", "\n" + "\n".join(tail))
        else:
            widget.delete("1.0", "end")
            widget.insert("1.0", "\n".join(current) or "No managed server events yet.")
    finally:
        widget.configure(state="disabled")
    if follow:
        widget.see("end")
