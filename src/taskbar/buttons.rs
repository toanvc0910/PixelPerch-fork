//! The app buttons: what a click does, the glass menus (right click on an
//! app or the dock, and "more"), the windows flyout, and where a minimised
//! window animates to.

use windows::Win32::Foundation::{LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::SystemServices::MK_LBUTTON;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    KillTimer, SHELLHOOKINFO, SetTimer, WM_CAPTURECHANGED, WM_CLOSE, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONUP,
};

use super::bar::{BarHit, ICON, TaskCell};
use super::flyout::{self, Flyout, FlyoutKind, MenuOf, RowHit};
use super::geometry;
use super::pins::{self, PinTarget};
use super::tasks::{self, Group, TaskClick, TaskWindow, click_action};
use super::tray::host::Icon;
use super::{Host, LANG_MS, TIMER_FADE, TIMER_LANG, WM_MOUSELEAVE, badges, icons, jumplist, lang, point, winwatch};
use crate::config::{BarApps, BarHide};
use crate::events::AppEvent;
use crate::layout::{RectF, RectI};
use crate::log;
use crate::settings::edit::{save_key, toml_array};
use crate::ui::painter::{Align, TextStyle};
use crate::window::tray::TrayCommand;
use crate::i18n::{tr, trf};

/// The least size of the icon drawn grown under the pointer (px).
const LARGE_PX: i32 = 48;
/// The windows flyout lists at most this many.
const MAX_ROWS: usize = 12;
/// Segoe Fluent Icons' close glyph.
const GLYPH_CLOSE: char = '\u{E8BB}';
/// "End task": a stop sign.
const GLYPH_END: char = '\u{E71A}';
const CLOSE_SIZE: f32 = 10.0;
const ROW_TEXT: f32 = 13.0;
/// A jump list's titles.
const HEADING_TEXT: f32 = 12.0;
const ROW_INDENT: f32 = 12.0;
/// A menu line's leading icon or glyph (DIP), and the gap after it.
const MENU_ICON: f32 = 16.0;
const MENU_GLYPH: f32 = 14.0;
const MENU_GAP: f32 = 10.0;
/// Segoe Fluent Icons for the menus.
const GLYPH_PIN: char = '\u{E718}';
const GLYPH_UNPIN: char = '\u{E77A}';
const GLYPH_SETTINGS: char = '\u{E713}';
const GLYPH_OPEN: char = '\u{E8A7}';
const GLYPH_TASKBAR: char = '\u{E75B}';
const GLYPH_PAUSE: char = '\u{E769}';
const GLYPH_PLAY: char = '\u{E768}';
const GLYPH_REFRESH: char = '\u{E72C}';
const GLYPH_FOLDER: char = '\u{E8B7}';
const GLYPH_FILE: char = '\u{E7C3}';

/// A line of an app's right-click menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskLine {
    Pin,
    Unpin,
    CloseOne,
    CloseAll,
    /// Ends the app's programs, as Windows' taskbar can.
    EndTask,
}

impl TaskLine {
    fn label(self) -> &'static str {
        match self {
            TaskLine::Pin => k!("Pin to taskbar"),
            TaskLine::Unpin => k!("Unpin from taskbar"),
            TaskLine::CloseOne => k!("Close window"),
            TaskLine::CloseAll => k!("Close all windows"),
            TaskLine::EndTask => k!("End task"),
        }
    }

    fn glyph(self) -> char {
        match self {
            TaskLine::Pin => GLYPH_PIN,
            TaskLine::Unpin => GLYPH_UNPIN,
            TaskLine::CloseOne | TaskLine::CloseAll => GLYPH_CLOSE,
            TaskLine::EndTask => GLYPH_END,
        }
    }
}

/// An app's menu: pin or unpin, and close what is open; with `end_task`
/// (Windows' own switch for it), end it too.
fn task_lines(pinned: bool, windows: usize, end_task: bool) -> Vec<TaskLine> {
    let pin = if pinned { TaskLine::Unpin } else { TaskLine::Pin };
    let mut v = match windows {
        0 => vec![pin],
        1 => vec![pin, TaskLine::CloseOne],
        _ => vec![pin, TaskLine::CloseAll],
    };
    if windows > 0 && end_task {
        v.push(TaskLine::EndTask);
    }
    v
}

/// A line of the dock's own right-click menu: PixelPerch's commands (also on
/// the tray icon's menu, which can be hidden), with the dock's own between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DockLine {
    /// Install the update that is ready.
    Update,
    Settings,
    /// Pause the notch, or show it again while paused.
    Pause(bool),
    /// Turn the dock's auto-hide on or off.
    Autohide(bool),
    WindowsTaskbar,
    Restart,
    Quit,
}

impl DockLine {
    fn label(self) -> &'static str {
        match self {
            DockLine::Update => k!("Install update"),
            DockLine::Settings => k!("Settings"),
            DockLine::Pause(paused) => if paused { k!("Show notch") } else { k!("Pause notch") },
            DockLine::Autohide(on) => if on { k!("Turn auto-hide on") } else { k!("Turn auto-hide off") },
            DockLine::WindowsTaskbar => k!("Show Windows' taskbar"),
            DockLine::Restart => k!("Restart"),
            DockLine::Quit => k!("Quit"),
        }
    }

    fn glyph(self) -> Option<char> {
        match self {
            DockLine::Update => None,
            DockLine::Settings => Some(GLYPH_SETTINGS),
            DockLine::Pause(paused) => Some(if paused { GLYPH_PLAY } else { GLYPH_PAUSE }),
            DockLine::Autohide(on) => Some(if on { GLYPH_UNPIN } else { GLYPH_PIN }),
            DockLine::WindowsTaskbar => Some(GLYPH_TASKBAR),
            DockLine::Restart => Some(GLYPH_REFRESH),
            DockLine::Quit => Some(GLYPH_CLOSE),
        }
    }

    fn cmd(self) -> MenuCmd {
        match self {
            DockLine::Update => MenuCmd::Run(TrayCommand::Update),
            DockLine::Settings => MenuCmd::Run(TrayCommand::OpenSettings),
            DockLine::Pause(_) => MenuCmd::Run(TrayCommand::TogglePause),
            DockLine::Autohide(on) => MenuCmd::SetAutohide(on),
            DockLine::WindowsTaskbar => MenuCmd::Run(TrayCommand::ShowWindowsTaskbar),
            DockLine::Restart => MenuCmd::Run(TrayCommand::Restart),
            DockLine::Quit => MenuCmd::Run(TrayCommand::Quit),
        }
    }
}

