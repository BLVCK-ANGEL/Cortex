use crate::{
    AnyElement, AnyImageCache, App, Asset, AssetLogger, AvailableSpace, Bounds, DefiniteLength, Element, ElementId,
    Entity, GlobalElementId, Hitbox, Image, ImageCache, InspectorElementId, InteractiveElement,
    Interactivity, IntoElement, LayoutId, Length, ObjectFit, Pixels, RenderImage, Resource,
    SharedString, SharedUri, Style, StyleRefinement, Styled, Task, Window, decode_gif_image,
    decode_static_image, decode_webp_image, px, size,
};
use anyhow::Result;

use futures::Future;
use gpui_util::ResultExt;
use image::{ImageError, ImageFormat};
use scheduler::Instant;
use std::{
    fs,
    hash::{Hash, Hasher},
    io::{self},
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};
use smallvec::SmallVec;
use thiserror::Error;

use super::{Stateful, StatefulInteractiveElement};

/// A picture an `Img` or a custom element painted: the encoded image and the decoded one the sprite atlas holds.
pub type PaintedImage = (Arc<Image>, Arc<RenderImage>);

thread_local! {
    static PAINTED_IMAGES: std::cell::RefCell<collections::FxHashMap<u64, collections::FxHashMap<u64, PaintedImage>>> =
        std::cell::RefCell::new(Default::default());
}

/// Records that `window` painted `image` (decoded as `data`) in the frame being drawn, for [`take_painted_images`].
pub fn note_painted_image(window: &Window, image: &Arc<Image>, data: &Arc<RenderImage>) {
    let window_id = window.window_handle().window_id().as_u64();
    PAINTED_IMAGES.with(|painted| {
        painted
            .borrow_mut()
            .entry(window_id)
            .or_default()
            .insert(image.id, (image.clone(), data.clone()));
    });
    if let Some(hooks) = IMAGE_TIMING_HOOKS.get() {
        (hooks.painted)(window_id, image.id);
    }
}

/// One decode of an [`Image`] by `img()`: when it was asked for, when a background thread started it and when it
/// finished, and the decoded size of its first frame (zero when it failed).
#[derive(Clone, Copy, Debug)]
pub struct ImageDecodeTiming {
    /// The image's id ([`Image::id`]).
    pub image_id: u64,
    /// The decode was asked for (the first draw that wanted it).
    pub asked: std::time::Instant,
    /// A background thread began decoding.
    pub started: std::time::Instant,
    /// The decode finished.
    pub finished: std::time::Instant,
    /// Width and height of the decoded first frame, and the frame count; zeros when the decode failed.
    pub width: u32,
    /// See [`Self::width`].
    pub height: u32,
    /// See [`Self::width`].
    pub frames: usize,
}

/// Observers of `img()`'s decodes and paints, for an application that measures how long pictures take to appear.
/// `decoded` runs on the decoding thread; `painted` runs on the main thread for every painted picture, every frame.
#[derive(Clone, Copy)]
pub struct ImageTimingHooks {
    /// A decode of an encoded image finished.
    pub decoded: fn(ImageDecodeTiming),
    /// `window` (`WindowId::as_u64`) painted the image with this id.
    pub painted: fn(window: u64, image_id: u64),
}

static IMAGE_TIMING_HOOKS: std::sync::OnceLock<ImageTimingHooks> = std::sync::OnceLock::new();

/// Installs the observers of [`ImageTimingHooks`] for the life of the process. Without them each decode and paint
/// costs one atomic load more. Whether they were installed (only the first call installs).
pub fn set_image_timing_hooks(hooks: ImageTimingHooks) -> bool {
    IMAGE_TIMING_HOOKS.set(hooks).is_ok()
}

/// Decodes through `decode`, reporting its times to the installed [`ImageTimingHooks`].
fn timed_decode(
    image_id: u64,
    decode: impl FnOnce() -> Result<Arc<RenderImage>, ImageCacheError>,
) -> impl FnOnce() -> Result<Arc<RenderImage>, ImageCacheError> {
    let asked = IMAGE_TIMING_HOOKS
        .get()
        .map(|hooks| (hooks.decoded, std::time::Instant::now()));
    move || {
        let Some((report, asked)) = asked else {
            return decode();
        };
        let started = std::time::Instant::now();
        let result = decode();
        let (width, height, frames) = match &result {
            Ok(render) if render.frame_count() > 0 => {
                let size = render.size(0);
                (
                    size.width.0.max(0) as u32,
                    size.height.0.max(0) as u32,
                    render.frame_count(),
                )
            }
            _ => (0, 0, 0),
        };
        report(ImageDecodeTiming {
            image_id,
            asked,
            started,
            finished: std::time::Instant::now(),
            width,
            height,
            frames,
        });
        result
    }
}

/// The pictures painted since the last call, by window id (`WindowId::as_u64`). An application uses it to learn
/// which decoded pictures are on screen and to release the ones that are not.
pub fn take_painted_images() -> Vec<(u64, Vec<PaintedImage>)> {
    PAINTED_IMAGES.with(|painted| {
        std::mem::take(&mut *painted.borrow_mut())
            .into_iter()
            .map(|(window, images)| (window, images.into_values().collect()))
            .collect()
    })
}

thread_local! {
    static WANTING_PIXELS: std::cell::RefCell<
        collections::FxHashMap<crate::ImageId, collections::FxHashSet<crate::EntityId>>,
    > = std::cell::RefCell::new(Default::default());
}

/// Records that `view` drew `id`, a picture without its pixels ([`RenderImage::without_pixels`]), at a size the sprite
/// atlas has no tile for. Whether the picture was not asked for already.
pub(crate) fn note_image_wanting_pixels(id: crate::ImageId, view: crate::EntityId) -> bool {
    WANTING_PIXELS.with(|wanting| {
        let mut wanting = wanting.borrow_mut();
        let fresh = !wanting.contains_key(&id);
        wanting.entry(id).or_default().insert(view);
        fresh
    })
}

