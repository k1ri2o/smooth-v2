//! Settings. Each page is a list of rows; every change applies at once.
use super::bar::{limit, utc};
use crate::state::*;
use crate::ui::*;
use desktop_bar_core::config::*;
use desktop_bar_core::i18n::{plural, tr};
use desktop_bar_core::usage::seats;
use desktop_bar_core::{rect, Rect};
use std::rc::Rc;

pub const W: f32 = 880.0;
pub const H: f32 = 620.0;
const NAV: f32 = 216.0;
const ROW_PAD: f32 = 16.0;
const ROW_RADIUS: f32 = 14.0;

pub(super) fn page(p: Page) -> (char, &'static str) {
    match p {
        Page::General => (g::SETTINGS, tr("General")),
        Page::Look => (g::BRUSH, tr("Appearance")),
        Page::Bar => (g::APPS, tr("Bar")),
        Page::Layout => (g::EDIT, tr("Edit layout")),
        Page::Home => (g::HOME, tr("Home panel")),
        Page::Search => (g::SEARCH, tr("Start and search")),
        Page::Alerts => (g::BELL, tr("Notifications")),
        Page::Keys => (g::KEYBOARD, tr("Shortcuts")),
        Page::Ai => (g::BOLT, tr("AI limits")),
        Page::Clipboard => (g::PASTE, tr("Clipboard")),
        Page::Privacy => (g::SHIELD, tr("Privacy")),
        Page::About => (g::INFO, tr("About")),
    }
}

pub fn draw(ui: &mut Ui, p: Page) {
    if p == Page::Layout {
        return super::editor::draw(ui);
    }
    let mut a = ui.p.area();
    let narrow = a.h < 80.0 + 31.0 * Page::ALL.len() as f32 || a.w < 754.0;
    if !narrow {
        sidebar(ui, &mut a, p);
    }
    let mut a = a.inset(if narrow { 16.0 } else { 26.0 }, 16.0);
    let mut head = a.cut_top(42.0);
    ui.icon_button(head.cut_right(34.0).center(32.0, 32.0), g::CLOSE, tr("Close"), Act::Close);
    if narrow {
        let title = page(p).1;
        let width = (ui.p.measure(title, 14.0, 600) + 68.0).min(head.w - 8.0);
        ui.button(head.cut_left(width).inset(0.0, 3.0), Some(g::DOWN), title, Kind::Normal, Act::Open(What::Menu(Menu::Pages))).tip = Some(tr("Settings").to_owned());
    } else {
        ui.text(page(p).1, head, 20.0, 600, ui.c.text);
    }
    a.cut_top(8.0);
    // Use the exact same rows when measuring and painting.
    let mut l = List { ui, a: rect(0.0, 0.0, a.w, 1e5), dry: true };
    rows(&mut l, p);
    ui.out.body = Some((a, 1e5 - l.a.h + 12.0));
}

fn sidebar(ui: &mut Ui, a: &mut Rect, p: Page) {
    let c = ui.c;
    let mut nav = a.cut_left(NAV).inset(12.0, 14.0);
    let mut top = nav.cut_top(46.0);
    top.cut_left(8.0);
    ui.text(tr("Settings"), top, 17.0, 600, c.text);
    nav.cut_top(6.0);
    let page_height = (nav.h / Page::ALL.len() as f32).min(40.0);
    for x in Page::ALL {
        let r = nav.cut_top(page_height).inset(0.0, 1.5);
        let on = x == p;
        let (gl, name) = page(x);
        if on {
            ui.out.ring = Some((r, 12.0));
        }
        ui.spot(r, name, 12.0, Act::Open(What::Settings(x))).role = Role::Radio(on);
        let mut q = r.inset(11.0, 0.0);
        if x == Page::About && ui.st.updates.ready().is_some() {
            ui.p.fill(q.cut_right(12.0).center(8.0, 8.0), 4.0, c.accent);
            ui.out.spots.last_mut().unwrap().detail = tr("Update available").to_owned();
        }
        ui.p.icon(gl, q.cut_left(18.0), 15.0, if on { c.accent } else { c.dim });
        q.cut_left(11.0);
        ui.text(name, q, 13.0, if on { 600 } else { 400 }, c.text);
    }
    ui.p.fill(rect(a.x, a.y + 16.0, 1.0, a.h - 32.0), 0.0, c.line);
}

pub fn body(ui: &mut Ui, p: Page) {
    if p == Page::Layout {
        return super::editor::body(ui);
    }
    let a = ui.p.area();
    rows(&mut List { ui, a, dry: false }, p);
}

struct List<'u, 'a, 'p> {
    ui: &'u mut Ui<'a, 'p>,
    a: Rect,
    dry: bool,
}

type Pick<'x> = (&'x str, bool, Change);

