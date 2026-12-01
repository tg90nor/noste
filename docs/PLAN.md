# Nøste — Project Plan

## 1. Goal

A nested Wayland compositor that runs one game inside a window on an existing
Wayland session. The game renders at a fixed resolution and is scaled into the
host window with black bars. Optionally the cursor is locked or confined to the
game.

## 2. Scope

### In scope (v1)

| Area | Decision |
|---|---|
| Language / libraries | Rust. **Smithay** for the server side (what games connect to), **smithay-client-toolkit (SCTK)** / `wayland-client` for the host side (our window on the parent compositor). |
| Clients | Native Wayland (xdg-shell) **and** X11 via Xwayland. |
| Window model | One "game" window scaled into the frame. Dialogs, popups and override-redirect windows are stacked on top of it. No floating WM. |
| Scaling | `fit` (keep aspect ratio, add bars) and `integer` (largest whole multiple, add bars). |
| Filtering | Tied to the scaling mode: `fit` → linear, `integer` → nearest. No separate filter flag. |
| Rendering | **Hybrid**: zero-copy passthrough of the game's buffer to the host when possible, GLES compositing otherwise. |
| Cursor | Lock mode (`--force-grab-cursor`). Without the flag, the game's own pointer-constraint and grab requests are forwarded to the host. |
| Grab release | Only when the host takes focus away (alt-tab, workspace switch). No hotkey. |
| Key bindings | Exactly one: **Super+F** toggles fullscreen on the host window. |
| Frame pacing | Driven by host frame callbacks, an FPS limiter (`-r`), and a lower FPS limit when unfocused (`-o`). |
| HiDPI | The game sees **physical pixels**. Uses `wp_fractional_scale_v1` + `wp_viewporter` on the host. |
| Keyboard | Uses the host keymap by default, with an override via `--xkb-*` flags. Compose and dead keys must work (European languages). Full IME is out of scope. |
| Clipboard | Two-way sync of the regular clipboard between the host, nested Wayland clients and Xwayland. |
| Idle inhibit | Forwarded to the host. |
| CLI | A gamescope-compatible subset, so `gamescope` can be swapped for `noste` in launch options. |
| Hosts | Hyprland, KDE Plasma (KWin), Sway / other wlroots compositors. |

### Out of scope

