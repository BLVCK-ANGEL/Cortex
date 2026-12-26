use std::sync::OnceLock;

use anyhow::Context;
use gpui_util::ResultExt;
use windows::{
    UI::{
        Color,
        ViewManagement::{UIColorType, UISettings},
    },
    Win32::{
        Foundation::*, Graphics::Dwm::*, System::LibraryLoader::LoadLibraryA,
        UI::WindowsAndMessaging::*,
    },
    core::{BOOL, PCSTR},
};

use crate::*;
use gpui::*;

pub(crate) trait HiLoWord {
    fn hiword(&self) -> u16;
    fn loword(&self) -> u16;
    fn signed_hiword(&self) -> i16;
    fn signed_loword(&self) -> i16;
}

impl HiLoWord for WPARAM {
    fn hiword(&self) -> u16 {
        ((self.0 >> 16) & 0xFFFF) as u16
    }

    fn loword(&self) -> u16 {
        (self.0 & 0xFFFF) as u16
    }

    fn signed_hiword(&self) -> i16 {
        ((self.0 >> 16) & 0xFFFF) as i16
    }

    fn signed_loword(&self) -> i16 {
        (self.0 & 0xFFFF) as i16
    }
}

impl HiLoWord for LPARAM {
    fn hiword(&self) -> u16 {
        ((self.0 >> 16) & 0xFFFF) as u16
    }

    fn loword(&self) -> u16 {
        (self.0 & 0xFFFF) as u16
    }

    fn signed_hiword(&self) -> i16 {
        ((self.0 >> 16) & 0xFFFF) as i16
    }

    fn signed_loword(&self) -> i16 {
        (self.0 & 0xFFFF) as i16
    }
}

pub(crate) unsafe fn get_window_long(hwnd: HWND, nindex: WINDOW_LONG_PTR_INDEX) -> isize {
    #[cfg(target_pointer_width = "64")]
    unsafe {
        GetWindowLongPtrW(hwnd, nindex)
    }
    #[cfg(target_pointer_width = "32")]
    unsafe {
        GetWindowLongW(hwnd, nindex) as isize
    }
}

pub(crate) unsafe fn set_window_long(
    hwnd: HWND,
    nindex: WINDOW_LONG_PTR_INDEX,
    dwnewlong: isize,
) -> isize {
    #[cfg(target_pointer_width = "64")]
    unsafe {
        SetWindowLongPtrW(hwnd, nindex, dwnewlong)
    }
    #[cfg(target_pointer_width = "32")]
    unsafe {
        SetWindowLongW(hwnd, nindex, dwnewlong as i32) as isize
    }
}

pub(crate) fn windows_credentials_target_name(url: &str) -> String {
    format!("zed:url={}", url)
}

/// One of Chromium's panning cursors, which Blink shows during middle-button autoscroll and which Chromium loads on
/// Windows from its own resources (`ui/resources/cursors/pan_*.cur`), copied here pixel for pixel: 32 x 32, hot spot
/// at 16,16, rows top first, `.` transparent and any other symbol the `palette` entry (ARGB, straight alpha) at that
/// symbol's place in `PAN_SYMBOLS`.
struct PanCursor {
    palette: &'static [u32],
    rows: [&'static str; 32],
}

const PAN_SYMBOLS: &str = "#ABCDEFGHIJKLMNOPQRSTUVWXYZ";

/// The cursor as `CreateIconFromResourceEx` reads a cursor resource: the hot spot, then a 32-bit DIB whose height
/// counts the colour image and the AND mask, both bottom row first.
fn pan_cursor_resource(cursor: &PanCursor) -> Vec<u8> {
    const SIZE: u32 = 32;
    let mut bytes = Vec::with_capacity(4 + 40 + 4 * 32 * 32 + 4 * 32);
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    for field in [40, SIZE, SIZE * 2] {
        bytes.extend_from_slice(&field.to_le_bytes());
    }
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&32u16.to_le_bytes());
    for field in [0u32, 4 * SIZE * SIZE + 4 * SIZE, 0, 0, 0, 0] {
        bytes.extend_from_slice(&field.to_le_bytes());
    }
    for row in cursor.rows.iter().rev() {
        for symbol in row.chars() {
            let argb = PAN_SYMBOLS
                .find(symbol)
                .and_then(|index| cursor.palette.get(index))
                .copied()
                .unwrap_or(0);
            let [a, r, g, b] = argb.to_be_bytes();
            bytes.extend_from_slice(&[b, g, r, a]);
        }
    }
    for row in cursor.rows.iter().rev() {
        let mut mask = 0u32;
        for (column, symbol) in row.chars().enumerate() {
            if symbol == '.' {
                mask |= 1 << (31 - column);
            }
        }
        bytes.extend_from_slice(&mask.to_be_bytes());
    }
    bytes
}