impl List<'_, '_, '_> {
    fn section(&mut self, s: &str) {
        self.a.cut_top(8.0);
        let r = self.a.cut_top(28.0);
        if !self.dry {
            self.ui.text(s, r.inset(4.0, 0.0), 12.5, 600, self.ui.c.dim);
        }
    }
    /// Inline controls use the padded content area. A switch uses the entire card.
    fn row(&mut self, title: &str, sub: &str, ctl: f32) -> Option<Rect> {
        self.card(title, sub, ctl).map(|r| r.inset(ROW_PAD, 0.0))
    }
    fn card(&mut self, title: &str, sub: &str, ctl: f32) -> Option<Rect> {
        // The disclosure under a switch needs to remain readable at larger scales and in longer translations.
        let available = self.a.w - 2.0 * ROW_PAD;
        let stack = ctl > 44.0 && available - ctl - 14.0 < self.ui.p.measure(title, 13.5, 400).max(105.0);
        let w = if stack { available } else { (available - ctl - 14.0).max(1.0) };
        let wrap = !sub.is_empty() && self.ui.p.measure(sub, 12.0, 400) > w;
        let sub_height = if wrap { self.ui.p.height(sub, 12.0, 400, w).ceil() } else { 18.0 };
        let line = if sub.is_empty() { 50.0 } else { 44.0 + sub_height };
        let mut r = self.a.cut_top(line + if stack { 44.0 } else { 0.0 }).inset(0.0, 3.0);
        if self.dry {
            return None;
        }
        let c = self.ui.c;
        self.ui.p.fill(r, ROW_RADIUS, c.card);
        let controls = if stack { r.cut_bottom(44.0).offset(0.0, -3.0) } else { r };
        let q = r.inset(ROW_PAD, 0.0);
        if sub.is_empty() {
            self.ui.text(title, rect(q.x, q.y, w, q.h), 13.5, 400, c.text);
        } else {
            self.ui.text(title, rect(q.x, q.y + 9.0, w, 20.0), 13.5, 400, c.text);
            let detail = rect(q.x, q.y + 29.0, w, sub_height);
            if wrap {
                self.ui.para(sub, detail, 12.0, c.faint);
            } else {
                self.ui.text(sub, detail, 12.0, 400, c.faint);
            }
        }
        Some(controls)
    }
    fn toggle(&mut self, title: &str, sub: &str, on: bool, f: fn(&mut Config)) {
        self.switch(title, sub, on, Act::Set(Rc::new(f)));
    }
    fn switch(&mut self, title: &str, sub: &str, on: bool, act: Act) {
        if let Some(r) = self.card(title, sub, 44.0) {
            self.ui.toggle(r, ROW_PAD, ROW_RADIUS, on, title, act);
            if let Some(spot) = self.ui.out.spots.last_mut() {
                spot.detail = sub.to_owned();
            }
        }
    }
    fn pick(&mut self, title: &str, sub: &str, items: &[Pick]) {
        self.choose(title, sub, &items.iter().map(|(l, on, f)| (l.to_string(), *on, Act::Set(f.clone()))).collect::<Vec<_>>());
    }
    fn choose(&mut self, title: &str, sub: &str, items: &[(String, bool, Act)]) {
        let w = items.iter().map(|i| self.ui.p.measure(&i.0, 12.5, 600)).fold(0.0, f32::max) + 26.0;
        let space = self.a.w - 2.0 * ROW_PAD;
        // Five size labels can be long in translation. Use the space
        // beside the title instead of truncating the last few letters.
        let limit = if items.len() >= 5 && sub.is_empty() { (space - self.ui.p.measure(title, 13.5, 400) - 28.0).max(space * 0.62) } else { space * 0.62 };
        let w = (w * items.len() as f32).min(limit);
        let Some(q) = self.row(title, sub, w) else { return };
        let r = rect(q.right() - w, q.cy() - 17.0, w, 34.0);
        let from = self.ui.out.spots.len();
        self.ui.segments(r, items);
        // Whoever cannot see the row hears which one it is.
        self.ui.out.spots[from..].iter_mut().for_each(|s| s.detail = title.into());
    }
    /// A choice among many, which opens as a menu under the pointer.
    fn select(&mut self, title: &str, sub: &str, label: &str, widest: f32, menu: Menu) {
        let w = (widest + 52.0).min((self.a.w - 2.0 * ROW_PAD) * 0.5);
        let Some(q) = self.row(title, sub, w) else { return };
        let r = rect(q.right() - w, q.cy() - 16.0, w, 32.0);
        self.ui.p.icon(g::DOWN, rect(r.right() - 30.0, r.y, 20.0, r.h), 12.0, self.ui.c.dim);
        self.ui.button(r.inset(0.0, 0.0), None, label, Kind::Normal, Act::Open(What::Menu(menu))).detail = title.into();
    }
    fn button(&mut self, title: &str, sub: &str, label: &str, act: Act) {
        let primary = matches!(act, Act::InstallUpdate);
        let w = (self.ui.p.measure(label, 13.0, 600) + 32.0).min(self.a.w - 2.0 * ROW_PAD);
        if let Some(q) = self.row(title, sub, w) {
            let kind = if primary { Kind::Primary } else { Kind::Normal };
            self.ui.button(rect(q.right() - w, q.cy() - 16.0, w, 32.0), None, label, kind, act).detail =
                [title, sub].iter().filter(|s| !s.is_empty()).map(|s| s.to_string()).collect::<Vec<_>>().join(", ");
        }
    }
    fn field(&mut self, title: &str, sub: &str, f: Field, hint: &str) {
        let w = (self.a.w - 2.0 * ROW_PAD) * 0.36;
        if let Some(q) = self.row(title, sub, w) {
            self.ui.field(rect(q.right() - w, q.cy() - 17.0, w, 34.0), f, hint, None, 13.0);
            if let Some(s) = self.ui.out.spots.last_mut() {
                s.detail = title.into();
            }
        }
    }
    fn note(&mut self, s: &str) {
        let w = self.a.w - 8.0;
        let h = self.ui.p.shared().measure(s, 12.5, 400, Some(w)).1;
        let r = self.a.cut_top(h + 12.0);
        if !self.dry {
            self.ui.para(s, rect(r.x + 4.0, r.y + 4.0, w, h), 12.5, self.ui.c.dim);
        }
    }
}

macro_rules! picks {
    ($cur:expr, $a:ident . $b:ident; $($label:expr => $val:expr),+ $(,)?) => {
        &[$(($label, $cur == $val, Rc::new(|c: &mut Config| c.$a.$b = $val) as Change)),+]
    };
}

