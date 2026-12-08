# Xorg tear-free configuration

For Intel graphics using the default `modesetting` driver, install
`20-intel-modesetting.conf` into `/etc/X11/xorg.conf.d/` and restart Xorg.
It enables the driver-level `TearFree` shadow scanout where supported.

`20-intel-sna.conf` is an alternative for the legacy `xf86-video-intel`
driver. Do not install both device snippets. If the modesetting driver on your
system reports `TearFree` as an unknown option, comment it out and consult
`man modesetting`.

This is an Xorg configuration, not a dwm-rs runtime toggle. It is useful when
Present/compositor frames are copied instead of page-flipped, a path that can
still show tearing even when the WM schedules frames for vblank.
