use crate::{DevicePixels, Pixels, Result, SharedString, Size, size};
use smallvec::SmallVec;

use image::{Delay, Frame};
use std::{
    borrow::Cow,
    fmt,
    hash::Hash,
    sync::atomic::{AtomicUsize, Ordering::SeqCst},
};

/// A source of assets for this app to use.
pub trait AssetSource: 'static + Send + Sync {
    /// Load the given asset from the source path.
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>>;

    /// List the assets at the given path.
    fn list(&self, path: &str) -> Result<Vec<SharedString>>;
}

impl AssetSource for () {
    fn load(&self, _path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(None)
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        Ok(vec![])
    }
}

/// A unique identifier for the image cache
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ImageId(pub usize);

#[derive(PartialEq, Eq, Hash, Clone)]
#[expect(missing_docs)]
pub struct RenderImageParams {
    pub image_id: ImageId,
    pub frame_index: usize,
    /// The size in device pixels of a copy scaled down for the place it is drawn in, or `None` for the image as it is.
    pub fit: Option<(u32, u32)>,
}

/// A cached and processed image, in BGRA format
pub struct RenderImage {
    /// The ID associated with this image
    pub id: ImageId,
    /// The scale factor of this image on render.
    pub(crate) scale_factor: f32,
    /// The picture is replaced often (a video frame): it is drawn as it is, never as a scaled-down copy.
    pub(crate) transient: bool,
    data: SmallVec<[Frame; 1]>,
    /// The size and delay of each frame, kept when the pixels were let go ([`Self::without_pixels`]); `None` while the
    /// frames hold their pixels.
    released: Option<SmallVec<[(u32, u32, Delay); 1]>>,
    /// Optional `(max_side, cover)` decode cap used when creating this image via `ScaledImageDecoder`.
    pub(crate) max_decode: Option<(u32, bool)>,
}

impl PartialEq for RenderImage {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for RenderImage {}

impl RenderImage {
    /// Create a new image from the given data.
    pub fn new(data: impl Into<SmallVec<[Frame; 1]>>) -> Self {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

        Self {
            id: ImageId(NEXT_ID.fetch_add(1, SeqCst)),
            scale_factor: 1.0,
            transient: false,
            data: data.into(),
            released: None,
            max_decode: None,
        }
    }

    pub(crate) fn with_max_decode(mut self, max_decode: Option<(u32, bool)>) -> Self {
        self.max_decode = max_decode;
        self
    }

    /// The `(max_side, cover)` decode cap applied when this image was decoded, if any.
    pub fn max_decode(&self) -> Option<(u32, bool)> {
        self.max_decode
    }

    /// The same picture (its id, sizes and delays) without its pixels, for once the sprite atlas holds every copy that
    /// is drawn: a window draws it from its tiles; a size with no tile yet needs the pixels back
    /// ([`Self::with_pixels_from`]), asked for through `take_images_wanting_pixels`.
    pub fn without_pixels(&self) -> Self {
        Self {
            id: self.id,
            scale_factor: self.scale_factor,
            transient: self.transient,
            data: SmallVec::new(),
            released: Some(
                (0..self.frame_count())
                    .map(|frame| {
                        let size = self.size(frame);
                        (size.width.0 as u32, size.height.0 as u32, self.delay(frame))
                    })
                    .collect(),
            ),
            max_decode: self.max_decode,
        }
    }

    /// This picture (its id) with the pixels of `decoded`, a fresh decode of the same image: `None` when the frames
    /// differ in number or size.
    pub fn with_pixels_from(&self, decoded: RenderImage) -> Option<Self> {
        let matches = decoded.frame_count() == self.frame_count()
            && (0..self.frame_count()).all(|frame| decoded.size(frame) == self.size(frame));
        matches.then(|| Self {
            id: self.id,
            scale_factor: self.scale_factor,
            transient: self.transient,
            data: decoded.data,
            released: None,
            max_decode: self.max_decode,
        })
    }

    /// Whether the picture is replaced often (see [`Self::transient`]).
    pub fn is_transient(&self) -> bool {
        self.transient
    }

    /// Whether the frames hold their pixels (see [`Self::without_pixels`]).
    pub fn has_pixels(&self) -> bool {
        self.released.is_none()
    }

    /// Marks a picture that is replaced often, such as a video frame: a scaled-down copy of it would be made and
    /// thrown away every frame.
    pub fn transient(mut self) -> Self {
        self.transient = true;
        self
    }

