//! User-selected application artwork. This preference is local to the active profile.
use crate::storage;
use gpui::{Image, ImageFormat};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    sync::Arc,
};

/// App artwork supplied with Cortex; the legacy Original option remains available.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IconSet {
    #[default]
    Cortex,
    Original,
    Custom,
    Preset(u8),
}

const PRESETS: &[(&str, &str, &[u8])] = &[
    (
        "01_classic_gradient",
        "Classic Gradient",
        include_bytes!("../assets/branding/cortex/presets/01_classic_gradient.png"),
    ),
    (
        "02_monochrome",
        "Monochrome",
        include_bytes!("../assets/branding/cortex/presets/02_monochrome.png"),
    ),
    (
        "03_radial_burst",
        "Radial Burst",
        include_bytes!("../assets/branding/cortex/presets/03_radial_burst.png"),
    ),
    (
        "06_holographic",
        "Holographic",
        include_bytes!("../assets/branding/cortex/presets/06_holographic.png"),
    ),
    (
        "13_pastel_abstract",
        "Pastel Abstract",
        include_bytes!("../assets/branding/cortex/presets/13_pastel_abstract.png"),
    ),
    (
        "14_neon_gaming",
        "Neon Gaming",
        include_bytes!("../assets/branding/cortex/presets/14_neon_gaming.png"),
    ),
    (
        "15_emerald_circuit",
        "Emerald Circuit",
        include_bytes!("../assets/branding/cortex/presets/15_emerald_circuit.png"),
    ),
    (
        "16_psychedelic_waves",
        "Psychedelic Waves",
        include_bytes!("../assets/branding/cortex/presets/16_psychedelic_waves.png"),
    ),
    (
        "19_glossy_blue",
        "Glossy Blue",
        include_bytes!("../assets/branding/cortex/presets/19_glossy_blue.png"),
    ),
    (
        "20_blue_constellations",
        "Blue Constellations",
        include_bytes!("../assets/branding/cortex/presets/20_blue_constellations.png"),
    ),
    (
        "23_retro_rainbow_light",
        "Retro Rainbow Light",
        include_bytes!("../assets/branding/cortex/presets/23_retro_rainbow_light.png"),
    ),
    (
        "24_tropical_sunset",
        "Tropical Sunset",
        include_bytes!("../assets/branding/cortex/presets/24_tropical_sunset.png"),
    ),
    (
        "25_frosted_ice",
        "Frosted Ice",
        include_bytes!("../assets/branding/cortex/presets/25_frosted_ice.png"),
    ),
    (
        "26_red_carbon_fiber",
        "Red Carbon Fiber",
        include_bytes!("../assets/branding/cortex/presets/26_red_carbon_fiber.png"),
    ),
    (
        "27_orange_sherbet",
        "Orange Sherbet",
        include_bytes!("../assets/branding/cortex/presets/27_orange_sherbet.png"),
    ),
    (
        "31_indigo_ocean_waves",
        "Indigo Ocean Waves",
        include_bytes!("../assets/branding/cortex/presets/31_indigo_ocean_waves.png"),
    ),
    (
        "32_yellow_comic",
        "Yellow Comic",
        include_bytes!("../assets/branding/cortex/presets/32_yellow_comic.png"),
    ),
    (
        "33_brushed_gold",
        "Brushed Gold",
        include_bytes!("../assets/branding/cortex/presets/33_brushed_gold.png"),
    ),
    (
        "34_liquid_chrome",
        "Liquid Chrome",
        include_bytes!("../assets/branding/cortex/presets/34_liquid_chrome.png"),
    ),
    (
        "37_pixel_arcade",
        "Pixel Arcade",
        include_bytes!("../assets/branding/cortex/presets/37_pixel_arcade.png"),
    ),
    (
        "38_glitch_scanlines",
        "Glitch Scanlines",
        include_bytes!("../assets/branding/cortex/presets/38_glitch_scanlines.png"),
    ),
    (
        "39_kraft_sketch",
        "Kraft Sketch",
        include_bytes!("../assets/branding/cortex/presets/39_kraft_sketch.png"),
    ),
    (
        "40_mint_candy",
        "Mint Candy",
        include_bytes!("../assets/branding/cortex/presets/40_mint_candy.png"),
    ),
    (
        "41_watercolor_ocean",
        "Watercolor Ocean",
        include_bytes!("../assets/branding/cortex/presets/41_watercolor_ocean.png"),
    ),
    (
        "42_neon_graffiti",
        "Neon Graffiti",
        include_bytes!("../assets/branding/cortex/presets/42_neon_graffiti.png"),
    ),
    (
        "43_crescent_moon",
        "Crescent Moon",
        include_bytes!("../assets/branding/cortex/presets/43_crescent_moon.png"),
    ),
    (
        "44_autumn_maple",
        "Autumn Maple",
        include_bytes!("../assets/branding/cortex/presets/44_autumn_maple.png"),
    ),
    (
        "47_racing_checkerboard",
        "Racing Checkerboard",
        include_bytes!("../assets/branding/cortex/presets/47_racing_checkerboard.png"),
    ),
    (
        "48_metallic_oil_slick",
        "Metallic Oil Slick",
        include_bytes!("../assets/branding/cortex/presets/48_metallic_oil_slick.png"),
    ),
];

