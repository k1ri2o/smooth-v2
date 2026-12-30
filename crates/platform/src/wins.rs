//! Open windows: which there are, whose they are, and what can be done with them.
use crate::image::{self, Pixels};
use crate::util::{file_stem, hwnd, id, process_path, text};
use crate::Post;
use desktop_bar_core::layout::land;
use desktop_bar_core::{rect, Rect};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::EnhancedStorage::*;
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Shell::PropertiesSystem::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

mod games;
mod launcher;
pub use games::{listed_game, warm_games};
pub use launcher::Launcher;

#[derive(Clone, Debug, PartialEq)]
pub struct Win {
    pub hwnd: isize,
    pub title: String,
    /// The app's own id if it has one.
    pub aumid: String,
    pub exe: String,
    pub pid: u32,
    pub minimized: bool,
    pub monitor: isize,
}

struct Owner {
    aumid: String,
    process_aumid: String,
    next_check: Instant,
    exe: String,
    pid: u32,
    // Set only when changing bar geometry while a fullscreen app owns the display.
    previous_edge: Option<(isize, i32, RECT)>,
}

/// Remembers who owns which window, so listing them is cheap.
#[derive(Default)]
pub struct Lister {
    owners: RefCell<HashMap<isize, Owner>>,
    desktop: RefCell<Desktop>,
    // Include untitled render windows in z-order without adding blank buttons.
    stack: RefCell<Vec<(isize, bool)>>,
}

/// Win+D can lift the desktop over a game without minimizing it. Keep those
/// windows in the task list, but ignore their bounds when deciding to hide a bar.
#[derive(Default)]
struct Desktop {
    bounds: RECT,
    behind: std::collections::HashSet<isize>,
}
impl Desktop {
    fn snapshot(order: &[HWND]) -> Self {
        unsafe {
            let shell = GetShellWindow();
            let mut r = RECT::default();
            if shell.is_invalid() || !IsWindowVisible(shell).as_bool() || IsIconic(shell).as_bool() || cloaked(shell) || GetWindowRect(shell, &mut r).is_err() {
                return Self::default();
            }
            Self::in_order(order, shell, r)
        }
    }
    fn in_order(order: &[HWND], shell: HWND, bounds: RECT) -> Self {
        let behind = order.iter().copied().skip_while(|&h| h != shell).skip(1).map(id).collect();
        Self { bounds, behind }
    }
    fn hides(&self, h: isize, m: &crate::util::Monitor) -> bool {
        let r = self.bounds;
        self.behind.contains(&h) && r.left <= m.x && r.top <= m.y && r.right >= m.x + m.w && r.bottom >= m.y + m.h
    }
}

pub(crate) fn class(h: HWND) -> String {
    let mut b = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut b) };
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}
pub(crate) fn cloaked(h: HWND) -> bool {
    let mut v = 0u32;
    unsafe {
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut v as *mut _ as _, 4);
    }
    v != 0
}
pub fn title(h: isize) -> String {
    let mut b = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd(h), &mut b) };
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}

/// A transparent window that lets clicks through.
fn click_through(ex: WINDOW_EX_STYLE) -> bool {
    ex.contains(WS_EX_TRANSPARENT | WS_EX_LAYERED)
}
/// Overlays that never take focus or clicks do not count as full-screen apps.
fn overlay_style(ex: WINDOW_EX_STYLE) -> bool {
    click_through(ex) || ex.contains(WS_EX_NOACTIVATE)
}

/// Windows that belong on the taskbar, with their window class for resolving the owner.
fn taskbar_class(h: HWND) -> Option<String> {
    unsafe {
        if !IsWindowVisible(h).as_bool() {
            return None;
        }
        let ex = WINDOW_EX_STYLE(GetWindowLongW(h, GWL_EXSTYLE) as u32);
        if click_through(ex) || crate::snipping::overlay(id(h)) {
            return None;
        }
        let forced = ex.contains(WS_EX_APPWINDOW);
        if !forced && (ex.contains(WS_EX_TOOLWINDOW) || ex.contains(WS_EX_NOACTIVATE) || GetWindow(h, GW_OWNER).is_ok_and(|o| !o.is_invalid())) {
            return None;
        }
        // Apps may ask the taskbar to leave a window out.
        if !GetPropW(h, w!("ITaskList_Deleted")).is_invalid() || cloaked(h) {
            return None;
        }
        let name = class(h);
        (!matches!(name.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")).then_some(name)
    }
}

fn window_property(h: HWND, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let s: IPropertyStore = SHGetPropertyStoreForWindow(h).ok()?;
        Some(s.GetValue(key).ok()?.to_string())
    }
}
fn process_aumid(pid: u32) -> Option<String> {
    unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut b, mut n) = ([0u16; 256], 256u32);
        let r = GetApplicationUserModelId(p, &mut n, Some(PWSTR(b.as_mut_ptr())));
        let _ = CloseHandle(p);
        r.is_ok().then(|| text(&b))
    }
}
/// A Store app can have a frame owned by another process. Match the
/// identity used by the window list, including after handle reuse.
pub fn same_owner(h: HWND, expected: u32) -> bool {
    let actual = pid(h);
    actual != 0 && (actual == expected || class(h) == "ApplicationFrameWindow" && owner_pid(h, "ApplicationFrameWindow") == expected)
}
fn owner_pid(h: HWND, class: &str) -> u32 {
    // A Store application's inner window may appear after its frame or move between frames.
    if class == "ApplicationFrameWindow" {
        if let Ok(inner) = unsafe { FindWindowExW(Some(h), None, w!("Windows.UI.Core.CoreWindow"), None) } {
            return pid(inner);
        }
    }
    pid(h)
}

impl Owner {
    fn new(pid: u32, now: Instant) -> Self {
        let process_aumid = process_aumid(pid).unwrap_or_default();
        Self { aumid: process_aumid.clone(), process_aumid, next_check: now, exe: process_path(pid).unwrap_or_default(), pid, previous_edge: None }
    }

    // Browsers can publish an app or profile identity after showing the window. Cache the process,
    // but refresh each window independently. A failed query does not erase a previously valid identity.
    fn refresh(&mut self, now: Instant, foreground: bool, read: impl FnOnce() -> Option<String>) {
        if foreground || now >= self.next_check {
            self.next_check = now + Duration::from_secs(1);
            if let Some(id) = read() {
                self.aumid = if id.is_empty() { self.process_aumid.clone() } else { id };
            }
        }
    }
}

impl Lister {
    pub fn behind_desktop(&self, h: isize, m: &crate::util::Monitor) -> bool {
        self.desktop.borrow().hides(h, m)
    }
    /// Front to back.
    pub fn list(&self) -> Vec<Win> {
        unsafe extern "system" fn add(h: HWND, l: LPARAM) -> BOOL {
            unsafe { (*(l.0 as *mut Vec<HWND>)).push(h) };
            true.into()
        }
        let mut all: Vec<HWND> = Vec::with_capacity(256);
        unsafe {
            let _ = EnumWindows(Some(add), LPARAM(&mut all as *mut _ as isize));
        }
        // Use the same z-order for coverage and task selection.
        self.desktop.replace(Desktop::snapshot(&all));
        let mut stack = self.stack.borrow_mut();
        stack.clear();
        let mut owners = self.owners.borrow_mut();
        let now = Instant::now();
        let front = foreground();
        let out: Vec<Win> = all
            .into_iter()
            .filter_map(|h| {
                let class = taskbar_class(h)?;
                let pid = owner_pid(h, &class);
                let t = title(id(h));
                stack.push((id(h), !t.is_empty()));
                if pid == 0 || t.is_empty() {
                    return None;
                }
                let o = owners.entry(id(h)).or_insert_with(|| Owner::new(pid, now));
                if o.pid != pid {
                    // Windows recycled the handle before the next enumeration.
                    *o = Owner::new(pid, now);
                }
                o.refresh(now, id(h) == front, || window_property(h, &PKEY_AppUserModel_ID));
                let monitor = unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST).0 as isize };
                if o.previous_edge.is_some_and(|(old, _, _)| old != monitor || unsafe { !IsZoomed(h).as_bool() }) {
                    o.previous_edge = None;
                }
                Some(Win { hwnd: id(h), title: t, aumid: o.aumid.clone(), exe: o.exe.clone(), pid, minimized: unsafe { IsIconic(h).as_bool() }, monitor })
            })
            .collect();
        let live: std::collections::HashSet<isize> = out.iter().map(|w| w.hwnd).collect();
        owners.retain(|h, _| live.contains(h));
        out
    }
}

/// A taskbar icon declared by this window. Never interpret a command line, expand variables,
/// or follow a URL or network path supplied by another process.
#[derive(Clone, Copy, Debug, PartialEq)]
struct IconResource<'a> {
    path: &'a str,
    index: i32,
    standalone: bool,
}
impl<'a> IconResource<'a> {
    fn parse(raw: &'a str) -> Option<Self> {
        let raw = raw.trim().trim_start_matches('@');
        let (path, index) = raw.rsplit_once(',').and_then(|(p, i)| Some((p.trim_end(), i.trim().parse::<i32>().ok()?))).unwrap_or((raw, 0));
        let path = path.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(path);
        let tail = path.get(3..)?;
        if !path.as_bytes()[0].is_ascii_alphabetic() || !path[1..].starts_with(":\\") || tail.contains([':', '/', '"', '%', '?', '*']) || tail.chars().any(char::is_control) {
            return None;
        }
        if tail.split('\\').any(|s| matches!(s, "" | "." | "..")) {
            return None;
        }
        let ext = std::path::Path::new(path).extension()?.to_str()?;
        let standalone = ext.eq_ignore_ascii_case("ico");
        (standalone || ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("dll")).then_some(Self { path, index, standalone })
    }

    fn load(self) -> Option<Pixels> {
        use windows::Win32::Storage::FileSystem::GetDriveTypeW;
        const FIXED: u32 = 3;
        unsafe {
            if GetDriveTypeW(&HSTRING::from(&self.path[..3])) != FIXED {
                return None;
            }
            let mut icon = HICON::default();
            let status = SHDefExtractIconW(&HSTRING::from(self.path), self.index, 0, Some(&mut icon), None, 64);
            if icon.is_invalid() {
                return None;
            }
            // Only the extracted copy belongs to us. Window and class handles are borrowed.
            let pixels = status.ok().ok().and_then(|()| image::from_hicon(icon));
            let _ = DestroyIcon(icon);
            pixels
        }
    }
}

fn requested_icon(w: HWND) -> Option<Pixels> {
    // One deadline for the whole lookup. Stop at the first timeout, even for a hung browser.
    let end = Instant::now() + Duration::from_millis(100);
    for kind in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
        let wait = end.saturating_duration_since(Instant::now()).as_millis() as u32;
        let mut out = 0usize;
        let flags = SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT | SMTO_BLOCK;
        // Request a consistent density for profiles on monitors with different scale factors.
        if wait == 0 || unsafe { SendMessageTimeoutW(w, WM_GETICON, WPARAM(kind as usize), LPARAM(192), flags, wait, Some(&mut out)) }.0 == 0 {
            return None;
        }
        if out != 0 {
            if let Some(p) = image::from_hicon(HICON(out as _)) {
                return Some(p);
            }
        }
    }
    None
}

/// Only for a worker thread. A standalone icon selected for a particular profile or installed web
/// app takes precedence over a browser's generic icon. A live window beats its executable or class.
pub fn icon(h: isize) -> Option<Pixels> {
    let w = hwnd(h);
    let before = pid(w);
    if before == 0 {
        return None;
    }
    let declared = window_property(w, &PKEY_AppUserModel_RelaunchIconResource);
    let resource = declared.as_deref().and_then(IconResource::parse);
    let pixels =
        resource.filter(|r| r.standalone).and_then(IconResource::load).or_else(|| requested_icon(w)).or_else(|| resource.filter(|r| !r.standalone).and_then(IconResource::load)).or_else(|| {
            [GCLP_HICON, GCLP_HICONSM].into_iter().find_map(|index| {
                let borrowed = HICON(unsafe { GetClassLongPtrW(w, index) } as _);
                (!borrowed.is_invalid()).then(|| image::from_hicon(borrowed)).flatten()
            })
        })?;
    (before == pid(w)).then(|| image::trim(pixels))
}

