//! A glass popup beside the dock: the windows of an app with several, the
//! dock's menus, and later the hidden tray icons. It springs out of the
//! button that opened it, takes focus, and closes (fading) as soon as it
//! loses focus, or on Esc. The host owns it and draws its content.

use std::sync::Once;

use windows::Foundation::Numerics::Vector2;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmSetWindowAttribute};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, IDC_ARROW, LoadCursorW, PostMessageW, RegisterClassExW,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowPos, WA_INACTIVE, WM_ACTIVATE, WM_CLOSE, WM_KEYDOWN, WNDCLASSEXW,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, Result, w};

use super::geometry::{self, Side};
use super::tray::parse::TrayId;
use crate::config::{Rgba, Theme};
use crate::layout::{RectF, RectI};
use crate::monitors::MonitorInfo;
use crate::render::device::RenderDevice;
use crate::render::island::IslandVisual;
use crate::ui::painter::{Painter, TextCache, draw_on};

pub const CLASS: PCWSTR = w!("PixelPerchFlyout");

/// Corner radius and the gap from the dock (DIP).
const RADIUS: f32 = 12.0;
const GAP: f32 = 8.0;
/// A second click on the button that opened it, this soon after it
/// closed, means "close", not "open again" (ms).
const REOPEN_MS: u64 = 300;
/// The windows list (DIP): padding, row height and the close button.
pub const PAD: f32 = 6.0;
pub const ROW_H: f32 = 36.0;
pub const CLOSE_W: f32 = 32.0;
pub const LIST_W: f32 = 280.0;
/// How long a closed flyout takes to fade before it is dropped (ms); a
/// little longer than the fade itself.
pub const FADE_MS: u32 = 160;
/// A glass menu (DIP): its width and row height.
pub const MENU_W: f32 = 220.0;
/// A menu with an app's jump list: its lines are titles and folder names.
pub const MENU_W_WIDE: f32 = 320.0;
pub const MENU_ROW_H: f32 = 32.0;
/// The hover highlight, as on the dock.
const HOVER_RADIUS: f32 = 8.0;
const HOVER_ALPHA: u8 = 0x24;

/// What a flyout shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlyoutKind {
    /// The windows of the app with this group key.
    Windows(String),
    Menu(MenuOf),
    TrayOverflow,
}

/// Which menu a flyout is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuOf {
    /// Right click on the app with this group key.
    Task(String),
    /// The apps that didn't fit.
    More,
    /// Right click on the dock itself.
    Dock,
    /// Right click on a tray icon whose app can't be reached.
    Tray(TrayId),
    /// The keyboard languages.
    Lang,
}

/// Whether a click should open `kind`, given when a flyout last closed.
pub fn should_reopen(last_close: Option<(&FlyoutKind, u64)>, kind: &FlyoutKind, now_ms: u64) -> bool {
    !matches!(last_close, Some((k, t)) if k == kind && now_ms.saturating_sub(t) < REOPEN_MS)
}

/// The rows of a windows list `w` DIP wide.
pub fn row_rects(n: usize, w: f32) -> Vec<RectF> {
    (0..n).map(|i| RectF { x: PAD, y: PAD + i as f32 * ROW_H, w: w - 2.0 * PAD, h: ROW_H }).collect()
}

pub fn list_height(n: usize) -> f32 {
    2.0 * PAD + n as f32 * ROW_H
}

/// The rows of a menu of `n` items, `w` wide.
pub fn menu_rows(n: usize, w: f32) -> Vec<RectF> {
    (0..n).map(|i| RectF { x: PAD, y: PAD + i as f32 * MENU_ROW_H, w: w - 2.0 * PAD, h: MENU_ROW_H }).collect()
}

/// A menu's size (DIP).
pub fn menu_size(n: usize, w: f32) -> (f32, f32) {
    (w, 2.0 * PAD + n as f32 * MENU_ROW_H)
}

/// How many menu rows fit between the button at `anchor` and the screen's
/// edge (`monitor`, px at `scale`), a gap kept at both ends.
pub fn menu_room(anchor: RectI, monitor: RectI, scale: f32, side: Side) -> usize {
    let px = match side {
        Side::Bottom => anchor.top - monitor.top,
        Side::Top => monitor.bottom - anchor.bottom,
        Side::Left | Side::Right => monitor.bottom - monitor.top,
    };
    let dip = px as f32 / scale - 2.0 * GAP - 2.0 * PAD;
    (dip / MENU_ROW_H).floor().max(0.0) as usize
}

