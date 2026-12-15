//! App icons for the dock, from the shell (the same icons Windows' own
//! taskbar and Start show), cached per app.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_FAIL, HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::Graphics::Gdi::{DeleteObject, HPALETTE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeMedianCut, WICBitmapUsePremultipliedAlpha,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{ExtractIconExW, IShellItem, SHDefExtractIconW, IShellItemImageFactory, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY, SIIGBF, SIIGBF_ICONONLY, SIIGBF_THUMBNAILONLY};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GCLP_HICON, GCLP_HICONSM, GetClassLongPtrW, HICON, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_GETICON,
};
use windows::core::{HSTRING, Interface, PCWSTR, Result};

use crate::render::device::RenderDevice;
use crate::render::image::{icon_bitmap, upload_pbgra};

/// How a running window's own icon is named among an app's icon sources.
const WINDOW_PREFIX: &str = "window:";
/// An icon inside a file, by index: `iconfile:<index>|<path>` (a jump
/// list's lines name theirs so).
const FILE_PREFIX: &str = "iconfile:";
/// A picture shown as it is (a Store app's jump list icon, a PNG).
const PICTURE_PREFIX: &str = "picture:";
/// How long a window gets to hand over its icon.
const WINDOW_ASK_MS: u32 = 50;
/// A window with no icon yet (an app sets it a moment after it opens) is
/// asked again this often, this many times.
const WINDOW_RETRY_MS: u64 = 2000;
const WINDOW_TRIES: u32 = 10;
/// WM_GETICON's sizes: the big one, the small one, the one Windows makes.
const ICON_SIZES: [usize; 3] = [1, 0, 2];

/// The icon source that is window `hwnd`'s own icon.
pub fn window_source(hwnd: isize) -> String {
    format!("{WINDOW_PREFIX}{hwnd}")
}

/// The icon source for icon `index` of `path` (an .exe, .dll or .ico).
pub fn file_icon_source(path: &str, index: i32) -> String {
    format!("{FILE_PREFIX}{index}|{path}")
}

/// The icon source that shows the picture at `path`.
pub fn picture_source(path: &str) -> String {
    format!("{PICTURE_PREFIX}{path}")
}

/// The picture at `path`, at most `px` square.
fn picture(dev: &RenderDevice, path: &str, px: i32) -> Result<ID2D1Bitmap1> {
    let (w, h, buf) = thumbnail_pixels(path, px)?;
    upload_pbgra(dev, w, h, &buf)
}

/// The file and index an icon source names, if it names one.
fn file_of(source: &str) -> Option<(i32, &str)> {
    let (index, path) = source.strip_prefix(FILE_PREFIX)?.split_once('|')?;
    Some((index.parse().ok()?, path))
}

/// Icon `index` of `path`, `px` square.
fn file_icon(dev: &RenderDevice, path: &str, index: i32, px: i32) -> Result<ID2D1Bitmap1> {
    let mut icon = HICON::default();
    let side = px.max(1) as u32;
    unsafe { SHDefExtractIconW(&HSTRING::from(path), index, 0, Some(&mut icon), None, side) }.ok()?;
    if icon.is_invalid() {
        return Err(windows::core::Error::from_hresult(E_FAIL));
    }
    let bmp = icon_bitmap(dev, icon, side);
    unsafe {
        let _ = DestroyIcon(icon);
    }
    bmp
}

/// The window an icon source names, if it names one.
fn window_of(source: &str) -> Option<isize> {
    source.strip_prefix(WINDOW_PREFIX)?.parse().ok()
}

thread_local! {
    /// Whether each program has an icon inside it, as found.
    static HAS_ICON: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
}

/// Whether the program `exe` has an icon of its own inside it. Without
/// one the shell shows Windows' plain program icon, and the app's icon is
/// only on its windows (Avalonia apps, #49). Unknown programs count as
/// having one.
pub fn has_icon(exe: &str) -> bool {
    if exe.is_empty() {
        return true;
    }
    HAS_ICON.with_borrow_mut(|m| *m.entry(exe.to_ascii_lowercase()).or_insert_with(|| unsafe { ExtractIconExW(&HSTRING::from(exe), -1, None, None, 0) } > 0))
}

