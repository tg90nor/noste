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
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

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

    let mut state = HostState::from_cli(cli);

    // Synchronous round-trip: tells us which globals the host supports and
    // their versions, which lets us set up the window.
    event_queue.roundtrip(&mut state).context("initial round-trip")?;

    // The window's surface itself only materialises once both
    // `wl_compositor` and `xdg_wm_base` have been bound.
    if state.root_surface.is_none() {
        if state.compositor.is_none() {
            return Err(anyhow!(
                "host did not advertise `wl_compositor`; required for the host window"
            ));
        }
        if state.xdg_wm_base.is_none() {
            return Err(anyhow!(
                "host did not advertise `xdg_wm_base`; required for the host window"
            ));
        }
    }

    // Optional globals: warn if missing; the window still works.
    if state.pixel_mgr.is_none() {
        warn!(
            "host does not advertise `wp_single_pixel_buffer_manager_v1`; \
             bars will use wl_shm with a 1x1 black buffer (not yet implemented in M0)"
        );
    }
    if state.viewporter.is_none() {
        warn!(
            "host does not advertise `wp_viewporter`; \
             multi-scale rendering and content placement will be approximate"
        );
    }
    if state.fractional_scale_mgr.is_none() {
        debug!("host does not advertise `wp_fractional_scale_manager_v1`");
    }
    if state.decoration_manager.is_none() {
        warn!(
            "host did not advertise `zxdg_decoration_manager_v1`; \
             we will not request server-side decorations"
        );
    }

    // Drive the loop until shut down.
    while !state.should_exit() {
        event_queue
            .dispatch_pending(&mut state)
            .context("dispatching pending events")?;
        if state.should_exit() {
            break;
        }
        if let Err(e) = event_queue.blocking_dispatch(&mut state) {
            use wayland_client::DispatchError::Backend;
            let exhausted = matches!(&e, Backend(_));
            if exhausted {
                info!("Wayland connection closed by host; shutting down");
                break;
            }
            return Err(e).context("dispatch events");
        }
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
        }
    }

    fn should_exit(&self) -> bool {
        self.exiting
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