/// Hash the visible pixels, independent of HICON ownership, window title and invisible RGB padding.
pub fn icon_key(p: &Pixels) -> u64 {
    let mut key = 0xcbf2_9ce4_8422_2325u64;
    let mut add = |v: u32| key = (key ^ u64::from(v)).wrapping_mul(0x100_0000_01b3);
    add(p.w);
    add(p.h);
    for pixel in p.bgra.as_chunks::<4>().0 {
        add(if pixel[3] == 0 { 0 } else { u32::from_le_bytes(*pixel) });
    }
    key
}

pub fn foreground() -> isize {
    unsafe { id(GetForegroundWindow()) }
}
/// Does the program in front show a menu? `known` are the windows on the taskbar, which are none.
pub fn menu_of(process: u32, known: impl Fn(isize) -> bool) -> bool {
    let h = foreground();
    if process == 0 || pid(hwnd(h)) != process {
        return false;
    }
    unsafe {
        // An ordinary menu belongs to a window that stays hidden, others are a window themselves.
        let mut i = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let open = GetGUIThreadInfo(GetWindowThreadProcessId(hwnd(h), None), &mut i).is_ok() && (i.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE)).0 != 0;
        open || !known(h) && IsWindowVisible(hwnd(h)).as_bool() && !IsIconic(hwnd(h)).as_bool()
    }
}
/// The window itself, or the main one if it is a dialog of it.
pub fn root_owner(h: isize) -> isize {
    unsafe { id(GetAncestor(hwnd(h), GA_ROOTOWNER)) }
}
pub fn pid(h: HWND) -> u32 {
    let mut p = 0;
    unsafe { GetWindowThreadProcessId(h, Some(&mut p)) };
    p
}
pub fn exists(h: isize) -> bool {
    unsafe { IsWindow(Some(hwnd(h))).as_bool() }
}
pub fn minimized(h: isize) -> bool {
    unsafe { IsIconic(hwnd(h)).as_bool() }
}
/// A floating browser surface can share the main window's process and icon.
/// A regular framed window pinned on top by the user remains a normal window.
pub fn floating(h: isize) -> bool {
    let style = unsafe { WINDOW_STYLE(GetWindowLongW(hwnd(h), GWL_STYLE) as u32) };
    topmost(h) && (style.contains(WS_POPUP) || !style.contains(WS_CAPTION))
}

pub fn topmost(h: isize) -> bool {
    unsafe { WINDOW_EX_STYLE(GetWindowLongW(hwnd(h), GWL_EXSTYLE) as u32).contains(WS_EX_TOPMOST) }
}
pub fn activate(h: isize) {
    if !exists(h) {
        return;
    }
    if minimized(h) {
        unsafe {
            // Ask the owner to restore without blocking the shell. If the
            // request was denied, Windows' normal switch can still unminimize it.
            if !ShowWindowAsync(hwnd(h), SW_RESTORE).as_bool() {
                SwitchToThisWindow(hwnd(h), true);
                return;
            }
        }
    }
    front(h);
}
/// A hidden tool window can remain the last active popup for an app.
pub fn front(h: isize) {
    unsafe {
        let owner = hwnd(h);
        let popup = GetLastActivePopup(owner);
        let dialog =
            popup != owner && IsWindowVisible(popup).as_bool() && !IsIconic(popup).as_bool() && !cloaked(popup) && !overlay_style(WINDOW_EX_STYLE(GetWindowLongPtrW(popup, GWL_EXSTYLE) as u32));
        crate::util::foreground(if dialog { popup } else { owner });
    }
}

/// Let whoever wants to come to the front, as far as this is ours to give.
pub fn let_forward() {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
}

/// Where a window ends up when it is dropped somewhere.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Landing {
    pub monitor: isize,
    /// What will be seen of it, on the desktop.
    pub seen: Rect,
    /// Its real place, which includes the invisible edges that are there to be grabbed.
    place: Rect,
    maximized: bool,
}
fn from(r: RECT) -> Rect {
    rect(r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32)
}
/// Where window `h` goes when it is dropped at that point of the desktop. A maximised one stays
/// maximised and a full-screen one full-screen, so on the screen they are on they go nowhere.
/// Others keep their size.
pub fn landing(h: isize, x: i32, y: i32) -> Option<Landing> {
    unsafe {
        let w = hwnd(h);
        let mut p = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        GetWindowPlacement(w, &mut p).ok()?;
        let info = |m: HMONITOR| {
            let mut i = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            GetMonitorInfoW(m, &mut i).as_bool().then_some(i)
        };
        let dpi = |m: HMONITOR| {
            let (mut x, mut y) = (96, 96);
            let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y);
            x as f32
        };
        let (was, to) = (MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST), MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST));
        let (old, new) = (info(was)?, info(to)?);
        let hidden = IsIconic(w).as_bool();
        let maximized = IsZoomed(w).as_bool() || hidden && p.flags.contains(WPF_RESTORETOMAXIMIZED);
        if maximized && !hidden && was == to {
            return None;
        }
        let mut place = from(p.rcNormalPosition);
        let mut edges = [0.0; 4];
        if !hidden && !maximized {
            let mut r = RECT::default();
            GetWindowRect(w, &mut r).ok()?;
            place = from(r);
            if r == old.rcMonitor {
                let all = from(new.rcMonitor);
                return (was != to).then_some(Landing { monitor: id_of(to), seen: all, place: all, maximized });
            }
            let mut q = RECT::default();
            if DwmGetWindowAttribute(w, DWMWA_EXTENDED_FRAME_BOUNDS, &mut q as *mut _ as _, size_of::<RECT>() as u32).is_ok() {
                edges = [q.left - r.left, q.top - r.top, r.right - q.right, r.bottom - q.bottom].map(|e| e.max(0) as f32);
            }
        }
        let k = dpi(to) / dpi(was);
        let [l, t, r, b] = edges;
        let seen = land(((place.w - l - r) * k, (place.h - t - b) * k), (x as f32, y as f32), from(new.rcWork));
        let place = rect(seen.x - l * k, seen.y - t * k, seen.w + (l + r) * k, seen.h + (t + b) * k);
        Some(Landing { monitor: id_of(to), seen: if maximized { from(new.rcWork) } else { seen }, place, maximized })
    }
}
/// Move it there. `false` when Windows does not allow it, because the program
/// runs as administrator. A program that hangs moves when it is back.
pub fn move_to(h: isize, l: &Landing) -> bool {
    unsafe {
        let (w, r) = (hwnd(h), l.place);
        if IsIconic(w).as_bool() || IsZoomed(w).as_bool() {
            let p = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                flags: WPF_ASYNCWINDOWPLACEMENT,
                showCmd: SW_SHOWNOACTIVATE.0 as u32,
                rcNormalPosition: RECT { left: r.x as i32, top: r.y as i32, right: r.right() as i32, bottom: r.bottom() as i32 },
                ..Default::default()
            };
            if SetWindowPlacement(w, &p).is_err() {
                return false;
            }
        }
        // On a screen with another scale it changes its size by itself, so it is told twice.
        for _ in 0..2 {
            if SetWindowPos(w, None, r.x as i32, r.y as i32, r.w as i32, r.h as i32, SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS).is_err() {
                return false;
            }
        }
        if l.maximized {
            let _ = ShowWindowAsync(w, SW_MAXIMIZE);
        }
        true
    }
}
fn id_of(m: HMONITOR) -> isize {
    m.0 as isize
}
pub fn minimize(h: isize) {
    unsafe {
        // A program that runs as administrator does not take this from us, but it does take the command of its own menu.
        if !ShowWindowAsync(hwnd(h), SW_MINIMIZE).as_bool() {
            let _ = PostMessageW(Some(hwnd(h)), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
        }
    }
}
/// Win+Up and Win+Down, for a window that has the buttons for it.
pub fn resize(h: isize, up: bool) {
    unsafe {
        let w = hwnd(h);
        let style = GetWindowLongW(w, GWL_STYLE) as u32;
        let (needs, to) = match (up, IsZoomed(w).as_bool()) {
            (true, _) => (WS_MAXIMIZEBOX, SW_MAXIMIZE),
            (false, true) => (WS_MAXIMIZEBOX, SW_RESTORE),
            (false, false) => (WS_MINIMIZEBOX, SW_MINIMIZE),
        };
        if style & needs.0 != 0 {
            let _ = ShowWindowAsync(w, to);
        }
    }
}
pub fn close(h: isize) {
    unsafe {
        let _ = PostMessageW(Some(hwnd(h)), WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0));
    }
}
pub fn hung(h: isize) -> bool {
    unsafe { IsHungAppWindow(hwnd(h)).as_bool() }
}
/// The process that draws the desktop.
pub fn is_shell(pid: u32) -> bool {
    let mut p = 0;
    unsafe { GetWindowThreadProcessId(GetShellWindow(), Some(&mut p)) };
    pid == 0 || pid == p
}
/// Explorer can put the desktop in front without minimizing a fullscreen client.
pub fn desktop_surface(h: isize) -> bool {
    h != 0 && matches!(class(hwnd(h)).as_str(), "Progman" | "WorkerW") && is_shell(pid(hwnd(h)))
}
/// End a program, but never the desktop.
pub fn end_task(pid: u32) -> bool {
    !is_shell(pid) && end(pid)
}
pub fn end(pid: u32) -> bool {
    unsafe {
        let Ok(p) = OpenProcess(PROCESS_TERMINATE, false, pid) else { return false };
        let r = TerminateProcess(p, 1).is_ok();
        let _ = CloseHandle(p);
        r
    }
}
pub fn elevated(pid: u32) -> bool {
    use windows::Win32::Security::*;
    unsafe {
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return true };
        let mut t = HANDLE::default();
        let mut e = TOKEN_ELEVATION::default();
        let mut n = 0;
        let ok = OpenProcessToken(p, TOKEN_QUERY, &mut t).is_ok() && GetTokenInformation(t, TokenElevation, Some(&mut e as *mut _ as _), size_of::<TOKEN_ELEVATION>() as u32, &mut n).is_ok();
        let _ = CloseHandle(t);
        let _ = CloseHandle(p);
        !ok || e.TokenIsElevated != 0
    }
}

mod frame_edges;
pub use frame_edges::{FrameEdges, VirtualFrame};
mod presentation;
pub use presentation::{spans_display, Presentation};
mod steam;

fn excluded_surface(class: &str) -> bool {
    matches!(class, "Progman" | "WorkerW" | "Shell_TrayWnd" | "XamlExplorerHostIslandWindow" | "IslandWindow" | "Windows.UI.Core.CoreWindow" | "ForegroundStaging" | "MultitaskingViewFrame")
}
fn is_fullscreen_window(class: &str, style: WINDOW_STYLE, zoomed: bool, r: RECT, q: RECT) -> bool {
    if excluded_surface(class) || style.contains(WS_CHILD) {
        return false;
    }
    // Programs that draw their own title bar clear `WS_CAPTION`, or resize to `rcWork` without
    // `WS_MAXIMIZE`, and while the taskbar is hidden `rcWork` is the whole screen.
    // Being maximised alone says nothing: a browser that was maximised still is while it plays a video in full
    // screen, but it has taken its frame off.
    let resizable = style.contains(WS_THICKFRAME);
    let maximised = zoomed || style.contains(WS_MAXIMIZE);
    // A new app can fill the display briefly before Windows applies its
    // maximized placement. A normal title bar still marks a windowed app.
    if style.contains(WS_CAPTION) || resizable && (maximised || !style.contains(WS_POPUP)) {
        return false;
    }
    presentation::covers(r, q)
}
/// Accept only a whole monitor plus symmetric invisible resize borders.
/// Windows sometimes shifts a maximized frame by exactly one bar thickness
/// on a work-area change while keeping its old full height.
fn inset_maximized(style: WINDOW_STYLE, raw: RECT, screen: RECT, strip: i32) -> Option<RECT> {
    if strip == 0
        || !style.contains(WS_MAXIMIZE | WS_CAPTION | WS_THICKFRAME | WS_MAXIMIZEBOX)
        || (style & (WS_CHILD | WS_POPUP)).0 != 0
        || screen.top.checked_add(strip.checked_abs()?)? >= screen.bottom
    {
        return None;
    }
    let pad = screen.left.checked_sub(raw.left)?;
    if !(0..=48).contains(&pad) || raw.right.checked_sub(screen.right)? != pad {
        return None;
    }
    let top = screen.top.checked_sub(pad)?;
    let bottom = screen.bottom.checked_add(pad)?;
    let offset = raw.top.checked_sub(top)?;
    if (offset != 0 && (pad == 0 || offset != strip)) || raw.bottom.checked_sub(bottom)? != offset {
        return None;
    }
    // Anchor both edges to the monitor, never to a possibly shifted window.
    Some(RECT { top: top.checked_add(strip.max(0))?, bottom: bottom.checked_add(strip.min(0))?, ..raw })
}

