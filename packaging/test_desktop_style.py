import gc
import hashlib
import tempfile
import unittest
import os
import sys
import time
from pathlib import Path
from unittest.mock import patch

from desktop_style import (ICONS, apply_combobox_palette, rounded_mask, rounded_data,
                           icon_mask, icon_data, update_event_text)
from control_panel import build_panel, PANEL_PALETTES, PAGES


class RasterTests(unittest.TestCase):
    def test_event_log_appends_only_new_lines_and_preserves_reading_position(self):
        from unittest.mock import Mock
        widget = Mock()
        widget.yview.return_value = (.2, .6)
        previous = tuple(f"event {i}" for i in range(64))
        current = previous[1:] + ("new event",)
        update_event_text(widget, previous, current, 1)
        widget.delete.assert_called_once_with("1.0", "2.0")
        widget.insert.assert_called_once_with("end-1c", "\nnew event")
        widget.see.assert_not_called()
        widget.reset_mock()
        update_event_text(widget, current, current, 1)
        self.assertEqual(widget.mock_calls, [])
        widget.yview.return_value = (.5, 1.0)
        update_event_text(widget, ("a",), ("a", "b"), 1)
        widget.delete.assert_not_called()
        widget.insert.assert_called_once_with("end-1c", "\nb")
        widget.see.assert_called_once_with("end")

    def test_event_log_falls_back_when_history_cannot_be_reconciled(self):
        from unittest.mock import Mock
        widget = Mock()
        widget.yview.return_value = (0, 1)
        update_event_text(widget, ("old", "event"), ("new", "history"), 1)
        widget.delete.assert_called_once_with("1.0", "end")
        widget.insert.assert_called_once_with("1.0", "new\nhistory")

    def test_raster_matches_exact_reference_at_four_scales(self):
        # Independent exhaustive reference, using rational projection rather
        # than the renderer's integer cross-products and bounded stroke boxes.
        def reference(name, size):
            segments = [(a,b) for path in ICONS[name] for a,b in zip(path,path[1:])]
            result = bytearray()
            # Evaluate squared projection distances on an exact common grid.
            for py in range(size):
                for px in range(size):
                    count = 0
                    for sx,sy in ((1,1),(3,1),(1,3),(3,3)):
                        for (ax,ay),(bx,by) in segments:
                            x,y = 4*(4*px+sx)-ax*size,4*(4*py+sy)-ay*size
                            dx,dy = (bx-ax)*size,(by-ay)*size
                            length = dx*dx+dy*dy
                            dot = x*dx+y*dy
                            distance = x*x+y*y
                            if length and 0 < dot < length:
                                # Compare squared projection distance by
                                # clearing its denominator independently.
                                hit = (distance*length-dot*dot)*625 <= 324*size*size*length
                            elif length and dot >= length:
                                hit = ((x-dx)**2+(y-dy)**2)*625 <= 324*size*size
                            else:
                                hit = distance*625 <= 324*size*size
                            if hit:
                                count += 1
                                break
                    result.append(round(255*count/4))
            return bytes(result)
        digest=hashlib.sha256()
        for name in ("Workspace", "Performance", "Memory", "Storage", "Diagnostics", "Settings", "Profiles", "Integrations"):
            for size in (18,30,36,60):
                mask = icon_mask(name,size)
                self.assertEqual(mask, reference(name,size), (name,size))
                if name not in ("Profiles", "Integrations"):
                    digest.update(mask)
        self.assertEqual(digest.hexdigest(),"6c7a2aef290bddcf8d1bdbfde899d719181ba25810e9f839e1bdad2e84c33a43")

    def test_integrations_icon_has_visible_pixels_at_four_scales(self):
        for size in (18, 30, 36, 60):
            mask = icon_mask("Integrations", size)
            self.assertEqual(len(mask), size * size)
            self.assertTrue(any(mask))
            self.assertTrue(any(value == 0 for value in mask))

    def test_bounded_geometry_and_sprite_caches(self):
        rounded_mask.cache_clear()
        rounded_data.cache_clear()
        icon_mask.cache_clear()
        icon_data.cache_clear()
        size, radius = 19, 7
        mask = rounded_mask(size,radius)
        self.assertEqual(len(mask),size*size)
        self.assertEqual(mask[0],(0,0))
        self.assertEqual(mask[size//2],(0,4))
        self.assertEqual(mask[(size//2)*size+size//2],(4,0))
        a=rounded_data(size,radius,"#ffffff","#000000","#111111")
        b=rounded_data(size,radius,"#000000","#ffffff","#222222")
        self.assertNotEqual(a,b)
        self.assertEqual(rounded_data(size,radius,"#ffffff","#000000","#111111"),a)
        self.assertEqual(rounded_mask.cache_info().misses,1)
        self.assertEqual(rounded_data.cache_info().hits,1)
        for name in ICONS:
            alpha=icon_mask(name,18)
            self.assertEqual(len(alpha),324)
            self.assertIn(0,alpha)
            self.assertIn(255,alpha)
            self.assertNotEqual(icon_data(name,18,"#111111"),icon_data(name,18,"#ffffff"))
        self.assertEqual(icon_mask.cache_info().misses,len(ICONS))


class ComboboxThemeTests(unittest.TestCase):
    def test_existing_combobox_popdown_tracks_theme(self):
        try:
            import tkinter as tk
            from tkinter import ttk
        except ImportError as exc:
            self.skipTest(f"Tk runtime unavailable: {exc}")
        try:
            root = tk.Tk()
        except tk.TclError as exc:
            self.skipTest(f"Tk display unavailable: {exc}")
        root.withdraw()
        try:
            ttk.Style(root).theme_use("clam")
            frame = ttk.Frame(root)
            picker = ttk.Combobox(frame, state="readonly")
            unopened = ttk.Combobox(frame, state="readonly")
            tk_call = root.tk.call
            apply_combobox_palette(root, PANEL_PALETTES["Light"])
            popdown = tk_call("ttk::combobox::PopdownWindow", picker)
            options = {"background": "surface", "foreground": "fg",
                       "selectbackground": "accent", "selectforeground": "on_accent"}

            def check_colors(window, theme):
                for option, role in options.items():
                    expected = PANEL_PALETTES[theme][role]
                    self.assertEqual(tk_call(window + ".f.l", "cget", "-" + option), expected)

            check_colors(popdown, "Light")
            apply_combobox_palette(root, PANEL_PALETTES["Dark"])
            check_colors(popdown, "Dark")
            self.assertFalse(root.tk.getboolean(tk_call("winfo", "exists", f"{unopened}.popdown")))
            new_popdown = tk_call("ttk::combobox::PopdownWindow", unopened)
            check_colors(new_popdown, "Dark")
            apply_combobox_palette(root, PANEL_PALETTES["Light"])
            check_colors(popdown, "Light")
            check_colors(new_popdown, "Light")
        finally:
            root.destroy()


class MappedDesktopTests(unittest.TestCase):
    def test_native_states_layout_and_reused_images(self):
        try:
            import tkinter as tk
            from tkinter import font, ttk
        except ImportError as exc:
            self.skipTest(f"Tk runtime unavailable: {exc}")
        gc.collect()
        try:
            root=tk.Tk()
        except tk.TclError as exc:
            self.skipTest(f"Tk display unavailable: {exc}")
        with tempfile.TemporaryDirectory() as directory:
            root.withdraw()
            ui=build_panel(root,Path(directory)/"preferences.json")
            try:
                for key in ("binary","project","config"):
                    ui["variables"][key].set("/example/"+key)
                root.deiconify()
                root.update()
                # Exercise Tcl's actual text indices, including eviction
                # from the bounded ring and a sequence of duplicate events.
                log = tk.Text(root, height=3, state="disabled")
                previous = tuple(f"event {i}" for i in range(64))
                update_event_text(log, (), previous, 64, initial=True)
                current = previous[2:] + ("same", "same")
                update_event_text(log, previous, current, 2)
                self.assertEqual(log.get("1.0", "end-1c"), "\n".join(current))
                self.assertEqual(log.cget("state"), "disabled")
                log.destroy()
                design=ui["design"]
                ids={key:str(value) for key,value in design.images.items()}
                self.assertEqual(len(ids),2*len(PAGES))
                self.assertEqual(design.style.layout("Nav.TButton"), design.style.layout("TButton"))
                self.assertFalse(any(isinstance(key,tuple) and key[-1]=="heading" for key in ids))
                self.assertEqual(design.style.layout("Card.TFrame")[0][0],"Frame.border")
                self.assertEqual(design.style.layout("Vertical.TScrollbar")[0][1]["children"][0][0],"Vertical.Scrollbar.thumb")
                with patch.object(design,"image",wraps=design.image) as draw:
                    ui["variables"]["appearance"].set(ui["variables"]["appearance"].get())
                    root.update()
                    draw.assert_not_called()
                for dimensions in ("900x590","1040x740"):
                    root.geometry(dimensions)
                    for theme in ("Light","Dark"):
                        ui["variables"]["appearance"].set(theme)
                        for name in PAGES:
                            ui["select_page"](name)
                            root.update()
                            page=ui["pages"][name]
                            self.assertTrue(page.winfo_ismapped())
                            self.assertEqual(bool(ui["console_text"].winfo_ismapped()), name == "Settings")
                            if name == "Settings":
                                self.assertGreaterEqual(ui["console"].winfo_rooty(),
                                    ui["setup_card"].winfo_rooty()+ui["setup_card"].winfo_height())
                            self.assertGreater(ui["page_canvas"].winfo_height(), 90)
                            self.assertEqual([key for key,panel in ui["pages"].items() if panel.winfo_ismapped()],[name])
                            self.assertGreaterEqual(page.winfo_width(),page.winfo_reqwidth())
                            self.assertGreaterEqual(ui["brand"].winfo_width(),ui["brand"].winfo_reqwidth())
                            self.assertEqual(ui["nav"][name].cget("style"),"Selected.Nav.TButton")
                            self.assertGreater(ui["nav"][name].winfo_height(),24)
                        self.assertEqual(ids,{key:str(value) for key,value in design.images.items()})
                # Native scrollbar hit-testing and dragging, not just drawing.
                root.geometry("900x590")
                ui["select_page"]("Settings")
                root.update()
                canvas=ui["page_canvas"]
                scroll=ui["page_scroll"]
                self.assertFalse(scroll.instate(["disabled"]))
                x=scroll.winfo_width()//2
                y=10
                self.assertTrue(scroll.identify(x,y).endswith("thumb"))
                scroll.event_generate("<ButtonPress-1>",x=x,y=y)
                scroll.event_generate("<B1-Motion>",x=x,y=y+60)
                scroll.event_generate("<ButtonRelease-1>",x=x,y=y+60)
                root.update()
                self.assertGreater(canvas.yview()[0],0)
                canvas.yview_moveto(0)
                # Native font metrics can put the same Settings control inside
                # the viewport. Give it a known offscreen position for focus.
                focus_target = ui["command_button"]
                focus_target.master.grid_configure(pady=(canvas.winfo_height(), 0))
                root.update()
                viewport_bottom = canvas.winfo_rooty() + canvas.winfo_height()
                self.assertGreaterEqual(focus_target.winfo_rooty(), viewport_bottom)
                focus_target.event_generate("<FocusIn>")
                root.update()
                self.assertGreater(canvas.yview()[0], 0)
                self.assertGreaterEqual(focus_target.winfo_rooty(), canvas.winfo_rooty())
                self.assertLessEqual(focus_target.winfo_rooty() + focus_target.winfo_height(), viewport_bottom)
                self.assertTrue(ui["stop_button"].instate(["disabled"]))
                self.assertTrue(ui["restart_button"].instate(["disabled"]))
                self.assertFalse(ui["start_button"].instate(["disabled"]))
                style = ttk.Style(root)
                title_font = style.lookup("Title.TLabel", "font")
                body_font = style.lookup(".", "font")
                family = font.nametofont("TkDefaultFont", root=root).actual("family")
                style.configure("Title.TLabel", font=(family, 36, "bold"))
                style.configure(".", font=(family, 16))
                ui["select_page"]("Performance")
                root.update()
                page = ui["pages"]["Performance"]
                horizontal = ui["horizontal_scroll"]
                self.assertGreaterEqual(page.winfo_width(), page.winfo_reqwidth())
                self.assertEqual(bool(horizontal.winfo_manager()), ui["page_host"].winfo_width() > canvas.winfo_width())
                style.configure("Title.TLabel", font=title_font)
                style.configure(".", font=body_font)
                root.update()
                regular_width = page.winfo_width()
                regular_scroll = bool(horizontal.winfo_manager())
                original_minimum = page.columnconfigure(0)["minsize"]
                # Make the current page wider without resizing the root or
                # remapping the page, then make sure the extent contracts too.
                page.columnconfigure(0, minsize=max(regular_width, canvas.winfo_width()) + 64)
                root.update()
                self.assertGreaterEqual(page.winfo_width(), page.winfo_reqwidth())
                self.assertGreater(page.winfo_width(), regular_width)
                self.assertTrue(horizontal.winfo_manager())
                self.assertLess(canvas.xview()[1], 1)
                page.columnconfigure(0, minsize=original_minimum)
                root.update()
                self.assertEqual(page.winfo_width(), regular_width)
                self.assertEqual(bool(horizontal.winfo_manager()), regular_scroll)
            finally:
                root.destroy()
        gc.collect()


if __name__=="__main__":
    unittest.main()