thread_local! {
    static STAND_INS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts a picture without pixels drawn from another of its tiles.
pub(crate) fn note_image_stand_in() {
    STAND_INS.with(|count| count.set(count.get() + 1));
}

/// How many times a picture without pixels was drawn from another of its tiles.
pub fn image_stand_ins() -> u64 {
    STAND_INS.with(|count| count.get())
}

/// The pictures without pixels that a window drew at a size with no tile since the last call, each with the views that
/// drew it: the application decodes them again, puts them back with [`replace_decoded_image`] and notifies those views
/// (a cached view would otherwise keep showing the stand-in). Until then each is drawn from another of its tiles.
pub fn take_images_wanting_pixels() -> Vec<(crate::ImageId, Vec<crate::EntityId>)> {
    WANTING_PIXELS.with(|wanting| {
        wanting
            .borrow_mut()
            .drain()
            .map(|(id, views)| (id, views.into_iter().collect()))
            .collect()
    })
}

thread_local! {
    static SCALED_DECODES: std::cell::RefCell<collections::FxHashMap<u64, SmallVec<[(u32, bool); 2]>>> =
        std::cell::RefCell::new(Default::default());
}

fn note_scaled_decode(image_id: u64, spec: (u32, bool)) {
    SCALED_DECODES.with(|map| {
        let mut map = map.borrow_mut();
        let specs = map.entry(image_id).or_default();
        if !specs.contains(&spec) {
            specs.push(spec);
        }
    });
}

/// Replaces the decoded picture `img()` uses for `image`, once its decode finished: with the same picture without its
/// pixels, or with them again. Whether it was replaced.
pub fn replace_decoded_image(image: &Arc<Image>, data: Arc<RenderImage>, cx: &mut App) -> bool {
    if let Some((max_side, cover)) = data.max_decode {
        cx.replace_loaded_asset::<AssetLogger<ScaledImageDecoder>>(
            &ScaledImage {
                image: image.clone(),
                max_side,
                cover,
            },
            Ok(data),
        )
    } else {
        cx.replace_loaded_asset::<AssetLogger<ImageDecoder>>(image, Ok(data))
    }
}

/// Removes any cached decode error for `image` (both full and scaled decode entries) while
/// preserving any valid `Ok(RenderImage)` already held in the asset cache.
pub fn clear_failed_image_asset(image: &Arc<Image>, cx: &mut App) -> bool {
    let mut cleared =
        cx.remove_loaded_asset_if::<AssetLogger<ImageDecoder>>(image, Result::is_err);
    let specs = SCALED_DECODES.with(|map| {
        map.borrow()
            .get(&image.id)
            .cloned()
            .unwrap_or_default()
    });
    for (max_side, cover) in specs {
        if cx.remove_loaded_asset_if::<AssetLogger<ScaledImageDecoder>>(
            &ScaledImage {
                image: image.clone(),
                max_side,
                cover,
            },
            Result::is_err,
        ) {
            cleared = true;
        }
    }
    cleared
}

/// Vertical margin outside `window.content_mask().bounds` within which deferred `Img` elements
/// begin decoding asynchronously so scrolling reveals them without flashing.
const OFF_SCREEN_PREFETCH_MARGIN: Pixels = px(200.);

fn is_visible_in_mask(bounds: Bounds<Pixels>, mask: Bounds<Pixels>) -> bool {
    mask.size.width > Pixels::ZERO
        && mask.size.height > Pixels::ZERO
        && bounds.size.width > Pixels::ZERO
        && bounds.size.height > Pixels::ZERO
        && bounds.intersects(&mask)
}

fn should_decode_in_mask(bounds: Bounds<Pixels>, mask: Bounds<Pixels>) -> bool {
    if mask.size.width <= Pixels::ZERO
        || mask.size.height <= Pixels::ZERO
        || bounds.size.width <= Pixels::ZERO
        || bounds.size.height <= Pixels::ZERO
    {
        return false;
    }
    let prefetch = Bounds {
        origin: crate::point(mask.origin.x, mask.origin.y - OFF_SCREEN_PREFETCH_MARGIN),
        size: crate::size(
            mask.size.width,
            mask.size.height + OFF_SCREEN_PREFETCH_MARGIN * 2.0,
        ),
    };
    bounds.intersects(&prefetch)
}

/// The delay before showing the loading state.
pub const LOADING_DELAY: Duration = Duration::from_millis(200);

/// A type alias to the resource loader that the `img()` element uses.
///
/// Note: that this is only for Resources, like URLs or file paths.
/// Custom loaders, or external images will not use this asset loader
pub type ImgResourceLoader = AssetLogger<ImageAssetLoader>;

/// A source of image content.
#[derive(Clone)]
pub enum ImageSource {
    /// The image content will be loaded from some resource location
    Resource(Resource),
    /// Cached image data
    Render(Arc<RenderImage>),
    /// Cached image data
    Image(Arc<Image>),
    /// A custom loading function to use
    Custom(Arc<dyn Fn(&mut Window, &mut App) -> Option<Result<Arc<RenderImage>, ImageCacheError>>>),
}

fn is_uri(uri: &str) -> bool {
    url::Url::from_str(uri).is_ok()
}

impl From<SharedUri> for ImageSource {
    fn from(value: SharedUri) -> Self {
        Self::Resource(Resource::Uri(value))
    }
}

impl<'a> From<&'a str> for ImageSource {
    fn from(s: &'a str) -> Self {
        if is_uri(s) {
            Self::Resource(Resource::Uri(s.to_string().into()))
        } else {
            Self::Resource(Resource::Embedded(s.to_string().into()))
        }
    }
}

impl From<String> for ImageSource {
    fn from(s: String) -> Self {
        if is_uri(&s) {
            Self::Resource(Resource::Uri(s.into()))
        } else {
            Self::Resource(Resource::Embedded(s.into()))
        }
    }
}

impl From<SharedString> for ImageSource {
    fn from(s: SharedString) -> Self {
        s.as_ref().into()
    }
}

impl From<&Path> for ImageSource {
    fn from(value: &Path) -> Self {
        Self::Resource(value.to_path_buf().into())
    }
}

impl From<Arc<Path>> for ImageSource {
    fn from(value: Arc<Path>) -> Self {
        Self::Resource(value.into())
    }
}

impl From<PathBuf> for ImageSource {
    fn from(value: PathBuf) -> Self {
        Self::Resource(value.into())
    }
}

impl From<Arc<RenderImage>> for ImageSource {
    fn from(value: Arc<RenderImage>) -> Self {
        Self::Render(value)
    }
}

impl From<Arc<Image>> for ImageSource {
    fn from(value: Arc<Image>) -> Self {
        Self::Image(value)
    }
}

impl<F> From<F> for ImageSource
where
    F: Fn(&mut Window, &mut App) -> Option<Result<Arc<RenderImage>, ImageCacheError>> + 'static,
{
    fn from(value: F) -> Self {
        Self::Custom(Arc::new(value))
    }
}

/// The style of an image element.
pub struct ImageStyle {
    grayscale: bool,
    object_fit: ObjectFit,
    max_decode_side: Option<u32>,
    loading: Option<Box<dyn Fn() -> AnyElement>>,
    fallback: Option<Box<dyn Fn() -> AnyElement>>,
}

impl Default for ImageStyle {
    fn default() -> Self {
        Self {
            grayscale: false,
            object_fit: ObjectFit::Contain,
            max_decode_side: None,
            loading: None,
            fallback: None,
        }
    }
}

/// Style an image element.
pub trait StyledImage: Sized {
    /// Get a mutable [ImageStyle] from the element.
    fn image_style(&mut self) -> &mut ImageStyle;

    /// Set the image to be displayed in grayscale.
    fn grayscale(mut self, grayscale: bool) -> Self {
        self.image_style().grayscale = grayscale;
        self
    }

    /// Set the object fit for the image.
    fn object_fit(mut self, object_fit: ObjectFit) -> Self {
        self.image_style().object_fit = object_fit;
        self
    }

    /// Cap the decoded physical dimension of static `ImageSource::Image` sources (0 disables).
    /// With `ObjectFit::Cover`, constrains the shorter axis so narrow panoramas are never upscaled.
    fn max_decode_side(mut self, max_side: u32) -> Self {
        self.image_style().max_decode_side = (max_side > 0).then_some(max_side);
        self
    }

    /// Set a fallback function that will be invoked to render an error view should
    /// the image fail to load.
    fn with_fallback(mut self, fallback: impl Fn() -> AnyElement + 'static) -> Self {
        self.image_style().fallback = Some(Box::new(fallback));
        self
    }

    /// Set a fallback function that will be invoked to render a view while the image
    /// is still being loaded.
    fn with_loading(mut self, loading: impl Fn() -> AnyElement + 'static) -> Self {
        self.image_style().loading = Some(Box::new(loading));
        self
    }
}

impl StyledImage for Img {
    fn image_style(&mut self) -> &mut ImageStyle {
        &mut self.style
    }
}

impl StyledImage for Stateful<Img> {
    fn image_style(&mut self) -> &mut ImageStyle {
        &mut self.element.style
    }
}

/// An image element.
pub struct Img {
    interactivity: Interactivity,
    source: ImageSource,
    style: ImageStyle,
    image_cache: Option<AnyImageCache>,
}

/// Create a new image element.
#[track_caller]
pub fn img(source: impl Into<ImageSource>) -> Img {
    Img {
        interactivity: Interactivity::new(),
        source: source.into(),
        style: ImageStyle::default(),
        image_cache: None,
    }
}

impl Img {
    /// A list of all format extensions currently supported by this img element
    pub fn extensions() -> &'static [&'static str] {
        // This is the list in [image::ImageFormat::from_extension] + `svg`
        &[
            "avif", "jpg", "jpeg", "png", "gif", "webp", "tif", "tiff", "tga", "dds", "bmp", "ico",
            "hdr", "exr", "pbm", "pam", "ppm", "pgm", "ff", "farbfeld", "qoi", "svg",
        ]
    }

    /// Sets the image cache for the current node.
    ///
    /// If the `image_cache` is not explicitly provided, the function will determine the image cache by:
    ///
    /// 1. Checking if any ancestor node of the current node contains an `ImageCacheElement`, If such a node exists, the image cache specified by that ancestor will be used.
    /// 2. If no ancestor node contains an `ImageCacheElement`, the global image cache will be used as a fallback.
    ///
    /// This mechanism provides a flexible way to manage image caching, allowing precise control when needed,
    /// while ensuring a default behavior when no cache is explicitly specified.
    #[inline]
    pub fn image_cache<I: ImageCache>(self, image_cache: &Entity<I>) -> Self {
        Self {
            image_cache: Some(image_cache.clone().into()),
            ..self
        }
    }

    fn max_decode(&self) -> Option<(u32, bool)> {
        self.style
            .max_decode_side
            .map(|side| (side, matches!(self.style.object_fit, ObjectFit::Cover)))
    }
}

