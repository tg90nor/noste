//! Triple-buffered GPU rendering. The renderer takes the (Wgpu-format)
//! buffer of the nested game window and re-blits it — scaled, with the user's
//! chosen filter — into a content dmabuf that the host-side content
//! subsurface consumes.
//!
//! See `docs/ARCHITECTURE.md` §5; the M1 path uses Smithay's
//! [`GlesRenderer`] fed by a single EGL context bound to a GBM device. M7
//! widens this with a direct-passthrough path (no copy on the GPU).

#![allow(dead_code)] // wired in over M1+

use std::os::unix::io::OwnedFd;

use smithay::backend::{
    allocator::{
        dmabuf::{Dmabuf, DmabufFlags},
        gbm::{GbmAllocator, GbmBuffer, GbmBufferFlags, GbmDevice},
        Allocator as _, Buffer, Fourcc, Modifier,
    },
    drm::{DrmDeviceFd, DrmNode},
    egl::{EGLContext, EGLDevice, EGLDisplay},
    renderer::{
        element::{
            surface::{render_elements_from_surface_tree, WaylandSurfaceRenderElement},
            Kind,
        },
        gles::GlesRenderer,
        utils::draw_render_elements,
        Bind, Color32F, Frame, Renderer as _, TextureFilter,
    },
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{DeviceFd, Rectangle, Size, Transform};

use crate::geometry::{Filter, Layout};

/// Configuration for the GLES renderer: which DRM device to render on and
/// what format/modifier we advertise to nested Wayland clients. In M1 we
/// start with XRGB8888 / `INVALID_MODIFIER` (linear) for portability;
/// M8 widens this for explicit-sync on NVIDIA.
#[derive(Debug, Clone)]
pub struct RenderConfig {
    /// Path to the render node we picked at startup, e.g.
    /// `/dev/dri/renderD128`. PROMPT_SECTION_NOTE §3 says this should mirror
    /// the host's "main device"; for M1 we just pick the first non-software
    /// EGL/GL device we can find, which on a single-GPU system is always the
    /// right one.
    pub device_path: String,
    /// DRM fourcc of the content dmabuf pool. XRGB8888 is universally
    /// supported.
    pub format: Fourcc,
    /// Modifier for the pool. `INVALID_MODIFIER` ⇒ linear, scan-out.
    pub modifier: Modifier,
}

impl RenderConfig {
    /// Pick up the first non-software EGL device and resolve its render-node
    /// path. Falls back to any software device if no hardware one was
    /// available (a software fallback is fine for M1 basic operation).
    pub fn detect() -> anyhow::Result<Self> {
        let devices = EGLDevice::enumerate().map_err(|e| {
            anyhow::anyhow!("EGLDevice::enumerate failed (no EGL_EXT_device_query?): {e}")
        })?;
        let mut pick: Option<EGLDevice> = None;
        for dev in devices {
            if !dev.is_software() {
                pick = Some(dev);
                break;
            }
            pick.get_or_insert(dev);
        }
        let dev = pick.ok_or_else(|| anyhow::anyhow!("no EGL devices found"))?;
        let path = dev
            .render_device_path()
            .or_else(|_| dev.drm_device_path())
            .map_err(|e| anyhow::anyhow!("could not resolve DRM device path for EGL device: {e}"))?;
        Ok(Self {
            device_path: path.to_string_lossy().into_owned(),
            format: Fourcc::Xrgb8888,
            modifier: Modifier::Invalid,
        })
    }
}

/// A wrapped glm-buffer with a stable FD set (passed to `zwp_linux_dmabuf_v1`
/// feedback) and the buffer object exported as a `Dmabuf` ready to bind.
pub struct GpuRenderer {
    pub gles: GlesRenderer,
    /// The GBM device the renderer was opened against. Reexported so that
    /// the dmabuf feedback binding layer picks the same device path.
    pub gbm_device: GbmDevice<DrmDeviceFd>,
    pub config: RenderConfig,
    pool: Vec<Dmabuf>,
    next: usize,
    current_size: Option<(u32, u32)>,
}

impl GpuRenderer {
    pub fn new(config: RenderConfig) -> anyhow::Result<Self> {
        // Resolve the device node (PRIMARY or RENDER) and ask libdrm for the
        // matching render node so that we can actually drive GLES off EGL.
        let node = DrmNode::from_path(&config.device_path).map_err(|e| {
            anyhow::anyhow!("could not resolve {:?} as a DRM node: {e}", config.device_path)
        })?;
        let mut path_buf = node.dev_path();
        if path_buf.is_none() {
            if let Some(Ok(rendered)) = node.node_with_type(drm::node::NodeType::Render) {
                path_buf = rendered.dev_path();
            }
        }
        let node_path = path_buf.ok_or_else(|| {
            anyhow::anyhow!("DRM node {:?} has no /dev/dri render path", node)
        })?;
        let raw_fd: OwnedFd = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(node_path)?
            .into();
        let device_fd = DeviceFd::from(raw_fd);
        let drm_fd = DrmDeviceFd::new(device_fd);

        // Open libgbm on top of the same fd, then construct smithay's
        // wrapper via `GbmDevice::new(device, raw)`.
        let gbm_device =
            GbmDevice::new(drm_fd.clone()).map_err(|e| anyhow::anyhow!("gbm_create_device failed: {e}"))?;

        // EGL context bound to the GBM device.
        let egl_display = unsafe { EGLDisplay::new(gbm_device.clone()) }
            .map_err(|e| anyhow::anyhow!("could not create EGL display: {e}"))?;
        let context = EGLContext::new(&egl_display)
            .map_err(|e| anyhow::anyhow!("could not create EGL context: {e}"))?;
        let gles = unsafe { GlesRenderer::new(context) }
            .map_err(|e| anyhow::anyhow!("could not create GLES renderer: {e}"))?;

        Ok(Self {
            gles,
            gbm_device,
            config,
            pool: Vec::new(),
            next: 0,
            current_size: None,
        })
    }

    /// The path of the render node the renderer was bound to; used by the
    /// nested compositor's `zwp_linux_dmabuf_v1` default feedback.
    pub fn device_path(&self) -> &str {
        &self.config.device_path
    }

    /// Pick the next content dmabuf in rotation, allocating a fresh
    /// triple-buffered pool if size / format changed.
    pub fn acquire_target(&mut self, width: u32, height: u32) -> anyhow::Result<&mut Dmabuf> {
        if self.pool.is_empty() || self.current_size != Some((width, height)) {
            self.pool.clear();
            let mut alloc = GbmAllocator::new(
                self.gbm_device.clone(),
                GbmBufferFlags::SCANOUT | GbmBufferFlags::RENDERING,
            );
            for _ in 0..3 {
                let bo: GbmBuffer = alloc
                    .create_buffer(width, height, self.config.format, &[self.config.modifier])
                    .map_err(|e| anyhow::anyhow!("contents gbm create_buffer failed: {e}"))?;
                let dmabuf = Dmabuf::builder_from_buffer(&bo, DmabufFlags::empty())
                    .build()
                    .ok_or_else(|| anyhow::anyhow!("contents Dmabuf builder returned None"))?;
                self.pool.push(dmabuf);
            }
            self.current_size = Some((width, height));
            self.next = 0;
        }
        let idx = self.next % self.pool.len();
        self.next = (self.next + 1) % self.pool.len();
        Ok(&mut self.pool[idx])
    }

    /// Render the nested client's [`WlSurface`] tree into the content
    /// dmabuf pool buffer at the destination size implied by [`layout`].
    /// Returns the freshly-filled buffer the caller should attach to the
    /// host-side content subsurface.
    pub fn render_surface(
        &mut self,
        surface: &WlSurface,
        target: &mut Dmabuf,
        layout: &Layout,
    ) -> anyhow::Result<()> {
        // Pick the sampling filter based on the user-chosen scale mode.
        match layout.filter {
            Filter::Nearest => {
                let _ = self.gles.downscale_filter(TextureFilter::Nearest);
                let _ = self.gles.upscale_filter(TextureFilter::Nearest);
            }
            Filter::Linear => {
                let _ = self.gles.downscale_filter(TextureFilter::Linear);
                let _ = self.gles.upscale_filter(TextureFilter::Linear);
            }
        }

        let elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> = render_elements_from_surface_tree(
            &mut self.gles,
            surface,
            (0i32, 0i32),
            1.0,
            1.0,
            Kind::Unspecified,
        );

        let out_size = Size::from((target.size().w, target.size().h));
        let damage = Rectangle::from_size(out_size);

        let mut framebuffer = self
            .gles
            .bind(target)
            .map_err(|e| anyhow::anyhow!("GLES bind(dmabuf) failed: {e}"))?;
        let mut frame = self
            .gles
            .render(&mut framebuffer, out_size, Transform::Flipped180)
            .map_err(|e| anyhow::anyhow!("frame.render failed: {e}"))?;
        frame
            .clear(Color32F::new(0.0, 0.0, 0.0, 1.0), &[damage])
            .map_err(|e| anyhow::anyhow!("frame.clear failed: {e}"))?;
        draw_render_elements(&mut frame, 1.0, &elements, &[damage])
            .map_err(|e| anyhow::anyhow!("draw_render_elements failed: {e}"))?;
        let _sync = frame.finish();
        Ok(())
    }
}
