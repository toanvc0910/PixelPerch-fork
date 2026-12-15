//! An app's jump list, as Windows' own taskbar shows it on a right click:
//! the lists the app wrote itself (VS Code's "Recent Folders", Chrome's
//! "Most visited", its tasks), and the recent or frequent files Windows
//! keeps for it.
//!
//! What an app writes with `ICustomDestinationList` has no reading API. It is
//! kept in `Recent\CustomDestinations\<hash of the app id>.customDestinations-ms`:
//! a header, then categories, each ending with `0xBABFFBAB`:
//! - 0: a list of the app's own, `u16` name length, the name (UTF-16), `u32` count, items;
//! - 1: a list Windows keeps, `u32` 1 = frequent, 2 = recent;
//! - 2: tasks, `u32` count, items.
//!
//! An item is a class id, then that object as `IPersistStream` saved it.
//! Only shell links are read: a list with anything else ends there. A Store
//! app's links point at the app itself (`shell:AppsFolder\<id>`) with
//! arguments for it, and their icons are `ms-appx:`/`ms-appdata:` pictures.
//! Windows' own lists come from `IApplicationDocumentLists`; what the user
//! pinned to the list is only in `Recent\AutomaticDestinations\<hash>
//! .automaticDestinations-ms`, a compound file: `DestList` indexes it (see
//! `dest_list`) and each entry's link is a stream of its own.
//!
//! A program that names no app id of its own gets one from Windows, made
//! from its path. `IApplicationResolver` (undocumented, what the taskbar
//! itself asks) gives it, for a window and for a shortcut.

use std::ffi::c_void;

use windows::Win32::Foundation::{GlobalFree, HWND, PROPERTYKEY};
use windows::Win32::System::Com::StructuredStorage::{CreateILockBytesOnHGlobal, IStorage, StgOpenStorageOnILockBytes};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistStream, STATFLAG_NONAME, STATSTG, STGM_READ, STGM_SHARE_EXCLUSIVE, STREAM_SEEK_CUR};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::SystemServices::SFGAO_FOLDER;
use windows::Win32::UI::Shell::Common::IObjectArray;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{
    ADLT_FREQUENT, ADLT_RECENT, AO_NONE, APPDOCLISTTYPE, ApplicationActivationManager, ApplicationDocumentLists, IApplicationActivationManager,
    IApplicationDocumentLists, IShellItem, IShellLinkW, SHCreateItemFromIDList, SHCreateItemFromParsingName, SHCreateMemStream, SHLoadIndirectString, SIGDN,
    SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_NORMALDISPLAY, ShellExecuteW, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, SW_SHOWNORMAL};
use windows::core::{BOOL, GUID, HRESULT, HSTRING, IUnknown, Interface, PWSTR, Result, w};

/// File Explorer's app id: its windows don't always say it.
const EXPLORER_ID: &str = "Microsoft.Windows.Explorer";
const APPS_FOLDER: &str = r"shell:AppsFolder\";
/// Lines per list, as Windows' taskbar shows by default.
pub const MAX_LINES: usize = 10;

const SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
const FOOTER: u32 = 0xBABF_FBAB;
const KIND_CUSTOM: u32 = 0;
const KIND_KNOWN: u32 = 1;
const KIND_TASKS: u32 = 2;
const KNOWN_FREQUENT: u32 = 1;
const KNOWN_RECENT: u32 = 2;

const APP_MODEL: GUID = GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3);
const PKEY_RELAUNCH_COMMAND: PROPERTYKEY = PROPERTYKEY { fmtid: APP_MODEL, pid: 2 };
const PKEY_RELAUNCH_ICON: PROPERTYKEY = PROPERTYKEY { fmtid: APP_MODEL, pid: 3 };
const PKEY_RELAUNCH_NAME: PROPERTYKEY = PROPERTYKEY { fmtid: APP_MODEL, pid: 4 };
const PKEY_APP_ID: PROPERTYKEY = PROPERTYKEY { fmtid: APP_MODEL, pid: 5 };
/// A Store app's line: the arguments it is started with, and its picture.
const PKEY_ACTIVATION: PROPERTYKEY = PROPERTYKEY { fmtid: APP_MODEL, pid: 20 };
const PKEY_LOGO: PROPERTYKEY = PROPERTYKEY { fmtid: APP_MODEL, pid: 29 };

const RESOLVER: GUID = GUID::from_u128(0x660b90c8_73a9_4b58_8cae_355b7f55341b);
/// `IApplicationResolver` as Windows 8 and later have it.
const IID_RESOLVER: GUID = GUID::from_u128(0xde25675a_72de_44b4_9373_05170450c140);

/// The start of `IApplicationResolver`'s table: the methods used.
#[repr(C)]
struct ResolverVtbl {
    _unknown: [usize; 3],
    for_shortcut: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut PWSTR) -> HRESULT,
    _for_shortcut_object: usize,
    for_window: unsafe extern "system" fn(*mut c_void, HWND, *mut PWSTR, *mut BOOL, *mut BOOL, *mut BOOL) -> HRESULT,
}
const PKEY_TITLE: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9), pid: 2 };

/// A list's title.
#[derive(Clone, Debug, PartialEq)]
pub enum Heading {
    /// The app's own name for it.
    Named(String),
    /// What the user pinned to the list.
    Pinned,
    Recent,
    Frequent,
    Tasks,
}

/// What a line runs.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Launch {
    pub file: String,
    pub args: String,
    pub dir: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub name: String,
    pub launch: Launch,
    /// An icon source (see `icons::file_icon_source`), or a path.
    pub icon: String,
    pub folder: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub heading: Heading,
    pub lines: Vec<Line>,
}

