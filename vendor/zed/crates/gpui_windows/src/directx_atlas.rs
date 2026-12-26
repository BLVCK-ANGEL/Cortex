use etagere::BucketedAtlasAllocator;
use parking_lot::Mutex;
use windows::Win32::Graphics::{
    Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        ID3D11DeviceContext, ID3D11ShaderResourceView, ID3D11Texture2D,
    },
    Dxgi::Common::*,
};

use crate::SharedDirectXDevices;
use gpui::{
    AtlasBackend, AtlasKey, AtlasState, AtlasTextureId, AtlasTextureKind, AtlasTextureList,
    AtlasTile, Bounds, DevicePixels, PlatformAtlas, Point, Size, TileId,
};

/// Minimum tile width or height (in device pixels) at which polychrome `AtlasKey::Image` tiles are
/// routed into dedicated atlas sheets so tiny persistent avatars and emoji glyphs cannot pin large
/// transient media textures once those images are evicted.
const LARGE_IMAGE_MIN_DIM: i32 = 256;

/// Minimum tile width or height (in device pixels) at which polychrome `AtlasKey::Image` tiles get
/// their own exact-size atlas texture so oversized banners neither over-allocate to `>= 1024 px`
/// on the short axis nor share a sheet with unrelated large images.
const DEDICATED_IMAGE_MIN_DIM: i32 = 1025;

/// Minimum entry count in `DirectXAtlas` before `evict_unused_glyphs_and_svgs` scans the table.
const GLYPH_EVICT_MIN_ENTRIES: usize = 256;

const DEFAULT_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(1024),
    height: DevicePixels(1024),
};

// Max texture size for DirectX. See:
// https://learn.microsoft.com/en-us/windows/win32/direct3d11/overviews-direct3d-11-resources-limits
const MAX_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(16384),
    height: DevicePixels(16384),
};

fn is_large_image_tile(is_image: bool, kind: AtlasTextureKind, size: Size<DevicePixels>) -> bool {
    is_image
        && kind == AtlasTextureKind::Polychrome
        && (size.width.0 >= LARGE_IMAGE_MIN_DIM || size.height.0 >= LARGE_IMAGE_MIN_DIM)
}

fn is_dedicated_image_tile(
    is_image: bool,
    kind: AtlasTextureKind,
    size: Size<DevicePixels>,
) -> bool {
    is_image
        && kind == AtlasTextureKind::Polychrome
        && (size.width.0 >= DEDICATED_IMAGE_MIN_DIM || size.height.0 >= DEDICATED_IMAGE_MIN_DIM)
}

fn atlas_texture_size(min_size: Size<DevicePixels>, dedicated: bool) -> Option<Size<DevicePixels>> {
    if dedicated {
        if min_size.width.0 <= 0
            || min_size.height.0 <= 0
            || min_size.width.0 > MAX_ATLAS_SIZE.width.0
            || min_size.height.0 > MAX_ATLAS_SIZE.height.0
        {
            return None;
        }
        Some(min_size)
    } else {
        Some(min_size.min(&MAX_ATLAS_SIZE).max(&DEFAULT_ATLAS_SIZE))
    }
}

pub(crate) struct DirectXAtlas(Mutex<AtlasState<DirectXAtlasTextures>>);

struct DirectXAtlasTextures {
    devices: SharedDirectXDevices,
    monochrome_textures: AtlasTextureList<DirectXAtlasTexture>,
    polychrome_textures: AtlasTextureList<DirectXAtlasTexture>,
    subpixel_textures: AtlasTextureList<DirectXAtlasTexture>,
    /// Set by `DirectXAtlas::get_or_insert_with` while holding the mutex so `allocate` knows
    /// whether the incoming polychrome tile belongs to `AtlasKey::Image`.
    inserting_image: bool,
}

