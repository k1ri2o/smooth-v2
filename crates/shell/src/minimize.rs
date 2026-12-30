//! Answer the shell's synchronous minimize/restore query from the last painted
//! app strip. The window manager still owns the animation and window placement.
use crate::overlay::Overlay;
use crate::state::{State, What};
use desktop_bar_core::config::Island;
use desktop_bar_core::dock::Item;
use desktop_bar_core::tasks::Task;
use desktop_bar_core::Rect;
use desktop_bar_platform::{util, wins};
use std::cell::RefCell;
use std::collections::HashMap;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT};
use windows::Win32::System::Threading::GetCurrentThreadStackLimits;
use windows::Win32::UI::WindowsAndMessaging::{InSendMessageEx, ISMEX_SEND};

/// Called by the same pass that places the icon. No second viewport,
/// approximate app index or search by executable name.
pub fn record(buttons: &mut Vec<(isize, Rect)>, item: &Item, icon: Rect) {
    let mut add = |t: &Task| buttons.extend(t.windows.iter().map(|&h| (h, icon)));
    match item {
        Item::App(task) => add(task),
        Item::Group(_, tasks) => tasks.iter().copied().for_each(add),
    }
}

// The registered SHELLHOOK message marshals four signed *shorts* following
// HWND, even on 64-bit Windows. This isn't the RECT of a WH_SHELL callback.
// Never write a 16-byte Win32 RECT into the eight-byte wire rectangle.
type Bounds = [i16; 4];

fn pixels(row: Rect, icon: Rect, m: &util::Monitor, scale: f32) -> Option<Bounds> {
    let r = icon.offset(row.x, row.y).scale(scale);
    let axis = |origin: i32, limit: i32, value: f32| {
        if !value.is_finite() || limit <= 0 {
            return None;
        }
        i16::try_from(origin.checked_add((value.round() as i32).clamp(0, limit))?).ok()
    };
    let x = |v| axis(m.x, m.w, v);
    let y = |v| axis(m.y, m.h, v);
    let b = [x(r.x)?, y(r.y)?, x(r.right())?, y(r.bottom())?];
    (b[0] < b[2] && b[1] < b[3]).then_some(b)
}

#[derive(Clone, Copy)]
struct Target {
    pid: u32,
    monitor: isize,
    bounds: Option<Bounds>,
}

#[derive(Default)]
struct Targets {
    host: isize,
    windows: HashMap<isize, Target>,
}

impl Targets {
    fn assign(&mut self, screen: &Overlay) {
        let Some((_, row)) = screen.bar.iter().find(|(_, row)| matches!(row.what, What::Island(Island::Apps))) else { return };
        for &(h, icon) in &row.page.out.minimize {
            if let Some(t) = self.windows.get_mut(&h).filter(|t| t.monitor == screen.m.id) {
                t.bounds = pixels(row.rect, icon, &screen.m, screen.scale);
            }
        }
    }

    fn rebuild(&mut self, host: isize, st: &State, screens: &[Overlay], enabled: bool) {
        self.host = host;
        self.windows.clear();
        if !enabled || screens.is_empty() {
            return;
        }
        for w in &st.wins {
            // A mirrored strip must never pull a window across displays.
            // If the window's display has no bar, use the main strip.
            let monitor = if screens.iter().any(|s| s.m.id == w.monitor) { w.monitor } else { st.main };
            self.windows.insert(w.hwnd, Target { pid: w.pid, monitor, bounds: None });
        }
        for screen in screens {
            self.assign(screen);
        }
    }

    fn destination(&self, window: HWND, owns: impl FnOnce(HWND, u32) -> bool) -> Option<Bounds> {
        let t = self.windows.get(&util::id(window))?;
        let bounds = t.bounds?;
        (t.pid != 0 && owns(window, t.pid)).then_some(bounds)
    }
}

thread_local! {
    static TARGETS: RefCell<Targets> = RefCell::default();
}

/// Keep just desktop pixels and window identities. Refresh on layout changes
/// including panel compression and horizontal scroll, never on a timer.
pub fn publish(host: isize, st: &State, screens: &[Overlay], enabled: bool) {
    TARGETS.with_borrow_mut(|targets| targets.rebuild(host, st, screens, enabled));
}