/// The icon window `hwnd` shows in its title bar and Alt+Tab, at most `px`.
fn window_icon(dev: &RenderDevice, hwnd: isize, px: i32) -> Result<ID2D1Bitmap1> {
    let h = HWND(hwnd as *mut _);
    let ask = |size: usize| {
        let mut icon = 0usize;
        let sent = unsafe { SendMessageTimeoutW(h, WM_GETICON, WPARAM(size), LPARAM(0), SMTO_ABORTIFHUNG, WINDOW_ASK_MS, Some(&mut icon)) };
        (sent.0 != 0 && icon != 0).then_some(icon)
    };
    let class = |which| Some(unsafe { GetClassLongPtrW(h, which) }).filter(|&i| i != 0);
    let icon = ICON_SIZES.into_iter().find_map(ask).or_else(|| class(GCLP_HICON)).or_else(|| class(GCLP_HICONSM)).ok_or_else(|| windows::core::Error::from_hresult(E_FAIL))?;
    // The icon stays the window's.
    icon_bitmap(dev, HICON(icon as *mut _), px.max(1) as u32)
}

/// Whether an app whose window had no icon is due to be asked again, after
/// `tries` and `since` the last.
fn retry_due(tries: u32, since: Duration) -> bool {
    tries < WINDOW_TRIES && since >= Duration::from_millis(WINDOW_RETRY_MS)
}

/// The icon of a pin entry, program or `shell:AppsFolder\<id>`, at least
/// `px` square.
pub fn shell_icon(dev: &RenderDevice, source: &str, px: i32) -> Result<ID2D1Bitmap1> {
    let (w, h, buf) = icon_pixels(source, px)?;
    upload_pbgra(dev, w, h, &buf)
}

/// Icon sizes Windows apps ship (the sizes Windows itself asks for at its
/// usual scales).
const STOCK_PX: [i32; 7] = [16, 20, 24, 32, 40, 48, 64];

/// The shipped icon size nearest a `dip` slot at `scale` (a tie takes the
/// larger): drawn at that size, an icon shows its own hand-made pixels
/// instead of a resampled blur (a 20 DIP slot at 125% is 25 px, a size no
/// app ships; 24 px is crisp).
pub fn native_icon_px(dip: f32, scale: f32) -> i32 {
    let want = dip * scale;
    let off = |s: i32| (s as f32 - want).abs();
    STOCK_PX.into_iter().min_by(|a, b| off(*a).total_cmp(&off(*b)).then(b.cmp(a))).unwrap_or(24)
}

/// BGRA pixels with their colour multiplied by their alpha. The shell hands
/// out both kinds without saying which; only plain alpha has a colour
/// brighter than its alpha.
fn premultiplied(px: Vec<u8>) -> Vec<u8> {
    let brightest = |p: &[u8]| p[0].max(p[1]).max(p[2]);
    if px.chunks_exact(4).all(|p| brightest(p) <= p[3]) {
        return px;
    }
    if px.chunks_exact(4).all(|p| p[3] == 0) {
        // No alpha kept at all: a solid picture.
        return px.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2], 255]).collect();
    }
    let times = |c: u8, a: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
    px.chunks_exact(4).flat_map(|p| [times(p[0], p[3]), times(p[1], p[3]), times(p[2], p[3]), p[3]]).collect()
}

/// The icon as premultiplied BGRA pixels, `px` square: (width, height,
/// pixels). Our own program's comes straight from its resources (the
/// shell's icon cache can hold an old one).
pub fn icon_pixels(source: &str, px: i32) -> Result<(u32, u32, Vec<u8>)> {
    let own = std::env::current_exe().map(|p| p.to_string_lossy().eq_ignore_ascii_case(source)).unwrap_or(false);
    let side = px.max(1) as u32;
    let wic: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
    let (w, h, buf) = if own { own_icon(&wic, px)? } else { shell_pixels(&wic, source, px, SIIGBF_ICONONLY)? };
    if (w, h) == (side, side) {
        return Ok((w, h, buf));
    }
    // Not the size asked for: resize once, smoothly.
    unsafe {
        let src = wic.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppPBGRA, w * 4, &buf)?;
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&src, side, side, WICBitmapInterpolationModeHighQualityCubic)?;
        let mut out = vec![0u8; (side * side * 4) as usize];
        scaler.CopyPixels(std::ptr::null(), side * 4, &mut out)?;
        Ok((side, side, out))
    }
}