/// How many lines each list keeps so `lists` (lines each, tasks or not)
/// fit in `room` rows with a heading each: the longest list gives up a
/// line first, tasks only when nothing else is left, an emptied list goes
/// with its heading.
pub fn fit_lists(lists: &[(usize, bool)], room: usize) -> Vec<usize> {
    let mut keep: Vec<usize> = lists.iter().map(|l| l.0).collect();
    let rows = |k: &[usize]| k.iter().filter(|n| **n > 0).map(|n| n + 1).sum::<usize>();
    while rows(&keep) > room {
        let longest = |tasks: bool| (0..keep.len()).filter(|i| lists[*i].1 == tasks && keep[*i] > 0).max_by_key(|i| (keep[*i], *i));
        let Some(i) = longest(false).or_else(|| longest(true)) else { break };
        keep[i] -= 1;
    }
    keep
}

/// The tray icons kept off the dock: a grid of square cells.
pub const OVERFLOW_COLS: usize = 5;
pub const OVERFLOW_CELL: f32 = 36.0;

/// The cells of `n` icons under "^", row by row.
pub fn overflow_cells(n: usize) -> Vec<RectF> {
    (0..n)
        .map(|i| {
            let (col, row) = ((i % OVERFLOW_COLS) as f32, (i / OVERFLOW_COLS) as f32);
            RectF { x: PAD + col * OVERFLOW_CELL, y: PAD + row * OVERFLOW_CELL, w: OVERFLOW_CELL, h: OVERFLOW_CELL }
        })
        .collect()
}

/// The "^" flyout's size (DIP) for `n` icons.
pub fn overflow_size(n: usize) -> (f32, f32) {
    let cols = n.clamp(1, OVERFLOW_COLS) as f32;
    let rows = n.div_ceil(OVERFLOW_COLS).max(1) as f32;
    (2.0 * PAD + cols * OVERFLOW_CELL, 2.0 * PAD + rows * OVERFLOW_CELL)
}

pub fn menu_hit(rows: &[RectF], x: f32, y: f32) -> Option<usize> {
    rows.iter().position(|r| r.contains(x, y))
}

/// Where a flyout grows from (px, from its corner): the middle of the
/// button that opened it, brought onto the flyout's nearest edge.
pub fn pop_origin(flyout: RectI, anchor: RectI) -> (f32, f32) {
    let cx = (anchor.left + anchor.right) as f32 / 2.0 - flyout.left as f32;
    let cy = (anchor.top + anchor.bottom) as f32 / 2.0 - flyout.top as f32;
    (cx.clamp(0.0, flyout.width() as f32), cy.clamp(0.0, flyout.height() as f32))
}

/// A part of a windows-list row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowHit {
    Open(usize),
    Close(usize),
}

pub fn row_hit(rows: &[RectF], x: f32, y: f32) -> Option<RowHit> {
    let i = rows.iter().position(|r| r.contains(x, y))?;
    let r = rows[i];
    Some(if x >= r.x + r.w - CLOSE_W { RowHit::Close(i) } else { RowHit::Open(i) })
}

/// The part of a row a hover lights up.
pub fn hit_rect(rows: &[RectF], h: RowHit) -> Option<RectF> {
    match h {
        RowHit::Open(i) => rows.get(i).map(|r| RectF { w: r.w - CLOSE_W, ..*r }),
        RowHit::Close(i) => rows.get(i).map(|r| RectF { x: r.x + r.w - CLOSE_W, w: CLOSE_W, ..*r }),
    }
}