impl Deref for Stateful<Img> {
    type Target = Img;

    fn deref(&self) -> &Self::Target {
        &self.element
    }
}

impl DerefMut for Stateful<Img> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.element
    }
}

/// How the height of an image with both sides set is given.
enum FixedHeight {
    Absolute,
    Fraction,
}

/// `None` when the picture's ratio still has a say in the layout: a side is `auto`, or a limit on one side carries over
/// to the other.
fn fixed_height(style: &Style) -> Option<FixedHeight> {
    let limits = [
        style.min_size.width,
        style.min_size.height,
        style.max_size.width,
        style.max_size.height,
    ];
    if limits.iter().any(|limit| !matches!(limit, Length::Auto))
        || !matches!(style.size.width, Length::Definite(_))
    {
        return None;
    }
    match style.size.height {
        Length::Definite(DefiniteLength::Absolute(_)) => Some(FixedHeight::Absolute),
        Length::Definite(DefiniteLength::Fraction(_)) => Some(FixedHeight::Fraction),
        Length::Auto => None,
    }
}

/// The image state between frames
struct ImgState {
    frame_index: usize,
    last_frame_time: Option<Instant>,
    started_loading: Option<(Instant, Task<()>)>,
}

/// The image layout state between frames
pub struct ImgLayoutState {
    frame_index: usize,
    replacement: Option<AnyElement>,
    deferred_load: bool,
}

impl Element for Img {
    type RequestLayoutState = ImgLayoutState;
    type PrepaintState = Option<Hitbox>;

