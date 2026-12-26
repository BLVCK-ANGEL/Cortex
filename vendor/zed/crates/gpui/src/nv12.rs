use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// What the samples of an [`Nv12Frame`] mean: the matrix and the range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Nv12Colour {
    /// BT.709 coefficients; BT.601 otherwise.
    pub bt709: bool,
    /// Luma and chroma use 0 to 255 instead of 16 to 235 and 16 to 240.
    pub full_range: bool,
    /// The chroma samples sit horizontally half way between two luma columns (H.264 `chroma_sample_loc_type` 1, 3
    /// or 5) rather than on the even ones (0, 2 or 4; 0 is the default when a stream says nothing). Vertically they
    /// are taken as half way between two luma rows either way.
    pub chroma_centred: bool,
}

impl Nv12Colour {
    /// Black level (0..1), luma scale, then Cr into red, Cb into blue, Cb and Cr out of green, all on samples in 0..1
    /// with chroma centred on 0.
    pub fn coefficients(self) -> [f32; 6] {
        let (kr, kb) = if self.bt709 {
            (0.2126f64, 0.0722f64)
        } else {
            (0.299, 0.114)
        };
        let kg = 1.0 - kr - kb;
        let (luma_scale, chroma_scale) = if self.full_range {
            (1.0, 1.0)
        } else {
            (255.0 / 219.0, 255.0 / 224.0)
        };
        [
            if self.full_range { 0.0 } else { 16.0 / 255.0 },
            luma_scale as f32,
            (2.0 * (1.0 - kr) * chroma_scale) as f32,
            (2.0 * (1.0 - kb) * chroma_scale) as f32,
            (2.0 * kb * (1.0 - kb) / kg * chroma_scale) as f32,
            (2.0 * kr * (1.0 - kr) / kg * chroma_scale) as f32,
        ]
    }
}

/// Safe descriptor for a shared Windows D3D11 `DXGI_FORMAT_NV12` texture synchronized by shared `ID3D11Fence`s.
///
/// The trait object keeps the producer's slot lease and exported NT kernel handles alive for at least as long as the
/// frame is held by a scene or being drawn.
#[cfg(target_os = "windows")]
pub trait SharedD3d11Nv12: Send + Sync {
    /// Strictly monotonic identifier of the producer D3D11 device (cache key for opened shared fences).
    fn device_id(&self) -> u64;
    /// Packed DXGI adapter LUID `((high as u32 as u64) << 32) | (low as u64)`.
    fn adapter_luid(&self) -> u64;
    /// Strictly monotonic identifier of the producer's shared NV12 slot pool.
    fn pool_id(&self) -> u64;
    /// Zero-based slot index within the pool (cache key `(pool_id, slot_index)`).
    fn slot_index(&self) -> u32;
    /// Raw Win32 NT `HANDLE` exported via `IDXGIResource1::CreateSharedHandle` for this slot's NV12 texture.
    fn texture_nt_handle(&self) -> usize;
    /// Raw Win32 NT `HANDLE` exported via `ID3D11Fence::CreateSharedHandle` for the producer-ready fence.
    fn ready_fence_nt_handle(&self) -> usize;
    /// Raw Win32 NT `HANDLE` exported via `ID3D11Fence::CreateSharedHandle` for the consumer-release fence.
    fn release_fence_nt_handle(&self) -> usize;
    /// Fence value on `ready_fence` that the consumer must wait on before sampling the slot.
    fn ready_value(&self) -> u64;
    /// Allocates the next strictly monotonic fence value for `release_fence`.
    fn next_release_value(&self) -> u64;
    /// Records that the consumer successfully queued `Signal(release_fence, release_value)`.
    fn mark_released(&self, release_value: u64);
    /// Notifies the producer when opening or synchronizing the shared resource fails while the consumer GPU device
    /// is still healthy, so the producer can inspect and evict a removed video device.
    fn report_device_error(&self);
    /// Optional lazy readback of tightly packed CPU NV12 bytes (`width * height * 3 / 2`) for fallback on adapter
    /// mismatch, systems without shared `ID3D11Fence` support, or unopenable shared resources.
    fn to_cpu_nv12(&self) -> Option<Arc<[u8]>>;
}

/// Pixel source backing an [`Nv12Frame`].
#[derive(Clone)]
pub enum Nv12Source {
    /// `width * height` luma bytes, then `width * height / 2` interleaved chroma bytes, tightly packed.
    Cpu(Arc<dyn AsRef<[u8]> + Send + Sync>),
    /// Zero-copy shared D3D11 `DXGI_FORMAT_NV12` texture with shared `ID3D11Fence` synchronization.
    #[cfg(target_os = "windows")]
    SharedD3d11(Arc<dyn SharedD3d11Nv12>),
}

/// A decoded video picture in NV12 (full-size luma, then half-size interleaved Cb/Cr) that the GPU converts and
/// scales as it draws it, with no CPU colour conversion. CPU-backed frames reuse one pair of textures per `surface`
/// and upload only when `generation` changes; Windows shared D3D11 frames bind the producer's `DXGI_FORMAT_NV12`
/// texture directly via `R8_UNORM` and `R8G8_UNORM` shader-resource views synchronized by shared fences.
#[derive(Clone)]
pub struct Nv12Frame {
    /// The source the pictures belong to ([`Nv12Frame::new_surface`]): its textures are reused from picture to
    /// picture.
    pub surface: u64,
    /// Changes with every new picture of the surface.
    pub generation: u64,
    /// The width in pixels, even.
    pub width: u32,
    /// The height in pixels, even.
    pub height: u32,
    /// CPU NV12 bytes or a zero-copy shared D3D11 NV12 texture descriptor.
    pub source: Nv12Source,
    /// What the samples mean.
    pub colour: Nv12Colour,
}

impl Nv12Frame {
    /// A surface id no other source has.
    pub fn new_surface() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    /// The exact byte length of a `width` x `height` NV12 picture.
    pub fn len(width: u32, height: u32) -> usize {
        let (width, height) = (width as usize, height as usize);
        width * height + width.div_ceil(2) * height.div_ceil(2) * 2
    }

    /// Whether the sizes are even and the backing source is structurally valid (never triggers GPU readback).
    pub fn is_valid(&self) -> bool {
        if self.width == 0
            || self.height == 0
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
        {
            return false;
        }
        match &self.source {
            Nv12Source::Cpu(data) => (**data).as_ref().len() == Self::len(self.width, self.height),
            #[cfg(target_os = "windows")]
            Nv12Source::SharedD3d11(shared) => {
                shared.texture_nt_handle() != 0
                    && shared.ready_fence_nt_handle() != 0
                    && shared.release_fence_nt_handle() != 0
            }
        }
    }
}

impl std::fmt::Debug for Nv12Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match &self.source {
            Nv12Source::Cpu(_) => "cpu",
            #[cfg(target_os = "windows")]
            Nv12Source::SharedD3d11(_) => "shared_d3d11",
        };
        f.debug_struct("Nv12Frame")
            .field("surface", &self.surface)
            .field("generation", &self.generation)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("source", &kind)
            .field("colour", &self.colour)
            .finish()
    }
}
