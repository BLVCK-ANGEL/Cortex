use std::{
    ffi::c_void,
    slice,
    sync::{Arc, OnceLock},
};

use anyhow::{Context, Result};
use gpui_util::ResultExt;
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND},
        Graphics::{
            Direct3D::*,
            Direct3D11::*,
            DirectComposition::*,
            DirectWrite::*,
            Dxgi::{Common::*, *},
        },
    },
    core::{HSTRING, IUnknown, Interface},
};

use crate::directx_renderer::shader_resources::{RawShaderBytes, ShaderModule, ShaderTarget};
use crate::*;
use gpui::*;

pub(crate) const DISABLE_DIRECT_COMPOSITION: &str = "GPUI_DISABLE_DIRECT_COMPOSITION";
const RENDER_TARGET_FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
// This configuration is used for MSAA rendering on paths only, and it's guaranteed to be supported by DirectX 11.
const PATH_MULTISAMPLE_COUNT: u32 = 4;
const MAX_INSTANCE_BUFFER_SIZE: usize = 256 * 1024 * 1024;

/// cortex: lets the text calibration override what the system reports.
fn text_setting(name: &str, system: f32) -> f32 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(system)
}

pub(crate) struct FontInfo {
    pub gamma_ratios: [f32; 4],
    pub grayscale_enhanced_contrast: f32,
    pub subpixel_enhanced_contrast: f32,
    pub is_bgr: bool,
}

pub(crate) struct DirectXRenderer {
    hwnd: HWND,
    atlas: Arc<DirectXAtlas>,
    /// The devices of a window opened while they were still being created, until everything below is made with them
    /// (`create_pending`).
    pending_devices: Option<SharedDirectXDevices>,
    devices: Option<DirectXRendererDevices>,
    resources: Option<DirectXResources>,
    globals: DirectXGlobalElements,
    pipelines: Option<DirectXRenderPipelines>,
    direct_composition: Option<DirectComposition>,
    font_info: &'static FontInfo,

    width: u32,
    height: u32,

    /// Whether this window draws through DirectComposition. Fixed at creation: a device recovery that failed half way
    /// leaves `direct_composition` empty, and the next attempt must still make the same kind of swap chain.
    disable_direct_composition: bool,
    /// The CPU-upload textures of the NV12 surfaces drawn lately, by surface id.
    nv12_textures: std::collections::HashMap<u64, Nv12Textures>,
    /// Opened shared `ID3D11Fence` pairs for zero-copy NV12 producers, keyed by monotonic `device_id`.
    opened_fences: std::collections::HashMap<u64, OpenedSharedFences>,
    /// Opened shared `DXGI_FORMAT_NV12` slot textures and Y/UV SRVs, keyed by `(pool_id, slot_index)`.
    shared_nv12_slots: std::collections::HashMap<(u64, u32), OpenedSharedNv12Slot>,
    /// Most recent shared `pool_id` observed for each `surface` id, for immediate cleanup on drop or resize.
    surface_pools: std::collections::HashMap<u64, u64>,
    /// Frames rendered so far, for dropping the textures of surfaces no longer drawn.
    rendered_frames: u64,

    /// Whether we want to skip drwaing due to device lost events.
    ///
    /// In that case we want to discard the first frame that we draw as we got reset in the middle of a frame
    /// meaning we lost all the allocated gpu textures and scene resources.
    skip_draws: bool,
    /// Whether the DirectComposition swap chain and viewport targets were intentionally detached
    /// while the window is hidden. They are recreated lazily on the next render.
    swap_chain_detached: bool,
}

/// Direct3D objects
#[derive(Clone)]
pub(crate) struct DirectXRendererDevices {
    pub(crate) adapter: IDXGIAdapter1,
    pub(crate) adapter_luid: Option<u64>,
    pub(crate) dxgi_factory: IDXGIFactory6,
    pub(crate) device: ID3D11Device,
    pub(crate) device_context: ID3D11DeviceContext,
    device1: Option<ID3D11Device1>,
    device5: Option<ID3D11Device5>,
    context4: Option<ID3D11DeviceContext4>,
    dxgi_device: Option<IDXGIDevice>,
    annotation: Option<ID3DUserDefinedAnnotation>,
}

struct BlurResources {
    _texture: ID3D11Texture2D,
    rtv: Option<ID3D11RenderTargetView>,
    srv: Option<ID3D11ShaderResourceView>,
    width: u32,
    height: u32,
}

struct DirectXResources {
    // Direct3D rendering objects
    swap_chain: IDXGISwapChain1,
    render_target: Option<ID3D11Texture2D>,
    render_target_view: Option<ID3D11RenderTargetView>,

    // Path intermediate textures (with MSAA), each made at the viewport's size the first time a frame needs it:
    // the resolved one by paths and backdrop blur, the multisampled one by paths only. Windows that draw neither keep
    // no copy of the viewport besides the swap chain's.
    path_intermediate: Option<(ID3D11Texture2D, Option<ID3D11ShaderResourceView>)>,
    path_intermediate_msaa: Option<(ID3D11Texture2D, Option<ID3D11RenderTargetView>)>,

    // Lazy scratch texture for 2-pass separable backdrop blur
    blur: Option<BlurResources>,

    // Cached viewport
    viewport: D3D11_VIEWPORT,
}

/// One NV12 surface as the shader reads it (`Nv12Surface` in `shaders.hlsl`).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct Nv12SurfaceInstance {
    bounds: Bounds<ScaledPixels>,
    content_mask: Bounds<ScaledPixels>,
    black: f32,
    luma: f32,
    cr_r: f32,
    cb_b: f32,
    cb_g: f32,
    cr_g: f32,
    opacity: f32,
    chroma_centred: f32,
    corner_radius: f32,
    pad: [f32; 3],
}

/// The two planes of one NV12 surface.
struct Nv12Textures {
    width: u32,
    height: u32,
    generation: Option<u64>,
    last_frame: u64,
    luma: ID3D11Texture2D,
    chroma: ID3D11Texture2D,
    luma_view: Option<ID3D11ShaderResourceView>,
    chroma_view: Option<ID3D11ShaderResourceView>,
}

impl Nv12Textures {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        let plane = |width: u32,
                     height: u32,
                     format: DXGI_FORMAT|
         -> Result<(ID3D11Texture2D, Option<ID3D11ShaderResourceView>)> {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }?;
            let texture = texture.context("NV12 plane texture missing")?;
            let mut view = None;
            unsafe { device.CreateShaderResourceView(&texture, None, Some(&mut view)) }?;
            Ok((texture, view))
        };
        let (luma, luma_view) = plane(width, height, DXGI_FORMAT_R8_UNORM)?;
        let (chroma, chroma_view) = plane(width / 2, height / 2, DXGI_FORMAT_R8G8_UNORM)?;
        Ok(Self {
            width,
            height,
            generation: None,
            last_frame: 0,
            luma,
            chroma,
            luma_view,
            chroma_view,
        })
    }

    fn upload(&self, device_context: &ID3D11DeviceContext, data: &[u8]) {
        let luma_len = self.width as usize * self.height as usize;
        if data.len() < luma_len + luma_len / 2 {
            return;
        }
        unsafe {
            device_context.UpdateSubresource(
                &self.luma,
                0,
                None,
                data.as_ptr() as _,
                self.width,
                0,
            );
            device_context.UpdateSubresource(
                &self.chroma,
                0,
                None,
                data[luma_len..].as_ptr() as _,
                self.width,
                0,
            );
        }
    }
}

/// Opened shared `ID3D11Fence` pair for one producer `device_id`.
struct OpenedSharedFences {
    ready: ID3D11Fence,
    release: ID3D11Fence,
    last_frame: u64,
}

/// Opened shared `DXGI_FORMAT_NV12` slot texture and its `R8_UNORM` (Y) + `R8G8_UNORM` (UV) SRVs.
struct OpenedSharedNv12Slot {
    device_id: u64,
    width: u32,
    height: u32,
    last_frame: u64,
    _texture: ID3D11Texture2D,
    luma_view: Option<ID3D11ShaderResourceView>,
    chroma_view: Option<ID3D11ShaderResourceView>,
}

/// Validates an opened shared NV12 texture descriptor before binding plane SRVs.
/// Rejects keyed-mutex textures, array slices, non-NV12 formats, size mismatches, and non-shader-readable surfaces.
fn validate_shared_nv12_desc(desc: &D3D11_TEXTURE2D_DESC, width: u32, height: u32) -> Result<()> {
    anyhow::ensure!(
        desc.Format == DXGI_FORMAT_NV12,
        "shared NV12 texture has unexpected format {:?}",
        desc.Format
    );
    anyhow::ensure!(
        desc.Width == width && desc.Height == height,
        "shared NV12 texture dimensions {}x{} do not match frame {}x{}",
        desc.Width,
        desc.Height,
        width,
        height
    );
    anyhow::ensure!(
        desc.ArraySize == 1,
        "shared NV12 texture array size {} is unsupported",
        desc.ArraySize
    );
    anyhow::ensure!(
        (desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32) != 0,
        "shared NV12 texture lacks SHADER_RESOURCE bind flag"
    );
    anyhow::ensure!(
        (desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32) == 0,
        "shared NV12 keyed-mutex textures are rejected on the fence-synced fast path"
    );
    Ok(())
}

#[inline]
fn unbind_nv12_srvs(device_context: &ID3D11DeviceContext) {
    let null_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
    unsafe {
        device_context.VSSetShaderResources(0, Some(&null_srv));
        device_context.PSSetShaderResources(0, Some(&null_srv));
        device_context.PSSetShaderResources(2, Some(&null_srv));
    }
}

struct DirectXRenderPipelines {
    shadow_pipeline: PipelineState<Shadow>,
    backdrop_blur_pipeline: PipelineState<BackdropBlurInstance>,
    quad_pipeline: PipelineState<Quad>,
    path_rasterization_pipeline: PipelineState<PathRasterizationSprite>,
    path_sprite_pipeline: PipelineState<PathSprite>,
    underline_pipeline: PipelineState<Underline>,
    mono_sprites: PipelineState<MonochromeSprite>,
    subpixel_sprites: PipelineState<SubpixelSprite>,
    poly_sprites: PipelineState<PolychromeSprite>,
    nv12_surfaces: PipelineState<Nv12SurfaceInstance>,
}

#[derive(Default)]
struct DirectXGlobalElements {
    global_params_buffer: Option<ID3D11Buffer>,
    batch_params_buffer: Option<ID3D11Buffer>,
    sampler: Option<ID3D11SamplerState>,
    clamp_sampler: Option<ID3D11SamplerState>,
}

struct Annotation<'a>(&'a ID3DUserDefinedAnnotation);

impl<'a> Annotation<'a> {
    fn new(annotation: &'a ID3DUserDefinedAnnotation, label: HSTRING) -> Self {
        unsafe { annotation.BeginEvent(&label) };
        Self(annotation)
    }
}

impl Drop for Annotation<'_> {
    fn drop(&mut self) {
        unsafe { self.0.EndEvent() };
    }
}

struct DirectComposition {
    comp_device: IDCompositionDevice,
    comp_target: IDCompositionTarget,
    comp_visual: IDCompositionVisual,
}

impl DirectXRendererDevices {
    pub(crate) fn new(
        directx_devices: &DirectXDevices,
        disable_direct_composition: bool,
    ) -> Result<Self> {
        let DirectXDevices {
            adapter,
            dxgi_factory,
            device,
            device_context,
        } = directx_devices;
        let dxgi_device = if disable_direct_composition {
            None
        } else {
            Some(device.cast().context("Creating DXGI device")?)
        };
        let annotation = device_context.cast().ok();
        let adapter_luid = crate::directx_devices::adapter_luid(adapter);
        let device1 = device.cast().ok();
        let device5 = device.cast().ok();
        let context4 = device_context.cast().ok();

        Ok(Self {
            adapter: adapter.clone(),
            adapter_luid,
            dxgi_factory: dxgi_factory.clone(),
            device: device.clone(),
            device_context: device_context.clone(),
            device1,
            device5,
            context4,
            dxgi_device,
            annotation,
        })
    }
}

impl DirectXRenderer {
    pub(crate) fn new(
        hwnd: HWND,
        directx_devices: &SharedDirectXDevices,
        disable_direct_composition: bool,
    ) -> Result<Self> {
        if disable_direct_composition {
            log::info!("Direct Composition is disabled.");
        }

        let mut renderer = DirectXRenderer {
            hwnd,
            atlas: Arc::new(DirectXAtlas::new(directx_devices.clone())),
            pending_devices: Some(directx_devices.clone()),
            devices: None,
            resources: None,
            globals: DirectXGlobalElements::default(),
            pipelines: None,
            direct_composition: None,
            font_info: Self::get_font_info(),
            width: 1,
            height: 1,
            disable_direct_composition,
            nv12_textures: Default::default(),
            opened_fences: Default::default(),
            shared_nv12_slots: Default::default(),
            surface_pools: Default::default(),
            rendered_frames: 0,
            skip_draws: false,
            swap_chain_detached: false,
        };
        if directx_devices.is_ready() {
            renderer.create_pending()?;
        }
        Ok(renderer)
    }

