//! Geometry helpers for fitting the (fixed) game resolution into the (variable)
//! host window with bars.
//!
//! See PLAN §3.3. These calculations are pure: same inputs, same outputs, no
//! Wayland or rendering types touched. M0 doesn't render anything yet; the
//! calculations are wired in by M1 when the renderer needs them.

#![allow(dead_code)] // will be wired in by M1

use crate::cli::Scaler;

/// The dimensions and placement of the (scaled) game surface inside the host
/// window's logical coordinate space.
///
/// All sizes are in host-window *logical* pixels here. The buffer we hand to
/// the host is then sized in physical pixels by multiplying by the host's
/// `wp_fractional_scale_manager_v1` scale, and `wp_viewporter` is used to
/// shrink/grow the buffer onto this content rect.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    /// Game buffer size (matches the nested `wl_output`'s only mode).
    pub game_size: (u32, u32),
    /// Host window size, in logical pixels.
    pub window_size: (u32, u32),
    /// `(x, y, w, h)` content rect on the window in logical pixels.
    pub content_rect: (i32, i32, i32, i32),
    /// Pixel scale factor applied to the game to fit the window.
    pub scale: f32,
    /// The filter we should use when sampling the game buffer.
    pub filter: Filter,
}

/// Texture sampling filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Linear,
    Nearest,
}

/// Compute the layout for the given window size and fixed game size.
///
/// Implements PLAN §3.3 exactly:
///
/// - `fit`: `s = min(W/w, H/h)` (potentially fractional, IEEE-754 rounded
///   into the content rectangle so the bars on each axis are balanced).
/// - `integer`: largest integer `s >= 1` that still fits both axes;
///
/// If the window is smaller than the game in either axis, `integer` falls
/// back to `fit` (downscaling), per the spec.
pub fn layout(
    game_w: u32,
    game_h: u32,
    window_w: u32,
    window_h: u32,
    scaler: Scaler,
) -> Layout {
    assert!(game_w > 0 && game_h > 0);
    assert!(window_w > 0 && window_h > 0);

    let fit_f = min_scale_f(game_w, game_h, window_w, window_h);
    let scale = match scaler {
        Scaler::Fit => fit_f,
        Scaler::Integer => {
            let int_part = min_scale(game_w, game_h, window_w, window_h);
            if int_part == 0 {
                // Window smaller than game: downscale softly.
                fit_f
            } else {
                int_part as f32
            }
        }
    };

    // Render at game * scale in logical pixels, and centre the bars. We round
    // so an exact non-integer scale doesn't silently overflow the rect by a
    // pixel.
    let cs = game_w as f32 * scale;
    let ct = game_h as f32 * scale;
    let content_w = cs.round() as i32;
    let content_h = ct.round() as i32;
    let off_x = (window_w as i32 - content_w) / 2;
    let off_y = (window_h as i32 - content_h) / 2;

    Layout {
        game_size: (game_w, game_h),
        window_size: (window_w, window_h),
        content_rect: (off_x, off_y, content_w, content_h),
        scale,
        filter: filter_for(scaler, scale),
    }
}

/// Inverse-point helper: given a window-logical (x,y), return `(u, v)` in the
/// game's coordinate space (i.e. accounting for both the scale factor and the
/// position of the content rect). Returns `None` if the point falls outside
/// the content rect (e.g. on the bars), so the host input router can drop such
/// pointer events.
pub fn window_to_game(
    layout: &Layout,
    window_xy: (f32, f32),
) -> Option<(f32, f32)> {
    let (cx, cy, cw, ch) = layout.content_rect;
    let x = window_xy.0 - cx as f32;
    let y = window_xy.1 - cy as f32;
    if x < 0.0 || y < 0.0 || x >= cw as f32 || y >= ch as f32 {
        return None;
    }
    // The content rect already encodes `game_w * scale` and `game_h * scale`,
    // so dividing by scale gives us back the game coordinates directly.
    Some((x / layout.scale, y / layout.scale))
}

fn min_scale(game_w: u32, game_h: u32, window_w: u32, window_h: u32) -> u32 {
    (window_w / game_w).min(window_h / game_h)
}

fn min_scale_f(game_w: u32, game_h: u32, window_w: u32, window_h: u32) -> f32 {
    (window_w as f32 / game_w as f32).min(window_h as f32 / game_h as f32)
}

fn filter_for(scaler: Scaler, scale: f32) -> Filter {
    match scaler {
        Scaler::Fit => Filter::Linear,
        // Integer mode at exactly 1x doesn't need any filtering.
        Scaler::Integer if (scale - 1.0).abs() < f32::EPSILON => Filter::Linear,
        Scaler::Integer => Filter::Nearest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_1280x720_in_1920x1080_uses_full_window() {
        // min(1920/1280, 1080/720) = min(1.5, 1.5) = 1.5; no bars.
        let l = layout(1280, 720, 1920, 1080, Scaler::Fit);
        assert!((l.scale - 1.5).abs() < 1e-4, "scale was {}", l.scale);
        assert_eq!(l.content_rect.2, 1920);
        assert_eq!(l.content_rect.3, 1080);
    }

    #[test]
    fn fit_smaller_window_uses_whole_window() {
        // Window = half of game in both axes; fit scales by 0.5.
        let l = layout(1920, 1080, 960, 540, Scaler::Fit);
        assert!((l.scale - 0.5).abs() < 1e-4, "scale was {}", l.scale);
        assert_eq!(l.content_rect.2, 960);
        assert_eq!(l.content_rect.3, 540);
        assert!(matches!(l.filter, Filter::Linear));
    }

    #[test]
    fn integer_picks_largest_integer() {
        // 1280x720 fits 2x inside 2560x1440. With integer mode use scale 2.
        let l = layout(1280, 720, 2560, 1440, Scaler::Integer);
        assert!((l.scale - 2.0).abs() < 1e-4);
        assert_eq!(l.content_rect.2, 2560);
        assert_eq!(l.content_rect.3, 1440);
        assert!(matches!(l.filter, Filter::Nearest));
    }

    #[test]
    fn integer_one_x_is_linear() {
        let l = layout(1920, 1080, 1920, 1080, Scaler::Integer);
        assert!((l.scale - 1.0).abs() < 1e-4);
        assert!(matches!(l.filter, Filter::Linear));
    }

    #[test]
    fn integer_small_window_falls_back_to_fit() {
        // Game 1280x720 in window 640x360 -> integer would be 0; fall back to
        // fit (downscale by 0.5).
        let l = layout(1280, 720, 640, 360, Scaler::Integer);
        assert!((l.scale - 0.5).abs() < 1e-4);
    }

    #[test]
    fn window_to_game_inside_content() {
        let l = layout(1280, 720, 1920, 1080, Scaler::Fit);
        // The content rect spans the whole window here.
        assert_eq!(window_to_game(&l, (960.0, 540.0)), Some((640.0, 360.0)));
    }

    #[test]
    fn window_to_game_on_bar_is_none() {
        let l = layout(1280, 720, 2560, 1440, Scaler::Fit);
        // min(2560/1280, 1440/720) = min(2, 2) = 2. Content fills window.
        // Pick something far away:
        assert!(window_to_game(&l, (-100.0, 100.0)).is_none());
    }
}