fn register_class() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let Ok(instance) = GetModuleHandleW(None) else { return };
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            // Double clicks on tray icons in the "^" flyout.
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let close = match msg {
        WM_ACTIVATE => (wp.0 & 0xFFFF) as u32 == WA_INACTIVE,
        WM_KEYDOWN => wp.0 as u16 == VK_ESCAPE.0,
        _ => false,
    };
    if close {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        return LRESULT(0);
    }
    if let Some(r) = super::route(hwnd, msg, wp, lp) {
        return r;
    }
    // The host owns the window: never let Windows destroy it on its own.
    if msg == WM_CLOSE {
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

pub struct Flyout {
    pub hwnd: HWND,
    pub kind: FlyoutKind,
    visual: IslandVisual,
    scale: f32,
    /// Its size (DIP).
    pub size: (f32, f32),
    /// Where it grows from and shrinks back to (px, from its corner).
    origin: Vector2,
}

impl Flyout {
    /// A hidden flyout beside `anchor` (screen px). `show` puts it up.
    pub fn open(dev: &RenderDevice, theme: &Theme, kind: FlyoutKind, anchor: RectI, mon: &MonitorInfo, side: Side, size_dip: (f32, f32)) -> Result<Flyout> {
        register_class();
        let s = mon.scale;
        let (w, h) = ((size_dip.0 * s).round() as i32, (size_dip.1 * s).round() as i32);
        let r = geometry::flyout_rect(anchor, w, h, mon.rect, (GAP * s).round() as i32, side);
        let (ox, oy) = pop_origin(r, anchor);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP,
                CLASS,
                w!("PixelPerch flyout"),
                WS_POPUP,
                r.left,
                r.top,
                w,
                h,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?
        };
        // From here, a failure destroys the window.
        let built = (|| {
            let on = BOOL(1);
            unsafe {
                let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_HOSTBACKDROPBRUSH, (&on as *const BOOL).cast(), size_of::<BOOL>() as u32);
            }
            let mut visual = IslandVisual::new(dev, hwnd)?;
            visual.set_pace(super::pace());
            visual.set_theme(theme)?;
            visual.resize_content(dev, w as f32, h as f32)?;
            let size = Vector2 { x: w as f32, y: h as f32 };
            visual.set_shape(size, Vector2 { x: 0.0, y: 0.0 }, RADIUS * s, None, 0.0, false)?;
            Ok(visual)
        })();
        match built {
            Ok(visual) => Ok(Flyout { hwnd, kind, visual, scale: s, size: size_dip, origin: Vector2 { x: ox, y: oy } }),
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                Err(e)
            }
        }
    }

    /// Paints the content (DIP coordinates from the flyout's corner).
    pub fn draw(&self, dev: &RenderDevice, text: &TextCache, theme: &Theme, f: impl FnOnce(&mut Painter)) -> Result<()> {
        draw_on(self.visual.content_surface(), &dev.dwrite, text, theme, self.scale, f)
    }

    /// Shows it, springing out of its button, and takes focus so a click
    /// elsewhere closes it.
    pub fn show(&self) {
        if let Err(e) = self.visual.pop(self.origin, true) {
            crate::log::debug(&format!("taskbar flyout animation failed: {e}"));
        }
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE);
            let _ = SetForegroundWindow(self.hwnd);
        }
    }

    /// Shrinks it back toward its button and fades it out; the owner drops
    /// it once that is over (`FADE_MS`).
    pub fn fade_out(&self) {
        if let Err(e) = self.visual.pop(self.origin, false) {
            crate::log::debug(&format!("taskbar flyout animation failed: {e}"));
        }
    }

    /// Lights up `r` (DIP), or fades the light out.
    pub fn show_hover(&mut self, r: Option<RectF>, theme: &Theme) {
        let s = self.scale;
        let px = r.map(|r| RectF { x: r.x * s, y: r.y * s, w: r.w * s, h: r.h * s });
        let c = Rgba(theme.text.0, theme.text.1, theme.text.2, HOVER_ALPHA);
        if let Err(e) = self.visual.set_highlight(px, HOVER_RADIUS * s, c) {
            crate::log::debug(&format!("taskbar flyout hover failed: {e}"));
        }
    }

    /// Its monitor's scale.
    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// A client point (physical px) in DIP.
    pub fn to_dip(&self, x: i32, y: i32) -> (f32, f32) {
        (x as f32 / self.scale, y as f32 / self.scale)
    }
}

impl Drop for Flyout {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flyout_reopens_only_after_a_real_close() {
        let k = FlyoutKind::TrayOverflow;
        assert!(should_reopen(None, &k, 1_000));
        assert!(!should_reopen(Some((&k, 900)), &k, 1_000));
        assert!(should_reopen(Some((&k, 500)), &k, 1_000));
        assert!(should_reopen(Some((&FlyoutKind::Windows("a".into()), 900)), &k, 1_000));
    }