    /// Makes the swap chain and the pipelines of a renderer that was created before its devices were ready, waiting
    /// for the devices. Does nothing after that.
    pub(crate) fn create_pending(&mut self) -> Result<()> {
        let Some(directx_devices) = self.pending_devices.clone() else {
            return Ok(());
        };
        let disable_direct_composition = self.disable_direct_composition;
        let devices =
            DirectXRendererDevices::new(directx_devices.wait(), disable_direct_composition)
                .context("Creating DirectX devices")?;
        let resources = DirectXResources::new(
            &devices,
            self.width,
            self.height,
            self.hwnd,
            disable_direct_composition,
        )
        .context("Creating DirectX resources")?;
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("Creating DirectX global elements")?;
        let pipelines = DirectXRenderPipelines::new(&devices.device)
            .context("Creating DirectX render pipelines")?;

        let direct_composition = if disable_direct_composition {
            None
        } else {
            let composition =
                DirectComposition::new(devices.dxgi_device.as_ref().unwrap(), self.hwnd)
                    .context("Creating DirectComposition")?;
            composition
                .set_swap_chain(&resources.swap_chain)
                .context("Setting swap chain for DirectComposition")?;
            Some(composition)
        };

        self.devices = Some(devices);
        self.resources = Some(resources);
        self.globals = globals;
        self.pipelines = Some(pipelines);
        self.direct_composition = direct_composition;
        self.pending_devices = None;
        Ok(())
    }