struct DirectXAtlasTexture {
    id: AtlasTextureId,
    bytes_per_pixel: u32,
    large_image: bool,
    dedicated: bool,
    allocator: Option<BucketedAtlasAllocator>,
    texture: ID3D11Texture2D,
    view: [Option<ID3D11ShaderResourceView>; 1],
    live_atlas_keys: u32,
}

impl DirectXAtlas {
    pub(crate) fn new(devices: SharedDirectXDevices) -> Self {
        DirectXAtlas(Mutex::new(AtlasState::new(DirectXAtlasTextures {
            devices,
            monochrome_textures: Default::default(),
            polychrome_textures: Default::default(),
            subpixel_textures: Default::default(),
            inserting_image: false,
        })))
    }

    /// Returns the view backing `id`, or `None` once every tile in it has been
    /// removed. A scene can still reference such a texture when a cached view
    /// replays a paint from before the image was dropped, so callers must skip
    /// those sprites rather than assume the texture exists.
    pub(crate) fn get_texture_view(
        &self,
        id: AtlasTextureId,
    ) -> Option<[Option<ID3D11ShaderResourceView>; 1]> {
        let lock = self.0.lock();
        let texture = lock.backend.texture(id)?;
        Some(texture.view.clone())
    }

    pub(crate) fn handle_device_lost(&self, devices: SharedDirectXDevices) {
        let mut lock = self.0.lock();
        lock.clear(|textures| {
            textures.devices = devices;
            textures.monochrome_textures = AtlasTextureList::default();
            textures.polychrome_textures = AtlasTextureList::default();
            textures.subpixel_textures = AtlasTextureList::default();
            textures.inserting_image = false;
        });
    }
}

impl PlatformAtlas for DirectXAtlas {
    fn get_or_insert_with<'a>(
        &self,
        key: AtlasKey,
        build: &mut dyn FnMut() -> anyhow::Result<
            Option<(Size<DevicePixels>, std::borrow::Cow<'a, [u8]>)>,
        >,
    ) -> anyhow::Result<Option<AtlasTile>> {
        let mut lock = self.0.lock();
        lock.backend.inserting_image = matches!(key, AtlasKey::Image(_));
        let result = lock.get_or_insert_with(key, build);
        lock.backend.inserting_image = false;
        result
    }

    fn remove(&self, key: &AtlasKey) {
        self.0.lock().remove(key);
    }

    fn replace(&self, key: &AtlasKey, size: Size<DevicePixels>, bytes: &[u8]) -> bool {
        self.0.lock().replace(key, size, bytes)
    }

    fn evict_unused_glyphs_and_svgs(&self, keep: &dyn Fn(AtlasTextureId, TileId) -> bool) -> usize {
        let mut lock = self.0.lock();
        if lock.len() <= GLYPH_EVICT_MIN_ENTRIES {
            return 0;
        }
        lock.evict_unused_glyphs_and_svgs(keep)
    }
}

impl AtlasBackend for DirectXAtlasTextures {
    fn insert(
        &mut self,
        kind: AtlasTextureKind,
        size: Size<DevicePixels>,
        bytes: &[u8],
    ) -> anyhow::Result<AtlasTile> {
        let tile = self
            .allocate(size, kind)
            .ok_or_else(|| anyhow::anyhow!("failed to allocate"))?;
        let texture = self
            .texture(tile.texture_id)
            .ok_or_else(|| anyhow::anyhow!("allocated tile refers to a missing texture"))?;
        texture.upload(&self.devices.wait().device_context, tile.bounds, bytes);
        Ok(tile)
    }

    fn upload(&mut self, tile: AtlasTile, bytes: &[u8]) -> bool {
        let Some(texture) = self.texture(tile.texture_id) else {
            return false;
        };
        texture.upload(&self.devices.wait().device_context, tile.bounds, bytes)
    }

    fn remove(&mut self, tile: AtlasTile) {
        let id = tile.texture_id;

        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
        };

        let Some(texture_slot) = textures.textures.get_mut(id.index as usize) else {
            return;
        };