DRM/KMS backend, upscalers (FSR/NIS), HDR, VR, tearing control, presentation-time
forwarding, primary selection, IME (text-input / input-method), Steam/gamescope
X atoms and overlay integration, forwarding the window title or app_id (the host
window is always `app_id=noste`), GNOME/Mutter support (no xdg-decoration),
config files, multiple GPUs beyond "use the host's main device", gamepad handling
(games read evdev/hidraw directly, so the compositor isn't involved).

## 3. Behavior spec

### 3.1 CLI

```
noste [options] -- <command> [args...]
```

| Flag | Meaning | Default |
|---|---|---|
| `-w, --nested-width N` | Game (nested output) width | see 3.2 |
| `-h, --nested-height N` | Game height | see 3.2 |
| `-W, --output-width N` | Initial host window width | game width |
| `-H, --output-height N` | Initial host window height | game height |
| `-r, --nested-refresh N` | FPS limit while focused | unlimited (host-paced) |
| `-o, --nested-unfocused-refresh N` | FPS limit while unfocused | same as `-r` |
| `-f, --fullscreen` | Start fullscreen | off |
| `-S, --scaler fit\|integer` | Scaling mode | `fit` |
| `--force-grab-cursor` | Lock pointer, relative motion, Nøste draws the cursor | off |
| `--xkb-layout/-variant/-model/-options/-rules` | Override the host keymap | host keymap |

Compatibility rules:
- If only one of `-w`/`-h` is given, the other is derived as 16:9 (gamescope behavior).
- Other gamescope flags that are recognized but unsupported (`-F`, `--fsr-*`,
  `--hdr-*`, `-e`, `--expose-wayland`, …) print a warning and are **ignored**, so
  existing launch options keep working. `-S` values other than `fit`/`integer`
  warn and fall back to `fit`. Unknown flags are an error.
- Nøste exits when the child command's process exits. It forwards the exit code.

### 3.2 Resolution semantics

- The game resolution is **fixed for the session**. Resizing the host window
  only changes the scale and the bars. The game never sees a mode change.
- With `-w/-h`, the nested `wl_output` (and therefore Xwayland's RandR) exposes
  exactly that one mode.
- Without `-w/-h`, the game resolution is the **size of the first host
  configure** in physical pixels. Otherwise it is `-W/-H` × scale, or 1280×720
  as a last resort. Note: on a tiling host this means "whatever tile we land in".
  Nøste waits for the first host configure before starting Xwayland and the child.
- The nested output's scale is 1. HiDPI is handled entirely on the host side.

### 3.3 Scaling and geometry

For a host window with physical size `Wp×Hp` and game size `w×h`:
- `fit`: `s = min(Wp/w, Hp/h)`, centered, bars elsewhere.
- `integer`: `s = max(1, floor(min(Wp/w, Hp/h)))`, centered. If the window is
  smaller than the game, it falls back to `fit` (downscaling).

The same transform is used for rendering, input mapping and the confine region.
Pointer input over the bars is not delivered to clients.

### 3.4 Window management heuristic

- The **game window** is the most recently mapped toplevel that is fullscreen,
  requests fullscreen, or is ≥ the output size. If there is none, it is the most
  recently mapped toplevel.
- The game window is configured fullscreen at `w×h`. For X11, it is configured
  to the output rect.
- Dialogs (xdg parent / `WM_TRANSIENT_FOR` / non-normal X11 window types) keep
  their own size and are centered over the game window.
- X11 override-redirect windows and xdg popups are drawn at their requested
  positions, in game coordinates.
- Keyboard focus goes to the topmost modal or dialog if there is one, otherwise
  the game window.
- If the game window unmaps, the previous candidate becomes the game window.

### 3.5 Pointer

| Mode | Host side | Nested side |
|---|---|---|
| Default | Absolute motion. Constraints are requested only when a client asks (Wayland pointer-constraints, or an X11 grab via Xwayland) and are mapped through the transform. | Normal pointer. |
| `--force-grab-cursor` | `zwp_locked_pointer_v1` on our host surface + `zwp_relative_pointer_v1`. | A virtual cursor position, clamped to `w×h` and driven by relative deltas (scaled into game space). Relative motion is forwarded to clients. Nøste draws the client's cursor image. |

- On host keyboard or pointer focus loss, the host drops the constraint. We
  release all held keys and buttons towards the clients. On regaining focus, a
  forced lock or confine is requested again. Hosts only activate locks while the
  pointer is over the surface, so the user may need to move the pointer back in
  or click.

### 3.6 Keyboard

- The host's `wl_keyboard.keymap` and `repeat_info` are forwarded to the nested
  seat (and so to Xwayland). If `--xkb-*` is given, we compile our own keymap
  with xkbcommon.
- Compose and dead keys are handled client-side (libxkbcommon-compose for
  Wayland clients, libX11 for X clients). Nøste must not mangle keysyms, and it
  must pass the locale environment through to the child.
- Super+F is consumed by Nøste and toggles host fullscreen.
  **Caveat:** if the host binds Super+F (Hyprland likely do), the host
  takes it first and Nøste never sees it. Either way the window still toggles
  fullscreen, which is acceptable.

### 3.7 Frame pacing

- Nested clients get frame callbacks when the host fires a frame callback on our
  surface (or, in passthrough, on the game subsurface).
- `-r N` / `-o N`: frame callbacks are additionally rate-limited to N Hz, based
  on the host keyboard-focus or xdg activated state.
- Not in v1: wp_presentation, wp_fifo_v1, wp_commit_timing, tearing.

### 3.8 Clipboard and idle

- Clipboard: Smithay selection ⇄ host `wl_data_device` (SCTK). X11 is bridged
  through Smithay's X11Wm selection support. Data is transferred lazily via
  pipes. Mime types are passed through.
- Idle inhibit: the nested `zwp_idle_inhibit_manager_v1` maps to a host
  inhibitor on our surface. X11 games can't express this, so **by default Nøste
  inhibits idle while its window is fullscreen**. (Decision to confirm, see §6.)

## 4. Milestones

Every milestone ends in something runnable. Passthrough comes last because it
is an optimization on top of a correct composite path.

| # | Milestone | Done when |
|---|---|---|
| M0 | Host window | SCTK xdg_toplevel with server-side decorations, black frame, resize, fullscreen (`-f`, Super+F), fractional scale and physical-pixel buffers via linux-dmabuf. |
| M1 | Wayland clients, composite path | Smithay xdg-shell, linux-dmabuf (feedback = host main device), GLES render of the game window with fit/integer scaling and filters, keyboard and absolute pointer through the transform. `vkcube --wsi wayland` and `weston-simple-egl` run. |
| M2 | Xwayland | Xwayland startup, X11Wm, single RandR mode, the window heuristic (§3.4), DISPLAY/WAYLAND_DISPLAY for the child, child lifecycle and exit code. `glxgears`, `vkcube` (xcb) and a Proton game run. |
| M3 | Pointer | Constraint forwarding, relative pointer, `--force-grab-cursor` with the virtual cursor drawn by Nøste, `--confine-cursor`, focus-loss handling. Works in an FPS game under Proton. |
| M4 | CLI and keyboard polish | Full gamescope-compat parsing (§3.1), `--xkb-*` overrides, verified compose and dead keys in X11 and Wayland clients. |
| M5 | Pacing | Frame callbacks tied to the host, `-r`, `-o`. |
| M6 | Integration | Clipboard sync (Wayland + X11), idle inhibit. |
| M7 | Hybrid passthrough | Direct dmabuf forwarding via host subsurface + viewporter (see ARCHITECTURE §5), fallback switching, buffer-release forwarding. Measurable copy and latency reduction. |
| M8 | Explicit sync | `wp_linux_drm_syncobj_v1` on the nested side and to the host. Needed for good NVIDIA behavior. |

## 5. Testing

- Unit tests: geometry transforms (fit/integer, HiDPI, input inverse mapping,
  confine region), CLI parsing including gamescope-compat cases, the window
  heuristic as a pure state machine.
- Integration (CI): run Nøste nested inside headless Sway
  (`WLR_BACKENDS=headless`) with test clients (`weston-simple-*`, `vkcube`,
  `xeyes`/`xev`). Assert on screenshots and protocol logs.
- Manual matrix: Hyprland, KWin, Sway × {Wayland-native SDL game, Proton DX11
  game, native X11 game, retro game for integer mode} × {default, lock,
  confine} × {1x, 1.5x, 2x host scale}.

## 6. Open questions and risks

1. **GPU vendor(s) to support at first?** NVIDIA effectively requires explicit
   sync (M8) and has had dmabuf-modifier quirks. If NVIDIA matters, M8 should
   move earlier.
2. **Idle inhibit default for X11 games**: always inhibit while fullscreen (the
   proposed default), always inhibit while running, or never? Should there be a flag?
3. **Super+F conflicts with the host** (§3.6). Accepted for now. Revisit if it's
   annoying.
4. **Integer mode and passthrough**: hosts filter linearly, so integer scaling
   above 1x always uses the composite path. It may be worth checking if any host
   adds a sampling-filter protocol later.
5. **Window heuristic** will misfire for some launchers. We need a list of known
   bad cases (Rockstar, EA, Ubisoft launchers under Proton) during M2.
6. **Running Steam itself inside Nøste** is not a target. The intended use is the
   per-game launch option with Steam on the host. Steam overlay (injected
   in-process) should still work.
7. **Smithay API churn**: pin a version and budget for upgrades.