    pub(crate) fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.atlas.clone()
    }

    pub(crate) fn adapter_luid(&self) -> Option<u64> {
        self.devices.as_ref().and_then(|devices| devices.adapter_luid)
    }

    fn clear_nv12_caches(&mut self) {
        self.nv12_textures.clear();
        self.shared_nv12_slots.clear();
        self.opened_fences.clear();
        self.surface_pools.clear();
    }

    fn pre_draw(&self, clear_color: &[f32; 4]) -> Result<()> {
        let resources = self.resources.as_ref().context("resources missing")?;
        let device_context = &self
            .devices
            .as_ref()
            .context("devices missing")?
            .device_context;
        update_buffer(
            device_context,
            self.globals.global_params_buffer.as_ref().unwrap(),
            &[GlobalParams {
                gamma_ratios: self.font_info.gamma_ratios,
                viewport_size: [resources.viewport.Width, resources.viewport.Height],
                grayscale_enhanced_contrast: self.font_info.grayscale_enhanced_contrast,
                subpixel_enhanced_contrast: self.font_info.subpixel_enhanced_contrast,
                is_bgr: self.font_info.is_bgr as u32,
                _pad: [0; 3],
            }],
        )?;
        unsafe {
            device_context.ClearRenderTargetView(
                resources
                    .render_target_view
                    .as_ref()
                    .context("missing render target view")?,
                clear_color,
            );
            device_context
                .OMSetRenderTargets(Some(slice::from_ref(&resources.render_target_view)), None);
            device_context.RSSetViewports(Some(slice::from_ref(&resources.viewport)));
            device_context
                .VSSetConstantBuffers(0, Some(slice::from_ref(&self.globals.global_params_buffer)));
            device_context
                .VSSetConstantBuffers(1, Some(slice::from_ref(&self.globals.batch_params_buffer)));
            device_context
                .PSSetConstantBuffers(0, Some(slice::from_ref(&self.globals.global_params_buffer)));
        }
        Ok(())
    }

    #[inline]
    fn present(&mut self) -> Result<()> {
        let result = unsafe {
            self.resources
                .as_ref()
                .context("resources missing")?
                .swap_chain
                .Present(0, DXGI_PRESENT(0))
        };
        result.ok().context("Presenting swap chain failed")
    }

    /// Why the device stopped working, when it has: `GetDeviceRemovedReason`'s HRESULT
    /// (`DXGI_ERROR_DEVICE_REMOVED`, `_RESET`, `_HUNG`, `_DRIVER_INTERNAL_ERROR`, ...). `None` while it works.
    pub(crate) fn device_removed_reason(&self) -> Option<windows::core::HRESULT> {
        let devices = self.devices.as_ref()?;
        unsafe { devices.device.GetDeviceRemovedReason() }
            .err()
            .map(|error| error.code())
    }

    /// Whether draws are skipped until a forced render after a lost device.
    pub(crate) fn waiting_for_device(&self) -> bool {
        self.skip_draws
    }

    /// Whether the DirectComposition swap chain is currently detached for a hidden window.
    pub(crate) fn is_swap_chain_detached(&self) -> bool {
        self.swap_chain_detached
    }

    /// Detaches and drops the DirectComposition swap chain and viewport-sized render target
    /// resources while the window is hidden. Recreated lazily on the next draw.
    pub(crate) fn detach_swap_chain(&mut self) -> Result<bool> {
        if self.disable_direct_composition || self.swap_chain_detached || self.skip_draws {
            return Ok(false);
        }
        let (Some(composition), Some(devices)) =
            (self.direct_composition.as_ref(), self.devices.as_ref())
        else {
            return Ok(false);
        };
        if self.resources.is_none() {
            return Ok(false);
        }
        composition
            .clear_swap_chain()
            .context("Clearing swap chain from DirectComposition visual")?;
        let devices = devices.clone();
        unbind_nv12_srvs(&devices.device_context);
        self.clear_nv12_caches();
        unsafe {
            devices.device_context.OMSetRenderTargets(None, None);
        }
        if let Some(mut resources) = self.resources.take() {
            resources.render_target_view.take();
            resources.render_target.take();
            drop(resources);
        }
        unsafe {
            devices.device_context.Flush();
        }
        if let Ok(dxgi) = devices.device.cast::<IDXGIDevice3>() {
            unsafe {
                dxgi.Trim();
            }
        }
        self.swap_chain_detached = true;
        Ok(true)
    }

    /// Releases lazily recreated intermediate render targets (`path_intermediate`,
    /// `path_intermediate_msaa`, `blur`), clears texture shader-resource slots so dropped
    /// intermediates and atlas sheets are not pinned by the immediate context, flushes pending
    /// D3D11 commands, and asks DXGI to discard internal driver staging buffers and unused memory
    /// pools. Keeps the swap chain and main render target intact. No-op when draws are skipped or
    /// no device is attached.
    pub(crate) fn trim_gpu_memory(&mut self) {
        if self.skip_draws {
            return;
        }
        let Some(devices) = self.devices.as_ref() else {
            return;
        };
        let null_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
        unsafe {
            devices
                .device_context
                .VSSetShaderResources(0, Some(&null_srv));
            devices
                .device_context
                .PSSetShaderResources(0, Some(&null_srv));
            devices
                .device_context
                .PSSetShaderResources(2, Some(&null_srv));
        }
        if let Some(resources) = self.resources.as_mut()
            && (resources.path_intermediate.is_some()
                || resources.path_intermediate_msaa.is_some()
                || resources.blur.is_some())
        {
            // Rebind only the main render target in case a prior failed path/blur draw left
            // an intermediate RTV attached to output-merger state.
            unsafe {
                if resources.render_target_view.is_some() {
                    devices.device_context.OMSetRenderTargets(
                        Some(slice::from_ref(&resources.render_target_view)),
                        None,
                    );
                } else {
                    devices.device_context.OMSetRenderTargets(None, None);
                }
            }
            resources.path_intermediate = None;
            resources.path_intermediate_msaa = None;
            resources.blur = None;
        }
        unsafe {
            devices.device_context.Flush();
        }
        if let Ok(dxgi) = devices.device.cast::<IDXGIDevice3>() {
            unsafe {
                dxgi.Trim();
            }
        }
    }

    fn ensure_swap_chain(&mut self) -> Result<()> {
        if !self.swap_chain_detached {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = DirectXResources::new(
            devices,
            self.width,
            self.height,
            self.hwnd,
            self.disable_direct_composition,
        )
        .context("Recreating detached DirectX resources")?;
        if let Some(composition) = &self.direct_composition {
            composition
                .set_swap_chain(&resources.swap_chain)
                .context("Reattaching swap chain for DirectComposition")?;
        }
        unsafe {
            devices
                .device_context
                .OMSetRenderTargets(Some(slice::from_ref(&resources.render_target_view)), None);
        }
        self.resources = Some(resources);
        self.swap_chain_detached = false;
        Ok(())
    }

    pub(crate) fn handle_device_lost(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        try_to_recover_from_device_lost(|| {
            self.handle_device_lost_impl(directx_devices)
                .context("DirectXRenderer handling device lost")
        })
    }

    fn handle_device_lost_impl(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        let disable_direct_composition = self.disable_direct_composition;
        // Draws stay skipped until the recovery below has succeeded and a forced render clears this: should any step
        // fail, the renderer is left without devices, and a draw must not reach for them.
        self.skip_draws = true;
        self.swap_chain_detached = false;
        self.pending_devices = None;
        // Release lost-device NV12 texture, shared slot, fence, and SRV COM refs before reporting live objects or
        // tearing down the device, so they do not stay pinned if recovery fails mid-way.
        self.clear_nv12_caches();

        unsafe {
            #[cfg(debug_assertions)]
            if let Some(devices) = &self.devices {
                report_live_objects(&devices.device)
                    .context("Failed to report live objects after device lost")
                    .log_err();
            }

            self.resources.take();
            if let Some(devices) = &self.devices {
                devices.device_context.OMSetRenderTargets(None, None);
                devices.device_context.ClearState();
                devices.device_context.Flush();
                #[cfg(debug_assertions)]
                report_live_objects(&devices.device)
                    .context("Failed to report live objects after device lost")
                    .log_err();
            }

            self.direct_composition.take();
            self.devices.take();
        }

        #[cfg(feature = "test-support")]
        if crate::health::testing::take(&crate::health::testing::FAIL_RENDERER_RECREATIONS) {
            anyhow::bail!("renderer recreation failed on purpose (test hook)");
        }
        let devices = DirectXRendererDevices::new(directx_devices, disable_direct_composition)
            .context("Recreating DirectX devices")?;
        let resources = DirectXResources::new(
            &devices,
            self.width,
            self.height,
            self.hwnd,
            disable_direct_composition,
        )
        .context("Creating DirectX resources")?;
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("Creating DirectXGlobalElements")?;
        let pipelines = DirectXRenderPipelines::new(&devices.device)
            .context("Creating DirectXRenderPipelines")?;

        let direct_composition = if disable_direct_composition {
            None
        } else {
            let composition =
                DirectComposition::new(devices.dxgi_device.as_ref().unwrap(), self.hwnd)?;
            composition.set_swap_chain(&resources.swap_chain)?;
            Some(composition)
        };

        self.atlas
            .handle_device_lost(directx_devices.clone().into());

        unsafe {
            devices
                .device_context
                .OMSetRenderTargets(Some(slice::from_ref(&resources.render_target_view)), None);
        }
        self.devices = Some(devices);
        self.resources = Some(resources);
        self.globals = globals;
        self.pipelines = Some(pipelines);
        self.direct_composition = direct_composition;
        self.skip_draws = true;
        Ok(())
    }

    pub(crate) fn draw(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<()> {
        if self.skip_draws {
            // skip drawing this frame, we just recovered from a device lost event
            // and so likely do not have the textures anymore that are required for drawing
            crate::health::draw_skipped_device_lost();
            return Ok(());
        }
        #[cfg(feature = "test-support")]
        if crate::health::testing::take(&crate::health::testing::FAIL_DRAWS) {
            anyhow::bail!("draw failed on purpose (test hook)");
        }
        self.render(scene, background_appearance)?;
        self.present()
    }

    /// Clear the render target for `background_appearance` and encode every
    /// primitive batch of `scene` into it, without presenting. Shared by
    /// [`draw`](Self::draw) (which then presents) and
    /// [`render_to_image`](Self::render_to_image) (which reads the target back
    /// instead), so the two cannot drift.
    fn render(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<()> {
        self.create_pending()?;
        self.ensure_swap_chain()?;
        self.pre_draw(&match background_appearance {
            WindowBackgroundAppearance::Opaque => [1.0f32; 4],
            _ => [0.0f32; 4],
        })?;
        self.upload_scene_buffers(scene)?;
        self.rendered_frames += 1;
        if !self.nv12_textures.is_empty()
            || !self.shared_nv12_slots.is_empty()
            || !self.opened_fences.is_empty()
        {
            self.sweep_nv12_textures();
        }

        let annotation = self
            .devices
            .as_ref()
            .and_then(|devices| devices.annotation.clone())
            .filter(|annotation| unsafe { annotation.GetStatus().as_bool() });
        for batch in scene.batches() {
            let _annotation = annotation
                .as_ref()
                .map(|annotation| Annotation::new(annotation, HSTRING::from(batch.label())));
            match batch {
                PrimitiveBatch::Shadows(range) => self.draw_shadows(range.start, range.len()),
                PrimitiveBatch::BackdropBlurs(range) => {
                    self.draw_backdrop_blurs(&scene.backdrop_blurs[range])
                }
                PrimitiveBatch::Quads(range) => self.draw_quads(range.start, range.len()),
                PrimitiveBatch::Paths(range) => {
                    let paths = &scene.paths[range];
                    self.draw_paths_to_intermediate(paths)?;
                    self.draw_paths_from_intermediate(paths)
                }
                PrimitiveBatch::Underlines(range) => self.draw_underlines(range.start, range.len()),
                PrimitiveBatch::MonochromeSprites { texture_id, range } => {
                    self.draw_monochrome_sprites(texture_id, range.start, range.len())
                }
                PrimitiveBatch::SubpixelSprites { texture_id, range } => {
                    self.draw_subpixel_sprites(texture_id, range.start, range.len())
                }
                PrimitiveBatch::PolychromeSprites { texture_id, range } => {
                    self.draw_polychrome_sprites(texture_id, range.start, range.len())
                }
                PrimitiveBatch::Surfaces(range) => self.draw_surfaces(&scene.surfaces[range]),
            }
            .with_context(|| {
                format!(
                    "scene too large:\
                    {} paths, {} shadows, {} backdrop blurs, {} quads, {} underlines, {} mono, {} subpixel, {} poly, {} surfaces",
                    scene.paths.len(),
                    scene.shadows.len(),
                    scene.backdrop_blurs.len(),
                    scene.quads.len(),
                    scene.underlines.len(),
                    scene.monochrome_sprites.len(),
                    scene.subpixel_sprites.len(),
                    scene.polychrome_sprites.len(),
                    scene.surfaces.len(),
                )
            })?;
        }
        Ok(())
    }

    /// Render `scene` to an offscreen CPU image **without presenting** so
    /// the window need never be shown or visible (the macOS headless path
    /// goes through MetalRenderer; this is the Windows analogue). Draws into
    /// the existing render target, copies it into a `D3D11_USAGE_STAGING`
    /// texture, maps it, and converts BGRA to RGBA.
    #[cfg(feature = "test-support")]
    pub(crate) fn render_to_image(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<image::RgbaImage> {
        // A pending device-lost recovery (`skip_draws`) leaves the atlas holding
        // tile references from the previous device; drawing before the forced
        // re-render rebuilds them panics in `DirectXAtlasTextures::texture`.
        anyhow::ensure!(
            !self.skip_draws,
            "render_to_image unavailable while recovering from a lost device"
        );
        self.render(scene, background_appearance)?;

        let devices = self.devices.as_ref().context("devices missing")?;
        let device = &devices.device;
        let context = &devices.device_context;
        let resources = self.resources.as_ref().context("resources missing")?;
        let render_target = resources
            .render_target
            .as_ref()
            .context("render target missing")?;

        // A CPU-readable copy of the render target.
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { render_target.GetDesc(&mut desc) };
        let width = desc.Width;
        let height = desc.Height;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging))? };
        let staging = staging.context("creating staging texture")?;
        unsafe { context.CopyResource(&staging, render_target) };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let row_bytes = (width as usize) * 4;
        let mut pixels = vec![0u8; row_bytes * height as usize];
        // SAFETY: `Map` succeeded, so `pData` points at `RowPitch * height`
        // readable bytes for as long as the mapping is held, and `RowPitch >=
        // row_bytes` (it only ever adds trailing padding). `pixels` is sized
        // `row_bytes * height`, so every copy stays in bounds on both sides,
        // and the regions cannot overlap (`pixels` is a fresh allocation).
        unsafe {
            let src = mapped.pData as *const u8;
            for row in 0..height as usize {
                let s = src.add(row * mapped.RowPitch as usize);
                let d = pixels.as_mut_ptr().add(row * row_bytes);
                std::ptr::copy_nonoverlapping(s, d, row_bytes);
            }
            context.Unmap(&staging, 0);
        }
        // The render target is BGRA; image::RgbaImage expects RGBA.
        for px in pixels.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        image::RgbaImage::from_raw(width, height, pixels)
            .context("Failed to build RgbaImage from staging readback")
    }

    pub(crate) fn resize(&mut self, new_size: Size<DevicePixels>) -> Result<()> {
        let width = new_size.width.0.max(1) as u32;
        let height = new_size.height.0.max(1) as u32;
        if self.width == width && self.height == height {
            return Ok(());
        }
        self.width = width;
        self.height = height;
        if self.swap_chain_detached || self.pending_devices.is_some() {
            return Ok(());
        }

        // Clear all bound pipeline state and drop intermediate textures before resizing so
        // DirectComposition/D3D11 deferred destruction cannot keep internal references to
        // swap-chain buffer 0 alive (which causes `ResizeBuffers` to fail with
        // `DXGI_ERROR_INVALID_CALL` during fullscreen video transitions and triggers a
        // multi-second device-lost recovery cascade).
        let devices = self.devices.as_ref().context("devices missing")?;
        unsafe { devices.device_context.OMSetRenderTargets(None, None) };
        let resources = self.resources.as_mut().context("resources missing")?;
        resources.render_target.take();
        resources.render_target_view.take();
        resources.path_intermediate = None;
        resources.path_intermediate_msaa = None;
        resources.blur = None;
        unsafe {
            devices.device_context.ClearState();
            devices.device_context.Flush();
        }

        // Resizing the swap chain requires a call to the underlying DXGI adapter, which can return the device removed error.
        // The app might have moved to a monitor that's attached to a different graphics device.
        // When a graphics device is removed or reset, the desktop resolution often changes, resulting in a window size change.
        // But here we just return the error, because we are handling device lost scenarios elsewhere.
        let resize_res = unsafe {
            resources.swap_chain.ResizeBuffers(
                BUFFER_COUNT as u32,
                width,
                height,
                RENDER_TARGET_FORMAT,
                DXGI_SWAP_CHAIN_FLAG(0),
            )
        };
        if let Err(first_err) = resize_res {
            let device_ok = unsafe { devices.device.GetDeviceRemovedReason().is_ok() };
            if device_ok {
                unsafe {
                    devices.device_context.ClearState();
                    devices.device_context.Flush();
                }
                unsafe {
                    resources
                        .swap_chain
                        .ResizeBuffers(
                            BUFFER_COUNT as u32,
                            width,
                            height,
                            RENDER_TARGET_FORMAT,
                            DXGI_SWAP_CHAIN_FLAG(0),
                        )
                        .context("Failed to resize swap chain")?;
                }
            } else {
                return Err(first_err).context("Failed to resize swap chain");
            }
        }

        set_rasterizer_state(&devices.device, &devices.device_context)?;
        resources.recreate_resources(devices, width, height)?;

        unsafe {
            devices
                .device_context
                .OMSetRenderTargets(Some(slice::from_ref(&resources.render_target_view)), None);
        }

        Ok(())
    }

    fn upload_scene_buffers(&mut self, scene: &Scene) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;

        let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
        if !scene.shadows.is_empty() {
            pipelines.shadow_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.shadows,
            )?;
        }

        if !scene.quads.is_empty() {
            pipelines.quad_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.quads,
            )?;
        }

        if !scene.underlines.is_empty() {
            pipelines.underline_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.underlines,
            )?;
        }

        if !scene.monochrome_sprites.is_empty() {
            pipelines.mono_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.monochrome_sprites,
            )?;
        }

        if !scene.subpixel_sprites.is_empty() {
            pipelines.subpixel_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.subpixel_sprites,
            )?;
        }

        if !scene.polychrome_sprites.is_empty() {
            pipelines.poly_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.polychrome_sprites,
            )?;
        }

        Ok(())
    }

    fn draw_shadows(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
        pipelines.shadow_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_backdrop_blurs(&mut self, blurs: &[BackdropBlur]) -> Result<()> {
        if blurs.is_empty() {
            return Ok(());
        }

        let (vp_w, vp_h) = {
            let resources = self.resources.as_ref().context("resources missing")?;
            (
                resources.viewport.Width as i32,
                resources.viewport.Height as i32,
            )
        };
        if vp_w <= 0 || vp_h <= 0 {
            return Ok(());
        }

        let mut copies = Vec::with_capacity(blurs.len());
        let mut instances = Vec::with_capacity(blurs.len() * 2);

        for blur in blurs {
            let sigma = blur.blur_radius.0.clamp(0.0, 64.0);
            if sigma <= 0.5 || blur.opacity <= 0.0 {
                continue;
            }

            let clipped = blur.bounds.intersect(&blur.content_mask.bounds);
            if clipped.is_empty() {
                continue;
            }

            let mask = blur.content_mask.bounds;
            let mask_x0 = (mask.origin.x.0.floor() as i32).clamp(0, vp_w);
            let mask_y0 = (mask.origin.y.0.floor() as i32).clamp(0, vp_h);
            let mask_x1 = (mask.bottom_right().x.0.ceil() as i32).clamp(0, vp_w);
            let mask_y1 = (mask.bottom_right().y.0.ceil() as i32).clamp(0, vp_h);
            if mask_x1 <= mask_x0 || mask_y1 <= mask_y0 {
                continue;
            }

            let dst_x0 = (clipped.origin.x.0.floor() as i32).clamp(mask_x0, mask_x1);
            let dst_y0 = (clipped.origin.y.0.floor() as i32).clamp(mask_y0, mask_y1);
            let dst_x1 = (clipped.bottom_right().x.0.ceil() as i32).clamp(mask_x0, mask_x1);
            let dst_y1 = (clipped.bottom_right().y.0.ceil() as i32).clamp(mask_y0, mask_y1);
            if dst_x1 <= dst_x0 || dst_y1 <= dst_y0 {
                continue;
            }

            let pad = (sigma * 3.0).ceil() as i32;
            let src_x0 = (dst_x0 - pad).max(mask_x0);
            let src_y0 = (dst_y0 - pad).max(mask_y0);
            let src_x1 = (dst_x1 + pad).min(mask_x1);
            let src_y1 = (dst_y1 + pad).min(mask_y1);

            copies.push(D3D11_BOX {
                left: src_x0 as u32,
                top: src_y0 as u32,
                front: 0,
                right: src_x1 as u32,
                bottom: src_y1 as u32,
                back: 1,
            });

            let h_draw_bounds = Bounds {
                origin: point(ScaledPixels(dst_x0 as f32), ScaledPixels(src_y0 as f32)),
                size: size(
                    ScaledPixels((dst_x1 - dst_x0) as f32),
                    ScaledPixels((src_y1 - src_y0) as f32),
                ),
            };
            let v_draw_bounds = Bounds {
                origin: point(ScaledPixels(dst_x0 as f32), ScaledPixels(dst_y0 as f32)),
                size: size(
                    ScaledPixels((dst_x1 - dst_x0) as f32),
                    ScaledPixels((dst_y1 - dst_y0) as f32),
                ),
            };

            instances.push(BackdropBlurInstance {
                draw_bounds: h_draw_bounds,
                element_bounds: blur.bounds,
                corner_radii: blur.corner_radii,
                content_mask: h_draw_bounds,
                uv_min: [src_x0 as f32 + 0.5, src_y0 as f32 + 0.5],
                uv_max: [src_x1 as f32 - 0.5, src_y1 as f32 - 0.5],
                sigma,
                opacity: blur.opacity,
                fade_top: blur.fade_top.0,
                direction: 0,
            });
            instances.push(BackdropBlurInstance {
                draw_bounds: v_draw_bounds,
                element_bounds: blur.bounds,
                corner_radii: blur.corner_radii,
                content_mask: blur.content_mask.bounds,
                uv_min: [dst_x0 as f32 + 0.5, src_y0 as f32 + 0.5],
                uv_max: [dst_x1 as f32 - 0.5, src_y1 as f32 - 0.5],
                sigma,
                opacity: blur.opacity,
                fade_top: blur.fade_top.0,
                direction: 1,
            });
        }

        if copies.is_empty() {
            return Ok(());
        }

        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_mut().context("resources missing")?;
        let vp_w_u32 = vp_w as u32;
        let vp_h_u32 = vp_h as u32;
        let needs_alloc = resources
            .blur
            .as_ref()
            .is_none_or(|b| b.width != vp_w_u32 || b.height != vp_h_u32);
        if needs_alloc {
            fail_path_texture_for_test()?;
            resources.blur = Some(
                create_blur_resources(&devices.device, vp_w_u32, vp_h_u32).with_context(|| {
                    format!("creating the {vp_w_u32}x{vp_h_u32} backdrop blur texture")
                })?,
            );
        }
        resources.ensure_path_intermediate(&devices.device)?;
        let (path_intermediate_texture, path_intermediate_srv) = resources
            .path_intermediate
            .as_ref()
            .context("missing path intermediate")?;

        let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
        pipelines.backdrop_blur_pipeline.update_buffer(
            &devices.device,
            &devices.device_context,
            &instances,
        )?;

        let batch_params_buffer = self
            .globals
            .batch_params_buffer
            .as_ref()
            .context("batch params buffer missing")?;
        let render_target = resources
            .render_target
            .as_ref()
            .context("missing render target")?;
        let blur_res = resources.blur.as_ref().expect("blur resources initialized");
        let null_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];

        unsafe {
            devices
                .device_context
                .PSSetSamplers(0, Some(slice::from_ref(&self.globals.clamp_sampler)));
        }

        for (i, src_box) in copies.iter().enumerate() {
            unsafe {
                devices
                    .device_context
                    .OMSetRenderTargets(Some(slice::from_ref(&blur_res.rtv)), None);
                devices.device_context.CopySubresourceRegion(
                    path_intermediate_texture,
                    0,
                    src_box.left,
                    src_box.top,
                    0,
                    render_target,
                    0,
                    Some(src_box),
                );
                devices
                    .device_context
                    .PSSetShaderResources(0, Some(slice::from_ref(path_intermediate_srv)));
            }
            pipelines.backdrop_blur_pipeline.draw_range(
                &devices.device_context,
                batch_params_buffer,
                (i * 2) as u32,
                1,
            )?;

            unsafe {
                devices
                    .device_context
                    .PSSetShaderResources(0, Some(&null_srv));
                devices
                    .device_context
                    .OMSetRenderTargets(Some(slice::from_ref(&resources.render_target_view)), None);
                devices
                    .device_context
                    .PSSetShaderResources(0, Some(slice::from_ref(&blur_res.srv)));
                devices
                    .device_context
                    .PSSetShaderResources(2, Some(slice::from_ref(path_intermediate_srv)));
            }
            pipelines.backdrop_blur_pipeline.draw_range(
                &devices.device_context,
                batch_params_buffer,
                (i * 2 + 1) as u32,
                1,
            )?;

            unsafe {
                devices
                    .device_context
                    .PSSetShaderResources(0, Some(&null_srv));
                devices
                    .device_context
                    .PSSetShaderResources(2, Some(&null_srv));
            }
        }

        unsafe {
            devices
                .device_context
                .PSSetSamplers(0, Some(slice::from_ref(&self.globals.sampler)));
        }
        Ok(())
    }

    fn draw_quads(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
        pipelines.quad_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_paths_to_intermediate(&mut self, paths: &[Path<ScaledPixels>]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }

        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_mut().context("resources missing")?;
        resources.ensure_path_intermediate(&devices.device)?;
        resources.ensure_path_intermediate_msaa(&devices.device)?;
        let (path_intermediate_texture, _) = resources
            .path_intermediate
            .as_ref()
            .context("missing path intermediate")?;
        let (path_intermediate_msaa_texture, path_intermediate_msaa_view) = resources
            .path_intermediate_msaa
            .as_ref()
            .context("missing path intermediate msaa")?;
        // Clear intermediate MSAA texture
        unsafe {
            devices
                .device_context
                .ClearRenderTargetView(path_intermediate_msaa_view.as_ref().unwrap(), &[0.0; 4]);
            // Set intermediate MSAA texture as render target
            devices
                .device_context
                .OMSetRenderTargets(Some(slice::from_ref(path_intermediate_msaa_view)), None);
        }

        // Collect all vertices and sprites for a single draw call
        let mut vertices = Vec::new();

        for path in paths {
            vertices.extend(path.vertices.iter().map(|v| PathRasterizationSprite {
                xy_position: v.xy_position,
                st_position: v.st_position,
                color: path.color,
                bounds: path.clipped_bounds(),
            }));
        }

        let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
        pipelines.path_rasterization_pipeline.update_buffer(
            &devices.device,
            &devices.device_context,
            &vertices,
        )?;

        pipelines.path_rasterization_pipeline.draw(
            &devices.device_context,
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            vertices.len() as u32,
            1,
        )?;

        // Resolve MSAA to non-MSAA intermediate texture
        unsafe {
            devices.device_context.ResolveSubresource(
                path_intermediate_texture,
                0,
                path_intermediate_msaa_texture,
                0,
                RENDER_TARGET_FORMAT,
            );
            // Restore main render target
            devices
                .device_context
                .OMSetRenderTargets(Some(slice::from_ref(&resources.render_target_view)), None);
        }

        Ok(())
    }

    fn draw_paths_from_intermediate(&mut self, paths: &[Path<ScaledPixels>]) -> Result<()> {
        let Some(first_path) = paths.first() else {
            return Ok(());
        };

        // When copying paths from the intermediate texture to the drawable,
        // each pixel must only be copied once, in case of transparent paths.
        //
        // If all paths have the same draw order, then their bounds are all
        // disjoint, so we can copy each path's bounds individually. If this
        // batch combines different draw orders, we perform a single copy
        // for a minimal spanning rect.
        let sprites = if paths.last().unwrap().order == first_path.order {
            paths
                .iter()
                .map(|path| PathSprite {
                    bounds: path.clipped_bounds(),
                })
                .collect::<Vec<_>>()
        } else {
            let mut bounds = first_path.clipped_bounds();
            for path in paths.iter().skip(1) {
                bounds = bounds.union(&path.clipped_bounds());
            }
            vec![PathSprite { bounds }]
        };

        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_ref().context("resources missing")?;
        let (_, path_intermediate_srv) = resources
            .path_intermediate
            .as_ref()
            .context("missing path intermediate")?;
        let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
        pipelines.path_sprite_pipeline.update_buffer(
            &devices.device,
            &devices.device_context,
            &sprites,
        )?;

        // Draw the sprites with the path texture
        pipelines.path_sprite_pipeline.draw_with_texture(
            &devices.device_context,
            slice::from_ref(path_intermediate_srv),
            slice::from_ref(&self.globals.sampler),
            sprites.len() as u32,
        )
    }

    fn draw_underlines(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
        pipelines.underline_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_monochrome_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
        pipelines.mono_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn draw_subpixel_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
        pipelines.subpixel_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn draw_polychrome_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
        pipelines.poly_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn upload_cpu_nv12(
        &mut self,
        devices: &DirectXRendererDevices,
        surface_id: u64,
        width: u32,
        height: u32,
        generation: u64,
        data: &[u8],
    ) -> Result<(
        Option<ID3D11ShaderResourceView>,
        Option<ID3D11ShaderResourceView>,
    )> {
        let frame = self.rendered_frames;
        let textures = match self.nv12_textures.entry(surface_id) {
            std::collections::hash_map::Entry::Occupied(entry)
                if entry.get().width == width && entry.get().height == height =>
            {
                entry.into_mut()
            }
            entry => {
                let made = Nv12Textures::new(&devices.device, width, height)?;
                match entry {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        entry.insert(made);
                        entry.into_mut()
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => entry.insert(made),
                }
            }
        };
        textures.last_frame = frame;
        if textures.generation != Some(generation) {
            textures.upload(&devices.device_context, data);
            textures.generation = Some(generation);
        }
        Ok((textures.luma_view.clone(), textures.chroma_view.clone()))
    }

    fn open_shared_nv12(
        &mut self,
        devices: &DirectXRendererDevices,
        device1: &ID3D11Device1,
        device5: &ID3D11Device5,
        surface_id: u64,
        width: u32,
        height: u32,
        shared: &dyn SharedD3d11Nv12,
    ) -> Result<(
        Option<ID3D11ShaderResourceView>,
        Option<ID3D11ShaderResourceView>,
        ID3D11Fence,
        ID3D11Fence,
    )> {
        let frame = self.rendered_frames;
        let device_id = shared.device_id();
        let pool_id = shared.pool_id();
        let slot_index = shared.slot_index();

        if let Some(previous_pool) = self.surface_pools.insert(surface_id, pool_id)
            && previous_pool != pool_id
        {
            self.evict_pool_if_unused(previous_pool);
        }

        let (ready_fence, release_fence) = match self.opened_fences.entry(device_id) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.get_mut().last_frame = frame;
                (entry.get().ready.clone(), entry.get().release.clone())
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let ready_raw = HANDLE(shared.ready_fence_nt_handle() as *mut c_void);
                let release_raw = HANDLE(shared.release_fence_nt_handle() as *mut c_void);
                anyhow::ensure!(
                    !ready_raw.is_invalid() && !release_raw.is_invalid(),
                    "shared NV12 fence NT handle is invalid"
                );
                let mut ready: Option<ID3D11Fence> = None;
                unsafe { device5.OpenSharedFence(ready_raw, &mut ready) }
                    .context("OpenSharedFence(ready)")?;
                let ready = ready.context("OpenSharedFence(ready) returned null")?;
                let mut release: Option<ID3D11Fence> = None;
                unsafe { device5.OpenSharedFence(release_raw, &mut release) }
                    .context("OpenSharedFence(release)")?;
                let release = release.context("OpenSharedFence(release) returned null")?;
                let inserted = entry.insert(OpenedSharedFences {
                    ready,
                    release,
                    last_frame: frame,
                });
                (inserted.ready.clone(), inserted.release.clone())
            }
        };

        let slot_key = (pool_id, slot_index);
        let slot = match self.shared_nv12_slots.entry(slot_key) {
            std::collections::hash_map::Entry::Occupied(entry)
                if entry.get().device_id == device_id
                    && entry.get().width == width
                    && entry.get().height == height =>
            {
                let slot = entry.into_mut();
                slot.last_frame = frame;
                slot
            }
            entry => {
                let tex_raw = HANDLE(shared.texture_nt_handle() as *mut c_void);
                anyhow::ensure!(
                    !tex_raw.is_invalid(),
                    "shared NV12 texture NT handle is invalid"
                );
                let texture: ID3D11Texture2D = unsafe { device1.OpenSharedResource1(tex_raw) }
                    .context("OpenSharedResource1(nv12)")?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { texture.GetDesc(&mut desc) };
                validate_shared_nv12_desc(&desc, width, height)?;

                let y_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R8_UNORM,
                    ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_SRV {
                            MostDetailedMip: 0,
                            MipLevels: 1,
                        },
                    },
                };
                let uv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R8G8_UNORM,
                    ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_SRV {
                            MostDetailedMip: 0,
                            MipLevels: 1,
                        },
                    },
                };
                let mut luma_view = None;
                let mut chroma_view = None;
                unsafe {
                    devices.device.CreateShaderResourceView(
                        &texture,
                        Some(&y_desc),
                        Some(&mut luma_view),
                    )
                }
                .context("CreateShaderResourceView(NV12 Y)")?;
                unsafe {
                    devices.device.CreateShaderResourceView(
                        &texture,
                        Some(&uv_desc),
                        Some(&mut chroma_view),
                    )
                }
                .context("CreateShaderResourceView(NV12 UV)")?;
                let made = OpenedSharedNv12Slot {
                    device_id,
                    width,
                    height,
                    last_frame: frame,
                    _texture: texture,
                    luma_view,
                    chroma_view,
                };
                match entry {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        entry.insert(made);
                        entry.into_mut()
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => entry.insert(made),
                }
            }
        };

        Ok((
            slot.luma_view.clone(),
            slot.chroma_view.clone(),
            ready_fence,
            release_fence,
        ))
    }

    fn evict_pool_if_unused(&mut self, pool_id: u64) {
        if self.surface_pools.values().any(|&active| active == pool_id) {
            return;
        }
        self.shared_nv12_slots
            .retain(|&(cached_pool, _), _| cached_pool != pool_id);
        self.prune_orphaned_fences();
    }

    fn evict_producer_device(&mut self, device_id: u64) {
        self.opened_fences.remove(&device_id);
        self.shared_nv12_slots
            .retain(|_, slot| slot.device_id != device_id);
        let live_pools: std::collections::HashSet<u64> = self
            .shared_nv12_slots
            .keys()
            .map(|&(pool_id, _)| pool_id)
            .collect();
        self.surface_pools
            .retain(|_, pool_id| live_pools.contains(pool_id));
    }

    fn prune_orphaned_fences(&mut self) {
        let live_devices: std::collections::HashSet<u64> = self
            .shared_nv12_slots
            .values()
            .map(|slot| slot.device_id)
            .collect();
        self.opened_fences
            .retain(|device_id, _| live_devices.contains(device_id));
    }

    /// NV12 surfaces: CPU frames reuse an R8 luma and an R8G8 chroma texture per surface id, uploaded when
    /// `generation` changes; shared D3D11 frames bind opened `DXGI_FORMAT_NV12` textures directly via `R8_UNORM`
    /// (`t0`) and `R8G8_UNORM` (`t2`) SRVs synchronized with shared `ID3D11Fence`s.
    fn draw_surfaces(&mut self, surfaces: &[PaintSurface]) -> Result<()> {
        if surfaces.is_empty() {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?.clone();
        struct ResolvedSurface {
            luma: Option<ID3D11ShaderResourceView>,
            chroma: Option<ID3D11ShaderResourceView>,
            sync: Option<(Arc<dyn SharedD3d11Nv12>, ID3D11Fence, ID3D11Fence)>,
        }
        let mut instances = Vec::with_capacity(surfaces.len());
        let mut draws = Vec::with_capacity(surfaces.len());
        for surface in surfaces {
            let picture = &surface.nv12;
            let resolved = match &picture.source {
                Nv12Source::Cpu(data) => {
                    let (luma, chroma) = self.upload_cpu_nv12(
                        &devices,
                        picture.surface,
                        picture.width,
                        picture.height,
                        picture.generation,
                        (**data).as_ref(),
                    )?;
                    ResolvedSurface {
                        luma,
                        chroma,
                        sync: None,
                    }
                }
                Nv12Source::SharedD3d11(shared) => {
                    let same_adapter = devices.adapter_luid == Some(shared.adapter_luid());
                    let opened = match (
                        same_adapter,
                        devices.device1.as_ref(),
                        devices.device5.as_ref(),
                        devices.context4.as_ref(),
                    ) {
                        (true, Some(dev1), Some(dev5), Some(_)) => match self.open_shared_nv12(
                            &devices,
                            dev1,
                            dev5,
                            picture.surface,
                            picture.width,
                            picture.height,
                            shared.as_ref(),
                        ) {
                            Ok(res) => Some(res),
                            Err(err) => {
                                // Only fail the GPUI draw (which counts toward RECREATE_AFTER) when GPUI's own
                                // D3D11 device is actually removed; a dead producer video device must not poison
                                // GPUI's healthy renderer.
                                if unsafe { devices.device.GetDeviceRemovedReason() }.is_err() {
                                    return Err(err);
                                }
                                log::debug!(
                                    "shared NV12 open failed on healthy GPUI device (producer device_id={}): {err:#}",
                                    shared.device_id()
                                );
                                self.evict_producer_device(shared.device_id());
                                shared.report_device_error();
                                None
                            }
                        },
                        _ => None,
                    };
                    if let Some((luma, chroma, ready, release)) = opened {
                        ResolvedSurface {
                            luma,
                            chroma,
                            sync: Some((Arc::clone(shared), ready, release)),
                        }
                    } else if let Some(cpu_bytes) = shared.to_cpu_nv12() {
                        if cpu_bytes.len() != Nv12Frame::len(picture.width, picture.height) {
                            continue;
                        }
                        let (luma, chroma) = self.upload_cpu_nv12(
                            &devices,
                            picture.surface,
                            picture.width,
                            picture.height,
                            picture.generation,
                            &cpu_bytes,
                        )?;
                        ResolvedSurface {
                            luma,
                            chroma,
                            sync: None,
                        }
                    } else {
                        continue;
                    }
                }
            };
            let [black, luma, cr_r, cb_b, cb_g, cr_g] = picture.colour.coefficients();
            instances.push(Nv12SurfaceInstance {
                bounds: surface.bounds,
                content_mask: surface.content_mask.bounds,
                black,
                luma,
                cr_r,
                cb_b,
                cb_g,
                cr_g,
                opacity: surface.opacity,
                chroma_centred: if picture.colour.chroma_centred {
                    1.
                } else {
                    0.
                },
                corner_radius: surface.corner_radius.0,
                pad: [0.; 3],
            });
            draws.push(resolved);
        }
        if instances.is_empty() {
            return Ok(());
        }
        let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
        pipelines.nv12_surfaces.update_buffer(
            &devices.device,
            &devices.device_context,
            &instances,
        )?;
        let batch_params = self
            .globals
            .batch_params_buffer
            .clone()
            .context("batch params buffer missing")?;
        struct UnbindSrvs<'a>(&'a ID3D11DeviceContext);
        impl Drop for UnbindSrvs<'_> {
            fn drop(&mut self) {
                unbind_nv12_srvs(self.0);
            }
        }
        let _unbind_srvs = UnbindSrvs(&devices.device_context);
        for (index, item) in draws.into_iter().enumerate() {
            if let Some((ref shared, ref ready_fence, _)) = item.sync {
                let Some(ctx4) = devices.context4.as_ref() else {
                    continue;
                };
                if let Err(err) = unsafe { ctx4.Wait(ready_fence, shared.ready_value()) } {
                    if unsafe { devices.device.GetDeviceRemovedReason() }.is_err() {
                        return Err(err).context("Waiting on shared NV12 ready fence");
                    }
                    log::debug!(
                        "shared NV12 fence Wait failed on healthy GPUI device (producer device_id={}): {err}",
                        shared.device_id()
                    );
                    self.evict_producer_device(shared.device_id());
                    shared.report_device_error();
                    continue;
                }
            }
            unsafe {
                devices
                    .device_context
                    .PSSetShaderResources(2, Some(&[item.chroma]));
            }
            let pipelines = self.pipelines.as_mut().context("pipelines missing")?;
            pipelines.nv12_surfaces.draw_range_with_texture(
                &devices.device_context,
                &[item.luma],
                &batch_params,
                slice::from_ref(&self.globals.clamp_sampler),
                index as u32,
                1,
            )?;
            unbind_nv12_srvs(&devices.device_context);
            if let Some((shared, _, release_fence)) = item.sync
                && let Some(ctx4) = devices.context4.as_ref()
            {
                let release_value = shared.next_release_value();
                if release_value != 0 {
                    match unsafe { ctx4.Signal(&release_fence, release_value) } {
                        Ok(()) => shared.mark_released(release_value),
                        Err(err) => {
                            if unsafe { devices.device.GetDeviceRemovedReason() }.is_err() {
                                return Err(err).context("Signaling shared NV12 release fence");
                            }
                            log::debug!(
                                "shared NV12 fence Signal failed on healthy GPUI device (producer device_id={}): {err}",
                                shared.device_id()
                            );
                            self.evict_producer_device(shared.device_id());
                            shared.report_device_error();
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Releases the cached CPU textures and any opened shared NV12 slots/fences for one NV12 surface id.
    pub(crate) fn drop_nv12_surface(&mut self, surface: u64) {
        self.nv12_textures.remove(&surface);
        if let Some(pool_id) = self.surface_pools.remove(&surface) {
            self.evict_pool_if_unused(pool_id);
        }
    }

    /// Lets go of the textures, shared slots, and fences of surfaces not drawn for a while (their source ended or
    /// is off screen).
    fn sweep_nv12_textures(&mut self) {
        const KEEP_FRAMES: u64 = 120;
        const KEEP_SHARED_FRAMES: u64 = 60;
        let frame = self.rendered_frames;
        self.nv12_textures
            .retain(|_, textures| frame.saturating_sub(textures.last_frame) <= KEEP_FRAMES);
        let before = self.shared_nv12_slots.len();
        self.shared_nv12_slots
            .retain(|_, slot| frame.saturating_sub(slot.last_frame) <= KEEP_SHARED_FRAMES);
        if self.shared_nv12_slots.len() != before {
            let live_pools: std::collections::HashSet<u64> = self
                .shared_nv12_slots
                .keys()
                .map(|&(pool_id, _)| pool_id)
                .collect();
            self.surface_pools
                .retain(|_, pool_id| live_pools.contains(pool_id));
        }
        let live_devices: std::collections::HashSet<u64> = self
            .shared_nv12_slots
            .values()
            .map(|slot| slot.device_id)
            .collect();
        self.opened_fences.retain(|device_id, fences| {
            live_devices.contains(device_id)
                || frame.saturating_sub(fences.last_frame) <= KEEP_SHARED_FRAMES
        });
    }

    pub(crate) fn gpu_specs(&self) -> Result<GpuSpecs> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let desc = unsafe { devices.adapter.GetDesc1() }?;
        let is_software_emulated = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
        let device_name = String::from_utf16_lossy(&desc.Description)
            .trim_matches(char::from(0))
            .to_string();
        let driver_name = match desc.VendorId {
            0x10DE => "NVIDIA Corporation".to_string(),
            0x1002 => "AMD Corporation".to_string(),
            0x8086 => "Intel Corporation".to_string(),
            id => format!("Unknown Vendor (ID: {:#X})", id),
        };
        let driver_version = match desc.VendorId {
            0x10DE => nvidia::get_driver_version(),
            0x1002 => amd::get_driver_version(),
            // For Intel and other vendors, we use the DXGI API to get the driver version.
            _ => dxgi::get_driver_version(&devices.adapter),
        }
        .context("Failed to get gpu driver info")
        .log_err()
        .unwrap_or("Unknown Driver".to_string());
        Ok(GpuSpecs {
            is_software_emulated,
            device_name,
            driver_name,
            driver_info: driver_version,
        })
    }

    pub(crate) fn get_font_info() -> &'static FontInfo {
        static CACHED_FONT_INFO: OnceLock<FontInfo> = OnceLock::new();
        CACHED_FONT_INFO.get_or_init(|| unsafe {
            let factory: IDWriteFactory5 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).unwrap();
            let render_params: IDWriteRenderingParams1 =
                factory.CreateRenderingParams().unwrap().cast().unwrap();
            FontInfo {
                gamma_ratios: gpui::get_gamma_correction_ratios(text_setting(
                    "CORTEX_TEXT_GAMMA",
                    render_params.GetGamma(),
                )),
                grayscale_enhanced_contrast: text_setting(
                    "CORTEX_TEXT_CONTRAST",
                    render_params.GetGrayscaleEnhancedContrast(),
                ),
                subpixel_enhanced_contrast: render_params.GetEnhancedContrast(),
                is_bgr: render_params.GetPixelGeometry() == DWRITE_PIXEL_GEOMETRY_BGR,
            }
        })
    }

    pub(crate) fn mark_drawable(&mut self) {
        // A recovery that failed leaves no devices: keep skipping until one succeeds.
        if self.devices.is_some() && (self.resources.is_some() || self.swap_chain_detached) {
            self.skip_draws = false;
        }
    }
}

impl DirectXResources {
    pub fn new(
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
        hwnd: HWND,
        disable_direct_composition: bool,
    ) -> Result<Self> {
        let swap_chain = if disable_direct_composition {
            create_swap_chain(&devices.dxgi_factory, &devices.device, hwnd, width, height)?
        } else {
            create_swap_chain_for_composition(
                &devices.dxgi_factory,
                &devices.device,
                width,
                height,
            )?
        };

        let (render_target, render_target_view, viewport) =
            create_resources(devices, &swap_chain, width, height)?;
        set_rasterizer_state(&devices.device, &devices.device_context)?;

        Ok(Self {
            swap_chain,
            render_target: Some(render_target),
            render_target_view,
            path_intermediate: None,
            path_intermediate_msaa: None,
            blur: None,
            viewport,
        })
    }

    fn viewport_size(&self) -> (u32, u32) {
        (self.viewport.Width as u32, self.viewport.Height as u32)
    }

    /// Makes the resolved path intermediate texture if this viewport has none yet.
    fn ensure_path_intermediate(&mut self, device: &ID3D11Device) -> Result<()> {
        if self.path_intermediate.is_none() {
            let (width, height) = self.viewport_size();
            fail_path_texture_for_test()?;
            self.path_intermediate = Some(
                create_path_intermediate_texture(device, width, height)
                    .with_context(|| format!("creating the {width}x{height} path texture"))?,
            );
        }
        Ok(())
    }

    /// Makes the multisampled path intermediate texture if this viewport has none yet.
    fn ensure_path_intermediate_msaa(&mut self, device: &ID3D11Device) -> Result<()> {
        if self.path_intermediate_msaa.is_none() {
            let (width, height) = self.viewport_size();
            fail_path_texture_for_test()?;
            self.path_intermediate_msaa = Some(
                create_path_intermediate_msaa_texture_and_view(device, width, height)
                    .with_context(|| {
                        format!("creating the {width}x{height} multisampled path texture")
                    })?,
            );
        }
        Ok(())
    }

    #[inline]
    fn recreate_resources(
        &mut self,
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let (render_target, render_target_view, viewport) =
            create_resources(devices, &self.swap_chain, width, height)?;
        self.render_target = Some(render_target);
        self.render_target_view = render_target_view;
        self.path_intermediate = None;
        self.path_intermediate_msaa = None;
        self.blur = None;
        self.viewport = viewport;
        Ok(())
    }
}

impl DirectXRenderPipelines {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let shadow_pipeline = PipelineState::new(
            device,
            "shadow_pipeline",
            ShaderModule::Shadow,
            4,
            create_blend_state(device)?,
        )?;
        let backdrop_blur_pipeline = PipelineState::new(
            device,
            "backdrop_blur_pipeline",
            ShaderModule::BackdropBlur,
            8,
            create_opaque_blend_state(device)?,
        )?;
        let quad_pipeline = PipelineState::new(
            device,
            "quad_pipeline",
            ShaderModule::Quad,
            64,
            create_blend_state(device)?,
        )?;
        let path_rasterization_pipeline = PipelineState::new(
            device,
            "path_rasterization_pipeline",
            ShaderModule::PathRasterization,
            32,
            create_blend_state_for_path_rasterization(device)?,
        )?;
        let path_sprite_pipeline = PipelineState::new(
            device,
            "path_sprite_pipeline",
            ShaderModule::PathSprite,
            4,
            create_blend_state_for_path_sprite(device)?,
        )?;
        let underline_pipeline = PipelineState::new(
            device,
            "underline_pipeline",
            ShaderModule::Underline,
            4,
            create_blend_state(device)?,
        )?;
        let mono_sprites = PipelineState::new(
            device,
            "monochrome_sprite_pipeline",
            ShaderModule::MonochromeSprite,
            512,
            create_blend_state(device)?,
        )?;
        let subpixel_sprites = PipelineState::new(
            device,
            "subpixel_sprite_pipeline",
            ShaderModule::SubpixelSprite,
            512,
            create_blend_state_for_subpixel_rendering(device)?,
        )?;
        let poly_sprites = PipelineState::new(
            device,
            "polychrome_sprite_pipeline",
            ShaderModule::PolychromeSprite,
            16,
            create_blend_state(device)?,
        )?;

        let nv12_surfaces = PipelineState::new(
            device,
            "nv12_surface_pipeline",
            ShaderModule::Nv12Surface,
            4,
            create_blend_state(device)?,
        )?;

        Ok(Self {
            nv12_surfaces,
            shadow_pipeline,
            backdrop_blur_pipeline,
            quad_pipeline,
            path_rasterization_pipeline,
            path_sprite_pipeline,
            underline_pipeline,
            mono_sprites,
            subpixel_sprites,
            poly_sprites,
        })
    }
}