/// Windows' picture of what is in a file (a video's, a document's first
/// page), at most `px` square. Fails for files it has none of.
pub fn thumbnail_pixels(path: &str, px: i32) -> Result<(u32, u32, Vec<u8>)> {
    let wic: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
    shell_pixels(&wic, path, px, SIIGBF_THUMBNAILONLY)
}

/// Our own program's icon, as premultiplied pixels.
fn own_icon(wic: &IWICImagingFactory, px: i32) -> Result<(u32, u32, Vec<u8>)> {
    unsafe {
        let h = LoadImageW(Some(GetModuleHandleW(None)?.into()), PCWSTR(1 as _), IMAGE_ICON, px, px, LR_DEFAULTCOLOR)?;
        let icon = HICON(h.0);
        let bmp = wic.CreateBitmapFromHICON(icon);
        let _ = DestroyIcon(icon);
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&bmp?, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)?;
        pixels_of(&conv.cast()?)
    }
}

/// The shell's icon, asked for at exactly `px` (the app's own image of that
/// size when it has one), as premultiplied pixels.
fn shell_pixels(wic: &IWICImagingFactory, source: &str, px: i32, what: SIIGBF) -> Result<(u32, u32, Vec<u8>)> {
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(source), None)?;
        let hbm = factory.GetImage(SIZE { cx: px, cy: px }, what)?;
        // The bytes exactly as the shell made them.
        let bmp = wic.CreateBitmapFromHBITMAP(hbm, HPALETTE::default(), WICBitmapUsePremultipliedAlpha);
        let _ = DeleteObject(hbm.into());
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&bmp?, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)?;
        let (w, h, buf) = pixels_of(&conv.cast()?)?;
        Ok((w, h, premultiplied(buf)))
    }
}

fn pixels_of(src: &IWICBitmapSource) -> Result<(u32, u32, Vec<u8>)> {
    let (mut w, mut h) = (0u32, 0u32);
    unsafe {
        src.GetSize(&mut w, &mut h)?;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        src.CopyPixels(std::ptr::null(), w * 4, &mut buf)?;
        Ok((w, h, buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_source_names_its_file_and_index() {
        assert_eq!(file_of(&file_icon_source(r"C:\Windows\explorer.exe", -3)), Some((-3, r"C:\Windows\explorer.exe")));
        assert_eq!(file_of(r"C:\x.exe"), None);
        assert_eq!(file_of("iconfile:x|a"), None);
    }

    #[test]
    fn a_window_source_names_its_window() {
        assert_eq!(window_of(&window_source(0x1234)), Some(0x1234));
        assert_eq!(window_of(r"C:\x.exe"), None);
        assert_eq!(window_of("window:x"), None);
    }

    #[test]
    fn a_program_with_no_icon_inside_is_told_apart() {
        let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        assert!(has_icon(&format!(r"{sys}\explorer.exe")));
        assert!(!has_icon(&format!(r"{sys}\System32\kernel32.dll")));
        assert!(has_icon(""), "unknown: left to the shell");
    }

    #[test]
    fn a_missing_window_icon_is_asked_again_for_a_while() {
        assert!(retry_due(0, Duration::from_millis(WINDOW_RETRY_MS)));
        assert!(!retry_due(0, Duration::from_millis(WINDOW_RETRY_MS - 1)));
        assert!(!retry_due(WINDOW_TRIES, Duration::from_secs(60)), "then it gives up");
    }

    #[test]
    fn icons_use_the_stock_size_nearest_their_slot() {
        // A 20 DIP slot: 20 px at 100%, 24 px (not 25) at 125%, 32 at 150%.
        assert_eq!((native_icon_px(20.0, 1.0), native_icon_px(20.0, 1.25), native_icon_px(20.0, 1.5)), (20, 24, 32));
        assert_eq!((native_icon_px(20.0, 2.0), native_icon_px(16.0, 1.25)), (40, 20));
    }

    /// Live check (run with --ignored): icons come back exactly the size
    /// asked for, after our downscale.
    #[test]
    #[ignore]
    fn live_pin_icons_are_the_slot_size() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        for e in super::super::pins::import_windows_pins() {
            let (w, h, px) = icon_pixels(&e, 24).expect("icon");
            assert_eq!((w, h, px.len()), (24, 24, 24 * 24 * 4));
        }
    }

    #[test]
    fn icons_with_plain_alpha_get_soft_edges() {
        // White at half strength, beside a solid red pixel.
        let straight = vec![255, 255, 255, 128, 0, 0, 255, 255];
        assert_eq!(premultiplied(straight), vec![128, 128, 128, 128, 0, 0, 255, 255]);
        // Already multiplied: left alone.
        let done = vec![128, 128, 128, 128, 0, 0, 255, 255];
        assert_eq!(premultiplied(done.clone()), done);
        // No alpha at all: a solid picture.
        assert_eq!(premultiplied(vec![9, 8, 7, 0, 0, 0, 0, 0]), vec![9, 8, 7, 255, 0, 0, 0, 255]);
        // An empty picture stays empty.
        assert_eq!(premultiplied(vec![0; 8]), vec![0; 8]);
    }

    /// Live check (run with --ignored): no pin's icon has a pixel brighter
    /// than its alpha (those show as a hard, jagged outline).
    #[test]
    #[ignore]
    fn live_pin_icons_have_soft_edges() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        for (i, e) in super::super::pins::import_windows_pins().iter().enumerate() {
            let (_, _, b) = icon_pixels(e, 24).expect("icon");
            let over = b.chunks_exact(4).filter(|p| p[0].max(p[1]).max(p[2]) > p[3]).count();
            assert_eq!(over, 0, "pin {i}");
        }
    }

    /// Live check on this PC (run with --ignored): how many of the pins'
    /// icons load, and how colourful they are. Counts only.
    #[test]
    #[ignore]
    fn live_pin_icons_load() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let pins = super::super::pins::import_windows_pins();
        for (i, e) in pins.iter().enumerate() {
            match icon_pixels(e, 30) {
                Ok((w, h, px)) => {
                    let opaque = px.chunks_exact(4).filter(|p| p[3] > 0x80).count();
                    let grey = px.chunks_exact(4).filter(|p| p[3] > 0x80 && p[0].abs_diff(p[1]) < 12 && p[1].abs_diff(p[2]) < 12).count();
                    println!("pin {i}: {w}x{h}, opaque {opaque}, grey {grey}");
                }
                Err(err) => println!("pin {i}: failed {:?}", err.code()),
            }
        }
    }
}