fn stale_maximize(style: WINDOW_STYLE, raw: RECT, screen: RECT, work: RECT, strip: i32) -> Option<RECT> {
    let expected = RECT { top: screen.top.checked_add(strip.max(0))?, bottom: screen.bottom.checked_add(strip.min(0))?, ..screen };
    if work != expected {
        return None;
    }
    inset_maximized(style, raw, screen, strip)
}

/// With a background game Windows still reports the full display. Fit
/// a maximized window above that game, without broadcasting a new
/// work area to every other window. Respect any other app's reservation.
fn over_game_maximize(style: WINDOW_STYLE, raw: RECT, screen: RECT, work: RECT, strip: i32) -> Option<RECT> {
    if work != screen {
        return None;
    }
    inset_maximized(style, raw, screen, strip)
}

// Restarting Explorer's work area can translate a maximized window without
// shrinking it. Behind a game we normally leave every frame alone. Repair
// only a padded desktop frame whose visible bounds independently confirm
// that exact one-strip translation, before the next Alt+Tab exposes it.
fn displaced_maximize(style: WINDOW_STYLE, raw: RECT, screen: RECT, work: RECT, strip: i32, visible: impl FnOnce() -> Option<RECT>) -> Option<RECT> {
    let target = over_game_maximize(style, raw, screen, work, strip)?;
    let pad = screen.left.checked_sub(raw.left)?;
    let shifted = RECT { top: screen.top.checked_add(strip)?, bottom: screen.bottom.checked_add(strip)?, ..screen };
    (pad > 0 && raw.top.checked_add(pad)? == shifted.top && visible()? == shifted).then_some(target)
}

// Some frameworks inset each side differently. Accept those only when
// DWM independently confirms the entire visible frame equals this display.
fn measured_maximize(style: WINDOW_STYLE, raw: RECT, screen: RECT, work: RECT, strip: i32, visible: impl FnOnce() -> Option<RECT>) -> Option<RECT> {
    let expected = inset_maximized(style, screen, screen, strip)?;
    if work != screen && work != expected {
        return None;
    }
    let insets = [screen.left.checked_sub(raw.left)?, screen.top.checked_sub(raw.top)?, raw.right.checked_sub(screen.right)?, raw.bottom.checked_sub(screen.bottom)?];
    if !insets.iter().all(|p| (0..=48).contains(p)) || visible()? != screen {
        return None;
    }
    Some(RECT { top: raw.top.checked_add(strip.max(0))?, bottom: raw.bottom.checked_add(strip.min(0))?, ..raw })
}

/// Windows 10 can publish the previous work area while Explorer is still
/// registering the replacement bar. Accept only an exact maximized frame
/// around a known work area. Preserve reservations made by other apps.
fn win10_maximize(style: WINDOW_STYLE, raw: RECT, screen: RECT, work: RECT, strip: i32, previous: i32, visible: impl FnOnce() -> Option<RECT>) -> Option<RECT> {
    let target = inset_maximized(style, screen, screen, strip)?;
    if work == screen || work == target {
        if let Some(fit) = inset_maximized(style, raw, screen, strip) {
            return Some(fit);
        }
        if previous != 0 && previous != strip {
            let old = inset_maximized(style, screen, screen, previous)?;
            let pad = old.left.checked_sub(raw.left)?;
            if (0..=48).contains(&pad) && raw.right.checked_sub(old.right)? == pad && old.top.checked_sub(raw.top)? == pad && raw.bottom.checked_sub(old.bottom)? == pad {
                return Some(RECT { top: target.top.checked_sub(pad)?, bottom: target.bottom.checked_add(pad)?, ..raw });
            }
        }
        return measured_maximize(style, raw, screen, work, strip, visible);
    }
    // A second AppBar (e.g. a native bottom taskbar) can coexist with
    // ours. Only take the missing pixels on our own edge.
    if work.left < screen.left || work.top < screen.top || work.right > screen.right || work.bottom > screen.bottom || work.right <= work.left || work.bottom <= work.top {
        return None;
    }
    let remaining = if strip > 0 { target.top.checked_sub(work.top)?.max(0) } else { target.bottom.checked_sub(work.bottom)?.min(0) };
    if remaining == 0 {
        return None;
    }
    inset_maximized(style, raw, work, remaining)
}

fn client_bounds(w: HWND) -> Option<RECT> {
    let mut client = RECT::default();
    let mut origin = POINT::default();
    unsafe {
        GetClientRect(w, &mut client).ok()?;
        if client.right <= 0 || client.bottom <= 0 || !ClientToScreen(w, &mut origin).as_bool() {
            return None;
        }
    }
    Some(RECT { left: origin.x, top: origin.y, right: origin.x.checked_add(client.right)?, bottom: origin.y.checked_add(client.bottom)? })
}

fn visible_frame(w: HWND) -> Option<RECT> {
    let mut frame = RECT::default();
    unsafe { DwmGetWindowAttribute(w, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut frame as *mut RECT).cast(), size_of::<RECT>() as u32).ok()? };
    Some(frame)
}

// inset_maximized has already verified a resizable, maximized captioned
// frame with equal borders. Some Chromium windows have no system menu,
// even when they draw their own maximize and restore buttons.
fn desktop_placement(style: WINDOW_STYLE, raw: RECT, screen: RECT, client: RECT, class: &str) -> Option<SET_WINDOW_POS_FLAGS> {
    let pad = screen.left.checked_sub(raw.left)?;
    let padded = pad > 0;
    let inside = RECT { top: raw.top.checked_add(pad)?, bottom: raw.bottom.checked_sub(pad)?, ..screen };
    let chromium = padded && style.contains(WS_MINIMIZEBOX) && class.starts_with("Chrome_WidgetWin_");
    if client.bottom - client.top >= screen.bottom - screen.top
        && !((client == inside || (client == screen && raw.top <= screen.top && raw.bottom >= screen.bottom)) && padded && (style.contains(WS_SYSMENU) || chromium))
    {
        return None;
    }
    let mut flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS;
    // Chromium can rewrite WM_WINDOWPOSCHANGING to the entire OS work
    // area. Over a background game that would undo the bar's inset. Keep
    // WM_WINDOWPOSCHANGED so the renderer still learns the new size.
    if chromium {
        flags |= SWP_NOSENDCHANGING;
    }
    Some(flags)
}

fn moving_or_sizing(w: HWND) -> bool {
    let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    unsafe { GetGUIThreadInfo(GetWindowThreadProcessId(w, None), &mut info).is_ok() && info.flags.contains(GUI_INMOVESIZE) }
}

enum FitGuard {
    Foreground,
    AboveGame { front: isize, game: isize },
    BehindGame { front: isize, game: isize, game_pid: u32 },
    OtherDesktopWindow { front: isize, process: u32 },
}

// A stale task list must not move a different window that inherited a
// handle, or one now hidden by a game, the desktop or a maximized app.
fn still_exposed(h: isize, monitor: isize, process: u32) -> bool {
    let w = hwnd(h);
    unsafe {
        if process == 0 || pid(w) != process || MonitorFromWindow(w, MONITOR_DEFAULTTONULL).0 as isize != monitor || taskbar_class(w).is_none() {
            return false;
        }
        let mut m = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(HMONITOR(monitor as _), &mut m).as_bool() {
            return false;
        }
        let mut above = w;
        let shell = GetShellWindow();
        for _ in 0..256 {
            let Ok(next) = GetWindow(above, GW_HWNDPREV) else { return true };
            if next.is_invalid() {
                return true;
            }
            above = next;
            if !IsWindowVisible(next).as_bool() || IsIconic(next).as_bool() || pid(next) == GetCurrentProcessId() {
                continue;
            }
            let mut raw = RECT::default();
            if GetWindowRect(next, &mut raw).is_err() {
                continue;
            }
            let covers = presentation::covers(raw, m.rcMonitor);
            if (covers || IsZoomed(next).as_bool() && MonitorFromWindow(next, MONITOR_DEFAULTTONULL).0 as isize == monitor) && (next == shell || taskbar_class(next).is_some()) {
                return false;
            }
        }
    }
    false
}

pub struct DesktopFit {
    pub h: isize,
    guard: FitGuard,
    pub monitor: isize,
    pub strip: i32,
    process: u32,
    screen: RECT,
    work: RECT,
    style: WINDOW_STYLE,
    flags: SET_WINDOW_POS_FLAGS,
    raw: RECT,
    fit: RECT,
}

impl DesktopFit {
    /// A retry budget belongs to one process and one measured placement.
    pub fn geometry(&self) -> (u32, [i32; 8]) {
        let (a, b) = (self.raw, self.work);
        (self.process, [a.left, a.top, a.right, a.bottom, b.left, b.top, b.right, b.bottom])
    }
    /// Do not follow an app into the background or fight a user drag.
    pub fn apply(self) {
        let current = foreground();
        let allowed = match self.guard {
            FitGuard::Foreground => current == self.h,
            FitGuard::AboveGame { front, game } => current == front && front != game && still_above(self.h, game),
            FitGuard::BehindGame { front, game, game_pid } => current == front && front != game && pid(hwnd(game)) == game_pid && spans_display(game, self.monitor) && still_above(game, self.h),
            FitGuard::OtherDesktopWindow { front, process } => current == front && still_exposed(self.h, self.monitor, process),
        };
        if allowed {
            self.place();
        }
    }

    /// A confirmed desktop frame can reject the first position request.
    /// Do not repeatedly send the same proposal to its sizing handler.
    pub fn retry(mut self) {
        self.flags |= SWP_NOSENDCHANGING;
        self.apply();
    }

    fn place(self) {
        let w = hwnd(self.h);
        unsafe {
            let mut raw = RECT::default();
            let mut current = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let monitor = MonitorFromWindow(w, MONITOR_DEFAULTTONULL);
            if self.process == 0
                || pid(w) != self.process
                || monitor.0 as isize != self.monitor
                || !GetMonitorInfoW(monitor, &mut current).as_bool()
                || current.rcMonitor != self.screen
                || current.rcWork != self.work
                || !IsWindowVisible(w).as_bool()
                || cloaked(w)
                || moving_or_sizing(w)
                || WINDOW_STYLE(GetWindowLongW(w, GWL_STYLE) as u32) != self.style
                || !IsZoomed(w).as_bool()
                || IsIconic(w).as_bool()
                || GetWindowRect(w, &mut raw).is_err()
                || raw != self.raw
            {
                return;
            }
            let fit = self.fit;
            let _ = SetWindowPos(w, None, fit.left, fit.top, fit.right - fit.left, fit.bottom - fit.top, self.flags);
        }
    }
}

/// Shell creation can precede activation. Only use an existing OS reservation here.
pub fn fit_new_maximized(h: isize, games: &[String], strip: impl FnOnce(isize) -> Option<i32>) {
    if let Some(fit) = desktop_fit_inner(h, games, |id| Some((strip(id)?, DesktopArea::Reserved)), None) {
        fit.place();
    }
}

#[derive(Clone, Copy)]
enum DesktopArea {
    Reserved,
    AboveGame,
    BehindGame,
    Win10(i32),
}

fn strip_area(screen: RECT, strip: i32) -> Option<RECT> {
    let top = screen.top.checked_add(strip.max(0))?;
    let bottom = screen.bottom.checked_add(strip.min(0))?;
    (strip != 0 && top < bottom).then_some(RECT { top, bottom, ..screen })
}

fn owns_edge(area: DesktopArea, work: RECT, screen: RECT, strip: i32) -> bool {
    !matches!(area, DesktopArea::Win10(_)) && strip_area(screen, strip).is_some_and(|target| work == target || (work == screen && matches!(area, DesktopArea::AboveGame)))
}