pub fn options() -> Vec<(IconSet, &'static str)> {
    let mut options = vec![(IconSet::Cortex, "Classic Gradient")];
    options.extend(
        PRESETS
            .iter()
            .enumerate()
            .skip(1)
            .map(|(i, entry)| (IconSet::Preset(i as u8), entry.1)),
    );
    options.push((IconSet::Original, "Original (legacy)"));
    options.push((IconSet::Custom, "Custom"));
    options
}

impl IconSet {
    pub fn from_name(name: Option<&str>) -> Self {
        match name {
            Some("original") => Self::Original,
            Some("custom") => Self::Custom,
            Some(key) => PRESETS
                .iter()
                .position(|entry| entry.0 == key)
                .filter(|i| *i > 0)
                .map(|i| Self::Preset(i as u8))
                .unwrap_or_default(),
            None => Self::Cortex,
        }
    }
    fn artwork(self) -> Self {
        match self {
            Self::Custom | Self::Preset(_) => Self::Cortex,
            set => set,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Cortex => "cortex",
            Self::Original => "original",
            Self::Custom => "custom",
            Self::Preset(i) => PRESETS.get(i as usize).map_or("cortex", |entry| entry.0),
        }
    }
}

fn preset_bytes(i: u8) -> &'static [u8] {
    PRESETS.get(i as usize).unwrap_or(&PRESETS[0]).2
}

pub fn selected() -> IconSet {
    IconSet::from_name(
        storage::get("appearance.icon_set")
            .as_ref()
            .and_then(|v| v.as_str()),
    )
}
pub fn select(set: IconSet) {
    storage::set("appearance.icon_set", serde_json::json!(set.name()));
}
pub fn home_path() -> &'static str {
    match selected() {
        IconSet::Cortex | IconSet::Custom | IconSet::Preset(_) => {
            "branding/cortex/ui/rail_home.svg"
        }
        IconSet::Original => "icons/home.svg",
    }
}
pub fn preview(set: IconSet) -> Arc<Image> {
    thread_local! {
        static ICON_IMAGES: RefCell<std::collections::HashMap<IconSet, Arc<Image>>> = RefCell::new(std::collections::HashMap::new());
    }
    if set == IconSet::Custom {
        if let Some(picture) = custom_picture() {
            return picture;
        }
    }
    ICON_IMAGES.with_borrow_mut(|cache| {
        cache
            .entry(set)
            .or_insert_with(|| {
                let bytes: &[u8] = match set {
                    IconSet::Cortex | IconSet::Custom => {
                        include_bytes!("../assets/branding/cortex/app/cortex_64.png")
                    }
                    IconSet::Original => {
                        include_bytes!("../assets/branding/original/app/app_32.png")
                    }
                    IconSet::Preset(i) => preset_bytes(i),
                };
                let preview = if matches!(set, IconSet::Preset(_)) {
                    let thumbnail = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
                        .ok()
                        .map(|image| image.thumbnail(64, 64));
                    let mut encoded = std::io::Cursor::new(Vec::new());
                    thumbnail
                        .filter(|image| image.write_to(&mut encoded, image::ImageFormat::Png).is_ok())
                        .map_or_else(|| bytes.to_vec(), |_| encoded.into_inner())
                } else {
                    bytes.to_vec()
                };
                Arc::new(Image::from_bytes(ImageFormat::Png, preview))
            })
            .clone()
    })
}
/// The longest side of the kept copy of a custom picture; the Home button draws it 40px wide.
const CUSTOM_SIDE: u32 = 256;