/// Whether the shell can still find an entry (an uninstalled app's pin
/// can't be found).
pub fn opens(entry: &str) -> bool {
    let item: Result<IShellItem> = unsafe { SHCreateItemFromParsingName(&HSTRING::from(entry), None) };
    item.is_ok()
}

/// An app's name as Start shows it.
pub fn shell_name(source: &str) -> Option<String> {
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(source), None).ok()?;
        let p = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty())
    }
}

/// Icons by app (group key) and size; a failed lookup is remembered too.
#[derive(Default)]
pub struct IconCache {
    map: HashMap<(String, i32), Option<ID2D1Bitmap1>>,
    /// Apps whose window had no icon yet: when it was last asked, and how
    /// often before.
    waiting: HashMap<(String, i32), (Instant, u32)>,
}

impl IconCache {
    /// The icon for `key`, from the first of `sources` that has one.
    pub fn get(&mut self, dev: &RenderDevice, key: &str, sources: &[String], px: i32) -> Option<ID2D1Bitmap1> {
        let k = (key.to_string(), px);
        if let Some(v) = self.map.get(&k) {
            let again = self.waiting.get(&k).is_some_and(|&(at, tries)| retry_due(tries, at.elapsed()));
            if !again {
                return v.clone();
            }
        }
        let mut no_window_icon = false;
        let bmp = sources.iter().filter(|s| !s.is_empty()).find_map(|s| match window_of(s) {
            Some(h) => {
                let icon = window_icon(dev, h, px).ok();
                no_window_icon = icon.is_none();
                icon
            }
            None => match (file_of(s), s.strip_prefix(PICTURE_PREFIX)) {
                (Some((index, path)), _) => file_icon(dev, path, index, px).ok(),
                (_, Some(path)) => picture(dev, path, px).ok(),
                _ => shell_icon(dev, s, px).ok(),
            },
        });
        if no_window_icon {
            let tries = self.waiting.get(&k).map_or(0, |&(_, t)| t + 1);
            self.waiting.insert(k.clone(), (Instant::now(), tries));
        } else {
            self.waiting.remove(&k);
        }
        self.map.insert(k, bmp.clone());
        bmp
    }

    /// Forgets every icon (the device or the pins changed).
    pub fn clear(&mut self) {
        self.map.clear();
        self.waiting.clear();
    }
}
