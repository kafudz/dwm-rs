# Text-based bar status controls

The compact right-hand status cluster is rendered as text rather than Nerd Font
status glyphs:

- `WIFI`, `LAN`, `WAIT`, or `OFF` for network state.
- `VOL` or `MUTE` for audio state.
- `PWR` when a battery is detected.

The labels retain the existing actions: network opens the network popup,
`VOL`/`MUTE` opens the volume popup, and `PWR` opens the existing system popup.
`PWR` is used instead of `BAT`, and no CPU/memory/load or network transfer-rate
fields are added.

Each label's width is measured with the active bar font. Rendering, popup
underlines, and mouse hit-testing use the same width, horizontal padding, and
gap calculations, so variable-width labels remain correctly clickable.

The separate launcher, clock, Caps Lock indicator, and third-party system-tray
icons are not status-cluster controls. The launcher and centered clock each
reserve a 20 px square icon cell at the 96-DPI, 36 px reference bar size; the
cells scale with bar height and DPI, and shrink on short bars to keep vertical
insets. Their glyphs are fitted inside the cells, and launcher/clock hit-testing
uses the same cell geometry as drawing.
