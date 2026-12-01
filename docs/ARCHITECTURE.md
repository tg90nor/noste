# Nøste — Architecture

## 1. Overview

```
 ┌───────────────────────── host compositor (Hyprland / KWin / Sway) ──────────┐
 │   xdg_toplevel "noste"                                                       │
 │   ├─ root surface: black single-pixel buffer, viewported to window size      │
 │   └─ game subsurface: composited buffer OR the game's own dmabuf (passthrough)│
 └──────────────▲───────────────────────────────────────────────────────────────┘
                │ wayland-client (SCTK)
 ┌──────────────┴──────────────── noste ───────────────────────────────────────┐
 │  host/      HostWindow, HostSeat (keyboard, pointer, constraints, relative), │
 │             HostData (clipboard), HostIdle                                  │
 │  core/      State, Geometry (transform), WindowPolicy, FramePacer, Cursor   │
 │  render/    Compositor (GLES), Passthrough, BufferPool (GBM dmabufs)        │
 │  server/    Smithay handlers: compositor, xdg-shell, dmabuf, seat,          │
 │             pointer-constraints, relative-pointer, viewporter,              │
 │             data-device, idle-inhibit, xwayland-shell, output              │
 │  xwayland/  Xwayland process + X11Wm                                        │
 │  launch/    CLI, child process, env, exit code                              │
 └──────────────▲───────────────────────────────────────────────────────────────┘
                │ wayland-server (Smithay)          X11 (via Xwayland)
           native Wayland games                 Proton / X11 games
```

One process, one `calloop` event loop. The host `wl_display` connection and the
nested Wayland socket are both event sources on that loop. There are no threads
apart from Xwayland, which is a separate process.

## 2. Host side (SCTK)

- **Window**: `xdg_toplevel` with `zxdg_decoration_manager_v1` (server-side
  decorations). `app_id = "noste"`, title `"Nøste"`. Tracks the configured
  logical size, `activated` and `fullscreen` states.
- **Scale**: `wp_fractional_scale_v1` gives the preferred scale. The physical
  size is `round(logical × scale)`. Buffers are physical-sized, and
  `wp_viewporter` maps them to the logical size.
- **Background and bars**: the root surface holds a `wp_single_pixel_buffer_v1`
  black pixel, viewported to the window size. This costs nothing on the GPU.
- **Content**: a sync-mode `wl_subsurface` placed at the fit/integer rect, with
  its own viewport. It receives either the composited buffer or, in
  passthrough, the client's buffer.
- **Buffers to the host**: `zwp_linux_dmabuf_v1`. We read the host's dmabuf
  feedback to get the **main device** and the format/modifier table. This
  decides which render node we use and what we advertise to nested clients.
- **Seat**: `wl_keyboard` (keymap and repeat info forwarded), `wl_pointer`,
  `zwp_pointer_constraints_v1`, `zwp_relative_pointer_manager_v1`,
  `wp_cursor_shape_v1` (where useful for hiding or default cursors).
- **Data**: `wl_data_device` for clipboard.
- **Idle**: `zwp_idle_inhibit_manager_v1`.

Why not Smithay's `winit` backend: it hides the host `wl_surface`, so we can't
do subsurface passthrough, viewporter, single-pixel bars, constraints with
regions, clipboard or idle inhibit. A dedicated SCTK host backend is required.

## 3. Nested side (Smithay)

Globals we offer: `wl_compositor`, `wl_subcompositor`, `xdg_wm_base`,
`zxdg_decoration_manager_v1` (always answers server-side, then draws no decorations),
`zwp_linux_dmabuf_v1` (v4+ with feedback that mirrors the host's main device
and formats), `wl_shm`, `wl_seat`, `wl_output` (one mode `w×h`, scale 1),
`zwp_pointer_constraints_v1`, `zwp_relative_pointer_manager_v1`,
`wp_viewporter`, `wp_fractional_scale_v1` (always 1.0),
`wl_data_device_manager`, `zwp_idle_inhibit_manager_v1`, `xwayland_shell_v1`,
`zwp_xwayland_keyboard_grab_manager_v1`, `wp_presentation` (not in v1),
`wp_linux_drm_syncobj_v1` (M8).

The nested socket is placed in `$XDG_RUNTIME_DIR` (`noste-N`). The child gets
`WAYLAND_DISPLAY=noste-N` and `DISPLAY=:M`. Every other environment variable
(locale, `XDG_*`, Steam vars) is inherited.

## 4. Core

### 4.1 Geometry

A pure module that takes `(game w×h, window physical Wp×Hp, scale, mode)` and
returns the content rect, the scale factor, and the forward and inverse point
transforms. It is used by the renderer, the host subsurface placement, input
mapping and the confine region. It has the most unit tests in the codebase.

