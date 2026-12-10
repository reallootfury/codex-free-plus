# Codex Free Plus desktop interface

Direction: native engineering console, calm macOS-inspired workbench, not a
marketing dashboard. Operators inspect bridge readiness, start/stop the owned
process, select their workspace, tune resources, and diagnose recall.

Domain: terminal, tunnel, process, archive, repository, diagnostics, command
policy. Color world: graphite, charcoal, black ink, uncoated white paper and
neutral gray. All structural colors have equal RGB channels; no blue/green
surface tints. Restrict semantic color to a small meaningful status indicator.
Signature: persistent process-control bar plus local workspace and lifecycle
evidence; never portray reported tunnel readiness as verified remote access.
Reject decorative charts, emoji/symbol-font navigation, and heavy browser
runtimes just for aesthetic parity.

Use the six established Mac pages and the existing semantic palette in
`packaging/control_panel.py`. SwiftUI remains the native Mac implementation.
Portable density: 4-pixel rhythm, 24px page inset, 16px section and card
spacing, 224px baseline sidebar (grow for text), 12px rail inset. Default OS
font; 22pt page title, 20pt metric, 12pt section, 10pt body, 9pt meta. Technical
events use the system fixed-width font. One accent, quiet surface layers,
thin outlines; no decorative shadows or motion. Page titles align directly
with content, without decorative heading icons; icons remain in navigation.

`packaging/desktop_style.py` owns original line icons, rounded button
sprites, focus/hover/pressed/disabled drawing, and slim native scrollbars.
Cards use native flat borders. Large image-based cards and scrollbar thumbs
are deliberately prohibited: measured WSLg mapping and page switches were
substantially slower than the native controls.
Use normal ttk widgets, not click-only canvas controls. Image data and shape
masks have bounded caches; reuse Tk images when changing themes. The toolbar
buttons have separate backgrounds to avoid corner artifacts. Do not add
runtime asset downloads, fonts, animations, or a webview without measurement.

Verification: actual mapped synthetic panel in both themes at 900x590 and
1040x740, all six pages, keyboard reveal, disabled controls and scrolling;
inspect screenshots of the actual app, especially brand and metric text.
Do not claim Windows pixel parity from WSL or synthetic mockups alone.