    /// The next picture of this image (a video's next frame): it keeps the image's id, so where its size is unchanged
    /// [`crate::App::replace_image`] writes it over the old picture's pixels in place, with no new texture.
    pub fn succeed(&self, data: impl Into<SmallVec<[Frame; 1]>>) -> Self {
        Self {
            id: self.id,
            scale_factor: self.scale_factor,
            transient: self.transient,
            data: data.into(),
            released: None,
            max_decode: self.max_decode,
        }
    }

    /// The frames, for their buffers to be used again.
    pub fn into_frames(self) -> SmallVec<[Frame; 1]> {
        self.data
    }

    /// Convert this image into a byte slice.
    pub fn as_bytes(&self, frame_index: usize) -> Option<&[u8]> {
        self.data
            .get(frame_index)
            .map(|frame| frame.buffer().as_raw().as_slice())
    }

    /// Get the size of this image, in pixels.
    pub fn size(&self, frame_index: usize) -> Size<DevicePixels> {
        if let Some(released) = &self.released {
            return released
                .get(frame_index)
                .map(|(width, height, _)| size((*width as i32).into(), (*height as i32).into()))
                .unwrap_or_default();
        }
        self.data
            .get(frame_index)
            .map(|frame| {
                let (width, height) = frame.buffer().dimensions();
                size(width.into(), height.into())
            })
            .unwrap_or_default()
    }

    /// Get the size of this image, in pixels for display, adjusted for the scale factor.
    pub(crate) fn render_size(&self, frame_index: usize) -> Size<Pixels> {
        self.size(frame_index)
            .map(|v| (v.0 as f32 / self.scale_factor).into())
    }

    /// Get the delay of this frame from the previous
    pub fn delay(&self, frame_index: usize) -> Delay {
        if let Some(released) = &self.released {
            return released
                .get(frame_index)
                .map(|(_, _, delay)| *delay)
                .unwrap_or(Delay::from_numer_denom_ms(100, 1));
        }
        self.data
            .get(frame_index)
            .map(|frame| frame.delay())
            .unwrap_or(Delay::from_numer_denom_ms(100, 1))
    }

    /// Get the number of frames for this image.
    pub fn frame_count(&self) -> usize {
        match &self.released {
            Some(released) => released.len(),
            None => self.data.len(),
        }
    }
}

impl fmt::Debug for RenderImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageData")
            .field("id", &self.id)
            .field("size", &self.data.first().map(|f| f.buffer().dimensions()))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smallvec::SmallVec;

    #[test]
    fn empty_render_image_does_not_panic() {
        let image = RenderImage::new(SmallVec::new());
        assert_eq!(image.frame_count(), 0);
        assert_eq!(image.size(0), Size::default());
        assert_eq!(image.as_bytes(0), None);
        assert_eq!(image.render_size(0), Size::default());
        assert_eq!(image.delay(0), Delay::from_numer_denom_ms(100, 1));
        let _ = format!("{image:?}");
    }

    #[test]
    fn a_picture_without_pixels_keeps_its_id_and_shape_and_takes_them_back() {
        let frame = Frame::new(image::RgbaImage::from_pixel(
            3,
            2,
            image::Rgba([1, 2, 3, 4]),
        ));
        let image = RenderImage::new(SmallVec::from_elem(frame, 1));
        let hollow = image.without_pixels();
        assert_eq!(hollow.id, image.id);
        assert!(!hollow.has_pixels());
        assert_eq!(hollow.frame_count(), 1);
        assert_eq!(hollow.size(0), image.size(0));
        assert_eq!(hollow.as_bytes(0), None);
        let decoded = RenderImage::new(SmallVec::from_elem(
            Frame::new(image::RgbaImage::from_pixel(
                3,
                2,
                image::Rgba([1, 2, 3, 4]),
            )),
            1,
        ));
        let full = hollow.with_pixels_from(decoded).expect("same shape");
        assert_eq!(full.id, image.id);
        assert!(full.has_pixels());
        assert_eq!(full.as_bytes(0), image.as_bytes(0));
        let other = RenderImage::new(SmallVec::from_elem(
            Frame::new(image::RgbaImage::from_pixel(4, 2, image::Rgba([0; 4]))),
            1,
        ));
        assert!(hollow.with_pixels_from(other).is_none());
    }
}
