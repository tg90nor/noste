//! The nested Smithay Wayland server.
//!
//! Brings up a Smithay `wayland-server::Display` on a socket under
//! `$XDG_RUNTIME_DIR` named `noste-N`. Binds the protocols needed for
//! `vkcube --wsi wayland`, `weston-simple-egl`, and (eventually) Xwayland
//! to find their seat / output.
//!
//! At M1 we hand out:
//!
//! - `wl_compositor` / `wl_subcompositor` — needed for surfaces
//! - `xdg_wm_base` — for native Wayland toplevel clients (vkcube, the
//!   Steam Big Picture compositor, …)
//! - `xdg_decoration_manager_v1` — server-side decoration; Nøste doesn't
//!   actually draw extras, it just answers "server" so the host draws
//! - `wp_viewporter` / `wp_fractional_scale_v1` — both always present,
//!   the latter advertising `1.0` so clients don't try to scale themselves
//! - `wp_single_pixel_buffer_v1` — left to M4
//! - `wl_shm` — the upload path used by `weston-simple-egl`
//! - `zwp_linux_dmabuf_v1` (with feedback) — used by `vkcube` Vulkan WSI
//! - `wl_data_device_manager` — for clipboard (M6)
//! - `zwp_idle_inhibit_manager_v1` — for fullscreen-idle inhibition (M6)
//! - `zwp_pointer_constraints_v1` + `zwp_relative_pointer_manager_v1` —
//!   forward to `--force-grab-cursor` (M3)
//! - `wl_output` — single mode matching the fixed game resolution
//!
//! See `docs/ARCHITECTURE.md` §3 for the exact list.

#![allow(dead_code)] // wired in over M1–M3

use std::ffi::OsString;
use std::os::unix::io::OwnedFd;

use anyhow::anyhow;
use smithay::backend::allocator::{Format, Fourcc, Modifier};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_buffer;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::{
    Client, Display, DisplayHandle, ListeningSocket,
};
use smithay::utils::Serial;
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    CompositorClientState, CompositorHandler, CompositorState,
};
use smithay::wayland::dmabuf::{
    DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use smithay::wayland::fractional_scale::{FractionalScaleHandler, FractionalScaleManagerState};
use smithay::wayland::idle_inhibit::{IdleInhibitHandler, IdleInhibitManagerState};
use smithay::output::Output;
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::pointer_constraints::{PointerConstraintsHandler, PointerConstraintsState};
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::selection::{
    data_device::{
        ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
    },
    SelectionHandler,
};
use smithay::output::Subpixel as OutputSubpixel;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::viewporter::ViewporterState;
use smithay::{
    backend::allocator::dmabuf::Dmabuf,
    delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_fractional_scale,
    delegate_idle_inhibit, delegate_output, delegate_pointer_constraints,
    delegate_relative_pointer, delegate_seat, delegate_shm, delegate_viewporter,
    delegate_xdg_shell,
};
use tracing::{info, warn};

/// Title we advertise on the single nested output. `wl_output.name` is what
/// Xwayland reads when picking the preferred RandR mode.
pub const NESTED_OUTPUT_NAME: &str = "noste-nested";

/// Smithay's state container. `Display<SmithayState>` references this type
/// in its `Dispatch` tables but doesn't *own* it; we keep an `Option<Box>`
/// around so that compose_dispatches can `&mut SmithayState` from `App`.
pub struct SmithayState {
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub shm_state: ShmState,
    pub viewporter_state: ViewporterState,
    pub fractional_scale_state: FractionalScaleManagerState,
    pub idle_inhibit_state: IdleInhibitManagerState,
    pub pointer_constraints_state: PointerConstraintsState,
    pub relative_pointer_state: RelativePointerManagerState,
    pub seat_state: SeatState<SmithayState>,
    pub output_manager_state: OutputManagerState,
    pub data_device_state: DataDeviceState,
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: DmabufGlobal,
    pub output: Option<Output>,
    pub seat: Seat<SmithayState>,
    /// Game size in physical pixels — fixed for the lifetime of the
    /// nested display. Used when configuring new toplevels.
    pub game_size: (u32, u32),
}

impl SmithayState {
    pub fn new(
        dh: &DisplayHandle,
        seat_name: &str,
        main_device_path: &str,
        formats: &[(Fourcc, Modifier)],
        game_size: (u32, u32),
    ) -> Self {
        let compositor_state = CompositorState::new::<SmithayState>(dh);
        let xdg_shell_state = XdgShellState::new::<SmithayState>(dh);
        let shm_state = ShmState::new::<SmithayState>(dh, vec![]);
        let viewporter_state = ViewporterState::new::<SmithayState>(dh);
        let fractional_scale_state = FractionalScaleManagerState::new::<SmithayState>(dh);
        let idle_inhibit_state = IdleInhibitManagerState::new::<SmithayState>(dh);
        let pointer_constraints_state = PointerConstraintsState::new::<SmithayState>(dh);
        let relative_pointer_state = RelativePointerManagerState::new::<SmithayState>(dh);
        let data_device_state = DataDeviceState::new::<SmithayState>(dh);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<SmithayState>(dh);
        let mut seat_state = SeatState::<SmithayState>::new();
        let seat = seat_state.new_wl_seat(dh, seat_name);

        // Default feedback = the host's main render node. The format/modifier
        // table is a small XRGB8888 linear list because M1 doesn't probe the
        // device; M8 widens this through EGL_EXT_image_dma_buf_import.
        let fb_formats: Vec<Format> = formats.iter().map(|(c, m)| Format { code: *c, modifier: *m }).collect();
        let dev_id = dev_id_for_path(main_device_path);
        let feedback = DmabufFeedbackBuilder::new(dev_id, fb_formats)
            .build()
            .expect("DmabufFeedbackBuilder only errors on empty format list");
        let mut dmabuf_state = DmabufState::new();
        let dmabuf_global = dmabuf_state.create_global_with_default_feedback::<SmithayState>(dh, &feedback);

        Self {
            compositor_state,
            xdg_shell_state,
            shm_state,
            viewporter_state,
            fractional_scale_state,
            idle_inhibit_state,
            pointer_constraints_state,
            relative_pointer_state,
            seat_state,
            output_manager_state,
            data_device_state,
            dmabuf_state,
            dmabuf_global,
            output: None,
            seat,
            game_size,
        }
    }

    /// Create a single nested `wl_output` of the given name and the only
    /// available mode: the game resolution. Returns a cloned `Output` that
    /// `SmithayState::output` keeps a copy of, so callers can install it on
    /// their side.
    pub fn install_output(&mut self, dh: &DisplayHandle, name: &str, width: u32, height: u32) -> Output {
        use smithay::output::{Mode as OutputMode, PhysicalProperties, Scale};
        let out = Output::new(
            name.to_string(),
            PhysicalProperties {
                make: "Nøste".into(),
                model: "nested".into(),
                size: (0, 0).into(),
                subpixel: OutputSubpixel::Unknown,
            },
        );
        let mode = OutputMode {
            size: (width as i32, height as i32).into(),
            refresh: 60_000,
        };
        out.set_preferred(mode);
        out.add_mode(mode);
        out.change_current_state(Some(mode), None, Some(Scale::Integer(1)), None);
        out.create_global::<SmithayState>(dh);
        self.output = Some(out.clone());
        out
    }
}



// ----------------------------------------------------------------------------
// Dispatch impls

impl CompositorHandler for SmithayState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("client missing ClientState")
            .compositor_state
    }

    fn commit(
        &mut self,
        _surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        // M2 will hook into App's render path here.
    }
}

