//! The host side of Nøste: the window on the parent compositor.
//!
//! M0 only opens the window and shows a black frame. We use the
//! `wp_single_pixel_buffer_v1` black-1x1-buffer trick combined with
//! `wp_viewporter` (and `wp_fractional_scale_manager_v1`) so that the black
//! always fills the entire window regardless of the host's scale factor.
//!
//! The architecture document (§2) explains why we don't use Smithay's
//! `winit` backend: we need direct surface access for viewporter /
//! fractional-scale, and for the passthrough path added in M7 we need direct
//! subsurfaces.

use anyhow::{Context, anyhow};
use tracing::{debug, info, trace, warn};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_keyboard::{self, KeyState as WlKeyState, WlKeyboard};
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_seat::{Capability as SeatCapability, WlSeat};
use wayland_client::protocol::wl_subcompositor::WlSubcompositor;
use wayland_client::protocol::wl_subsurface::WlSubsurface;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::backend::Backend as _Backend;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};

use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::Event as FsEvent;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1;
use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1::{
    Event as DecorationEvent, Mode as DecorationMode, ZxdgToplevelDecorationV1,
};
use wayland_protocols::xdg::shell::client::xdg_surface::{Event as ShellSurfaceEvent, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::{Event as ToplevelEvent, State as ToplevelState, XdgToplevel};
use wayland_protocols::xdg::shell::client::xdg_wm_base::{Event as WmBaseEvent, XdgWmBase};

use crate::cli::Resolved;
use crate::geometry::{layout as compute_layout, Layout};

// Linux evdev keycodes. We match Super (Command / Windows key) and the
// alpha-row "F" key by raw evdev codes; we don't need xkbcommon at M0.
const EVDEV_KEY_F: u32 = 33;
const EVDEV_KEY_LEFTMETA: u32 = 125;
const EVDEV_KEY_RIGHTMETA: u32 = 126;

/// Run the M0 host-window loop until the window is closed or the connection
/// drops.
pub fn run(cli: Resolved) -> anyhow::Result<()> {
    info!("connecting to host Wayland compositor");

    let conn = Connection::connect_to_env().context("failed to connect to host Wayland display")?;
    let display = conn.display();

    let mut event_queue = conn.new_event_queue::<HostState>();
    let qh = event_queue.handle();

    // Ask the registry to advertise globals on the queue handle.
    let _registry = display.get_registry(&qh, ());

    let cli = cli;
    let mut host_state = HostState::from_cli(cli);

    // Synchronous round-trip: tells us which globals the host supports and
    // their versions, which lets us set up the window.
    event_queue.roundtrip(&mut host_state).context("initial round-trip")?;

    // The window's surface itself only materialises once both
    // `wl_compositor` and `xdg_wm_base` have been bound.
    if host_state.root_surface.is_none() {
        if host_state.compositor.is_none() {
            return Err(anyhow!(
                "host did not advertise `wl_compositor`; required for the host window"
            ));
        }
        if host_state.xdg_wm_base.is_none() {
            return Err(anyhow!(
                "host did not advertise `xdg_wm_base`; required for the host window"
            ));
        }
    }

    // Optional globals: warn if missing; the window still works.
    if host_state.pixel_mgr.is_none() {
        warn!(
            "host does not advertise `wp_single_pixel_buffer_manager_v1`; \
             bars will use wl_shm with a 1x1 black buffer (not yet implemented in M0)"
        );
    }
    if host_state.viewporter.is_none() {
        warn!(
            "host does not advertise `wp_viewporter`; \
             multi-scale rendering and content placement will be approximate"
        );
    }
    if host_state.fractional_scale_mgr.is_none() {
        debug!("host does not advertise `wp_fractional_scale_manager_v1`");
    }
    if host_state.decoration_manager.is_none() {
        warn!(
            "host did not advertise `zxdg_decoration_manager_v1`; \
             we will not request server-side decorations"
        );
    }

    // ── Compose with the nested Smithay display.
    //
    // After the host's first configure we know the host window's logical
    // size and can fix the game resolution; that is the moment we
    // bring up the nested display.
    run_loop(conn, event_queue, host_state)
}

fn run_loop(
    conn: Connection,
    mut event_queue: EventQueue<HostState>,
    mut host_state: HostState,
) -> anyhow::Result<()> {
    use std::time::Duration;

    info!(
        "host window opened; entering main loop with nested server pending first configure"
    );

    let mut nested_pair: Option<NestedPair> = None;
    let mut nested_disable_reason: Option<String> = None;
    let mut iterations: u64 = 0;

    while !host_state.should_exit() {
        iterations += 1;
        if iterations % 200 == 0 {
            trace!(iterations = iterations, "main loop heartbeat");
        }

        // Lazy boot of the nested server after the first host configure.
        if nested_pair.is_none()
            && host_state.first_configure_received()
            && nested_disable_reason.is_none()
        {
            info!("first configure received; bringing up nested Smithay display");
            match NestedPair::open(&host_state) {
                Ok(p) => {
                    info!(socket = %p.socket_name, "nested Smithay display is listening");
                    nested_pair = Some(p);
                }
                Err(e) => {
                    warn!(error = ?e, "could not open nested Smithay display; serving the host window only");
                    let src = format!("{e:?}");
                    nested_disable_reason = Some(src.lines().next().unwrap_or("unknown").to_string());
                }
            };
        }

        // Drain anything pending on the embedded displays.
        if let Some(pair) = nested_pair.as_mut() {
            pair.drain_new_clients();
            pair.dispatch_clients();
            pair.flush_clients();
        }
        match event_queue.dispatch_pending(&mut host_state) {
            Ok(n) if n == 0 && iterations <= 5 => trace!("dispatched zero events"),
            Ok(_) => {}
            Err(e) => warn!(error = %e, "host dispatch_pending failed"),
        }

        // The simplest reliable scheme: blocking_dispatch on the host and
        // rely on a short timeout to bounce back and poll the nested side.
        // We can't easily split this without calloop, so we accept some
        // latency on the host's response.
        let pending_nested = nested_pair.is_some();
        let _ = pending_nested;
        if let Err(e) = event_queue.blocking_dispatch(&mut host_state) {
            let exhausted = matches!(&e, wayland_client::DispatchError::Backend(_));
            if exhausted {
                info!("Wayland connection closed by host; shutting down");
                break;
            }
            warn!(error = ?e, "host blocking dispatch failed");
            std::thread::sleep(Duration::from_millis(20));
        }

        // Quick poll-loop to drain the nested sockets while we're not
        // blocked on the host. For M1 a single iteration per loop is
        // enough; the inner timeout above keeps us responsive.
        if let Some(pair) = nested_pair.as_mut() {
            pair.drain_new_clients();
            pair.dispatch_clients();
            pair.flush_clients();
        }
        let _ = &conn;
        let _ = Duration::from_millis(0);
    }
    Ok(())
}

/// Pair of (Smithay display, listening socket + smithay state). Owned by
/// `run_loop` once the host has its first configure.
struct NestedPair {
    display: smithay::reexports::wayland_server::Display<crate::server::SmithayState>,
    socket: smithay::reexports::wayland_server::ListeningSocket,
    state: Box<crate::server::SmithayState>,
    socket_name: String,
}

impl NestedPair {
    fn open(host_state: &HostState) -> anyhow::Result<Self> {
        let formats = vec![(
            smithay::backend::allocator::Fourcc::Xrgb8888,
            smithay::backend::allocator::Modifier::Invalid,
        )];
        let main_device = render_node_default();
        let game_size = host_state.cli.game_size_tuple();
        let (server, state, _dh, _outcome, override_dir) = crate::server::NestedServer::bind(
            "noste-seat",
            &main_device,
            &formats,
            game_size,
        )
        .context("NestedServer::bind failed")?;
        let socket_name = server.socket_name.clone();
        let display = server.display;
        let socket = server.socket;

        // Spawn the child eagerly now that the socket exists so the game
        // process picks up `WAYLAND_DISPLAY=noste-N`. If the bind lived
        // under our `/tmp/noste-$uid` fallback, the child receives a
        // matching `XDG_RUNTIME_DIR` override so `WAYLAND_DISPLAY` resolves
        // against the right directory.
        if !host_state.cli.command.is_empty() {
            let xdg_override = if override_dir.as_os_str().is_empty() {
                None
            } else {
                Some(override_dir)
            };
            let spec = crate::launch::SpawnSpec::from_cli(
                &host_state.cli,
                socket_name.clone(),
                xdg_override,
            )
            .expect("cli.command non-empty checked above");
            match crate::launch::spawn(&spec) {
                Ok(child) => info!(pid = child.id(), "child launched"),
                Err(e) => warn!(error = %e, "child launch failed"),
            }
        }

        Ok(Self {
            display,
            socket,
            state: Box::new(state),
            socket_name,
        })
    }

    fn drain_new_clients(&mut self) {
    use std::sync::Arc;
    loop {
        match self.socket.accept() {
            Ok(Some(stream)) => {
                let data = Arc::new(crate::server::ClientState::default());
                if let Err(e) = self.display.handle().insert_client(stream, data) {
                    warn!(error = %e, "insert_client failed");
                    continue;
                }
                debug!("new nested Wayland client");
            }
            Ok(None) => break,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => {
                warn!(error = %e, "ListeningSocket::accept failed");
                break;
            }
        }
    }
}

    fn dispatch_clients(&mut self) {
        match self.display.dispatch_clients(&mut *self.state) {
            Ok(_) => {}
            Err(e) => warn!(error = %e, "Display::dispatch_clients failed"),
        }
    }

    fn flush_clients(&mut self) {
        if let Err(e) = self.display.flush_clients() {
            warn!(error = %e, "Display::flush_clients failed");
        }
    }
}

fn render_node_default() -> String {
    // M1: query /sys/class/drm directly to find the DRM render node. This
    // bypasses EGL's `EGLDevice::enumerate`, which requires an active
    // EGLDisplay and yields "Erroneous EGL call" on glibc-musl-style
    // libEGL stacks in CI. The host's "main" device is the GPU's primary
    // `renderD128` for a single-GPU box; for multi-GPU setups we pick the
    // first non-boot node.
    let dir = std::fs::read_dir("/sys/class/drm").ok();
    if let Some(dir) = dir {
        let mut primaries: Vec<String> = Vec::new();
        let mut renders: Vec<String> = Vec::new();
        for entry in dir.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let path = |minor_kind: &str| -> Option<String> {
                let node = format!("/dev/drm/by-path/pci-0000:00:00.0-{minor_kind}");
                if std::path::Path::new(&node).exists() {
                    Some(node)
                } else {
                    let direct = std::fs::read_link(format!("/sys/class/drm/{name}/device/driver"))
                        .ok();
                    if let Some(target) = direct {
                        return Some(format!(
                            "/dev/dri/{}{}",
                            target.to_string_lossy(),
                            minor_kind.get(minor_kind.len() - 1..).unwrap_or("")
                        ));
                    }
                    let _ = minor_kind;
                    None
                }
            };
            if name.starts_with("renderD") {
                renders.push(format!("/dev/dri/{name}"));
            } else if name.starts_with("card") {
                primaries.push(format!("/dev/dri/{name}"));
            } else {
                let _ = path;
            }
        }
        if let Some(r) = renders.into_iter().next() {
            return r;
        }
        if let Some(p) = primaries.into_iter().next() {
            return p;
        }
    }
    "/dev/dri/renderD128".into()
}