    fn id(&self) -> Option<ElementId> {
        self.interactivity.element_id.clone()
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        self.interactivity.source_location()
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut layout_state = ImgLayoutState {
            frame_index: 0,
            replacement: None,
            deferred_load: false,
        };

        window.with_optional_element_state(global_id, |state, window| {
            let mut state = state.map(|state| {
                state.unwrap_or(ImgState {
                    frame_index: 0,
                    last_frame_time: None,
                    started_loading: None,
                })
            });

            let mut frame_index = state.as_ref().map(|state| state.frame_index).unwrap_or(0);
            let max_decode = self.max_decode();

            let layout_id = self.interactivity.request_layout(
                global_id,
                inspector_id,
                window,
                cx,
                |mut style, window, cx| {
                    let mut replacement_id = None;
                    let mut measured_ratio = None;
                    let cache = self
                        .image_cache
                        .clone()
                        .or_else(|| window.image_cache_stack.last().cloned());
                    // When both dimensions are explicitly definite, layout does not depend on
                    // intrinsic image dimensions, so defer starting uncached async decodes until
                    // `paint()` can check whether the image intersects the visible/prefetch mask.
                    let can_defer = cache.is_none()
                        && matches!(style.size.width, Length::Definite(_))
                        && matches!(style.size.height, Length::Definite(_))
                        && matches!(self.source, ImageSource::Image(_) | ImageSource::Resource(_));
                    let loaded = if can_defer && !self.source.is_present(max_decode, cx) {
                        layout_state.deferred_load = true;
                        None
                    } else {
                        self.source.use_data_scaled(cache, max_decode, window, cx)
                    };

                    match loaded {
                        Some(Ok(data)) => {
                            let frame_count = data.frame_count();
                            let max_frame_index = frame_count.saturating_sub(1);

                            if let Some(state) = &mut state {
                                state.frame_index = state.frame_index.min(max_frame_index);
                                if frame_count > 1 && !cx.reduce_motion() {
                                    if window.is_window_active() {
                                        let current_time = Instant::now();
                                        if let Some(last_frame_time) = state.last_frame_time {
                                            let elapsed = current_time - last_frame_time;
                                            let frame_duration =
                                                Duration::from(data.delay(state.frame_index));

                                            if elapsed >= frame_duration {
                                                state.frame_index =
                                                    (state.frame_index + 1) % frame_count;
                                                state.last_frame_time =
                                                    Some(current_time - (elapsed - frame_duration));
                                            }
                                        } else {
                                            state.last_frame_time = Some(current_time);
                                        }
                                    } else {
                                        state.last_frame_time = None;
                                    }
                                } else {
                                    state.last_frame_time = None;
                                }
                                state.started_loading = None;
                                frame_index = state.frame_index;
                            }

                            let image_size = data.render_size(frame_index);

                            // CSS ignores the ratio when both sides are set, but taffy makes a leaf at least
                            // `width / ratio` tall: a tall picture in a square box was laid out past the bottom of
                            // the box, so it showed its top part and lost its lower corners.
                            if style.aspect_ratio.is_none() {
                                let ratio = image_size.width / image_size.height;
                                match fixed_height(&style) {
                                    Some(FixedHeight::Absolute) => {}
                                    Some(FixedHeight::Fraction) => measured_ratio = Some(ratio),
                                    None => style.aspect_ratio = Some(ratio),
                                }
                            }

                            if let Length::Auto = style.size.width {
                                style.size.width = match style.size.height {
                                    Length::Definite(DefiniteLength::Absolute(abs_length)) => {
                                        let height_px = abs_length.to_pixels(window.rem_size());
                                        Length::Definite(
                                            px(image_size.width.0 * height_px.0
                                                / image_size.height.0)
                                            .into(),
                                        )
                                    }
                                    _ => Length::Definite(image_size.width.into()),
                                };
                            }

                            if let Length::Auto = style.size.height {
                                style.size.height = match style.size.width {
                                    Length::Definite(DefiniteLength::Absolute(abs_length)) => {
                                        let width_px = abs_length.to_pixels(window.rem_size());
                                        Length::Definite(
                                            px(image_size.height.0 * width_px.0
                                                / image_size.width.0)
                                            .into(),
                                        )
                                    }
                                    _ => Length::Definite(image_size.height.into()),
                                };
                            }

                            if global_id.is_some()
                                && data.frame_count() > 1
                                && window.is_window_active()
                                && !cx.reduce_motion()
                            {
                                window.request_animation_frame();
                            }
                        }
                        Some(_err) => {
                            if let Some(fallback) = self.style.fallback.as_ref() {
                                let mut element = fallback();
                                replacement_id = Some(element.request_layout(window, cx));
                                layout_state.replacement = Some(element);
                            }
                            if let Some(state) = &mut state {
                                state.started_loading = None;
                            }
                        }
                        None if layout_state.deferred_load => {}
                        None => {
                            if let Some(state) = &mut state {
                                if let Some((started_loading, _)) = state.started_loading {
                                    if started_loading.elapsed() > LOADING_DELAY
                                        && let Some(loading) = self.style.loading.as_ref()
                                    {
                                        let mut element = loading();
                                        replacement_id = Some(element.request_layout(window, cx));
                                        layout_state.replacement = Some(element);
                                    }
                                } else {
                                    let current_view = window.current_view();
                                    let task = window.spawn(cx, async move |cx| {
                                        cx.background_executor().timer(LOADING_DELAY).await;
                                        cx.update(move |_, cx| {
                                            cx.notify(current_view);
                                        })
                                        .ok();
                                    });
                                    state.started_loading = Some((Instant::now(), task));
                                }
                            }
                        }
                    }

                    match measured_ratio {
                        // A percentage of a parent with no height of its own is `auto`: the ratio decides then.
                        Some(ratio) if ratio > 0. => {
                            window.request_measured_layout(style, move |known, available, _, _| {
                                let width = known.width.unwrap_or(match available.width {
                                    AvailableSpace::Definite(width) => width,
                                    _ => Pixels::ZERO,
                                });
                                size(width, known.height.unwrap_or(width / ratio))
                            })
                        }
                        _ => window.request_layout(style, replacement_id, cx),
                    }
                },
            );

            layout_state.frame_index = frame_index;

            ((layout_id, layout_state), state)
        })
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.interactivity.prepaint(
            global_id,
            inspector_id,
            bounds,
            bounds.size,
            window,
            cx,
            |_, _, hitbox, window, cx| {
                if let Some(replacement) = &mut request_layout.replacement {
                    replacement.prepaint(window, cx);
                }

                hitbox
            },
        )
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let source = self.source.clone();
        let max_decode = self.max_decode();
        let has_loading = self.style.loading.is_some();
        self.interactivity.paint(
            global_id,
            inspector_id,
            bounds,
            hitbox.as_ref(),
            window,
            cx,
            |style, window, cx| {
                let cache = self
                    .image_cache
                    .clone()
                    .or_else(|| window.image_cache_stack.last().cloned());
                let mask = window.content_mask().bounds;
                let paint_bounds = window.paint_scale_bounds(bounds);
                let in_mask = is_visible_in_mask(paint_bounds, mask);
                if layout_state.deferred_load && !in_mask && !should_decode_in_mask(paint_bounds, mask)
                {
                    return;
                }
                let data = source.use_data_scaled(cache.clone(), max_decode, window, cx);
                if let Some(Ok(data)) = data {
                    if data.frame_count() == 0 {
                        return;
                    }
                    if !in_mask
                        && cache.is_none()
                        && matches!(source, ImageSource::Image(_) | ImageSource::Resource(_))
                    {
                        return;
                    }
                    if let ImageSource::Image(image) = &source {
                        note_painted_image(window, image, &data);
                    }
                    let new_bounds = self
                        .style
                        .object_fit
                        .get_bounds(bounds, data.size(layout_state.frame_index));
                    let corner_radii = style.corner_radii.to_pixels(window.rem_size());
                    window
                        .paint_image(
                            bounds,
                            new_bounds,
                            corner_radii,
                            data,
                            layout_state.frame_index,
                            self.style.grayscale,
                        )
                        .log_err();
                } else {
                    if data.is_none() && layout_state.deferred_load && has_loading {
                        window.with_optional_element_state::<ImgState, _>(
                            global_id,
                            |state, window| {
                                let state = state.map(|state| {
                                    let mut state = state.unwrap_or(ImgState {
                                        frame_index: 0,
                                        last_frame_time: None,
                                        started_loading: None,
                                    });
                                    if state.started_loading.is_none() {
                                        let current_view = window.current_view();
                                        let task = window.spawn(cx, async move |cx| {
                                            cx.background_executor().timer(LOADING_DELAY).await;
                                            cx.update(move |_, cx| {
                                                cx.notify(current_view);
                                            })
                                            .ok();
                                        });
                                        state.started_loading = Some((Instant::now(), task));
                                    }
                                    state
                                });
                                ((), state)
                            },
                        );
                    }
                    if let Some(replacement) = &mut layout_state.replacement {
                        replacement.paint(window, cx);
                    }
                }
            },
        )
    }
}