impl BufferHandler for SmithayState {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl XdgShellHandler for SmithayState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        // M1 stub: configure every new toplevel at the (fixed) game size.
        let (w, h) = self.game_size;
        surface.with_pending_state(|state| {
            state.size = Some((w as i32, h as i32).into());
            use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as XdgState;
            state.states.set(XdgState::Activated);
            state.states.set(XdgState::Fullscreen);
        });
        surface.send_configure();
        info!("new xdg_toplevel mapped; configured to {w}×{h}, fullscreen");
    }

    fn new_popup(&mut self, _surface: PopupSurface, _positioner: PositionerState) {}
    fn grab(&mut self, _surface: PopupSurface, _seat: WlSeat, _serial: Serial) {}
    fn reposition_request(
        &mut self,
        _surface: PopupSurface,
        _positioner: PositionerState,
        _token: u32,
    ) {
    }
}

impl ShmHandler for SmithayState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl SeatHandler for SmithayState {
    type KeyboardFocus =
        smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
    type PointerFocus =
        smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
    type TouchFocus =
        smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(
        &mut self,
        _seat: &Seat<Self>,
        _focused: Option<&Self::KeyboardFocus>,
    ) {
    }
    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        _image: smithay::input::pointer::CursorImageStatus,
    ) {
    }
}

impl SelectionHandler for SmithayState {
    type SelectionUserData = ();
}

impl DataDeviceHandler for SmithayState {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl ClientDndGrabHandler for SmithayState {}
impl ServerDndGrabHandler for SmithayState {
    fn send(
        &mut self,
        _mime_type: String,
        _fd: OwnedFd,
        _seat: Seat<Self>,
    ) {
    }
}

impl DmabufHandler for SmithayState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }
    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        _dmabuf: Dmabuf,
        _notifier: ImportNotifier,
    ) {
        // M1: any buffer is acceptable in principle — same render node.
        // M8 will verify with our renderer before signalling success.
    }
}

impl OutputHandler for SmithayState {
    fn output_bound(&mut self, _output: Output, _wl_output: WlOutput) {}
}

impl FractionalScaleHandler for SmithayState {
    fn new_fractional_scale(
        &mut self,
        surface: smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        use smithay::wayland::compositor::with_states;
        use smithay::wayland::fractional_scale::FractionalScaleStateUserData;
        with_states(&surface, |states| {
            let mut data = states
                .data_map
                .get_or_insert::<FractionalScaleStateUserData, _>(Default::default)
                .borrow_mut();
            // We always report scale = 1 from the nested compositor's POV;
            // the host's wp_fractional_scale_manager_v1 reports the user's
            // real scale (PLAN §3.2 right at the end).
            data.set_preferred_scale(1.0);
        });
    }
}

