//! Spawn the child (the actual game) and connect it to our nested compositor.
//!
//! At M1 we don't have the full lifecycle (Xwayland, env, exit-code forwarding)
//! yet — that's M2. M2 also gates the child spawn on the nested Wayland
//! display being ready (PLAN §7 step 3); for M1 we spawn as soon as the
//! host's first configure has fixed game_size, so a plain
//! `noste -w 1280 -h 720 -- vkcube --wsi wayland` already works.

#![allow(dead_code)] // wired in over M1–M2

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Child;

use anyhow::{Context, anyhow};

use crate::cli::Resolved;

/// Configuration describing how to invoke the child process.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    /// Program (first arg of `&command`) and its arguments (rest).
    pub argv: Vec<OsString>,
    /// `WAYLAND_DISPLAY=<socket>` — the nested compositor.
    pub wayland_display: String,
    /// `DISPLAY=:N` — currently not set; Xwayland in M2 will define it.
    pub xdisplay: Option<String>,
    /// Optional explicit `XDG_RUNTIME_DIR` for the child. Used when the
    /// nested listening socket lives outside the user's `$XDG_RUNTIME_DIR`
    /// (e.g. on a `/tmp/noste-$uid/` fallback path) so `WAYLAND_DISPLAY`
    /// resolves against the right directory.
    pub xdg_runtime_dir: Option<PathBuf>,
}

impl SpawnSpec {
    /// Construct a [`SpawnSpec`] from CLI args + a chosen nested socket
    /// name. `runtime_dir_override` is the directory the socket actually
    /// lives in.
    pub fn from_cli(
        cli: &Resolved,
        wayland_display: String,
        runtime_dir_override: Option<PathBuf>,
    ) -> Option<Self> {
        if cli.command.is_empty() {
            return None;
        }
        Some(Self {
            argv: cli.command.clone(),
            wayland_display,
            xdisplay: None,
            xdg_runtime_dir: runtime_dir_override,
        })
    }

    /// Build the full child environment by inheriting the parent and adding /
    /// overriding our compositor variables.
    pub fn child_env(&self) -> Vec<(OsString, OsString)> {
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        env.retain(|(k, _)| {
            k != "WAYLAND_DISPLAY" && k != "DISPLAY" && k != "XDG_RUNTIME_DIR"
        });
        env.push((
            OsString::from("WAYLAND_DISPLAY"),
            OsString::from(&self.wayland_display),
        ));
        if let Some(d) = &self.xdisplay {
            env.push((OsString::from("DISPLAY"), OsString::from(d)));
        }
        if let Some(rd) = &self.xdg_runtime_dir {
            env.push((
                OsString::from("XDG_RUNTIME_DIR"),
                rd.clone().into_os_string(),
            ));
        }
        env
    }
}

/// Spawn the configured child process. Inherits the parent's stdio so the
/// child sees the same terminal / pipes we were called from; this is what
/// Steam launchers usually expect.
pub fn spawn(spec: &SpawnSpec) -> anyhow::Result<Child> {
    let mut iter = spec.argv.iter();
    let program = iter
        .next()
        .ok_or_else(|| anyhow!("Empty command line: -- was given with no executable"))?;
    let program_path = locate_in_path(program).unwrap_or_else(|| PathBuf::from(program));
    let mut cmd = std::process::Command::new(&program_path);
    cmd.args(iter);
    cmd.envs(spec.child_env());

    // Put the child in its own process group so a control-C on the parent's
    // terminal doesn't accidentally hand a SIGINT to the game.
    //
    // Best-effort: if the OS rejects setsid (e.g. macOS) we just keep the
    // default process group.
    unsafe {
        cmd.pre_exec(|| {
            if std::env::var_os("NOSTE_NO_SETSID").is_none() {
                libc_setsid();
            }
            Ok(())
        });
    }

    cmd.spawn()
        .with_context(|| format!("failed to spawn child {program:?}"))
}

extern "C" {
    #[link_name = "setsid"]
    fn libc_setsid() -> i32;
}

fn locate_in_path(program: &OsString) -> Option<PathBuf> {
    if program.as_os_str().to_string_lossy().contains('/') {
        return None;
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate: PathBuf = dir.join(program);
            if Path::new(&candidate).is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