#[repr(C)]
struct Request {
    window: HWND,
    bounds: Bounds,
}

/// Only accept a synchronous request in the current dispatch stack. A posted
/// message, a null parameter or a foreign pointer must never be dereferenced.
fn in_frame(address: usize, here: usize, ceiling: usize) -> bool {
    // A dispatch frame sits just above this call. Exclude unrelated stack
    // allocations even on threads with a very large stack reservation.
    let limit = ceiling.min(here.saturating_add(16 * 1024));
    address.is_multiple_of(align_of::<Request>()) && address > here && address.checked_add(size_of::<Request>()).is_some_and(|end| end <= limit)
}

/// The packet belongs to Windows only until the window procedure returns.
/// Never enqueue its address or call back into the renderer from this path.
///
/// # Safety
/// Called by the registered window procedure only for HSHELL_GETMINRECT.
pub unsafe fn reply(host: isize, param: LPARAM) -> LRESULT {
    let handled = TARGETS.with(|cache| {
        let cache = cache.try_borrow().ok()?;
        if host != cache.host || cache.windows.is_empty() {
            return None;
        }
        let (mut low, mut high) = (0, 0);
        // SAFETY: User32 passes a writable request to the registered shell
        // window for HSHELL_GETMINRECT. Restrict access to the live stack
        // packet and write only the packed bounds for a known, current HWND.
        unsafe {
            if InSendMessageEx(None) != ISMEX_SEND {
                return None;
            }
            GetCurrentThreadStackLimits(&mut low, &mut high);
            let here = std::ptr::addr_of!(low) as usize;
            if !in_frame(param.0 as usize, here.max(low), high) {
                return None;
            }
            let packet = param.0 as *mut Request;
            let window = (&raw const (*packet).window).read();
            let bounds = cache.destination(window, wins::same_owner)?;
            (&raw mut (*packet).bounds).write(bounds);
            Some(())
        }
    });
    LRESULT(handled.is_some() as isize)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::dock::Page;
    use crate::overlay::Shown;
    use crate::views::topic;
    use desktop_bar_core::config::{AppsOn, Edge};
    use desktop_bar_core::rect;
    use desktop_bar_platform::util::{hwnd, Monitor};

    fn display(id: isize, x: i32, y: i32, scale: f32) -> Monitor {
        Monitor { id, name: format!("Display {id}"), x, y, w: 1920, h: 1080, scale, primary: id == 1 }
    }

    #[test]
    fn coordinates_include_monitor_origin_and_scale_once_without_wrapping() {
        let mut m = display(2, -1920, -320, 1.5);
        let row = rect(180., 680., 430., 40.);
        let icon = rect(10., 6., 24., 24.);
        assert_eq!(pixels(row, icon, &m, m.scale), Some([-1635, 709, -1599, 745]));
        assert_eq!(pixels(row, icon, &m, f32::NAN), None);
        assert_eq!(pixels(row, icon.offset(0., 200.), &m, m.scale), None);
        m.x = 32_470;
        assert_eq!(pixels(row, icon, &m, m.scale), None);
        m.x = i32::MAX;
        assert_eq!(pixels(row, icon, &m, m.scale), None);
    }

    #[test]
    fn only_a_live_matching_window_gets_a_target() {
        let mut targets = Targets::default();
        let b = Some([330, 15, 360, 45]);
        let resolve = |targets: &Targets, h| targets.destination(hwnd(h), |w, p| w == hwnd(20) && p == 81);
        for (pid, bounds) in [(0, b), (80, b), (81, None), (81, b)] {
            targets.windows.insert(20, Target { pid, monitor: 1, bounds });
            assert_eq!(resolve(&targets, 20), if pid == 81 { bounds } else { None });
            assert_eq!(resolve(&targets, 21), None);
        }
    }

    #[test]
    fn synchronous_packet_fits_inside_dispatch_frame() {
        assert_eq!(std::mem::offset_of!(Request, bounds), size_of::<HWND>());
        assert_eq!(size_of::<Request>(), size_of::<HWND>() + 8);
        let end = 2048 + size_of::<Request>();
        assert!(in_frame(2048, 1024, end));
        for ptr in [0, 1024, 2047, 2049, end, usize::MAX - 7] {
            assert!(!in_frame(ptr, 1024, end));
        }
        assert!(!in_frame(2048, 1024, end - 1));
        assert!(!in_frame(32768, 1024, 65536));
    }

    // Run on the overlay suite's single STA with real drawn surfaces. Use
    // the independent hit-test geometry as the reference for each icon.
    pub(crate) fn rendered_targets(gfx: &std::rc::Rc<desktop_bar_compose::Gfx>) -> windows::core::Result<()> {
        use Island::*;
        let mut st = State::new(Default::default(), util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None });
        st.main = 1;
        st.cfg.bar.all_screens = true;
        st.cfg.bar.order = vec![Pill, Apps, Status, ShowDesktop];
        st.cfg.dock.folders = vec![desktop_bar_core::dock::Folder { name: "Tools".into(), apps: vec!["App 1".into(), "App 2".into()] }];
        for h in 1..=80 {
            st.tasks.push(Task { id: format!("App {h}"), windows: vec![h], pinned: true });
            st.wins.push(wins::Win { hwnd: h, title: String::new(), exe: String::new(), aumid: String::new(), pid: h as u32, minimized: h == 4, monitor: if h % 2 == 0 { 2 } else { 1 } });
        }
        let mut cache = Targets::default();
        let find = |cache: &Targets, h| cache.destination(hwnd(h), |_, p| p == h as u32);
        let check = |cache: &Targets, h, screen: &Overlay, button: Rect| {
            let [l, t, r, b] = find(cache, h).unwrap();
            let (x, y) = screen.desktop_point((i32::from(l) + i32::from(r)) / 2, (i32::from(t) + i32::from(b)) / 2);
            assert!((button.cx() - x).abs() <= 1. && (button.cy() - y).abs() <= 2., "window {h} at ({x}, {y}) missed {button:?}");
        };
        for edge in [Edge::Top, Edge::Bottom] {
            st.cfg.bar.edge = edge;
            let mut screens = [Overlay::new(gfx, &st, &display(1, 0, 0, 1.))?, Overlay::new(gfx, &st, &display(2, -1920, -240, 1.5))?];
            st.dock = Default::default();
            for policy in [AppsOn::Everywhere, AppsOn::Own] {
                st.cfg.bar.apps_on = policy;
                for s in &mut screens {
                    s.refresh(&st, Default::default(), &Shown::default(), topic::ALL)?;
                }
                cache.rebuild(17, &st, &screens, true);
                for (i, s) in screens.iter().enumerate() {
                    let h = i as isize + 1;
                    let folder = s.button(Some(Apps), &What::Widget(Apps), &Page::Folder("Tools".into())).unwrap();
                    let app = s.button(Some(Apps), &What::Windows(format!("App {}", h + 2)), &Page::All).unwrap();
                    let more = s.button(Some(Apps), &What::Widget(Apps), &Page::All).unwrap();
                    check(&cache, h, s, folder);
                    check(&cache, h + 2, s, app);
                    check(&cache, h + 78, s, more);
                    assert_eq!(app.cy() < 100., edge == Edge::Top);
                }
            }
            st.cfg.bar.apps_on = AppsOn::Everywhere;
            let s = &mut screens[0];
            s.refresh(&st, Default::default(), &Shown::default(), topic::ALL)?;
            assert!(st.dock.wheel(1, 79, s.ctx.apps, -120 * 80));
            s.refresh(&st, Default::default(), &Shown::default(), topic::APPS)?;
            let only = std::slice::from_ref(s);
            cache.rebuild(17, &st, only, true);
            check(&cache, 1, s, s.button(Some(Apps), &What::Widget(Apps), &Page::All).unwrap());
            check(&cache, 80, s, s.button(Some(Apps), &What::Windows("App 80".into()), &Page::All).unwrap());
            cache.rebuild(17, &st, only, false);
            assert!(cache.windows.is_empty());
        }
        Ok(())
    }
}