impl DirectComposition {
    pub fn new(dxgi_device: &IDXGIDevice, hwnd: HWND) -> Result<Self> {
        let comp_device = get_comp_device(dxgi_device)?;
        let comp_target = unsafe { comp_device.CreateTargetForHwnd(hwnd, false) }?;
        let comp_visual = unsafe { comp_device.CreateVisual() }?;

        Ok(Self {
            comp_device,
            comp_target,
            comp_visual,
        })
    }

    pub fn set_swap_chain(&self, swap_chain: &IDXGISwapChain1) -> Result<()> {
        unsafe {
            self.comp_visual.SetContent(swap_chain)?;
            self.comp_target.SetRoot(&self.comp_visual)?;
            self.comp_device.Commit()?;
        }
        Ok(())
    }

    pub fn clear_swap_chain(&self) -> Result<()> {
        unsafe {
            self.comp_visual.SetContent(None::<&IUnknown>)?;
            self.comp_device.Commit()?;
        }
        Ok(())
    }
}

impl DirectXGlobalElements {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let global_params_buffer = create_constant_buffer::<GlobalParams>(device)?;
        let batch_params_buffer = create_constant_buffer::<BatchParams>(device)?;

        let sampler = unsafe {
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_WRAP,
                AddressV: D3D11_TEXTURE_ADDRESS_WRAP,
                AddressW: D3D11_TEXTURE_ADDRESS_WRAP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: D3D11_FLOAT32_MAX,
            };
            let mut output = None;
            device.CreateSamplerState(&desc, Some(&mut output))?;
            output
        };

        let clamp_sampler = unsafe {
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: D3D11_FLOAT32_MAX,
            };
            let mut output = None;
            device.CreateSamplerState(&desc, Some(&mut output))?;
            output
        };

        Ok(Self {
            global_params_buffer,
            batch_params_buffer,
            sampler,
            clamp_sampler,
        })
    }
}