/// The app id Windows keeps the lists under: the window's own, else the
/// pin's packaged app id, else File Explorer's for explorer.exe.
pub fn app_id(aumid: Option<&str>, pin: Option<&str>, exe: &str) -> Option<String> {
    if let Some(id) = aumid.filter(|s| !s.is_empty()) {
        return Some(id.to_string());
    }
    if let Some(id) = pin.and_then(|p| p.get(..APPS_FOLDER.len()).filter(|h| h.eq_ignore_ascii_case(APPS_FOLDER)).map(|_| &p[APPS_FOLDER.len()..])) {
        return Some(id.to_string()).filter(|s| !s.is_empty());
    }
    let is_explorer = |s: &str| s.rsplit(['\\', '/']).next().is_some_and(|f| f.eq_ignore_ascii_case("explorer.exe"));
    (is_explorer(exe) || pin.is_some_and(is_explorer)).then(|| EXPLORER_ID.to_string())
}

/// The name of the file an app's own lists are kept in.
pub fn file_name(app_id: &str) -> String {
    format!("{}.customDestinations-ms", list_hash(app_id))
}

/// What Windows names an app's list files by: CRC-64 (Jones polynomial,
/// reflected, no final xor) of the app id in capitals, as UTF-16, in hex
/// without leading zeros.
fn list_hash(app_id: &str) -> String {
    const POLY: u64 = 0x92C6_4265_D321_39A4;
    let mut crc = u64::MAX;
    for b in app_id.to_uppercase().encode_utf16().flat_map(u16::to_le_bytes) {
        crc ^= b as u64;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ POLY } else { crc >> 1 };
        }
    }
    format!("{crc:x}")
}

/// What ShellExecute opens for a parsing name: virtual folders (This PC,
/// Recycle Bin) are `::{GUID}`, which it takes behind `shell:`.
pub fn open_target(parsing: &str) -> String {
    if parsing.starts_with("::") { format!("shell:{parsing}") } else { parsing.to_string() }
}

/// A category as it is in the file.
#[derive(Debug, PartialEq)]
enum Raw<L> {
    Custom(String, Vec<L>),
    Known(u32),
    Tasks(Vec<L>),
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn u16(&mut self) -> Option<u16> {
        let v = u16::from_le_bytes(self.b.get(self.at..self.at + 2)?.try_into().ok()?);
        self.at += 2;
        Some(v)
    }
    fn u32(&mut self) -> Option<u32> {
        let v = u32::from_le_bytes(self.b.get(self.at..self.at + 4)?.try_into().ok()?);
        self.at += 4;
        Some(v)
    }
    fn text(&mut self, chars: usize) -> Option<String> {
        let raw = self.b.get(self.at..self.at + chars * 2)?;
        self.at += chars * 2;
        Some(String::from_utf16_lossy(&raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()))
    }
}

/// The class id as its 16 bytes are stored.
fn stored(g: GUID) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..4].copy_from_slice(&g.data1.to_le_bytes());
    b[4..6].copy_from_slice(&g.data2.to_le_bytes());
    b[6..8].copy_from_slice(&g.data3.to_le_bytes());
    b[8..].copy_from_slice(&g.data4);
    b
}

/// The categories of a `.customDestinations-ms` file. `link` reads one
/// shell link from the start of its bytes and says how many it took (its
/// line is None for a separator); None stops the reading there.
fn parse<L>(b: &[u8], mut link: impl FnMut(&[u8]) -> Option<(Option<L>, usize)>) -> Vec<Raw<L>> {
    let mut r = Reader { b, at: 0 };
    let mut out = Vec::new();
    let (Some(2), Some(count), Some(_)) = (r.u32(), r.u32(), r.u32()) else { return out };
    let mut items = |r: &mut Reader, n: u32| -> Option<Vec<L>> {
        let mut v = Vec::new();
        for _ in 0..n {
            if r.b.get(r.at..r.at + 16)? != stored(SHELL_LINK) {
                return None;
            }
            r.at += 16;
            let (line, used) = link(r.b.get(r.at..)?)?;
            r.at += used;
            v.extend(line);
        }
        Some(v)
    };
    for _ in 0..count {
        let cat = match r.u32() {
            Some(KIND_CUSTOM) => {
                let Some(name) = r.u16().and_then(|n| r.text(n as usize)) else { break };
                let Some(lines) = r.u32().and_then(|n| items(&mut r, n)) else { break };
                Raw::Custom(name, lines)
            }
            Some(KIND_KNOWN) => match r.u32() {
                Some(id) => Raw::Known(id),
                None => break,
            },
            Some(KIND_TASKS) => match r.u32().and_then(|n| items(&mut r, n)) {
                Some(lines) => Raw::Tasks(lines),
                None => break,
            },
            _ => break,
        };
        out.push(cat);
        if r.u32() != Some(FOOTER) {
            break;
        }
    }
    out
}