impl Styled for Img {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.interactivity.base_style
    }
}

impl InteractiveElement for Img {
    fn interactivity(&mut self) -> &mut Interactivity {
        &mut self.interactivity
    }
}

impl IntoElement for Img {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl StatefulInteractiveElement for Img {}

impl ImageSource {
    fn cached_render_image_for_id(
        data: &Arc<Image>,
        max_decode: Option<(u32, bool)>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        if let Some((max_side, cover)) = max_decode {
            let scaled = ScaledImage {
                image: data.clone(),
                max_side,
                cover,
            };
            if cx.is_asset_present::<AssetLogger<ScaledImageDecoder>>(&scaled)
                && let Some(Ok(render)) =
                    window.get_asset::<AssetLogger<ScaledImageDecoder>>(&scaled, cx)
            {
                return Some(Ok(render));
            }
        }
        if cx.is_asset_present::<AssetLogger<ImageDecoder>>(data)
            && let Some(Ok(render)) = window.get_asset::<AssetLogger<ImageDecoder>>(data, cx)
        {
            return Some(Ok(render));
        }
        let specs = SCALED_DECODES.with(|map| {
            map.borrow()
                .get(&data.id)
                .cloned()
                .unwrap_or_default()
        });
        for (max_side, cover) in specs {
            if max_decode == Some((max_side, cover)) {
                continue;
            }
            let scaled = ScaledImage {
                image: data.clone(),
                max_side,
                cover,
            };
            if cx.is_asset_present::<AssetLogger<ScaledImageDecoder>>(&scaled)
                && let Some(Ok(render)) =
                    window.get_asset::<AssetLogger<ScaledImageDecoder>>(&scaled, cx)
            {
                return Some(Ok(render));
            }
        }
        None
    }

    fn is_present(&self, max_decode: Option<(u32, bool)>, cx: &App) -> bool {
        match self {
            ImageSource::Resource(resource) => cx.is_asset_present::<ImgResourceLoader>(resource),
            ImageSource::Custom(_) | ImageSource::Render(_) => true,
            ImageSource::Image(data) => {
                if data.bytes().is_empty() {
                    return true;
                }
                if let Some((max_side, cover)) = max_decode {
                    cx.is_asset_present::<AssetLogger<ScaledImageDecoder>>(&ScaledImage {
                        image: data.clone(),
                        max_side,
                        cover,
                    })
                } else {
                    cx.is_asset_present::<AssetLogger<ImageDecoder>>(data)
                }
            }
        }
    }

    pub(crate) fn use_data(
        &self,
        cache: Option<AnyImageCache>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.use_data_scaled(cache, None, window, cx)
    }

    fn use_data_scaled(
        &self,
        cache: Option<AnyImageCache>,
        max_decode: Option<(u32, bool)>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        match self {
            ImageSource::Resource(resource) => {
                if let Some(cache) = cache {
                    cache.load(resource, window, cx)
                } else {
                    window.use_asset::<ImgResourceLoader>(resource, cx)
                }
            }
            ImageSource::Custom(loading_fn) => loading_fn(window, cx),
            ImageSource::Render(data) => Some(Ok(data.to_owned())),
            ImageSource::Image(data) => {
                // A thinned image has had its encoded bytes dropped while an atlas tile stays
                // alive. Never spawn a decode on empty bytes (which would permanently cache an
                // error under this image id); instead reuse any already-decoded RenderImage (full
                // or scaled) for the same id as a stand-in until full bytes are refetched.
                if data.bytes().is_empty() {
                    return Self::cached_render_image_for_id(data, max_decode, window, cx);
                }
                if let Some((max_side, cover)) = max_decode {
                    note_scaled_decode(data.id, (max_side, cover));
                    window.use_asset::<AssetLogger<ScaledImageDecoder>>(
                        &ScaledImage {
                            image: data.clone(),
                            max_side,
                            cover,
                        },
                        cx,
                    )
                } else {
                    window.use_asset::<AssetLogger<ImageDecoder>>(data, cx)
                }
            }
        }
    }