pub fn island_name(i: Island) -> &'static str {
    match i {
        Island::Status => tr("Clock and status"),
        Island::Tray => tr("Tray icons"),
        Island::Pill => tr("Pill"),
        Island::Apps => tr("Apps"),
        Island::Downloads => tr("Downloads"),
        Island::Bin => tr("Recycle Bin"),
        Island::Batteries => tr("Device batteries"),
        Island::Memory => tr("Memory"),
        Island::Cpu => tr("Processor"),
        Island::Disk => tr("Disks"),
        Island::Network => tr("Network"),
        Island::Ai => tr("AI limits"),
        Island::Github => "GitHub",
        Island::ScreenTime => tr("Screen time"),
        Island::Wallpaper => tr("Wallpaper"),
        Island::ShowDesktop => tr("Show desktop"),
    }
}

fn island_toggle(l: &mut List, i: Island, label: &str) {
    let st = l.ui.st;
    let key = st.display_key(l.ui.ctx.monitor).to_owned();
    let on = st.cfg.bar.order_on(&key).contains(&i);
    let sub = if i == Island::ScreenTime && !st.cfg.screen_time() { tr("Enable recording in Privacy") } else { "" };
    l.switch(label, sub, on, Act::Set(Rc::new(move |c| c.bar.set_island_on(&key, i, !on))));
}

fn notifications(l: &mut List) {
    let cfg = &l.ui.st.cfg;
    l.toggle(tr("Notifications"), tr("Show Windows notification history when you select the clock"), cfg.home.notifications, |c| c.home.notifications ^= true);
}

fn notification_access(l: &mut List) {
    let cfg = &l.ui.st.cfg;
    notifications(l);
    l.toggle(tr("Show in the pill"), tr("Read and display new Windows notifications"), cfg.alerts.in_pill, |c| c.alerts.in_pill ^= true);
    l.toggle(tr("Offer login codes"), tr("Find codes in Windows notifications on this PC"), cfg.alerts.codes, |c| c.alerts.codes ^= true);
}

pub(super) fn toggle_clipboard(c: &mut Config) {
    c.feeds.clipboard ^= true;
    if c.feeds.clipboard {
        c.home.stash = true;
        c.alerts.shots = true;
    }
}

fn screenshots(l: &mut List) {
    l.toggle(tr("Screenshots"), tr("They wait in the pill for a moment, to be dragged where you need them"), l.ui.st.cfg.alerts.shots, |c| c.alerts.shots ^= true);
}

fn alert_duration(l: &mut List) {
    l.pick(tr("For how long"), "", picks!(l.ui.st.cfg.alerts.seconds, alerts.seconds; tr("4 s") => 4, tr("6 s") => 6, tr("10 s") => 10, tr("20 s") => 20));
}

fn clipboard(l: &mut List) {
    let cfg = &l.ui.st.cfg;
    l.section(tr("Clipboard"));
    l.toggle(tr("Remember what I copy"), tr("Save copies and screenshots on this PC"), cfg.feeds.clipboard, toggle_clipboard);
    if cfg.feeds.clipboard {
        l.toggle(tr("Text copy confirmation"), "", cfg.alerts.copy_feedback, |c| c.alerts.copy_feedback ^= true);
        screenshots(l);
        if cfg.alerts.shots {
            alert_duration(l);
        }
    }
    l.note(tr("Only pins survive a restart. Pinned items stay on this PC and don’t count toward limits."));
    l.note(tr("Desktop Bar skips marked secrets and likely passwords. Detection can miss some."));
}

fn history_limits(l: &mut List) {
    use desktop_bar_core::stash::HistoryLimits;
    let cfg = l.ui.st.cfg.history;
    l.section(tr("History limits"));
    let counts = HistoryLimits::COUNTS.map(|n| (n.to_string(), cfg.text_and_files == n, Act::Set(Rc::new(move |c| c.history.text_and_files = n))));
    l.choose(tr("Text and files"), "", &counts);
    let pictures = HistoryLimits::PICTURES.map(|n| (n.to_string(), cfg.pictures == n, Act::Set(Rc::new(move |c| c.history.pictures = n))));
    l.choose(tr("Pictures"), "", &pictures);
    let hours = HistoryLimits::HOURS.map(|n| {
        let duration = desktop_bar_core::i18n::span(n as i64 * 3600);
        let label = duration.split_whitespace().next().unwrap_or(&duration).to_owned();
        (label, cfg.hours == n, Act::Set(Rc::new(move |c| c.history.hours = n)))
    });
    l.choose(tr("Keep for"), "", &hours);
    if l.ui.st.stash.limits() != cfg {
        l.note(tr("Lower limits that would remove existing items apply when Desktop Bar restarts."));
    }
}

fn updates(l: &mut List) {
    use crate::update::Status;
    let version = env!("CARGO_PKG_VERSION");
    let title = format!("{} {version}", tr("Version"));
    if let Some(v) = l.ui.st.updates.interrupted.filter(|_| !l.ui.st.updates.installing() && l.ui.st.updates.ready().is_none()) {
        l.note(&format!("{} · {}", crate::update::label(v), tr("The last update did not finish. Check for updates in About.")));
    }
    match &l.ui.st.updates.status {
        Status::Disabled => {
            l.row(tr("Version"), version, 0.0);
        }
        Status::Checking => {
            l.row(&title, tr("Checking for updates…"), 0.0);
        }
        Status::Ready(p) => {
            let next = format!("{} · {}", tr("Update available"), p.version());
            let detail = if l.ui.st.updates.retry { tr("Update failed. Your current version is still running.") } else { &title };
            l.button(&next, detail, tr("Update & restart"), Act::InstallUpdate);
            if l.ui.st.cfg.feeds.clipboard {
                l.note(tr("Settings and pinned items are kept. Restarting clears unpinned clipboard history."));
            }
        }
        Status::Installing(p) => {
            l.row(&format!("{} → {}", title, p.version()), tr("Restarting Desktop Bar…"), 0.0);
            return;
        }
        status => {
            let detail = match status {
                Status::Failed => tr("Could not check for updates"),
                Status::Current => tr("Up to date"),
                _ => "",
            };
            l.button(&title, detail, tr("Check for updates"), Act::CheckUpdates);
        }
    }
    l.toggle(tr("Download updates automatically"), tr("Only from github.com/k1ri2o/smooth-v2. You choose when to restart."), l.ui.st.cfg.general.auto_update, |c| c.general.auto_update ^= true);
}