/// Block on a Wayland `ReadEventsGuard` for at most `timeout` so the nested
/// Smithay display's loop can be served while the host is idle. After the
/// poll returns with the fd readable, we actually consume the guard so the
/// libwayland read is committed — otherwise dropping the guard would cancel
/// the pending read.
fn poll_with_timeout(
    guard: wayland_client::backend::ReadEventsGuard,
    timeout: std::time::Duration,
) -> anyhow::Result<()> {
    use std::os::unix::io::{AsFd, AsRawFd};
    let fd = guard.connection_fd();
    let raw_fd = fd.as_raw_fd();
    let mut pollfd = libc::pollfd {
        fd: raw_fd,
        events: libc::POLLIN as i16,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: pollfd is valid for the duration of this call.
    let rc = unsafe { libc::poll(&mut pollfd as *mut _, 1, ms) };
    let revents = pollfd.revents;
    tracing::trace!(?revents, rc, "host poll_with_timeout returned");
    if revents & libc::POLLIN != 0 {
        // Read everything that's pending. Subsequent `dispatch_pending`
        // will hand the events to our state. Errors here are normally
        // "connection closed" — surface up higher.
        match guard.read() {
            Ok(n) => tracing::trace!(read = n, "host guard.read ok"),
            Err(e) => tracing::warn!(error = %e, "guard.read failed"),
        }
    } else {
        // No fd readiness. Dropping the guard cancels the pending read.
        drop(guard);
    }
    if rc < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::Interrupted {
            return Ok(());
        }
        return Err(anyhow::anyhow!("poll() failed: {e}"));
    }
    Ok(())
}