thread_local! {
    /// The kept copy, once it was looked for.
    static CUSTOM: RefCell<Option<Option<Arc<Image>>>> = const { RefCell::new(None) };
}

fn custom_path() -> Option<PathBuf> {
    storage::data_dir().map(|dir| dir.join("custom_icon.png"))
}

/// The kept copy of the custom picture; `None` when there is none or it cannot be read.
pub fn custom_picture() -> Option<Arc<Image>> {
    CUSTOM.with_borrow_mut(|kept| {
        kept.get_or_insert_with(|| read_picture(&custom_path()?))
            .clone()
    })
}

/// The picture on the Home button in place of its glyph (`home_path`).
pub fn home_picture() -> Option<Arc<Image>> {
    match selected() {
        IconSet::Original | IconSet::Cortex => None,
        set => Some(preview(set)),
    }
}

/// Keeps a copy of the picture at `source` as the custom one. Decodes: off the UI thread, with `custom_kept` after.
pub fn keep_custom(source: &Path) -> bool {
    custom_path().is_some_and(|path| keep_picture(source, &path).is_some())
}

/// A new custom picture was kept: it is read again and worn.
pub fn custom_kept() {
    CUSTOM.with_borrow_mut(|kept| *kept = None);
    select(IconSet::Custom);
}

fn read_picture(path: &Path) -> Option<Arc<Image>> {
    let bytes = std::fs::read(path).ok()?;
    image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).ok()?;
    Some(Arc::new(Image::from_bytes(ImageFormat::Png, bytes)))
}

/// Writes the square middle of the picture at `source`, no larger than `CUSTOM_SIDE`, to `path`.
fn keep_picture(source: &Path, path: &Path) -> Option<()> {
    use image::ImageDecoder as _;
    let mut decoder = image::ImageReader::open(source)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder.orientation().ok();
    let mut picture = image::DynamicImage::from_decoder(decoder).ok()?;
    if let Some(orientation) = orientation {
        picture.apply_orientation(orientation);
    }
    let side = picture.width().min(picture.height());
    let mut square = picture.crop_imm(
        (picture.width() - side) / 2,
        (picture.height() - side) / 2,
        side,
        side,
    );
    if side > CUSTOM_SIDE {
        square = square.resize_exact(
            CUSTOM_SIDE,
            CUSTOM_SIDE,
            image::imageops::FilterType::Lanczos3,
        );
    }
    let mut png = std::io::Cursor::new(Vec::new());
    square
        .into_rgba8()
        .write_to(&mut png, image::ImageFormat::Png)
        .ok()?;
    std::fs::create_dir_all(path.parent()?).ok()?;
    // The old picture stays whole until the new one is.
    let part = path.with_extension("part");
    std::fs::write(&part, png.into_inner()).ok()?;
    std::fs::rename(&part, path).ok()
}

pub fn login_logo() -> Arc<Image> {
    Arc::new(Image::from_bytes(
        ImageFormat::Svg,
        include_bytes!("../assets/branding/cortex/login/mark_and_wordmark.svg").to_vec(),
    ))
}
pub fn qr_logo() -> Arc<Image> {
    Arc::new(Image::from_bytes(
        ImageFormat::Png,
        include_bytes!("../assets/branding/cortex/app/cortex_64.png").to_vec(),
    ))
}