fn installation(l: &mut List) {
    use crate::install::Startup;
    let st = l.ui.st;
    let installed = tr("Installed copy");
    if let Some(info) = &st.installation {
        let same = info.running_installed;
        let version = info.installed.map(crate::update::label).unwrap_or_else(|| tr("Not available").to_owned());
        let startup = match info.startup {
            Startup::Off => tr("Off"),
            Startup::Installed => installed,
            Startup::Running => tr("Running copy"),
            Startup::Other => tr("Another copy"),
            Startup::Multiple => tr("Multiple startup entries"),
            Startup::Unknown => tr("Not available"),
        };
        let current = if same { tr("Running copy") } else { tr("Portable copy") };
        let detail = if same { format!("{version} · {current}") } else { format!("{version} · {} {current}", env!("CARGO_PKG_VERSION")) };
        l.row(installed, &detail, 0.0);
        l.row(tr("Start with Windows"), startup, 0.0);
        l.row(tr("Update target"), if info.updates_installed { installed } else { tr("Portable copy") }, 0.0);
    } else {
        // Keep the buttons below at the same height while the system
        // checks our startup task on a worker.
        for title in [installed, tr("Start with Windows"), tr("Update target")] {
            l.row(title, "…", 0.0);
        }
    }
    if !st.display_info.is_empty() {
        l.section(tr("Display"));
    }
    let edge = if st.cfg.bar.edge == Edge::Top { tr("Top") } else { tr("Bottom") };
    for (n, display) in st.display_info.iter().enumerate() {
        let title = format!("{} {} · {} × {} · {}%", tr("Display"), n + 1, display.width, display.height, display.scale);
        l.row(&title, &format!("{edge} · {} · {} px", display.state, display.reserved), 0.0);
    }
    if !st.look.animations {
        l.note(tr("Animation effects are switched off in Windows, so everything appears at once here too."));
    }
}