    pub(crate) fn get_data(
        &self,
        cache: Option<AnyImageCache>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        match self {
            ImageSource::Resource(resource) => {
                if let Some(cache) = cache {
                    cache.load(resource, window, cx)
                } else {
                    window.get_asset::<ImgResourceLoader>(resource, cx)
                }
            }
            ImageSource::Custom(loading_fn) => loading_fn(window, cx),
            ImageSource::Render(data) => Some(Ok(data.to_owned())),
            ImageSource::Image(data) => window.get_asset::<AssetLogger<ImageDecoder>>(data, cx),
        }
    }

    /// Remove this image source from the asset system
    pub fn remove_asset(&self, cx: &mut App) {
        match self {
            ImageSource::Resource(resource) => {
                cx.remove_asset::<ImgResourceLoader>(resource);
            }
            ImageSource::Custom(_) | ImageSource::Render(_) => {}
            ImageSource::Image(data) => {
                cx.remove_asset::<AssetLogger<ImageDecoder>>(data);
                let scaled = SCALED_DECODES.with(|map| map.borrow_mut().remove(&data.id));
                if let Some(specs) = scaled {
                    for (max_side, cover) in specs {
                        cx.remove_asset::<AssetLogger<ScaledImageDecoder>>(&ScaledImage {
                            image: data.clone(),
                            max_side,
                            cover,
                        });
                    }
                }
            }
        }
    }

    /// Check whether this image source is present in the asset system (loading
    /// or loaded), without fetching it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn is_asset_cached(&self, cx: &App) -> bool {
        match self {
            ImageSource::Resource(resource) => cx.has_asset::<ImgResourceLoader>(resource),
            ImageSource::Custom(_) | ImageSource::Render(_) => false,
            ImageSource::Image(data) => {
                if cx.has_asset::<AssetLogger<ImageDecoder>>(data) {
                    return true;
                }
                SCALED_DECODES.with(|map| {
                    map.borrow().get(&data.id).is_some_and(|specs| {
                        specs.iter().any(|&(max_side, cover)| {
                            cx.has_asset::<AssetLogger<ScaledImageDecoder>>(&ScaledImage {
                                image: data.clone(),
                                max_side,
                                cover,
                            })
                        })
                    })
                })
            }
        }
    }
}

#[derive(Clone)]
struct ScaledImage {
    image: Arc<Image>,
    max_side: u32,
    cover: bool,
}

impl Hash for ScaledImage {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.image.id.hash(state);
        self.max_side.hash(state);
        self.cover.hash(state);
    }
}

#[derive(Clone)]
enum ScaledImageDecoder {}

impl Asset for ScaledImageDecoder {
    type Source = ScaledImage;
    type Output = Result<Arc<RenderImage>, ImageCacheError>;

    fn load(
        source: Self::Source,
        cx: &mut App,
    ) -> impl Future<Output = Self::Output> + Send + 'static {
        let renderer = cx.svg_renderer();
        let image_id = source.image.id;
        let decode = timed_decode(image_id, move || {
            source
                .image
                .to_image_data_max_side(renderer, Some((source.max_side, source.cover)))
                .map_err(Into::into)
        });
        async move { decode() }
    }
}

#[derive(Clone)]
enum ImageDecoder {}

impl Asset for ImageDecoder {
    type Source = Arc<Image>;
    type Output = Result<Arc<RenderImage>, ImageCacheError>;

    fn load(
        source: Self::Source,
        cx: &mut App,
    ) -> impl Future<Output = Self::Output> + Send + 'static {
        let renderer = cx.svg_renderer();
        let image_id = source.id;
        let decode = timed_decode(image_id, move || {
            source.to_image_data(renderer).map_err(Into::into)
        });
        async move { decode() }
    }
}

/// An image loader for the GPUI asset system
#[derive(Clone)]
pub enum ImageAssetLoader {}

impl Asset for ImageAssetLoader {
    type Source = Resource;
    type Output = Result<Arc<RenderImage>, ImageCacheError>;

    fn load(
        source: Self::Source,
        cx: &mut App,
    ) -> impl Future<Output = Self::Output> + Send + 'static {
        let client = cx.http_client();
        // TODO: Can we make SVGs always rescale?
        // let scale_factor = cx.scale_factor();
        let svg_renderer = cx.svg_renderer();
        let asset_source = cx.asset_source().clone();
        async move {
            let bytes = match source.clone() {
                Resource::Path(uri) => fs::read(uri.as_ref())?,
                Resource::Uri(uri) => {
                    use anyhow::Context as _;
                    use futures::AsyncReadExt as _;

                    let mut response = client
                        .get(uri.as_ref(), ().into(), true)
                        .await
                        .with_context(|| format!("loading image asset from {uri:?}"))?;
                    let mut body = Vec::new();
                    response.body_mut().read_to_end(&mut body).await?;
                    if !response.status().is_success() {
                        let mut body = String::from_utf8_lossy(&body).into_owned();
                        let first_line = body.lines().next().unwrap_or("").trim_end();
                        body.truncate(first_line.len());
                        return Err(ImageCacheError::BadStatus {
                            uri,
                            status: response.status(),
                            body,
                        });
                    }
                    body
                }
                Resource::Embedded(path) => {
                    let data = asset_source.load(&path).ok().flatten();
                    if let Some(data) = data {
                        data.to_vec()
                    } else {
                        return Err(ImageCacheError::Asset(
                            format!("Embedded resource not found: {}", path).into(),
                        ));
                    }
                }
            };

            if let Ok(format) = image::guess_format(&bytes) {
                let data = match format {
                    ImageFormat::Gif => decode_gif_image(&bytes)?,
                    ImageFormat::WebP => decode_webp_image(&bytes)?,
                    _ => decode_static_image(&bytes, format)?,
                };

                Ok(Arc::new(RenderImage::new(data)))
            } else {
                svg_renderer
                    .render_single_frame(&bytes, 1.0)
                    .map_err(Into::into)
            }
        }
    }
}