/// `%NAME%` replaced by the variable's value.
fn expand(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('%') {
            Some(j) if j > 0 => {
                let name = &after[..j];
                match std::env::var(name) {
                    Ok(v) => out.push_str(&v),
                    Err(_) => out.push_str(&rest[i..i + j + 2]),
                }
                rest = &after[j + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A resource string (`@file,-id`) read, anything else as it is.
fn indirect(s: String) -> String {
    if !s.starts_with('@') {
        return s;
    }
    let mut buf = [0u16; 512];
    match unsafe { SHLoadIndirectString(&HSTRING::from(s.as_str()), &mut buf, None) } {
        Ok(()) => {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..n])
        }
        Err(_) => s,
    }
}

fn wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// One shell link saved at the start of `b`.
fn read_link(b: &[u8]) -> Option<(Option<Line>, usize)> {
    unsafe {
        let stream = SHCreateMemStream(Some(b))?;
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        link.cast::<IPersistStream>().ok()?.Load(&stream).ok()?;
        let mut used = 0u64;
        stream.Seek(0, STREAM_SEEK_CUR, Some(&mut used)).ok()?;
        Some((link_line(&link), used as usize))
    }
}

/// A shell link as a line: what it runs, its title and icon. None for a
/// separator or a link to nothing.
fn link_line(link: &IShellLinkW) -> Option<Line> {
    unsafe {
        let mut buf = vec![0u16; 2048];
        let path = link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok().map(|_| wide(&buf)).unwrap_or_default();
        let args = link.GetArguments(&mut buf).ok().map(|_| wide(&buf)).unwrap_or_default();
        let dir = link.GetWorkingDirectory(&mut buf).ok().map(|_| wide(&buf)).unwrap_or_default();
        let mut index = 0i32;
        let icon = link.GetIconLocation(&mut buf, &mut index).ok().map(|_| wide(&buf)).unwrap_or_default();
        let store = link.cast::<IPropertyStore>().ok();
        let prop = |k: &PROPERTYKEY| store.as_ref().and_then(|s| s.GetValue(k).ok()).map(|v| v.to_string()).filter(|s| !s.is_empty());
        // A Store app's line opens the app, with its arguments. Its link
        // points at the app, and the path Windows makes up for it (the
        // desktop and the app id) is no file.
        let package = if path.is_empty() || !std::path::Path::new(&path).exists() { link_app(link).or_else(|| prop(&PKEY_APP_ID)) } else { None };
        let (file, args, icon) = match &package {
            Some(id) => (format!("{APPS_FOLDER}{id}"), prop(&PKEY_ACTIVATION).unwrap_or(args), prop(&PKEY_LOGO).unwrap_or(icon)),
            None => (path, args, icon),
        };
        let title = prop(&PKEY_TITLE).map(indirect).unwrap_or_default();
        let name = if title.is_empty() { std::path::Path::new(&file).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default() } else { title };
        if name.is_empty() || file.is_empty() {
            return None;
        }
        let icon = match (&package, icon.is_empty()) {
            (_, true) => file.clone(),
            (Some(id), false) => match package_picture(id, &icon) {
                Some(p) if p.to_lowercase().ends_with(".ico") => super::icons::file_icon_source(&p, 0),
                Some(p) => super::icons::picture_source(&p),
                None => file.clone(),
            },
            (None, false) => super::icons::file_icon_source(&expand(&icon), index),
        };
        Some(Line { name, launch: Launch { file, args, dir }, icon, folder: false })
    }
}

/// The Store app a link points at, from its parsing name.
fn link_app(link: &IShellLinkW) -> Option<String> {
    unsafe {
        let pidl = link.GetIDList().ok()?;
        let item = SHCreateItemFromIDList::<IShellItem>(pidl).ok();
        CoTaskMemFree(Some(pidl as *const _));
        let parsing = name_of(&item?, SIGDN_DESKTOPABSOLUTEPARSING)?;
        parsing.rsplit('\\').next().filter(|id| id.contains('!')).map(String::from)
    }
}

/// Where a Store app's picture (`ms-appx:///…` in its package,
/// `ms-appdata:///local/…` in its data) is on disk. Pictures in a package
/// are often kept per scale (`logo.scale-200.png` for `logo.png`).
fn package_picture(app_id: &str, uri: &str) -> Option<String> {
    let family = app_id.split('!').next()?;
    let (root, rel) = if let Some(rel) = uri.strip_prefix("ms-appdata:///local/") {
        (std::path::Path::new(&std::env::var("LOCALAPPDATA").ok()?).join("Packages").join(family).join("LocalState"), rel)
    } else if let Some(rel) = uri.strip_prefix("ms-appx:///") {
        (package_dir(family)?, rel)
    } else {
        return None;
    };
    let path = root.join(rel.replace('/', "\\"));
    if path.is_file() {
        return Some(path.to_string_lossy().into_owned());
    }
    let (stem, ext) = (path.file_stem()?.to_string_lossy().to_lowercase(), path.extension()?.to_string_lossy().to_lowercase());
    let mut found: Vec<_> = std::fs::read_dir(path.parent()?)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            n.starts_with(&format!("{stem}.")) && n.ends_with(&format!(".{ext}"))
        })
        .collect();
    found.sort();
    found.pop().map(|p| p.to_string_lossy().into_owned())
}

/// A Store app's install folder, by package family.
fn package_dir(family: &str) -> Option<std::path::PathBuf> {
    use windows::Management::Deployment::PackageManager;
    let pm = PackageManager::new().ok()?;
    let pkg = pm.FindPackagesByUserSecurityIdPackageFamilyName(&HSTRING::new(), &HSTRING::from(family)).ok()?.into_iter().next()?;
    Some(std::path::PathBuf::from(pkg.InstalledLocation().ok()?.Path().ok()?.to_string_lossy()))
}

/// Asks Windows' app resolver.
fn with_resolver<T>(f: impl FnOnce(*mut c_void, &ResolverVtbl) -> Option<T>) -> Option<T> {
    unsafe {
        let unknown: IUnknown = CoCreateInstance(&RESOLVER, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut raw = std::ptr::null_mut();
        unknown.query(&IID_RESOLVER, &mut raw).ok().ok()?;
        if raw.is_null() {
            return None;
        }
        // Released when this is dropped, after the call.
        let owned = IUnknown::from_raw(raw);
        let vtbl = &**(raw as *const *const ResolverVtbl);
        let out = f(raw, vtbl);
        drop(owned);
        out
    }
}

fn taken(p: PWSTR) -> Option<String> {
    if p.is_null() {
        return None;
    }
    unsafe {
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty())
    }
}

/// The app id the taskbar files a window under, its own or the one
/// Windows made for its program.
pub fn window_app_id(hwnd: isize) -> Option<String> {
    with_resolver(|this, v| unsafe {
        let (mut id, mut a, mut b, mut c) = (PWSTR::null(), BOOL(0), BOOL(0), BOOL(0));
        (v.for_window)(this, HWND(hwnd as *mut _), &mut id, &mut a, &mut b, &mut c).ok().ok()?;
        taken(id)
    })
}

/// The app id of the app a shortcut starts, as the taskbar sees it.
pub fn shortcut_app_id(path: &str) -> Option<String> {
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(&HSTRING::from(path), None) }.ok()?;
    with_resolver(|this, v| unsafe {
        let mut id = PWSTR::null();
        (v.for_shortcut)(this, item.as_raw(), &mut id).ok().ok()?;
        taken(id)
    })
}