#[derive(Debug, Default)]
#[repr(C)]
struct GlobalParams {
    gamma_ratios: [f32; 4],
    viewport_size: [f32; 2],
    grayscale_enhanced_contrast: f32,
    subpixel_enhanced_contrast: f32,
    is_bgr: u32,
    _pad: [u32; 3],
}

#[derive(Clone, Copy, Debug, Default)]
#[repr(C, align(16))]
struct BatchParams {
    start_index: u32,
    _padding: [u32; 3],
}

const _: () = assert!(std::mem::size_of::<BatchParams>() == 16);

struct PipelineState<T> {
    label: &'static str,
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    buffer: ID3D11Buffer,
    buffer_size: usize,
    view: Option<ID3D11ShaderResourceView>,
    blend_state: ID3D11BlendState,
    _marker: std::marker::PhantomData<T>,
}

impl<T> PipelineState<T> {
    fn new(
        device: &ID3D11Device,
        label: &'static str,
        shader_module: ShaderModule,
        buffer_size: usize,
        blend_state: ID3D11BlendState,
    ) -> Result<Self> {
        let vertex = {
            let raw_shader = RawShaderBytes::new(shader_module, ShaderTarget::Vertex)?;
            create_vertex_shader(device, raw_shader.as_bytes())?
        };
        let fragment = {
            let raw_shader = RawShaderBytes::new(shader_module, ShaderTarget::Fragment)?;
            create_fragment_shader(device, raw_shader.as_bytes())?
        };
        let buffer = create_buffer(device, std::mem::size_of::<T>(), buffer_size)?;
        let view = create_buffer_view(device, &buffer)?;

        Ok(PipelineState {
            label,
            vertex,
            fragment,
            buffer,
            buffer_size,
            view,
            blend_state,
            _marker: std::marker::PhantomData,
        })
    }

