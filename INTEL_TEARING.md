# Tearing on Intel graphics

dwm-rs hands every frame to X Present, which either flips the buffer (tear-free)
or copies it. The journal says which one the server uses:

    journalctl --user -b | grep -E "Present|screen rows"

* `Present is page-flipping frames (tear-free path confirmed)`: nothing to do.
* `Present is copying frames ...`: the driver refuses flips; a copy can still
  tear because the server executes it a little after the vertical blank starts.
* `screen rows are N bytes, not a multiple of 256`: typical reason for the
  refusal. The flip needs the buffer pitch to equal the scanout pitch, and Intel
  scanout rows are 256-byte aligned (1366, 2256, 1600x... panels are affected;
  1920 and 2560 are not).

## What helps when frames are copied

1. `xf86-video-intel` with `TearFree` (`contrib/xorg/20-intel-sna.conf`). The
   server then keeps its own tear-free scanout, independent of the compositor.
2. A newer X server whose `modesetting(4)` documents `TearFree`
   (`contrib/xorg/20-intel-modesetting.conf`).
3. Kernel parameters, if the tear lines or flicker appear after sleep or only on
   battery: `i915.enable_psr=0` and/or `i915.enable_fbc=0`. Panel Self Refresh
   and frame-buffer compression are common causes of stripes on laptops.
4. A Vulkan or GL swapchain allocates scanout-capable buffers and lets the
   server flip any screen size. dwm-rs does not use it: it needs unsafe FFI,
   which the project forbids.

Send the journal lines above when reporting tearing: they show which case it is.

## Enable Xorg TearFree for the Intel modesetting driver

The built-in dwm-rs compositor synchronizes with Present, but the X server can
still downgrade the compositor's full-screen buffer to a copy. Xorg's driver
level `TearFree` shadow scanout is the hardware-driver fallback for that case.

For the default `modesetting` driver, install the included configuration
(only one Intel device configuration should be active):

```sh
sudo install -Dm644 contrib/xorg/20-intel-modesetting.conf \\
  /etc/X11/xorg.conf.d/20-intel-modesetting.conf
```

Log out of the X session and restart Xorg. Check the Xorg log for the
modesetting driver and TearFree initialization. If your installed
`modesetting(4)` driver says `TearFree` is an unknown option, comment that
option out; use the `20-intel-sna.conf` file only if you deliberately use
`xf86-video-intel` (do not install both snippets).

This setting is Xorg-side and is not applied merely by rebuilding dwm-rs.