/// Windows' own list of the app's recent or frequent items.
fn known(app_id: &str, kind: APPDOCLISTTYPE) -> Result<Vec<Line>> {
    unsafe {
        let lists: IApplicationDocumentLists = CoCreateInstance(&ApplicationDocumentLists, None, CLSCTX_INPROC_SERVER)?;
        lists.SetAppID(&HSTRING::from(app_id))?;
        let arr: IObjectArray = lists.GetList(kind, MAX_LINES as u32)?;
        let mut out = Vec::new();
        for i in 0..arr.GetCount()? {
            // Some apps (Remote Desktop: its computers) keep links, not files.
            if let Ok(link) = arr.GetAt::<IShellLinkW>(i) {
                out.extend(link_line(&link));
                continue;
            }
            let Ok(item) = arr.GetAt::<IShellItem>(i) else { continue };
            out.extend(item_line(&item));
        }
        Ok(out)
    }
}

/// A file or folder as Windows' lists show it: its display name, opened by
/// its parsing name.
fn item_line(item: &IShellItem) -> Option<Line> {
    let parsing = name_of(item, SIGDN_DESKTOPABSOLUTEPARSING)?;
    let name = name_of(item, SIGDN_NORMALDISPLAY).unwrap_or_else(|| parsing.clone());
    let folder = unsafe { item.GetAttributes(SFGAO_FOLDER) }.is_ok_and(|a| a.0 & SFGAO_FOLDER.0 != 0);
    let target = open_target(&parsing);
    Some(Line { name, launch: Launch { file: target.clone(), ..Launch::default() }, icon: target, folder })
}

/// An entry of `DestList`, the index of Windows' own list file: the stream
/// its link is in, and its place among the pinned when it is pinned.
#[derive(Debug, PartialEq)]
struct DestEntry {
    stream: String,
    pin: Option<u32>,
}

/// `DestList` (version 3 and later): a 32-byte header (`u32` version, `u32`
/// count), then each entry: 88 bytes of ids, `u32` entry number at 88, `i32`
/// pin place at 108 (-1: not pinned), `u16` path length at 128, the path
/// (UTF-16), then `u32` n and n bytes of properties (0 for most; a web
/// document's account and links). The entry's link is in the stream named
/// by its number in hex.
fn dest_list(b: &[u8]) -> Vec<DestEntry> {
    let mut r = Reader { b, at: 0 };
    let (Some(version), Some(count)) = (r.u32(), r.u32()) else { return Vec::new() };
    if version < 3 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut at = 32;
    for _ in 0..count {
        let field = |off: usize| b.get(at + off..at + off + 4).map(|v| u32::from_le_bytes([v[0], v[1], v[2], v[3]]));
        let (Some(number), Some(pin), Some(len)) = (field(88), field(108), b.get(at + 128..at + 130).map(|v| u16::from_le_bytes([v[0], v[1]]) as usize)) else {
            break;
        };
        let tail = at + 130 + len * 2;
        let Some(extra) = b.get(tail..tail + 4).map(|v| u32::from_le_bytes([v[0], v[1], v[2], v[3]]) as usize) else { break };
        if b.len() < tail + 4 + extra {
            break;
        }
        out.push(DestEntry { stream: format!("{number:x}"), pin: (pin as i32 >= 0).then_some(pin) });
        at = tail + 4 + extra;
    }
    out
}

/// A compound file's streams, read from its bytes.
struct Storage(IStorage);

impl Storage {
    fn open(bytes: &[u8]) -> Option<Self> {
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).ok()?;
            let p = GlobalLock(h);
            if p.is_null() {
                let _ = GlobalFree(Some(h));
                return None;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast::<u8>(), bytes.len());
            let _ = GlobalUnlock(h);
            let lock = CreateILockBytesOnHGlobal(Some(h), true).ok()?;
            StgOpenStorageOnILockBytes(&lock, None, STGM_READ | STGM_SHARE_EXCLUSIVE, None, None).ok().map(Self)
        }
    }

    fn stream(&self, name: &str) -> Option<Vec<u8>> {
        unsafe {
            let s = self.0.OpenStream(&HSTRING::from(name), None, STGM_READ | STGM_SHARE_EXCLUSIVE, 0).ok()?;
            let mut stat = STATSTG::default();
            s.Stat(&mut stat, STATFLAG_NONAME).ok()?;
            let mut buf = vec![0u8; stat.cbSize as usize];
            let mut read = 0u32;
            s.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut read)).ok().ok()?;
            buf.truncate(read as usize);
            Some(buf)
        }
    }
}

/// A link from Windows' own list as its line: a file or folder as Windows
/// shows it, or (Remote Desktop's computers) the link's own title and
/// command.
fn auto_line(b: &[u8]) -> Option<Line> {
    unsafe {
        let stream = SHCreateMemStream(Some(b))?;
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        link.cast::<IPersistStream>().ok()?.Load(&stream).ok()?;
        let mut buf = vec![0u16; 2048];
        let args = link.GetArguments(&mut buf).ok().map(|_| wide(&buf)).unwrap_or_default();
        let titled = link.cast::<IPropertyStore>().ok().and_then(|s| s.GetValue(&PKEY_TITLE).ok()).is_some_and(|v| !v.to_string().is_empty());
        if args.is_empty() && !titled
            && let Ok(pidl) = link.GetIDList()
        {
            let item: Option<IShellItem> = SHCreateItemFromIDList(pidl).ok();
            CoTaskMemFree(Some(pidl as *const _));
            if let Some(line) = item.as_ref().and_then(item_line) {
                return Some(line);
            }
        }
        link_line(&link)
    }
}