fn load_pan_cursor(lock: &OnceLock<SafeCursor>, cursor: &PanCursor) -> Option<HCURSOR> {
    Some(
        *(*lock.get_or_init(|| {
            // Version 0x00030000 is the one every resource since Windows 3 uses; 0 x 0 with LR_DEFAULTSIZE takes the
            // system cursor size, as Chromium's `LoadCursor` of the same resource does.
            let resource = pan_cursor_resource(cursor);
            HCURSOR(
                unsafe {
                    CreateIconFromResourceEx(&resource, false, 0x0003_0000, 0, 0, LR_DEFAULTSIZE)
                }
                .log_err()
                .unwrap_or_default()
                .0,
            )
            .into()
        })),
    )
}

pub(crate) fn load_cursor(style: CursorStyle) -> Option<HCURSOR> {
    static PAN: [OnceLock<SafeCursor>; 11] = [const { OnceLock::new() }; 11];
    let pan = match style {
        CursorStyle::PanMiddle => Some((0, &PAN_MIDDLE)),
        CursorStyle::PanMiddleVertical => Some((1, &PAN_MIDDLE_VERTICAL)),
        CursorStyle::PanMiddleHorizontal => Some((2, &PAN_MIDDLE_HORIZONTAL)),
        CursorStyle::PanNorth => Some((3, &PAN_NORTH)),
        CursorStyle::PanSouth => Some((4, &PAN_SOUTH)),
        CursorStyle::PanEast => Some((5, &PAN_EAST)),
        CursorStyle::PanWest => Some((6, &PAN_WEST)),
        CursorStyle::PanNorthEast => Some((7, &PAN_NORTH_EAST)),
        CursorStyle::PanNorthWest => Some((8, &PAN_NORTH_WEST)),
        CursorStyle::PanSouthEast => Some((9, &PAN_SOUTH_EAST)),
        CursorStyle::PanSouthWest => Some((10, &PAN_SOUTH_WEST)),
        _ => None,
    };
    if let Some((index, cursor)) = pan {
        return load_pan_cursor(&PAN[index], cursor);
    }
    static ARROW: OnceLock<SafeCursor> = OnceLock::new();
    static IBEAM: OnceLock<SafeCursor> = OnceLock::new();
    static CROSS: OnceLock<SafeCursor> = OnceLock::new();
    static HAND: OnceLock<SafeCursor> = OnceLock::new();
    static SIZEWE: OnceLock<SafeCursor> = OnceLock::new();
    static SIZENS: OnceLock<SafeCursor> = OnceLock::new();
    static SIZENWSE: OnceLock<SafeCursor> = OnceLock::new();
    static SIZENESW: OnceLock<SafeCursor> = OnceLock::new();
    static NO: OnceLock<SafeCursor> = OnceLock::new();
    let (lock, name) = match style {
        CursorStyle::IBeam | CursorStyle::IBeamCursorForVerticalLayout => (&IBEAM, IDC_IBEAM),
        CursorStyle::Crosshair => (&CROSS, IDC_CROSS),
        CursorStyle::PointingHand | CursorStyle::DragLink => (&HAND, IDC_HAND),
        CursorStyle::ResizeLeft
        | CursorStyle::ResizeRight
        | CursorStyle::ResizeLeftRight
        | CursorStyle::ResizeColumn => (&SIZEWE, IDC_SIZEWE),
        CursorStyle::ResizeUp
        | CursorStyle::ResizeDown
        | CursorStyle::ResizeUpDown
        | CursorStyle::ResizeRow => (&SIZENS, IDC_SIZENS),
        CursorStyle::ResizeUpLeftDownRight => (&SIZENWSE, IDC_SIZENWSE),
        CursorStyle::ResizeUpRightDownLeft => (&SIZENESW, IDC_SIZENESW),
        CursorStyle::OperationNotAllowed => (&NO, IDC_NO),
        _ => (&ARROW, IDC_ARROW),
    };
    Some(
        *(*lock.get_or_init(|| {
            HCURSOR(
                unsafe { LoadImageW(None, name, IMAGE_CURSOR, 0, 0, LR_DEFAULTSIZE | LR_SHARED) }
                    .log_err()
                    .unwrap_or_default()
                    .0,
            )
            .into()
        })),
    )
}

