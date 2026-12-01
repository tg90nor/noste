//! Command-line parsing for Nøste.
//!
//! See `docs/PLAN.md` §3.1 for the full set of accepted flags. The long-term
//! goal is to accept a gamescope-compatible subset so that `gamescope` can be
//! swapped for `noste` in Steam launch options. This file currently implements
//! the subset that the M0 host-window milestone needs (`-w`, `-h`, `-W`, `-H`,
//! `-f`, `-S`) plus the `--` command separator; everything else is accepted but
//! parsed conservatively.
//!
//! Game-resolution semantics are documented in PLAN §3.2.
//!
//! At M0 we don't yet forward the discovered keymap, or start any nested
//! compositor, Xwayland, or child process. Those are added in M1–M4.

use std::ffi::OsString;
use std::str::FromStr;

use clap::Parser;
use thiserror::Error;

/// One of two supported game-scaling modes.
///
/// In the `fit` mode the game fills the window while keeping the aspect ratio;
/// in the `integer` mode it uses the largest whole-multiple scale that fits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scaler {
    Fit,
    Integer,
}

impl FromStr for Scaler {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "fit" => Ok(Scaler::Fit),
            "integer" => Ok(Scaler::Integer),
            other => Err(format!(
                "invalid value {other:?} for --scaler/-S; expected 'fit' or 'integer'"
            )),
        }
    }
}

#[derive(Debug, Error)]
#[allow(dead_code)] // NoCommand becomes useful in M2
pub enum CliError {
    #[error("{0}")]
    Clap(#[from] clap::Error),
    #[error(
        "the child command is missing: expected `noste [options] -- <command> [args...]`"
    )]
    NoCommand,
    #[error("invalid nested resolution: {0}")]
    BadResolution(String),
    #[error("invalid refresh rate: {0}")]
    BadRefresh(String),
}

/// The raw flags accepted by the parser before a `--` separator.
#[derive(Debug, Parser)]
#[command(
    name = "noste",
    about = "A nested Wayland compositor for gaming",
    long_about = "A nested Wayland compositor for gaming. Runs a single game (native Wayland \
                  or X11 via Xwayland) inside a window on top of the parent Wayland session \
                  at a fixed resolution, scaled into the host window with black bars. \
                  See docs/PLAN.md for the full behaviour spec.",
    version,
    // gamescope uses `-h` for `--nested-height` and only has a `--help` long flag.
    disable_help_flag = true,
)]
struct ParsedArgs {
    /// Print the program help and exit (long form only; `-h` is height).
    #[arg(long = "help")]
    help: bool,
    /// Nested (game) output width. If only one of `-w`/`-h` is given, the
    /// other is derived as 16:9 (gamescope-compat).
    #[arg(short = 'w', long = "nested-width", value_name = "N")]
    nested_width: Option<u32>,

    /// Nested (game) output height.
    #[arg(short = 'h', long = "nested-height", value_name = "N")]
    nested_height: Option<u32>,

    /// Initial host window width. Defaults to the nested width.
    #[arg(short = 'W', long = "output-width", value_name = "N")]
    output_width: Option<u32>,

    /// Initial host window height. Defaults to the nested height.
    #[arg(short = 'H', long = "output-height", value_name = "N")]
    output_height: Option<u32>,

    /// FPS limit while the window is focused. Defaults to host-paced.
    #[arg(short = 'r', long = "nested-refresh", value_name = "N")]
    nested_refresh: Option<f32>,

    /// FPS limit while unfocused. Defaults to the same as `-r`.
    #[arg(short = 'o', long = "nested-unfocused-refresh", value_name = "N")]
    nested_unfocused_refresh: Option<f32>,

    /// Start the host window in fullscreen state.
    #[arg(short = 'f', long = "fullscreen")]
    fullscreen: bool,

    /// Scaling mode: `fit` (default) or `integer`.
    #[arg(short = 'S', long = "scaler", default_value = "fit", value_name = "MODE")]
    scaler: Scaler,

    /// Lock the host pointer and translate motion into the nested game.
    #[arg(long = "force-grab-cursor")]
    force_grab_cursor: bool,
}

/// Resolved configuration handed to the runtime.
#[derive(Debug)]
#[allow(dead_code)] // many fields are wired in by M1+
#[allow(clippy::manual_non_exhaustive)] // see `default()` for the receiver
pub struct Resolved {
    /// Should we set fullscreen on the toplevel right after the initial
    /// configure?
    pub initial_fullscreen: bool,
    /// Initial host window size, in logical pixels.
    pub initial_window_size: (u32, u32),
    /// Resolved game size; see PLAN §3.2.
    pub game_size: (i32, i32),
    /// Effective focused refresh limit, in Hz; `None` means host-paced.
    pub refresh: Option<f32>,
    /// Effective unfocused refresh limit, in Hz; `None` means same as `refresh`.
    pub unfocused_refresh: Option<f32>,
    /// Scaling mode.
    pub scaler: Scaler,
    /// Force-grab-cursor mode (used in M3).
    pub force_grab_cursor: bool,
    /// Command to spawn after the host window is ready (M2 onwards).
    pub command: Vec<OsString>,
}