    #[test]
    fn menu_rows_stack_inside_the_padding() {
        let rows = menu_rows(2, MENU_W);
        assert_eq!(rows[1], RectF { x: 6.0, y: 38.0, w: 208.0, h: 32.0 });
        assert_eq!(menu_size(2, MENU_W), (220.0, 76.0));
        assert_eq!(menu_rows(1, MENU_W_WIDE)[0].w, 308.0);
        assert_eq!(menu_hit(&rows, 20.0, 40.0), Some(1));
        assert_eq!(menu_hit(&rows, 2.0, 40.0), None);
        assert_eq!(menu_hit(&rows, 20.0, 71.0), None);
    }

    #[test]
    fn a_menu_has_the_rows_between_its_button_and_the_screen_edge() {
        let screen = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        let button = RectI { left: 900, top: 1032, right: 948, bottom: 1080 };
        // 1032 px less 16 gap and 12 padding: 31 rows of 32.
        assert_eq!(menu_room(button, screen, 1.0, Side::Bottom), 31);
        // At 150 %, 688 DIP: 20 rows.
        assert_eq!(menu_room(button, screen, 1.5, Side::Bottom), 20);
        let top = RectI { left: 900, top: 0, right: 948, bottom: 48 };
        assert_eq!(menu_room(top, screen, 1.0, Side::Top), 31);
    }

    #[test]
    fn long_lists_give_up_lines_until_the_menu_fits() {
        // VS Code: Recent Folders 10, Recent 10, Tasks 2: 25 rows.
        let lists = [(10, false), (10, false), (2, true)];
        assert_eq!(fit_lists(&lists, 30), vec![10, 10, 2], "it fits");
        assert_eq!(fit_lists(&lists, 21), vec![8, 8, 2], "both lists give up lines");
        assert_eq!(fit_lists(&lists, 5), vec![1, 0, 2], "the lower list gives up first; emptied, it goes with its heading");
        assert_eq!(fit_lists(&lists, 3), vec![0, 0, 2], "tasks go last");
        assert_eq!(fit_lists(&lists, 0), vec![0, 0, 0]);
    }

    #[test]
    fn the_overflow_is_a_grid_of_five_columns() {
        let c = overflow_cells(7);
        assert_eq!(c.len(), 7);
        assert_eq!(c[0], RectF { x: 6.0, y: 6.0, w: 36.0, h: 36.0 });
        assert_eq!(c[5], RectF { x: 6.0, y: 42.0, w: 36.0, h: 36.0 });
        assert_eq!(c[6], RectF { x: 42.0, y: 42.0, w: 36.0, h: 36.0 });
        assert_eq!(overflow_size(7), (192.0, 84.0));
        assert_eq!(overflow_size(3), (120.0, 48.0));
        assert_eq!(menu_hit(&c, 50.0, 50.0), Some(6));
    }

    #[test]
    fn a_flyout_springs_out_of_the_button_that_opened_it() {
        let r = |left, top, right, bottom| RectI { left, top, right, bottom };
        // Left dock: the popup is to the right of the button, so it grows
        // from its left side, level with the button.
        assert_eq!(pop_origin(r(100, 300, 320, 420), r(0, 380, 60, 425)), (0.0, 102.5));
        // Bottom dock: the popup is above, so it grows from its bottom edge.
        assert_eq!(pop_origin(r(400, 880, 620, 1000), r(500, 1020, 545, 1080)), (122.5, 120.0));
    }

    #[test]
    fn window_rows_stack_and_tell_open_from_close() {
        let rows = row_rects(3, 280.0);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1], RectF { x: 6.0, y: 42.0, w: 268.0, h: 36.0 });
        assert_eq!(list_height(3), 120.0);
        assert_eq!(row_hit(&rows, 20.0, 50.0), Some(RowHit::Open(1)));
        assert_eq!(row_hit(&rows, 260.0, 10.0), Some(RowHit::Close(0)));
        assert_eq!(row_hit(&rows, 2.0, 2.0), None);
        assert_eq!(row_hit(&rows, 20.0, 119.0), None);
        assert_eq!(hit_rect(&rows, RowHit::Close(0)), Some(RectF { x: 242.0, y: 6.0, w: 32.0, h: 36.0 }));
    }
}