    fn update_buffer(
        &mut self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
        data: &[T],
    ) -> Result<()> {
        if self.buffer_size < data.len() {
            let element_size = std::mem::size_of::<T>();
            let required_size = std::mem::size_of_val(data);
            anyhow::ensure!(
                required_size <= MAX_INSTANCE_BUFFER_SIZE,
                "{} buffer needs {required_size} bytes, above the maximum of {MAX_INSTANCE_BUFFER_SIZE}",
                self.label
            );
            let new_buffer_size = data
                .len()
                .next_power_of_two()
                .min(MAX_INSTANCE_BUFFER_SIZE / element_size);
            log::debug!(
                "Updating {} buffer size from {} to {}",
                self.label,
                self.buffer_size,
                new_buffer_size
            );
            let buffer = create_buffer(device, std::mem::size_of::<T>(), new_buffer_size)?;
            let view = create_buffer_view(device, &buffer)?;
            self.buffer = buffer;
            self.view = view;
            self.buffer_size = new_buffer_size;
        }
        update_buffer(device_context, &self.buffer, data)
    }

    fn draw(
        &self,
        device_context: &ID3D11DeviceContext,
        topology: D3D_PRIMITIVE_TOPOLOGY,
        vertex_count: u32,
        instance_count: u32,
    ) -> Result<()> {
        set_pipeline_state(
            device_context,
            slice::from_ref(&self.view),
            topology,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
        );
        unsafe {
            device_context.DrawInstanced(vertex_count, instance_count, 0, 0);
        }
        Ok(())
    }

    fn draw_with_texture(
        &self,
        device_context: &ID3D11DeviceContext,
        texture: &[Option<ID3D11ShaderResourceView>],
        sampler: &[Option<ID3D11SamplerState>],
        instance_count: u32,
    ) -> Result<()> {
        set_pipeline_state(
            device_context,
            slice::from_ref(&self.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
        );
        unsafe {
            device_context.PSSetSamplers(0, Some(sampler));
            device_context.VSSetShaderResources(0, Some(texture));
            device_context.PSSetShaderResources(0, Some(texture));

            device_context.DrawInstanced(4, instance_count, 0, 0);
        }
        Ok(())
    }

    fn draw_range(
        &self,
        device_context: &ID3D11DeviceContext,
        batch_params_buffer: &ID3D11Buffer,
        first_instance: u32,
        instance_count: u32,
    ) -> Result<()> {
        anyhow::ensure!(
            first_instance as usize + instance_count as usize <= self.buffer_size,
            "DirectX instance range exceeds the {} buffer",
            self.label
        );
        update_batch_start(device_context, batch_params_buffer, first_instance)?;
        set_pipeline_state(
            device_context,
            slice::from_ref(&self.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
        );
        unsafe {
            device_context.DrawInstanced(4, instance_count, 0, 0);
        }
        Ok(())
    }

    fn draw_range_with_texture(
        &self,
        device_context: &ID3D11DeviceContext,
        texture: &[Option<ID3D11ShaderResourceView>],
        batch_params_buffer: &ID3D11Buffer,
        sampler: &[Option<ID3D11SamplerState>],
        first_instance: u32,
        instance_count: u32,
    ) -> Result<()> {
        anyhow::ensure!(
            first_instance as usize + instance_count as usize <= self.buffer_size,
            "DirectX instance range exceeds the {} buffer",
            self.label
        );
        update_batch_start(device_context, batch_params_buffer, first_instance)?;
        set_pipeline_state(
            device_context,
            slice::from_ref(&self.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
        );
        unsafe {
            device_context.PSSetSamplers(0, Some(sampler));
            device_context.VSSetShaderResources(0, Some(texture));
            device_context.PSSetShaderResources(0, Some(texture));
            device_context.DrawInstanced(4, instance_count, 0, 0);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct PathRasterizationSprite {
    xy_position: Point<ScaledPixels>,
    st_position: Point<f32>,
    color: Background,
    bounds: Bounds<ScaledPixels>,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct PathSprite {
    bounds: Bounds<ScaledPixels>,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct BackdropBlurInstance {
    draw_bounds: Bounds<ScaledPixels>,
    element_bounds: Bounds<ScaledPixels>,
    corner_radii: Corners<ScaledPixels>,
    content_mask: Bounds<ScaledPixels>,
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    sigma: f32,
    opacity: f32,
    fade_top: f32,
    direction: u32,
}

const _: () = assert!(std::mem::size_of::<BackdropBlurInstance>() == 96);

impl Drop for DirectXRenderer {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        if let Some(devices) = &self.devices {
            report_live_objects(&devices.device).ok();
        }
    }
}

#[inline]
fn get_comp_device(dxgi_device: &IDXGIDevice) -> Result<IDCompositionDevice> {
    Ok(unsafe { DCompositionCreateDevice(dxgi_device)? })
}

fn create_swap_chain_for_composition(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<IDXGISwapChain1> {
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT as u32,
        // Composition SwapChains only support the DXGI_SCALING_STRETCH Scaling.
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        Flags: 0,
    };
    Ok(unsafe { dxgi_factory.CreateSwapChainForComposition(device, &desc, None)? })
}

fn create_swap_chain(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    hwnd: HWND,
    width: u32,
    height: u32,
) -> Result<IDXGISwapChain1> {
    use windows::Win32::Graphics::Dxgi::DXGI_MWA_NO_ALT_ENTER;

    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT as u32,
        Scaling: DXGI_SCALING_NONE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };
    let swap_chain =
        unsafe { dxgi_factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None) }?;
    unsafe { dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER) }?;
    Ok(swap_chain)
}

#[inline]
fn create_resources(
    devices: &DirectXRendererDevices,
    swap_chain: &IDXGISwapChain1,
    width: u32,
    height: u32,
) -> Result<(
    ID3D11Texture2D,
    Option<ID3D11RenderTargetView>,
    D3D11_VIEWPORT,
)> {
    let (render_target, render_target_view) =
        create_render_target_and_its_view(swap_chain, &devices.device)?;
    let viewport = D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: width as f32,
        Height: height as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    Ok((render_target, render_target_view, viewport))
}

#[inline]
fn create_render_target_and_its_view(
    swap_chain: &IDXGISwapChain1,
    device: &ID3D11Device,
) -> Result<(ID3D11Texture2D, Option<ID3D11RenderTargetView>)> {
    let render_target: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0) }?;
    let mut render_target_view = None;
    unsafe { device.CreateRenderTargetView(&render_target, None, Some(&mut render_target_view))? };
    Ok((render_target, render_target_view))
}

/// Fails a lazily made texture when a test asked for it (`health::testing::fail_next_path_textures`).
#[inline]
fn fail_path_texture_for_test() -> Result<()> {
    #[cfg(feature = "test-support")]
    if crate::health::testing::take(&crate::health::testing::FAIL_PATH_TEXTURES) {
        anyhow::bail!("texture creation failed on purpose (test hook)");
    }
    Ok(())
}

#[inline]
fn create_path_intermediate_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11ShaderResourceView>)> {
    let texture = unsafe {
        let mut output = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: RENDER_TARGET_FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        device.CreateTexture2D(&desc, None, Some(&mut output))?;
        output.unwrap()
    };

    let mut shader_resource_view = None;
    unsafe { device.CreateShaderResourceView(&texture, None, Some(&mut shader_resource_view))? };

    Ok((texture, Some(shader_resource_view.unwrap())))
}

#[inline]
fn create_blur_resources(device: &ID3D11Device, width: u32, height: u32) -> Result<BlurResources> {
    let (texture, srv) = create_path_intermediate_texture(device, width, height)?;
    let mut rtv = None;
    unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut rtv))? };
    Ok(BlurResources {
        _texture: texture,
        rtv,
        srv,
        width,
        height,
    })
}

#[inline]
fn create_path_intermediate_msaa_texture_and_view(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11RenderTargetView>)> {
    let msaa_texture = unsafe {
        let mut output = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: RENDER_TARGET_FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: PATH_MULTISAMPLE_COUNT,
                Quality: D3D11_STANDARD_MULTISAMPLE_PATTERN.0 as u32,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        device.CreateTexture2D(&desc, None, Some(&mut output))?;
        output.unwrap()
    };
    let mut msaa_view = None;
    unsafe { device.CreateRenderTargetView(&msaa_texture, None, Some(&mut msaa_view))? };
    Ok((msaa_texture, Some(msaa_view.unwrap())))
}

#[inline]
fn set_rasterizer_state(device: &ID3D11Device, device_context: &ID3D11DeviceContext) -> Result<()> {
    let desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: false.into(),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: true.into(),
        ScissorEnable: false.into(),
        MultisampleEnable: true.into(),
        AntialiasedLineEnable: false.into(),
    };
    let rasterizer_state = unsafe {
        let mut state = None;
        device.CreateRasterizerState(&desc, Some(&mut state))?;
        state.unwrap()
    };
    unsafe { device_context.RSSetState(&rasterizer_state) };
    Ok(())
}

#[inline]
fn create_opaque_blend_state(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = false.into();
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

// https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ns-d3d11-d3d11_blend_desc
#[inline]
fn create_blend_state(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC_ALPHA;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_blend_state_for_subpixel_rendering(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC1_COLOR;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC1_COLOR;
    // It does not make sense to draw transparent subpixel-rendered text, since it cannot be meaningfully alpha-blended onto anything else.
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].RenderTargetWriteMask =
        D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8 & !D3D11_COLOR_WRITE_ENABLE_ALPHA.0 as u8;

    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_blend_state_for_path_rasterization(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    // If the feature level is set to greater than D3D_FEATURE_LEVEL_9_3, the display
    // device performs the blend in linear space, which is ideal.
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_ONE;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_blend_state_for_path_sprite(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    // If the feature level is set to greater than D3D_FEATURE_LEVEL_9_3, the display
    // device performs the blend in linear space, which is ideal.
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_ONE;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_vertex_shader(device: &ID3D11Device, bytes: &[u8]) -> Result<ID3D11VertexShader> {
    unsafe {
        let mut shader = None;
        device.CreateVertexShader(bytes, None, Some(&mut shader))?;
        Ok(shader.unwrap())
    }
}

#[inline]
fn create_fragment_shader(device: &ID3D11Device, bytes: &[u8]) -> Result<ID3D11PixelShader> {
    unsafe {
        let mut shader = None;
        device.CreatePixelShader(bytes, None, Some(&mut shader))?;
        Ok(shader.unwrap())
    }
}

#[inline]
fn create_constant_buffer<T>(device: &ID3D11Device) -> Result<Option<ID3D11Buffer>> {
    const { assert!(std::mem::size_of::<T>() != 0 && std::mem::size_of::<T>().is_multiple_of(16)) };
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<T>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    Ok(buffer)
}

#[inline]
fn create_buffer(
    device: &ID3D11Device,
    element_size: usize,
    buffer_size: usize,
) -> Result<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: (element_size * buffer_size) as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
        StructureByteStride: element_size as u32,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    Ok(buffer.unwrap())
}

#[inline]
fn create_buffer_view(
    device: &ID3D11Device,
    buffer: &ID3D11Buffer,
) -> Result<Option<ID3D11ShaderResourceView>> {
    let mut view = None;
    unsafe { device.CreateShaderResourceView(buffer, None, Some(&mut view)) }?;
    Ok(view)
}

#[inline]
fn update_buffer<T>(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    data: &[T],
) -> Result<()> {
    unsafe {
        let mut dest = std::mem::zeroed();
        device_context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut dest))?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), dest.pData as _, data.len());
        device_context.Unmap(buffer, 0);
    }
    Ok(())
}

#[inline]
fn update_batch_start(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    first_instance: u32,
) -> Result<()> {
    update_buffer(
        device_context,
        buffer,
        &[BatchParams {
            start_index: first_instance,
            _padding: [0; 3],
        }],
    )
}

#[inline]
fn set_pipeline_state(
    device_context: &ID3D11DeviceContext,
    buffer_view: &[Option<ID3D11ShaderResourceView>],
    topology: D3D_PRIMITIVE_TOPOLOGY,
    vertex_shader: &ID3D11VertexShader,
    fragment_shader: &ID3D11PixelShader,
    blend_state: &ID3D11BlendState,
) {
    unsafe {
        device_context.VSSetShaderResources(1, Some(buffer_view));
        device_context.PSSetShaderResources(1, Some(buffer_view));
        device_context.IASetPrimitiveTopology(topology);
        device_context.VSSetShader(vertex_shader, None);
        device_context.PSSetShader(fragment_shader, None);
        device_context.OMSetBlendState(blend_state, None, 0xFFFFFFFF);
    }
}