/// This function is used to configure the dark mode for the window built-in title bar.
pub(crate) fn configure_dwm_dark_mode(hwnd: HWND, appearance: WindowAppearance) {
    let dark_mode_enabled: BOOL = match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => true.into(),
        WindowAppearance::Light | WindowAppearance::VibrantLight => false.into(),
    };
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_mode_enabled as *const _ as _,
            std::mem::size_of::<BOOL>() as u32,
        )
        .log_err();
    }
}

#[inline]
pub(crate) fn logical_point(x: f32, y: f32, scale_factor: f32) -> Point<Pixels> {
    Point {
        x: px(x / scale_factor),
        y: px(y / scale_factor),
    }
}

// https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/apply-windows-themes
#[inline]
pub(crate) fn system_appearance() -> Result<WindowAppearance> {
    let ui_settings = UISettings::new()?;
    let foreground_color = ui_settings.GetColorValue(UIColorType::Foreground)?;
    // If the foreground is light, then is_color_light will evaluate to true,
    // meaning Dark mode is enabled.
    if is_color_light(&foreground_color) {
        Ok(WindowAppearance::Dark)
    } else {
        Ok(WindowAppearance::Light)
    }
}

#[inline(always)]
fn is_color_light(color: &Color) -> bool {
    ((5 * color.G as u32) + (2 * color.R as u32) + color.B as u32) > (8 * 128)
}

pub(crate) fn with_dll_library<R, F>(dll_name: PCSTR, f: F) -> Result<R>
where
    F: FnOnce(HMODULE) -> Result<R>,
{
    let library = unsafe {
        LoadLibraryA(dll_name).with_context(|| format!("Loading dll: {}", dll_name.display()))?
    };
    let result = f(library);
    unsafe {
        FreeLibrary(library)
            .with_context(|| format!("Freeing dll: {}", dll_name.display()))
            .log_err();
    }
    result
}