        if let Some(mut texture) = texture_slot.take() {
            if let Some(allocator) = texture.allocator.as_mut() {
                allocator.deallocate(tile.tile_id.into());
            }
            texture.decrement_ref_count();
            if texture.is_unreferenced() {
                textures.free_list.push(texture.id.index as usize);
            } else {
                *texture_slot = Some(texture);
            }
        }
    }
}

impl DirectXAtlasTextures {
    fn allocate(
        &mut self,
        size: Size<DevicePixels>,
        texture_kind: AtlasTextureKind,
    ) -> Option<AtlasTile> {
        let dedicated = is_dedicated_image_tile(self.inserting_image, texture_kind, size);
        let large_image = is_large_image_tile(self.inserting_image, texture_kind, size);
        if !dedicated {
            let textures = match texture_kind {
                AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
                AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
                AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
            };

            if let Some(tile) = textures
                .iter_mut()
                .rev()
                .filter(|texture| !texture.dedicated && texture.large_image == large_image)
                .find_map(|texture| texture.allocate(size))
            {
                return Some(tile);
            }
        }

        let texture = self.push_texture(size, texture_kind, large_image, dedicated)?;
        texture.allocate(size)
    }

    fn push_texture(
        &mut self,
        min_size: Size<DevicePixels>,
        kind: AtlasTextureKind,
        large_image: bool,
        dedicated: bool,
    ) -> Option<&mut DirectXAtlasTexture> {
        let size = atlas_texture_size(min_size, dedicated)?;
        let pixel_format;
        let bind_flag;
        let bytes_per_pixel;
        match kind {
            AtlasTextureKind::Monochrome => {
                pixel_format = DXGI_FORMAT_R8_UNORM;
                bind_flag = D3D11_BIND_SHADER_RESOURCE;
                bytes_per_pixel = 1;
            }
            AtlasTextureKind::Polychrome => {
                pixel_format = DXGI_FORMAT_B8G8R8A8_UNORM;
                bind_flag = D3D11_BIND_SHADER_RESOURCE;
                bytes_per_pixel = 4;
            }
            AtlasTextureKind::Subpixel => {
                pixel_format = DXGI_FORMAT_R8G8B8A8_UNORM;
                bind_flag = D3D11_BIND_SHADER_RESOURCE;
                bytes_per_pixel = 4;
            }
        }
        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: size.width.0 as u32,
            Height: size.height.0 as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: pixel_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind_flag.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe {
            // This only returns None if the device is lost, which we will recreate later.
            // So it's ok to return None here.
            self.devices
                .wait()
                .device
                .CreateTexture2D(&texture_desc, None, Some(&mut texture))
                .ok()?;
        }
        let texture = texture.unwrap();

        let texture_list = match kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
        };
        let index = texture_list.free_list.pop();
        let view = unsafe {
            let mut view = None;
            self.devices
                .wait()
                .device
                .CreateShaderResourceView(&texture, None, Some(&mut view))
                .ok()?;
            [view]
        };
        let atlas_texture = DirectXAtlasTexture {
            id: AtlasTextureId {
                index: index.unwrap_or(texture_list.textures.len()) as u32,
                kind,
            },
            bytes_per_pixel,
            large_image,
            dedicated,
            allocator: (!dedicated)
                .then(|| etagere::BucketedAtlasAllocator::new(device_size_to_etagere(size))),
            texture,
            view,
            live_atlas_keys: 0,
        };
        if let Some(ix) = index {
            texture_list.textures[ix] = Some(atlas_texture);
            texture_list.textures.get_mut(ix).unwrap().as_mut()
        } else {
            texture_list.textures.push(Some(atlas_texture));
            texture_list.textures.last_mut().unwrap().as_mut()
        }
    }

    fn texture(&self, id: AtlasTextureId) -> Option<&DirectXAtlasTexture> {
        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &self.monochrome_textures,
            AtlasTextureKind::Polychrome => &self.polychrome_textures,
            AtlasTextureKind::Subpixel => &self.subpixel_textures,
        };
        textures.textures.get(id.index as usize)?.as_ref()
    }
}