/// An error that can occur when interacting with the image cache.
#[derive(Debug, Error, Clone)]
pub enum ImageCacheError {
    /// Some other kind of error occurred
    #[error("error: {0}")]
    Other(#[from] Arc<anyhow::Error>),
    /// An error that occurred while reading the image from disk.
    #[error("IO error: {0}")]
    Io(Arc<std::io::Error>),
    /// An error that occurred while processing an image.
    #[error("unexpected http status for {uri}: {status}, body: {body}")]
    BadStatus {
        /// The URI of the image.
        uri: SharedUri,
        /// The HTTP status code.
        status: http_client::StatusCode,
        /// The HTTP response body.
        body: String,
    },
    /// An error that occurred while processing an asset.
    #[error("asset error: {0}")]
    Asset(SharedString),
    /// An error that occurred while processing an image.
    #[error("image error: {0}")]
    Image(Arc<ImageError>),
    /// An error that occurred while processing an SVG.
    #[error("svg error: {0}")]
    Usvg(Arc<usvg::Error>),
}

impl From<anyhow::Error> for ImageCacheError {
    fn from(value: anyhow::Error) -> Self {
        Self::Other(Arc::new(value))
    }
}

impl From<io::Error> for ImageCacheError {
    fn from(value: io::Error) -> Self {
        Self::Io(Arc::new(value))
    }
}

impl From<usvg::Error> for ImageCacheError {
    fn from(value: usvg::Error) -> Self {
        Self::Usvg(Arc::new(value))
    }
}

impl From<image::ImageError> for ImageCacheError {
    fn from(value: image::ImageError) -> Self {
        Self::Image(Arc::new(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ParentElement as _, TestAppContext, canvas, div, point, px, size};
    use image::{Frame, ImageBuffer, Rgba};

    const TEST_IMG_ID: &str = "test-img";

    fn test_image(frame_count: usize) -> Arc<RenderImage> {
        let frame = Frame::new(ImageBuffer::from_pixel(1, 1, Rgba([0, 0, 0, 0])));
        Arc::new(RenderImage::new(SmallVec::from_iter(
            (0..frame_count).map(|_| frame.clone()),
        )))
    }

    fn test_image_with_size(width: u32, height: u32) -> Arc<RenderImage> {
        let frame = Frame::new(ImageBuffer::from_pixel(width, height, Rgba([0, 0, 0, 0])));
        Arc::new(RenderImage::new(SmallVec::from_elem(frame, 1)))
    }

    /// Overwrites the cached `frame_index` of the sibling `img` during paint.
    fn seed_frame_index(frame_index: usize) -> impl IntoElement {
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                window.with_global_id(TEST_IMG_ID.into(), |id, window| {
                    window.with_element_state::<ImgState, _>(id, |state, _| {
                        let mut state = state.expect("img state should be initialized");
                        state.frame_index = frame_index;
                        ((), state)
                    });
                });
            },
        )
    }