/// The path of the file Windows keeps an app's lists in: `Custom` for its
/// own, `Automatic` for Windows' recent and pinned.
fn list_path(app_id: &str, kind: &str) -> Option<std::path::PathBuf> {
    let d = std::env::var("APPDATA").ok()?;
    let file = format!("{}.{}Destinations-ms", list_hash(app_id), kind.to_lowercase());
    Some(std::path::Path::new(&d).join(r"Microsoft\Windows\Recent").join(format!("{kind}Destinations")).join(file))
}

/// What the user pinned to the app's jump list, in their order.
fn pinned(app_id: &str) -> Vec<Line> {
    let Some(stg) = list_path(app_id, "Automatic").and_then(|p| std::fs::read(p).ok()).and_then(|b| Storage::open(&b)) else { return Vec::new() };
    let Some(index) = stg.stream("DestList") else { return Vec::new() };
    let mut pins: Vec<DestEntry> = dest_list(&index).into_iter().filter(|e| e.pin.is_some()).collect();
    pins.sort_by_key(|e| e.pin);
    pins.iter().filter_map(|e| stg.stream(&e.stream)).filter_map(|b| auto_line(&b)).collect()
}

/// Two lines that open the same thing.
fn same_launch(a: &Launch, b: &Launch) -> bool {
    a.file.eq_ignore_ascii_case(&b.file) && a.args == b.args
}

fn name_of(item: &IShellItem, how: SIGDN) -> Option<String> {
    unsafe {
        let p = item.GetDisplayName(how).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty())
    }
}

/// The categories in the order Windows shows them: the app's own and
/// Windows' lists as the app put them, tasks last. An app that wrote
/// nothing gets the recent list.
fn order<L>(raw: Vec<Raw<L>>) -> Vec<Raw<L>> {
    if raw.is_empty() {
        return vec![Raw::Known(KNOWN_RECENT)];
    }
    let (tasks, mut rest): (Vec<_>, Vec<_>) = raw.into_iter().partition(|c| matches!(c, Raw::Tasks(_)));
    rest.extend(tasks);
    rest
}

/// The app's jump list, without empty lists.
pub fn sections(app_id: &str) -> Vec<Section> {
    let raw = list_path(app_id, "Custom").and_then(|p| std::fs::read(p).ok()).map(|b| parse(&b, read_link)).unwrap_or_default();
    // What the user pinned comes first, and isn't repeated below.
    let pins = pinned(app_id);
    let mut out = Vec::new();
    if !pins.is_empty() {
        out.push(Section { heading: Heading::Pinned, lines: pins.clone() });
    }
    for cat in order(raw) {
        let (heading, mut lines) = match cat {
            Raw::Custom(name, lines) => (Heading::Named(indirect(name)), lines),
            Raw::Tasks(lines) => (Heading::Tasks, lines),
            Raw::Known(id) => {
                let (heading, kind) = match id {
                    KNOWN_FREQUENT => (Heading::Frequent, ADLT_FREQUENT),
                    KNOWN_RECENT => (Heading::Recent, ADLT_RECENT),
                    // Store apps write -1: no list of Windows'.
                    _ => continue,
                };
                match known(app_id, kind) {
                    Ok(lines) => (heading, lines),
                    Err(e) => {
                        crate::log::debug(&format!("taskbar: jump list of {app_id}: {e}"));
                        continue;
                    }
                }
            }
        };
        if heading != Heading::Tasks {
            lines.retain(|l| !pins.iter().any(|p| same_launch(&p.launch, &l.launch)));
        }
        lines.truncate(MAX_LINES);
        if !lines.is_empty() {
            out.push(Section { heading, lines });
        }
    }
    out
}

/// What reopens a window's app as that window would (Chrome: the same
/// profile), and its name, when the window says.
pub fn relaunch(hwnd: isize) -> Option<(Launch, Option<String>)> {
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(windows::Win32::Foundation::HWND(hwnd as *mut _)).ok()?;
        let cmd = store.GetValue(&PKEY_RELAUNCH_COMMAND).ok()?.to_string();
        let (file, args) = split_command(&cmd)?;
        let name = store.GetValue(&PKEY_RELAUNCH_NAME).ok().map(|v| indirect(v.to_string())).filter(|s| !s.is_empty());
        Some((Launch { file, args, dir: String::new() }, name))
    }
}

/// The icon a window asks the taskbar to show for it (Chrome: its
/// profile's, with the picture), as an icon source.
pub fn relaunch_icon(hwnd: isize) -> Option<String> {
    let res = unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(windows::Win32::Foundation::HWND(hwnd as *mut _)).ok()?;
        store.GetValue(&PKEY_RELAUNCH_ICON).ok()?.to_string()
    };
    let (path, index) = icon_resource(&res)?;
    Some(super::icons::file_icon_source(&path, index))
}

/// `"<file>,<index>"` (or just the file) as a file and icon index.
fn icon_resource(res: &str) -> Option<(String, i32)> {
    let res = res.trim().trim_matches('"');
    let (path, index) = match res.rsplit_once(',') {
        Some((p, i)) if i.trim().parse::<i32>().is_ok() => (p, i.trim().parse().unwrap_or(0)),
        _ => (res, 0),
    };
    let path = expand(path.trim().trim_matches('"'));
    (!path.is_empty()).then_some((path, index))
}

/// A command line's program and the rest.
pub fn split_command(cmd: &str) -> Option<(String, String)> {
    let cmd = cmd.trim();
    let (file, rest) = match cmd.strip_prefix('"') {
        Some(q) => {
            let end = q.find('"')?;
            (&q[..end], &q[end + 1..])
        }
        None => cmd.split_once(' ').unwrap_or((cmd, "")),
    };
    (!file.is_empty()).then(|| (file.to_string(), rest.trim().to_string()))
}