// Reconstruct the exact invisible border of a maximized desktop window.
// A snapped or restored window never qualifies just because it touches an edge.
fn framed_area(screen: RECT, raw: RECT, strip: i32) -> Option<RECT> {
    let pad = screen.left.checked_sub(raw.left)?;
    if !(0..=48).contains(&pad) || raw.right.checked_sub(screen.right)? != pad {
        return None;
    }
    let area = strip_area(screen, strip)?;
    Some(RECT { top: area.top.checked_sub(pad)?, bottom: area.bottom.checked_add(pad)?, ..raw })
}

// Chromium can leave a small taskbar gap at the bottom of its maximized
// client. Allow for rounding at 100–200% scaling, never an arbitrary inset.
fn bottom_gap(area: RECT, client: RECT) -> Option<i32> {
    let gap = area.bottom.checked_sub(client.bottom)?;
    (client.left == area.left && client.right == area.right && client.top == area.top && (0..=4).contains(&gap)).then_some(gap)
}

// A smaller foreground window may leave a maximized app visible behind it.
// Stop if a window actually occupies the edge: never cover its controls.
fn edge_decision(screen: RECT, strip: i32, visible: RECT, zoomed: bool) -> Option<bool> {
    if visible.right <= screen.left || visible.left >= screen.right || visible.bottom <= screen.top || visible.top >= screen.bottom {
        return None;
    }
    let area = strip_area(screen, strip)?;
    if zoomed {
        return Some(bottom_gap(area, visible).is_some());
    }
    (if strip > 0 { visible.top < area.top } else { visible.bottom > area.bottom }).then_some(false)
}

impl Lister {
    // A game can stay foreground longer than the short display-change grace
    // period. Remember only windows observed at the old edge, bound to the
    // window's owner and monitor. Repeated settings changes may precede Alt+Tab.
    pub fn remember_edge(&self, m: &crate::util::Monitor, strip: i32) {
        let screen = RECT { left: m.x, top: m.y, right: m.x + m.w, bottom: m.y + m.h };
        for (&h, owner) in self.owners.borrow_mut().iter_mut() {
            let w = hwnd(h);
            let mut raw = RECT::default();
            unsafe {
                if !IsZoomed(w).as_bool() || IsIconic(w).as_bool() || MonitorFromWindow(w, MONITOR_DEFAULTTONULL).0 as isize != m.id || GetWindowRect(w, &mut raw).is_err() {
                    continue;
                }
            }
            let at_edge = framed_area(screen, raw, strip) == Some(raw) || steam::host(&owner.exe) && strip_area(screen, strip).and_then(|area| steam::gap(area, raw)).is_some();
            if at_edge && pid(w) == owner.pid {
                owner.previous_edge = Some((m.id, strip, raw));
            }
        }
    }

    fn previous_edge(&self, h: isize, monitor: isize, raw: RECT) -> Option<i32> {
        let mut owners = self.owners.borrow_mut();
        let owner = owners.get_mut(&h)?;
        let (display, strip, bounds) = owner.previous_edge?;
        if monitor == display && raw == bounds && pid(hwnd(h)) == owner.pid {
            Some(strip)
        } else {
            owner.previous_edge = None;
            None
        }
    }

    /// The second part of the callback's result permits a virtual edge
    /// only over a confirmed fullscreen presentation.
    pub fn desktop_fit(&self, h: isize, games: &[String], strip: impl FnOnce(isize) -> Option<(i32, bool)>) -> Option<DesktopFit> {
        desktop_fit_inner(
            h,
            games,
            |id| {
                let (height, background) = strip(id)?;
                Some((height, if background { DesktopArea::AboveGame } else { DesktopArea::Reserved }))
            },
            Some(self),
        )
    }

    pub fn virtual_gap(&self, front: isize, game: isize, m: &crate::util::Monitor, strip: i32) -> bool {
        if front == game || front == 0 {
            return false;
        }
        let screen = RECT { left: m.x, top: m.y, right: m.x + m.w, bottom: m.y + m.h };
        let stack = self.stack.borrow();
        // Alt+Tab can precede the next snapshot. Never look through a game
        // whose position in the window stack is still unknown.
        let end = stack.iter().position(|&(h, _)| h == game).unwrap_or(0);
        let candidates = std::iter::once(front).chain(stack[..end].iter().map(|&(h, _)| h).filter(|&h| h != front));
        for h in candidates {
            let w = hwnd(h);
            unsafe {
                if self.behind_desktop(h, m) || pid(w) == GetCurrentProcessId() || IsIconic(w).as_bool() || !IsWindowVisible(w).as_bool() || cloaked(w) {
                    continue;
                }
                let mut visible = RECT::default();
                if DwmGetWindowAttribute(w, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut visible as *mut RECT).cast(), size_of::<RECT>() as u32).is_err() {
                    continue;
                }
                if let Some(show) = edge_decision(screen, strip, visible, IsZoomed(w).as_bool()) {
                    return show && (h == front || still_above(h, game));
                }
            }
        }
        false
    }
}

// Some Chromium hosts drop WS_CAPTION and all resize padding when maximized.
// Require a nonzero taskbar gap also confirmed by DWM: a genuine
// fullscreen client, even one retaining WS_MAXIMIZE, must never be inset.
fn frameless_chromium(style: WINDOW_STYLE, ex: WINDOW_EX_STYLE, class: &str, raw: RECT, client: RECT, visible: Option<RECT>, target: RECT) -> Option<RECT> {
    if !class.starts_with("Chrome_WidgetWin_")
        || !style.contains(WS_MAXIMIZE | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX)
        || (style & (WS_CHILD | WS_POPUP | WS_CAPTION)).0 != 0
        || !ex.contains(WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP)
        || bottom_gap(raw, client)? == 0
        || visible != Some(client)
        || raw == target
    {
        return None;
    }
    Some(target)
}

fn desktop_fit_inner(h: isize, games: &[String], strip: impl FnOnce(isize) -> Option<(i32, DesktopArea)>, lister: Option<&Lister>) -> Option<DesktopFit> {
    let w = hwnd(h);
    unsafe {
        if h == 0 || !IsZoomed(w).as_bool() || IsIconic(w).as_bool() || pid(w) == GetCurrentProcessId() {
            return None;
        }
        let monitor = MonitorFromWindow(w, MONITOR_DEFAULTTONULL);
        let (height, area) = strip(monitor.0 as isize)?;
        let mut m = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mut raw = RECT::default();
        if !GetMonitorInfoW(monitor, &mut m).as_bool() || GetWindowRect(w, &mut raw).is_err() {
            return None;
        }
        let style = WINDOW_STYLE(GetWindowLongW(w, GWL_STYLE) as u32);
        let visible = || visible_frame(w);
        let ours = owns_edge(area, m.rcWork, m.rcMonitor, height);
        let previous = if ours { lister.and_then(|l| l.previous_edge(h, monitor.0 as isize, raw)).filter(|&prev| prev != height) } else { None };
        let old = previous.is_some_and(|prev| framed_area(m.rcMonitor, raw, prev) == Some(raw));
        let standard = match area {
            DesktopArea::Win10(previous) => win10_maximize(style, raw, m.rcMonitor, m.rcWork, height, previous, visible),
            DesktopArea::BehindGame => Some(displaced_maximize(style, raw, m.rcMonitor, m.rcWork, height, visible)?),
            DesktopArea::Reserved if m.rcWork == m.rcMonitor => None,
            _ if old && inset_maximized(style, m.rcMonitor, m.rcMonitor, height).is_some() => framed_area(m.rcMonitor, raw, height),
            _ => {
                let layout = if m.rcWork == m.rcMonitor { over_game_maximize } else { stale_maximize };
                layout(style, raw, m.rcMonitor, m.rcWork, height).or_else(|| measured_maximize(style, raw, m.rcMonitor, m.rcWork, height, visible))
            }
        };
        let custom = ours && (raw == m.rcMonitor || old && raw.left == m.rcMonitor.left);
        // A popup can qualify only through the independently verified
        // Steam desktop path. Never change the general fullscreen rules.
        let steam_fit = if ours && steam::style(style) { steam::target(m.rcMonitor, raw, height, previous) } else { None };
        if standard.is_none() && !custom && steam_fit.is_none() {
            return None;
        }
        let ex = WINDOW_EX_STYLE(GetWindowLongW(w, GWL_EXSTYLE) as u32);
        if (ex & (WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT)).0 != 0
            || GetWindow(w, GW_OWNER).is_ok_and(|o| !o.is_invalid())
            // A drag should not consume any of the caller's limited retries.
            || moving_or_sizing(w)
        {
            return None;
        }
        let client = client_bounds(w)?;
        let class = taskbar_class(w)?;
        let mut flags = desktop_placement(style, raw, m.rcMonitor, client, &class)?;
        let fit = if let Some(fit) = standard {
            fit
        } else if let Some(fit) = steam_fit {
            if raw != client || visible() != Some(raw) || !steam::desktop_host(w, style, ex, &class) {
                return None;
            }
            flags |= SWP_NOSENDCHANGING;
            fit
        } else {
            flags |= SWP_NOSENDCHANGING;
            frameless_chromium(style, ex, &class, raw, client, visible(), strip_area(m.rcMonitor, height)?)?
        };
        // Games can acquire their borderless style several frames after creation.
        if known_game(h, None, games) || foreground() == h && game_running() {
            return None;
        }
        Some(DesktopFit { h, guard: FitGuard::Foreground, monitor: monitor.0 as isize, strip: height, process: pid(w), screen: m.rcMonitor, work: m.rcWork, style, flags, raw, fit })
    }
}

fn still_above(h: isize, game: isize) -> bool {
    // A cached window list can predate Alt+Tab. Validate only candidates
    // that actually need a correction, bounding the walk if z-order changes.
    let mut w = hwnd(game);
    for _ in 0..256 {
        let Ok(prev) = (unsafe { GetWindow(w, GW_HWNDPREV) }) else { break };
        if prev.is_invalid() {
            break;
        }
        if id(prev) == h {
            return true;
        }
        w = prev;
    }
    false
}

impl Lister {
    /// Find the frontmost maximized desktop frame on one uncovered display.
    /// A small active window on either display is not a reason to skip it.
    pub fn exposed_fit(&self, front: isize, m: &crate::util::Monitor, strip: i32, win10_previous: Option<i32>, games: &[String]) -> Option<DesktopFit> {
        let stack = self.stack.borrow();
        let candidates = std::iter::once(front).chain(stack.iter().filter(|(h, titled)| *h != front && *titled).map(|(h, _)| *h));
        for h in candidates {
            let w = hwnd(h);
            if self.behind_desktop(h, m) || unsafe { !IsZoomed(w).as_bool() || IsIconic(w).as_bool() || MonitorFromWindow(w, MONITOR_DEFAULTTONULL).0 as isize != m.id } {
                continue;
            }
            if taskbar_class(w).is_none() {
                continue;
            }
            // Stop at this frame even when it is already fitted. Apps
            // behind it are not visible and need no work.
            let area = win10_previous.map_or(DesktopArea::Reserved, DesktopArea::Win10);
            let mut fit = desktop_fit_inner(h, games, |id| (id == m.id).then_some((strip, area)), Some(self))?;
            if h != front {
                fit.guard = FitGuard::OtherDesktopWindow { front, process: fit.process };
            }
            return Some(fit);
        }
        None
    }

    /// Fit visible title bars above a background game. Below it, repair
    /// only a confirmed off-screen frame left by a taskbar handoff.
    pub fn fits_around_game(&self, front: isize, game: isize, m: &crate::util::Monitor, strip: i32, games: &[String]) -> Vec<DesktopFit> {
        if front == 0 || front == game || game == 0 {
            return Vec::new();
        }
        let stack = self.stack.borrow();
        let Some(index) = stack.iter().position(|&(h, _)| h == game) else { return Vec::new() };
        stack
            .iter()
            .enumerate()
            .filter_map(|(i, &(h, titled))| {
                if !titled || h == front || h == game || self.behind_desktop(h, m) {
                    return None;
                }
                let area = if i < index { DesktopArea::AboveGame } else { DesktopArea::BehindGame };
                let mut fit = desktop_fit_inner(h, games, |id| (id == m.id).then_some((strip, area)), Some(self))?;
                fit.guard = if i < index {
                    FitGuard::AboveGame { front, game }
                } else {
                    let game_pid = pid(hwnd(game));
                    if game_pid == 0 || game_pid == fit.process {
                        return None;
                    }
                    FitGuard::BehindGame { front, game, game_pid }
                };
                Some(fit)
            })
            .collect()
    }
}