fn premultiplied(image: image::RgbaImage) -> Vec<u8> {
    let mut bytes = image.into_raw();
    for pixel in bytes.as_chunks_mut::<4>().0 {
        for channel in 0..3 {
            pixel[channel] = ((pixel[channel] as u16 * pixel[3] as u16 + 127) / 255) as u8;
        }
    }
    bytes
}

/// Isolate an existing ICO frame before decoding, preserving its optical size and AND mask.
fn ico_frame(bytes: &[u8], size: u32) -> Option<Vec<u8>> {
    if bytes.get(..4)? != [0, 0, 1, 0] {
        return None;
    }
    let count = u16::from_le_bytes(bytes.get(4..6)?.try_into().ok()?) as usize;
    for i in 0..count {
        let entry = bytes.get(6 + i * 16..22 + i * 16)?;
        let width = if entry[0] == 0 {
            256
        } else {
            u32::from(entry[0])
        };
        let height = if entry[1] == 0 {
            256
        } else {
            u32::from(entry[1])
        };
        if width != size || height != size {
            continue;
        }
        let length = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
        let offset = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
        let data = bytes.get(offset..offset.checked_add(length)?)?;
        let mut single = vec![0, 0, 1, 0, 1, 0];
        single.extend_from_slice(entry);
        single[18..22].copy_from_slice(&22u32.to_le_bytes());
        single.extend_from_slice(data);
        return Some(single);
    }
    None
}

fn selected_raster(set: IconSet, size: u32) -> Option<image::RgbaImage> {
    let picture = match set {
        IconSet::Preset(i) => {
            image::load_from_memory_with_format(preset_bytes(i), image::ImageFormat::Png).ok()?
        }
        IconSet::Custom => image::open(custom_path()?).ok()?,
        _ => return None,
    };
    Some(
        picture
            .resize_exact(size, size, image::imageops::FilterType::Lanczos3)
            .into_rgba8(),
    )
}

pub fn app_pixels(set: IconSet, size: u32) -> Option<Vec<u8>> {
    if let Some(picture) = selected_raster(set, size) {
        return Some(premultiplied(picture));
    }
    let root = crate::find_assets()?;
    let file = match set {
        IconSet::Original => "original/app/app.ico",
        _ => "cortex/app/cortex.ico",
    };
    decode_icon(&root.join("branding").join(file), size)
}
fn decode_icon(path: &Path, size: u32) -> Option<Vec<u8>> {
    let bytes = std::fs::read(path).ok()?;
    let frame = ico_frame(&bytes, size)?;
    let image = image::load_from_memory_with_format(&frame, image::ImageFormat::Ico)
        .ok()?
        .into_rgba8();
    Some(premultiplied(image))
}
#[cfg(feature = "capture")]
pub fn badge_pixels(set: IconSet, index: usize) -> Option<Vec<u8>> {
    badge_at(&crate::find_assets()?, set, index)
}