fn rows(l: &mut List, p: Page) {
    let st = l.ui.st;
    let cfg = &st.cfg;
    match p {
        Page::General => {
            let all = desktop_bar_core::i18n::locales();
            let label = desktop_bar_core::i18n::find(&cfg.general.language).map_or(tr("Auto"), |l| l.name());
            let widest = all.iter().map(|l| l.name()).chain([tr("Auto")]).map(|n| l.ui.p.measure(n, 13.0, 600)).fold(0.0, f32::max);
            l.select(tr("Language"), "", label, widest, Menu::Language);
            l.field(tr("What to call you"), "", Field::Name, "");
            l.pick(
                tr("Size"),
                "",
                picks!(cfg.general.size, general.size; "Veyqn" => Size::Veyqn, tr("Small") => Size::Small, tr("Normal") => Size::Normal, tr("Large") => Size::Large, tr("Larger") => Size::Larger),
            );
            l.pick(tr("Clock"), "", picks!(cfg.general.clock, general.clock; tr("Automatic") => Clock::Auto, tr("24 h") => Clock::H24, tr("12 h") => Clock::H12));
            l.toggle(tr("Week starts on Monday"), "", cfg.general.week_starts_monday, |c| c.general.week_starts_monday ^= true);
            l.section("Windows");
            l.switch(tr("Start with Windows"), "", st.autostart, Act::Autostart(!st.autostart));
            l.toggle(tr("Replace the taskbar"), tr("The Windows taskbar hides while this runs"), cfg.general.replace_taskbar, |c| c.general.replace_taskbar ^= true);
            l.toggle(tr("Step aside for games"), tr("Hides the bar in full-screen games. Win and Alt+Tab follow your shortcut settings"), cfg.games.step_aside, |c| c.games.step_aside ^= true);
            l.toggle(tr("Fullscreen reveal button"), tr("Pause at the screen edge, then click to show the bar"), cfg.games.reveal_button, |c| c.games.reveal_button ^= true);
        }
        Page::Look => {
            l.section(tr("Glass"));
            l.pick(tr("Theme"), "", picks!(cfg.look.theme, look.theme; tr("Dark") => Theme::Dark, tr("Light") => Theme::Light, tr("Like Windows") => Theme::Auto));
            l.pick(
                tr("Background"),
                tr("Live blurs what is behind; wallpaper costs less"),
                picks!(cfg.look.glass, look.glass; tr("Live") => Glass::Live, tr("Wallpaper") => Glass::Wallpaper, tr("Solid") => Glass::Solid),
            );
            if let Some(q) = l.row(tr("Tint"), tr("How strongly the glass is coloured"), 230.0) {
                let r = rect(q.right() - 220.0, q.cy() - 15.0, 220.0, 30.0);
                l.ui.slider(r, (cfg.look.tint - 0.3) / 0.65, None, tr("Tint"), Slide::Tint);
            }
            accent(l);
            l.field(tr("Typeface"), tr("Name of an installed font; empty for the system one"), Field::Font, "Segoe UI");
            l.section(tr("Motion"));
            l.pick(tr("Character"), "", picks!(cfg.look.style, look.style; tr("Springy") => MotionStyle::Springy, tr("Calm") => MotionStyle::Calm));
            l.pick(tr("Speed"), "", picks!(cfg.look.speed, look.speed; tr("Relaxed") => MotionSpeed::Relaxed, tr("Normal") => MotionSpeed::Normal, tr("Snappy") => MotionSpeed::Snappy));
            l.toggle(tr("Scroll long titles"), "", cfg.look.marquee, |c| c.look.marquee ^= true);
            l.toggle(tr("Colour from the album cover"), "", cfg.look.album_colour, |c| c.look.album_colour ^= true);
            if !st.look.animations {
                l.note(tr("Animation effects are switched off in Windows, so everything appears at once here too."));
            }
        }
        Page::Layout => unreachable!("The editor uses the full settings panel"),
        Page::Bar => {
            l.button(tr("Islands"), tr("Drag widgets between sections or select one to customize it."), tr("Edit layout"), Act::Open(What::Settings(Page::Layout)));
            l.choose(
                tr("Bar preset"),
                tr("Size, position, panels, glass and motion. Keeps your layout and permissions."),
                &[(tr("Standard").into(), false, Act::StandardStyle), (tr("Import").into(), false, Act::ShareStyle(false)), (tr("Export").into(), false, Act::ShareStyle(true))],
            );
            if st.style_undo.is_some() {
                l.button(tr("Previous appearance"), "", tr("Undo"), Act::UndoStyle);
            }
            l.section(tr("Position"));
            l.pick(tr("Place on the screen"), "", picks!(cfg.bar.edge, bar.edge; tr("Bottom") => Edge::Bottom, tr("Top") => Edge::Top));
            l.toggle(tr("On every screen"), "", cfg.bar.all_screens, |c| c.bar.all_screens ^= true);
            if cfg.bar.all_screens {
                l.pick(
                    tr("Open apps"),
                    tr("On the bar of each screen"),
                    picks!(cfg.bar.apps_on, bar.apps_on; tr("All") => AppsOn::Everywhere, tr("All on main") => AppsOn::MainAndOwn, tr("Only its own") => AppsOn::Own),
                );
            }
            let detail = if cfg.bar.floating_panels { tr("Open panels without moving the icons on the bar") } else { tr("Keep panels attached and make room on the bar") };
            l.toggle(tr("Floating panels"), detail, cfg.bar.floating_panels, |c| c.bar.floating_panels ^= true);
            l.toggle(tr("Close panels when the pointer leaves"), tr("Return within half a second to keep them open"), cfg.bar.auto_close_panels, |c| c.bar.auto_close_panels ^= true);
            l.pick(
                tr("Hide by itself"),
                tr("Touch the screen edge to bring it back"),
                picks!(cfg.bar.hide, bar.hide; tr("Never") => Hide::Never, tr("When in the way") => Hide::Covered, tr("Always") => Hide::Always),
            );
            if cfg.bar.hide == Hide::Never && cfg.general.replace_taskbar {
                let detail = match cfg.bar.edge {
                    Edge::Top => tr("Maximised windows start below it"),
                    Edge::Bottom => tr("Maximised windows end above it"),
                };
                l.toggle(tr("Keep space for the bar"), detail, cfg.bar.reserve_space, |c| c.bar.reserve_space ^= true);
            }
            let monitor = l.ui.ctx.monitor;
            let display = st.displays.iter().position(|(m, _)| *m == monitor).filter(|_| cfg.bar.has_override(st.display_key(monitor)));
            let scope = display.map_or_else(|| tr("Default").to_owned(), |i| format!("{} {}", tr("Display"), i + 1));
            l.section(&format!("{} · {scope}", tr("Islands")));
            l.note(tr("Drag islands along the bar to arrange them."));
            l.button(tr("Tray icons"), "", tr("Choose"), Act::Open(What::Quick(Quick::Tray)));
            for i in Island::ALL.iter().copied().filter(|i| !i.fixed() && !matches!(i, Island::Tray | Island::Github)) {
                island_toggle(l, i, island_name(i));
            }
            if st.order_on(monitor).contains(&Island::Disk) {
                l.pick(tr("On the disk island"), "", picks!(cfg.bar.disk, bar.disk; tr("Free space") => DiskShows::Free, tr("Activity") => DiskShows::Activity));
            }
            l.section(tr("Apps"));
            l.toggle(tr("Compact dock"), tr("Smaller icons and closer spacing"), cfg.dock.compact, |c| c.dock.compact ^= true);
            l.button(tr("App folders"), tr("Group pinned apps into folders"), tr("Open"), crate::dock::Page::All.action());
            l.button(tr("Windows taskbar pins"), tr("Review and add pins without changing Windows"), tr("Choose"), crate::dock::Page::Import.action());
            l.toggle(tr("Middle-click to close an app"), tr("Closes all its windows instead of opening a new one"), cfg.bar.middle_click_closes, |c| c.bar.middle_click_closes ^= true);
            if let Some(q) = l.row(tr("App icon size"), "", 250.0) {
                let size = cfg.bar.icon_size;
                let slider = rect(q.right() - 198.0, q.cy() - 14.0, 132.0, 28.0);
                let range = Bar::ICON_SIZE_MAX - Bar::ICON_SIZE_MIN;
                l.ui.slider(slider, (size - Bar::ICON_SIZE_MIN) / range, None, tr("App icon size"), Slide::IconSize);
                let color = l.ui.c.text;
                let shown = if cfg.general.size == Size::Veyqn {
                    let width = cfg.bar.plan(st.display_key(st.monitor)).width(Island::Apps);
                    super::bar::dock_metrics(st, width).1 * cfg.general.size.factor()
                } else {
                    size
                };
                l.ui.right(&format!("{} px", shown.round() as u32), rect(q.right() - 58.0, q.y, 58.0, q.h), 12.5, 400, color);
            }
            l.toggle(tr("Magnify icons"), "", cfg.bar.magnify, |c| c.bar.magnify ^= true);
            l.toggle(tr("Show names while pointing"), "", cfg.bar.labels, |c| c.bar.labels ^= true);
            for id in &cfg.bar.hidden_apps {
                let k = id.clone();
                l.button(&st.app_name(id), tr("Hidden from the bar"), tr("Show again"), Act::Set(Rc::new(move |c| c.bar.hidden_apps.retain(|x| *x != k))));
            }
        }
        Page::Home => {
            l.section(tr("What the pill opens"));
            l.toggle(tr("Music"), "", cfg.home.media, |c| c.home.media ^= true);
            if cfg.home.media {
                l.toggle(tr("Music spectrum"), tr("Analyzes speaker output in memory. No audio is saved."), cfg.home.spectrum, |c| c.home.spectrum ^= true);
            }
            l.toggle(tr("Timer and focus"), "", cfg.home.timer, |c| c.home.timer ^= true);
            if cfg.feeds.clipboard {
                l.toggle(tr("Stash"), tr("Remembers what you copied"), cfg.home.stash, |c| c.home.stash ^= true);
            } else {
                l.button(tr("Stash"), tr("Needs “Remember what I copy”, under Privacy"), tr("Privacy"), Act::Open(What::Settings(Page::Privacy)));
            }
            l.toggle(tr("To do"), "", cfg.home.todo, |c| c.home.todo ^= true);
            l.section(tr("Date and time"));
            l.toggle(tr("Calendar"), "", cfg.home.calendar, |c| c.home.calendar ^= true);
            notifications(l);
            l.section(tr("Focus"));
            l.pick(tr("Length"), "", picks!(cfg.home.focus_minutes, home.focus_minutes; "15" => 15, "25" => 25, "45" => 45, "60" => 60, "90" => 90));
        }
        Page::Search => {
            l.section(tr("Search"));
            l.toggle(tr("Find files"), tr("Uses the index Windows already keeps"), cfg.search.files, |c| c.search.files ^= true);
            l.section(tr("Start"));
            l.toggle(tr("Show recent files"), "", cfg.search.recent, |c| c.search.recent ^= true);
            l.toggle(tr("Show all apps"), tr("Without them only the pinned ones; search still finds everything"), cfg.search.all_apps, |c| c.search.all_apps ^= true);
            l.section(tr("Good to know"));
            l.note(tr("Type a sum to calculate it or “timer 10” to start a timer."));
        }
        Page::Alerts => {
            l.section(tr("Notifications"));
            notification_access(l);
            l.toggle(tr("App badges"), tr("Show unread counts and attention dots on app icons"), cfg.alerts.badges, |c| c.alerts.badges ^= true);
            if cfg.home.notifications {
                if cfg.alerts.in_pill {
                    l.toggle(tr("Pop-ups only on Desktop Bar"), tr("Temporarily hide Windows app banners. History and system alerts stay on."), cfg.alerts.bar_only, |c| c.alerts.bar_only ^= true);
                }
                let status = if st.notes_ready {
                    tr("Connected")
                } else if st.notes_denied {
                    tr("Windows is not sharing notifications")
                } else {
                    tr("Connecting…")
                };
                let shortcut = if cfg.general.win_key { format!("{status} · Win + N") } else { status.to_owned() };
                l.button(tr("Notification history"), &shortcut, tr("Open"), Act::NotesOpen);
            }
            if cfg.alerts.in_pill {
                l.toggle(tr("Do not disturb"), if cfg.home.notifications { tr("New alerts stay in notification history") } else { "" }, cfg.alerts.do_not_disturb, |c| c.alerts.do_not_disturb ^= true);
            }
            if cfg.alerts.in_pill || (cfg.feeds.clipboard && cfg.alerts.shots) {
                alert_duration(l);
            }
            if cfg.feeds.clipboard {
                screenshots(l);
            } else {
                l.button(tr("Screenshots"), tr("Needs “Remember what I copy”, under Privacy"), tr("Privacy"), Act::Open(What::Settings(Page::Privacy)));
            }
            l.section("T3 Code");
            l.pick(
                tr("Agents"),
                tr("The pill tells, a click opens the thread"),
                picks!(cfg.alerts.agents, alerts.agents; tr("Off") => Agents::Off, tr("When needed") => Agents::Needed, tr("Also when done") => Agents::All),
            );
            l.section(tr("From other programs"));
            for id in &cfg.alerts.muted {
                let k = id.clone();
                l.button(&st.app_name(id), tr("Muted"), tr("Unmute"), Act::Set(Rc::new(move |c| c.alerts.muted.retain(|x| *x != k))));
            }
            if st.notes_denied {
                l.button(tr("Windows is not sharing notifications"), tr("Allow access in Windows settings"), tr("Open settings"), Act::Url("ms-settings:privacy-notifications".into()));
            }
            l.button(tr("Windows settings"), tr("Notifications"), tr("Open settings"), Act::Url("ms-settings:notifications".into()));
        }
        Page::Keys => {
            l.section(tr("Taken over from Windows"));
            l.toggle(
                tr("Windows key"),
                if cfg.home.notifications { tr("Start, Win+1–9, Win+A, Win+N, Win+B, Win+S") } else { tr("Start, Win+1–9, Win+A, Win+B, Win+S") },
                cfg.general.win_key,
                |c| c.general.win_key ^= true,
            );
            l.toggle("Alt+Tab", tr("Live window switcher; type to filter, Del closes"), cfg.general.alt_tab, |c| c.general.alt_tab ^= true);
            l.toggle(tr("Volume keys"), tr("The pill shows the volume instead of the Windows bubble"), cfg.general.media_keys, |c| c.general.media_keys ^= true);
            if cfg.feeds.clipboard {
                l.toggle("Win+V", tr("What you copied, with pictures and a search"), cfg.general.clips_key, |c| c.general.clips_key ^= true);
            } else {
                l.button("Win+V", tr("Needs “Remember what I copy”, under Privacy"), tr("Privacy"), Act::Open(What::Settings(Page::Privacy)));
            }
            use crate::admin_key::Status;
            use crate::key_task::Setup;
            let auto = st.key_setup.automatic();
            if cfg.general.win_key || auto || st.key_setup == Setup::Changing {
                l.section(tr("Administrator games and apps"));
                let title = tr("Start with Desktop Bar");
                match st.key_setup {
                    Setup::Off => l.button(title, tr("Approve once to install an on-demand task. Only the Windows key helper runs as administrator."), tr("Set up"), Act::AdminSetup(true)),
                    Setup::Installed => l.button(title, tr("Starts automatically when the Windows key is enabled."), tr("Remove"), Act::AdminSetup(false)),
                    Setup::Repair | Setup::Failed => l.button(title, tr("Setup incomplete. Use the same Windows account."), tr("Try again"), Act::AdminSetup(true)),
                    Setup::RemovalFailed => l.button(title, tr("Could not remove the helper. Try again."), tr("Remove"), Act::AdminSetup(false)),
                    Setup::Changing => l.note(tr("Waiting for Windows approval…")),
                    Setup::Checking => l.note(tr("Working…")),
                    Setup::Elevated => l.note(tr("Desktop Bar is already running as administrator.")),
                    Setup::Portable => l.note(tr("Install Desktop Bar to enable automatic startup.")),
                }
                if cfg.general.win_key && !st.key_setup.busy() && st.key_setup != Setup::Elevated {
                    let (sub, label, enable) = match st.admin_key {
                        Status::Off if auto => (tr("The helper is paused until the bar restarts."), tr("Start"), true),
                        Status::Off => (tr("Approve a Windows key helper for this session. Desktop Bar keeps normal permissions."), tr("Enable"), true),
                        Status::Waiting if auto => (tr("Working…"), tr("Cancel"), false),
                        Status::Waiting => (tr("Waiting for Windows approval…"), tr("Cancel"), false),
                        Status::Active => (tr("Windows key helper active until Desktop Bar exits."), tr("Turn off"), false),
                        Status::Failed => (tr("Helper unavailable. Approve with the same Windows account."), tr("Try again"), true),
                    };
                    l.button(tr("This session"), sub, label, Act::AdminKey(enable));
                }
            }
            l.section(tr("All shortcuts"));
            for (k, t) in [
                ("Win", tr("Start and search")),
                ("Win + 1…9", tr("Open or switch to an app on the bar")),
                ("Win + Shift + 1…9", tr("New window of that app")),
                ("Win + A", tr("Quick settings")),
                ("Win + N", tr("Notifications")),
                ("Win + B", tr("Apps in the background")),
                ("Win + V", tr("What you copied")),
                ("Win + Ctrl + V", tr("Sound")),
                ("Alt + Tab", tr("Switch windows")),
                ("Ctrl + ↵", tr("Open a result as administrator")),
                ("Esc", tr("Close")),
            ] {
                if (k == "Win + N" && !cfg.home.notifications) || (k == "Win + V" && !(cfg.feeds.clipboard && cfg.general.clips_key)) {
                    continue;
                }
                if let Some(q) = l.row(t, "", 190.0) {
                    let w = l.ui.p.measure(k, 12.5, 600) + 20.0;
                    let r = rect(q.right() - w, q.cy() - 13.0, w, 26.0);
                    l.ui.p.fill(r, 8.0, l.ui.c.track);
                    l.ui.center(k, r, 12.5, 600, l.ui.c.dim);
                }
            }
            l.note(tr("Windows may handle other shortcuts in administrator apps."));
        }
        Page::Ai => {
            l.section(tr("Where the numbers come from"));
            let detail = match (cfg.ai.t3, st.found.t3) {
                (true, Some(n)) => format!("{} {}", tr("Found:"), plural(n as u64, "account with limits", "accounts with limits")),
                _ => tr("Reads what it writes down on this PC").to_string(),
            };
            l.toggle("T3 Code", &detail, cfg.ai.t3, |c| c.ai.t3 ^= true);
            let (now, sub) = match (cfg.ai.claude, st.claude_ready) {
                (true, true) => (Claude::Code, tr("Connected: limits update while you use it")),
                (true, false) => (Claude::App, tr("Claude Code also tells when limits start over")),
                (false, _) => (Claude::Off, tr("Nothing is read")),
            };
            let ways = [(tr("Off"), Claude::Off), (tr("App"), Claude::App), ("Claude Code", Claude::Code)];
            l.choose("Claude", sub, &ways.into_iter().map(|(n, c)| (n.to_string(), now == c, Act::Claude(c))).collect::<Vec<_>>());
            l.note(tr("Connecting Claude Code replaces its status line until you disconnect or uninstall Desktop Bar."));
            l.toggle("Codex", tr("Reads what it writes down on this PC"), cfg.ai.codex, |c| c.ai.codex ^= true);
            for (i, s) in cfg.ai.sources.iter().enumerate() {
                let name = desktop_bar_platform::util::file_stem(s);
                let sub = match st.found.own.get(i) {
                    Some(0) => tr("No limits in there").to_string(),
                    Some(n) => plural(*n as u64, "account with limits", "accounts with limits"),
                    None => String::new(),
                };
                let gone = s.clone();
                l.button(&name, &sub, tr("Remove"), Act::Set(Rc::new(move |c| c.ai.sources.retain(|x| *x != gone))));
            }
            l.field(tr("Something else"), tr("Local JSON file"), Field::Limits, "C:\\…\\limits.json");
            l.button(tr("Example of such a file"), tr("Any program or script can write one"), tr("Copy"), Act::Copy(EXAMPLE.into()));
            if !st.accounts.is_empty() {
                l.section(tr("Accounts"));
                for (p, seat) in st.accounts.iter().zip(seats(&cfg.ai, &st.accounts)) {
                    let used = p.main(cfg.ai.number, utc(st)).map_or(String::new(), |w| limit(&cfg.ai, w.used));
                    let sub = if p.maker == p.name { used } else { format!("{}, {used}", p.maker) };
                    let to = |s: Seat| -> Change {
                        let id = p.id.clone();
                        Rc::new(move |c: &mut Config| {
                            c.ai.accounts.insert(id.clone(), s);
                        })
                    };
                    l.pick(&p.name, &sub, &[(tr("On the bar"), Seat::Bar), (tr("In the panel"), Seat::Panel), (tr("Hidden"), Seat::Hidden)].map(|(n, s)| (n, seat == s, to(s))));
                }
            }
            l.section(tr("On the bar"));
            l.pick(
                tr("How much to show"),
                tr("A click always shows everything"),
                picks!(cfg.ai.detail, ai.detail; tr("Only rings") => Detail::Rings, tr("Numbers") => Detail::Numbers, tr("Names too") => Detail::Names),
            );
            l.pick(tr("Numbers and rings show"), "", picks!(cfg.ai.count, ai.count; tr("What is left") => Count::Left, tr("What is used") => Count::Used));
            l.pick(tr("Which limit"), "", picks!(cfg.ai.number, ai.number; tr("The most used") => Number::Fullest, tr("Session") => Number::Session, tr("Week") => Number::Week));
            island_toggle(l, Island::Ai, tr("Show this island"));
            l.section(tr("Notifications"));
            l.toggle(tr("Tell me about my limits"), tr("When one is nearly used up, and when it is back"), cfg.ai.warn, |c| c.ai.warn ^= true);
        }
        Page::Clipboard => {
            clipboard(l);
            history_limits(l);
            if cfg.feeds.clipboard {
                l.toggle(tr("Stash"), tr("Remembers what you copied"), cfg.home.stash, |c| c.home.stash ^= true);
                l.toggle("Win+V", tr("What you copied, with pictures and a search"), cfg.general.clips_key, |c| c.general.clips_key ^= true);
                l.button(tr("What you copied"), "", tr("Open"), Act::Open(What::Clips));
            }
        }
        Page::Privacy => {
            clipboard(l);
            if cfg.feeds.clipboard {
                l.button(tr("Stash"), "Win+V", tr("Open settings"), Act::Open(What::Settings(Page::Clipboard)));
            }
            l.section(tr("What stays here"));
            l.note(tr("Settings, to-dos and calendar entries are saved on this PC."));
            let key = st.display_key(l.ui.ctx.monitor).to_owned();
            let on = cfg.screen_time();
            let detail = if on && !st.record_screen() { tr("Paused until a connected display shows Screen time") } else { tr("Records time spent in each app on this PC.") };
            l.switch(
                tr("Screen time"),
                detail,
                on,
                Act::Set(Rc::new(move |c| {
                    c.feeds.screen_time = !on;
                    if !on {
                        c.bar.set_island_on(&key, Island::ScreenTime, true);
                    }
                })),
            );
            l.toggle(tr("Show recent files"), "", cfg.search.recent, |c| c.search.recent ^= true);
            l.toggle(tr("Find files"), tr("Uses the index Windows already keeps"), cfg.search.files, |c| c.search.files ^= true);
            l.button(tr("Your data"), "", tr("Open folder"), Act::Url(desktop_bar_platform::util::data_dir().to_string_lossy().into_owned()));
            l.button(tr("AI limits"), "", tr("Open settings"), Act::Open(What::Settings(Page::Ai)));
            l.section(tr("Notifications"));
            notification_access(l);
            l.section(tr("What goes online"));
            updates(l);
        }
        Page::About => {
            l.section(desktop_bar_core::APP);
            updates(l);
            installation(l);
            l.section(desktop_bar_core::APP);
            l.note(tr("Free software under the GPL 3.0 licence. An independent project, not connected with Microsoft."));
            l.button(tr("Quit"), tr("The Windows taskbar comes back at once"), tr("Quit"), Act::Quit);
            l.section("GitHub");
            l.button(tr("Releases"), "", tr("Open"), Act::Url("https://github.com/k1ri2o/smooth-v2/releases".into()));
            l.button(tr("Source code"), "", tr("Open"), Act::Url("https://github.com/k1ri2o/smooth-v2".into()));
            l.button(tr("Report an issue"), "", tr("Open"), Act::Url("https://github.com/k1ri2o/smooth-v2/issues".into()));
        }
    }
}