impl Resolved {
    /// `(game_w, game_h)` as unsigned `(u32, u32)`. `(0, 0)` is returned
    /// when the user did not pass `-w`/`-h` and we have not yet observed
    /// the first host configure (PLAN §3.2).
    pub fn game_size_tuple(&self) -> (u32, u32) {
        (self.game_size.0.max(0) as u32, self.game_size.1.max(0) as u32)
    }

    /// Parse the process arguments and validate them.
    pub fn parse() -> Result<Self, CliError> {
        // Split argv around `--`: everything before is parsed strictly by
        // clap (so that unknown flags are an error, per PLAN §3.1), and
        // everything after is passed through verbatim to the child process in
        // M2+. We KEEP argv[0] (the program name) because clap expects it.
        let mut raw: Vec<OsString> = std::env::args_os().collect();
        let mut command: Vec<OsString> = Vec::new();
        if let Some(split) = raw.iter().skip(1).position(|a| a == "--") {
            // Position in `raw` is offset by 1 (we kept argv[0]); split_off
            // needs the same position. The `--` lives at index `split + 1`.
            let sep = split + 1;
            command = raw.split_off(sep + 1);
            raw.pop(); // remove the "--" sentinel; argv[0] is still raw[0]
        }

        // `try_parse_from` is used so we can capture and dispatch `-V`/`--help`
        // ourselves; clap's auto handling would otherwise exit on its own.
        let parsed = ParsedArgs::try_parse_from(raw).or_else(|err| {
            use clap::error::ErrorKind;
            match err.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                    let _ = err.print();
                    std::process::exit(0);
                }
                _ => Err(err),
            }
        })?;
        if parsed.help {
            use clap::CommandFactory;
            let mut cmd = ParsedArgs::command();
            cmd.print_help().ok();
            println!();
            std::process::exit(0);
        }

        let scaler = parsed.scaler;
        let fullscreen = parsed.fullscreen;
        let force_grab_cursor = parsed.force_grab_cursor;

        // Game resolution: derive the missing axis at 16:9 (gamescope-compat).
        let game_dims = match (parsed.nested_width, parsed.nested_height) {
            (Some(_), Some(_)) => (
                parsed.nested_width.unwrap() as i32,
                parsed.nested_height.unwrap() as i32,
            ),
            (Some(w), None) => {
                let h = ((w as f64) * 9.0 / 16.0).round() as i32;
                if h <= 0 {
                    return Err(CliError::BadResolution(format!("-h from -w {w}")));
                }
                (w as i32, h)
            }
            (None, Some(h)) => {
                let w = ((h as f64) * 16.0 / 9.0).round() as i32;
                if w <= 0 {
                    return Err(CliError::BadResolution(format!("-w from -h {h}")));
                }
                (w, h as i32)
            }
            (None, None) => (0, 0), // fixed from first host configure
        };

        let initial_window_size = match (parsed.output_width, parsed.output_height) {
            (Some(_), Some(_)) => (parsed.output_width.unwrap(), parsed.output_height.unwrap()),
            (Some(w), None) => (w, game_dims.1.max(0) as u32),
            (None, Some(h)) => (game_dims.0.max(0) as u32, h),
            (None, None) => {
                if game_dims == (0, 0) {
                    (1280, 720) // last-resort default per PLAN §3.2
                } else {
                    (game_dims.0.max(0) as u32, game_dims.1.max(0) as u32)
                }
            }
        };

        let refresh = match parsed.nested_refresh {
            Some(r) if r > 0.0 && r.is_finite() => Some(r),
            Some(r) => {
                return Err(CliError::BadRefresh(format!(
                    "{r}; must be a positive finite number"
                )));
            }
            None => None,
        };
        let unfocused_refresh = match parsed.nested_unfocused_refresh {
            Some(r) if r > 0.0 && r.is_finite() => Some(r),
            Some(r) => {
                return Err(CliError::BadRefresh(format!(
                    "{r}; must be a positive finite number"
                )));
            }
            None => refresh,
        };

        Ok(Self {
            initial_fullscreen: fullscreen,
            initial_window_size,
            game_size: game_dims,
            refresh,
            unfocused_refresh,
            scaler,
            force_grab_cursor,
            command,
        })
    }
}