/// A frameless app can request the entire display at the work area's origin.
/// Windows can also displace it a second time during a taskbar handoff.
/// Only correct an exact monitor-sized popup shifted by our own edge reservation.
fn strip_displacement(style: WINDOW_STYLE, zoomed: bool, r: RECT, screen: RECT, client: RECT, strip: i32) -> bool {
    let dy = i64::from(r.top) - i64::from(screen.top);
    let strip = i64::from(strip);
    strip != 0
        && (dy == strip || dy == 2 * strip)
        && !zoomed
        // Some engines switch to a bare style instead of WS_POPUP.
        && (style & (WS_MAXIMIZE | WS_CHILD | WS_CAPTION | WS_THICKFRAME | WS_DLGFRAME | WS_BORDER)).0 == 0
        && r.left == screen.left
        && r.right == screen.right
        && i64::from(r.bottom) - i64::from(screen.bottom) == dy
        && client.left == 0
        && client.top == 0
        && client.right == screen.right - screen.left
        && client.bottom == screen.bottom - screen.top
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    Full,
    Displaced,
}

/// Monitor that owns most of the window. Use Lister::presentation for per-screen decisions.
pub fn fullscreen(h: isize) -> Option<isize> {
    if h == 0 {
        return None;
    }
    let m = unsafe { MonitorFromWindow(hwnd(h), MONITOR_DEFAULTTONULL) }.0 as isize;
    fullscreen_on(h, m, 0).map(|_| m)
}

pub fn fullscreen_on(h: isize, monitor: isize, strip: i32) -> Option<Coverage> {
    presentation::classify(h, monitor, strip)
}

/// Move only a still-displaced foreground client, using the *current* display
/// origin. Display handles and positions can change during a mode switch.
pub fn align_fullscreen(h: isize, m: &crate::util::Monitor, strip: i32, games: &[String]) {
    if foreground() != h || !presentation::still_displaced(h, m.id, strip, games) {
        return;
    }
    unsafe {
        let mut i = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(HMONITOR(m.id as _), &mut i).as_bool() || i.rcMonitor != (RECT { left: m.x, top: m.y, right: m.x + m.w, bottom: m.y + m.h }) {
            return;
        }
        if foreground() == h {
            let _ = SetWindowPos(hwnd(h), None, m.x, m.y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS);
        }
    }
}
/// Does what is visible of a window reach into this part of a monitor (`left, top, right, bottom`)?
pub fn reaches(h: isize, monitor: isize, (l, t, r, b): (i32, i32, i32, i32)) -> bool {
    unsafe {
        let w = hwnd(h);
        // A maximised window hangs a little over the edges, into the next monitor.
        if IsZoomed(w).as_bool() && MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST).0 as isize != monitor {
            return false;
        }
        let mut q = RECT::default();
        // Without the invisible edges that are there to be grabbed.
        if DwmGetWindowAttribute(w, DWMWA_EXTENDED_FRAME_BOUNDS, &mut q as *mut _ as _, size_of::<RECT>() as u32).is_err() && GetWindowRect(w, &mut q).is_err() {
            return false;
        }
        q.left < r && q.right > l && q.top < b && q.bottom > t
    }
}
fn is_native_start(exe: &str) -> bool {
    file_stem(exe).eq_ignore_ascii_case("StartMenuExperienceHost")
}

/// Explorer can open Start by itself, e.g. from a shell button. Check
/// ownership only on the UI thread, never from the keyboard hook.
pub fn native_start(h: isize) -> bool {
    if h == 0 {
        return false;
    }
    let w = hwnd(h);
    let p = owner_pid(w, &class(w));
    p != 0 && p != unsafe { GetCurrentProcessId() } && process_path(p).is_some_and(|exe| is_native_start(&exe))
}

fn is_shell_overlay(class: &str, exe: &str) -> bool {
    if matches!(class, "MultitaskingViewFrame" | "XamlExplorerHostIslandWindow" | "ForegroundStaging") {
        return true;
    }
    let name = file_stem(exe);
    is_native_start(exe)
        || name.eq_ignore_ascii_case("SearchHost")
        || name.eq_ignore_ascii_case("SearchApp")
        || name.eq_ignore_ascii_case("SearchUI")
        || name.eq_ignore_ascii_case("ShellExperienceHost")
}

/// Desktop overlays above the foreground app do not consume an Alt+Tab step.
pub fn switchable(w: &Win) -> bool {
    let h = hwnd(w.hwnd);
    unsafe {
        if w.pid == 0 || w.pid == GetCurrentProcessId() || !IsWindowVisible(h).as_bool() || cloaked(h) || overlay_style(WINDOW_EX_STYLE(GetWindowLongW(h, GWL_EXSTYLE) as u32)) {
            return false;
        }
        let c = class(h);
        owner_pid(h, &c) == w.pid && !is_shell_overlay(&c, &w.exe)
    }
}

/// Whether `h` belongs to a native Windows shell overlay (Start menu, Search, Task View, etc.).
pub fn shell_overlay(h: isize) -> bool {
    if h == 0 {
        return false;
    }
    unsafe {
        let w = hwnd(h);
        let c = class(w);
        let p = owner_pid(w, &c);
        if p == 0 || p == GetCurrentProcessId() {
            return false;
        }
        let exe = process_path(p).unwrap_or_default();
        is_shell_overlay(&c, &exe)
    }
}

pub fn known_game(h: isize, cached: Option<&str>, configured: &[String]) -> bool {
    let exe = match cached.filter(|exe| !exe.is_empty()) {
        Some(path) => path.to_lowercase(),
        None => {
            let w = hwnd(h);
            let Some(path) = process_path(owner_pid(w, &class(w))) else { return false };
            path.to_lowercase()
        }
    };
    exe.contains("\\steamapps\\common\\") || configured.iter().any(|e| !e.is_empty() && exe.ends_with(&e.to_lowercase())) || listed_game(&exe)
}

/// Windows itself says a full-screen game is running.
pub fn game_running() -> bool {
    unsafe { SHQueryUserNotificationState().is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN) }
}

/// What Explorer puts its own surfaces in: the bubbles for volume and brightness, but also Alt+Tab and Task View.
const ISLAND: &str = "XamlExplorerHostIslandWindow";
/// Small enough for a bubble. The others cover the screen, or most of it.
fn bubble_size(r: RECT, screen: RECT) -> bool {
    let size = |r: RECT| (r.right - r.left, r.bottom - r.top);
    let ((w, h), (sw, sh)) = (size(r), size(screen));
    w > 0 && h > 0 && w * 3 < sw && h * 6 < sh
}
fn is_bubble(h: HWND) -> bool {
    unsafe {
        let mut r = RECT::default();
        let mut m = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetWindowRect(h, &mut r).is_ok() && GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut m).as_bool() && bubble_size(r, m.rcMonitor)
    }
}
/// Hide it, if it is still what it was. Explorer shows it again by itself the next time, whether we are there or not.
pub fn hide_bubble(h: isize) {
    let h = hwnd(h);
    unsafe {
        if IsWindowVisible(h).as_bool() && class(h) == ISLAND && is_bubble(h) {
            // Not waiting: if Explorer hangs, the bar must not hang with it.
            let _ = ShowWindowAsync(h, SW_HIDE);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    /// OLE owns the pointer. Only the capture window identity is observed.
    OleCapture(isize, bool),
    /// Something appeared, disappeared, moved between desktops, was dropped somewhere or minimised.
    List,
    /// The Windows clipping overlay has appeared.
    Snipping(isize),
    /// Another process took the foreground.
    Foreground,
    /// Windows Start changed visibility, possibly without a focus change.
    Launcher,
    /// The window in front moved or changed size, including F11 transitions.
    Moved,
    /// A top-level window disappeared, possibly exposing a game.
    Hidden(isize),
    /// A taskbar window of Explorer was shown.
    Taskbar,
    /// A window like the one Windows shows the volume in; which one.
    Bubble(isize),
}

/// While a window is dragged it moves with every step of the mouse; this often is enough.
const MOVES: Duration = Duration::from_millis(50);

thread_local! {
    static CAPTURE: Cell<isize> = const { Cell::new(0) };
    static POST: RefCell<Option<Post<Change>>> = const { RefCell::new(None) };
    static FOLLOWED: RefCell<HashMap<u32, HWINEVENTHOOK>> = RefCell::new(HashMap::new());
    static MOVED: Cell<Option<Instant>> = const { Cell::new(None) };
    static SHOWN: Cell<Option<Instant>> = const { Cell::new(None) };
}

const FOLLOW_DISPLAYS: u32 = WM_APP + 1;
static WATCH_THREAD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static DISPLAY_THREADS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

fn resize_targets(id: isize, windows: &[Win], presentation: Option<isize>, zoomed: impl Fn(isize) -> bool) -> [Option<isize>; 3] {
    let mut visible = windows.iter().filter(|w| w.monitor == id && !w.minimized).map(|w| w.hwnd);
    let first = visible.clone().next();
    let maximized = visible.find(|&h| zoomed(h)).filter(|h| Some(*h) != first);
    [first, maximized, presentation.filter(|h| Some(*h) != first && Some(*h) != maximized)]
}

/// One visible app, the highest maximized app and the presentation on each
/// display. A window can resize while another monitor owns the keyboard.
/// Watch only the relevant UI threads. Never subscribe to all mouse moves.
pub fn follow_displays(displays: impl Iterator<Item = isize>, windows: &[Win], presentations: &HashMap<isize, isize>) {
    let mut threads = Vec::new();
    for id in displays {
        let targets = resize_targets(id, windows, presentations.get(&id).copied(), |h| unsafe { IsZoomed(hwnd(h)).as_bool() });
        for h in targets.into_iter().flatten() {
            threads.push(unsafe { GetWindowThreadProcessId(hwnd(h), None) });
        }
    }
    threads.retain(|&id| id != 0);
    threads.sort_unstable();
    threads.dedup();
    {
        let mut previous = DISPLAY_THREADS.lock().unwrap_or_else(|e| e.into_inner());
        if *previous == threads {
            return;
        }
        *previous = threads;
    }
    let watcher = WATCH_THREAD.load(std::sync::atomic::Ordering::Acquire);
    if watcher != 0 {
        unsafe {
            let _ = PostThreadMessageW(watcher, FOLLOW_DISPLAYS, WPARAM(0), LPARAM(0));
        }
    }
}

/// Watch for what the shell hook does not report. Runs on its own thread; costs nothing while nothing happens.
pub fn watch(post: Post<Change>) {
    unsafe extern "system" fn hook(_: HWINEVENTHOOK, ev: u32, h: HWND, obj: i32, child: i32, _: u32, _: u32) {
        if obj != OBJID_WINDOW.0 || child != 0 || h.is_invalid() {
            return;
        }
        let what = match ev {
            EVENT_SYSTEM_CAPTURESTART => {
                if class(h) == "CLIPBRDWNDCLASS" {
                    CAPTURE.set(id(h));
                    tell(Change::OleCapture(id(h), true));
                }
                return;
            }
            EVENT_SYSTEM_CAPTUREEND => {
                // OLE can destroy this window before the queued event arrives.
                if id(h) == CAPTURE.get() {
                    CAPTURE.set(0);
                    tell(Change::OleCapture(id(h), false));
                }
                return;
            }
            EVENT_SYSTEM_FOREGROUND => {
                MOVED.set(None);
                follow(h);
                Change::Foreground
            }
            // It may be on another screen now, which changes the list.
            EVENT_SYSTEM_MOVESIZEEND => Change::List,
            EVENT_OBJECT_LOCATIONCHANGE => {
                let now = Instant::now();
                if unsafe { GetAncestor(h, GA_ROOT) } != h || MOVED.get().is_some_and(|t| now - t < MOVES) {
                    return;
                }
                MOVED.set(Some(now));
                Change::Moved
            }
            EVENT_OBJECT_HIDE => {
                if unsafe { GetAncestor(h, GA_ROOT) } != h {
                    return;
                }
                Change::Hidden(id(h))
            }
            EVENT_OBJECT_SHOW => {
                match class(h).as_str() {
                    "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" => {}
                    "SnipOverlayRootWindow" | "XamlWindow" if crate::snipping::overlay(id(h)) => return tell(Change::Snipping(id(h))),
                    ISLAND if is_bubble(h) => return tell(Change::Bubble(id(h))),
                    _ => return,
                }
                // Explorer may show it as often as we hide it. Whoever hears of it looks again a little later.
                let now = Instant::now();
                if SHOWN.get().is_some_and(|t| now - t < MOVES) {
                    return;
                }
                SHOWN.set(Some(now));
                Change::Taskbar
            }
            _ => Change::List,
        };
        tell(what);
    }
    fn tell(what: Change) {
        POST.with_borrow(|p| {
            if let Some(p) = p {
                p(what)
            }
        });
    }
    fn follow(h: HWND) {
        unsafe {
            let mut wanted = DISPLAY_THREADS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let foreground = if h.is_invalid() { 0 } else { GetWindowThreadProcessId(h, None) };
            if foreground != 0 && !wanted.contains(&foreground) {
                wanted.push(foreground);
            }
            FOLLOWED.with_borrow_mut(|hooks| {
                hooks.retain(|id, hook| {
                    if wanted.contains(id) {
                        return true;
                    }
                    let _ = UnhookWinEvent(*hook);
                    false
                });
                for thread in wanted {
                    if let std::collections::hash_map::Entry::Vacant(entry) = hooks.entry(thread) {
                        let e = EVENT_OBJECT_LOCATIONCHANGE;
                        let watcher = SetWinEventHook(e, e, None, Some(hook), 0, thread, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS);
                        if !watcher.is_invalid() {
                            entry.insert(watcher);
                        }
                    }
                }
            });
        }
    }
    crate::util::thread("windows", move || unsafe {
        POST.set(Some(post));
        for (a, b) in [
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_SYSTEM_CAPTURESTART, EVENT_SYSTEM_CAPTUREEND),
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE),
        ] {
            SetWinEventHook(a, b, None, Some(hook), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS);
        }
        let mut m = MSG::default();
        let _ = PeekMessageW(&mut m, None, 0, 0, PM_NOREMOVE);
        WATCH_THREAD.store(GetCurrentThreadId(), std::sync::atomic::Ordering::Release);
        follow(GetForegroundWindow());
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            if m.hwnd.is_invalid() && m.message == FOLLOW_DISPLAYS {
                follow(GetForegroundWindow());
            } else {
                DispatchMessageW(&m);
            }
        }
        WATCH_THREAD.store(0, std::sync::atomic::Ordering::Release);
    });
}