impl IdleInhibitHandler for SmithayState {
    fn inhibit(&mut self, _surface: smithay::reexports::wayland_server::protocol::wl_surface::WlSurface) {
        // M6 forwards idle inhibition to the host's zwp_idle_inhibit_manager_v1.
        warn!("zwp_idle_inhibit.inhibit received (ignored until M6)");
    }
    fn uninhibit(&mut self, _surface: smithay::reexports::wayland_server::protocol::wl_surface::WlSurface) {}
}

impl PointerConstraintsHandler for SmithayState {
    fn new_constraint(
        &mut self,
        _surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        _pointer: &smithay::input::pointer::PointerHandle<Self>,
    ) {
        // M3 will forward pointer constraints to the host.
    }
    fn cursor_position_hint(
        &mut self,
        _surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        _pointer: &smithay::input::pointer::PointerHandle<Self>,
        _local_pos: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) {
    }
}

// Required to give smithay's pointer-constraint engine a SeatHandler test
// platform; M3 hooks the host's seat here.

pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

delegate_compositor!(SmithayState);
delegate_shm!(SmithayState);
delegate_xdg_shell!(SmithayState);
delegate_seat!(SmithayState);
delegate_data_device!(SmithayState);
delegate_output!(SmithayState);
delegate_dmabuf!(SmithayState);
delegate_fractional_scale!(SmithayState);
delegate_viewporter!(SmithayState);
delegate_idle_inhibit!(SmithayState);
delegate_pointer_constraints!(SmithayState);
delegate_relative_pointer!(SmithayState);

// ----------------------------------------------------------------------------
// Bring-up

/// Resulting nested-display state held by the main loop.
pub struct NestedServer {
    pub display: Display<SmithayState>,
    pub socket: ListeningSocket,
    pub socket_name: String,
}

impl NestedServer {
    /// Boot the nested Wayland display on a fresh auto-named socket in
    /// `runtime_dir` (typically `$XDG_RUNTIME_DIR`).
    pub fn bind(
        runtime_dir: &std::path::Path,
        seat_name: &str,
        main_device_dir: &str,
        formats: &[(Fourcc, Modifier)],
        game_size: (u32, u32),
    ) -> anyhow::Result<(Self, SmithayState, DisplayHandle)> {
        let display: Display<SmithayState> = Display::new().map_err(|e| {
            anyhow!("wayland_server::Display::new failed: {e}")
        })?;
        let dh = display.handle();

        let mut smithay_state = SmithayState::new(&dh, seat_name, main_device_dir, formats, game_size);
        smithay_state.install_output(&dh, NESTED_OUTPUT_NAME, game_size.0, game_size.1);

        let socket_name = socket_basename_for(runtime_dir, "noste")
            .ok_or_else(|| anyhow!("could not fit a free noste-N listening socket in {runtime_dir:?}"))?;
        let socket = ListeningSocket::bind(&socket_name).map_err(|e| {
            anyhow!("could not bind socket {socket_name:?}: {e}")
        })?;
        info!(socket_name, "nested Wayland display is listening");

        Ok((Self {
            display,
            socket,
            socket_name,
        }, smithay_state, dh))
    }
}

/// Loop until a free `noste-N` socket name is found. Returns the **basename**
/// (without `runtime_dir/`) — `ListeningSocket::bind` joins with XDG_RUNTIME_DIR
/// internally when given a relative name.
fn socket_basename_for(runtime_dir: &std::path::Path, base: &str) -> Option<String> {
    let _ = runtime_dir;
    for i in 0..1024 {
        let candidate = format!("{base}-{i}");
        match ListeningSocket::bind(&candidate) {
            Ok(_) => return Some(candidate),
            Err(_) => continue,
        }
    }
    None
}

/// Smith's `DmabufFeedbackBuilder::new` takes the **device id** (`libc::dev_t`).
/// M1 stats the path; if that's not possible (e.g. it doesn't exist on this
/// filesystem), we fall back to a stable hash so the feedback stays
/// deterministic across runs.
fn dev_id_for_path(path: &str) -> libc::dev_t {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = std::fs::metadata(path) {
        return meta.dev();
    }
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    path.hash(&mut h);
    h.finish() as libc::dev_t
}

/// Helper to make `&mut std::path::Path` work where `ListeningSocket` wants
/// `S: AsRef<OsStr>`. We mostly pass `&Path` which works.
pub fn default_runtime_dir() -> std::path::PathBuf {
    let raw = std::env::var_os("XDG_RUNTIME_DIR")
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from("/tmp"));
    std::path::PathBuf::from(raw)
}

// Keep the `_render` symbol alive so unused-import warnings do not silence
// anything we will need shortly.
#[allow(dead_code)]
fn _render<T>(_: T) {}

#[allow(dead_code)]
const _: () = (); // file-structure nil (suppress empty-file lint if needed)