#[cfg(debug_assertions)]
fn report_live_objects(device: &ID3D11Device) -> Result<()> {
    let debug_device: ID3D11Debug = device.cast()?;
    unsafe {
        debug_device.ReportLiveDeviceObjects(D3D11_RLDO_DETAIL)?;
    }
    Ok(())
}

const BUFFER_COUNT: usize = 2;

pub(crate) mod shader_resources {
    use anyhow::Result;

    #[cfg(debug_assertions)]
    use windows::{
        Win32::Graphics::Direct3D::{
            Fxc::{D3DCOMPILE_DEBUG, D3DCOMPILE_SKIP_OPTIMIZATION, D3DCompileFromFile},
            ID3DBlob,
        },
        core::{HSTRING, PCSTR},
    };

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub(crate) enum ShaderModule {
        Quad,
        Shadow,
        BackdropBlur,
        Underline,
        PathRasterization,
        PathSprite,
        MonochromeSprite,
        SubpixelSprite,
        PolychromeSprite,
        Nv12Surface,
    }

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub(crate) enum ShaderTarget {
        Vertex,
        Fragment,
    }

    pub(crate) struct RawShaderBytes<'t> {
        inner: &'t [u8],

        #[cfg(debug_assertions)]
        _blob: ID3DBlob,
    }

    impl<'t> RawShaderBytes<'t> {
        pub(crate) fn new(module: ShaderModule, target: ShaderTarget) -> Result<Self> {
            #[cfg(not(debug_assertions))]
            {
                Ok(Self::from_bytes(module, target))
            }
            #[cfg(debug_assertions)]
            {
                let blob = build_shader_blob(module, target)?;
                let inner = unsafe {
                    std::slice::from_raw_parts(
                        blob.GetBufferPointer() as *const u8,
                        blob.GetBufferSize(),
                    )
                };
                Ok(Self { inner, _blob: blob })
            }
        }

        pub(crate) fn as_bytes(&'t self) -> &'t [u8] {
            self.inner
        }

        #[cfg(not(debug_assertions))]
        fn from_bytes(module: ShaderModule, target: ShaderTarget) -> Self {
            let bytes = match module {
                ShaderModule::Quad => match target {
                    ShaderTarget::Vertex => QUAD_VERTEX_BYTES,
                    ShaderTarget::Fragment => QUAD_FRAGMENT_BYTES,
                },
                ShaderModule::Shadow => match target {
                    ShaderTarget::Vertex => SHADOW_VERTEX_BYTES,
                    ShaderTarget::Fragment => SHADOW_FRAGMENT_BYTES,
                },
                ShaderModule::BackdropBlur => match target {
                    ShaderTarget::Vertex => BACKDROP_BLUR_VERTEX_BYTES,
                    ShaderTarget::Fragment => BACKDROP_BLUR_FRAGMENT_BYTES,
                },
                ShaderModule::Underline => match target {
                    ShaderTarget::Vertex => UNDERLINE_VERTEX_BYTES,
                    ShaderTarget::Fragment => UNDERLINE_FRAGMENT_BYTES,
                },
                ShaderModule::PathRasterization => match target {
                    ShaderTarget::Vertex => PATH_RASTERIZATION_VERTEX_BYTES,
                    ShaderTarget::Fragment => PATH_RASTERIZATION_FRAGMENT_BYTES,
                },
                ShaderModule::PathSprite => match target {
                    ShaderTarget::Vertex => PATH_SPRITE_VERTEX_BYTES,
                    ShaderTarget::Fragment => PATH_SPRITE_FRAGMENT_BYTES,
                },
                ShaderModule::MonochromeSprite => match target {
                    ShaderTarget::Vertex => MONOCHROME_SPRITE_VERTEX_BYTES,
                    ShaderTarget::Fragment => MONOCHROME_SPRITE_FRAGMENT_BYTES,
                },
                ShaderModule::SubpixelSprite => match target {
                    ShaderTarget::Vertex => SUBPIXEL_SPRITE_VERTEX_BYTES,
                    ShaderTarget::Fragment => SUBPIXEL_SPRITE_FRAGMENT_BYTES,
                },
                ShaderModule::PolychromeSprite => match target {
                    ShaderTarget::Vertex => POLYCHROME_SPRITE_VERTEX_BYTES,
                    ShaderTarget::Fragment => POLYCHROME_SPRITE_FRAGMENT_BYTES,
                },
                ShaderModule::Nv12Surface => match target {
                    ShaderTarget::Vertex => NV12_SURFACE_VERTEX_BYTES,
                    ShaderTarget::Fragment => NV12_SURFACE_FRAGMENT_BYTES,
                },
            };
            Self { inner: bytes }
        }
    }

    #[cfg(debug_assertions)]
    pub(super) fn build_shader_blob(entry: ShaderModule, target: ShaderTarget) -> Result<ID3DBlob> {
        unsafe {
            use windows::Win32::Graphics::{
                Direct3D::ID3DInclude, Hlsl::D3D_COMPILE_STANDARD_FILE_INCLUDE,
            };

            let entry = format!(
                "{}_{}\0",
                entry.as_str(),
                match target {
                    ShaderTarget::Vertex => "vertex",
                    ShaderTarget::Fragment => "fragment",
                }
            );
            let target = match target {
                ShaderTarget::Vertex => "vs_4_1\0",
                ShaderTarget::Fragment => "ps_4_1\0",
            };

            let mut compile_blob = None;
            let mut error_blob = None;
            let shader_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("src/shaders.hlsl")
                .canonicalize()?;

            let entry_point = PCSTR::from_raw(entry.as_ptr());
            let target_cstr = PCSTR::from_raw(target.as_ptr());

            // really dirty trick because winapi bindings are unhappy otherwise
            let include_handler = &std::mem::transmute::<usize, ID3DInclude>(
                D3D_COMPILE_STANDARD_FILE_INCLUDE as usize,
            );

            let ret = D3DCompileFromFile(
                &HSTRING::from(shader_path.to_str().unwrap()),
                None,
                include_handler,
                entry_point,
                target_cstr,
                D3DCOMPILE_DEBUG | D3DCOMPILE_SKIP_OPTIMIZATION,
                0,
                &mut compile_blob,
                Some(&mut error_blob),
            );
            if ret.is_err() {
                let Some(error_blob) = error_blob else {
                    return Err(anyhow::anyhow!("{ret:?}"));
                };

                let error_string =
                    std::ffi::CStr::from_ptr(error_blob.GetBufferPointer() as *const i8)
                        .to_string_lossy();
                log::error!("Shader compile error: {}", error_string);
                return Err(anyhow::anyhow!("Compile error: {}", error_string));
            }
            Ok(compile_blob.unwrap())
        }
    }

    #[cfg(not(debug_assertions))]
    include!(concat!(env!("OUT_DIR"), "/shaders_bytes.rs"));

    #[cfg(debug_assertions)]
    impl ShaderModule {
        pub fn as_str(self) -> &'static str {
            match self {
                ShaderModule::Quad => "quad",
                ShaderModule::Shadow => "shadow",
                ShaderModule::BackdropBlur => "backdrop_blur",
                ShaderModule::Underline => "underline",
                ShaderModule::PathRasterization => "path_rasterization",
                ShaderModule::PathSprite => "path_sprite",
                ShaderModule::MonochromeSprite => "monochrome_sprite",
                ShaderModule::SubpixelSprite => "subpixel_sprite",
                ShaderModule::PolychromeSprite => "polychrome_sprite",
                ShaderModule::Nv12Surface => "nv12_surface",
            }
        }
    }
}

mod nvidia {
    use std::{
        ffi::CStr,
        os::raw::{c_char, c_int, c_uint},
    };

    use anyhow::Result;
    use windows::{Win32::System::LibraryLoader::GetProcAddress, core::s};

    use crate::with_dll_library;

    // https://github.com/NVIDIA/nvapi/blob/7cb76fce2f52de818b3da497af646af1ec16ce27/nvapi_lite_common.h#L180
    const NVAPI_SHORT_STRING_MAX: usize = 64;

    // https://github.com/NVIDIA/nvapi/blob/7cb76fce2f52de818b3da497af646af1ec16ce27/nvapi_lite_common.h#L235
    #[allow(non_camel_case_types)]
    type NvAPI_ShortString = [c_char; NVAPI_SHORT_STRING_MAX];

    // https://github.com/NVIDIA/nvapi/blob/7cb76fce2f52de818b3da497af646af1ec16ce27/nvapi_lite_common.h#L447
    #[allow(non_camel_case_types)]
    type NvAPI_SYS_GetDriverAndBranchVersion_t = unsafe extern "C" fn(
        driver_version: *mut c_uint,
        build_branch_string: *mut NvAPI_ShortString,
    ) -> c_int;

    pub(super) fn get_driver_version() -> Result<String> {
        #[cfg(target_pointer_width = "64")]
        let nvidia_dll_name = s!("nvapi64.dll");
        #[cfg(target_pointer_width = "32")]
        let nvidia_dll_name = s!("nvapi.dll");

        with_dll_library(nvidia_dll_name, |nvidia_dll| unsafe {
            let nvapi_query_addr = GetProcAddress(nvidia_dll, s!("nvapi_QueryInterface"))
                .ok_or_else(|| anyhow::anyhow!("Failed to get nvapi_QueryInterface address"))?;
            let nvapi_query: extern "C" fn(u32) -> *mut () = std::mem::transmute(nvapi_query_addr);

            // https://github.com/NVIDIA/nvapi/blob/7cb76fce2f52de818b3da497af646af1ec16ce27/nvapi_interface.h#L41
            let nvapi_get_driver_version_ptr = nvapi_query(0x2926aaad);
            if nvapi_get_driver_version_ptr.is_null() {
                anyhow::bail!("Failed to get NVIDIA driver version function pointer");
            }
            let nvapi_get_driver_version: NvAPI_SYS_GetDriverAndBranchVersion_t =
                std::mem::transmute(nvapi_get_driver_version_ptr);

            let mut driver_version: c_uint = 0;
            let mut build_branch_string: NvAPI_ShortString = [0; NVAPI_SHORT_STRING_MAX];
            let result = nvapi_get_driver_version(
                &mut driver_version as *mut c_uint,
                &mut build_branch_string as *mut NvAPI_ShortString,
            );

            if result != 0 {
                anyhow::bail!(
                    "Failed to get NVIDIA driver version, error code: {}",
                    result
                );
            }
            let major = driver_version / 100;
            let minor = driver_version % 100;
            let branch_string = CStr::from_ptr(build_branch_string.as_ptr());
            Ok(format!(
                "{}.{} {}",
                major,
                minor,
                branch_string.to_string_lossy()
            ))
        })
    }
}

mod amd {
    use std::os::raw::{c_char, c_int, c_void};

    use anyhow::Result;
    use windows::{Win32::System::LibraryLoader::GetProcAddress, core::s};

    use crate::with_dll_library;

    // https://github.com/GPUOpen-LibrariesAndSDKs/AGS_SDK/blob/5d8812d703d0335741b6f7ffc37838eeb8b967f7/ags_lib/inc/amd_ags.h#L145
    const AGS_CURRENT_VERSION: i32 = (6 << 22) | (3 << 12);

    // https://github.com/GPUOpen-LibrariesAndSDKs/AGS_SDK/blob/5d8812d703d0335741b6f7ffc37838eeb8b967f7/ags_lib/inc/amd_ags.h#L204
    // This is an opaque type, using struct to represent it properly for FFI
    #[repr(C)]
    struct AGSContext {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct AGSGPUInfo {
        pub driver_version: *const c_char,
        pub radeon_software_version: *const c_char,
        pub num_devices: c_int,
        pub devices: *mut c_void,
    }

    // https://github.com/GPUOpen-LibrariesAndSDKs/AGS_SDK/blob/5d8812d703d0335741b6f7ffc37838eeb8b967f7/ags_lib/inc/amd_ags.h#L429
    #[allow(non_camel_case_types)]
    type agsInitialize_t = unsafe extern "C" fn(
        version: c_int,
        config: *const c_void,
        context: *mut *mut AGSContext,
        gpu_info: *mut AGSGPUInfo,
    ) -> c_int;

    // https://github.com/GPUOpen-LibrariesAndSDKs/AGS_SDK/blob/5d8812d703d0335741b6f7ffc37838eeb8b967f7/ags_lib/inc/amd_ags.h#L436
    #[allow(non_camel_case_types)]
    type agsDeInitialize_t = unsafe extern "C" fn(context: *mut AGSContext) -> c_int;