/// A readable name for a program without one: its file description, else the file name.
pub fn describe(exe: &str) -> String {
    use windows::Win32::Storage::FileSystem::*;
    let read = || unsafe {
        let p = HSTRING::from(exe);
        let n = GetFileVersionInfoSizeW(&p, None);
        if n == 0 {
            return None;
        }
        let mut b = vec![0u8; n as usize];
        GetFileVersionInfoW(&p, None, n, b.as_mut_ptr() as _).ok()?;
        let (mut q, mut len) = (std::ptr::null_mut(), 0u32);
        if !VerQueryValueW(b.as_ptr() as _, w!(r"\VarFileInfo\Translation"), &mut q, &mut len).as_bool() || len < 4 {
            return None;
        }
        let t = std::slice::from_raw_parts(q as *const u16, 2);
        let key = HSTRING::from(format!(r"\StringFileInfo\{:04x}{:04x}\FileDescription", t[0], t[1]));
        if !VerQueryValueW(b.as_ptr() as _, &key, &mut q, &mut len).as_bool() || len < 2 {
            return None;
        }
        let s = text(std::slice::from_raw_parts(q as *const u16, len as usize));
        (!s.trim().is_empty()).then(|| s.trim().to_string())
    };
    read().unwrap_or_else(|| file_stem(exe))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_watchers_follow_only_the_visible_surface_and_presentation() {
        let window = |hwnd, monitor, minimized| Win { hwnd, monitor, minimized, pid: 1, title: String::new(), aumid: String::new(), exe: String::new() };
        let list = [window(1, 1, true), window(2, 2, false), window(3, 1, false), window(4, 1, false), window(5, 1, false), window(6, 2, false)];
        let zoomed = |h| matches!(h, 1 | 2 | 4 | 5 | 6);
        assert_eq!(resize_targets(1, &list, Some(7), zoomed), [Some(3), Some(4), Some(7)]);
        assert_eq!(resize_targets(2, &list, Some(2), zoomed), [Some(2), None, None]);
        assert_eq!(resize_targets(3, &list, Some(7), zoomed), [None, None, Some(7)]);
        assert_eq!(resize_targets(1, &list[3..], None, zoomed), [Some(4), None, None]);
    }

    #[test]
    fn edge_backdrop_only_fills_a_verified_gap() {
        let screen = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let floating = RECT { left: 317, top: 129, right: 1619, bottom: 1072 };
        assert_eq!(edge_decision(screen, 58, floating, false), None);
        assert_eq!(edge_decision(screen, 58, RECT { top: 40, ..floating }, false), Some(false));
        assert_eq!(edge_decision(screen, 58, RECT { top: 58, ..screen }, true), Some(true));
        assert_eq!(edge_decision(screen, 58, RECT { top: 58, bottom: 1078, ..screen }, true), Some(true));
        assert_eq!(edge_decision(screen, -58, RECT { bottom: 1022, ..screen }, true), Some(true));
        assert_eq!(edge_decision(screen, -58, floating, false), Some(false));
        assert_eq!(edge_decision(screen, 58, screen, true), Some(false));
        assert_eq!(edge_decision(screen, 58, RECT { left: -1920, right: 0, ..screen }, true), None);
    }

    #[test]
    fn scaled_desktop_frames_fit_once_on_each_edge_and_clear_when_the_game_returns() {
        let style = WINDOW_STYLE(0x15070000);
        let ex = WINDOW_EX_STYLE(0x240100);
        for screen in [RECT { left: 0, top: 0, right: 1920, bottom: 1080 }, RECT { left: -2560, top: -320, right: 0, bottom: 1120 }] {
            for height in [30, 58, 73, 87, 102, 116] {
                for strip in [height, -height] {
                    let fit = |c| frameless_chromium(style, ex, "Chrome_WidgetWin_1", screen, c, Some(c), strip_area(screen, strip)?);
                    for gap in 1..=4 {
                        let target = fit(RECT { bottom: screen.bottom - gap, ..screen }).unwrap();
                        let visible = RECT { bottom: target.bottom - gap, ..target };
                        assert_eq!(edge_decision(screen, strip, visible, true), Some(true));
                        assert!(fit(visible).is_none());
                        assert_eq!(edge_decision(screen, strip, screen, false), Some(false));
                    }
                    assert!(fit(screen).is_none());
                    assert!(fit(RECT { bottom: screen.bottom - 5, ..screen }).is_none());
                }
            }
        }
    }

    #[test]
    fn maximized_chromium_with_no_caption_above_a_game_is_not_a_fullscreen_client() {
        let screen = RECT { left: -1920, top: 0, right: 0, bottom: 1080 };
        let frame = RECT { bottom: 1078, ..screen };
        let style = WINDOW_STYLE(0x15070000);
        let ex = WINDOW_EX_STYLE(0x240100);
        let fit = |s, e, c, f, strip| frameless_chromium(s, e, "Chrome_WidgetWin_1", screen, c, Some(f), strip_area(screen, strip)?);
        assert_eq!(fit(style, ex, frame, frame, 58), Some(RECT { top: 58, ..screen }));
        assert_eq!(fit(style, ex, frame, frame, -58), Some(RECT { bottom: 1022, ..screen }));
        assert!(fit(style, ex, screen, screen, 58).is_none());
        assert!(fit(style, ex, frame, screen, 58).is_none());
        assert!(fit(style | WS_POPUP, ex, frame, frame, 58).is_none());
        assert!(fit(style & !WS_MAXIMIZE, ex, frame, frame, 58).is_none());
        assert!(fit(style, ex & !WS_EX_APPWINDOW, frame, frame, 58).is_none());
        assert!(frameless_chromium(style, ex, "LaunchUnrealUWindowsClient", screen, frame, Some(frame), strip_area(screen, 58).unwrap()).is_none());
    }

    #[test]
    fn win11_retained_reservations_and_virtual_edges_require_exact_bounds() {
        let screen = RECT { left: -1920, top: -200, right: 0, bottom: 880 };
        for strip in [30, 58, -58, -87] {
            let target = strip_area(screen, strip).unwrap();
            assert!(owns_edge(DesktopArea::AboveGame, screen, screen, strip));
            assert!(!owns_edge(DesktopArea::Reserved, screen, screen, strip));
            assert!(!owns_edge(DesktopArea::Win10(0), target, screen, strip));
            for area in [DesktopArea::Reserved, DesktopArea::AboveGame] {
                assert!(owns_edge(area, target, screen, strip));
                assert!(!owns_edge(area, RECT { left: target.left + 10, ..target }, screen, strip));
                assert!(!owns_edge(area, target, screen, -strip));
                assert!(!owns_edge(area, screen, screen, 0));
            }
            let raw = RECT { left: -1928, top: -208, right: 8, bottom: 888 };
            let fitted = framed_area(screen, raw, strip).unwrap();
            assert_eq!(inset_maximized(WS_OVERLAPPEDWINDOW | WS_MAXIMIZE, raw, screen, strip), Some(fitted));
            assert_eq!(framed_area(screen, fitted, -strip), framed_area(screen, raw, -strip));
            assert!(framed_area(screen, RECT { right: 7, ..raw }, strip).is_none());
            let client = RECT { bottom: target.bottom - 2, ..target };
            let flip = |next| frameless_chromium(WINDOW_STYLE(0x15070000), WINDOW_EX_STYLE(0x240100), "Chrome_WidgetWin_1", target, client, Some(client), strip_area(screen, next)?);
            assert_eq!(flip(-strip), strip_area(screen, -strip));
            assert!(flip(strip).is_none());
        }
    }

    #[test]
    fn custom_title_bar_with_a_screen_sized_client_still_has_a_maximized_frame() {
        let screen = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let raw = RECT { left: -8, top: -8, right: 1928, bottom: 1088 };
        let style = WINDOW_STYLE(0x15cf0000); // Discord
        let target = RECT { top: 50, ..raw };
        let flags = desktop_placement(style, raw, screen, screen, "Zed::Window").unwrap();
        assert!(!flags.contains(SWP_NOSENDCHANGING));
        assert_eq!(over_game_maximize(style, raw, screen, screen, 58), Some(target));
        assert_eq!(stale_maximize(style, raw, screen, RECT { top: 58, ..screen }, 58), Some(target));
        assert_eq!(over_game_maximize(style, target, screen, screen, 58), None);
        assert_eq!(stale_maximize(style, target, screen, RECT { top: 58, ..screen }, 58), None);
    }

    #[test]
    fn fullscreen_clients_without_matching_outer_borders_or_origin_are_left_alone() {
        let screen = RECT { left: -1920, top: 90, right: 0, bottom: 1170 };
        let raw = RECT { left: -1932, top: 78, right: 12, bottom: 1182 };
        let style = WS_OVERLAPPEDWINDOW | WS_MAXIMIZE;
        let desktop_client = |s, r, m, c| desktop_placement(s, r, m, c, "OrdinaryFrame").is_some();
        assert!(desktop_client(style, raw, screen, screen));
        assert!(desktop_client(style, raw, screen, RECT { top: 122, ..screen }));
        assert!(!desktop_client(style, screen, screen, screen));
        assert!(!desktop_client(style & !WS_SYSMENU, raw, screen, screen));
        assert!(!desktop_client(style, raw, screen, raw));
        assert!(!desktop_client(style, raw, screen, RECT { top: 148, bottom: 1228, ..screen }));
        assert!(!desktop_client(style, raw, screen, RECT { left: -1919, ..screen }));
        assert_eq!(stale_maximize(style, raw, screen, RECT { bottom: 1083, ..screen }, -87), Some(RECT { bottom: 1095, ..raw }));
        assert_eq!(stale_maximize(style, raw, screen, RECT { bottom: 1083, ..screen }, 87), None);
    }

    #[test]
    fn chromium_custom_frames_keep_the_inset_with_or_without_the_two_pixel_gap() {
        let screen = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let raw = RECT { left: -8, top: -8, right: 1928, bottom: 1088 };
        let style = WINDOW_STYLE(0x15c70000); // Slack has no WS_SYSMENU
        let class = "Chrome_WidgetWin_1";
        for gap in [0, 2] {
            let client = RECT { bottom: screen.bottom - gap, ..screen };
            let flags = desktop_placement(style, raw, screen, client, class).unwrap();
            assert!(flags.contains(SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS | SWP_NOSENDCHANGING));
            for strip in [30, -30, 58, -58] {
                let fit = over_game_maximize(style, raw, screen, screen, strip).unwrap();
                assert_eq!(fit.top + 8, strip.max(0));
                assert_eq!(fit.bottom - 8, screen.bottom + strip.min(0));
                assert_eq!(over_game_maximize(style, fit, screen, screen, strip), None);
            }
        }
        assert!(desktop_placement(style, screen, screen, screen, class).is_none());
        assert!(desktop_placement(style, raw, screen, screen, "Other").is_none());
        assert!(desktop_placement(style & !WS_MINIMIZEBOX, raw, screen, screen, class).is_none());
        assert!(inset_maximized(style | WS_POPUP, raw, screen, 58).is_none());
        assert!(inset_maximized(style & !WS_CAPTION, raw, screen, 58).is_none());
    }

    #[test]
    fn an_app_cannot_rewrite_the_confirmed_inset_to_the_full_work_area() {
        // Model Chromium changing the proposed bounds. This window stays hidden.
        unsafe extern "system" fn veto(w: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            unsafe {
                if msg == WM_WINDOWPOSCHANGING {
                    (*(lp.0 as *mut WINDOWPOS)).flags |= SWP_NOMOVE | SWP_NOSIZE;
                    return LRESULT(0);
                }
                DefWindowProcW(w, msg, wp, lp)
            }
        }
        let screen = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let raw = RECT { left: -8, top: -8, right: 1928, bottom: 1088 };
        let client = RECT { bottom: 1078, ..screen };
        let flags = desktop_placement(WINDOW_STYLE(0x15c70000), raw, screen, client, "Chrome_WidgetWin_1").unwrap();
        unsafe {
            let name = w!("DesktopBarTestMaximizedClient");
            let wc = WNDCLASSW { lpfnWndProc: Some(veto), lpszClassName: name, ..Default::default() };
            assert_ne!(RegisterClassW(&wc), 0);
            let w = CreateWindowExW(WS_EX_NOACTIVATE, name, None, WS_POPUP, 0, 0, 320, 240, None, None, None, None).unwrap();
            let apply = |mode| {
                SetWindowPos(w, None, 0, 58, 320, 182, mode).unwrap();
                let mut r = RECT::default();
                GetWindowRect(w, &mut r).unwrap();
                r
            };
            let original = apply(flags & !SWP_NOSENDCHANGING);
            let fitted = apply(flags);
            DestroyWindow(w).unwrap();
            UnregisterClassW(name, None).unwrap();
            assert_eq!(original, RECT { left: 0, top: 0, right: 320, bottom: 240 });
            assert_eq!(fitted, RECT { top: 58, ..original });
        }
    }

    #[test]
    fn win10_corrects_stale_maximized_frames_without_applying_an_inset_twice() {
        let style = WS_OVERLAPPEDWINDOW | WS_MAXIMIZE;
        for screen in [RECT { left: 0, top: 0, right: 1920, bottom: 1080 }, RECT { left: -1920, top: -40, right: 0, bottom: 1040 }] {
            for strip in [30, -30, 58, -58, 73, -73] {
                let work = RECT { top: screen.top + strip.max(0), bottom: screen.bottom + strip.min(0), ..screen };
                for pad in [0, 8, 12] {
                    let bordered = |a: RECT| RECT { left: a.left - pad, top: a.top - pad, right: a.right + pad, bottom: a.bottom + pad };
                    let expected = bordered(work);
                    for observed in [screen, work] {
                        assert_eq!(win10_maximize(style, bordered(screen), screen, observed, strip, 0, || None), Some(expected));
                        assert_eq!(win10_maximize(style, expected, screen, observed, strip, 0, || Some(work)), None);
                        for previous in [30, -30, 58, -58] {
                            let old = bordered(RECT { top: screen.top + previous.max(0), bottom: screen.bottom + previous.min(0), ..screen });
                            assert_eq!(win10_maximize(style, old, screen, observed, strip, previous, || None), (previous != strip).then_some(expected));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn win10_keeps_another_appbars_reservation() {
        let screen = RECT { left: -1920, top: 0, right: 0, bottom: 1080 };
        let style = WS_OVERLAPPEDWINDOW | WS_MAXIMIZE;
        for (strip, work, expected) in [
            (58, RECT { bottom: 1040, ..screen }, RECT { bottom: 1040, top: 58, ..screen }),
            (-58, RECT { top: 40, ..screen }, RECT { top: 40, bottom: 1022, ..screen }),
            (58, RECT { top: 30, ..screen }, RECT { top: 58, ..screen }),
        ] {
            assert_eq!(win10_maximize(style, work, screen, work, strip, 0, || None), Some(expected));
            assert_eq!(win10_maximize(style, expected, screen, work, strip, 0, || None), None);
        }
        let larger = RECT { top: 80, ..screen };
        assert_eq!(win10_maximize(style, larger, screen, larger, 58, 0, || None), None);
    }

    #[test]
    fn win10_requires_a_real_maximized_desktop_frame() {
        let screen = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let style = WS_OVERLAPPEDWINDOW | WS_MAXIMIZE;
        for other in [WS_POPUP, WS_POPUP | WS_MAXIMIZE, WS_OVERLAPPEDWINDOW, style & !WS_CAPTION, style | WS_CHILD, style | WS_POPUP] {
            assert_eq!(win10_maximize(other, screen, screen, screen, 58, 0, || Some(screen)), None);
        }
        for raw in [RECT { right: 960, ..screen }, RECT { top: 15, ..screen }, RECT { bottom: 1040, ..screen }] {
            assert_eq!(win10_maximize(style, raw, screen, screen, 58, 0, || None), None);
        }
        let asymmetric = RECT { left: -8, top: -1, right: 1928, bottom: 1088 };
        assert_eq!(win10_maximize(style, asymmetric, screen, screen, 58, 0, || None), None);
        assert_eq!(win10_maximize(style, asymmetric, screen, screen, 58, 0, || Some(screen)), Some(RECT { top: 57, ..asymmetric }));
    }

    #[test]
    fn a_hidden_desktop_app_must_be_exactly_one_strip_offscreen() {
        let style = WINDOW_STYLE(0x15cf0000);
        for (x, y, pad, strip) in [(0, 0, 8, 58), (-1920, 20, 8, -58), (1920, -240, 12, 87), (0, -1080, 16, -116)] {
            let screen = RECT { left: x, top: y, right: x + 1920, bottom: y + 1080 };
            let raw = RECT { left: x - pad, top: y - pad + strip, right: x + 1920 + pad, bottom: y + 1080 + pad + strip };
            let visible = RECT { top: y + strip, bottom: y + 1080 + strip, ..screen };
            let expected = RECT { top: y - pad + strip.max(0), bottom: y + 1080 + pad + strip.min(0), ..raw };
            let fit = |r| displaced_maximize(style, r, screen, screen, strip, || Some(visible));
            assert_eq!(fit(raw), Some(expected));
            assert_eq!(fit(expected), None);
            assert_eq!(fit(visible), None);
            assert_eq!(fit(RECT { top: raw.top - strip, bottom: raw.bottom - strip, ..raw }), None);
            for wrong in [None, Some(screen), Some(RECT { bottom: visible.bottom - 1, ..visible })] {
                assert_eq!(displaced_maximize(style, raw, screen, screen, strip, || wrong), None);
            }
            for other in [style | WS_POPUP, style & !WS_CAPTION, style & !WS_MAXIMIZE, style | WS_CHILD, WS_POPUP] {
                assert_eq!(displaced_maximize(other, raw, screen, screen, strip, || panic!()), None);
            }
            let reserved = RECT { bottom: screen.bottom - 48, ..screen };
            assert_eq!(displaced_maximize(style, raw, screen, reserved, strip, || panic!()), None);
            assert_eq!(displaced_maximize(style, raw, screen, screen, -strip, || panic!()), None);
            assert_eq!(displaced_maximize(style, raw, screen, screen, 0, || panic!()), None);
        }
    }

    #[test]
    fn a_maximized_frame_shifted_one_strip_is_anchored_to_both_monitor_edges() {
        let screen = RECT { left: -1920, top: 20, right: 0, bottom: 1100 };
        let normal = RECT { left: -1928, top: 12, right: 8, bottom: 1108 };
        let style = WS_OVERLAPPEDWINDOW | WS_MAXIMIZE;
        for strip in [58, -58, 30, -30] {
            let raw = RECT { top: normal.top + strip, bottom: normal.bottom + strip, ..normal };
            let client = RECT { top: screen.top + strip, bottom: screen.bottom + strip, ..screen };
            let expected = RECT { top: normal.top + strip.max(0), bottom: normal.bottom + strip.min(0), ..normal };
            assert_eq!(over_game_maximize(style, raw, screen, screen, strip), Some(expected));
            assert!(desktop_placement(style, raw, screen, client, "Zed::Window").is_some());
            assert!(desktop_placement(style, raw, screen, screen, "Zed::Window").is_none());
            assert_eq!(inset_maximized(style, expected, screen, strip), None);
            assert_eq!(inset_maximized(style, raw, screen, strip + 1), None);
            assert_eq!(inset_maximized(style, raw, screen, -strip), None);
            assert_eq!(inset_maximized(style, client, screen, strip), None);
            assert_eq!(inset_maximized(WS_POPUP, raw, screen, strip), None);
        }
    }

    #[test]
    fn asymmetric_borders_require_exact_visible_bounds_and_the_right_work_area() {
        let screen = RECT { left: -1920, top: -20, right: 0, bottom: 1060 };
        let raw = RECT { left: -1928, top: -20, right: 8, bottom: 1068 };
        let work = RECT { top: 38, ..screen };
        let style = WS_OVERLAPPEDWINDOW | WS_MAXIMIZE;
        assert_eq!(inset_maximized(style, raw, screen, 58), None);
        assert_eq!(measured_maximize(style, raw, screen, work, 58, || Some(screen)), Some(RECT { top: 38, ..raw }));
        assert_eq!(measured_maximize(style, raw, screen, screen, -30, || Some(screen)), Some(RECT { bottom: 1038, ..raw }));
        assert_eq!(measured_maximize(style, raw, screen, work, 58, || Some(work)), None);
        assert_eq!(measured_maximize(style, raw, screen, work, -30, || panic!()), None);
        assert_eq!(measured_maximize(style, work, screen, work, 58, || panic!()), None);
        assert_eq!(measured_maximize(style | WS_POPUP, raw, screen, work, 58, || panic!()), None);
        assert_eq!(measured_maximize(style & !WS_MAXIMIZE, raw, screen, work, 58, || panic!()), None);
    }

    #[test]
    fn virtual_edge_only_fits_an_exact_maximized_desktop_frame() {
        let screen = RECT { left: -1920, top: -90, right: 0, bottom: 990 };
        let raw = RECT { left: -1928, top: -98, right: 8, bottom: 998 };
        let normal = WS_MAXIMIZE | WS_CAPTION | WS_THICKFRAME | WS_MAXIMIZEBOX;
        let fit = |r, strip| over_game_maximize(normal, r, screen, screen, strip);
        let top = RECT { top: -40, ..raw };
        let bottom = RECT { bottom: 911, ..raw };
        assert_eq!(fit(raw, 58), Some(top));
        assert_eq!(fit(raw, -87), Some(bottom));
        assert_eq!(fit(top, 58), None);
        assert_eq!(fit(bottom, -87), None);
        assert_eq!(fit(raw, 0), None);
        assert_eq!(over_game_maximize(normal, raw, screen, RECT { top: 0, ..screen }, 58), None);
        assert_eq!(over_game_maximize(WS_POPUP, screen, screen, screen, 58), None);
        assert_eq!(over_game_maximize(normal & !WS_MAXIMIZE, raw, screen, screen, 58), None);
    }

    #[test]
    fn late_window_identity_overrides_process_and_refreshes_on_focus() {
        let now = Instant::now();
        let mut o = Owner { aumid: String::new(), process_aumid: "Browser".into(), next_check: now, exe: String::new(), pid: 7, previous_edge: None };
        o.refresh(now, false, || Some(String::new()));
        assert_eq!(o.aumid, "Browser");
        o.refresh(now, false, || panic!("background queries are throttled"));
        o.refresh(now, true, || Some("Browser.ProfileA".into()));
        assert_eq!(o.aumid, "Browser.ProfileA");
        o.refresh(now, true, || None);
        assert_eq!(o.aumid, "Browser.ProfileA");
        o.refresh(now + Duration::from_secs(1), false, || Some("Browser.WebApp".into()));
        assert_eq!(o.aumid, "Browser.WebApp");
        o.refresh(now, true, || Some(String::new()));
        assert_eq!(o.aumid, "Browser");
    }

    #[test]
    fn icon_resources_only_allow_explicit_drive_paths() {
        assert_eq!(IconResource::parse(r#""C:\Apps\Example, two.ico",0"#), Some(IconResource { path: r"C:\Apps\Example, two.ico", index: 0, standalone: true }));
        assert_eq!(IconResource::parse(r"@C:\Program Files\App\Icons.DLL,-45"), Some(IconResource { path: r"C:\Program Files\App\Icons.DLL", index: -45, standalone: false }));
        assert!(IconResource::parse(r"C:\Apps\Browser.exe").is_some());
        for bad in [
            "",
            "🪟",
            "https://example.invalid/app.ico",
            "file:///C:/icon.ico",
            r"\\server\share\icon.ico",
            r"\\?\C:\icon.ico",
            r"C:relative.ico",
            r"C:\app\..\other.ico",
            r"%TEMP%\icon.ico",
            r"C:\temp\file.txt:stream.ico",
            r"C:\temp\secret.txt",
            r#""C:\Apps\App.exe" --other"#,
        ] {
            assert!(IconResource::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn icon_identity_ignores_invisible_rgb_but_includes_badges() {
        let p = Pixels { w: 2, h: 1, bgra: vec![40, 80, 120, 255, 0, 0, 0, 0] };
        let mut copy = p.clone();
        copy.bgra[4] = 200;
        assert_eq!(icon_key(&p), icon_key(&copy));
        copy.bgra[7] = 255;
        assert_ne!(icon_key(&p), icon_key(&copy));
        copy.bgra[4] = 30;
        assert_ne!(icon_key(&p), icon_key(&copy));
    }

    #[test]
    fn a_window_shows_the_icon_it_was_given() {
        unsafe {
            let w = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("icon"), WS_POPUP, 0, 0, 10, 10, None, None, None, None).unwrap();
            assert!(icon(id(w)).is_none());
            let i = LoadIconW(None, IDI_WARNING).unwrap();
            SendMessageW(w, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(i.0 as isize)));
            assert!(icon(id(w)).is_some_and(|p| p.w > 0 && p.bgra.iter().any(|b| *b != 0)));
            DestroyWindow(w).unwrap();
            assert!(icon(id(w)).is_none(), "gone");
        }
    }
    #[test]
    fn a_program_windows_never_saw_as_a_game_is_not_listed() {
        assert!(!listed_game(""));
        assert!(!listed_game(r"c:\windows\explorer.exe"));
    }
    #[test]
    #[ignore = "needs a computer that has played something"]
    fn games_windows_has_seen_are_listed() {
        use crate::util::{reg_keys, reg_text};
        use windows::Win32::System::Registry::HKEY_CURRENT_USER;
        let list = r"System\GameConfigStore\Children";
        let all: Vec<_> = reg_keys(HKEY_CURRENT_USER, list).iter().filter_map(|k| reg_text(HKEY_CURRENT_USER, &format!("{list}\\{k}"), "MatchedExeFullPath")).collect();
        assert!(!all.is_empty());
        for p in all {
            assert!(listed_game(&p.to_lowercase()), "{p}");
        }
    }
    #[test]
    fn show_desktop_only_hides_windows_under_it_on_the_screens_it_covers() {
        let main = crate::util::Monitor { id: 1, name: String::new(), x: 0, y: 0, w: 1920, h: 1080, primary: true, scale: 1.0 };
        let left = crate::util::Monitor { id: 2, x: -1920, primary: false, ..main.clone() };
        let bounds = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let (app, shell, game) = (hwnd(10), hwnd(20), hwnd(30));
        let desktop = Desktop::in_order(&[app, shell, game], shell, bounds);
        assert!(desktop.hides(id(game), &main));
        assert!(!desktop.hides(id(game), &left));
        assert!(!desktop.hides(id(app), &main));
        assert!(!Desktop::in_order(&[game, shell], shell, bounds).hides(id(game), &main));
        assert!(!Desktop::in_order(&[app, game], shell, bounds).hides(id(game), &main));
    }
    #[test]
    fn only_a_maximized_frame_using_the_previous_work_area_needs_a_correction() {
        let screen = RECT { left: -1920, top: -100, right: 0, bottom: 980 };
        let work = RECT { top: -27, ..screen };
        let raw = RECT { left: -1930, top: -110, right: 10, bottom: 990 };
        let expected = RECT { top: -37, ..raw };
        let style = WS_OVERLAPPEDWINDOW | WS_MAXIMIZE;
        let fit = |s, r| stale_maximize(s, r, screen, work, 73);
        assert_eq!(fit(style, raw), Some(expected));
        assert_eq!(fit(style, screen), Some(work));
        assert_eq!(fit(style, expected), None);
        assert_eq!(fit(style, RECT { top: -108, ..raw }), None);
        assert_eq!(fit(WS_OVERLAPPEDWINDOW, raw), None);
        assert_eq!(fit(WS_POPUP | WS_MAXIMIZE, screen), None);
        assert_eq!(fit(style | WS_POPUP, raw), None);
        assert_eq!(stale_maximize(style, raw, screen, screen, 73), None);
        assert_eq!(stale_maximize(style, raw, screen, work, 58), None);
        assert_eq!(stale_maximize(style, raw, screen, work, 0), None);
    }

    #[test]
    fn borderless_maximised_windows_are_not_full_screen() {
        let screen = RECT { left: 0, top: 0, right: 2560, bottom: 1600 };
        let over = RECT { left: -7, top: -7, right: 2567, bottom: 1607 };
        assert!(is_fullscreen_window("Chrome_WidgetWin_1", WS_POPUP, false, screen, screen));
        assert!(is_fullscreen_window("UnityWndClass", WINDOW_STYLE(0), false, screen, screen));
        assert!(is_fullscreen_window("Chrome_WidgetWin_1", WS_MAXIMIZE | WS_SYSMENU, true, screen, screen), "a video in a browser that was maximised");
        assert!(!is_fullscreen_window("Chrome_WidgetWin_1", WS_CAPTION | WS_THICKFRAME | WS_MAXIMIZE, true, over, screen));
        assert!(!is_fullscreen_window("Chrome_WidgetWin_1", WS_POPUP | WS_THICKFRAME | WS_MAXIMIZE, true, screen, screen));
        assert!(!is_fullscreen_window("Chrome_WidgetWin_1", WS_THICKFRAME, false, screen, screen));
        assert!(!is_fullscreen_window("App", WS_CAPTION | WS_POPUP, false, screen, screen));
        assert!(!is_fullscreen_window("App", WS_CAPTION | WS_THICKFRAME | WS_POPUP, false, over, screen));
        assert!(!is_fullscreen_window("IslandWindow", WS_POPUP, false, screen, screen));
        assert!(!is_fullscreen_window("Windows.UI.Core.CoreWindow", WS_POPUP, false, screen, screen));
    }
    #[test]
    fn displaced_borderless_fullscreen_matches_our_strip_only() {
        let screen = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let offset = |dy| RECT { top: dy, bottom: dy + 1080, ..screen };
        let shifted = |style, zoom, rect, client, strip| strip_displacement(style, zoom, rect, screen, client, strip);
        for dy in [58, 116] {
            assert!(shifted(WS_POPUP | WS_VISIBLE | WS_CLIPSIBLINGS, false, offset(dy), screen, 58));
        }
        for dy in [0, 1, 57, 59, 115, 174, -58] {
            assert!(!shifted(WS_POPUP, false, offset(dy), screen, 58));
        }
        assert!(!shifted(WS_POPUP, false, offset(58), screen, 0));
        assert!(!shifted(WS_POPUP, true, offset(58), screen, 58));
        for frame in [WS_THICKFRAME, WS_BORDER, WS_CHILD, WS_MAXIMIZE, WS_CAPTION] {
            assert!(!shifted(WS_POPUP | frame, false, offset(58), screen, 58));
        }
        let work = RECT { top: 58, ..screen };
        assert!(!shifted(WS_POPUP, false, work, screen, 58));
        assert!(!shifted(WS_POPUP, false, offset(58), work, 58));
        let left = RECT { left: -1920, right: 0, top: -300, bottom: 780 };
        let moved = RECT { top: -387, bottom: 693, ..left };
        assert!(strip_displacement(WS_POPUP, false, moved, left, screen, -87));
        assert!(!strip_displacement(WS_POPUP, false, moved, left, screen, 87));
    }
    #[test]
    fn a_bubble_is_small() {
        let screen = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        assert!(bubble_size(RECT { left: 2734, top: 960, right: 3026, bottom: 1037 }, screen));
        assert!(!bubble_size(screen, screen), "Task View");
        assert!(!bubble_size(RECT { left: 2200, top: 300, right: 3500, bottom: 700 }, screen), "Alt+Tab");
        assert!(!bubble_size(RECT::default(), screen));
    }
    #[test]
    fn click_through_and_overlay_styles() {
        assert!(click_through(WS_EX_TRANSPARENT | WS_EX_LAYERED));
        assert!(click_through(WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOPMOST));
        assert!(!click_through(WS_EX_TRANSPARENT));
        assert!(!click_through(WS_EX_LAYERED));
        assert!(!click_through(WINDOW_EX_STYLE(0)));
        assert!(overlay_style(WS_EX_TRANSPARENT | WS_EX_LAYERED));
        assert!(overlay_style(WS_EX_NOACTIVATE));
        assert!(!overlay_style(WS_EX_TOOLWINDOW));
        assert!(!overlay_style(WS_EX_TOPMOST));
    }
    #[test]
    fn shell_overlay_identifies_windows_start_and_excludes_desktop_and_apps() {
        assert!(is_native_start(r"C:\Windows\SystemApps\StartMenuExperienceHost.EXE"));
        for name in ["ShellExperienceHost.exe", "SearchHost.exe", "StartMenuExperienceHostHelper.exe", "explorer.exe", ""] {
            assert!(!is_native_start(name));
        }
        assert!(is_shell_overlay("Windows.UI.Core.CoreWindow", r"C:\Windows\SystemApps\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\StartMenuExperienceHost.exe"));
        assert!(is_shell_overlay("Windows.UI.Core.CoreWindow", r"C:\Windows\SystemApps\MicrosoftWindows.Client.CBS_cw5n1h2txyewy\SearchHost.exe"));
        assert!(is_shell_overlay("Windows.UI.Core.CoreWindow", r"C:\Windows\SystemApps\ShellExperienceHost_cw5n1h2txyewy\ShellExperienceHost.exe"));
        assert!(is_shell_overlay("MultitaskingViewFrame", r"C:\Windows\explorer.exe"));
        assert!(is_shell_overlay("XamlExplorerHostIslandWindow", r"C:\Windows\explorer.exe"));
        assert!(!is_shell_overlay("Progman", r"C:\Windows\explorer.exe"));
        assert!(!is_shell_overlay("WorkerW", r"C:\Windows\explorer.exe"));
        assert!(!is_shell_overlay("CabinetWClass", r"C:\Windows\explorer.exe"));
        assert!(!is_shell_overlay("Chrome_WidgetWin_1", r"C:\Program Files\Google\Chrome\Application\chrome.exe"));
        assert!(!is_shell_overlay("GLFW30", r"C:\Program Files\Java\bin\javaw.exe"));
    }
}