/// Limits from a local JSON file, in the format of `usage::own`.
const EXAMPLE: &str = r#"{"name": "Budget", "windows": [{"label": "Tokens", "used": 40, "of": 200, "resets_at": "2027-02-01", "minutes": 43200}]}"#;

fn accent(l: &mut List) {
    let st = l.ui.st;
    let cur = st.cfg.look.accent.clone();
    let Some(q) = l.row(tr("Accent"), tr("Automatic follows the wallpaper"), 321.0) else { return };
    let c = l.ui.c;
    let choices = ["", "windows", "#7aa2f7", "#a78bfa", "#f472b6", "#fb7185", "#fb923c", "#facc15", "#4ade80", "#2dd4bf"];
    let mut x = q.right();
    for hex in choices.iter().rev() {
        let r = rect(x - 28.0, q.cy() - 13.0, 26.0, 26.0);
        x -= 31.0;
        let letter = match *hex {
            "" => "A",
            "windows" => "W",
            _ => "",
        };
        let own = st.look.accent.filter(|_| *hex == "windows").map(|c| desktop_bar_core::color::readable(desktop_bar_core::color::rgb(c)));
        let col = own.or(desktop_bar_core::color::Color::parse(hex)).unwrap_or(st.accent);
        l.ui.p.circle(r.cx(), r.cy(), 10.0, col);
        if !letter.is_empty() {
            l.ui.center(letter, r, 11.0, 600, desktop_bar_core::color::rgb(0x101014));
        }
        if *hex == cur {
            l.ui.p.ring(r.cx(), r.cy(), 12.6, 1.8, 1.0, c.text, c.text);
        }
        let v = hex.to_string();
        let name = match *hex {
            "" => tr("Automatic"),
            "windows" => tr("As in Windows"),
            _ => hex,
        };
        l.ui.spot(r, name, 13.0, Act::Set(Rc::new(move |c| c.look.accent = v.clone()))).role = Role::Radio(*hex == cur);
    }
}
