//! Cross-cutting state shared by the host-side (host.rs), the nested
//! Smithay server (server.rs), the renderer (render.rs), and the
//! process lifecycle (launch.rs).
//!
//! At M1 this is intentionally small: a [`Layout`] decides how the game
//! window is positioned inside the host window, and a tiny [`FocusedSurface`]
//! tracks which nested surface takes pointer / keyboard input. Stack rules,
//! popups, transient flags, and the rest of the WindowPolicy state machine
//! (PLAN §3.4) arrive at M2 once Xwayland starts feeding transient windows,
//! and the rest of the policy content is wired through `WindowPolicy` later.
//!
//! See `docs/ARCHITECTURE.md` §4.1–§4.3.

#![allow(dead_code)] // surfaces layer-by-layer; M2 will wire more of these

use std::sync::{Arc, Mutex};

use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

use crate::cli::{Scaler};
use crate::geometry::Layout;

/// Cross-cutting state, shared by the calloop-driven event loop. We keep it
/// in a `Mutex` so that callbacks holding a `&App`-like handle can still
/// notify the main loop without needing a direct borrow into the main event
/// loop's mutable state.
#[derive(Clone)]
pub struct CoreState {
    inner: Arc<Mutex<Inner>>,
}

impl CoreState {
    pub fn new(game_size: (u32, u32), scaler: Scaler) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::new(game_size, scaler))),
        }
    }

    pub fn layout(&self, window_size: (u32, u32)) -> Layout {
        let inner = self.inner.lock().unwrap();
        layout(&inner.game_size, window_size, inner.scaler)
    }

    pub fn game_size(&self) -> (u32, u32) {
        self.inner.lock().unwrap().game_size
    }

    pub fn set_window_size(&self, w: u32, h: u32) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.window_size == (w, h) {
            return false;
        }
        inner.window_size = (w, h);
        true
    }

    pub fn window_size(&self) -> (u32, u32) {
        self.inner.lock().unwrap().window_size
    }

    pub fn scale_factor(&self) -> f64 {
        self.inner.lock().unwrap().scale_factor
    }

    pub fn set_scale_factor(&self, s: f64) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if (inner.scale_factor - s).abs() < 1e-9 {
            return false;
        }
        inner.scale_factor = s;
        true
    }

    pub fn set_focused_surface(&self, surface: Option<WlSurface>) -> Option<WlSurface> {
        let mut inner = self.inner.lock().unwrap();
        let prev = inner.focused.take();
        inner.focused = surface;
        prev
    }

    pub fn focused_surface(&self) -> Option<WlSurface> {
        let inner = self.inner.lock().unwrap();
        inner.focused.clone()
    }
}

struct Inner {
    /// (game_w, game_h) — the fixed nested output resolution. A (0,0) means
    /// "unfixed"; the host window's first configure decides this for
    /// clients. M1 just sets it explicitly from the host's first configure.
    game_size: (u32, u32),
    /// Last-acked logical window size from the host.
    window_size: (u32, u32),
    /// Effective scale factor (1.0 if there is no `wp_fractional_scale_v1`).
    scale_factor: f64,
    /// User-chosen scale mode.
    scaler: Scaler,
    /// The nested wayland surface that gets keyboard & pointer focus.
    focused: Option<WlSurface>,
}

impl Inner {
    fn new(game_size: (u32, u32), scaler: Scaler) -> Self {
        Self {
            game_size,
            window_size: (0, 0),
            scale_factor: 1.0,
            scaler,
            focused: None,
        }
    }
}

fn layout(game_size: &(u32, u32), window_size: (u32, u32), scaler: Scaler) -> Layout {
    let (gw, gh) = *game_size;
    let (ww, wh) = window_size;
    if gw == 0 || gh == 0 || ww == 0 || wh == 0 {
        return Layout {
            game_size: (gw, gh),
            window_size,
            content_rect: (0, 0, ww as i32, wh as i32),
            scale: 1.0,
            filter: geometry_filter_for(scaler),
        };
    }
    crate::geometry::layout(gw, gh, ww, wh, scaler)
}

fn geometry_filter_for(scaler: Scaler) -> crate::geometry::Filter {
    match scaler {
        Scaler::Fit => crate::geometry::Filter::Linear,
        Scaler::Integer => crate::geometry::Filter::Nearest,
    }
}

/// Delegate-like helper that decides whether a global point lies inside the
/// game content rectangle (so the host should forward the input event).
pub fn point_in_game_surface(layout: &Layout, window_xy: (f32, f32)) -> Option<(f32, f32)> {
    crate::geometry::window_to_game(layout, window_xy)
}