impl DirectXAtlasTexture {
    fn allocate(&mut self, size: Size<DevicePixels>) -> Option<AtlasTile> {
        if self.dedicated {
            if self.live_atlas_keys > 0 {
                return None;
            }
            self.live_atlas_keys = 1;
            return Some(AtlasTile {
                texture_id: self.id,
                tile_id: TileId(0),
                bounds: Bounds {
                    origin: Point::default(),
                    size,
                },
                padding: 0,
            });
        }
        let allocation = self
            .allocator
            .as_mut()?
            .allocate(device_size_to_etagere(size))?;
        let tile = AtlasTile {
            texture_id: self.id,
            tile_id: allocation.id.into(),
            bounds: Bounds {
                origin: etagere_point_to_device(allocation.rectangle.min),
                size,
            },
            padding: 0,
        };
        self.live_atlas_keys += 1;
        Some(tile)
    }

    fn upload(
        &self,
        device_context: &ID3D11DeviceContext,
        bounds: Bounds<DevicePixels>,
        bytes: &[u8],
    ) -> bool {
        // `UpdateSubresource` reads `row_pitch * height` bytes from `bytes` based on the
        // `D3D11_BOX` below. If the caller hands us a slice shorter than that, the driver would
        // over-read past the end of the source buffer (potentially by multiple megabytes), so bail
        // out instead. This is a first-insert path rather than a per-frame one, so the check is
        // effectively free.
        let row_bytes = bounds.size.width.to_bytes(self.bytes_per_pixel as u8) as usize;
        let expected = row_bytes * bounds.size.height.0.max(0) as usize;
        if bytes.len() < expected {
            log::error!(
                "DirectXAtlasTexture::upload: source slice is {} bytes but the {}x{} region \
                 requires {} bytes; skipping upload to avoid a driver over-read",
                bytes.len(),
                bounds.size.width.0,
                bounds.size.height.0,
                expected,
            );
            return false;
        }
        unsafe {
            device_context.UpdateSubresource(
                &self.texture,
                0,
                Some(&D3D11_BOX {
                    left: bounds.left().0 as u32,
                    top: bounds.top().0 as u32,
                    front: 0,
                    right: bounds.right().0 as u32,
                    bottom: bounds.bottom().0 as u32,
                    back: 1,
                }),
                bytes.as_ptr() as _,
                bounds.size.width.to_bytes(self.bytes_per_pixel as u8),
                0,
            );
        }
        true
    }

    fn decrement_ref_count(&mut self) {
        self.live_atlas_keys -= 1;
    }

    fn is_unreferenced(&mut self) -> bool {
        self.live_atlas_keys == 0
    }
}

fn device_size_to_etagere(size: Size<DevicePixels>) -> etagere::Size {
    etagere::Size::new(size.width.into(), size.height.into())
}