// ----------------------------------------------------------------------------
// State

pub struct HostState {
    /// Stashed for later use; M1+ wires the `cli` knobs (game size, refresh,
    /// scaler, force-grab-cursor, child cmd) into the live state loop.
    #[allow(dead_code)]
    cli: Resolved,

    exiting: bool,
    configure_received: bool,
    last_serial: Option<u32>,
    /// Logical pixel size of the host window.
    window_logical_size: (u32, u32),
    /// Effective host scale factor (1.0 if fractional-scale is unavailable).
    scale_factor: f64,
    /// What the user asked for up front (`-f`).
    want_fullscreen: bool,
    /// Last-confirmed fullscreen state coming back from the host.
    is_fullscreen: bool,

    // Globals we need.
    compositor: Option<WlCompositor>,
    subcompositor: Option<WlSubcompositor>,
    xdg_wm_base: Option<XdgWmBase>,
    decoration_manager: Option<ZxdgDecorationManagerV1>,
    viewporter: Option<WpViewporter>,
    pixel_mgr: Option<WpSinglePixelBufferManagerV1>,
    fractional_scale_mgr: Option<WpFractionalScaleManagerV1>,
    seat: Option<WlSeat>,

    // Window resources.
    root_surface: Option<WlSurface>,
    root_viewport: Option<WpViewport>,
    root_buffer: Option<RootBuffer>,
    xdg_surface: Option<XdgSurface>,
    toplevel: Option<XdgToplevel>,
    toplevel_decoration: Option<ZxdgToplevelDecorationV1>,
    fractional_scale_obj: Option<WpFractionalScaleV1>,
    keyboard: Option<WlKeyboard>,