### 4.2 WindowPolicy

A pure state machine fed with map, unmap, configure, parent/transient and type
events from both xdg-shell and X11Wm. It outputs the game window, the stacking
order, the focus target, and the configures to send (§3.4 in PLAN). Keeping it
free of Smithay types means it can be unit tested.

### 4.3 Input routing

```
host wl_keyboard ──► [Super+F filter] ──► Smithay KeyboardHandle ──► focus
host wl_pointer (abs) ──► inverse transform ──► (in bars? drop) ──► PointerHandle
host relative_pointer ──► (lock mode) virtual cursor += delta/scale, clamp
                          └─► PointerHandle::relative_motion + motion
nested constraint request ──► mapped to host lock/confine (region transformed)
host leave/deactivate ──► release held keys/buttons, drop nested constraints
```

### 4.4 Cursor

- Default and confine modes: the client's cursor surface (Wayland
  `set_cursor` / Xwayland cursor) is re-attached as the host cursor surface
  (shm copy, scaled for host scale). A hidden cursor maps to a null host cursor.
- Lock mode: the host hides the cursor, and Nøste draws the client's cursor
  image at the virtual position in game space. This forces the composite path,
  unless the cursor is hidden (typical for FPS games). Later optimization: a
  second host subsurface for the cursor, which keeps passthrough possible.

### 4.5 FramePacer

It holds pending nested frame callbacks. They are released when the host frame
callback fires, but no faster than `1/r` (or `1/o` when not activated). In
passthrough, the host callback comes from the content subsurface.

## 5. Rendering: the hybrid path

Each commit cycle, we choose one of two paths:

**Passthrough** is used if all of these hold:
1. Exactly one visible surface: the game window's root surface, with no
   subsurfaces, popups, dialogs or override-redirect windows mapped above it.
2. Its buffer is a dmabuf whose format and modifier are in the host's feedback
   table.
3. The cursor is drawn by the host or hidden (not in lock mode with a visible
   cursor).
4. The scaling mode is `fit`, or `integer` at exactly 1×. The host's filter is
   uncontrolled (in practice linear), which matches `fit`.
5. The buffer size equals the game size (no client-side viewport or crop surprises).

Then the client's dmabuf is imported into the host as a `wl_buffer`, attached to
the content subsurface, viewported to the content rect, and committed. **Buffer
release forwarding**: the nested client's buffer is only released when the host
releases our proxy `wl_buffer`. Imported host buffers are cached per client
buffer.

**Composite** is used otherwise. We render with Smithay's `GlesRenderer` (EGL on
the host's main-device render node) into a GBM-allocated dmabuf from a small
pool (triple-buffered, sized to the content rect in physical pixels). The pool
is reallocated on resize. Nearest or linear sampling follows the mode. Bars are
not rendered, because the root surface provides them.

Switching between paths happens at frame boundaries. Both paths use the same
subsurface and geometry, so a switch is just a different buffer attached to the
same surface.

**Sync**: v1 relies on implicit sync (dmabuf fences). M8 adds
`wp_linux_drm_syncobj_v1`: acquire and release points from nested clients are
passed through to the host in passthrough, and in composite mode we wait on
them and signal our own.

## 6. Xwayland

- Started with Smithay's `XWayland` helper after the first host configure (so
  the output size is known). Runs rootless, with `-force-xrandr-emulation`
  semantics provided by Xwayland and our single-mode `wl_output`.
- `X11Wm` handles map/configure requests and reports them to WindowPolicy.
  The game window is configured to `(0,0,w,h)`. `_NET_WM_STATE_FULLSCREEN` is
  honored as a game-window hint.
- X11 pointer grabs are mapped to nested pointer constraints by Xwayland, which
  then go through the normal forwarding path.
- Clipboard: X11Wm selection ⇄ Smithay selection ⇄ host.

## 7. Process lifecycle

1. Parse the CLI, then connect to the host and create the window.
2. Wait for the first configure, then fix the game size.
3. Create the nested socket, start Xwayland, and wait until it's ready.
4. Spawn the child with the environment set, and watch its pid (pidfd on calloop).
5. When the child exits, terminate remaining clients and Xwayland, then exit
   with the child's code. If the host window is closed, send SIGTERM to the
   child, wait for a grace period, then SIGKILL.

## 8. Crates (tentative)

`smithay` (server, renderer, xwayland, backend::allocator::gbm),
`smithay-client-toolkit` + `wayland-client` + `wayland-protocols`, `calloop`,
`xkbcommon`, `clap` (with custom handling for gamescope-compat), `tracing`.