fn etagere_point_to_device(value: etagere::Point) -> Point<DevicePixels> {
    Point {
        x: DevicePixels::from(value.x),
        y: DevicePixels::from(value.y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DirectXDevices;
    use gpui::{ImageId, RenderImageParams};
    use std::borrow::Cow;
    use windows::Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_WARP,
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
                ID3D11Device, ID3D11DeviceContext,
            },
            Dxgi::{IDXGIAdapter1, IDXGIDevice},
        },
    };
    use windows::core::Interface;

    fn create_atlas() -> Option<DirectXAtlas> {
        let mut device: Option<ID3D11Device> = None;
        let mut device_context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut device_context),
            )
        }
        .ok()?;
        let device = device?;
        let adapter: IDXGIAdapter1 =
            unsafe { device.cast::<IDXGIDevice>().ok()?.GetAdapter().ok()? }
                .cast()
                .ok()?;
        let devices = DirectXDevices {
            dxgi_factory: unsafe { adapter.GetParent().ok()? },
            adapter,
            device,
            device_context: device_context?,
        };
        Some(DirectXAtlas::new(devices.into()))
    }

    fn make_image_key(image_id: usize) -> AtlasKey {
        AtlasKey::Image(RenderImageParams {
            image_id: ImageId(image_id),
            frame_index: 0,
            fit: None,
        })
    }

    fn insert_tile(atlas: &DirectXAtlas, key: AtlasKey, size: Size<DevicePixels>) -> AtlasTile {
        atlas
            .get_or_insert_with(key, &mut || {
                let byte_count = (size.width.0 as usize) * (size.height.0 as usize) * 4;
                Ok(Some((size, Cow::Owned(vec![0u8; byte_count]))))
            })
            .expect("allocation should succeed")
            .expect("callback returns Some")
    }

    fn make_emoji_key(glyph_id: u32) -> AtlasKey {
        AtlasKey::Glyph(gpui::RenderGlyphParams {
            font_id: gpui::FontId(0),
            glyph_id: gpui::GlyphId(glyph_id),
            font_size: gpui::px(24.0),
            subpixel_variant: Point::default(),
            scale_factor: 1.0,
            is_emoji: true,
            subpixel_rendering: false,
            dilation: 0,
        })
    }

    #[test]
    fn test_is_large_image_tile_bucketing() {
        let sz = |w, h| Size {
            width: DevicePixels(w),
            height: DevicePixels(h),
        };
        assert!(!is_large_image_tile(
            true,
            AtlasTextureKind::Polychrome,
            sz(255, 255)
        ));
        assert!(is_large_image_tile(
            true,
            AtlasTextureKind::Polychrome,
            sz(256, 32)
        ));
        assert!(is_large_image_tile(
            true,
            AtlasTextureKind::Polychrome,
            sz(32, 256)
        ));
        assert!(!is_large_image_tile(
            false,
            AtlasTextureKind::Polychrome,
            sz(512, 512)
        ));
        assert!(!is_large_image_tile(
            true,
            AtlasTextureKind::Monochrome,
            sz(512, 512)
        ));
    }

    #[test]
    fn test_remove_deallocates_tile_space_for_reuse() {
        let Some(atlas) = create_atlas() else {
            return;
        };

        let keeper = Size {
            width: DevicePixels(256),
            height: DevicePixels(256),
        };
        let big = Size {
            width: DevicePixels(700),
            height: DevicePixels(700),
        };

        let keeper_key = make_image_key(1);
        let big_key_a = make_image_key(2);
        let big_key_b = make_image_key(3);

        let keeper_tile = insert_tile(&atlas, keeper_key, keeper);
        let tile_a = insert_tile(&atlas, big_key_a.clone(), big);
        assert_eq!(keeper_tile.texture_id, tile_a.texture_id);

        atlas.remove(&big_key_a);

        let tile_b = insert_tile(&atlas, big_key_b, big);
        assert_eq!(tile_b.texture_id, keeper_tile.texture_id);
    }

    #[test]
    fn test_large_image_tiles_isolated_from_small_and_dropped_when_empty() {
        let Some(atlas) = create_atlas() else {
            return;
        };

        let avatar_size = Size {
            width: DevicePixels(32),
            height: DevicePixels(32),
        };
        let banner_size = Size {
            width: DevicePixels(512),
            height: DevicePixels(512),
        };
        let wide_size = Size {
            width: DevicePixels(256),
            height: DevicePixels(64),
        };

        let avatar_key = make_image_key(10);
        let emoji_key = make_emoji_key(11);
        let big_a_key = make_image_key(12);
        let big_b_key = make_image_key(13);

        let avatar_tile = insert_tile(&atlas, avatar_key, avatar_size);
        let emoji_tile = insert_tile(&atlas, emoji_key, avatar_size);
        assert_eq!(avatar_tile.texture_id, emoji_tile.texture_id);

        let big_a_tile = insert_tile(&atlas, big_a_key.clone(), banner_size);
        let big_b_tile = insert_tile(&atlas, big_b_key.clone(), wide_size);
        assert_ne!(big_a_tile.texture_id, avatar_tile.texture_id);
        assert_eq!(big_a_tile.texture_id, big_b_tile.texture_id);

        // Removing one large tile keeps the large sheet alive while `big_b` remains.
        atlas.remove(&big_a_key);
        assert!(atlas.get_texture_view(big_a_tile.texture_id).is_some());

        // Removing the last large tile drops the large sheet completely even though tiny
        // avatar and emoji tiles remain live in their own sheet.
        atlas.remove(&big_b_key);
        assert!(atlas.get_texture_view(big_a_tile.texture_id).is_none());
        assert!(atlas.get_texture_view(avatar_tile.texture_id).is_some());

        // A new large image cleanly reuses the freed slot index.
        let big_c_tile = insert_tile(&atlas, make_image_key(14), banner_size);
        assert_eq!(big_c_tile.texture_id, big_a_tile.texture_id);
        assert!(atlas.get_texture_view(big_c_tile.texture_id).is_some());

        // A new small image still lands on the small sheet, never the large sheet.
        let small_tile = insert_tile(&atlas, make_image_key(15), avatar_size);
        assert_eq!(small_tile.texture_id, avatar_tile.texture_id);
    }

    fn make_mono_glyph_key(glyph_id: u32) -> AtlasKey {
        AtlasKey::Glyph(gpui::RenderGlyphParams {
            font_id: gpui::FontId(0),
            glyph_id: gpui::GlyphId(glyph_id),
            font_size: gpui::px(24.0),
            subpixel_variant: Point::default(),
            scale_factor: 1.0,
            is_emoji: false,
            subpixel_rendering: false,
            dilation: 0,
        })
    }

    fn make_svg_key(path: &'static str) -> AtlasKey {
        AtlasKey::Svg(gpui::RenderSvgParams {
            path: path.into(),
            size: Size {
                width: DevicePixels(32),
                height: DevicePixels(32),
            },
        })
    }

    #[test]
    fn test_is_dedicated_image_tile_and_exact_sizing() {
        let sz = |w, h| Size {
            width: DevicePixels(w),
            height: DevicePixels(h),
        };
        assert!(!is_dedicated_image_tile(
            true,
            AtlasTextureKind::Polychrome,
            sz(1024, 1024)
        ));
        assert!(is_dedicated_image_tile(
            true,
            AtlasTextureKind::Polychrome,
            sz(1025, 240)
        ));
        assert!(is_dedicated_image_tile(
            true,
            AtlasTextureKind::Polychrome,
            sz(240, 1025)
        ));
        assert!(!is_dedicated_image_tile(
            false,
            AtlasTextureKind::Polychrome,
            sz(1280, 720)
        ));
        assert!(!is_dedicated_image_tile(
            true,
            AtlasTextureKind::Monochrome,
            sz(1280, 720)
        ));

        assert_eq!(atlas_texture_size(sz(1025, 241), true), Some(sz(1025, 241)));
        assert_eq!(
            atlas_texture_size(sz(16384, 16384), true),
            Some(sz(16384, 16384))
        );
        assert_eq!(atlas_texture_size(sz(16385, 240), true), None);
        assert_eq!(atlas_texture_size(sz(1025, 0), true), None);
        assert_eq!(
            atlas_texture_size(sz(1280, 240), false),
            Some(sz(1280, 1024))
        );
    }

    #[test]
    fn test_dedicated_oversized_image_exact_size_isolated_and_dropped() {
        let Some(atlas) = create_atlas() else {
            return;
        };

        let banner_size = Size {
            width: DevicePixels(1025),
            height: DevicePixels(241),
        };
        let other_large_size = Size {
            width: DevicePixels(256),
            height: DevicePixels(256),
        };

        let banner_key = make_image_key(100);
        let other_key = make_image_key(101);
        let banner_tile = insert_tile(&atlas, banner_key.clone(), banner_size);
        assert_eq!(banner_tile.bounds.origin, Point::default());
        assert_eq!(banner_tile.bounds.size, banner_size);

        {
            let lock = atlas.0.lock();
            let tex = lock
                .backend
                .texture(banner_tile.texture_id)
                .expect("dedicated texture should exist");
            assert!(tex.dedicated);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe {
                tex.texture.GetDesc(&mut desc);
            }
            assert_eq!((desc.Width, desc.Height), (1025, 241));
        }

        // Unrelated large image tiles must never share a dedicated oversized banner texture.
        let other_tile = insert_tile(&atlas, other_key, other_large_size);
        assert_ne!(other_tile.texture_id, banner_tile.texture_id);

        // In-place replacement works for the exact same size on the dedicated texture.
        let replacement = vec![0x7Fu8; (1025 * 241 * 4) as usize];
        assert!(atlas.replace(&banner_key, banner_size, &replacement));

        // Removing the single oversized image drops its dedicated texture immediately while
        // keeping the regular large-image sheet alive.
        atlas.remove(&banner_key);
        assert!(atlas.get_texture_view(banner_tile.texture_id).is_none());
        assert!(atlas.get_texture_view(other_tile.texture_id).is_some());
    }

    #[test]
    fn test_evict_unused_glyphs_and_svgs_threshold_and_page_drop() {
        let Some(atlas) = create_atlas() else {
            return;
        };

        let glyph_size = Size {
            width: DevicePixels(64),
            height: DevicePixels(64),
        };
        let svg_size = Size {
            width: DevicePixels(32),
            height: DevicePixels(32),
        };

        let img_key = make_image_key(200);
        let img_tile = insert_tile(&atlas, img_key.clone(), svg_size);
        let kept_glyph_key = make_mono_glyph_key(0);
        let kept_glyph_tile = insert_tile(&atlas, kept_glyph_key.clone(), glyph_size);
        let kept_svg_key = make_svg_key("icons/keep.svg");
        let kept_svg_tile = insert_tile(&atlas, kept_svg_key.clone(), svg_size);
        let drop_svg_key = make_svg_key("icons/drop.svg");
        let _drop_svg_tile = insert_tile(&atlas, drop_svg_key.clone(), svg_size);

        // At or below 256 total entries, eviction skips scanning and returns 0.
        assert_eq!(atlas.evict_unused_glyphs_and_svgs(&|_, _| false), 0);

        let mut second_page_id = None;
        for glyph_id in 1..=300u32 {
            let tile = insert_tile(&atlas, make_mono_glyph_key(glyph_id), glyph_size);
            if tile.texture_id != kept_glyph_tile.texture_id {
                second_page_id = Some(tile.texture_id);
            }
        }
        let second_page_id =
            second_page_id.expect("300 64x64 glyphs must spill onto a second 1024x1024 sheet");
        assert!(atlas.get_texture_view(second_page_id).is_some());

        let evicted = atlas.evict_unused_glyphs_and_svgs(&|tex, tile_id| {
            (tex, tile_id) == (kept_glyph_tile.texture_id, kept_glyph_tile.tile_id)
                || (tex, tile_id) == (kept_svg_tile.texture_id, kept_svg_tile.tile_id)
        });
        assert_eq!(evicted, 301);

        // Emptied second monochrome glyph page is dropped immediately, while page 0 and the
        // unkept polychrome image sheet remain alive.
        assert!(atlas.get_texture_view(second_page_id).is_none());
        assert!(atlas.get_texture_view(kept_glyph_tile.texture_id).is_some());
        assert!(atlas.get_texture_view(img_tile.texture_id).is_some());
        let lock = atlas.0.lock();
        assert!(lock.contains(&img_key));
        assert!(lock.contains(&kept_glyph_key));
        assert!(lock.contains(&kept_svg_key));
        assert!(!lock.contains(&drop_svg_key));
        assert_eq!(lock.len(), 3);
    }
}