pub fn tray_pixels(set: IconSet, icon: crate::tray::Icon, size: u32) -> Option<(u32, Vec<u8>)> {
    tray_at(&crate::find_assets()?, set, icon, size)
}
/// The tray icon as straight (not premultiplied) RGBA, for a tray that takes plain pixels.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn tray_rgba(set: IconSet, icon: crate::tray::Icon, size: u32) -> Option<(u32, Vec<u8>)> {
    let image = tray_image(&crate::find_assets()?, set, icon, size)?;
    Some((image.width(), image.into_raw()))
}
fn tray_at(
    root: &Path,
    set: IconSet,
    icon: crate::tray::Icon,
    size: u32,
) -> Option<(u32, Vec<u8>)> {
    let image = tray_image(root, set, icon, size)?;
    Some((image.width(), premultiplied(image)))
}
fn tray_image(
    root: &Path,
    set: IconSet,
    icon: crate::tray::Icon,
    size: u32,
) -> Option<image::RgbaImage> {
    // Voice state uses the call indicator rather than an application-logo badge (desktop core systemtray/win32).
    let set = match icon {
        crate::tray::Icon::Default | crate::tray::Icon::Unread => set,
        _ => IconSet::Original,
    };
    // Native optical sizes supplied in both packs, matching the pinned Windows resources.
    let variants = [
        (16, ""),
        (20, "@1.25x"),
        (21, "@1.33x"),
        (22, "@1.4x"),
        (24, "@1.5x"),
        (29, "@1.8x"),
        (32, "@2x"),
        (40, "@2.5x"),
        (48, "@3x"),
        (64, "@4x"),
        (80, "@5x"),
    ];
    let (size, suffix) = variants
        .iter()
        .copied()
        .find(|(width, _)| *width >= size)
        .unwrap_or((80, "@5x"));
    if let Some(mut picture) = selected_raster(set, size) {
        if icon == crate::tray::Icon::Unread {
            // Small unread indicator, preserving the recognizable picture beneath it.
            let radius = (size as f32 * 0.20).round().max(2.) as i32;
            let center = size as i32 - radius - 1;
            for y in 0..size {
                for x in 0..size {
                    let d = (x as i32 - center).pow(2) + (y as i32 - center).pow(2);
                    if d <= radius.pow(2) {
                        let color = if d <= (radius - 1).pow(2) {
                            [237, 66, 69, 255]
                        } else {
                            [32, 33, 38, 255]
                        };
                        picture.put_pixel(x, y, image::Rgba(color));
                    }
                }
            }
        }
        return Some(picture);
    }
    let path = root.join(format!(
        "branding/{}/systemtray/win32/{}{}.png",
        set.artwork().name(),
        icon.file(),
        suffix
    ));
    let image = image::open(path).ok()?.into_rgba8();
    (image.dimensions() == (size, size)).then_some(image)
}
/// The taskbar's count badge. Both icon sets show the official client's badges (`images/badges` of desktop core):
/// the set chooses the app's own icon, and a count drawn in another weight and size reads as another program's.
#[cfg(any(test, feature = "capture"))]
fn badge_at(root: &Path, _set: IconSet, index: usize) -> Option<Vec<u8>> {
    if index >= 11 {
        return None;
    }
    decode_icon(
        &root.join(format!("branding/original/badges/badge-{}.ico", index + 1)),
        16,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn voice_indicators_keep_their_native_artwork_without_replacing_app_branding() {
        use crate::tray::Icon::*;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        for (width, suffix) in [
            (16, ""),
            (20, "@1.25x"),
            (21, "@1.33x"),
            (22, "@1.4x"),
            (24, "@1.5x"),
            (29, "@1.8x"),
            (32, "@2x"),
            (40, "@2.5x"),
            (48, "@3x"),
            (64, "@4x"),
            (80, "@5x"),
        ] {
            for icon in [Connected, Speaking, Muted, Deafened] {
                let reference = image::open(root.join(format!(
                    "branding/original/systemtray/win32/{}{suffix}.png",
                    icon.file()
                )))
                .unwrap()
                .into_rgba8();
                let expected = (width, premultiplied(reference));
                for set in [IconSet::Cortex, IconSet::Original] {
                    assert_eq!(tray_at(&root, set, icon, width).unwrap(), expected);
                }
            }
            for icon in [Default, Unread] {
                assert_ne!(
                    tray_at(&root, IconSet::Cortex, icon, width),
                    tray_at(&root, IconSet::Original, icon, width),
                );
            }
        }
        assert_ne!(
            tray_at(&root, IconSet::Cortex, Connected, 16),
            tray_at(&root, IconSet::Cortex, Speaking, 16),
        );
    }

    #[test]
    fn both_tray_sets_supply_all_states_at_each_optical_size() {
        use crate::tray::Icon::*;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        for set in [IconSet::Cortex, IconSet::Original] {
            for icon in [Default, Unread, Connected, Speaking, Muted, Deafened] {
                for width in [16, 20, 21, 22, 24, 29, 32, 40, 48, 64, 80] {
                    let (size, pixels) = tray_at(&root, set, icon, width).unwrap();
                    assert_eq!(size, width);
                    assert_eq!(pixels.len(), (size * size * 4) as usize);
                    assert!(pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0));
                }
            }
        }
    }
    #[test]
    fn unset_or_unknown_icon_choice_defaults_to_cortex() {
        assert_eq!(IconSet::from_name(None), IconSet::Cortex);
        assert_eq!(IconSet::from_name(Some("future")), IconSet::Cortex);
        for set in [IconSet::Cortex, IconSet::Original, IconSet::Custom] {
            assert_eq!(IconSet::from_name(Some(set.name())), set);
        }
    }
    #[test]
    fn both_icon_sets_show_the_official_badges_at_their_native_size() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        for set in [IconSet::Cortex, IconSet::Original] {
            for index in 0..11 {
                let pixels = badge_at(&root, set, index).expect("valid native ICO frame");
                assert_eq!(pixels.len(), 16 * 16 * 4);
                // The original 16px BMP frames retain white at alpha 1 in the corner: both sets give those frames.
                assert_eq!(pixels[3], 1);
                assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
                assert!(
                    pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|p| p[..3].iter().all(|v| *v <= p[3]))
                );
            }
        }
        assert_eq!(
            badge_at(&root, IconSet::Cortex, 0),
            badge_at(&root, IconSet::Original, 0)
        );
        assert!(ico_frame(&[0, 0, 1, 0, 255, 255], 16).is_none());
    }

    #[test]
    fn a_custom_picture_is_kept_small_and_square_and_a_bad_file_falls_back() {
        let dir = std::env::temp_dir().join(format!("cortex-branding-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (source, kept) = (dir.join("picture.png"), dir.join("kept/custom_icon.png"));
        // Red with a blue band on both ends: the middle square is all red.
        image::RgbaImage::from_fn(900, 600, |x, _| {
            image::Rgba(if (150..750).contains(&x) {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            })
        })
        .save(&source)
        .unwrap();
        assert!(read_picture(&kept).is_none(), "nothing is kept yet");
        keep_picture(&source, &kept).unwrap();
        assert!(read_picture(&kept).is_some());
        let copy = image::open(&kept).unwrap().into_rgba8();
        assert_eq!(copy.dimensions(), (CUSTOM_SIDE, CUSTOM_SIDE));
        assert!(copy.pixels().all(|pixel| pixel.0 == [255, 0, 0, 255]));

        // A file that is no picture leaves the kept one alone.
        std::fs::write(&source, b"not a picture").unwrap();
        assert!(keep_picture(&source, &kept).is_none());
        assert!(read_picture(&kept).is_some());

        // A small picture is not enlarged.
        image::RgbaImage::new(20, 10).save(&source).unwrap();
        keep_picture(&source, &kept).unwrap();
        assert_eq!(image::image_dimensions(&kept).unwrap(), (10, 10));

        std::fs::write(&kept, b"broken").unwrap();
        assert!(read_picture(&kept).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_supplied_preset_has_a_unique_name_and_valid_pixels() {
        use crate::tray::Icon::*;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let options = options();
        assert_eq!(options.len(), 31);
        for (set, _) in options {
            assert_eq!(IconSet::from_name(Some(set.name())), set);
            if let IconSet::Preset(_) = set {
                for width in [16, 32, 64, 80] {
                    let pixels = selected_raster(set, width).unwrap();
                    assert_eq!(pixels.dimensions(), (width, width));
                    assert_ne!(
                        tray_at(&root, set, Default, width),
                        tray_at(&root, set, Unread, width)
                    );
                    assert_eq!(
                        tray_at(&root, set, Connected, width),
                        tray_at(&root, IconSet::Original, Connected, width)
                    );
                }
            }
        }
    }

    #[test]
    fn a_missing_custom_picture_falls_back_to_cortex() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        if selected_raster(IconSet::Custom, 32).is_none() {
            for icon in [crate::tray::Icon::Default, crate::tray::Icon::Unread] {
                assert_eq!(
                    tray_at(&root, IconSet::Custom, icon, 32),
                    tray_at(&root, IconSet::Cortex, icon, 32)
                );
            }
        }
    }
}