    /// `0` means neither super is down. Bits 0 and 1 track left/right.
    super_pressed_mods: u8,

    /// Content (game) subsurface — placed below the root, viewport'd to the
    /// content rect of the host window. M1 attaches a single-pixel buffer
    /// here; M2 will swap it for either a composited dmabuf (M1/M7) or a
    /// direct passthrough from the nested client (M7 hybrid path).
    content_surface: Option<WlSurface>,
    content_subsurface: Option<WlSubsurface>,
    content_viewport: Option<WpViewport>,
    content_buffer: Option<RootBuffer>,
    /// Game size last seen at configure time, used to drive `geometry::layout`.
    content_layout: Option<Layout>,
}

/// Whether the black-fill content buffer is a `wp_single_pixel_buffer_v1` 1x1
/// (the cheap case) or — in M1, on fallback — a `wl_shm` produced 1x1 buffer.
#[derive(Clone)]
enum RootBuffer {
    SinglePixel(WlBuffer),
}

impl HostState {
    fn from_cli(cli: Resolved) -> Self {
        Self {
            scale_factor: 1.0,
            want_fullscreen: cli.initial_fullscreen,
            window_logical_size: cli.initial_window_size,
            cli,
            exiting: false,
            configure_received: false,
            last_serial: None,
            is_fullscreen: false,
            compositor: None,
            subcompositor: None,
            xdg_wm_base: None,
            decoration_manager: None,
            viewporter: None,
            pixel_mgr: None,
            fractional_scale_mgr: None,
            seat: None,
            root_surface: None,
            root_viewport: None,
            root_buffer: None,
            xdg_surface: None,
            toplevel: None,
            toplevel_decoration: None,
            fractional_scale_obj: None,
            keyboard: None,
            super_pressed_mods: 0,
            content_surface: None,
            content_subsurface: None,
            content_viewport: None,
            content_buffer: None,
            content_layout: None,
        }
    }

    fn should_exit(&self) -> bool {
        self.exiting
    }