    #[gpui::test]
    fn zero_frame_image_does_not_panic_on_paint(cx: &mut TestAppContext) {
        cx.add_empty_window()
            .draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                img(ImageSource::Render(test_image(0))).into_any_element()
            });
    }

    #[gpui::test]
    fn image_object_fit_cover_crops_to_element_bounds(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        let image = test_image_with_size(200, 100);
        window.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            img(ImageSource::Render(image.clone()))
                .size_full()
                .object_fit(ObjectFit::Fill)
                .into_any_element()
        });
        let full_tile_bounds = window.update(|window, _| {
            window
                .rendered_frame
                .scene
                .polychrome_sprites
                .last()
                .expect("fill image should paint a sprite")
                .tile
                .bounds
        });

        window.draw(point(px(10.), px(20.)), size(px(100.), px(100.)), |_, _| {
            img(ImageSource::Render(image))
                .size_full()
                .object_fit(ObjectFit::Cover)
                .into_any_element()
        });

        let (rendered_bounds, rendered_tile_bounds, scale_factor) = window.update(|window, _| {
            let sprite = window
                .rendered_frame
                .scene
                .polychrome_sprites
                .last()
                .expect("cover image should paint a sprite");
            (sprite.bounds, sprite.tile.bounds, window.scale_factor())
        });
        assert_eq!(
            rendered_bounds,
            Bounds {
                origin: point(px(10.).scale(scale_factor), px(20.).scale(scale_factor)),
                size: size(px(100.).scale(scale_factor), px(100.).scale(scale_factor)),
            }
        );
        assert_eq!(
            (
                rendered_tile_bounds.origin.x.0 - full_tile_bounds.origin.x.0,
                rendered_tile_bounds.origin.y.0 - full_tile_bounds.origin.y.0,
                rendered_tile_bounds.size.width.0,
                rendered_tile_bounds.size.height.0,
            ),
            (50, 0, 100, 100),
        );
    }

    #[gpui::test]
    fn explicit_aspect_ratio_is_not_overridden_by_intrinsic_ratio(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();

        // A portrait image in a square container
        window.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            div()
                .size(px(100.))
                .overflow_hidden()
                .child(
                    img(ImageSource::Render(test_image_with_size(100, 200)))
                        .size_full()
                        .aspect_square()
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element()
        });

        let (rendered_bounds, scale_factor) = window.update(|window, _| {
            let sprite = window
                .rendered_frame
                .scene
                .polychrome_sprites
                .last()
                .expect("contained image should paint a sprite");
            (sprite.bounds, window.scale_factor())
        });

        // The element stays 100x100, so the image is letterboxed horizontally
        assert_eq!(
            rendered_bounds,
            Bounds {
                origin: point(px(25.).scale(scale_factor), px(0.).scale(scale_factor)),
                size: size(px(50.).scale(scale_factor), px(100.).scale(scale_factor)),
            }
        );
    }

    #[gpui::test]
    fn image_object_fit_cover_clamps_corner_radii_to_visible_bounds(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        window.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            img(ImageSource::Render(test_image_with_size(200, 100)))
                .size_full()
                .rounded(px(100.))
                .object_fit(ObjectFit::Cover)
                .into_any_element()
        });

        let (corner_radius, expected_corner_radius) = window.update(|window, _| {
            (
                window
                    .rendered_frame
                    .scene
                    .polychrome_sprites
                    .last()
                    .map(|sprite| sprite.corner_radii.top_left),
                px(50.).scale(window.scale_factor()),
            )
        });
        assert_eq!(corner_radius, Some(expected_corner_radius));
    }

    #[gpui::test]
    fn stale_frame_index_is_clamped_when_image_changes(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();

        // Assert that a cached frame_index from a previous multi-frame image
        // does not cause an out-of-bounds panic when the image is replaced
        // with one that has fewer frames.
        window.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            div()
                .child(img(ImageSource::Render(test_image(5))).id(TEST_IMG_ID))
                .child(seed_frame_index(4))
                .into_any_element()
        });
        window.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            img(ImageSource::Render(test_image(1)))
                .id(TEST_IMG_ID)
                .into_any_element()
        });
    }

    fn encoded_png(width: u32, height: u32, seed: u8) -> Arc<Image> {
        let mut bytes = Vec::new();
        let buffer = ImageBuffer::from_pixel(width, height, Rgba([seed, 34, 56, 255]));
        buffer
            .write_to(&mut std::io::Cursor::new(&mut bytes), ImageFormat::Png)
            .expect("encode test png");
        Arc::new(Image::from_bytes(crate::ImageFormat::Png, bytes))
    }

    #[gpui::test]
    fn definite_size_off_screen_img_defers_decode_beyond_prefetch_margin(cx: &mut TestAppContext) {
        struct ClipView {
            far: Arc<Image>,
            near: Arc<Image>,
            collapsed: Arc<Image>,
        }
        impl crate::Render for ClipView {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                div()
                    .size(px(200.))
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top(px(500.))
                            .left(px(0.))
                            .child(img(self.far.clone()).w(px(50.)).h(px(50.))),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(320.))
                            .left(px(0.))
                            .child(img(self.near.clone()).w(px(50.)).h(px(50.))),
                    )
                    .child(
                        div()
                            .w(px(50.))
                            .h(px(0.))
                            .overflow_hidden()
                            .child(img(self.collapsed.clone()).w(px(50.)).h(px(50.))),
                    )
            }
        }

        use crate::AppContext as _;
        let far = encoded_png(8, 8, 1);
        let near = encoded_png(8, 8, 2);
        let collapsed = encoded_png(8, 8, 3);
        let view = cx.new(|_| ClipView {
            far: far.clone(),
            near: near.clone(),
            collapsed: collapsed.clone(),
        });
        let window = cx.add_empty_window();

        window.draw(point(px(0.), px(0.)), size(px(200.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });

        cx.read(|cx| {
            assert!(
                !far.is_asset_cached(cx),
                "image 300px past content mask must not start decoding"
            );
            assert!(
                near.is_asset_cached(cx),
                "image 120px past content mask (inside 200px prefetch margin) should start decoding"
            );
            assert!(
                !collapsed.is_asset_cached(cx),
                "image inside 0-height overflow_hidden clip must not start decoding"
            );
        });
    }

    #[gpui::test]
    fn max_decode_side_downscales_static_image_without_affecting_full_res(cx: &mut TestAppContext) {
        let large = encoded_png(400, 200, 12);
        let small = encoded_png(64, 32, 13);
        let renderer = cx.read(|cx| cx.svg_renderer());

        let scaled = large
            .to_image_data_max_side(renderer.clone(), Some((100, false)))
            .expect("decode scaled");
        assert_eq!(scaled.size(0), size(crate::DevicePixels(100), crate::DevicePixels(50)));
        assert_eq!(scaled.max_decode(), Some((100, false)));

        let cover_scaled = large
            .to_image_data_max_side(renderer.clone(), Some((100, true)))
            .expect("decode cover scaled");
        assert_eq!(
            cover_scaled.size(0),
            size(crate::DevicePixels(200), crate::DevicePixels(100))
        );

        let full = large
            .to_image_data(renderer.clone())
            .expect("decode full");
        assert_eq!(full.size(0), size(crate::DevicePixels(400), crate::DevicePixels(200)));
        assert_eq!(full.max_decode(), None);

        let untouched = small
            .to_image_data_max_side(renderer, Some((100, false)))
            .expect("decode small");
        assert_eq!(
            untouched.size(0),
            size(crate::DevicePixels(64), crate::DevicePixels(32))
        );
    }

    #[gpui::test]
    fn thinned_empty_image_reuses_scaled_cache_without_poisoning_full_decoder(
        cx: &mut TestAppContext,
    ) {
        struct ImgView {
            image: Arc<Image>,
            max_side: Option<u32>,
        }
        impl crate::Render for ImgView {
            fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
                let mut el = img(self.image.clone()).w(px(120.)).h(px(60.));
                if let Some(max_side) = self.max_side {
                    el = el.max_decode_side(max_side);
                }
                el
            }
        }

        use crate::AppContext as _;
        let full = encoded_png(120, 60, 77);
        let thin = Arc::new(Image {
            format: full.format,
            bytes: Vec::new(),
            id: full.id,
        });
        let scaled_view = cx.new(|_| ImgView {
            image: full.clone(),
            max_side: Some(64),
        });
        let thin_view = cx.new(|_| ImgView {
            image: thin.clone(),
            max_side: None,
        });
        let window = cx.add_empty_window();

        // First decode via ScaledImageDecoder (chat thumbnail path: `max_decode_side`).
        window.draw(point(px(0.), px(0.)), size(px(200.), px(200.)), |_, _| {
            scaled_view.clone().into_any_element()
        });
        window.run_until_parked();

        // Drawing the thinned empty-byte copy without max_decode (lightbox fallback path)
        // must reuse the cached scaled RenderImage and must NOT insert a failed ImageDecoder entry.
        window.draw(point(px(0.), px(0.)), size(px(200.), px(200.)), |_, _| {
            thin_view.clone().into_any_element()
        });
        window.run_until_parked();
        window.read(|cx| {
            assert!(
                !cx.is_asset_present::<AssetLogger<ImageDecoder>>(&full),
                "thinned empty-byte image must never poison ImageDecoder with a cached error"
            );
            assert!(
                cx.is_asset_present::<AssetLogger<ScaledImageDecoder>>(&ScaledImage {
                    image: full.clone(),
                    max_side: 64,
                    cover: false,
                }),
                "scaled decoded asset must remain cached for thinned stand-in reuse"
            );
        });
    }
}