/// Runs a line.
pub fn launch(l: &Launch) {
    if let Some(id) = l.file.get(..APPS_FOLDER.len()).filter(|h| h.eq_ignore_ascii_case(APPS_FOLDER)).map(|_| &l.file[APPS_FOLDER.len()..])
        && !l.args.is_empty()
    {
        let done = unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            CoCreateInstance::<_, IApplicationActivationManager>(&ApplicationActivationManager, None, CLSCTX_INPROC_SERVER)
                .and_then(|m| m.ActivateApplication(&HSTRING::from(id), &HSTRING::from(l.args.as_str()), AO_NONE))
        };
        match done {
            Ok(_) => return,
            Err(e) => crate::log::debug(&format!("taskbar: starting {id}: {e}")),
        }
    }
    let opt = |s: &str| (!s.is_empty()).then(|| HSTRING::from(s));
    let (args, dir) = (opt(&l.args), opt(&l.dir));
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(l.file.as_str()),
            args.as_ref().map_or(windows::core::PCWSTR::null(), |a| windows::core::PCWSTR(a.as_ptr())),
            dir.as_ref().map_or(windows::core::PCWSTR::null(), |d| windows::core::PCWSTR(d.as_ptr())),
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_id_comes_first_then_the_pin_then_explorer() {
        assert_eq!(app_id(Some("App.X"), Some(r"shell:AppsFolder\Pkg!App"), r"C:\Windows\explorer.exe").as_deref(), Some("App.X"));
        assert_eq!(app_id(None, Some(r"shell:appsfolder\Pkg!App"), "").as_deref(), Some("Pkg!App"));
        assert_eq!(app_id(Some(""), None, r"C:\Windows\EXPLORER.EXE").as_deref(), Some(EXPLORER_ID));
        assert_eq!(app_id(None, Some(r"C:\Windows\explorer.exe"), "").as_deref(), Some(EXPLORER_ID));
        assert_eq!(app_id(None, Some(r"C:\Apps\x.exe"), r"C:\Apps\x.exe"), None);
        assert_eq!(app_id(None, Some(APPS_FOLDER), ""), None);
    }

    /// A `DestList` entry as Windows writes it: ids, number, pin place,
    /// path, and `extra` bytes of properties.
    fn dest_entry(number: u32, pin: i32, path: &str, extra: usize) -> Vec<u8> {
        let mut e = vec![0u8; 128];
        e[88..92].copy_from_slice(&number.to_le_bytes());
        e[108..112].copy_from_slice(&pin.to_le_bytes());
        let path: Vec<u16> = path.encode_utf16().collect();
        e.extend((path.len() as u16).to_le_bytes());
        e.extend(path.iter().flat_map(|c| c.to_le_bytes()));
        e.extend((extra as u32).to_le_bytes());
        e.extend(vec![7u8; extra]);
        e
    }

    #[test]
    fn a_relaunch_icon_names_its_file_and_index() {
        assert_eq!(icon_resource(r"C:\P\Google Profile.ico"), Some((r"C:\P\Google Profile.ico".into(), 0)));
        assert_eq!(icon_resource(r#""C:\A, B\app.exe",-101"#), Some((r"C:\A, B\app.exe".into(), -101)));
        assert_eq!(icon_resource(r"C:\A, B\x.ico"), Some((r"C:\A, B\x.ico".into(), 0)));
        assert_eq!(icon_resource(""), None);
    }

    #[test]
    fn the_index_gives_each_entry_its_stream_and_pin() {
        let mut b = vec![0u8; 32];
        b[..4].copy_from_slice(&6u32.to_le_bytes());
        b[4..8].copy_from_slice(&3u32.to_le_bytes());
        b.extend(dest_entry(0x1a, -1, r"E:\Company", 0));
        // A web document carries its properties: the next entry is after them.
        b.extend(dest_entry(0x861, 0, "https://example.com/a.docx", 883));
        b.extend(dest_entry(2, 1, r"D:\Downloads", 0));
        assert_eq!(
            dest_list(&b),
            vec![
                DestEntry { stream: "1a".into(), pin: None },
                DestEntry { stream: "861".into(), pin: Some(0) },
                DestEntry { stream: "2".into(), pin: Some(1) },
            ]
        );
        // Cut short: the entries that are whole.
        assert_eq!(dest_list(&b[..b.len() - 10]).len(), 2);
        b[..4].copy_from_slice(&2u32.to_le_bytes());
        assert!(dest_list(&b).is_empty(), "an old index isn't read");
    }

    #[test]
    fn file_names_are_the_hash_windows_uses() {
        // Names found in CustomDestinations on a real PC.
        assert_eq!(file_name(EXPLORER_ID), "f01b4d95cf55d32a.customDestinations-ms");
        assert_eq!(file_name("Microsoft.VisualStudioCode"), "1ced32d74a95c7bc.customDestinations-ms");
        assert_eq!(file_name("Chrome"), "5d696d521de238c3.customDestinations-ms");
    }

    #[test]
    fn virtual_folders_open_through_shell() {
        assert_eq!(open_target("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}"), "shell:::{20D04FE0-3AEA-1069-A2D8-08002B30309D}");
        assert_eq!(open_target(r"D:\Work"), r"D:\Work");
    }

    #[test]
    fn commands_split_into_program_and_arguments() {
        assert_eq!(
            split_command(r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --profile-directory="Profile 11""#),
            Some((r"C:\Program Files\Google\Chrome\Application\chrome.exe".into(), r#"--profile-directory="Profile 11""#.into()))
        );
        assert_eq!(split_command(r"C:\x.exe -n"), Some((r"C:\x.exe".into(), "-n".into())));
        assert_eq!(split_command(r"C:\x.exe"), Some((r"C:\x.exe".into(), String::new())));
        assert_eq!(split_command(""), None);
    }

    #[test]
    fn variables_are_expanded() {
        // SAFETY: tests here don't read this variable from other threads.
        unsafe { std::env::set_var("NP_JUMP_TEST", r"C:\Users\x") };
        assert_eq!(expand(r"%NP_JUMP_TEST%\a.ico"), r"C:\Users\x\a.ico");
        assert_eq!(expand(r"%NP_NOT_SET_X%\a"), r"%NP_NOT_SET_X%\a");
        assert_eq!(expand("100%"), "100%");
    }

    /// A file with tasks, a list of the app's own and the recent list; a
    /// "link" is a byte giving its length, then that many bytes.
    fn sample() -> Vec<u8> {
        let mut b = Vec::new();
        let u32b = |b: &mut Vec<u8>, v: u32| b.extend(v.to_le_bytes());
        u32b(&mut b, 2);
        u32b(&mut b, 3);
        u32b(&mut b, 0);
        let link = |b: &mut Vec<u8>, body: &[u8]| {
            b.extend(stored(SHELL_LINK));
            b.push(body.len() as u8);
            b.extend(body);
        };
        u32b(&mut b, KIND_TASKS);
        u32b(&mut b, 2);
        link(&mut b, b"new");
        link(&mut b, b"");
        u32b(&mut b, FOOTER);
        u32b(&mut b, KIND_CUSTOM);
        let name: Vec<u16> = "Recent Folders".encode_utf16().collect();
        b.extend((name.len() as u16).to_le_bytes());
        b.extend(name.iter().flat_map(|c| c.to_le_bytes()));
        u32b(&mut b, 1);
        link(&mut b, b"e:\\work");
        u32b(&mut b, FOOTER);
        u32b(&mut b, KIND_KNOWN);
        u32b(&mut b, KNOWN_RECENT);
        u32b(&mut b, FOOTER);
        b
    }

    fn fake_link(b: &[u8]) -> Option<(Option<String>, usize)> {
        let n = *b.first()? as usize;
        let body = String::from_utf8(b.get(1..1 + n)?.to_vec()).ok()?;
        Some(((!body.is_empty()).then_some(body), 1 + n))
    }

    #[test]
    fn a_file_reads_as_its_categories_with_separators_left_out() {
        let raw = parse(&sample(), fake_link);
        assert_eq!(raw, vec![Raw::Tasks(vec!["new".to_string()]), Raw::Custom("Recent Folders".into(), vec!["e:\\work".into()]), Raw::Known(KNOWN_RECENT)]);
        assert_eq!(
            order(raw),
            vec![Raw::Custom("Recent Folders".into(), vec!["e:\\work".into()]), Raw::Known(KNOWN_RECENT), Raw::Tasks(vec!["new".to_string()])]
        );
    }

    #[test]
    fn a_broken_file_keeps_what_was_read_before() {
        let mut b = sample();
        b.truncate(b.len() - 20);
        let raw = parse(&b, fake_link);
        assert_eq!(raw, vec![Raw::Tasks(vec!["new".to_string()])]);
        assert!(parse::<String>(&[1, 0, 0, 0], fake_link).is_empty());
        assert_eq!(order::<String>(Vec::new()), vec![Raw::Known(KNOWN_RECENT)]);
    }

    /// Every open window and every pin of this PC, grouped as the dock
    /// does and as Windows' taskbar does (by its app id): what differs.
    #[test]
    #[ignore]
    fn audit_grouping_against_windows() {
        use super::super::{pins, tasks, winwatch};
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let pin_list = pins::import_windows_pins();
        // The id Windows files each pin under.
        let pin_ids: Vec<Option<String>> = pin_list
            .iter()
            .map(|p| match pins::pin_target(p) {
                pins::PinTarget::App(id) => Some(id),
                pins::PinTarget::Path(path) => shortcut_app_id(&path).or_else(|| pins::keys_for(p).aumid),
            })
            .collect();
        let keys: Vec<tasks::PinKeys> = pin_list.iter().map(|p| pins::keys_for(p)).collect();
        let mut bad = 0;
        let wins = winwatch::enum_tasks();
        for w in &wins {
            let theirs = window_app_id(w.hwnd);
            let win_pin = theirs.as_deref().and_then(|id| pin_ids.iter().position(|p| p.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(id))));
            let our_pin = keys.iter().position(|k| tasks::matches_pin(w, k));
            let name = |i: Option<usize>| i.map_or("(none)".to_string(), |i| pin_list[i].rsplit('\\').next().unwrap_or_default().to_string());
            let ok = win_pin == our_pin;
            bad += usize::from(!ok);
            println!("{} {:?} {} | Windows id {:?} | pin: Windows {} dock {}", if ok { "OK" } else { "!!" }, w.title.chars().take(30).collect::<String>(), w.exe, theirs, name(win_pin), name(our_pin));
            if our_pin.is_none()
                && let Some((_, label)) = relaunch(w.hwnd)
            {
                println!("   its own button: {label:?}, icon {:?}", relaunch_icon(w.hwnd));
            }
        }
        // Unpinned windows: one button per app id, as on Windows.
        for (i, a) in wins.iter().enumerate() {
            for b in &wins[i + 1..] {
                let (ia, ib) = (window_app_id(a.hwnd), window_app_id(b.hwnd));
                let same_there = ia.is_some() && ia.as_deref().map(str::to_lowercase) == ib.as_deref().map(str::to_lowercase);
                let same_here = tasks::window_key(a) == tasks::window_key(b);
                if same_there != same_here {
                    bad += 1;
                    println!("!! {} and {}: Windows {} them, dock {}", a.exe, b.exe, if same_there { "groups" } else { "splits" }, if same_here { "groups" } else { "splits" });
                }
            }
        }
        println!("{} windows, {} pins, {bad} differences", wins.len(), pin_list.len());
    }

    /// Every app on this PC's taskbar (pinned or open), against what
    /// Windows keeps for it: each list read in full, nothing dropped.
    #[test]
    #[ignore]
    fn audit_against_windows() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let mut ids: Vec<(String, String)> = Vec::new();
        let mut add = |id: Option<String>, from: String| {
            if let Some(id) = id
                && !ids.iter().any(|(i, _)| i.eq_ignore_ascii_case(&id))
            {
                ids.push((id, from));
            }
        };
        for w in super::super::winwatch::enum_tasks() {
            add(w.aumid.clone().or_else(|| window_app_id(w.hwnd)), format!("window {}", w.exe));
        }
        for p in super::super::pins::import_windows_pins() {
            let id = super::super::pins::keys_for(&p)
                .aumid
                .or_else(|| p.to_lowercase().ends_with(".lnk").then(|| shortcut_app_id(&p)).flatten())
                .or_else(|| app_id(None, Some(&p), ""));
            add(id, format!("pin {p}"));
        }
        let mut bad = 0;
        for (id, from) in &ids {
            let mut notes = Vec::new();
            if let Some(b) = list_path(id, "Custom").and_then(|p| std::fs::read(p).ok()) {
                let (mut items, mut empty) = (0, 0);
                let raw = parse(&b, |x| {
                    items += 1;
                    let r = read_link(x);
                    if matches!(r, Some((None, _))) {
                        empty += 1;
                    }
                    r
                });
                let header = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as usize;
                if raw.len() < header {
                    notes.push(format!("own lists: read {} of {header}", raw.len()));
                }
                if empty > 0 {
                    notes.push(format!("own lists: {empty} of {items} items give no line"));
                }
            }
            if let Some(b) = list_path(id, "Automatic").and_then(|p| std::fs::read(p).ok()) {
                // A file with no index yet is an empty list.
                match Storage::open(&b).map(|s| (s.stream("DestList").unwrap_or_default(), s)) {
                    None => notes.push("Windows' list: unreadable".into()),
                    Some((d, stg)) => {
                        let entries = dest_list(&d);
                        let pins: Vec<_> = entries.iter().filter(|e| e.pin.is_some()).collect();
                        let read = pins.iter().filter_map(|e| stg.stream(&e.stream)).filter_map(|b| auto_line(&b)).count();
                        if read < pins.len() {
                            notes.push(format!("pinned: {read} of {} read", pins.len()));
                        }
                        let lost = entries.iter().filter(|e| stg.stream(&e.stream).and_then(|b| auto_line(&b)).is_none()).count();
                        if lost > 0 {
                            notes.push(format!("Windows' list: {lost} of {} entries give no line", entries.len()));
                        }
                    }
                }
            }
            let all = sections(id);
            for s in all.iter().filter(|s| s.heading == Heading::Pinned) {
                for l in &s.lines {
                    println!("    pinned: {} | {} {}", l.name, l.launch.file, l.launch.args);
                }
            }
            let shown: Vec<String> = all.iter().map(|s| format!("{:?} {}", s.heading, s.lines.len())).collect();
            bad += usize::from(!notes.is_empty());
            println!("{id} ({from}): {} {}", shown.join(", "), if notes.is_empty() { "OK".into() } else { format!("!! {}", notes.join("; ")) });
        }
        println!("{} apps, {bad} with something unread", ids.len());
        // Every list file on this PC, whichever app it is for.
        let recent = std::path::Path::new(&std::env::var("APPDATA").unwrap()).join(r"Microsoft\Windows\Recent");
        let (mut files, mut lines, mut lost, mut failed) = (0, 0, 0, Vec::new());
        for e in std::fs::read_dir(recent.join("CustomDestinations")).unwrap().flatten() {
            let b = std::fs::read(e.path()).unwrap_or_default();
            if b.len() < 12 {
                continue;
            }
            files += 1;
            let mut empty = 0;
            let raw = parse(&b, |x| {
                let r = read_link(x);
                if matches!(r, Some((None, _))) {
                    empty += 1;
                }
                r
            });
            let header = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as usize;
            lines += raw.iter().map(|c| match c { Raw::Custom(_, v) | Raw::Tasks(v) => v.len(), Raw::Known(_) => 0 }).sum::<usize>();
            lost += empty;
            if raw.len() < header || empty > 0 {
                failed.push(format!("{:?}: {} of {header} lists, {empty} items with no line", e.file_name(), raw.len()));
            }
        }
        for e in std::fs::read_dir(recent.join("AutomaticDestinations")).unwrap().flatten() {
            let b = std::fs::read(e.path()).unwrap_or_default();
            files += 1;
            let Some(stg) = Storage::open(&b) else {
                failed.push(format!("{:?}: unreadable", e.file_name()));
                continue;
            };
            let entries = dest_list(&stg.stream("DestList").unwrap_or_default());
            let read = entries.iter().filter(|e| stg.stream(&e.stream).and_then(|b| auto_line(&b)).is_some()).count();
            lines += read;
            lost += entries.len() - read;
            if read < entries.len() {
                failed.push(format!("{:?}: {read} of {} entries", e.file_name(), entries.len()));
            }
        }
        for f in &failed {
            println!("  !! {f}");
        }
        println!("{files} list files: {lines} lines read, {lost} items gave none, {} files with something unread", failed.len());
    }

    /// Reads this PC's lists for File Explorer, VS Code and Chrome, and what
    /// Chrome's open windows relaunch.
    #[test]
    #[ignore]
    fn live_jump_lists() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        for id in [EXPLORER_ID, "Microsoft.VisualStudioCode", "Chrome", "5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App", "MSTeams_8wekyb3d8bbwe!MSTeams", "Microsoft.Windows.RemoteDesktop"] {
            println!("== {id}");
            for s in sections(id) {
                println!("  [{:?}]", s.heading);
                for l in s.lines {
                    println!("    {} | {} {} | {}", l.name, l.launch.file, l.launch.args, l.icon);
                }
            }
        }
        for w in super::super::winwatch::enum_tasks() {
            let id = window_app_id(w.hwnd);
            let lists = id.as_deref().map(sections).unwrap_or_default();
            println!("window {} own id {:?} taskbar id {:?}: {} lists, relaunch {:?}", w.exe, w.aumid, id, lists.len(), relaunch(w.hwnd).map(|r| r.1));
        }
        let pins = std::path::Path::new(&std::env::var("APPDATA").unwrap()).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar");
        for e in std::fs::read_dir(pins).unwrap().flatten() {
            println!("pin {:?}: {:?}", e.file_name(), shortcut_app_id(&e.path().to_string_lossy()));
        }
    }
}