    /// Used by the run_loop driver to decide when to bring up the nested
    /// Smithay display.
    pub fn first_configure_received(&self) -> bool {
        self.configure_received
    }

    /// Set up the toplevel window once both `wl_compositor` and
    /// `xdg_wm_base` are bound.
    fn try_create_window(&mut self, qh: &QueueHandle<Self>) {
        let (compositor, wm_base) = match (self.compositor.as_ref(), self.xdg_wm_base.as_ref()) {
            (Some(c), Some(b)) => (c, b),
            _ => return,
        };
        if self.root_surface.is_some() {
            return;
        }

        let surface = compositor.create_surface(qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, qh, ());
        let toplevel = xdg_surface.get_toplevel(qh, ());

        toplevel.set_title("Nøste".into());
        toplevel.set_app_id("noste".into());

        if let Some(vp) = self.viewporter.as_ref() {
            self.root_viewport = Some(vp.get_viewport(&surface, qh, ()));
        }
        if let Some(dec_man) = self.decoration_manager.as_ref() {
            let dec = dec_man.get_toplevel_decoration(&toplevel, qh, ());
            // Tell the host we want it to draw the decoration; the host may
            // disagree and request client-side, in which case we don't draw
            // anything extra (and we'll notice it via
            // ZxdgToplevelDecorationV1::Configure).
            dec.set_mode(DecorationMode::ServerSide);
            self.toplevel_decoration = Some(dec);
        }
        if let Some(fsm) = self.fractional_scale_mgr.as_ref() {
            self.fractional_scale_obj = Some(fsm.get_fractional_scale(&surface, qh, ()));
        }

        // Push initial state to the toplevel. The host will respond with a
        // xdg_surface.configure event that we then ack.
        self.apply_toplevel_state(&toplevel);

        // The protocol requires an initial commit without a buffer; the host
        // will respond with xdg_surface.configure telling us what size we
        // should target. We don't attach a buffer here — that happens in
        // `commit_black_frame()` once we know what scale and size to use.
        surface.commit();

        self.root_surface = Some(surface);
        self.xdg_surface = Some(xdg_surface);
        self.toplevel = Some(toplevel);
    }

    /// Push the current fullscreen state to the toplevel.
    fn apply_toplevel_state(&self, tl: &XdgToplevel) {
        if self.want_fullscreen || self.is_fullscreen {
            tl.set_fullscreen(None);
        } else {
            tl.unset_fullscreen();
        }
    }

    /// Compute the (physical-pixel) size of the host window.
    fn physical_size(&self) -> (u32, u32) {
        let (lw, lh) = self.window_logical_size;
        let pw = ((lw as f64) * self.scale_factor).round() as u32;
        let ph = ((lh as f64) * self.scale_factor).round() as u32;
        (pw.max(1), ph.max(1))
    }

    /// Lazily create the (black) content buffer when the surface is ready.
    fn ensure_buffer(&mut self, qh: &QueueHandle<Self>) {
        if self.root_buffer.is_some() || self.root_surface.is_none() {
            return;
        }
        if let Some(mgr) = self.pixel_mgr.as_ref() {
            let buf =
                mgr.create_u32_rgba_buffer(0, 0, 0, u32::MAX, qh, ());
            self.root_buffer = Some(RootBuffer::SinglePixel(buf));
        }
    }