/// `pan_middle.cur`.
const PAN_MIDDLE: PanCursor = PanCursor {
    palette: &[
        0x02808080, 0x6d6e6e6e, 0xd54b4b4b, 0xfa212121, 0xff050505, 0x93656565, 0xff848484,
        0xffdcdcdc, 0xfffbfbfb, 0xffffffff, 0x10808080, 0xec383838, 0xffc2c2c2, 0xff000003,
        0xffededed, 0xff000000, 0xff464646,
    ],
    rows: [
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "...........#ABCDDCBA#...........",
        "..........EDFGHIIHGFDE..........",
        "........JKFHIIIIIIIIHFKJ........",
        ".......JCLIIIIIMMIIIIILCJ.......",
        ".......KLIIIIIMMMMIIIIILK.......",
        "......EFIIIIIMMMMMMIIIIIFE......",
        ".....#DHIIIIIIIIIIIIIIIIHD#.....",
        ".....AFIIIIIIIIIIIIIIIIIIFA.....",
        ".....BGIIIMIINIIIIIIIMIIIGB.....",
        ".....CHIIMMIIIIOOIIIIMMIIHC.....",
        ".....DIIMMMIIIOOOOIIIMMMIID.....",
        ".....DIIMMMIIIOOOOIIIMMMIID.....",
        ".....CHIIMMIIIIOOIIIIMMIIHC.....",
        ".....BGIIIMIIIIIIIIIIMIIIGB.....",
        ".....AFIIIIIIIIIIIIIIIIIIFA.....",
        ".....#DHIIIIIIIIIIIIIIIIHD#.....",
        "......EFIIIIIMMMMMMIIIIIFE......",
        ".......PLIIIIIMMMMIIIIILK.......",
        ".......JCLIIIIIMMIIIIILCJ.......",
        "........JKFHIIIIIIIIHFKJ........",
        "..........EDFGHIIHGFDE..........",
        "...........#ABCDDCBA#...........",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
    ],
};
/// `pan_middle_vertical.cur`.
const PAN_MIDDLE_VERTICAL: PanCursor = PanCursor {
    palette: &[
        0x02808080, 0x6d6e6e6e, 0xd54b4b4b, 0xfa212121, 0xff050505, 0x93656565, 0xff848484,
        0xffdcdcdc, 0xfffbfbfb, 0xffffffff, 0x10808080, 0xec383838, 0xffc2c2c2, 0xff000003,
        0xffededed, 0xff000000, 0xff464646,
    ],
    rows: [
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "...........#ABCDDCBA#...........",
        "..........EDFGHIIHGFDE..........",
        "........JKFHIIIIIIIIHFKJ........",
        ".......JCLIIIIIMMIIIIILCJ.......",
        ".......KLIIIIIMMMMIIIIILK.......",
        "......EFIIIIIMMMMMMIIIIIFE......",
        ".....#DHIIIIIIIIIIIIIIIIHD#.....",
        ".....AFIIIIIIIIIIIIIIIIIIFA.....",
        ".....BGIIIIIINIIIIIIIIIIIGB.....",
        ".....CHIIIIIIIIOOIIIIIIIIHC.....",
        ".....DIIIIIIIIOOOOIIIIIIIID.....",
        ".....DIIIIIIIIOOOOIIIIIIIID.....",
        ".....CHIIIIIIIIOOIIIIIIIIHC.....",
        ".....BGIIIIIIIIIIIIIIIIIIGB.....",
        ".....AFIIIIIIIIIIIIIIIIIIFA.....",
        ".....#DHIIIIIIIIIIIIIIIIHD#.....",
        "......EFIIIIIMMMMMMIIIIIFE......",
        ".......PLIIIIIMMMMIIIIILK.......",
        ".......JCLIIIIIMMIIIIILCJ.......",
        "........JKFHIIIIIIIIHFKJ........",
        "..........EDFGHIIHGFDE..........",
        "...........#ABCDDCBA#...........",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
    ],
};
/// `pan_middle_horizontal.cur`.
const PAN_MIDDLE_HORIZONTAL: PanCursor = PanCursor {
    palette: &[
        0x02808080, 0x6d6e6e6e, 0xd54b4b4b, 0xfa212121, 0xff050505, 0x93656565, 0xff848484,
        0xffdcdcdc, 0xfffbfbfb, 0xffffffff, 0x10808080, 0xec383838, 0xffc2c2c2, 0xff000003,
        0xffededed, 0xff000000, 0xff464646,
    ],
    rows: [
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "...........#ABCDDCBA#...........",
        "..........EDFGHIIHGFDE..........",
        "........JKFHIIIIIIIIHFKJ........",
        ".......JCLIIIIIIIIIIIILCJ.......",
        ".......KLIIIIIIIIIIIIIILK.......",
        "......EFIIIIIIIIIIIIIIIIFE......",
        ".....#DHIIIIIIIIIIIIIIIIHD#.....",
        ".....AFIIIIIIIIIIIIIIIIIIFA.....",
        ".....BGIIIMIINIIIIIIIMIIIGB.....",
        ".....CHIIMMIIIIOOIIIIMMIIHC.....",
        ".....DIIMMMIIIOOOOIIIMMMIID.....",
        ".....DIIMMMIIIOOOOIIIMMMIID.....",
        ".....CHIIMMIIIIOOIIIIMMIIHC.....",
        ".....BGIIIMIIIIIIIIIIMIIIGB.....",
        ".....AFIIIIIIIIIIIIIIIIIIFA.....",
        ".....#DHIIIIIIIIIIIIIIIIHD#.....",
        "......EFIIIIIIIIIIIIIIIIFE......",
        ".......PLIIIIIIIIIIIIIILK.......",
        ".......JCLIIIIIIIIIIIILCJ.......",
        "........JKFHIIIIIIIIHFKJ........",
        "..........EDFGHIIHGFDE..........",
        "...........#ABCDDCBA#...........",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
    ],
};
/// `pan_north.cur`.
const PAN_NORTH: PanCursor = PanCursor {
    palette: &[0x96ffffff, 0xffffffff, 0xff2b2b2b, 0xffdadada],
    rows: [
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "..............#AA#..............",
        ".............#ABBA#.............",
        "............#ABBBBA#............",
        "...........#ABBBBBBA#...........",
        "...........ABBBBBBBBA...........",
        "...........#AAAAAAAA#...........",
        "................................",
        "..............#AA#..............",
        ".............#CBBC#.............",
        ".............ABBBBA.............",
        ".............ABBBBA.............",
        ".............#CBBC#.............",
        "..............#AA#..............",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
    ],
};
/// `pan_south.cur`.
const PAN_SOUTH: PanCursor = PanCursor {
    palette: &[0x96ffffff, 0xffffffff, 0xffdadada, 0xff2b2b2b],
    rows: [
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "..............#AA#..............",
        ".............#BCCB#.............",
        ".............ACCCCA.............",
        ".............ACCCCA.............",
        ".............#BCCB#.............",
        "..............#AA#..............",
        "................................",
        "...........#AAAAAAAA#...........",
        "...........ACCCCCCCCA...........",
        "...........#ACCCCCCA#...........",
        "............#ACCCCA#............",
        ".............#ACCA#.............",
        "..............#AA#..............",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
    ],
};
/// `pan_east.cur`.
const PAN_EAST: PanCursor = PanCursor {
    palette: &[0x96ffffff, 0xffffffff, 0xff2b2b2b, 0xffdadada],
    rows: [
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "....................#A#.........",
        "....................ABA#........",
        "..............#AA#..ABBA#.......",
        ".............#CBBC#.ABBBA#......",
        ".............ABBBBA.ABBBBA......",
        ".............ABBBBA.ABBBBA......",
        ".............#CBBC#.ABBBA#......",
        "..............#AA#..ABBA#.......",
        "....................ABA#........",
        "....................#A#.........",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
    ],
};
/// `pan_west.cur`.
const PAN_WEST: PanCursor = PanCursor {
    palette: &[
        0x94ffffff, 0xfdffffff, 0x89ffffff, 0xff2d2d2d, 0xfff4f4f4, 0x0dffffff, 0xf2ffffff,
        0xff363636, 0xff2b2b2b, 0x8effffff, 0xf7ffffff, 0xffffffff, 0x96ffffff, 0xffe0e0e0,
        0xff2a2a2a, 0xffd1d1d1, 0xffe2e2e2, 0xff343434, 0x8cffffff, 0xf5ffffff,
    ],
    rows: [
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        ".........#A#....................",
        "........BACDE...................",
        ".......BFGHDE.IJKL..............",
        "......BFGHHDEBMGNOL.............",
        "......FGHHHDEFGHHHK.............",
        "......FGHHHDEFGHHHK.............",
        "......BFGHHDEBPQNOL.............",
        ".......BFGHDE.RSKL..............",
        "........BACDE...................",
        ".........#A#....................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
    ],
};
/// `pan_north_east.cur`.
const PAN_NORTH_EAST: PanCursor = PanCursor {
    palette: &[0x96ffffff, 0xffffffff, 0xff2b2b2b, 0xff303030, 0xffd5d5d5],
    rows: [
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................#AAAAAA#........",
        "................ABBBBBBA........",
        "................#ABBBBBA........",
        ".................#ABBBBA........",
        "..................#ABCBA........",
        "..............#AA#.#ABBA........",
        ".............#DBBD#.#ABA........",
        ".............ABBBBA..#A#........",
        ".............ABBBBA.............",
        ".............#DBBD#.............",
        "..............#AA#..............",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
    ],
};
/// `pan_north_west.cur`.
const PAN_NORTH_WEST: PanCursor = PanCursor {
    palette: &[0x96ffffff, 0xffffffff, 0xff2b2b2b, 0xff303030, 0xffd5d5d5],
    rows: [
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "........#AAAAAA#................",
        "........ABBBBBBA................",
        "........ABBBBBA#................",
        "........ABBBBA#.................",
        "........ABCBA#..................",
        "........ABBA#.#AA#..............",
        "........ABA#.#DBBD#.............",
        "........#A#..ABBBBA.............",
        ".............ABBBBA.............",
        ".............#DBBD#.............",
        "..............#AA#..............",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
    ],
};
/// `pan_south_east.cur`.
const PAN_SOUTH_EAST: PanCursor = PanCursor {
    palette: &[0x96ffffff, 0xffffffff, 0xffd5d5d5, 0xff2b2b2b, 0xff303030],
    rows: [
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "..............#AA#..............",
        ".............#BCCB#.............",
        ".............ACCCCA.............",
        ".............ACCCCA..#A#........",
        ".............#BCCB#.#ACA........",
        "..............#AA#.#ACCA........",
        "..................#ACDCA........",
        ".................#ACCCCA........",
        "................#ACCCCCA........",
        "................ACCCCCCA........",
        "................#AAAAAA#........",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
    ],
};
/// `pan_south_west.cur`.
const PAN_SOUTH_WEST: PanCursor = PanCursor {
    palette: &[0x96ffffff, 0xffffffff, 0xffd5d5d5, 0xff2b2b2b, 0xff303030],
    rows: [
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "..............#AA#..............",
        ".............#BCCB#.............",
        ".............ACCCCA.............",
        "........#A#..ACCCCA.............",
        "........ACA#.#BCCB#.............",
        "........ACCA#.#AA#..............",
        "........ACDCA#..................",
        "........ACCCCA#.................",
        "........ACCCCCA#................",
        "........ACCCCCCA................",
        "........#AAAAAA#................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
        "................................",
    ],
};
