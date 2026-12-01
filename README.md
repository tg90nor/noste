# Nøste

A small nested Wayland compositor for gaming. Nøste runs as a window inside
your existing Wayland session (Hyprland, KDE Plasma, Sway, …) and hosts a game
— native Wayland or X11 via Xwayland — at a fixed resolution, scaled into the
window with pillar/letterboxing, with optional forced cursor grabbing.

Think "gamescope's nested mode, and only that": no DRM backend, no upscalers,
no HDR, no VR.

```sh
# Steam launch options
noste -w 1920 -h 1080 -S integer --force-grab-cursor -- %command%
```

Nøste (Norwegian): a ball of yarn — a wound-up bundle you can carry around.

Status: **M0 done, working on M1.** The host window opens with a black
frame, supports server-side decoration, resizes, fractional scale,
fullscreen toggling (`-f` and Super+F), and physical-pixel
buffering on Hyprland/KWin/Sway-class compositors. No game is started
yet — see the milestone table in [docs/PLAN.md](docs/PLAN.md) §4.

## Build

```sh
cargo build --release
./target/release/noste              # opens an empty black window
./target/release/noste -f           # opens it fullscreen
```

## Running

```sh
RUST_LOG=info ./target/release/noste                 # black window
RUST_LOG=info WAYLAND_DEBUG=1 ./target/debug/noste   # full protocol trace
```

## Layout

```
src/
  main.rs        # entry point
  cli.rs         # clap-arg parsing; gamescope-compatible subset
  geometry.rs    # pure fit/integer scale routines (used in M1+)
  host.rs        # M0 host window: xdg-shell + decorations + viewporter + fractional-scale
docs/
  PLAN.md
  ARCHITECTURE.md
```

License: MIT.

---

*Built with [OpenCode](https://opencode.ai) and other agentic LLM coding
tools; the human operator steers and reviews, the model does most of the
typing.*