    /// Lazily create the content (game) subsurface, viewport, and placeholder
    /// buffer. M1 attaches a single-pixel black inside the content rect so we
    /// visually confirm the placement; the M2 renderer swaps that out for a
    /// real dmabuf.
    ///
    /// Only treats the resource set as "fully ready" once *all four*
    /// pieces are in place: surface, subsurface, viewport, and buffer.
    /// Otherwise the next call will attempt creation again, which is
    /// important because some globals (notably `wl_subcompositor` and
    /// `wp_viewporter`) often arrive a round-trip after the first
    /// xdg_surface::configure.
    fn ensure_content_subsurface(&mut self, qh: &QueueHandle<Self>) {
        if self.content_subsurface.is_some()
            && self.content_viewport.is_some()
            && self.content_buffer.is_some()
        {
            return;
        }
        let comp = self.compositor.clone();
        let sub = self.subcompositor.clone();
        let root = self.root_surface.clone();
        let (Some(comp), Some(sub), Some(root)) = (comp, sub, root) else {
            return;
        };
        if self.content_surface.is_none() {
            let surface = comp.create_surface(qh, ());
            self.content_surface = Some(surface);
        }
        let surface = self.content_surface.as_ref().unwrap();
        if self.content_subsurface.is_none() {
            let ss = sub.get_subsurface(surface, &root, qh, ());
            // Sub-surfaces live *above* their parent's main surface per
            // the Wayland spec, so the content rectangle shows the game
            // on top of the root's black bars; the root is visible only
            // through the letterbox / pillarbox gaps outside the rect.
            self.content_subsurface = Some(ss);
        }
        if self.content_viewport.is_none() {
            if let Some(vp) = self.viewporter.as_ref() {
                self.content_viewport = Some(vp.get_viewport(surface, qh, ()));
            } else {
                return;
            }
        }
        if self.content_buffer.is_none() {
            if let Some(mgr) = self.pixel_mgr.as_ref() {
                // 1x1 white inside the content rect — the bars still show
                // through (because the root is opaque black underneath
                // and our viewport maps the 1x1 to the content rect).
                let buf =
                    mgr.create_u32_rgba_buffer(u32::MAX, u32::MAX, u32::MAX, u32::MAX, qh, ());
                self.content_buffer = Some(RootBuffer::SinglePixel(buf));
            } else {
                return;
            }
        }
    }

    /// (Re-)commit the black frame to the host. We re-commit on every scale
    /// or size change because we have to update the viewport destination;
    /// the host requires a fresh commit to apply the change.
    fn commit_black_frame(&self) {
        let surface = match self.root_surface.as_ref() {
            Some(s) => s,
            None => return,
        };
        let dest = self.physical_size();

        if let Some(vp) = self.root_viewport.as_ref() {
            vp.set_destination(dest.0 as i32, dest.1 as i32);
        }

        let buf = match self.root_buffer.as_ref() {
            Some(RootBuffer::SinglePixel(b)) => b,
            None => return,
        };
        surface.attach(Some(buf), 0, 0);
        surface.set_opaque_region(None);
        surface.damage_buffer(0, 0, dest.0 as i32, dest.1 as i32);
        surface.commit();
    }

    /// (Re-)commit the content subsurface: position it inside the
    /// content rect and attach the placeholder buffer, viewport'd to
    /// the rect. We compute the rect from the current window size and
    /// the fixed game size (PLAN §3.3).
    fn commit_content_frame(&mut self, qh: &QueueHandle<Self>) {
        self.ensure_content_subsurface(qh);
        let (Some(surface), Some(viewport), Some(buffer), Some(subsurface)) = (
            self.content_surface.as_ref(),
            self.content_viewport.as_ref(),
            self.content_buffer.as_ref(),
            self.content_subsurface.as_ref(),
        ) else {
            return;
        };
        let (gw, gh) = self.cli.game_size_tuple();
        if gw == 0 || gh == 0 {
            return;
        }
        let phys = self.physical_size();
        // Convert the physical window size back into logical pixels for the
        // layout computation; geometry::layout works in logical space.
        let logical_w = (phys.0 as f64 / self.scale_factor).round() as u32;
        let logical_h = (phys.1 as f64 / self.scale_factor).round() as u32;
        let layout = compute_layout(gw, gh, logical_w, logical_h, self.cli.scaler);
        let (cx, cy, cw, ch) = layout.content_rect;
        // Position the subsurface in *physical* pixels (the host will
        // undo the host scale when reading our x/y for native placement).
        let phys_x = (cx as f64 * self.scale_factor).round() as i32;
        let phys_y = (cy as f64 * self.scale_factor).round() as i32;
        let phys_w = (cw as f64 * self.scale_factor).round() as i32;
        let phys_h = (ch as f64 * self.scale_factor).round() as i32;
        subsurface.set_position(phys_x, phys_y);
        viewport.set_destination(phys_w, phys_h);
        let RootBuffer::SinglePixel(buf) = buffer;
        surface.attach(Some(buf), 0, 0);
        surface.set_opaque_region(None);
        surface.damage_buffer(0, 0, phys_w, phys_h);
        surface.commit();
        self.content_layout = Some(layout);
    }