    pub(super) fn get_driver_version() -> Result<String> {
        #[cfg(target_pointer_width = "64")]
        let amd_dll_name = s!("amd_ags_x64.dll");
        #[cfg(target_pointer_width = "32")]
        let amd_dll_name = s!("amd_ags_x86.dll");

        with_dll_library(amd_dll_name, |amd_dll| unsafe {
            let ags_initialize_addr = GetProcAddress(amd_dll, s!("agsInitialize"))
                .ok_or_else(|| anyhow::anyhow!("Failed to get agsInitialize address"))?;
            let ags_deinitialize_addr = GetProcAddress(amd_dll, s!("agsDeInitialize"))
                .ok_or_else(|| anyhow::anyhow!("Failed to get agsDeInitialize address"))?;

            let ags_initialize: agsInitialize_t = std::mem::transmute(ags_initialize_addr);
            let ags_deinitialize: agsDeInitialize_t = std::mem::transmute(ags_deinitialize_addr);

            let mut context: *mut AGSContext = std::ptr::null_mut();
            let mut gpu_info: AGSGPUInfo = AGSGPUInfo {
                driver_version: std::ptr::null(),
                radeon_software_version: std::ptr::null(),
                num_devices: 0,
                devices: std::ptr::null_mut(),
            };

            let result = ags_initialize(
                AGS_CURRENT_VERSION,
                std::ptr::null(),
                &mut context,
                &mut gpu_info,
            );
            if result != 0 {
                anyhow::bail!("Failed to initialize AMD AGS, error code: {}", result);
            }

            // Vulkan actually returns this as the driver version
            let software_version = if !gpu_info.radeon_software_version.is_null() {
                std::ffi::CStr::from_ptr(gpu_info.radeon_software_version)
                    .to_string_lossy()
                    .into_owned()
            } else {
                "Unknown Radeon Software Version".to_string()
            };

            let driver_version = if !gpu_info.driver_version.is_null() {
                std::ffi::CStr::from_ptr(gpu_info.driver_version)
                    .to_string_lossy()
                    .into_owned()
            } else {
                "Unknown Radeon Driver Version".to_string()
            };

            ags_deinitialize(context);
            Ok(format!("{} ({})", software_version, driver_version))
        })
    }
}

mod dxgi {
    use windows::{
        Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice},
        core::Interface,
    };

    pub(super) fn get_driver_version(adapter: &IDXGIAdapter1) -> anyhow::Result<String> {
        let number = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID as _) }?;
        Ok(format!(
            "{}.{}.{}.{}",
            number >> 48,
            (number >> 32) & 0xFFFF,
            (number >> 16) & 0xFFFF,
            number & 0xFFFF
        ))
    }
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use super::*;
    use windows::{
        Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
        },
        core::w,
    };

    /// Held by a test for as long as the devices it started must stay unfinished.
    static DEVICES_GATE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    /// A window opened while its devices are still being created is there at once, keeps the size it was given
    /// meanwhile, and draws like any other once they are ready, also when the devices are lost before it ever drew.
    #[std::prelude::v1::test]
    fn a_renderer_waits_for_its_devices_only_to_draw() {
        let Ok(devices) = DirectXDevices::new() else {
            return;
        };
        let mut scene = Scene::default();
        scene.insert_primitive(Quad {
            bounds: Bounds {
                origin: point(ScaledPixels(20.0), ScaledPixels(0.0)),
                size: size(ScaledPixels(50.0), ScaledPixels(60.0)),
            },
            content_mask: ContentMask {
                bounds: Bounds {
                    origin: point(ScaledPixels(0.0), ScaledPixels(0.0)),
                    size: size(ScaledPixels(200.0), ScaledPixels(100.0)),
                },
            },
            background: Hsla::from(rgb(0xff0000)).into(),
            ..Default::default()
        });
        scene.finish();

        let gate = DEVICES_GATE.lock();
        let pending = SharedDirectXDevices::start("DirectXDevices", || {
            let _gate = DEVICES_GATE.lock();
            DirectXDevices::new()
        });
        let open = || {
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    w!(""),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    200,
                    100,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
            }
            .expect("HWND_MESSAGE creation should succeed");
            let mut renderer = DirectXRenderer::new(hwnd, &pending, true).unwrap();
            renderer
                .resize(size(DevicePixels(200), DevicePixels(100)))
                .unwrap();
            renderer
        };
        let mut waiting = open();
        let mut lost = open();
        assert!(!pending.is_ready());
        assert!(waiting.devices.is_none() && !waiting.waiting_for_device());

        lost.handle_device_lost(&devices).unwrap();
        assert!(lost.waiting_for_device());
        lost.mark_drawable();
        assert!(!pending.is_ready());

        drop(gate);
        for mut renderer in [waiting, lost] {
            let image = renderer
                .render_to_image(&scene, WindowBackgroundAppearance::Opaque)
                .unwrap();
            assert_eq!(image.dimensions(), (200, 100));
            assert_eq!(image.get_pixel(40, 30).0, [255, 0, 0, 255]);
            assert_eq!(image.get_pixel(150, 80).0, [255, 255, 255, 255]);
            let hwnd = renderer.hwnd;
            drop(renderer);
            unsafe { DestroyWindow(hwnd) }.unwrap();
        }
    }

    #[std::prelude::v1::test]
    fn test_backdrop_blur_gaussian_and_edge_clamping() {
        let Ok(devices) = DirectXDevices::new() else {
            return;
        };
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                200,
                100,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .expect("HWND_MESSAGE creation should succeed");

        let mut renderer = DirectXRenderer::new(hwnd, &devices.into(), true)
            .expect("DirectXRenderer should initialize");
        renderer
            .resize(size(DevicePixels(200), DevicePixels(100)))
            .expect("resize should succeed");

        let full_mask = ContentMask {
            bounds: Bounds {
                origin: point(ScaledPixels(0.0), ScaledPixels(0.0)),
                size: size(ScaledPixels(200.0), ScaledPixels(100.0)),
            },
        };
        let solid_quad = |x: f32, y: f32, w: f32, h: f32, color: Hsla| Quad {
            order: 0,
            border_style: BorderStyle::Solid,
            bounds: Bounds {
                origin: point(ScaledPixels(x), ScaledPixels(y)),
                size: size(ScaledPixels(w), ScaledPixels(h)),
            },
            content_mask: full_mask,
            background: color.into(),
            border_color: transparent_black(),
            corner_radii: Corners::default(),
            border_widths: Edges::default(),
        };

        let mut scene = Scene::default();
        // Left half black, right half white.
        scene.insert_primitive(solid_quad(0.0, 0.0, 100.0, 100.0, rgb(0x000000).into()));
        scene.insert_primitive(solid_quad(100.0, 0.0, 100.0, 100.0, rgb(0xffffff).into()));
        // Bright red stripe on the far right edge to detect any UV wrap-around at x = 0.
        scene.insert_primitive(solid_quad(196.0, 0.0, 4.0, 100.0, rgb(0xff0000).into()));

        // Backdrop blur touching x = 0 and spanning across the x = 100 black/white split.
        scene.insert_primitive(BackdropBlur {
            order: 0,
            blur_radius: ScaledPixels(10.0),
            bounds: Bounds {
                origin: point(ScaledPixels(0.0), ScaledPixels(10.0)),
                size: size(ScaledPixels(150.0), ScaledPixels(80.0)),
            },
            corner_radii: Corners::default(),
            content_mask: full_mask,
            opacity: 1.0,
            fade_top: ScaledPixels(0.0),
        });

        // Crisp 2px blue border painted AFTER the backdrop blur must remain unblurred.
        scene.insert_primitive(solid_quad(0.0, 88.0, 150.0, 2.0, rgb(0x0000ff).into()));
        scene.finish();

        let img = renderer
            .render_to_image(&scene, WindowBackgroundAppearance::Opaque)
            .expect("offscreen render_to_image should succeed");

        unsafe {
            let _ = DestroyWindow(hwnd);
        }

        // 1. Left edge (x = 1, y = 50) must stay black with zero red wrap-around from x = 196..200.
        let left_edge = img.get_pixel(1, 50).0;
        assert_eq!(
            left_edge[0], 0,
            "left edge wrapped red from opposite viewport edge: {left_edge:?}"
        );
        assert_eq!(left_edge[1], 0);
        assert_eq!(left_edge[2], 0);

        // 2. Across the x = 100 black/white boundary (y = 50), intensity must blur smoothly and monotonically.
        let l85 = img.get_pixel(85, 50).0[1];
        let l95 = img.get_pixel(95, 50).0[1];
        let l100 = img.get_pixel(100, 50).0[1];
        let l105 = img.get_pixel(105, 50).0[1];
        let l115 = img.get_pixel(115, 50).0[1];
        assert!(
            l85 > 0 && l85 < 40,
            "expected tail of Gaussian at x=85, got {l85}"
        );
        assert!(
            l85 < l95 && l95 < l100 && l100 < l105 && l105 < l115,
            "expected monotonic Gaussian ramp: {l85}, {l95}, {l100}, {l105}, {l115}"
        );
        assert!(
            (110..=146).contains(&l100),
            "expected ~50% midpoint at x=100, got {l100}"
        );
        assert!(
            l115 > 215 && l115 < 255,
            "expected upper Gaussian shoulder at x=115, got {l115}"
        );

        // 3. Above the blur region (y = 2), the black/white split remains razor-sharp.
        assert_eq!(img.get_pixel(99, 2).0[1], 0);
        assert_eq!(img.get_pixel(100, 2).0[1], 255);

        // 4. Foreground border quad drawn after BackdropBlur remains crisp pure blue.
        let border_px = img.get_pixel(100, 89).0;
        assert_eq!(border_px, [0, 0, 255, 255]);
    }

    #[std::prelude::v1::test]
    fn test_backdrop_blur_mask_clamping_and_top_fade() {
        let Ok(devices) = DirectXDevices::new() else {
            return;
        };
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                200,
                160,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .expect("HWND_MESSAGE creation should succeed");

        let mut renderer = DirectXRenderer::new(hwnd, &devices.into(), true)
            .expect("DirectXRenderer should initialize");
        renderer
            .resize(size(DevicePixels(200), DevicePixels(160)))
            .expect("resize should succeed");

        let full_mask = ContentMask {
            bounds: Bounds {
                origin: point(ScaledPixels(0.0), ScaledPixels(0.0)),
                size: size(ScaledPixels(200.0), ScaledPixels(160.0)),
            },
        };
        let solid_quad = |x: f32, y: f32, w: f32, h: f32, color: Hsla| Quad {
            order: 0,
            border_style: BorderStyle::Solid,
            bounds: Bounds {
                origin: point(ScaledPixels(x), ScaledPixels(y)),
                size: size(ScaledPixels(w), ScaledPixels(h)),
            },
            content_mask: full_mask,
            background: color.into(),
            border_color: transparent_black(),
            corner_radii: Corners::default(),
            border_widths: Edges::default(),
        };

        let mut scene = Scene::default();
        // Poison green sidebar at x = 0..40 and poison red titlebar at y = 0..30.
        scene.insert_primitive(solid_quad(0.0, 0.0, 40.0, 160.0, rgb(0x00ff00).into()));
        scene.insert_primitive(solid_quad(40.0, 0.0, 160.0, 30.0, rgb(0xff0000).into()));
        // Page area [40..200, 30..160]: left half black (40..120), right half white (120..200).
        scene.insert_primitive(solid_quad(40.0, 30.0, 80.0, 130.0, rgb(0x000000).into()));
        scene.insert_primitive(solid_quad(120.0, 30.0, 80.0, 130.0, rgb(0xffffff).into()));

        let page_mask = ContentMask {
            bounds: Bounds {
                origin: point(ScaledPixels(40.0), ScaledPixels(30.0)),
                size: size(ScaledPixels(160.0), ScaledPixels(130.0)),
            },
        };
        // Blur inside page_mask with 60px top fade ramp.
        scene.insert_primitive(BackdropBlur {
            order: 0,
            blur_radius: ScaledPixels(12.0),
            bounds: Bounds {
                origin: point(ScaledPixels(40.0), ScaledPixels(30.0)),
                size: size(ScaledPixels(160.0), ScaledPixels(100.0)),
            },
            corner_radii: Corners::default(),
            content_mask: page_mask,
            opacity: 1.0,
            fade_top: ScaledPixels(60.0),
        });
        scene.finish();

        let img = renderer
            .render_to_image(&scene, WindowBackgroundAppearance::Opaque)
            .expect("offscreen render_to_image should succeed");

        unsafe {
            let _ = DestroyWindow(hwnd);
        }

        // 1. Inside page_mask at (41, 100), neither red titlebar nor green sidebar may bleed in.
        let top_left_page = img.get_pixel(41, 100).0;
        assert_eq!(
            top_left_page[0], 0,
            "red bled across content_mask: {top_left_page:?}"
        );
        assert_eq!(
            top_left_page[1], 0,
            "green bled across content_mask: {top_left_page:?}"
        );

        // 2. Top fade ramp at x = 115 (5px left of black/white split):
        //    near top (y = 31) alpha ~ 0 => nearly black;
        //    mid fade (y = 60) => intermediate gray;
        //    past 60px fade (y = 100) => full Gaussian blur weight.
        let top_val = img.get_pixel(115, 31).0[2];
        let mid_val = img.get_pixel(115, 60).0[2];
        let full_val = img.get_pixel(115, 100).0[2];
        assert!(
            top_val < 15,
            "expected near-zero blur at start of fade_top, got {top_val}"
        );
        assert!(
            top_val < mid_val && mid_val < full_val && full_val > 60,
            "expected smooth vertical fade_top progression: top={top_val}, mid={mid_val}, full={full_val}"
        );
    }
}

#[cfg(test)]
mod shared_nv12_tests {
    use super::*;

    #[std::prelude::v1::test]
    fn shared_nv12_desc_rejects_keyed_mutex_and_invalid_surfaces() {
        let valid = D3D11_TEXTURE2D_DESC {
            Width: 128,
            Height: 96,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                as u32,
        };
        assert!(validate_shared_nv12_desc(&valid, 128, 96).is_ok());

        let mut keyed = valid;
        keyed.MiscFlags |= D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32;
        assert!(validate_shared_nv12_desc(&keyed, 128, 96).is_err());

        let mut wrong_fmt = valid;
        wrong_fmt.Format = DXGI_FORMAT_R8_UNORM;
        assert!(validate_shared_nv12_desc(&wrong_fmt, 128, 96).is_err());

        let mut array = valid;
        array.ArraySize = 2;
        assert!(validate_shared_nv12_desc(&array, 128, 96).is_err());

        let mut no_srv = valid;
        no_srv.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
        assert!(validate_shared_nv12_desc(&no_srv, 128, 96).is_err());

        assert!(validate_shared_nv12_desc(&valid, 64, 96).is_err());
    }
}