/// The dock menu's lines, top to bottom: a ready update first, then
/// Settings and Pause, auto-hide, Windows' taskbar back while ours replaces
/// it, and Restart and Quit last.
fn dock_lines(paused: bool, hides: bool, windows_taskbar: bool, update: bool) -> Vec<DockLine> {
    let mut v = Vec::new();
    if update {
        v.push(DockLine::Update);
    }
    v.push(DockLine::Settings);
    v.push(DockLine::Pause(paused));
    v.push(DockLine::Autohide(!hides));
    if windows_taskbar {
        v.push(DockLine::WindowsTaskbar);
    }
    v.push(DockLine::Restart);
    v.push(DockLine::Quit);
    v
}

/// Whether "End task" is on in Windows (Settings, System, Advanced or For
/// developers). Newer Windows keeps it a key deeper than older.
fn windows_offers_end_task() -> bool {
    use crate::controls::registry::read_number;
    use windows::core::w;
    let name = w!("TaskbarEndTask");
    let now = read_number(w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced\TaskbarDeveloperSettings"), name);
    now.or_else(|| read_number(w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced"), name)) == Some(1)
}

/// The programs to end, each once, from the app's windows' (process id,
/// program path). Never PixelPerch (`own`), and never Explorer: that would
/// take the desktop and taskbar down; its windows are closed instead.
fn to_end(running: &[(u32, &str)], own: u32) -> Vec<u32> {
    let mut v: Vec<u32> = Vec::new();
    for &(pid, exe) in running {
        let explorer = exe.rsplit('\\').next().is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe"));
        if pid != 0 && pid != own && !explorer && !v.contains(&pid) {
            v.push(pid);
        }
    }
    v
}

/// Ends a program the person asked to end. Fails quietly for ones running
/// as administrator.
fn end_program(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    unsafe {
        match OpenProcess(PROCESS_TERMINATE, false, pid) {
            Ok(h) => {
                if let Err(e) = TerminateProcess(h, 1) {
                    log::debug(&format!("taskbar: end task failed: {e}"));
                }
                let _ = CloseHandle(h);
            }
            Err(e) => log::debug(&format!("taskbar: end task not allowed: {e}")),
        }
    }
}

/// Where to look for an app's icon, best first: its pin, its app id, its
/// program. For our own windows the program comes first: its embedded icon
/// is always current, unlike the package's logo.
fn icon_order(pin: Option<String>, entry: Option<String>, exe: &str, own_exe: &str, window: Option<String>) -> Vec<String> {
    let ours = !exe.is_empty() && exe.eq_ignore_ascii_case(own_exe);
    let mut v: Vec<String> = Vec::with_capacity(4);
    if ours {
        v.push(exe.to_string());
    }
    // A program with no icon inside: its window's own comes first (#49).
    v.extend(window.filter(|_| !ours));
    v.extend(pin);
    v.extend(entry);
    if !ours {
        v.push(exe.to_string());
    }
    v
}

/// What opens a running window's app: a packaged app or a browser's web app
/// (#54) by its id, else its program.
fn window_launch(w: &TaskWindow) -> Option<String> {
    match w.aumid.as_deref() {
        Some(id) if id.contains('!') || tasks::is_web_app(id) => Some(pins::entry_for_window(w)),
        _ if !w.exe.is_empty() => Some(w.exe.clone()),
        _ => Some(pins::entry_for_window(w)).filter(|e| !e.is_empty()),
    }
}

/// What a menu line does. Apps are named by group key: the list may change
/// while the menu is up.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum MenuCmd {
    TogglePin(String),
    CloseAll(String),
    EndTask(String),
    Open(String),
    Run(TrayCommand),
    SetAutohide(bool),
    /// Start this program (one already running then shows itself).
    Start(String),
    /// A line of an app's jump list, or its "open a new window" line.
    Launch(jumplist::Launch),
    /// Opens the app again (a new window when it's running).
    NewWindow(String),
    /// A list's title: not a command.
    Heading,
    /// Type with this keyboard layout.
    Language(isize),
}

pub(super) struct MenuItem {
    label: String,
    glyph: Option<char>,
    icon: Option<ID2D1Bitmap1>,
    /// The app in front, in the "more" list.
    bold: bool,
    cmd: MenuCmd,
    /// A thin line above it, under an app's jump list.
    rule: bool,
}

impl MenuItem {
    fn heading(label: String) -> MenuItem {
        MenuItem { label, glyph: None, icon: None, bold: false, cmd: MenuCmd::Heading, rule: false }
    }
}

/// A jump list's title in the menu.
fn heading_label(h: &jumplist::Heading) -> String {
    match h {
        jumplist::Heading::Named(s) => s.clone(),
        jumplist::Heading::Pinned => tr("Pinned").into(),
        jumplist::Heading::Recent => tr("Recent").into(),
        jumplist::Heading::Frequent => tr("Frequent").into(),
        jumplist::Heading::Tasks => tr("Tasks").into(),
    }
}

/// How wide a menu is: wider with an app's jump list in it.
fn menu_width(items: &[MenuItem]) -> f32 {
    if items.iter().any(|it| it.cmd == MenuCmd::Heading) { flyout::MENU_W_WIDE } else { flyout::MENU_W }
}

pub(super) fn now_ms() -> u64 {
    unsafe { GetTickCount64() }
}

/// An open flyout and what it shows.
pub(super) struct OpenFlyout {
    pub flyout: Flyout,
    /// The bar it hangs from, and its anchor (screen px).
    pub bar: usize,
    pub anchor: RectI,
    /// A windows flyout's windows, one per row.
    pub rows: Vec<isize>,
    /// A menu's lines.
    pub items: Vec<MenuItem>,
    pub hover: Option<RowHit>,
    /// Leave tracking is on.
    pub tracking: bool,
    /// The "^" flyout's icons, one per cell.
    pub tray: Vec<Icon>,
}

impl OpenFlyout {
    /// The "^" flyout with `tray`'s icons.
    pub fn tray(flyout: Flyout, bar: usize, anchor: RectI, tray: Vec<Icon>) -> OpenFlyout {
        OpenFlyout { flyout, bar, anchor, rows: Vec::new(), items: Vec::new(), hover: None, tracking: false, tray }
    }

    fn is_menu(&self) -> bool {
        matches!(self.flyout.kind, FlyoutKind::Menu(_))
    }

    fn is_overflow(&self) -> bool {
        self.flyout.kind == FlyoutKind::TrayOverflow
    }

    /// What is under a point (DIP), and the part a hover lights up.
    fn hit(&self, x: f32, y: f32) -> Option<(RowHit, RectF)> {
        if self.is_overflow() {
            let cells = flyout::overflow_cells(self.tray.len());
            let i = flyout::menu_hit(&cells, x, y)?;
            return Some((RowHit::Open(i), cells[i]));
        }
        if self.is_menu() {
            let rows = flyout::menu_rows(self.items.len(), menu_width(&self.items));
            let i = flyout::menu_hit(&rows, x, y)?;
            if self.items[i].cmd == MenuCmd::Heading {
                return None;
            }
            return Some((RowHit::Open(i), rows[i]));
        }
        let rows = flyout::row_rects(self.rows.len(), flyout::LIST_W);
        let h = flyout::row_hit(&rows, x, y)?;
        Some((h, flyout::hit_rect(&rows, h)?))
    }
}

impl Host {
    /// One button per app, for a bar at `scale`.
    pub(super) fn task_cells(&mut self, i: usize) -> Vec<TaskCell> {
        let scale = self.bars[i].monitor.scale;
        let px = icons::native_icon_px(ICON, scale);
        let large_px = LARGE_PX.max(icons::native_icon_px(ICON * 2.0, scale));
        let active = self.tasks.active();
        let groups = self.bar_groups(i);
        let mut out = Vec::with_capacity(groups.len());
        for g in &groups {
            let sources = self.icon_sources(g);
            let icon = self.icons.get(&self.dev, &g.key, &sources, px);
            let large = if self.cfg.zoom { self.icons.get(&self.dev, &g.key, &sources, large_px) } else { None };
            let unread = if self.cfg.badges { self.badges.count(&self.app_ids(g)) } else { 0 };
            out.push(TaskCell {
                icon,
                large,
                badge: badges::label(unread),
                running: !g.windows.is_empty(),
                active: active.is_some_and(|a| g.windows.contains(&a)),
                flashing: g.flashing,
            });
        }
        out
    }

    /// Whether each dock shows only its own screen's windows.
    pub(super) fn apart(&self) -> bool {
        self.cfg.apps == BarApps::Screen && self.bars.len() > 1
    }

    /// The apps dock `i` shows, in order (a button's number is its index).
    pub(super) fn bar_groups(&self, i: usize) -> Vec<Group> {
        if !self.apart() {
            return self.tasks.groups().to_vec();
        }
        let id = &self.bars[i].monitor.id;
        // A window not placed yet shows everywhere rather than nowhere.
        tasks::on_screen(self.tasks.groups(), |w| self.screens.get(&w).is_none_or(|s| s == id))
    }

    /// The ids (lower case) an app's notifications can carry.
    pub(super) fn app_ids(&self, g: &Group) -> Vec<String> {
        let pin = self.pin_entry(g).and_then(|e| match pins::pin_target(&e) {
            PinTarget::App(id) => Some(id),
            PinTarget::Path(_) => None,
        });
        let windows = g.windows.iter().filter_map(|h| self.tasks.window(*h)).flat_map(|w| [w.aumid.clone(), w.taskbar_id.clone()]).flatten();
        windows.chain(pin).chain([g.key.clone()]).map(|s| s.to_lowercase()).collect()
    }

    /// The app in front has shown what it had to say.
    pub(super) fn saw_active(&mut self) {
        let g = self.tasks.active().and_then(|a| self.tasks.group_of(a)).map(|k| self.tasks.groups()[k].clone());
        if let Some(g) = g {
            let ids = self.app_ids(&g);
            self.badges.saw(&ids);
        }
    }

    /// Win and a digit: app `n`, on the main dock.
    pub(super) fn on_number(&mut self, n: usize, new_window: bool) {
        let Some(i) = self.tray_bar() else { return };
        let Some(g) = self.bar_groups(i).get(n).cloned() else { return };
        self.close_peek();
        match tasks::number_action(&g, self.tasks.active()) {
            _ if new_window => self.launch_group(&g),
            TaskClick::Launch | TaskClick::Choose => self.launch_group(&g),
            TaskClick::Activate(h) => winwatch::activate(h),
            TaskClick::Minimize(h) => winwatch::minimize(h),
        }
    }

    fn pin_entry(&self, g: &Group) -> Option<String> {
        let slot = g.pin?;
        self.cfg.pinned.as_ref()?.get(slot).cloned()
    }

    pub(super) fn first_window(&self, g: &Group) -> Option<&TaskWindow> {
        g.windows.first().and_then(|h| self.tasks.window(*h))
    }

    /// Where an app's icon can come from, best first.
    fn icon_sources(&self, g: &Group) -> Vec<String> {
        let own = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        match self.first_window(g) {
            Some(w) => {
                let window = (!icons::has_icon(&w.exe)).then(|| icons::window_source(w.hwnd));
                let mut v = icon_order(self.pin_entry(g), Some(pins::entry_for_window(w)), &w.exe, &own, window);
                // As on Windows: the icon the window asks for (a Chrome
                // profile's, with its picture), unless it's under a pin.
                if let Some(icon) = self.own_relaunch(g).and_then(jumplist::relaunch_icon) {
                    v.insert(0, icon);
                }
                v
            }
            None => self.pin_entry(g).into_iter().collect(),
        }
    }

    /// The window whose relaunch details (icon, name, command) the button
    /// takes, as Windows' taskbar does: an unpinned app's first window,
    /// when it names its own app id (they come with one).
    fn own_relaunch(&self, g: &Group) -> Option<isize> {
        let w = self.first_window(g).filter(|_| g.pin.is_none())?;
        w.aumid.as_ref().filter(|a| !a.is_empty()).map(|_| w.hwnd)
    }

    /// What opens the app (and what pinning it saves): its pin, else its
    /// packaged app id, else its program.
    pub(super) fn launch_entry(&self, g: &Group) -> Option<String> {
        if let Some(e) = self.pin_entry(g) {
            return Some(e);
        }
        window_launch(self.first_window(g)?)
    }

    /// The app's name as Start shows it, else its window's title, else its
    /// program's.
    fn group_name(&self, g: &Group) -> String {
        if let Some(name) = self.own_relaunch(g).and_then(|h| jumplist::relaunch(h)?.1) {
            return name;
        }
        let shell = self
            .pin_entry(g)
            .into_iter()
            .chain(self.first_window(g).map(pins::entry_for_window))
            .filter(|e| matches!(pins::pin_target(e), PinTarget::App(_)) || e.to_lowercase().ends_with(".lnk"))
            .find_map(|e| icons::shell_name(&e));
        shell
            .or_else(|| self.first_window(g).map(|w| w.title.clone()).filter(|t| !t.is_empty()))
            .or_else(|| self.pin_entry(g).and_then(|e| icons::shell_name(&e)))
            .or_else(|| self.first_window(g).and_then(|w| std::path::Path::new(&w.exe).file_stem().map(|s| s.to_string_lossy().into_owned())))
            .unwrap_or_else(|| g.key.clone())
    }

    /// A left click on app `g` (anchor: its button on screen, for the
    /// windows flyout).
    pub(super) fn click_task(&mut self, i: usize, g: usize, anchor: Option<RectI>) {
        let Some(group) = self.bar_groups(i).get(g).cloned() else { return };
        match click_action(&group, self.tasks.active()) {
            TaskClick::Launch => self.launch_group(&group),
            TaskClick::Activate(h) => winwatch::activate(h),
            TaskClick::Minimize(h) => winwatch::minimize(h),
            TaskClick::Choose => {
                // More windows than fit as previews are listed instead.
                if let Some(a) = anchor
                    && !(g < self.bars[i].shown_tasks() && self.show_peek(i, g))
                {
                    self.toggle_windows_flyout(i, &group.key, a);
                }
            }
        }
    }

    /// Opens the app (a new window when it's running).
    pub(super) fn launch_group(&self, g: &Group) {
        // A window that says how it's reopened (Chrome: in its profile).
        if let Some((l, _)) = self.own_relaunch(g).and_then(jumplist::relaunch) {
            jumplist::launch(&l);
            return;
        }
        let Some(e) = self.launch_entry(g) else { return };
        if !pins::launch(&e)
            && let Some(w) = self.first_window(g)
            && !w.exe.is_empty()
            && w.exe != e
        {
            pins::launch(&w.exe);
        }
    }

    /// The app's jump list as Windows' taskbar shows it: its lists, each
    /// under its title, then a line that opens the app again. A window that
    /// says how it is reopened (Chrome: with its profile) gets a line of its
    /// own, so each open profile can be opened again from here.
    /// The app's jump list in at most `room` rows, then the lines that open it.
    fn jump_lines(&mut self, i: usize, g: &Group, room: usize) -> Vec<MenuItem> {
        let pin = self.pin_entry(g);
        let w = self.first_window(g).cloned();
        // The id the taskbar would file it under: the window's own, else the
        // one Windows made for its program, else the pin's.
        let id = w
            .as_ref()
            .and_then(|w| w.aumid.clone().or_else(|| w.taskbar_id.clone()).or_else(|| jumplist::window_app_id(w.hwnd)))
            .or_else(|| pin.as_deref().and_then(|p| pins::keys_for(p).aumid))
            .or_else(|| pin.as_deref().filter(|p| p.to_lowercase().ends_with(".lnk")).and_then(jumplist::shortcut_app_id))
            .or_else(|| jumplist::app_id(None, pin.as_deref(), w.as_ref().map_or("", |w| w.exe.as_str())));
        let px = icons::native_icon_px(MENU_ICON, self.bars[i].monitor.scale);
        // As on Windows: a pinned app opens as its pin does (Chrome's shows
        // its profile picker); only an app that isn't pinned opens as its
        // windows say.
        let mut opens: Vec<(jumplist::Launch, Option<String>)> = Vec::new();
        for h in g.windows.iter().filter(|_| g.pin.is_none()) {
            if let Some(r) = jumplist::relaunch(*h)
                && !opens.iter().any(|o| o.0 == r.0)
            {
                opens.push(r);
            }
        }
        // Lists that don't fit the screen give up lines, as on Windows.
        let sections = id.map(|id| jumplist::sections(&id)).unwrap_or_default();
        let sizes: Vec<(usize, bool)> = sections.iter().map(|s| (s.lines.len(), s.heading == jumplist::Heading::Tasks)).collect();
        let keep = flyout::fit_lists(&sizes, room.saturating_sub(opens.len().max(1)));
        let mut items = Vec::new();
        for (s, keep) in sections.into_iter().zip(keep).filter(|(_, k)| *k > 0) {
            items.push(MenuItem::heading(heading_label(&s.heading)));
            for l in s.lines.into_iter().take(keep) {
                let icon = self.icons.get(&self.dev, &format!("jump:{}", l.icon.to_lowercase()), std::slice::from_ref(&l.icon), px);
                items.push(MenuItem { label: l.name, glyph: Some(if l.folder { GLYPH_FOLDER } else { GLYPH_FILE }), icon, bold: false, cmd: MenuCmd::Launch(l.launch), rule: false });
            }
        }
        let sources = self.icon_sources(g);
        let app_icon = self.icons.get(&self.dev, &g.key, &sources, px);
        let name = self.group_name(g);
        let first = items.len();
        if opens.is_empty() {
            items.push(MenuItem { label: name, glyph: Some(GLYPH_OPEN), icon: app_icon, bold: false, cmd: MenuCmd::NewWindow(g.key.clone()), rule: false });
        } else {
            for (launch, label) in opens {
                items.push(MenuItem { label: label.unwrap_or_else(|| name.clone()), glyph: Some(GLYPH_OPEN), icon: app_icon.clone(), bold: false, cmd: MenuCmd::Launch(launch), rule: false });
            }
        }
        if first > 0 {
            items[first].rule = true;
        }
        items
    }

    /// Right click on app `g`: its jump list and a line that opens it, then
    /// pin or unpin, and close its windows.
    pub(super) fn task_menu(&mut self, i: usize, g: usize) {
        let Some(group) = self.bar_groups(i).get(g).cloned() else { return };
        let key = group.key.clone();
        let Some(anchor) = self.bars[i].part_on_screen(BarHit::Task(g)) else { return };
        let lines = task_lines(group.pin.is_some(), group.windows.len(), windows_offers_end_task());
        let room = flyout::menu_room(anchor, self.bars[i].monitor.rect, self.bars[i].monitor.scale, self.side);
        let mut items = self.jump_lines(i, &group, room.saturating_sub(lines.len()));
        items.extend(lines
            .into_iter()
            .map(|l| MenuItem {
                label: tr(l.label()).to_string(),
                glyph: Some(l.glyph()),
                icon: None,
                bold: false,
                rule: false,
                cmd: match l {
                    TaskLine::Pin | TaskLine::Unpin => MenuCmd::TogglePin(key.clone()),
                    TaskLine::CloseOne | TaskLine::CloseAll => MenuCmd::CloseAll(key.clone()),
                    TaskLine::EndTask => MenuCmd::EndTask(key.clone()),
                },
            }));
        self.toggle_menu(i, MenuOf::Task(key), items, Some(anchor));
    }

    /// The apps that didn't fit, with their icons; picking one acts like a
    /// click on it.
    pub(super) fn more_menu(&mut self, i: usize) {
        let shown = self.bars[i].shown_tasks();
        let hidden: Vec<Group> = self.bar_groups(i).into_iter().skip(shown).collect();
        if hidden.is_empty() {
            return;
        }
        let px = icons::native_icon_px(MENU_ICON, self.bars[i].monitor.scale);
        let active = self.tasks.active();
        let mut items = Vec::with_capacity(hidden.len());
        for g in &hidden {
            let sources = self.icon_sources(g);
            let icon = self.icons.get(&self.dev, &g.key, &sources, px);
            items.push(MenuItem {
                label: self.group_name(g),
                glyph: None,
                icon,
                bold: active.is_some_and(|a| g.windows.contains(&a)),
                cmd: MenuCmd::Open(g.key.clone()),
                rule: false,
            });
        }
        let anchor = self.bars[i].part_on_screen(BarHit::More);
        self.toggle_menu(i, MenuOf::More, items, anchor);
    }

    /// The keyboard languages, the one in use in bold; picking one switches.
    pub(super) fn lang_menu(&mut self, i: usize) {
        // The menu takes the focus: the switch goes to the app in front now.
        let front = winwatch::foreground().filter(|h| !self.is_ours(*h)).or(self.front);
        self.lang_target = front.unwrap_or_default();
        let items = lang::rows(&lang::installed(), lang::current_hkl())
            .into_iter()
            .map(|(hkl, label, bold)| MenuItem { label, glyph: None, icon: None, bold, cmd: MenuCmd::Language(hkl), rule: false })
            .collect();
        let anchor = self.bars[i].part_on_screen(BarHit::Lang);
        self.toggle_menu(i, MenuOf::Lang, items, anchor);
    }

    /// Right click on the dock itself, at (`x`, `y`) in bar `i` (client px).
    /// PixelPerch's own commands are here as well as on the tray icon, so the
    /// icon can be hidden without losing Settings, Pause, Restart and Quit.
    pub(super) fn dock_menu(&mut self, i: usize, x: i32, y: i32) {
        let hides = self.cfg.hiding() != BarHide::Off;
        let update = matches!(crate::update::status(), crate::update::Status::Ready(_));
        let items = dock_lines(super::paused(), hides, super::enabled(), update)
            .into_iter()
            .map(|l| MenuItem { label: tr(l.label()).into(), glyph: l.glyph(), icon: None, bold: l == DockLine::Update, cmd: l.cmd(), rule: false })
            .collect();
        let b = &self.bars[i];
        let anchor = geometry::pointer_anchor(b.rect, b.rect.left + x, b.rect.top + y, b.side.is_vertical());
        self.toggle_menu(i, MenuOf::Dock, items, Some(anchor));
    }

    /// Right click on a tray icon whose app can't be reached for its own menu.
    pub(super) fn silent_menu(&mut self, i: usize, icon: &Icon, anchor: Option<RectI>) {
        let open = MenuItem { label: tr("Open").into(), glyph: Some(GLYPH_OPEN), icon: None, bold: false, cmd: MenuCmd::Start(icon.exe.clone()), rule: false };
        self.toggle_menu(i, MenuOf::Tray(icon.id), vec![open], anchor);
    }

    /// Opens a glass menu beside `anchor`, or closes it when it's already
    /// open (or only just closed).
    fn toggle_menu(&mut self, i: usize, of: MenuOf, items: Vec<MenuItem>, anchor: Option<RectI>) {
        let Some(anchor) = anchor else { return };
        let kind = FlyoutKind::Menu(of);
        if self.flyout.as_ref().is_some_and(|f| f.flyout.kind == kind) {
            self.close_flyout();
            return;
        }
        let last = self.last_close.as_ref().map(|(k, t)| (k, *t));
        if !flyout::should_reopen(last, &kind, now_ms()) {
            return;
        }
        let size = flyout::menu_size(items.len(), menu_width(&items));
        match Flyout::open(&self.dev, &self.theme, kind, anchor, &self.bars[i].monitor, self.side, size) {
            Ok(f) => {
                let open = OpenFlyout { flyout: f, bar: i, anchor, rows: Vec::new(), items, hover: None, tracking: false, tray: Vec::new() };
                self.draw_menu(&open);
                open.flyout.show();
                self.replace_flyout(open);
            }
            Err(e) => log::debug(&format!("taskbar menu failed: {e}")),
        }
    }

    fn draw_menu(&self, f: &OpenFlyout) {
        let rows = flyout::menu_rows(f.items.len(), menu_width(&f.items));
        let theme = &self.theme;
        let res = f.flyout.draw(&self.dev, &self.text, theme, |p| {
            for (r, it) in rows.iter().zip(&f.items) {
                if it.rule {
                    let mut c = theme.subtext;
                    c.3 /= 3;
                    p.round_rect(RectF { x: r.x + ROW_INDENT / 2.0, y: r.y, w: r.w - ROW_INDENT, h: 1.0 }, 0.0, c);
                }
                if it.cmd == MenuCmd::Heading {
                    let st = TextStyle { size: HEADING_TEXT, weight: 600, color: theme.subtext, align: Align::Left, ..TextStyle::default() };
                    p.text(&it.label, RectF { x: r.x + ROW_INDENT, w: r.w - 2.0 * ROW_INDENT, y: r.y + 4.0, ..*r }, &st);
                    continue;
                }
                let lead = RectF { x: r.x + ROW_INDENT, y: r.y + (r.h - MENU_ICON) / 2.0, w: MENU_ICON, h: MENU_ICON };
                if let Some(bmp) = &it.icon {
                    p.crisp_image(bmp, lead);
                } else if let Some(g) = it.glyph {
                    p.icon(g, lead, MENU_GLYPH, theme.text);
                }
                let st = TextStyle { size: ROW_TEXT, weight: if it.bold { 600 } else { 400 }, color: theme.text, align: Align::Left, ..TextStyle::default() };
                let tx = lead.x + MENU_ICON + MENU_GAP;
                p.text(&it.label, RectF { x: tx, w: r.x + r.w - tx - ROW_INDENT, ..*r }, &st);
            }
        });
        if let Err(e) = res {
            log::debug(&format!("taskbar menu draw failed: {e}"));
        }
    }

    /// Saves one of the dock's settings; the change arrives with the config.
    pub(super) fn save(&self, key: &str, value: &str) {
        if let Err(e) = save_key("taskbar", key, value) {
            log::debug(&format!("taskbar: {e}"));
        }
    }

    /// Does what a menu line says.
    fn run_menu(&mut self, i: usize, cmd: MenuCmd) {
        let groups = self.bar_groups(i);
        let find = |key: &str| groups.iter().position(|g| g.key == key);
        match cmd {
            MenuCmd::TogglePin(key) => {
                if let Some(g) = find(&key) {
                    self.toggle_pin(&groups[g]);
                }
            }
            MenuCmd::CloseAll(key) => {
                if let Some(g) = find(&key) {
                    groups[g].windows.iter().for_each(|w| winwatch::close(*w));
                }
            }
            MenuCmd::EndTask(key) => {
                if let Some(g) = find(&key) {
                    self.end_task(&groups[g]);
                    self.sweep_tray_soon(self.bars[i].hwnd);
                }
            }
            MenuCmd::Open(key) => {
                if let Some(g) = find(&key) {
                    let anchor = self.bars[i].part_on_screen(BarHit::More);
                    self.click_task(i, g, anchor);
                }
            }
            MenuCmd::Run(c) => self.tx.send(AppEvent::Run(c)),
            MenuCmd::Start(exe) => crate::controls::system::open(&exe),
            MenuCmd::Launch(l) => jumplist::launch(&l),
            MenuCmd::NewWindow(key) => {
                if let Some(g) = find(&key) {
                    self.launch_group(&groups[g]);
                }
            }
            MenuCmd::Heading => {}
            MenuCmd::SetAutohide(on) => self.save("autohide", if on { "true" } else { "false" }),
            MenuCmd::Language(hkl) => {
                lang::switch_to(self.lang_target, hkl);
                // The app takes it a moment later; the label follows then.
                unsafe {
                    SetTimer(Some(self.bars[i].hwnd), TIMER_LANG, LANG_MS, None);
                }
            }
        }
    }

    /// Ends the app's programs; Explorer's windows are only closed.
    fn end_task(&self, g: &Group) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::Threading::GetCurrentProcessId;
        use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
        let running: Vec<(u32, &str, isize)> = g
            .windows
            .iter()
            .map(|&h| {
                let mut pid = 0u32;
                unsafe {
                    GetWindowThreadProcessId(HWND(h as *mut _), Some(&mut pid));
                }
                (pid, self.tasks.window(h).map_or("", |w| w.exe.as_str()), h)
            })
            .collect();
        let pids: Vec<(u32, &str)> = running.iter().map(|&(p, e, _)| (p, e)).collect();
        let ending = to_end(&pids, unsafe { GetCurrentProcessId() });
        for &(pid, _, h) in &running {
            if !ending.contains(&pid) {
                winwatch::close(h);
            }
        }
        ending.into_iter().for_each(end_program);
    }

    fn toggle_pin(&mut self, g: &Group) {
        let list = self.cfg.pinned.clone().unwrap_or_default();
        let unpinned = g.pin.and_then(|slot| list.get(slot).cloned());
        let new = match g.pin {
            Some(slot) => pins::pinned_without(&list, slot),
            None => match self.launch_entry(g) {
                Some(e) => pins::pinned_with(&list, &e),
                None => return,
            },
        };
        self.set_pinned(new);
        // Off Windows' own taskbar too, or Start still offers to unpin it (#38).
        if let Some(entry) = unpinned {
            let done = pins::unpin_from_windows(&entry);
            log::debug(&format!("taskbar: unpinned in Windows too: {done}"));
        }
    }

    /// Saves the pins and shows them at once (the config reload that
    /// follows then changes nothing).
    pub(super) fn set_pinned(&mut self, list: Vec<String>) {
        if let Err(e) = save_key("taskbar", "pinned", &toml_array(&list)) {
            log::debug(&format!("taskbar: {e}"));
            return;
        }
        self.cfg.pinned = Some(list);
        self.load_pins();
        self.redraw_all();
    }

    fn group_windows(&self, key: &str) -> Vec<isize> {
        self.tasks.groups().iter().find(|g| g.key == key).map(|g| g.windows.iter().take(MAX_ROWS).copied().collect()).unwrap_or_default()
    }

    /// A click on an app with several windows: opens its list, or closes it
    /// when it's already open (or only just closed).
    fn toggle_windows_flyout(&mut self, i: usize, key: &str, anchor: RectI) {
        let kind = FlyoutKind::Windows(key.to_string());
        if self.flyout.as_ref().is_some_and(|f| f.flyout.kind == kind) {
            self.close_flyout();
            return;
        }
        let last = self.last_close.as_ref().map(|(k, t)| (k, *t));
        if flyout::should_reopen(last, &kind, now_ms()) {
            self.show_windows_flyout(i, key, anchor);
        }
    }

    /// Opens (or replaces) the windows list of app `key`.
    fn show_windows_flyout(&mut self, i: usize, key: &str, anchor: RectI) {
        let rows = self.group_windows(key);
        if rows.is_empty() {
            self.close_flyout();
            return;
        }
        let size = (flyout::LIST_W, flyout::list_height(rows.len()));
        let kind = FlyoutKind::Windows(key.to_string());
        match Flyout::open(&self.dev, &self.theme, kind, anchor, &self.bars[i].monitor, self.side, size) {
            Ok(f) => {
                let open = OpenFlyout { flyout: f, bar: i, anchor, rows, items: Vec::new(), hover: None, tracking: false, tray: Vec::new() };
                self.draw_windows_flyout(&open);
                open.flyout.show();
                self.replace_flyout(open);
            }
            Err(e) => log::debug(&format!("taskbar flyout failed: {e}")),
        }
    }

    fn draw_windows_flyout(&self, f: &OpenFlyout) {
        let rows = flyout::row_rects(f.rows.len(), flyout::LIST_W);
        let active = self.tasks.active();
        let items: Vec<(String, bool)> =
            f.rows.iter().map(|h| (self.tasks.window(*h).map(|w| w.title.clone()).unwrap_or_default(), Some(*h) == active)).collect();
        let theme = &self.theme;
        let res = f.flyout.draw(&self.dev, &self.text, theme, |p| {
            for (r, (title, front)) in rows.iter().zip(&items) {
                let st = TextStyle {
                    size: ROW_TEXT,
                    weight: if *front { 600 } else { 400 },
                    color: theme.text,
                    align: Align::Left,
                    ..TextStyle::default()
                };
                let text = RectF { x: r.x + ROW_INDENT, w: r.w - ROW_INDENT - flyout::CLOSE_W, ..*r };
                p.text(if title.is_empty() { tr("Untitled window") } else { title }, text, &st);
                let close = RectF { x: r.x + r.w - flyout::CLOSE_W, w: flyout::CLOSE_W, ..*r };
                p.icon(GLYPH_CLOSE, close, CLOSE_SIZE, theme.subtext);
            }
        });
        if let Err(e) = res {
            log::debug(&format!("taskbar flyout draw failed: {e}"));
        }
    }

    /// The tip of app button `g`: its window's title, or how many it has.
    pub(super) fn task_tip(&self, i: usize, g: usize) -> String {
        let Some(group) = self.bar_groups(i).get(g).cloned() else { return String::new() };
        let name = self.group_name(&group);
        match group.windows.as_slice() {
            [] => name,
            [one] => self.tasks.window(*one).map(|w| w.title.clone()).filter(|t| !t.is_empty()).unwrap_or(name),
            many => trf("{} — {} windows", &[&name, &many.len()]),
        }
    }

    /// Keeps an open windows list in step with the app's windows.
    pub(super) fn refresh_flyout(&mut self) {
        let Some(f) = &self.flyout else { return };
        let FlyoutKind::Windows(key) = &f.flyout.kind else { return };
        let rows = self.group_windows(key);
        if rows == f.rows {
            self.draw_windows_flyout(f);
        } else if rows.len() < 2 {
            // Nothing left to choose between.
            self.close_flyout();
        } else {
            let (i, anchor, key) = (f.bar, f.anchor, key.clone());
            self.show_windows_flyout(i, &key, anchor);
        }
    }

    /// Puts `open` up in place of any flyout showing (which fades away).
    pub(super) fn replace_flyout(&mut self, open: OpenFlyout) {
        if let Some(old) = self.flyout.replace(open) {
            self.fade(old.flyout);
        }
    }

    /// Closes the flyout, remembering it so a click on its button right
    /// after doesn't reopen it.
    pub(super) fn close_flyout(&mut self) {
        if let Some(f) = self.flyout.take() {
            let was_tray = f.is_overflow();
            self.last_close = Some((f.flyout.kind.clone(), now_ms()));
            self.fade(f.flyout);
            // The "^" points back into the screen.
            if was_tray && let Some(i) = self.tray_bar() {
                self.redraw(i);
            }
        }
    }

    /// Lets a closed flyout shrink and fade before its window goes.
    fn fade(&mut self, f: Flyout) {
        f.fade_out();
        self.fading.push(f);
        if let Some(b) = self.bars.first() {
            unsafe {
                SetTimer(Some(b.hwnd), TIMER_FADE, flyout::FADE_MS, None);
            }
        }
    }

    /// The fade is over: the closed flyouts' windows go.
    pub(super) fn drop_faded(&mut self) {
        self.fading.clear();
        if let Some(b) = self.bars.first() {
            unsafe {
                let _ = KillTimer(Some(b.hwnd), TIMER_FADE);
            }
        }
    }

    /// Messages for the open flyout's window.
    pub(super) fn on_flyout(&mut self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let overflow = self.flyout.as_ref().is_some_and(OpenFlyout::is_overflow);
        let icon_at = |f: &OpenFlyout| {
            let (px, py) = point(lp);
            let (x, y) = f.flyout.to_dip(px, py);
            match f.hit(x, y) {
                Some((RowHit::Open(k), _)) => Some(k),
                _ => None,
            }
        };
        match msg {
            WM_LBUTTONDOWN if overflow => {
                let icon = self.flyout.as_ref().and_then(icon_at);
                self.flyout_press(icon, point(lp));
            }
            WM_MOUSEMOVE if overflow && wp.0 & MK_LBUTTON.0 as usize != 0 && self.flyout_press.is_some() => {
                let f = self.flyout.as_ref()?;
                let (hwnd, over) = (f.flyout.hwnd, icon_at(f));
                self.flyout_drag(hwnd, point(lp), over);
            }
            // The end of a drag isn't a click.
            WM_LBUTTONUP if overflow && self.flyout_release() => {}
            WM_CAPTURECHANGED if overflow => {
                self.flyout_release();
            }
            WM_MOUSEMOVE => {
                self.flyout_press = None;
                let f = self.flyout.as_mut()?;
                let (px, py) = point(lp);
                let (x, y) = f.flyout.to_dip(px, py);
                let found = f.hit(x, y);
                let hit = found.map(|(h, _)| h);
                if !f.tracking {
                    let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: f.flyout.hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut t);
                    }
                    f.tracking = true;
                }
                if hit != f.hover {
                    f.hover = hit;
                    f.flyout.show_hover(found.map(|(_, r)| r), &self.theme);
                }
            }
            WM_MOUSELEAVE => {
                let f = self.flyout.as_mut()?;
                f.tracking = false;
                if f.hover.take().is_some() {
                    f.flyout.show_hover(None, &self.theme);
                }
            }
            WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_RBUTTONUP if self.flyout.as_ref().is_some_and(OpenFlyout::is_overflow) => {
                self.overflow_click(msg, lp);
            }
            WM_LBUTTONUP => {
                let f = self.flyout.as_ref()?;
                let (px, py) = point(lp);
                let (x, y) = f.flyout.to_dip(px, py);
                let hit = f.hit(x, y).map(|(h, _)| h);
                if f.is_menu() {
                    if let Some(RowHit::Open(k)) = hit
                        && let Some(cmd) = f.items.get(k).map(|it| it.cmd.clone())
                    {
                        let bar = f.bar;
                        self.close_flyout();
                        self.run_menu(bar, cmd);
                    }
                    return Some(LRESULT(0));
                }
                match hit {
                    Some(RowHit::Open(r)) => {
                        // Activate first, while the flyout still holds the focus.
                        winwatch::activate(f.rows[r]);
                        self.close_flyout();
                    }
                    Some(RowHit::Close(r)) => winwatch::close(f.rows[r]),
                    None => {}
                }
            }
            WM_CLOSE => self.close_flyout(),
            _ => return None,
        }
        Some(LRESULT(0))
    }

    /// `HSHELL_GETMINRECT`: a window is minimising; it animates into its
    /// app's button on the first dock (or into "more").
    pub(super) fn min_rect(&self, lp: isize) -> LRESULT {
        let info = lp as *mut SHELLHOOKINFO;
        if info.is_null() {
            return LRESULT(0);
        }
        // SAFETY: for HSHELL_GETMINRECT, lParam is a SHELLHOOKINFO Windows
        // keeps alive for this call.
        let hwnd = unsafe { (*info).hwnd.0 as isize };
        let Some(bar) = self.bars.first() else { return LRESULT(0) };
        let Some(g) = self.tasks.group_of(hwnd) else { return LRESULT(0) };
        let part = if g < bar.shown_tasks() { BarHit::Task(g) } else { BarHit::More };
        let Some(r) = bar.part_on_screen(part) else { return LRESULT(0) };
        unsafe {
            (*info).rc = RECT { left: r.left, top: r.top, right: r.right, bottom: r.bottom };
        }
        LRESULT(1)
    }

    /// Whether `h` is one of our own windows (their activation isn't a
    /// window change for the dock).
    pub(super) fn is_ours(&self, h: isize) -> bool {
        self.bars.iter().any(|b| b.hwnd.0 as isize == h)
            || self.peek.as_ref().is_some_and(|p| p.hwnd.0 as isize == h)
            || self.flyout.as_ref().is_some_and(|f| f.flyout.hwnd.0 as isize == h)
            || self.fading.iter().any(|f| f.hwnd.0 as isize == h)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_web_app_opens_as_itself_and_not_its_browser() {
        let chrome = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
        let win = |aumid: Option<&str>| TaskWindow { hwnd: 1, title: String::new(), aumid: aumid.map(String::from), taskbar_id: None, exe: chrome.into() };
        assert_eq!(window_launch(&win(Some("Chrome._crx_abcdefghijklmnop"))), Some(r"shell:AppsFolder\Chrome._crx_abcdefghijklmnop".to_string()));
        assert_eq!(window_launch(&win(Some("Chrome"))), Some(chrome.to_string()));
        assert_eq!(window_launch(&win(None)), Some(chrome.to_string()));
    }

    use super::*;

    #[test]
    fn our_own_windows_take_the_icon_from_our_program() {
        let own = r"E:\app\pixelperch.exe";
        let pkg = r"shell:AppsFolder\PixelPerch!App".to_string();
        // Someone else's app: pin, then its app id, then its program.
        assert_eq!(
            icon_order(Some("pin".into()), Some(pkg.clone()), r"C:\x.exe", own, None),
            ["pin".to_string(), pkg.clone(), r"C:\x.exe".to_string()]
        );
        // Ours (any letter case): the program first.
        assert_eq!(icon_order(None, Some(pkg), r"e:\APP\PixelPerch.exe", own, None)[0], r"e:\APP\PixelPerch.exe");
    }

    #[test]
    fn an_app_whose_program_has_no_icon_shows_its_windows_own() {
        // Avalonia apps set their icon on the window only (#49).
        let own = r"E:\app\pixelperch.exe";
        let v = icon_order(Some("pin".into()), Some("entry".into()), r"C:\game.exe", own, Some("window:7".into()));
        assert_eq!(v, ["window:7", "pin", "entry", r"C:\game.exe"]);
    }

    #[test]
    fn an_apps_menu_offers_pinning_and_closing_what_is_open() {
        assert_eq!(task_lines(false, 0, false), [TaskLine::Pin]);
        assert_eq!(task_lines(true, 1, false), [TaskLine::Unpin, TaskLine::CloseOne]);
        assert_eq!(task_lines(false, 3, false), [TaskLine::Pin, TaskLine::CloseAll]);
        assert_eq!((TaskLine::Unpin.label(), TaskLine::CloseAll.label()), ("Unpin from taskbar", "Close all windows"));
    }

    #[test]
    fn end_task_is_offered_only_when_windows_offers_it_and_something_runs() {
        assert_eq!(task_lines(false, 1, true), [TaskLine::Pin, TaskLine::CloseOne, TaskLine::EndTask]);
        assert_eq!(task_lines(true, 0, true), [TaskLine::Unpin], "nothing running to end");
        assert_eq!(TaskLine::EndTask.label(), "End task");
    }

    #[test]
    fn the_dock_menu_keeps_pixelperchs_commands_for_a_hidden_tray_icon() {
        // No update ready, notch showing, auto-hide on, our bar replacing Windows'.
        assert_eq!(
            dock_lines(false, true, true, false),
            [
                DockLine::Settings,
                DockLine::Pause(false),
                DockLine::Autohide(false),
                DockLine::WindowsTaskbar,
                DockLine::Restart,
                DockLine::Quit
            ]
        );
        // A ready update goes first; a paused notch offers to show again.
        let lines = dock_lines(true, false, false, true);
        assert_eq!(lines[0], DockLine::Update);
        assert!(lines.contains(&DockLine::Pause(true)));
        assert!(lines.contains(&DockLine::Autohide(true)));
        // Windows' taskbar is offered only while ours replaces it.
        assert!(!lines.contains(&DockLine::WindowsTaskbar));
        assert_eq!((DockLine::Pause(true).label(), DockLine::Pause(false).label()), ("Show notch", "Pause notch"));
        // Settings, Restart and Quit are always there, Restart and Quit last.
        assert_eq!(lines[lines.len() - 2..], [DockLine::Restart, DockLine::Quit]);
    }

    #[test]
    fn end_task_never_ends_pixelperch_or_explorer_and_ends_each_program_once() {
        let running = [(10, "C:\\A\\app.exe"), (10, "C:\\A\\app.exe"), (11, "C:\\A\\app.exe"), (7, "C:\\Windows\\Explorer.EXE"), (5, "E:\\pp\\pixelperch.exe")];
        assert_eq!(to_end(&running, 5), [10, 11]);
    }
}