    fn set_meta_pressed(&mut self, key: u32, pressed: bool) {
        let mask: u8 = match key {
            EVDEV_KEY_LEFTMETA => 0b0001,
            EVDEV_KEY_RIGHTMETA => 0b0010,
            _ => return,
        };
        if pressed {
            self.super_pressed_mods |= mask;
        } else {
            self.super_pressed_mods &= !mask;
        }
    }

    fn toggle_fullscreen(&mut self) {
        if let Some(tl) = self.toplevel.as_ref() {
            self.is_fullscreen = !self.is_fullscreen;
            if self.is_fullscreen {
                tl.set_fullscreen(None);
            } else {
                tl.unset_fullscreen();
            }
        }
    }
}

// ----------------------------------------------------------------------------
// Dispatch

impl Dispatch<wl_registry::WlRegistry, ()> for HostState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } => {
                debug!(name, %interface, version, "registry global");
                match interface.as_str() {
                    "wl_compositor" => {
                        let c = registry.bind::<WlCompositor, _, _>(name, version.min(4), qh, ());
                        state.compositor = Some(c);
                        state.try_create_window(qh);
                    }
                    "wl_subcompositor" => {
                        let s =
                            registry.bind::<WlSubcompositor, _, _>(name, version.min(1), qh, ());
                        state.subcompositor = Some(s);
                    }
                    "xdg_wm_base" => {
                        let b = registry.bind::<XdgWmBase, _, _>(name, version.min(6), qh, ());
                        state.xdg_wm_base = Some(b);
                        state.try_create_window(qh);
                    }
                    "zxdg_decoration_manager_v1" => {
                        let m = registry.bind::<ZxdgDecorationManagerV1, _, _>(
                            name,
                            version.min(2),
                            qh,
                            (),
                        );
                        state.decoration_manager = Some(m);
                        state.try_create_window(qh);
                    }
                    "wp_viewporter" => {
                        let v =
                            registry.bind::<WpViewporter, _, _>(name, version.min(1), qh, ());
                        state.viewporter = Some(v);
                        state.try_create_window(qh);
                    }
                    "wp_single_pixel_buffer_manager_v1" => {
                        let m = registry.bind::<WpSinglePixelBufferManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        );
                        state.pixel_mgr = Some(m);
                        state.try_create_window(qh);
                    }
                    "wp_fractional_scale_manager_v1" => {
                        let m = registry.bind::<WpFractionalScaleManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        );
                        state.fractional_scale_mgr = Some(m);
                        state.try_create_window(qh);
                    }
                    "wl_seat" => {
                        let s = registry.bind::<WlSeat, _, _>(name, version.min(7), qh, ());
                        state.seat = Some(s);
                    }
                    _ => {
                        trace!(name, %interface, version, "ignoring global");
                    }
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                warn!(name, "host removed a Wayland global; shutting down");
                state.exiting = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgWmBase, ()> for HostState {
    fn event(
        _: &mut Self,
        wm_base: &XdgWmBase,
        event: WmBaseEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let WmBaseEvent::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for HostState {
    fn event(
        state: &mut Self,
        surface: &XdgSurface,
        event: ShellSurfaceEvent,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let ShellSurfaceEvent::Configure { serial } = event {
            surface.ack_configure(serial);
            state.last_serial = Some(serial);
            state.configure_received = true;
            state.ensure_buffer(qh);
            state.commit_black_frame();
            state.commit_content_frame(qh);
        }
    }
}

impl Dispatch<XdgToplevel, ()> for HostState {
    fn event(
        state: &mut Self,
        toplevel: &XdgToplevel,
        event: ToplevelEvent,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            ToplevelEvent::Configure { width, height, states } => {
                let want_w = if width > 0 { width as u32 } else { state.window_logical_size.0 };
                let want_h =
                    if height > 0 { height as u32 } else { state.window_logical_size.1 };
                if want_w != state.window_logical_size.0
                    || want_h != state.window_logical_size.1
                {
                    state.window_logical_size = (want_w, want_h);
                }
                decode_states(&states, &mut state.is_fullscreen);
                state.apply_toplevel_state(toplevel);
                state.ensure_buffer(qh);
                state.commit_black_frame();
                state.commit_content_frame(qh);
            }
            ToplevelEvent::Close => {
                info!("host asked us to close");
                state.exiting = true;
            }
            _ => {}
        }
    }
}

fn decode_states(raw: &[u8], is_fullscreen: &mut bool) {
    for s in raw {
        let Ok(ts) = ToplevelState::try_from(u32::from(*s)) else {
            continue;
        };
        match ts {
            ToplevelState::Fullscreen => *is_fullscreen = true,
            ToplevelState::Maximized
            | ToplevelState::Resizing
            | ToplevelState::Suspended
            | ToplevelState::Activated => {}
            _ => {}
        }
    }
}

impl Dispatch<ZxdgToplevelDecorationV1, ()> for HostState {
    fn event(
        _state: &mut Self,
        _decoration: &ZxdgToplevelDecorationV1,
        event: DecorationEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let DecorationEvent::Configure { mode } = event {
            trace!(?mode, "decoration mode chosen by host");
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for HostState {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: FsEvent,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let FsEvent::PreferredScale { scale } = event {
            // `scale` is a fixed-point 8.8 value, so 120 represents 1.2x.
            let scale_f = scale as f64 / 120.0;
            if (scale_f - state.scale_factor).abs() > 1e-9 {
                state.scale_factor = scale_f;
                state.ensure_buffer(qh);
                state.commit_black_frame();
                state.commit_content_frame(qh);
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for HostState {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wayland_client::protocol::wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_seat::Event::Capabilities { capabilities } = event {
            if let WEnum::Value(caps) = capabilities {
                if caps.contains(SeatCapability::Keyboard) {
                    if state.keyboard.is_none() {
                        state.keyboard = Some(seat.get_keyboard(qh, ()));
                    }
                } else if let Some(kb) = state.keyboard.take() {
                    drop(kb);
                }
            }
        }
    }
}

impl Dispatch<WlSubsurface, ()> for HostState {
    fn event(
        _: &mut Self,
        _: &WlSubsurface,
        _: wayland_client::protocol::wl_subsurface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlKeyboard, ()> for HostState {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Key { key, state: keystate, .. } => {
                let pressed = matches!(keystate, WEnum::Value(WlKeyState::Pressed));
                if key == EVDEV_KEY_LEFTMETA || key == EVDEV_KEY_RIGHTMETA {
                    state.set_meta_pressed(key, pressed);
                }
                if pressed && key == EVDEV_KEY_F && state.super_pressed_mods != 0 {
                    state.toggle_fullscreen();
                }
            }
            wl_keyboard::Event::Leave { .. } => {
                // Drop modifier state so an alt-tab doesn't leave a "stuck"
                // Super gating future F presses.
                state.super_pressed_mods = 0;
            }
            _ => {}
        }
    }
}

// ----------------------------------------------------------------------------
// No-op handlers for proxy types whose events we don't care about.

impl Dispatch<WlCompositor, ()> for HostState {
    fn event(
        _: &mut Self,
        _: &WlCompositor,
        _: wayland_client::protocol::wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WlSubcompositor, ()> for HostState {
    fn event(
        _: &mut Self,
        _: &WlSubcompositor,
        _: wayland_client::protocol::wl_subcompositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ZxdgDecorationManagerV1, ()> for HostState {
    fn event(
        _: &mut Self,
        _: &ZxdgDecorationManagerV1,
        _event: wayland_protocols::xdg::decoration::zv1::client::zxdg_decoration_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WpViewporter, ()> for HostState {
    fn event(
        _: &mut Self,
        _: &WpViewporter,
        _: <WpViewporter as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WpViewport, ()> for HostState {
    fn event(
        _: &mut Self,
        _: &WpViewport,
        _: <WpViewport as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WpSinglePixelBufferManagerV1, ()> for HostState {
    fn event(
        _: &mut Self,
        _: &WpSinglePixelBufferManagerV1,
        _: <WpSinglePixelBufferManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WlBuffer, ()> for HostState {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        _: wayland_client::protocol::wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WpFractionalScaleManagerV1, ()> for HostState {
    fn event(
        _: &mut Self,
        _: &WpFractionalScaleManagerV1,
        _: <WpFractionalScaleManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WlSurface, ()> for HostState {
    fn event(
        _: &mut Self,
        _: &WlSurface,
        _: wayland_client::protocol::wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
