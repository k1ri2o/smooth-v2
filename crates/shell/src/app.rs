//! The program: one thread that waits, hears what happened, changes the state and repaints
//! what the change touched. Between events it sleeps.
use crate::icons::FACE;
use crate::jobs::{self, Link, Loader, Msg, StatsAsk};
use crate::overlay::{in_the_middle, panel_owner, Overlay, Panel, Scene, Shown, Side, Slot};
use crate::panel_leave::{Action as LeaveAction, Event as LeaveEvent, Guard as LeaveGuard};
use crate::state::*;
use crate::surface::{Place, Poke, LEAP};
use crate::views::topic;
use crate::win::{self, Call, Ev};
use desktop_bar_compose::{Bitmap, Gfx};
use desktop_bar_core::agents::{Agent, Phase};
use desktop_bar_core::color::{Color, Palette};
use desktop_bar_core::config::{Agents, Config, DiskShows, Edge, Glass, Hide, Island, MotionSpeed, MotionStyle, Seat, Theme};
use desktop_bar_core::edit::TextBox;
use desktop_bar_core::i18n::tr;
use desktop_bar_core::store::{self, KeptTimer};
use desktop_bar_core::tray_menu::{self, Foreground, MenuFocus};
use desktop_bar_core::usage::{self, Turn};
use desktop_bar_core::{rect, Rect};
use desktop_bar_motion::{Motion, Speed, Style};
use desktop_bar_platform as os;
use desktop_bar_platform::{audio, keys, media, net, notify, power, taskbar, tray, util, wins};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};
use windows::core::Result;
use windows::Win32::System::WinRT::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Things that happen at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    Minute,
    NotificationWatch,
    Second,
    Stats,
    /// Something the pill shows has run out.
    Pill,
    Windows,
    WindowDetails,
    InputLanguage,
    /// Is anything covering a screen?
    Look,
    LookAgain,
    Downloads,
    Bin,
    Batteries,
    BinDrag,
    Snipping,
    Cover,
    Strip,
    Tip,
    /// The pointer left a preview.
    Unhover,
    /// Optional delayed dismissal of a panel the user opened.
    PanelLeave,
    /// Nothing has come of what was started.
    Passing,
    LaunchRetry,
    /// Put what was chosen where the user was writing.
    Paste,
    /// The picture of a screenshot reaches the pill.
    Land,
    /// What is being dragged hangs straight again.
    Level,
    Reveal,
    FullscreenEdge,
    DesktopCheck,
    /// Is the window on the pointer still wanted there?
    Haul,
    /// Icons of what is being started hop again.
    Hop,
    Switcher,
    Apps,
    Files,
    Rescan,
    Updates,
    ApplyUpdate,
    Limits,
    Agents,
    Save,
    Restyle,
    Display,
    Trim,
    /// The second click of a double click on a tray icon did not come.
    TrayClick,
    /// Give a tray app time to take focus or finish exiting.
    TrayMenu,
}

/// Windows freezes the display while the capture surface is up. Keep the
/// previous bar state across both native windows and their staggered dismissal.
#[derive(Default)]
struct SnipHold {
    windows: Vec<isize>,
    settle: Option<Instant>,
}

impl SnipHold {
    fn active(&self) -> bool {
        !self.windows.is_empty() || self.settle.is_some()
    }

    fn begin(&mut self, h: isize) -> bool {
        if self.windows.contains(&h) {
            return false;
        }
        self.windows.push(h);
        self.settle = None;
        true
    }

    fn poll(&mut self, now: Instant, visible: impl Fn(isize) -> bool) -> Option<Instant> {
        self.windows.retain(|&h| visible(h));
        if !self.windows.is_empty() {
            return Some(now + Duration::from_millis(90));
        }
        let until = *self.settle.get_or_insert(now + Duration::from_millis(220));
        if now < until {
            return Some(until);
        }
        self.settle = None;
        None
    }
}

fn lower_snipping_toolbar(edge: Edge, trial: bool) -> bool {
    !trial && edge == Edge::Top
}

struct TrayMenu {
    window: isize,
    pid: u32,
    input: isize,
    focus: MenuFocus,
}

/// After this many failures the taskbar comes back while we keep trying.
const GIVE_BACK: u32 = 3;
/// A monitor can temporarily disappear during sleep or a DPI change. Keep
/// the working windows until the complete replacement is ready.
fn replace_screens<T>(current: &mut Vec<T>, new: impl Iterator<Item = Result<T>>) -> Result<()> {
    let ready = new.collect::<Result<Vec<_>>>()?;
    if ready.is_empty() {
        return Err(windows::Win32::Foundation::E_FAIL.into());
    }
    *current = ready;
    Ok(())
}

/// How long a login code is offered.
const CODE: Duration = Duration::from_secs(45);
/// What must be written to disk.
#[derive(Default)]
pub struct Unsaved {
    pub config: bool,
    pub todos: bool,
    pub own: bool,
    pub stash: bool,
    pub screen: bool,
}

/// Something is being started. Until its window comes, the keyboard stays where it was, and that may be
/// with us. Windows lets the new window have it only sometimes: not after the next key, and that is
/// already the release of Enter; and not if a program hands the work to a copy that is running, as browsers do.
struct Passing {
    /// Who had the keyboard at the start, and who gets it back if nothing comes.
    holder: isize,
    before: isize,
    /// The windows that were open then.
    known: Vec<isize>,
}

/// One explicit Show Desktop request. A queued Explorer command can leave a
/// fullscreen game covering the desktop on Windows 10. Never toggle twice.
struct DesktopCheck {
    window: isize,
    pid: u32,
    monitor: isize,
    front: isize,
    started: Instant,
}
impl DesktopCheck {
    fn still_blocking(&self, now: Instant, source: Option<isize>, pid: u32, front: isize, desktop_has_focus: bool) -> bool {
        now.duration_since(self.started) < Duration::from_secs(1) && source == Some(self.window) && self.pid == pid && (front == self.front || desktop_has_focus)
    }
}

pub struct Services {
    pub audio: Sender<audio::Cmd>,
    pub media: Sender<media::Cmd>,
    pub net: Sender<net::Cmd>,
    /// While something needs them.
    pub notes: Option<Sender<notify::Cmd>>,
    pub light: Sender<power::Cmd>,
    pub power: Sender<power::Pick>,
    pub stats: Sender<StatsAsk>,
    pub clips: Sender<u64>,
    pub loader: Loader,
    pub window_icons: Sender<Vec<crate::window_groups::Request>>,
}
impl Services {
    pub fn notes(&self, c: notify::Cmd) {
        if let Some(to) = &self.notes {
            let _ = to.send(c);
        }
    }
}

/// How it was started.
#[derive(Clone, Copy, Default)]
pub struct Run {
    /// Beside the Windows taskbar: no keys taken, nothing hidden.
    pub trial: bool,
    /// Never take the keyboard; for automatic checks.
    pub hands_off: bool,
    /// Only on these screens: the first is bit 0. None of them means whatever the settings say.
    pub screens: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum ExplorerChange {
    Wait,
    Check,
    Attach(taskbar::ExplorerId),
}

fn explorer_change(previous: Option<taskbar::ExplorerId>, primary: Option<taskbar::ExplorerId>) -> ExplorerChange {
    match primary {
        None => ExplorerChange::Wait,
        Some(id) if previous == Some(id) => ExplorerChange::Check,
        Some(id) => ExplorerChange::Attach(id),
    }
}

pub struct App {
    pub gfx: Rc<Gfx>,
    pub st: State,
    pub motion: Motion,
    pub run: Run,
    pub link: Link,
    rx: Receiver<Msg>,
    host: isize,
    pub to: Services,
    pub screens: Vec<Overlay>,
    pub shown: Shown,
    pub dirty: u32,
    timers: Vec<(Tick, Instant)>,
    trim_deferred: bool,
    last_reclaim: Option<Instant>,
    pub unsaved: Unsaved,
    lister: wins::Lister,
    walls: HashMap<isize, Rc<Bitmap>>,
    /// How full each limit was at the last look: account, limit, length.
    used_up: HashMap<(String, String, i64), f32>,
    /// When T3 Code last wrote something.
    agents_at: Option<(u64, std::time::SystemTime)>,
    // The pointer and the keyboard.
    pub hover: Option<(isize, Slot, Option<Place>)>,
    /// Where it is, on which input window.
    pub pointer: Option<(isize, f32, f32)>,
    /// Where the last event had it, on the desktop.
    pub last: (i32, i32),
    /// Cursor position when the switcher opened; hover selection waits until it moves.
    pub switch_cursor: Option<(i32, i32)>,
    /// Parts of a wheel step not used yet.
    pub turned: i32,
    pub grab: crate::input::Grab,
    pub focus_tray: bool,
    pub focus: Option<(isize, Slot, Place)>,
    /// What the place with the focus is called.
    pub focus_name: String,
    /// The last key pressed what has the focus, so the letter it makes is not for the field.
    pub key_used: bool,
    /// The panel was opened by pointing, so it leaves with the pointer and never takes the keyboard.
    pub soft: bool,
    panel_leave: LeaveGuard,
    /// Whose keyboard it was before a panel took it.
    pub before: isize,
    active: bool,
    tray_menu: Option<TrayMenu>,
    passing: Option<Passing>,
    // The world outside.
    /// The real primary taskbar we have handed off from, if it is ready.
    explorer: Option<taskbar::ExplorerId>,
    /// Screens covered by something that is full screen, and those where a window reaches the bar.
    pub covered: Vec<isize>,
    /// Windows 11 can reposition a background game on every AppBar change.
    /// Keep the last fullscreen HWND per display as a hint, never as proof.
    presentations: HashMap<isize, isize>,
    /// Hold the existing work area across a launcher's transient full-sized frame.
    strip_grace: HashMap<isize, Instant>,
    /// A display can briefly have no presentation while changing modes.
    /// Defer only Explorer registration, never input or desktop visibility.
    returning: HashMap<String, Instant>,
    alignment: crate::alignment::Alignment,
    desktop_alignment: HashMap<isize, crate::alignment::Alignment>,
    frame_edges: wins::FrameEdges,
    // A mode or settings change may leave a game offset by the previous strip.
    previous_strips: HashMap<String, (i32, Instant)>,
    game_display: Option<isize>,
    native_start: bool,
    pub admin_key: crate::admin_key::Control,
    launcher: Option<wins::Launcher>,
    desktop_check: Option<DesktopCheck>,
    /// Preserve a covered output across a brief mode switch or display rebuild.
    changing_displays: HashMap<String, Instant>,
    snip: SnipHold,
    reached: Vec<isize>,
    /// The screen where the pointer called the bar back.
    pub revealed: Option<isize>,
    pub game: bool,
    visible: bool,
    /// The player whose sound moves the bars.
    listening: Option<String>,
    used: Option<(String, i64)>,
    /// The last notification shown, and when.
    said: (String, Instant),
    banners: os::banners::Banners,
    notes_epoch: u64,
    /// How many times in a row the screens could not be set up.
    failed: u32,
    pub tray_click: Option<(usize, Instant)>,
    /// Apps being started, how many windows each had before, and how many hops are left.
    starting: Vec<(String, usize, u32)>,
    pub switch_order: crate::switch_order::SwitchOrder,
    pub switch_all: Vec<isize>,
    // What was copied; see `clips`.
    pub pasting: Option<crate::clips::Pasting>,
    pub flight: Option<crate::clips::Flight>,
    pub shots: desktop_bar_core::stash::ShotOffers,
    /// What Windows shows the volume in, and whether the pill does it instead.
    bubble: (isize, desktop_bar_core::bubble::Bubble),
    /// The last version of a screenshot that is being drawn on.
    pub sketch: Option<u64>,
    /// What is being dragged into another program.
    pub taking: Option<crate::clips::Taking>,
    /// Bring what is selected into view after the next painting.
    pub reveal: bool,
    apps_at: Option<Instant>,
    /// How long to wait before each further look at them, the next one last.
    apps_again: Vec<u64>,
    /// The pins the order of the apps was made for.
    pins_were: Vec<String>,
    quit: bool,
    welcome_pending: bool,
    clipboard_epoch: u64,
}

pub fn file(name: &str) -> PathBuf {
    util::data_dir().join(name)
}

fn bar_only(cfg: &Config, run: Run, ready: bool) -> bool {
    ready && !run.trial && !run.hands_off && cfg.home.notifications && cfg.alerts.in_pill && cfg.alerts.bar_only
}

fn power_source_changed(before: Option<power::Battery>, after: Option<power::Battery>) -> bool {
    before.map(|b| (b.plugged, b.saver)) != after.map(|b| (b.plugged, b.saver))
}

impl App {
    pub fn new(run: Run) -> Result<App> {
        let _ = std::fs::create_dir_all(util::data_dir());
        // Load the profile and graphics while recovery attaches. Never hide
        // Explorer or take shortcuts until both are ready.
        let recovery = (!run.trial).then(|| std::thread::Builder::new().name("recovery".into()).spawn(crate::guard::start)).transpose()?;
        let cfg = Config::load(&file("config.toml"));
        let look = util::system_look();
        desktop_bar_core::i18n::set_language(look.language);
        win::register()?;
        let host = win::host()?;
        let (link, rx) = Link::new(host);
        wins::warm_games(link.post(|()| Msg::Windows(wins::Change::Moved)));
        let gfx = Gfx::new()?;
        gfx.shared.set_family(&cfg.look.font);
        let mut st = State::new(cfg, look);
        if run.trial || run.hands_off {
            st.updates.status = crate::update::Status::Disabled;
        }
        st.todos = store::load(&file("todos.json"));
        st.own = store::load(&file("events.json"));
        let mut stash_error = false;
        if st.cfg.feeds.clipboard {
            match crate::private_store::load() {
                Ok(pins) => st.stash = pins,
                Err(_) => {
                    st.cfg.feeds.clipboard = false;
                    stash_error = true;
                }
            }
        }
        st.stash.set_limits(st.cfg.history, util::now());
        st.battery = power::battery();
        st.claude_ready = st.cfg.ai.claude && crate::install::claude_ready();
        let to = Services {
            audio: audio::start(link.post(Msg::Sound)),
            media: media::start(st.cfg.home.media, link.post(Msg::Track), link.post(Msg::Players)),
            net: net::start(link.post(Msg::Net)),
            notes: None,
            light: power::brightness(link.post(Msg::Screens)),
            power: power::schemes(link.post(Msg::Schemes)),
            stats: jobs::stats(&link),
            clips: jobs::clips(&link),
            loader: Loader::new(&link),
            window_icons: crate::window_groups::reader(&link),
        };
        let mut a = App {
            gfx,
            st,
            motion: Motion::default(),
            run,
            link,
            rx,
            host,
            to,
            screens: vec![],
            shown: Shown::default(),
            dirty: topic::ALL,
            timers: vec![],
            trim_deferred: false,
            last_reclaim: None,
            unsaved: Unsaved::default(),
            lister: wins::Lister::default(),
            walls: HashMap::new(),
            used_up: HashMap::new(),
            agents_at: None,
            hover: None,
            pointer: None,
            last: (-1, -1),
            switch_cursor: None,
            key_used: false,
            turned: 0,
            grab: crate::input::Grab::None,
            focus_tray: false,
            focus: None,
            focus_name: String::new(),
            soft: false,
            panel_leave: LeaveGuard::default(),
            before: 0,
            passing: None,
            active: false,
            tray_menu: None,
            explorer: None,
            covered: vec![],
            presentations: HashMap::new(),
            strip_grace: HashMap::new(),
            returning: HashMap::new(),
            alignment: Default::default(),
            desktop_alignment: Default::default(),
            frame_edges: Default::default(),
            previous_strips: Default::default(),
            game_display: None,
            native_start: false,
            admin_key: Default::default(),
            launcher: None,
            desktop_check: None,
            changing_displays: Default::default(),
            snip: SnipHold::default(),
            reached: vec![],
            revealed: None,
            game: false,
            visible: true,
            listening: None,
            used: None,
            said: (String::new(), Instant::now()),
            banners: Default::default(),
            notes_epoch: 0,
            failed: 0,
            tray_click: None,
            starting: vec![],
            switch_order: Default::default(),
            switch_all: vec![],
            pasting: None,
            flight: None,
            shots: Default::default(),
            bubble: Default::default(),
            sketch: None,
            taking: None,
            reveal: false,
            apps_at: None,
            apps_again: vec![],
            pins_were: vec![],
            quit: false,
            welcome_pending: false,
            clipboard_epoch: 0,
        };
        a.tidy();
        a.look();
        a.windows();
        a.build()?;
        if let Some(recovery) = recovery {
            recovery.join().map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))??;
        }
        // take_over reserves space after asking Explorer to hide its bar. Reserving it
        // in build would queue a strip helper per screen ahead of that request.
        a.sync_readers();
        if !run.trial && !run.hands_off {
            wins::FrameEdges::recover();
            os::banners::restore();
        }
        if a.st.cfg.reads_notifications() {
            a.connect_notes();
        }
        // An application can already be fullscreen when we start. Never announce
        // a smaller work area to it before the first visibility check.
        a.look_around();
        a.take_over();
        // Everything else arrives while the bar is already there.
        wins::watch(a.link.post(Msg::Windows));
        if !run.trial && !run.hands_off {
            a.launcher = wins::Launcher::connect(a.link.post(Msg::Windows)).ok();
            a.sync_native_start();
            a.change_key_setup(None);
        }
        os::privacy::watch(a.link.post(Msg::InUse));
        os::apps::watch(a.link.post(|()| Msg::AppsChanged));
        a.refresh_apps();
        a.wallpaper();
        a.power();
        let now = Instant::now();
        a.after(Tick::Trim, 12_000);
        for t in [Tick::Minute, Tick::Limits, Tick::Agents, Tick::Look] {
            a.at(t, now);
        }
        if a.st.cfg.general.auto_update && !run.trial && !run.hands_off {
            a.after(Tick::Updates, 15_000);
        }
        a.arrived();
        if !run.trial && !run.hands_off {
            a.st.updates.resume();
            if a.st.updates.interrupted.is_some() {
                a.say(tr("Automatic updates"), tr("The last update did not finish. Check for updates in About."));
            }
        }
        if stash_error {
            a.say(tr("Stash"), tr("That did not work"));
        }
        // The initial Look tick runs after the first surface is ready.
        a.welcome_pending = !a.st.cfg.general.welcomed && !run.hands_off;
        Ok(a)
    }

    // Time.

    /// Do this at `when`; an earlier appointment is kept.
    pub fn at(&mut self, t: Tick, when: Instant) {
        match self.timers.iter_mut().find(|x| x.0 == t) {
            Some(x) => x.1 = x.1.min(when),
            None => self.timers.push((t, when)),
        }
    }
    pub fn after(&mut self, t: Tick, ms: u64) {
        self.at(t, Instant::now() + Duration::from_millis(ms));
    }
    /// Do this `ms` from now, however often it was asked for before.
    pub fn later(&mut self, t: Tick, ms: u64) {
        self.cancel(t);
        self.after(t, ms);
    }
    pub fn cancel(&mut self, t: Tick) {
        self.timers.retain(|x| x.0 != t);
    }
    pub fn waiting(&self, t: Tick) -> bool {
        self.timers.iter().any(|x| x.0 == t)
    }

    pub fn main_loop(&mut self) {
        while !self.quit {
            let next = self.settle();
            // The compositor sends what was changed from inside `GetMessageW`. Waiting in any
            // other way, however similar, leaves its changes lying around until something else happens.
            unsafe {
                let mut m = MSG::default();
                let due = next.is_some_and(|t| t <= Instant::now());
                if !due {
                    let ms = next.map_or(60_000, |t| t.saturating_duration_since(Instant::now()).as_millis().min(60_000) as u32 + 1);
                    SetTimer(Some(util::hwnd(self.host)), 1, ms, None);
                    if !GetMessageW(&mut m, None, 0, 0).as_bool() {
                        self.quit = true;
                    }
                    // Without this the key that wakes us up types nothing.
                    let _ = TranslateMessage(&m);
                    DispatchMessageW(&m);
                }
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    if m.message == WM_QUIT {
                        self.quit = true;
                    }
                    let _ = TranslateMessage(&m);
                    DispatchMessageW(&m);
                }
            }
            while let Some(e) = win::next() {
                self.event(e);
            }
            self.link.awake();
            while let Ok(m) = self.rx.try_recv() {
                self.message(m);
            }
            let now = Instant::now();
            let due: Vec<Tick> = self.timers.iter().filter(|t| t.1 <= now).map(|t| t.0).collect();
            for t in due {
                self.cancel(t);
                self.tick(t);
            }
        }
        self.leave();
    }

    /// Repaint what changed and find out when something happens next.
    fn settle(&mut self) -> Option<Instant> {
        if self.dirty != 0 {
            self.aside();
            let dirty = std::mem::take(&mut self.dirty);
            self.refresh(dirty);
        }
        let now = Instant::now();
        // Wait for an actual state transition, without polling a game,
        // active screenshot or drag. Give the closing animation time to end.
        if self.trim_deferred && !self.trim_blocked() {
            self.trim_deferred = false;
            self.later(Tick::Trim, 5000);
        }
        let mut next = None::<Instant>;
        for s in &mut self.screens {
            if let Some(t) = s.tick(now, &self.st) {
                next = Some(next.map_or(t, |n| n.min(t)));
            }
        }
        self.timers.iter().map(|t| t.1).chain(next).min()
    }

    fn refresh(&mut self, mut dirty: u32) {
        if dirty & (topic::APPS | topic::NOTES | topic::TRAY) != 0 && self.st.refresh_badges() {
            dirty |= topic::APPS;
        }
        let mut failed = false;
        for s in &mut self.screens {
            failed |= s.present(&self.st, self.motion, &self.shown, dirty).is_err();
        }
        // The graphics device can be taken away at any time: a driver update, a crash, sleep.
        if failed && self.gfx.recover() {
            for s in &mut self.screens {
                s.recover_thumbs();
            }
            self.restyle();
            for s in &mut self.screens {
                let _ = s.present(&self.st, self.motion, &self.shown, topic::ALL);
            }
        }
        let replacing = !self.run.trial && self.st.cfg.general.replace_taskbar && self.explorer.is_some();
        crate::minimize::publish(self.host, &self.st, &self.screens, replacing);
        let wanted: Vec<String> = self.st.wanted.borrow_mut().drain().collect();
        self.take_off();
        if std::mem::take(&mut self.reveal) {
            if let Some((n, slot)) = self.front() {
                let _ = self.screens[n].with(&self.st, self.motion, slot, |cx, s| {
                    let what = s.what.clone();
                    s.page.reveal(cx, &what)
                });
            }
        }
        if !wanted.is_empty() {
            self.thin_out();
        }
        for k in wanted {
            // Remember that it is on its way, or it would be asked for with every repaint.
            if self.st.icons.borrow_mut().insert(k.clone(), None).is_none() {
                let window = self.st.tasks.iter().find(|t| t.id == k).and_then(|t| t.windows.first().copied());
                self.to.loader.load(k, window);
            }
        }
        self.check_focus();
        self.demand();
        crate::uia::publish(self);
    }

    /// Start and stop whatever costs something, depending on what is on show.
    fn demand(&mut self) {
        let widget = match self.shown.panel.as_ref().map(|p| &p.what) {
            Some(What::Widget(i)) => Some(*i),
            _ => None,
        };
        let measured = |i: &Island| matches!(i, Island::Memory | Island::Cpu | Island::Disk | Island::Network);
        let stats = widget.is_some_and(|i| measured(&i)) || self.visible && self.screens.iter().any(|s| s.side == Side::Here && self.st.order_on(s.m.id).iter().any(measured));
        if stats && !self.waiting(Tick::Stats) {
            // Real numbers as soon as possible: the processor's load needs two looks.
            self.after(
                Tick::Stats,
                if self.st.cpu.len() < 2 {
                    250
                } else if widget.is_some() {
                    1000
                } else {
                    2000
                },
            );
        } else if !stats {
            self.cancel(Tick::Stats);
        }
        // The second hand: a running timer, or a song that is being looked at.
        let home = self.shown.panel.as_ref().is_some_and(|p| p.what == What::Home);
        let playing = self.st.track.as_ref().is_some_and(|t| t.playing);
        let running = self.st.timer.as_ref().filter(|t| t.paused.is_none()).map(|t| t.left());
        if let Some(left) = running {
            let ms = left.subsec_millis() as u64 + 2;
            self.after(Tick::Second, if ms > 990 || left.is_zero() { 1 } else { ms });
        } else if home && playing {
            self.after(Tick::Second, 1000);
        }
        // When does what the pill shows run out?
        let now = Instant::now();
        let ends = [self.st.volume_until, self.st.copy_until, self.st.toast.as_ref().map(|t| t.until), self.st.code.as_ref().map(|c| c.until), self.st.shot.map(|s| s.until)];
        if let Some(t) = ends.into_iter().flatten().filter(|t| *t > now).min() {
            self.cancel(Tick::Pill);
            self.at(Tick::Pill, t);
        }
        let dance = self.st.cfg.home.spectrum && self.visible && playing && !self.motion.reduced && self.screens.iter().any(|s| !self.covered.contains(&s.m.id) && s.has_wave());
        let player = self.st.track.as_ref().filter(|_| dance).map(|t| t.app.clone());
        if player != self.listening {
            self.listening = player.clone();
            if let Some(app) = player {
                audio::listen(app, self.link.post(Msg::Levels));
            } else {
                audio::stop_listening();
                self.st.levels = [0.0; os::audio::BANDS];
                let time = if self.motion.reduced { Duration::from_millis(1) } else { Duration::from_millis(250) };
                for s in &self.screens {
                    s.levels(&[0.0; audio::BANDS], time);
                }
            }
        }
    }

    fn trim_blocked(&self) -> bool {
        self.shown.panel.is_some()
            || self.shown.menu.is_some()
            || self.shown.picker.is_some()
            || self.shown.held.is_some()
            || self.shown.cargo.is_some()
            || self.taking.is_some()
            || self.st.bin.dragging()
            || self.st.bin.busy
            || self.snip.active()
            || self.st.shot.is_some()
            || self.game
            || !self.covered.is_empty()
    }

    fn trim_idle(&mut self) {
        self.trim_deferred = self.trim_blocked();
        if self.trim_deferred {
            return;
        }
        self.thin_out();
        for screen in &mut self.screens {
            screen.trim_inactive();
        }
        self.gfx.trim();
        util::give_back();

        let now = Instant::now();
        if let Some(at) = reclaim_at(now, self.last_reclaim, util::private_resident()) {
            if at > now {
                // One outstanding request at most. Recheck both pressure and
                // foreground activity when the cooldown expires.
                self.at(Tick::Trim, at);
            } else if util::release_idle_pages() {
                self.last_reclaim = Some(now);
            }
        }
    }

    fn tick(&mut self, t: Tick) {
        match t {
            Tick::NotificationWatch => {
                if self.st.cfg.reads_notifications() {
                    self.st.notes_ready = false;
                    self.banners.update(false);
                    self.dirty |= topic::NOTES;
                    self.connect_notes();
                }
            }
            Tick::Minute => {
                if self.st.cfg.feeds.clipboard {
                    let n = self.st.stash.items.len();
                    let gone = self.st.stash.expire(util::now());
                    if self.st.stash.items.len() != n {
                        self.forget_pictures(gone);
                    }
                    crate::private_store::clean_exports();
                }
                self.st.now = util::local_now();
                self.dirty |= topic::CLOCK | topic::AGENDA;
                self.power();
                self.screen_time();
                self.after(Tick::Minute, (60 - self.st.now.rem_euclid(60)) as u64 * 1000 + 20);
            }
            Tick::Second => {
                if self.st.timer.as_ref().is_some_and(|t| t.paused.is_none() && t.left().is_zero()) {
                    self.timer_done();
                }
                self.dirty |= topic::TIMER | if self.shown.panel.as_ref().is_some_and(|p| p.what == What::Home) { topic::MEDIA } else { 0 };
            }
            Tick::Stats => {
                let widget = match self.shown.panel.as_ref().map(|p| &p.what) {
                    Some(What::Widget(i)) => Some(*i),
                    _ => None,
                };
                let disk_bar = self.visible && self.screens.iter().any(|s| s.side == Side::Here && self.st.order_on(s.m.id).contains(&Island::Disk));
                let ask = StatsAsk {
                    disks: widget == Some(Island::Disk) || disk_bar,
                    disk_activity: widget == Some(Island::Disk) || disk_bar && self.st.cfg.bar.disk == DiskShows::Activity,
                    top: match widget {
                        Some(Island::Memory) => Some(true),
                        Some(Island::Cpu) => Some(false),
                        _ => None,
                    },
                };
                let _ = self.to.stats.send(ask);
            }
            Tick::Pill => {
                let now = Instant::now();
                if self.st.copy_until.is_some_and(|t| t <= now) {
                    self.st.copy_until = None;
                }
                if self.st.toast.as_ref().is_some_and(|t| t.until <= now) {
                    self.st.toast = None;
                }
                if self.st.code.as_ref().is_some_and(|c| c.until <= now) {
                    self.st.code = None;
                    if self.soft && self.panel() == Some(&What::Code) {
                        self.close(false);
                    }
                }
                self.shot_expires();
                self.dirty |= topic::PILL | topic::NOTES;
            }
            Tick::Paste => self.go_on_pasting(),
            Tick::Land => self.land(),
            Tick::Level => self.level(),
            Tick::Windows | Tick::WindowDetails => {
                self.windows();
                self.look_around();
            }
            Tick::LaunchRetry => {
                if self.passing.is_some() {
                    self.after(Tick::Windows, 0);
                }
            }
            Tick::Passing => {
                if let Some(p) = self.passing.take() {
                    let ours = self.screens.iter().any(|s| s.input == p.holder);
                    if ours && wins::foreground() == p.holder && self.shown.panel.is_none() && wins::exists(p.before) {
                        wins::activate(p.before);
                    }
                }
            }
            Tick::Haul => self.haul(),
            Tick::Snipping => {
                if let Some(next) = self.snip.poll(Instant::now(), os::snipping::visible) {
                    self.at(Tick::Snipping, next);
                } else {
                    self.windows();
                    self.look_around();
                }
            }
            Tick::LookAgain => self.look_around(),
            Tick::Look => {
                self.look_around();
                self.after(Tick::Look, 2000);
            }
            Tick::Strip => self.check_strips(),
            Tick::Cover => self.cover_explorer(),
            Tick::Tip => self.show_tip(),
            Tick::Unhover => {
                if self.soft {
                    self.close(false);
                }
            }
            Tick::PanelLeave => self.check_panel_leave(LeaveEvent::Deadline),
            Tick::FullscreenEdge => self.poll_fullscreen_edge(),
            Tick::DesktopCheck => self.check_desktop(),
            Tick::Reveal if self.snip.active() => (),
            Tick::Reveal => {
                if let Some(s) = self.screens.iter().find(|s| s.side != Side::Here && !self.covered.contains(&s.m.id) && self.at_edge(s)) {
                    self.revealed = Some(s.m.id);
                    self.look_around();
                }
            }
            Tick::Hop => self.hop(),
            Tick::Switcher => self.open_switcher(),
            Tick::Apps => {
                self.apps_at = None;
                self.refresh_apps();
                if let Some(ms) = self.apps_again.pop() {
                    self.after(Tick::Apps, ms);
                }
            }
            Tick::Files => {
                let q = self.st.draft(Field::Search).trim().to_string();
                if self.panel() == Some(&What::Start) && self.st.cfg.search.files && q.chars().count() >= 2 {
                    jobs::files(&self.link, q);
                }
            }
            Tick::Downloads => self.refresh_downloads(),
            Tick::InputLanguage => self.input_language(),
            Tick::Bin => self.refresh_bin(),
            Tick::Batteries => self.refresh_batteries(),
            Tick::BinDrag => self.bin_pointer(),
            Tick::Rescan => {
                let cmd = match self.panel() {
                    Some(What::Quick(Quick::Wifi)) => net::Cmd::Scan,
                    Some(What::Quick(Quick::Bluetooth)) => net::Cmd::Devices,
                    _ => return,
                };
                let _ = self.to.net.send(cmd);
                self.after(Tick::Rescan, 10_000);
            }
            Tick::Updates => {
                if !self.run.trial && !self.run.hands_off && self.st.cfg.general.auto_update && self.st.updates.ready().is_none() && !self.st.updates.installing() {
                    self.check_updates();
                }
            }
            Tick::ApplyUpdate => self.apply_update(),
            Tick::Limits if !self.st.cfg.ai.enabled() => (),
            Tick::Limits => {
                jobs::limits(&self.link, &self.st.cfg.ai);
                self.after(Tick::Limits, if self.st.uses(Island::Ai) { 60_000 } else { 600_000 });
            }
            Tick::Agents if self.st.cfg.alerts.agents != Agents::Off => {
                let now = desktop_bar_platform::agents::root().and_then(|r| desktop_bar_platform::agents::stamp(&r));
                if now != self.agents_at {
                    self.agents_at = now;
                    jobs::agents(&self.link);
                }
                self.after(Tick::Agents, 2000);
            }
            Tick::Agents => {
                (self.agents_at, self.st.agents) = (None, None);
                self.dirty |= topic::APPS | topic::PILL;
            }
            Tick::Save => self.save(),
            Tick::Restyle => self.restyle(),
            Tick::Display => self.rebuild(),
            Tick::Trim => self.trim_idle(),
            Tick::TrayClick => {
                self.tray_click = None;
                let ours = self.screens.iter().any(|s| s.input == wins::foreground());
                if !ours && !self.soft && self.tray_menu.is_none() && self.panel().is_some_and(|p| matches!(p, What::Quick(_))) {
                    self.close(false);
                }
            }
            Tick::TrayMenu => self.tray_foreground(true),
        }
    }

    // What the system says.

    fn event(&mut self, e: Ev) {
        match e {
            Ev::Active(h, on) => {
                if !self.screens.iter().any(|s| s.input == h) {
                    return;
                }
                self.active = on;
                if self.tray_menu.is_some() {
                    self.tray_foreground(false);
                    return;
                }
                // The first click on an icon may bring its program forward; the second one still needs the icon.
                if !on && self.tray_click.is_some() {
                    return;
                }
                // Clicking anywhere else closes what is open. If it is on another screen, the keyboard has only gone there.
                let here = |p: &Option<Panel>| p.as_ref().is_some_and(|p| self.screen(p.monitor).is_none_or(|s| s.input == h));
                // What is in the middle of the screen is a window of its own, and stays next to the others.
                if !on && !self.soft && here(&self.shown.panel) && !self.panel().is_some_and(in_the_middle) {
                    self.close(false);
                } else if !on {
                    if here(&self.shown.menu) {
                        self.close_menu();
                    }
                    if matches!(self.panel(), Some(What::Settings(_) | What::Welcome(_))) {
                        // What is typed now goes elsewhere.
                        self.set_field(None);
                    }
                }
            }
            Ev::Shell(code, h) => self.shell(code, h),
            Ev::Clipboard => {
                if self.st.cfg.feeds.clipboard {
                    let _ = self.to.clips.send(self.clipboard_epoch);
                }
            }
            Ev::Settings(what) => {
                if what == windows::Win32::UI::WindowsAndMessaging::SPI_SETWORKAREA.0 {
                    self.check_strips();
                    if self.reserves_space() {
                        self.after(Tick::Look, 40);
                    }
                }
                // SPI_SETDESKWALLPAPER
                if what == 0x14 {
                    self.wallpaper();
                }
                let look = util::system_look();
                if look != self.st.look {
                    self.st.look = look;
                    self.look();
                    self.restyle();
                    self.wallpaper();
                }
                self.after(Tick::Display, 400);
            }
            Ev::Display => {
                self.hold_displays();
                self.after(Tick::Look, 0);
                self.after(Tick::Display, 60);
                self.later(Tick::LookAgain, 180);
            }
            Ev::Resumed => {
                self.after(Tick::Display, 800);
                self.after(Tick::Minute, 0);
                let _ = self.to.net.send(net::Cmd::Refresh);
                self.power();
                self.refresh_power();
            }
            Ev::Visible(on) => {
                self.screen_time();
                if on && !self.visible {
                    self.after(Tick::Display, 400);
                }
                self.visible = on;
                self.dirty |= topic::CLOCK;
            }
            Ev::Power => {
                if self.power() {
                    self.refresh_power();
                }
            }
            // TaskbarCreated reaches the host and every overlay. Coalesce them.
            Ev::Explorer => self.after(Tick::Cover, 0),
            Ev::Strip => self.check_strips(),
            Ev::Ending => {
                self.screen_time();
                self.save();
            }
            Ev::Call(Call::Quit) => self.quit(),
            Ev::Call(Call::Show) => self.open(What::Settings(Page::General), None, None),
            Ev::Drop(h, files, text) => {
                self.finish_drag(None);
                self.dropped(h, files, text)
            }
            Ev::BinDrop(h, x, y, files) => self.bin_drop(h, x, y, files),
            Ev::Drag(h, at) => self.dragged(h, at),
            Ev::DragRejected => self.finish_drag(None),
            Ev::Ask(h, n, a) => self.asked(h, n, a),
            e => self.input(e),
        }
    }

    fn snipping(&mut self, h: isize) {
        if self.snip.begin(h) {
            self.sketch = None;
            self.cancel(Tick::Reveal);
            self.cancel(Tick::FullscreenEdge);
            for s in &mut self.screens {
                s.hide_bubble();
                if !s.reveal.open() {
                    s.reveal.clear();
                    s.sync_reveal(&self.st, self.motion);
                }
            }
            self.after(Tick::Snipping, 90);
            if lower_snipping_toolbar(self.st.cfg.bar.edge, self.run.trial) {
                os::snipping::lower_toolbar(h, self.screens.iter().map(|s| s.m.clone()).collect());
            }
        }
    }

    fn shell(&mut self, code: u32, h: isize) {
        const CREATED: u32 = 1;
        const ACTIVATED: [u32; 2] = [4, 0x8004];
        const FLASH: u32 = 0x8006;
        if code == CREATED && self.reserves_space() && !self.run.hands_off && !self.st.wins.iter().any(|w| w.hwnd == h) {
            wins::fit_new_maximized(h, &self.st.cfg.games.exes, |monitor| {
                self.screen(monitor).filter(|s| s.reserved() && !self.covered.contains(&monitor)).map(|s| edge_offset(self.st.cfg.bar.edge, s.strip_height()))
            });
        }
        if code == FLASH && self.pass_to(h) {
            return;
        }
        if code == FLASH {
            if h != self.st.active && self.st.attention.insert(h) {
                if self.st.cfg.alerts.badges {
                    // Some apps change their unread title at the same time as flashing.
                    self.after(Tick::Windows, 40);
                }
                self.dirty |= topic::APPS;
                if let Some(id) = self.st.owner.get(&h).cloned() {
                    self.poke(&id, Poke::Hop(LEAP));
                }
            }
            return;
        }
        if ACTIVATED.contains(&code) {
            if os::snipping::overlay(h) {
                self.snipping(h);
                return;
            }
            if self.snip.active() {
                return;
            }
            self.activated();
            // Do not raise a topmost input window over an app that just took the display.
            self.look_around();
            for s in &self.screens {
                // A tray app's own popup must be free to appear over Quick settings.
                if !self.tray_menu.as_ref().is_some_and(|menu| menu.input == s.input) {
                    s.raise();
                }
            }
        }
        self.window_change(code == CREATED || ACTIVATED.contains(&code));
    }

    fn window_change(&mut self, appeared: bool) {
        if appeared && self.passing.is_some() {
            // A cold launch should not wait for the normal list debounce to
            // get focus. Keep a second check for windows with no title yet.
            self.after(Tick::Windows, 0);
            self.after(Tick::LaunchRetry, 40);
        } else {
            self.after(Tick::Windows, 40);
        }
    }

    /// An explicit selection supersedes a pending launch.
    pub fn cancel_launch_focus(&mut self) {
        self.passing = None;
        self.cancel(Tick::Passing);
    }
    /// Something is about to be started: its window is to have the keyboard.
    pub fn expect(&mut self) {
        let known = self.st.wins.iter().filter(|w| !w.minimized).map(|w| w.hwnd).collect();
        let holder = wins::foreground();
        self.passing = Some(Passing { holder, before: self.before, known });
        // Started from the bar, the keyboard is with another program, where somebody may go on typing.
        let ours = self.screens.iter().any(|s| s.input == holder);
        self.later(Tick::Passing, if ours { 15_000 } else { 5000 });
        wins::let_forward();
    }
    /// This is the window that was started, or one that wants to come forward and may not.
    fn pass_to(&mut self, h: isize) -> bool {
        let Some(p) = self.passing.take() else { return false };
        self.cancel(Tick::Passing);
        // Somebody else has the keyboard by now, most likely the right one.
        let still = wins::foreground() == p.holder && h != p.holder;
        if still {
            wins::activate(h);
        }
        still
    }
    /// Let the icon of an app feel something, wherever it can be seen.
    pub fn poke(&mut self, id: &str, p: Poke) {
        for s in self.screens.iter_mut().filter(|s| s.side == Side::Here) {
            let _ = s.with(&self.st, self.motion, Slot::Bar(Island::Apps), |cx, s| s.page.poke(cx, id, p));
        }
    }
    /// The icon hops until the app has a new window, or it takes too long.
    pub fn starts(&mut self, id: &str) {
        let had = self.open_windows(id);
        self.starting.retain(|s| s.0 != id);
        // An app that is open already may only come to the front.
        self.starting.push((id.into(), had, if had > 0 { 2 } else { 8 }));
        self.later(Tick::Hop, 0);
    }
    fn open_windows(&self, id: &str) -> usize {
        self.st.tasks.iter().find(|t| t.id == id).map_or(0, |t| t.windows.len())
    }
    fn hop(&mut self) {
        let mut list = std::mem::take(&mut self.starting);
        list.retain_mut(|(id, had, left)| {
            let on = *left > 0 && self.open_windows(id) <= *had;
            if on {
                *left -= 1;
                self.poke(id, Poke::Hop(LEAP));
            }
            on
        });
        self.starting = list;
        let time = self.motion.hop();
        if !self.starting.is_empty() && !time.is_zero() {
            self.after(Tick::Hop, time.as_millis() as u64 + 40);
        }
    }
    /// Another window came to the front.
    fn activated(&mut self) {
        let front = wins::foreground();
        if os::snipping::overlay(front) {
            self.snipping(front);
            return;
        }
        if self.snip.active() {
            return;
        }
        let h = wins::root_owner(front);
        self.note_switch_active(front, h);
        if self.screens.iter().any(|s| s.input == h) || h == 0 {
            return;
        }
        if self.st.active != h {
            self.screen_time();
            self.st.active = h;
            self.st.attention.remove(&h);
            if let Some(id) = self.st.owner.get(&h) {
                self.st.badges.acknowledge(id);
            }
            self.dirty |= topic::APPS;
        }
        if let Some((id, _)) = &mut self.used {
            *id = self.st.owner.get(&h).cloned().unwrap_or_default();
        }
    }

    pub fn message(&mut self, m: Msg) {
        let st = &mut self.st;
        match m {
            Msg::Key(k) => self.key(k),
            Msg::AdminKey(id, notice) => self.admin_key_notice(id, notice),
            Msg::AdminSetup(setup, start) => self.key_setup_done(setup, start),
            Msg::Players(_) | Msg::Track(_) if !st.cfg.home.media => (),
            Msg::Players(players) => {
                st.players = players;
                self.dirty |= topic::PLAYERS;
            }
            Msg::Track(t) => {
                let new = t.as_ref().and_then(|t| t.cover.clone());
                match new {
                    Some(p) => {
                        if !st.cover.as_ref().is_some_and(|c| std::sync::Arc::ptr_eq(&c.0, &p)) {
                            let tint = desktop_bar_core::color::accent(&p.rgba());
                            st.cover = Some((p.clone(), Bitmap::new(p.w, p.h, p.bgra.clone()), tint));
                        }
                    }
                    None => st.cover = None,
                }
                st.track = t;
                self.dirty |= topic::MEDIA;
            }
            Msg::Levels(v) => {
                let playing = st.track.as_ref().is_some_and(|t| t.playing);
                let Some(v) = active_levels(self.listening.is_some(), playing, v) else { return };
                st.levels = v;
                let flat = v == [0.0; os::audio::BANDS];
                for s in self.screens.iter().filter(|s| flat || s.has_wave()) {
                    s.levels(&v, Duration::from_millis(37));
                }
            }
            Msg::Sound(s) => {
                // While a slider is being dragged it knows better.
                let mine = matches!(&self.grab, crate::input::Grab::Slide(Slide::Volume | Slide::App(_), ..));
                if !mine && st.sound != s {
                    let turned = st.sound.device == s.device && (st.sound.volume, st.sound.muted) != (s.volume, s.muted);
                    st.sound = s;
                    self.dirty |= topic::SOUND;
                    if turned && self.bubble.1.volume(Instant::now()) {
                        self.instead_of_bubble();
                    }
                }
            }
            Msg::Net(n) => {
                if st.net != n {
                    st.net = n;
                    self.dirty |= topic::NET;
                }
            }
            Msg::Screens(v) => {
                if !matches!(&self.grab, crate::input::Grab::Slide(Slide::Brightness(_), ..)) {
                    st.screens = v;
                    self.dirty |= topic::SOUND;
                }
            }
            Msg::Schemes((mode, plans)) => {
                if (st.mode, &st.plans) != (mode, &plans) {
                    (st.mode, st.plans) = (mode, plans);
                    self.dirty |= topic::POWER;
                }
            }
            Msg::InUse(v) => {
                st.in_use = v;
                self.dirty |= topic::PRIVACY;
            }
            Msg::Notes(epoch, _) if !st.cfg.reads_notifications() || epoch != self.notes_epoch => (),
            Msg::Notes(_, e) => self.notes(e),
            Msg::Tray(e) => self.tray(e),
            Msg::Windows(wins::Change::OleCapture(h, on)) => self.bin_capture(h, on),
            Msg::Windows(wins::Change::Snipping(h)) => self.snipping(h),
            Msg::Windows(wins::Change::List) => self.after(Tick::Windows, 40),
            Msg::Windows(wins::Change::Launcher) => {
                self.sync_native_start();
            }
            Msg::Windows(wins::Change::Foreground) => {
                self.sync_native_start();
                self.tray_foreground(false);
                // A mode transition may not cause a task list change.
                self.after(Tick::Look, 0);
                self.later(Tick::LookAgain, 85);
                // Win+D can change the stacking order without minimizing a single window.
                self.window_change(true);
            }
            Msg::Windows(wins::Change::Moved) => {
                self.after(Tick::Look, 16);
                // Location events are throttled. Read the final rectangle too.
                self.later(Tick::LookAgain, 85);
            }
            Msg::Windows(wins::Change::Hidden(h)) => {
                if self.st.wins.iter().any(|w| w.hwnd == h) {
                    self.after(Tick::Windows, 0);
                }
            }
            Msg::Windows(wins::Change::Bubble(h)) => {
                self.bubble.0 = h;
                if self.bubble.1.window(Instant::now()) {
                    self.instead_of_bubble();
                }
            }
            Msg::Windows(wins::Change::Taskbar) => {
                if !self.run.trial && st.cfg.general.replace_taskbar && !self.screens.is_empty() {
                    if self.explorer.is_some() {
                        taskbar::cover();
                        self.after(Tick::Cover, 300);
                    } else {
                        self.after(Tick::Cover, 0);
                    }
                }
            }
            Msg::Stats(s, top) => {
                st.cpu.push_back(s.cpu);
                st.traffic.push_back((s.down as f32, s.up as f32));
                while st.cpu.len() > 60 {
                    st.cpu.pop_front();
                }
                while st.traffic.len() > 60 {
                    st.traffic.pop_front();
                }
                st.stats = s;
                if let Some(t) = top {
                    st.top = t;
                }
                self.dirty |= topic::STATS;
            }
            Msg::Copied(epoch, c) => {
                if st.cfg.feeds.clipboard && epoch == self.clipboard_epoch {
                    self.copied(c);
                }
            }
            Msg::Dragged => self.drag_on(),
            Msg::Taken(yes) => self.taken(yes),
            Msg::WindowIcons(results) => {
                if st.groups.accept(results) {
                    self.dirty |= topic::ICONS | topic::APPS;
                    self.after(Tick::Windows, 0);
                }
            }
            Msg::Icon(k, p) => {
                // A late result must not repopulate a closed or evicted view.
                // Every loader request reserves its key before it is sent.
                if !st.icons.borrow().contains_key(&k) {
                    return;
                }
                st.icons.borrow_mut().insert(k, p.map(|p| Bitmap::new(p.w, p.h, p.bgra)));
                self.dirty |= topic::ICONS;
            }
            Msg::Apps(v) => {
                if st.apps == v {
                    return;
                }
                let gone: Vec<String> = st.apps.iter().map(|a| a.id.clone()).filter(|id| !v.iter().any(|a| a.id == *id)).collect();
                if !gone.is_empty() {
                    let mut icons = st.icons.borrow_mut();
                    for id in &gone {
                        icons.remove(id);
                    }
                    self.dirty |= topic::ICONS;
                }
                st.apps = v;
                self.mend_pins();
                self.windows();
                self.refresh_search();
                self.dirty |= topic::APPS | topic::SEARCH;
            }
            Msg::AppsChanged => {
                self.apps_changed(1200);
            }
            Msg::Uninstalled(_, name, Err(e)) => self.say(&format!("{}: {name}", tr("That did not work")), &e),
            Msg::Uninstalled(id, name, Ok(())) => {
                st.apps.retain(|a| a.id != id);
                st.icons.borrow_mut().remove(&id);
                let start = st.cfg.bar.start_pins.clone().filter(|v| v.contains(&id));
                let bar = Some(st.pins().to_vec()).filter(|v| v.contains(&id));
                if start.is_some() || bar.is_some() {
                    let without = |v: Vec<String>| v.into_iter().filter(|p| *p != id).collect::<Vec<_>>();
                    let (start, bar) = (start.map(without), bar.map(without));
                    self.set(|c| {
                        c.bar.start_pins = start.or(c.bar.start_pins.take());
                        c.bar.pins = bar.or(c.bar.pins.take());
                    });
                }
                self.windows();
                self.refresh_search();
                self.dirty |= topic::APPS | topic::SEARCH | topic::ICONS;
                // Its shortcut may go a moment later, so rescan once it has settled.
                self.apps_changed(2000);
                self.say(&tr("{} is uninstalled").replace("{}", &name), "");
            }
            Msg::DockPins(generation, pins) => self.dock_pins_ready(generation, pins),
            Msg::Pins(v) => {
                st.taskbar_pins = v.iter().map(|p| p.id.clone()).collect();
                st.shortcuts = v;
                self.mend_pins();
                self.windows();
            }
            Msg::Name(exe, name) => {
                st.names.insert(exe, name);
                self.dirty |= topic::APPS | topic::STATS;
            }
            Msg::Recent(_) if !st.cfg.search.recent || !self.shown.panel.as_ref().is_some_and(|p| p.what == What::Start) => (),
            Msg::Recent(v) => {
                st.recent = v;
                self.dirty |= topic::SEARCH;
            }
            Msg::Files(q, v) => {
                if self.shown.panel.as_ref().is_some_and(|p| p.what == What::Start) && st.cfg.search.files && st.draft(Field::Search).trim() == q {
                    st.results.retain(|h| !matches!(h.icon, IconRef::File(_)));
                    st.results.extend(v.iter().map(crate::search::file_hit));
                    crate::search::sort(&mut st.results);
                    self.dirty |= topic::SEARCH;
                }
            }
            Msg::Downloads(id, listing) => self.downloads_ready(id, listing),
            Msg::Bin(reading) => self.bin_ready(reading),
            Msg::Batteries(reading) => self.batteries_ready(reading),
            Msg::BinChanged(success) => self.bin_changed(success),
            Msg::Update(id, result) => {
                let announce = st.updates.finish(id, result, st.cfg.general.auto_update);
                self.dirty |= topic::VIEW;
                self.schedule_update_check();
                if announce {
                    self.update_notice();
                }
            }
            Msg::Installation(id, info) => {
                if st.install_query == id {
                    st.installation = Some(info);
                    self.dirty |= topic::VIEW;
                }
            }
            Msg::Limits(cfg, _, _) if *cfg != st.cfg.ai => (),
            Msg::Limits(_, accounts, found) => {
                if st.found.codex_since != found.codex_since {
                    // A new account's lower usage is not a reset of the previous plan.
                    self.used_up.retain(|(id, _, _), _| id != "codex");
                }
                if st.accounts != accounts || st.found != found {
                    (st.accounts, st.found) = (accounts, found);
                    self.dirty |= topic::LIMITS;
                }
                self.limits();
            }
            Msg::Agents(_) if st.cfg.alerts.agents == Agents::Off => (),
            Msg::Agents(now) => {
                if now != st.agents {
                    self.agents(now);
                }
            }
            Msg::Wallpaper(small, accent, blurred) => {
                st.wallpaper = Some(Bitmap::new(small.w, small.h, small.bgra));
                self.walls = blurred.into_iter().map(|(id, p)| (id, Bitmap::new(p.w, p.h, p.bgra))).collect();
                let accent = accent.unwrap_or(desktop_bar_core::color::rgb(0x7aa2f7));
                let glass = !self.walls.is_empty();
                if accent != st.accent || glass || !self.presentations.is_empty() {
                    st.accent = accent;
                    self.look();
                    self.restyle();
                }
                self.dirty |= topic::WALL;
            }
            Msg::Wallpapers(v) => {
                st.wallpapers = v;
                self.dirty |= topic::WALL;
            }
            Msg::LayoutShared(key, outcome) => self.shared_plan(key, outcome),
            Msg::StyleShared(outcome) => self.shared_style(outcome),
            Msg::ChosenIcon(id, path) => self.set(move |c| {
                c.bar.icons.insert(id.clone(), path.clone());
            }),
            Msg::Picked(p) => self.picked(p),
        }
    }

    // The desktop around.

    /// Everything about how it looks: language, colours, motion.
    pub fn look(&mut self) {
        let (cfg, sys) = (&self.st.cfg, self.st.look);
        desktop_bar_core::i18n::set_language(desktop_bar_core::i18n::resolve(&cfg.general.language, sys.language));
        desktop_bar_core::i18n::set_typed(&util::typed_languages());
        self.gfx.shared.set_locale(desktop_bar_core::i18n::tag());
        let dark = match cfg.look.theme {
            Theme::Dark => true,
            Theme::Light => false,
            Theme::Auto => sys.dark,
        };
        let accent = match cfg.look.accent.as_str() {
            "windows" => sys.accent.map(|c| desktop_bar_core::color::readable(desktop_bar_core::color::rgb(c))),
            c => Color::parse(c),
        };
        let accent = accent.unwrap_or(self.st.accent);
        self.motion = Motion {
            style: if cfg.look.style == MotionStyle::Calm { Style::Calm } else { Style::Springy },
            speed: match cfg.look.speed {
                MotionSpeed::Relaxed => Speed::Relaxed,
                MotionSpeed::Normal => Speed::Normal,
                MotionSpeed::Snappy => Speed::Snappy,
            },
            reduced: !sys.animations,
        };
        self.st.pal = Palette::new(dark, accent, cfg.look.tint);
    }
    /// Without transparency in Windows there is nothing to blur.
    fn solid(&self) -> bool {
        !self.st.look.transparency || self.st.cfg.look.glass == Glass::Solid
    }
    fn wallpaper_glass(&self) -> bool {
        self.st.cfg.look.glass == Glass::Wallpaper || (self.st.cfg.look.glass == Glass::Live && !self.st.win11)
    }
    pub fn restyle(&mut self) {
        let solid = self.solid();
        let use_wall = self.wallpaper_glass();
        for s in &mut self.screens {
            let wall = self.walls.get(&s.m.id).filter(|_| use_wall);
            let _ = s.restyle(&self.st, self.motion, solid, wall);
        }
        self.dirty = topic::ALL;
    }
    pub fn wallpaper(&self) {
        let v = if self.wallpaper_glass() { self.screens.iter().map(|s| (s.m.id, s.m.x, s.m.y, s.m.w, s.m.h)).collect() } else { vec![] };
        let main = self.screens.first().map_or((0, 0), |s| (s.m.x + s.m.w / 2, s.m.y + s.m.h / 2));
        jobs::wallpaper(&self.link, main, v);
    }

    fn monitors(&self) -> Vec<util::Monitor> {
        let all = util::monitors();
        match self.run.screens {
            0 if self.st.cfg.bar.all_screens => all,
            0 => all.into_iter().take(1).collect(),
            bits => all.into_iter().take(u32::BITS as usize).enumerate().filter(|(n, _)| bits >> n & 1 == 1).map(|m| m.1).collect(),
        }
    }
    fn build(&mut self) -> Result<()> {
        let monitors = self.monitors();
        let mut ready = Vec::new();
        replace_screens(&mut ready, monitors.iter().map(|m| Overlay::new(&self.gfx, &self.st, m)))?;
        // Explorer must receive ABM_REMOVE while each original HWND still
        // exists. Do this once for the whole set, only after creation succeeds.
        if self.screens.iter().any(Overlay::reserved) {
            for s in &mut self.screens {
                s.forget_strip();
            }
            taskbar::finish(Duration::from_millis(200));
        }
        self.screens = ready;
        self.strip_grace.clear();
        self.returning.retain(|name, _| self.screens.iter().any(|s| &s.m.name == name));
        self.alignment = Default::default();
        self.desktop_alignment.clear();
        self.st.monitor = self.screens[0].m.id;
        self.st.main = self.st.monitor;
        self.st.displays = self.screens.iter().map(|s| (s.m.id, s.m.name.clone())).collect();
        self.sync_screen_activity();
        self.sync_batteries();
        self.sync_banners();
        for s in &self.screens {
            if self.st.cfg.feeds.clipboard || self.st.order_on(s.m.id).contains(&Island::Bin) {
                crate::drop::accept(s.input);
            }
        }
        if self.st.uses(Island::Bin) {
            self.after(Tick::Bin, 1000);
        }
        let px = if self.screens.iter().any(|s| s.scale > 1.55) { 96 } else { 64 };
        if crate::icons::SIZE.swap(px, Relaxed) != px {
            self.st.icons.borrow_mut().retain(|k, _| k.starts_with("tray:"));
        }
        self.restyle();
        // Both take a while to answer, and the panel that shows them should open complete.
        let _ = self.to.light.send(power::Cmd::Refresh);
        let _ = self.to.power.send(power::Pick::Refresh);
        Ok(())
    }
    /// Screens came, went or changed size.
    fn rebuild(&mut self) {
        let same = {
            let now = self.monitors();
            self.failed == 0 && !now.is_empty() && now.len() == self.screens.len() && now.iter().zip(&self.screens).all(|(a, b)| *a == b.m)
        };
        if same {
            if self.gfx.recover() {
                for s in &mut self.screens {
                    s.recover_thumbs();
                }
                self.restyle();
            } else {
                for s in &mut self.screens {
                    s.check_thumbs();
                }
            }
            for s in &mut self.screens {
                s.restore_bounds();
            }
            self.look_around();
            self.check_strips();
            return;
        }
        self.remember_strips(self.st.cfg.bar.edge);
        self.start_over();
    }
    fn hold_displays(&mut self) {
        let until = Instant::now() + Duration::from_millis(320);
        for s in &self.screens {
            if self.covered.contains(&s.m.id) {
                self.changing_displays.insert(s.m.name.clone(), until);
            } else if self.presentations.contains_key(&s.m.id) {
                self.returning.insert(s.m.name.clone(), until);
            }
        }
        if !self.changing_displays.is_empty() {
            self.at(Tick::Look, until);
        }
    }
    fn remember_strips(&mut self, edge: Edge) {
        let until = Instant::now() + Duration::from_secs(2);
        for s in &self.screens {
            let strip = edge_offset(edge, s.strip_height());
            if self.st.win11 && self.presentations.contains_key(&s.m.id) && !self.run.hands_off {
                self.lister.remember_edge(&s.m, strip);
            }
            self.previous_strips.insert(s.m.name.clone(), (strip, until));
        }
    }

    pub fn start_over(&mut self) {
        self.hold_displays();
        self.leave_panel();
        (self.shown, self.hover, self.pointer, self.focus, self.switch_cursor) = (Shown::default(), None, None, None, None);
        self.grab = crate::input::Grab::None;
        self.gfx.recover();
        if self.build().is_ok() {
            // Display changes can replace all monitor handles.
            self.windows();
            self.look_around();
            if self.failed >= GIVE_BACK {
                self.take_over();
            } else {
                self.reserve();
            }
            self.failed = 0;
        } else {
            self.dirty = topic::ALL;
            self.after(Tick::Display, 2000);
            self.failed += 1;
            if self.failed == GIVE_BACK && !self.run.trial {
                // Give all screens back to Explorer until a retry succeeds.
                self.screens.clear();
                self.st.displays.clear();
                self.sync_screen_activity();
                self.sync_batteries();
                self.sync_banners();
                self.game = false;
                self.explorer = None;
                self.cancel(Tick::Cover);
                self.set_admin_key(false);
                keys::stop();
                tray::stop();
                taskbar::give_back(Duration::ZERO);
            }
        }
        self.wallpaper();
        self.look_around();
    }

    /// Something other than the keys has changed the volume, and Windows is about to say so.
    fn instead_of_bubble(&mut self) {
        // Whoever leaves the volume keys to Windows wants its bubble, and in a game nothing of ours is in the way.
        if keys::takes_volume() {
            wins::hide_bubble(self.bubble.0);
            self.volume_shown();
        }
    }
    pub fn check_updates(&mut self) {
        self.st.updates.begin(|id| crate::update::check(&self.link, id));
        self.schedule_update_check();
        self.dirty |= topic::VIEW;
    }

    fn schedule_update_check(&mut self) {
        self.cancel(Tick::Updates);
        if !self.run.trial && !self.run.hands_off && self.st.cfg.general.auto_update {
            if let Some(delay) = self.st.updates.next_check_ms() {
                self.after(Tick::Updates, delay);
            }
        }
    }

    fn update_notice(&mut self) {
        let st = &self.st;
        if self.game
            || !self.covered.is_empty()
            || self.shown.panel.is_some()
            || !st.cfg.alerts.in_pill
            || st.cfg.alerts.do_not_disturb
            || st.timer.as_ref().is_some_and(|t| t.focus && t.paused.is_none())
            || matches!(st.pill(), Pill::Toast | Pill::Shot | Pill::Code | Pill::Volume)
        {
            return;
        }
        let Some(p) = st.updates.ready() else { return };
        self.say(&format!("{} · {}", tr("Update available"), p.version()), tr("Open About to update"));
        if let Some(t) = self.st.toast.as_mut() {
            t.to = To::Update;
        }
    }

    pub fn request_update(&mut self) {
        if !self.quit && !self.run.trial && !self.run.hands_off && self.st.updates.approve() {
            self.dirty |= topic::VIEW;
            // Paint the busy state before the local swap.
            self.after(Tick::ApplyUpdate, 50);
        }
    }

    fn apply_update(&mut self) {
        if self.quit || self.run.trial || self.run.hands_off || !self.st.updates.installing() {
            return;
        }
        self.save();
        let u = &self.unsaved;
        if u.config || u.todos || u.own || u.stash || u.screen || self.st.updates.restart().is_err() {
            self.st.updates.failed_install();
            self.dirty |= topic::VIEW;
            return;
        }
        self.quit();
    }

    /// Give an independently opened Windows Start menu its own closing
    /// keystroke. Do not refocus or resize the game during that handoff.
    pub fn sync_native_start(&mut self) -> bool {
        let native = !self.run.trial && (self.launcher.as_ref().is_some_and(wins::Launcher::visible) || wins::native_start(wins::foreground()));
        if native {
            if self.panel() == Some(&What::Start) {
                self.close(false);
            }
            // A normal dismissal leaves a fading page for a few more frames.
            // Never paint that page on top of the Windows Start menu.
            for screen in &mut self.screens {
                screen.yield_start();
            }
        }
        if self.native_start != native {
            self.native_start = native;
            self.route_keys();
        }
        native
    }

    fn route_keys(&self) {
        let free = self.screens.iter().map(|s| s.m.id).filter(|m| !self.covered.contains(m));
        keys::take_win(!self.run.trial && !self.native_start && self.st.cfg.general.win_key, self.game, free);
    }

    fn take_keys(&mut self) {
        self.sync_native_start();
        self.sync_admin_key();
        let g = &self.st.cfg.general;
        let on = !self.run.trial;
        let alt_tab = !self.run.trial && g.alt_tab;
        keys::ALT_TAB.store(alt_tab, Relaxed);
        keys::VOLUME.store(on && g.media_keys, Relaxed);
        // The list of Windows does the job when ours has nothing to show.
        let clips = g.clips_key && self.st.cfg.feeds.clipboard;
        keys::CLIPS.store(on && clips, Relaxed);
        keys::NOTES.store(on && self.st.cfg.home.notifications, Relaxed);
        self.route_keys();
        if alt_tab || on && (g.win_key || g.media_keys || clips) {
            keys::start(self.link.post(Msg::Key));
        } else {
            keys::stop();
        }
    }
    /// Hide the taskbar, take the keys: whatever the settings say.
    pub fn take_over(&mut self) {
        // Never take Explorer or shortcuts away without a working bar.
        if self.screens.is_empty() {
            return;
        }
        self.take_keys();
        let g = &self.st.cfg.general;
        let on = !self.run.trial;
        if on && g.replace_taskbar {
            self.cover_explorer();
        } else {
            self.explorer = None;
            self.cancel(Tick::Cover);
            self.reserve();
            if on {
                tray::stop();
                taskbar::give_back(Duration::ZERO);
                self.st.tray.clear();
            }
        }
    }
    /// Paint and accept input immediately at sign-in. Our own Shell_TrayWnd
    /// must wait until Explorer has created its primary taskbar.
    fn cover_explorer(&mut self) {
        if self.run.trial || !self.st.cfg.general.replace_taskbar || self.screens.is_empty() {
            return;
        }
        match explorer_change(self.explorer, taskbar::primary()) {
            ExplorerChange::Wait => self.after(Tick::Cover, 250),
            ExplorerChange::Check => {
                // Our tray broadcasts TaskbarCreated too. Check for a lost
                // work area without dropping a healthy registration.
                taskbar::cover_again();
                self.check_strips();
            }
            ExplorerChange::Attach(id) => {
                // The game may have taken a screen while Explorer was starting.
                self.look_around();
                if self.explorer.replace(id).is_some() {
                    for s in &mut self.screens {
                        s.forget_strip();
                    }
                } else if self.apps_at.is_some() {
                    // The first AppsFolder scan may have preceded Explorer.
                    self.after(Tick::Apps, 500);
                }
                taskbar::hide(id);
                self.reserve();
                self.after(Tick::Cover, 500);
                // Hide Explorer and register the work area in queue order
                // before the tray host starts forwarding AppBar messages.
                taskbar::finish(Duration::from_millis(300));
                tray::start(self.link.post(Msg::Tray));
            }
        }
    }
    /// Only a persistent, replacement bar requests an Explorer work area.
    fn reserves_space(&self) -> bool {
        self.explorer.is_some() && self.wants_space()
    }
    fn wants_space(&self) -> bool {
        let c = &self.st.cfg;
        c.bar.reserve_space && c.bar.hide == Hide::Never && c.general.replace_taskbar && !self.run.trial
    }
    fn check_strips(&mut self) {
        // A lost reservation must not be registered again underneath a game.
        for s in &mut self.screens {
            if self.presentations.contains_key(&s.m.id) && s.reserved() && !s.strip_settled() {
                s.forget_strip();
            }
        }
        if let Some(due) = self.screens.iter_mut().filter_map(|s| s.check_strip(&self.st)).min() {
            self.at(Tick::Strip, due);
        }
    }

    fn keep_strip(s: &Overlay, presentations: &HashMap<isize, isize>) -> bool {
        // Only Windows 11 tracks these presentations. Keep the existing
        // registration if the client already covers the monitor.
        // Opening the bar mid-game must never initiate a new registration.
        can_retain_edge(presentations.get(&s.m.id).copied(), || s.strip_settled(), |h| wins::spans_display(h, s.m.id))
    }

    fn reserve(&mut self) {
        let on = self.reserves_space();
        self.strip_grace.clear();
        for s in &mut self.screens {
            s.reserve(&self.st, on && !self.returning.contains_key(&s.m.name) && (!yield_edge(s.m.id, &self.covered, &self.presentations) || Self::keep_strip(s, &self.presentations)));
        }
        self.check_strips();
    }

    fn sync_coverage(&mut self, covered: Vec<isize>, presentations: HashMap<isize, isize>, immediate: &[isize]) {
        if self.covered == covered && self.presentations == presentations && self.strip_grace.is_empty() && self.returning.is_empty() && presentations.is_empty() {
            return;
        }
        let on = self.reserves_space();
        let now = Instant::now();
        let mut due = None;
        let mut changed = false;
        for s in &mut self.screens {
            let id = s.m.id;
            let full = yield_edge(id, &covered, &presentations) && !Self::keep_strip(s, &presentations);
            let returning = self.returning.remove(&s.m.name);
            let resume = return_deadline(now, returning, self.presentations.contains_key(&id), on && !s.reserved() && !full);
            let immediate = immediate.contains(&id) || !covered.contains(&id);
            let hold = strip_deadline(now, self.strip_grace.remove(&id), full && on && s.reserved(), immediate);
            if let Some(t) = resume {
                self.returning.insert(s.m.name.clone(), t);
                due = Some(due.map_or(t, |other: Instant| other.min(t)));
            } else if let Some(t) = hold {
                self.strip_grace.insert(id, t);
                due = Some(due.map_or(t, |other: Instant| other.min(t)));
            } else if s.reserved() != (on && !full) && (full || returning.is_some() || yield_edge(id, &self.covered, &self.presentations)) {
                s.reserve(&self.st, on && !full);
                changed = true;
            }
        }
        self.covered = covered;
        self.presentations = presentations;
        if let Some(t) = due {
            self.at(Tick::Look, t);
        }
        if changed {
            self.check_strips();
        }
    }

    /// Only the launch display may delay a request. An unrelated display
    /// being unplugged should never slow down a click.
    pub fn prime_launch(&mut self, monitor: isize) -> bool {
        let pending = self.screens.iter_mut().find(|s| s.m.id == monitor).is_some_and(|s| s.ensure_strip(&self.st));
        if pending {
            self.check_strips();
        }
        pending
    }

    pub fn prepare_launch(&mut self, monitor: isize) -> bool {
        if !self.reserves_space() {
            return false;
        }
        if self.covered.contains(&monitor) {
            // Recheck on handoff, but never reserve space over a game just
            // because Start took the keyboard on that monitor.
            self.look_around();
        }
        self.prime_launch(monitor)
    }

    pub fn refresh_apps(&mut self) {
        if self.apps_at.is_none_or(|t| t.elapsed().as_secs() > 600) {
            self.apps_at = Some(Instant::now());
            jobs::apps(&self.link);
        }
    }
    /// Look at the apps again in `ms`, and twice more: Windows takes some seconds to put a new shortcut into its own
    /// list, or to drop one, and does not say when it has.
    fn apps_changed(&mut self, ms: u64) {
        self.apps_at = None;
        self.apps_again = vec![10_000, 4000];
        self.later(Tick::Apps, ms);
    }
    fn refresh_search(&mut self) {
        if self.panel() != Some(&What::Start) {
            return;
        }
        let q = self.st.draft(Field::Search).to_string();
        if q.trim().is_empty() {
            return;
        }
        self.st.results = crate::search::refresh(&self.st, &q, &self.st.results);
        self.st.selected = self.st.selected.min(self.st.results.len().saturating_sub(1));
    }

    /// Exchange pins that cannot be started for the apps they stand for.
    fn mend_pins(&mut self) {
        let st = &mut self.st;
        let apps: Vec<(&str, &str)> = st.apps.iter().map(|a| (a.id.as_str(), a.target.as_str())).collect();
        let mend = |v: &[String]| desktop_bar_core::tasks::mend(v, &st.shortcuts, &apps);
        let (bar, start) = (st.cfg.bar.pins.as_deref().map(mend), st.cfg.bar.start_pins.as_deref().map(mend));
        st.taskbar_pins = mend(&st.taskbar_pins);
        let mut dock = st.cfg.dock.clone();
        for folder in &mut dock.folders {
            folder.apps = mend(&folder.apps);
        }
        self.set(|c| (c.bar.pins, c.bar.start_pins, c.dock) = (bar, start, dock));
    }

    /// Read the list of windows and match them with apps.
    pub fn windows(&mut self) {
        let list = self.lister.list();
        let (requests, new) = self.st.groups.request(&list, Instant::now());
        if !requests.is_empty() {
            let _ = self.to.window_icons.send(requests);
        }
        if new {
            // The browser may publish its profile and icon after the initial show event.
            self.later(Tick::WindowDetails, 1250);
        }
        let st = &mut self.st;
        let pins = st.pins().to_vec();
        let apps: Vec<(&str, &str)> = st.apps.iter().map(|a| (a.id.as_str(), a.target.as_str())).collect();
        let owner = st.groups.assign(&list, &apps, &st.shortcuts, &pins);
        let pairs: Vec<(isize, String)> = list.iter().map(|w| (w.hwnd, owner[&w.hwnd].clone())).collect();
        if st.cfg.bar.pins.is_none() && self.pins_were != pins {
            // The taskbar's pins arrive after the first look at the windows, and again with better ids. An arrangement
            // of one's own is in the settings.
            desktop_bar_core::tasks::pins_first(&mut st.order, &pins);
            self.pins_were.clone_from(&pins);
        }
        let tasks = desktop_bar_core::tasks::arrange(&mut st.order, &pins, &pairs, &st.cfg.bar.hidden_apps);
        for id in owner.values().map(|id| desktop_bar_core::tasks::launcher(id)) {
            if id.contains(":\\") && !st.apps.iter().any(|a| a.id == id) && !st.names.contains_key(id) {
                st.names.insert(id.to_string(), util::file_stem(id));
                jobs::describe(&self.link, id.to_string());
            }
        }
        for t in desktop_bar_core::tasks::opened(&st.tasks, &tasks).filter(|t| t.id.contains(":\\") && st.icons.borrow().contains_key(&t.id)) {
            // Its picture was looked for while there was no window to ask.
            self.to.loader.load(t.id.clone(), t.windows.first().copied());
        }
        if tasks != st.tasks || list != st.wins {
            self.dirty |= topic::APPS;
        }
        st.attention.retain(|h| owner.contains_key(h));
        (st.wins, st.owner, st.tasks) = (list, owner, tasks);
        self.sync_switcher();
        self.activated();
        // The last window of the app that is being looked at is gone, so there is nothing to look at.
        if matches!(self.panel(), Some(What::Windows(id)) if !self.st.owner.values().any(|o| o == id)) {
            self.close(!self.soft);
        }
        if let Some(p) = &self.passing {
            if let Some(h) = self.st.wins.iter().find(|w| !w.minimized && !p.known.contains(&w.hwnd)).map(|w| w.hwnd) {
                self.pass_to(h);
            }
        }
    }

    pub fn show_desktop(&mut self) {
        let front = wins::foreground();
        // A click on the other display can also be intended to clear the game.
        // Record only the actual fullscreen owner, never a background hint.
        let target = self
            .screens
            .iter()
            .find(|s| s.reveal.open())
            .and_then(|s| Some((s.m.id, s.reveal.source()?)))
            .or_else(|| self.screens.iter().find(|s| s.reveal.source() == Some(front)).map(|s| (s.m.id, front)))
            .or_else(|| wins::fullscreen(front).map(|monitor| (monitor, front)));
        let pending = self.desktop_check.take().is_some();
        self.cancel(Tick::DesktopCheck);
        let candidate = target.and_then(|(monitor, window)| {
            let pid = wins::pid(util::hwnd(window));
            (!wins::is_shell(pid)).then(|| DesktopCheck { monitor, window, pid, front, started: Instant::now() })
        });
        self.close(false);
        let win10_game = !self.st.win11 && candidate.is_some();
        let sent = !self.run.hands_off && taskbar::toggle_desktop(win10_game);
        // Leave native Windows 11 toggling alone. If Explorer is unavailable,
        // the same narrowly scoped fallback also works on a private desktop.
        if !pending && (!sent || win10_game) && candidate.is_some() {
            self.desktop_check = candidate;
            self.after(Tick::DesktopCheck, 400);
        } else if !sent && !pending {
            self.say(tr("Show desktop"), tr("That did not work"));
        }
    }

    fn check_desktop(&mut self) {
        let Some(check) = self.desktop_check.take() else { return };
        if !self.visible || self.snip.active() || self.shown.panel.is_some() || self.shown.menu.is_some() || !matches!(self.grab, crate::input::Grab::None) {
            return;
        }
        // Refresh z-order first. Win+D may lift the desktop above the game
        // instead of minimizing it. Don't touch a window already behind it.
        self.windows();
        self.look_around();
        let h = check.window;
        let source = if let Some(s) = self.screen(check.monitor) {
            s.reveal.source()
        } else {
            // The game can be on an output that has no Desktop Bar.
            util::monitors().iter().find(|m| m.id == check.monitor && !self.lister.behind_desktop(h, m) && wins::fullscreen(h) == Some(m.id)).map(|_| h)
        };
        let front = wins::foreground();
        if !self.snip.active() && !wins::minimized(h) && check.still_blocking(Instant::now(), source, wins::pid(util::hwnd(h)), front, wins::topmost(h) && wins::desktop_surface(front)) {
            wins::minimize(h);
            self.after(Tick::Windows, 120);
        }
    }

    fn fit_desktop_windows(&mut self, front: isize) {
        let mut fits = Vec::new();
        let edge = self.st.cfg.bar.edge;
        let games = &self.st.cfg.games.exes;
        let mut check = None;
        for s in &mut self.screens {
            let id = s.m.id;
            if self.covered.contains(&id) {
                continue;
            }
            let strip = edge_offset(edge, s.strip_height());
            if let Some(&game) = self.presentations.get(&id) {
                if game != front {
                    if let Some(fit) = self.lister.desktop_fit(front, games, |display| (display == id).then_some((strip, true))) {
                        fits.push(fit);
                    }
                    fits.extend(self.lister.fits_around_game(front, game, &s.m, strip, games));
                }
                continue;
            }
            if !s.reserved() {
                continue;
            }
            // Reconcile the highest exposed desktop frame on each monitor.
            // Explorer can lose an edge without a focus or app-list change.
            if let Some(due) = s.check_strip(&self.st) {
                check = Some(check.map_or(due, |old: Instant| old.min(due)));
            }
            let previous = (!self.st.win11).then(|| self.previous_strips.get(&s.m.name).map_or(0, |p| p.0));
            if let Some(fit) = self.lister.exposed_fit(front, &s.m, strip, previous, games) {
                fits.push(fit);
            }
        }
        if let Some(due) = check {
            self.at(Tick::Strip, due);
        }
        let now = Instant::now();
        self.desktop_alignment.retain(|h, state| fits.iter().any(|fit| fit.h == *h) || state.keep_after_clear(now));
        for fit in fits {
            let target = (fit.h, fit.monitor, fit.strip);
            let state = self.desktop_alignment.entry(fit.h).or_default();
            state.observe(now, fit.geometry());
            let (move_now, retry) = state.poll(now, Some(target), false);
            if move_now {
                if state.is_retry() {
                    fit.retry();
                } else {
                    fit.apply();
                }
            }
            if let Some(due) = retry {
                self.at(Tick::Look, due);
            }
        }
    }

    /// Step aside on screens where something covers everything; respect the Start and switcher preferences in games.
    pub fn look_around(&mut self) {
        if self.screens.is_empty() {
            return;
        }
        let foreground = wins::foreground();
        if self.native_start || self.panel() == Some(&What::Start) {
            // A foreground change notification can be coalesced while a
            // game switches display modes. Confirm the final owner too.
            self.sync_native_start();
        }
        if os::snipping::overlay(foreground) {
            self.snipping(foreground);
        }
        if self.snip.active() {
            return;
        }
        // Start takes focus from the game. Keep checking the window it will return to.
        let front = if self.game && self.panel().is_some() && self.before != 0 && self.screens.iter().any(|s| s.input == foreground) { self.before } else { foreground };
        let mut covered: Vec<isize> = vec![];
        let mut immediate = vec![];
        let mut displaced = None;
        let mut game_display = None;
        let mut foreground_display = None;
        let reserve = self.wants_space();
        let mut presentations = HashMap::new();
        let now = Instant::now();
        self.changing_displays.retain(|_, until| now < *until);
        if let Some(due) = self.changing_displays.values().copied().min() {
            self.at(Tick::Look, due);
        }
        self.previous_strips.retain(|_, (_, until)| now < *until);
        let exclusive = std::cell::OnceCell::new();
        let is_game = |h: isize| {
            if h == foreground && *exclusive.get_or_init(wins::game_running) {
                return true;
            }
            let cached = self.st.wins.iter().find(|w| w.hwnd == h).map(|w| w.exe.as_str());
            wins::known_game(h, cached, &self.st.cfg.games.exes)
        };
        self.reached.clear();
        for s in &mut self.screens {
            let id = s.m.id;
            let reaches = |w: &wins::Win| !w.minimized && !self.lister.behind_desktop(w.hwnd, &s.m) && wins::reaches(w.hwnd, id, s.area(&self.st));
            if self.st.cfg.bar.hide == Hide::Covered && self.st.wins.iter().any(reaches) {
                self.reached.push(id);
            }
            let strip = if reserve { edge_offset(self.st.cfg.bar.edge, s.strip_height()) } else { 0 };
            let previous = self.previous_strips.get(&s.m.name).map_or(0, |p| p.0);
            let p = self.lister.presentation(front, &s.m, [strip, previous], is_game);
            // Use the actual covering window on both versions of Windows.
            // The Win11 work-area cache can also hold a background game.
            s.reveal.follow(p.map(|p| p.hwnd));
            // Alt+Tab may promote a normal app before the updated window
            // list arrives. Never register a strip for a single frame in
            // between: Explorer would move the game underneath that app.
            if let Some(h) =
                keep_presentation(self.st.win11, reserve, p.map(|p| p.hwnd), || self.lister.background_fullscreen(front, &s.m, self.presentations.get(&id).copied(), [strip, previous], is_game))
            {
                presentations.insert(id, h);
            }
            let Some(p) = p else {
                if self.changing_displays.contains_key(&s.m.name) {
                    covered.push(id);
                    immediate.push(id);
                }
                continue;
            };
            covered.push(id);
            let active = p.hwnd == front || (front != 0 && p.hwnd == wins::root_owner(front));
            if active {
                foreground_display = Some(id);
                if is_game(p.hwnd) {
                    game_display = Some(id);
                }
            }
            if p.coverage == wins::Coverage::Displaced {
                if p.hwnd == foreground && !self.run.hands_off {
                    displaced = Some((p.hwnd, id, p.strip));
                }
                immediate.push(id);
            } else if game_display == Some(id) {
                immediate.push(id);
            }
        }
        // A game on an output with no bar still owns shortcuts on that
        // output. Do not create a reservation or a reveal button there.
        if foreground_display.is_none() && (!self.st.cfg.bar.all_screens || self.run.screens != 0) {
            if let Some(id) = wins::fullscreen(front).filter(|&m| self.screen(m).is_none()) {
                foreground_display = Some(id);
                if is_game(front) {
                    game_display = Some(id);
                }
            }
        }
        let front_is_game = game_display.is_some();
        let front_is_shell_overlay = self.game && !front_is_game && wins::shell_overlay(front);
        if front_is_shell_overlay {
            // Keep the native Start menu usable across an exclusive game's
            // focus handoff. A forced coverage hold isn't a reveal target.
            if let Some(s) = self.screens.iter_mut().find(|s| Some(s.m.id) == self.game_display) {
                s.reveal.follow(None);
            }
        }
        let game = step_aside_game(self.st.cfg.games.step_aside, self.game, foreground_display.is_some(), front_is_game, front_is_shell_overlay);
        // A native Start overlay can minimize an exclusive game. Retain only
        // that screen, even if a different display is showing fullscreen video.
        if game && front_is_shell_overlay {
            if let Some(id) = self.game_display.filter(|&id| self.screen(id).is_some()) {
                if !covered.contains(&id) {
                    covered.push(id);
                }
                game_display = Some(id);
            }
        }
        self.game_display = game_display;
        if game != self.game {
            self.game = game;
            if game && [&self.shown.panel, &self.shown.menu, &self.shown.picker].into_iter().flatten().any(|p| covered.contains(&p.monitor)) {
                self.close(false);
            }
            self.dirty |= topic::CLOCK;
        }
        if let Some(m) = self.revealed {
            // Shown by the pointer at the edge; hidden again once the pointer is elsewhere.
            let near = !covered.contains(&m) && self.screens.iter().any(|s| s.m.id == m && self.near(s));
            let busy = self.shown.panel.is_some() || self.shown.menu.is_some() || !matches!(self.grab, crate::input::Grab::None) || self.in_tray_menu();
            if covered.contains(&m) || !near && !busy {
                self.revealed = None;
            } else {
                self.after(Tick::Look, 400);
            }
        }
        self.sync_coverage(covered, presentations, &immediate);
        self.route_keys();
        wins::follow_displays(self.screens.iter().map(|s| s.m.id), &self.st.wins, &self.presentations);
        let virtual_edges = self.reserves_space() && !self.run.hands_off;
        for s in &mut self.screens {
            let id = s.m.id;
            let show = virtual_edges
                && !s.reserved()
                && !self.covered.contains(&id)
                && self.presentations.get(&id).is_some_and(|&game| self.lister.virtual_gap(front, game, &s.m, edge_offset(self.st.cfg.bar.edge, s.strip_height())));
            let _ = s.virtual_edge(&self.st, show);
        }
        if self.reserves_space() && !self.run.hands_off && front != 0 && front == foreground {
            self.fit_desktop_windows(front);
        } else {
            self.desktop_alignment.clear();
        }
        // An inactive custom frame can expose its resize border at either
        // a native or virtual edge, even when no game is running.
        if self.st.win11 && self.reserves_space() && !self.run.hands_off && !self.run.trial {
            let wins = &self.st.wins;
            let edge = self.st.cfg.bar.edge;
            let edges = self.screens.iter().filter_map(|s| {
                let monitor = s.m.id;
                let eligible = if s.reserved() { !self.covered.contains(&monitor) && s.strip_settled() } else { self.presentations.contains_key(&monitor) };
                eligible.then(|| (monitor, edge_offset(edge, s.strip_height())))
            });
            self.frame_edges.refresh(edges.flat_map(|(monitor, strip)| wins.iter().filter(move |w| !w.minimized && w.monitor == monitor).map(move |w| (w.hwnd, monitor, strip))));
        } else {
            self.frame_edges.refresh([]);
        }
        // A passive preview or settings sheet can otherwise keep the entire
        // row (and its input window) alive over a newly fullscreen game.
        if self.shown.panel.as_ref().is_some_and(|p| {
            self.covered.contains(&p.monitor)
                && ((self.soft && !self.screen(p.monitor).is_some_and(|s| s.reveal.open()))
                    || matches!(p.what, What::Shot)
                    || matches!(p.what, What::Settings(_) | What::Welcome(_)) && foreground_display == Some(p.monitor) && foreground == front)
        }) {
            self.close(false);
        }
        if self.welcome_pending && self.covered.is_empty() && self.presentations.is_empty() && !self.game && self.panel().is_none() && self.shown.menu.is_none() {
            self.welcome_pending = false;
            self.open(What::Welcome(0), None, None);
        }
        self.aside();
        if matches!(self.panel(), Some(What::Settings(Page::About))) {
            self.refresh_display_info();
        }
        let reserved = displaced
            .is_some_and(|(_, monitor, strip)| self.screen(monitor).is_some_and(|s| taskbar::work_area(monitor).is_some_and(|work| if strip > 0 { work.1 > s.m.y } else { work.3 < s.m.y + s.m.h })));
        let (move_now, next) = self.alignment.poll(Instant::now(), displaced, reserved);
        if let Some((h, monitor, strip)) = displaced.filter(|_| move_now) {
            if let Some(s) = self.screen(monitor) {
                wins::align_fullscreen(h, &s.m, strip, &self.st.cfg.games.exes);
            }
        }
        if let Some(due) = next {
            self.at(Tick::Look, due);
        }
    }
    /// No mouse hook, edge window or task enumeration. Sample just the
    /// cursor while a fullscreen window actually covers a display.
    fn poll_fullscreen_edge(&mut self) {
        if !self.visible || self.snip.active() || !self.st.cfg.games.reveal_button {
            return;
        }
        let pointer = if self.run.hands_off { Some((self.pointer(), false)) } else { win::fullscreen_pointer() };
        let busy = !matches!(self.grab, crate::input::Grab::None) || self.shown.cargo.is_some() || self.taking.is_some() || self.in_tray_menu();
        let mut changed = false;
        let mut watching = false;
        let now = Instant::now();
        for s in &mut self.screens {
            if !s.reveal.watching() {
                continue;
            }
            watching = true;
            let panel = [&self.shown.panel, &self.shown.menu, &self.shown.picker].into_iter().flatten().any(|p| p.monitor == s.m.id);
            let pos = pointer.filter(|(_, down)| !down || s.reveal.button().is_some() || s.reveal.open()).map(|(p, _)| p);
            changed |= s.reveal.poll(now, &s.m, self.st.cfg.bar.edge, pos, busy || panel, || crate::reveal::width(&self.gfx));
        }
        if changed {
            self.aside();
        }
        if watching {
            self.after(Tick::FullscreenEdge, crate::reveal::POLL_MS);
        }
    }

    /// Show as much of the bar on each screen as is wanted there.
    pub fn aside(&mut self) {
        if self.snip.active() {
            return;
        }
        let now = Instant::now();
        for n in 0..self.screens.len() {
            let id = self.screens[n].m.id;
            let full = self.covered.contains(&id);
            if full && self.visible && self.st.cfg.games.reveal_button && self.screens[n].reveal.watching() {
                self.after(Tick::FullscreenEdge, crate::reveal::POLL_MS);
            } else {
                self.screens[n].reveal.clear();
            }
            self.screens[n].keep_off(&self.st, full);
            let forced = full || self.st.cfg.bar.hide == Hide::Always;
            let immediate = forced || self.screens[n].bar.is_empty();
            if let Some(at) = self.screens[n].auto_hide.update(now, forced || self.reached.contains(&id), immediate) {
                self.at(Tick::Look, at);
            }
            let s = &self.screens[n];
            let away = s.auto_hide.away && (full || !s.bin_hovering());
            // It does not leave from under the pointer, except for something that is full screen.
            if away && !full && s.side == Side::Here && self.revealed.is_none() && self.near(s) {
                self.revealed = Some(id);
                self.after(Tick::Look, 400);
            }
            let s = &self.screens[n];
            let panel = self.shown.panel.as_ref().filter(|p| p.monitor == id).map(|p| in_the_middle(&p.what));
            let cargo = self.shown.cargo.as_ref().is_some_and(|c| s.concerns(c)) || self.taking.as_ref().is_some_and(|t| s.touches(t.size, t.at));
            let menu = self.shown.menu.as_ref().is_some_and(|p| p.monitor == id);
            // A screenshot preview can float above the pill while the other islands stay hidden.
            let shot = panel.is_some() && self.panel() == Some(&What::Shot);
            // Nor does the pill, while it is pointed at.
            let pointed = s.side == Side::Pill && matches!(self.hover, Some((w, Slot::Bar(Island::Pill), _)) if w == s.input);
            let side = Side::of(Scene {
                away,
                revealed: self.revealed == Some(id) || (s.reveal.open() && panel != Some(true)),
                used: panel == Some(false) && !shot || panel.is_none() && menu,
                middle: panel == Some(true) || cargo || self.shown.picker.as_ref().is_some_and(|p| p.monitor == id),
                news: !full && (pointed || shot || Self::news(&self.st)),
            });
            if s.side != side {
                let from = self.along(&self.screens[n]);
                self.screens[n].step_aside(&self.st, self.motion, side, from);
                self.dirty |= topic::CLOCK;
            }
            let allow_bubble = full && self.visible && self.game_display == Some(id) && !self.quiet();
            self.screens[n].check_bubble(&self.st, allow_bubble);
            self.screens[n].sync_reveal(&self.st, self.motion);
            if pointed && !full {
                self.after(Tick::Look, 400);
            }
        }
    }
    /// Transient updates are confined to screens without a fullscreen app.
    fn news(st: &State) -> bool {
        let now = Instant::now();
        let secs = Duration::from_secs(st.cfg.alerts.seconds as u64);
        // A code is offered for longer than anyone wants the pill in the way.
        let code = st.code.as_ref().is_some_and(|c| c.until > now && (c.copied || c.until - now + secs > CODE));
        let shot = st.shot.is_some_and(|s| s.until > now);
        st.volume_until.is_some_and(|t| t > now) || shot || st.toast.as_ref().is_some_and(|t| t.until > now) || code || st.copy_feedback()
    }
    /// Where the pointer is on the desktop. Automatic checks only pretend to have one.
    pub fn pointer(&self) -> (i32, i32) {
        if self.run.hands_off {
            self.last
        } else {
            util::cursor()
        }
    }
    /// How far the pointer is from the edge the bar is at, if it is on that screen.
    pub fn depth(&self, s: &Overlay) -> Option<i32> {
        let (x, y) = self.pointer();
        (util::monitor_at(x, y) == s.m.id).then_some(if self.st.cfg.bar.edge == Edge::Bottom { s.m.y + s.m.h - y } else { y - s.m.y })
    }
    /// Where along the bar the pointer is, if it is on that screen.
    fn along(&self, s: &Overlay) -> Option<f32> {
        let (x, y) = self.pointer();
        (util::monitor_at(x, y) == s.m.id).then(|| s.point(x - s.m.x, 0).0)
    }
    pub fn at_edge(&self, s: &Overlay) -> bool {
        self.depth(s).is_some_and(|d| (d as f32) <= (6.0 * s.scale).max(4.0))
    }
    fn near(&self, s: &Overlay) -> bool {
        self.depth(s).is_some_and(|d| (d as f32) < 80.0 * s.scale)
    }

    fn power(&mut self) -> bool {
        let before = self.st.battery;
        let b = power::battery();
        if b != before {
            self.st.battery = b;
            self.dirty |= topic::POWER;
        }
        power_source_changed(before, b)
    }
    fn refresh_power(&mut self) {
        let _ = self.to.power.send(power::Pick::Refresh);
        let _ = self.to.light.send(power::Cmd::Refresh);
    }
    fn sync_screen_activity(&mut self) {
        match (self.st.record_screen(), self.used.is_some()) {
            (true, false) => {
                if !self.unsaved.screen {
                    self.st.screen = store::load(&file("screen.json"));
                }
                self.used = Some((self.st.owner.get(&self.st.active).cloned().unwrap_or_default(), util::now()));
            }
            (false, true) => {
                self.used = None;
                self.save();
                if !self.unsaved.screen {
                    self.st.screen = Default::default();
                }
            }
            _ => {}
        }
    }
    /// Give the time since the last look to the app that was in front, unless nobody was there.
    fn screen_time(&mut self) {
        let Some((id, since)) = &mut self.used else { return };
        let now = util::now();
        let secs = now - *since;
        *since = now;
        if self.visible && (1..=300).contains(&secs) && util::idle_seconds() < 180 && !id.is_empty() {
            self.st.screen.add(self.st.today(), id, secs);
            self.unsaved.screen = true;
            self.after(Tick::Save, 60_000);
            self.dirty |= topic::SCREEN;
        }
    }

    // Panels.

    pub fn panel(&self) -> Option<&What> {
        self.shown.panel.as_ref().map(|p| &p.what)
    }
    pub fn reset_panel_leave(&mut self) {
        if self.panel_leave != LeaveGuard::Unarmed {
            self.panel_leave = LeaveGuard::Unarmed;
            self.cancel(Tick::PanelLeave);
        }
    }
    /// Do no work on an idle desktop. A real pointer event starts the
    /// one-shot timer. At expiry ask Windows for the current position, even
    /// if it left our input region or crossed to a different display.
    pub fn check_panel_leave(&mut self, event: LeaveEvent) {
        let Some(p) = self.shown.panel.as_ref() else { return };
        if !self.st.cfg.bar.auto_close_panels || self.soft || in_the_middle(&p.what) {
            return;
        }
        if self.shown.menu.is_some()
            || self.shown.picker.is_some()
            || self.shown.held.is_some()
            || self.shown.cargo.is_some()
            || self.tray_menu.is_some()
            || self.tray_click.is_some()
            || !matches!(self.grab, crate::input::Grab::None)
            || self.taking.is_some()
            || self.st.bin.dragging()
            || self.st.bin.busy
            || self.snip.active()
            || self.st.wifi_ask.is_some()
            || self.composing()
            || matches!(self.st.field, Some(Field::WifiPassword | Field::Todo | Field::Agenda | Field::Timer | Field::FolderName))
            || matches!(p.what, What::Widget(Island::Apps)) && matches!(self.st.dock.page, crate::dock::Page::Edit(_) | crate::dock::Page::Import)
        {
            return self.reset_panel_leave();
        }
        let Some(screen) = self.screen(p.monitor) else { return };
        let zone = match event {
            // The pointer can leave the rounded corner while still inside
            // its bounding rectangle. Always schedule a real position check.
            LeaveEvent::WindowExit(h) if h == screen.input => crate::panel_leave::Zone::Near,
            LeaveEvent::WindowExit(_) => return,
            LeaveEvent::Pointer(x, y) => {
                let Some(z) = screen.panel_zone(&p.what, (x, y)) else { return };
                z
            }
            LeaveEvent::Deadline => {
                let Some(z) = screen.panel_zone(&p.what, self.pointer()) else { return };
                z
            }
        };
        let pending = matches!(self.panel_leave, LeaveGuard::Left(_));
        match self.panel_leave.observe(Instant::now(), zone, matches!(event, LeaveEvent::Pointer(..))) {
            LeaveAction::Keep if pending => self.cancel(Tick::PanelLeave),
            LeaveAction::Keep => {}
            LeaveAction::Check(t) => self.at(Tick::PanelLeave, t),
            LeaveAction::Close => self.close(true),
        }
    }
    /// The screen to open something on when nobody said which.
    pub fn here(&self) -> isize {
        let (x, y) = util::cursor();
        let m = util::monitor_at(x, y);
        if self.screens.iter().any(|s| s.m.id == m) {
            m
        } else {
            self.st.monitor
        }
    }
    pub fn screen(&self, id: isize) -> Option<&Overlay> {
        self.screens.iter().find(|s| s.m.id == id)
    }

    // Also run when another panel replaces this one without a close event.
    fn leave_panel(&mut self) {
        self.reset_panel_leave();
        match self.panel() {
            Some(What::Start) => {
                self.cancel(Tick::Files);
                self.st.drafts.remove(&Field::Search);
                self.st.results.clear();
                self.st.recent.clear();
                self.st.icons.borrow_mut().retain(|k, _| !crate::icons::search_key(k));
                self.st.wanted.borrow_mut().retain(|k| !crate::icons::search_key(k));
            }
            Some(What::Widget(Island::Apps)) => self.close_dock(),
            Some(What::Widget(Island::Bin)) => self.st.bin.clear(),
            Some(What::Widget(Island::Downloads)) => {
                self.cancel(Tick::Downloads);
                self.st.downloads.clear();
                self.st.drafts.remove(&Field::Downloads);
            }
            Some(What::Switcher) => self.clear_switch(),
            Some(What::Quick(Quick::Main)) => self.cancel(Tick::InputLanguage),
            Some(What::Quick(Quick::Wifi)) => self.forget_password(),
            _ => {}
        }
    }
    /// Open a panel. `from`: what it belongs to; found out when not given.
    pub fn open(&mut self, what: What, monitor: Option<isize>, from: Option<Rect>) {
        self.clear_tray_menu();
        self.close_menu();
        self.cancel(Tick::Unhover);
        // A screen that has just lost its bar cannot show anything.
        let monitor = monitor.filter(|m| self.screen(*m).is_some()).unwrap_or_else(|| match &self.shown.panel {
            Some(p) => p.monitor,
            None => self.here(),
        });
        // Opening the bar mid-game, including after a settings rebuild,
        // should prefer an available display over the game's screen.
        let monitor = if matches!(what, What::Settings(_) | What::Welcome(_)) && self.covered.contains(&monitor) {
            self.screens.iter().map(|s| s.m.id).find(|id| !self.covered.contains(id)).unwrap_or(monitor)
        } else {
            monitor
        };
        let island = panel_owner(&what).unwrap_or(Island::Pill);
        // When a nested Quick page opens, keep the original trigger, even
        // when the panel was launched from the tray instead of Status.
        let prior = self.shown.panel.as_ref().filter(|p| p.continues(monitor, &what) && from.is_none());
        let (from, source) = if let Some(previous) = prior {
            (previous.from, previous.source)
        } else if let Some(s) = self.screen(monitor) {
            let source = from.and_then(|r| s.bar.iter().find(|(_, b)| matches!(b.what, What::Island(_)) && b.rect.contains(r.cx(), r.cy())).map(|(i, _)| *i));
            let trigger = from.or_else(|| s.button(Some(island), &what, &self.st.dock.page)).or_else(|| s.button(None, &what, &self.st.dock.page)).or_else(|| s.island(island));
            // Never pick an arbitrary first island. That can be Start on
            // one monitor and an unrelated widget on the next.
            let y = if self.st.cfg.bar.edge == Edge::Bottom { s.ctx.h } else { 0.0 };
            (trigger.unwrap_or(rect(s.ctx.w / 2.0, y, 0.0, 0.0)), source)
        } else {
            (Rect::default(), None)
        };
        if self.covered.contains(&monitor) {
            if let Some(screen) = self.screens.iter_mut().find(|s| s.m.id == monitor) {
                screen.vanish(false);
            }
        }
        let fresh = self.panel() != Some(&what);
        if fresh {
            self.leave_panel();
        }
        let was = std::mem::take(&mut self.soft);
        self.reset_panel_leave();
        if self.st.cfg.bar.auto_close_panels && source.is_some() && !in_the_middle(&what) {
            self.panel_leave = LeaveGuard::Inside;
        }
        self.shown.panel = Some(Panel { what: what.clone(), monitor, from, source });
        self.cancel_launch_focus();
        self.shown.tip = None;
        self.st.monitor = monitor;
        self.focus = None;
        self.set_field(None);
        if fresh {
            self.switch_cursor = matches!(what, What::Switcher).then(|| self.pointer());
        }
        if fresh || was {
            self.prepare(&what);
        }
        self.dirty |= topic::VIEW;
        // A game can keep recentering the pointer until it loses foreground focus.
        let switcher = what == What::Switcher;
        if !self.run.hands_off && (!switcher || self.game || wins::fullscreen(wins::foreground()).is_some() || win::cursor_confined()) {
            if let Some(n) = self.screens.iter().position(|s| s.m.id == monitor) {
                let h = self.screens[n].input;
                let front = wins::foreground();
                if front != h {
                    if !self.screens.iter().any(|s| s.input == front) {
                        self.before = front;
                    }
                    self.screens[n].focus(front);
                }
                if switcher && wins::foreground() == h {
                    win::release_cursor();
                    self.switch_cursor = Some(self.pointer());
                }
            }
        }
    }
    /// Open by pointing: no keyboard, and it leaves with the pointer.
    pub fn open_soft(&mut self, what: What, monitor: isize, from: Rect) {
        self.reset_panel_leave();
        if self.panel() != Some(&what) {
            self.st.preview_start = 0;
        }
        let source = matches!(what, What::Windows(_)).then_some(Island::Apps);
        self.shown.panel = Some(Panel { what, monitor, from, source });
        self.shown.tip = None;
        self.soft = true;
        self.dirty |= topic::VIEW;
    }
    /// Have ready what a panel is going to show.
    fn input_language(&mut self) {
        if self.panel() != Some(&What::Quick(Quick::Main)) {
            return;
        }
        let front = wins::foreground();
        let owner = if front == 0 || self.screens.iter().any(|s| s.input == front) { self.st.active } else { front };
        let language = util::keyboard_language(owner);
        if language != self.st.keyboard_language {
            self.st.keyboard_language = language;
            self.dirty |= topic::VIEW;
        }
        self.later(Tick::InputLanguage, 500);
    }
    fn refresh_display_info(&mut self) {
        let displays: Vec<_> = self
            .screens
            .iter()
            .map(|s| {
                let id = s.m.id;
                let reserved = if s.strip_settled() { s.strip_height() } else { 0 };
                let state = if self.covered.contains(&id) {
                    tr("Fullscreen")
                } else if self.presentations.contains_key(&id) {
                    tr("Fullscreen in background")
                } else if self.returning.contains_key(&s.m.name) || s.reserved() && reserved == 0 {
                    tr("Waiting for Explorer")
                } else if reserved > 0 {
                    tr("Space reserved")
                } else if self.st.cfg.bar.hide != Hide::Never {
                    tr("Hide by itself")
                } else {
                    tr("No reserved space")
                };
                DisplayInfo { width: s.m.w, height: s.m.h, scale: (s.m.scale * 100.0).round() as i32, reserved, state }
            })
            .collect();
        if self.st.display_info != displays {
            self.st.display_info = displays;
            self.dirty |= topic::VIEW;
        }
    }

    fn prepare(&mut self, w: &What) {
        if matches!(w, What::Windows(_)) {
            self.st.preview_start = 0;
        }
        self.st.mixer = false;
        if (matches!(w, What::Agenda) && self.st.cfg.home.notifications) || (matches!(w, What::Settings(Page::Alerts | Page::Privacy)) && self.st.cfg.reads_notifications()) {
            self.connect_notes();
        }
        let watch = matches!(w, What::Quick(Quick::Sound));
        let _ = self.to.audio.send(audio::Cmd::Watch { sessions: watch, microphone: matches!(w, What::Quick(Quick::Main | Quick::Microphone)) });
        match w {
            What::Start => {
                self.st.drafts.insert(Field::Search, TextBox::default());
                (self.st.results, self.st.selected) = (vec![], 0);
                self.set_field(Some(Field::Search));
                self.refresh_apps();
                if self.st.cfg.search.recent {
                    jobs::recent(&self.link);
                }
            }
            What::Clips => self.open_clips(),
            What::Home => self.st.now = util::local_now(),
            What::Agenda => {
                self.st.now = util::local_now();
                self.st.day = self.st.today();
                self.st.agenda_tab = AgendaTab::Calendar;
            }
            What::Quick(q) => {
                let _ = self.to.power.send(power::Pick::Refresh);
                let _ = self.to.light.send(power::Cmd::Refresh);
                match q {
                    Quick::Wifi | Quick::Bluetooth => {
                        self.forget_password();
                        self.after(Tick::Rescan, 0);
                    }
                    Quick::Main => {
                        self.input_language();
                        let _ = self.to.net.send(net::Cmd::Refresh);
                    }
                    _ => {}
                }
            }
            What::Widget(Island::Batteries) => self.refresh_batteries(),
            What::Widget(Island::Bin) => {
                self.st.bin.clear();
                self.refresh_bin();
            }
            What::Widget(Island::Downloads) => {
                self.st.drafts.insert(Field::Downloads, TextBox::default());
                self.set_field(Some(Field::Downloads));
                self.refresh_downloads();
            }
            What::Widget(Island::Wallpaper) => jobs::wallpapers(&self.link),
            What::Widget(Island::Ai) => self.after(Tick::Limits, 0),
            What::Widget(Island::ScreenTime) => {
                self.st.screen_day = 0;
                self.screen_time();
            }
            What::Widget(Island::Memory | Island::Cpu | Island::Disk | Island::Network) => {
                self.st.top.clear();
                self.later(Tick::Stats, 0);
            }
            // Keep scheduler queries off the critical path at sign-in.
            What::Welcome(_) => self.st.autostart = crate::install::autostart(),
            What::Settings(Page::About) => {
                self.refresh_display_info();
                self.st.install_query = self.st.install_query.wrapping_add(1);
                let id = self.st.install_query;
                let link = self.link.clone();
                util::launch_thread(move || link.send(Msg::Installation(id, crate::install::inspect())));
            }
            What::Settings(Page::Layout) => {
                // An abandoned reset or drag never carries over to the next edit.
                self.st.editor.confirm = false;
                self.st.editor.drag = None;
                self.st.editor.display = self.st.displays.iter().find(|(m, k)| *m == self.st.monitor && self.st.cfg.bar.has_override(k)).map(|(_, k)| k.clone()).unwrap_or_default();
            }
            What::Settings(_) => {
                let c = &self.st.cfg;
                for (f, t) in [(Field::Name, &c.general.name), (Field::Font, &c.look.font)] {
                    self.st.drafts.insert(f, TextBox::new(t));
                }
                if matches!(w, What::Settings(Page::General)) {
                    self.st.autostart = crate::install::autostart();
                }
                if matches!(w, What::Settings(Page::Ai)) {
                    self.st.claude_ready = c.ai.claude && crate::install::claude_ready();
                }
            }
            _ => {}
        }
    }
    /// Close what is open. `back`: return the keyboard to whoever had it.
    pub fn close(&mut self, back: bool) {
        self.clear_tray_menu();
        self.close_menu();
        self.shown.tip = None;
        self.leave_panel();
        let Some(p) = self.shown.panel.take() else { return };
        self.set_field(None);
        if matches!(p.what, What::Welcome(_)) && !self.st.cfg.general.welcomed {
            self.set(|c| c.general.welcomed = true);
        }
        let _ = self.to.audio.send(audio::Cmd::Watch { sessions: false, microphone: false });
        self.focus = None;
        self.soft = false;
        self.switch_cursor = None;
        self.dirty |= topic::VIEW;
        self.later(Tick::Trim, 5000);
        let mine = wins::foreground();
        if back && self.before != 0 && self.screens.iter().any(|s| s.input == mine) {
            // The window that was in front may be the one that was just closed.
            let next = Some(self.before).filter(|w| wins::exists(*w)).or_else(|| self.st.wins.iter().find(|w| !w.minimized && wins::exists(w.hwnd)).map(|w| w.hwnd));
            if let Some(w) = next {
                wins::activate(w);
            }
        }
        self.before = 0;
    }
    pub fn forget_password(&mut self) {
        self.st.wifi_ask = None;
        self.st.drafts.remove(&Field::WifiPassword);
    }
    pub fn close_menu(&mut self) {
        if self.shown.menu.take().is_some() {
            self.later(Tick::Trim, 5000);
            self.focus = None;
            self.dirty |= topic::VIEW;
        }
    }
    pub fn open_menu(&mut self, what: What, monitor: isize, slot: Slot, x: f32, y: f32) {
        self.reset_panel_leave();
        self.clear_tray_menu();
        self.shown.tip = None;
        self.cancel(Tick::Tip);
        self.focus = None;
        let source = match slot {
            Slot::Bar(i) => Some(i),
            _ => None,
        };
        self.shown.menu = Some(Panel { what, monitor, from: rect(x, y, 0.0, 0.0), source });
        self.dirty |= topic::VIEW;
        if !self.run.hands_off {
            if let Some(h) = self.screen(monitor).map(|s| s.input) {
                if wins::foreground() != h {
                    self.before = wins::foreground();
                    win::focus(h);
                }
            }
        }
    }
    /// Whether this is already open, in any of its variants.
    pub fn is_open(&self, w: &What, monitor: isize) -> bool {
        self.shown.panel.as_ref().is_some_and(|p| p.monitor == monitor && (p.what == *w || matches!((&p.what, w), (What::Quick(_), What::Quick(_)))))
    }

    // Things that happen to the user.

    fn connect_notes(&mut self) {
        if self.to.notes.as_ref().is_none_or(|tx| tx.send(notify::Cmd::Look).is_err()) {
            self.notes_epoch = self.notes_epoch.wrapping_add(1);
            let epoch = self.notes_epoch;
            let link = self.link.clone();
            self.to.notes = Some(notify::start(std::sync::Arc::new(move |e| link.send(Msg::Notes(epoch, e)))));
        }
        self.after(Tick::NotificationWatch, 15_000);
    }

    fn sync_banners(&mut self) {
        let cfg = &self.st.cfg;
        let allow = bar_only(cfg, self.run, self.st.notes_ready) && self.st.uses(Island::Pill);
        self.banners.update(allow);
    }

    fn notes(&mut self, e: notify::Event) {
        if self.to.notes.is_none() {
            // Read before they were switched off.
            return;
        }
        let has_list = matches!(e, notify::Event::All(..));
        match e {
            notify::Event::Denied | notify::Event::Unavailable => {
                self.banners.update(false);
                self.st.notes_ready = false;
                self.st.notes_denied = matches!(e, notify::Event::Denied);
                if self.st.notes_denied {
                    self.st.notes.clear();
                    self.st.icons.borrow_mut().retain(|k, _| !k.starts_with(FACE));
                    self.st.toast = None;
                    self.st.code = None;
                    self.said.0.clear();
                    self.dirty |= topic::PILL;
                }
                self.after(Tick::NotificationWatch, 15_000);
                self.dirty |= topic::NOTES;
                return;
            }
            notify::Event::Ready => {}
            notify::Event::All(v, new) => {
                self.st.notes = v;
                self.st.new_badges(&new);
                // Pictures of people go when their messages do.
                let notes = &self.st.notes;
                self.st.icons.borrow_mut().retain(|k, _| k.strip_prefix(FACE).is_none_or(|p| notes.iter().any(|n| n.face.as_ref().is_some_and(|f| f.path == p))));
                let fresh: Vec<_> = self.st.notes.iter().filter(|n| new.contains(&n.id) && !self.st.cfg.alerts.muted.contains(&n.aumid)).cloned().collect();
                for n in fresh.into_iter().rev() {
                    self.toast(n);
                }
            }
        }
        if !self.st.notes_ready || has_list {
            self.dirty |= topic::NOTES;
        }
        self.st.notes_ready = true;
        self.st.notes_denied = false;
        self.later(Tick::NotificationWatch, 15_000);
        self.sync_banners();
    }
    pub fn quiet(&self) -> bool {
        self.st.cfg.alerts.do_not_disturb || self.st.timer.as_ref().is_some_and(|t| t.focus && t.paused.is_none())
    }
    /// Let the pill say something.
    pub fn toast(&mut self, n: notify::Note) {
        // The same thing said twice: by a program and by the phone, or as a balloon that Windows
        // turns into a notification.
        let text = format!("{}\n{}", n.title, n.body);
        let again = self.said.0 == text && self.said.1.elapsed() < Duration::from_secs(4);
        self.said = (text, Instant::now());
        if again || self.told_by_shot(&n.aumid) {
            return;
        }
        // The agents of T3 Code are told about by `agents`, which knows the thread.
        if self.st.cfg.alerts.agents != Agents::Off && self.st.t3().is_some_and(|a| a.id == self.st.sender(&n)) {
            return;
        }
        let secs = Duration::from_secs(self.st.cfg.alerts.seconds as u64);
        if self.st.cfg.alerts.codes {
            if let Some(d) = desktop_bar_core::codes::find(&self.said.0) {
                let from = if n.title.is_empty() { n.app.clone() } else { n.title.clone() };
                self.st.code = Some(Code { digits: d, from, copied: false, until: Instant::now() + CODE });
                self.dirty |= topic::PILL;
                return;
            }
        }
        if self.st.cfg.alerts.in_pill && !self.quiet() {
            // Only newly accepted sender notifications belong over a game.
            // Keep codes, clipboard previews and local status out of this path.
            if let Some(screen) = self.screens.iter_mut().find(|s| Some(s.m.id) == self.game_display && s.reveal.watching() && s.side == Side::Gone) {
                if self.visible && !self.snip.active() && !self.st.cfg.alerts.muted.contains(&n.aumid) && crate::game_note::safe_preview(&self.said.0) {
                    let _ = screen.game_note(&self.st, &n, self.motion);
                }
                return;
            }
            self.st.toast = Some(Toast { note: n, until: Instant::now() + secs, to: To::Sender });
            self.dirty |= topic::NOTES;
        }
    }
    /// A message of our own.
    pub fn say(&mut self, title: &str, body: &str) {
        let n = notify::Note { id: 0, app: desktop_bar_core::APP.into(), aumid: String::new(), title: title.into(), body: body.into(), at: util::now(), face: None, link: None };
        self.st.toast = Some(Toast { note: n, until: Instant::now() + Duration::from_secs(self.st.cfg.alerts.seconds as u64), to: To::Sender });
        crate::uia::announce(self, &format!("{title} {body}"));
        self.dirty |= topic::NOTES;
    }
    /// Whether the tray icons are shown in a panel, which has the keyboard. On the bar they leave it where it is.
    fn tray_in_panel(&self) -> bool {
        self.panel() == Some(&What::Quick(Quick::Main))
    }
    /// A tray app can only take focus for its menu if the foreground app grants it. Until the menu is gone the bar stays
    /// below it.
    pub fn begin_tray_menu(&mut self, input: isize, window: isize, pid: u32) {
        if pid == 0 || self.run.hands_off {
            return;
        }
        let panel = self.tray_in_panel();
        if panel && wins::foreground() != input {
            win::focus(input);
        }
        self.tray_menu = Some(TrayMenu { window, pid, input, focus: MenuFocus::Waiting });
        // On the bar nothing waits to be closed, so a slow program may take its time.
        self.later(Tick::TrayMenu, if panel { 500 } else { 3000 });
    }

    pub fn resume_tray_input(&mut self, input: isize) {
        if !self.run.hands_off && self.tray_in_panel() && self.tray_menu.as_ref().is_some_and(|menu| menu.input == input) && wins::foreground() != input {
            win::focus(input);
        }
    }

    /// Is the menu of a tray icon open, or about to be? The bar does not leave from under it.
    fn in_tray_menu(&self) -> bool {
        self.tray_menu.as_ref().is_some_and(|m| matches!(m.focus, MenuFocus::Waiting) || wins::menu_of(m.pid, |h| self.st.wins.iter().any(|w| w.hwnd == h)))
    }
    fn clear_tray_menu(&mut self) {
        self.tray_menu = None;
        self.cancel(Tick::TrayMenu);
    }

    fn tray_foreground(&mut self, settled: bool) {
        let Some(menu) = &mut self.tray_menu else { return };
        let front = wins::foreground();
        let foreground = if front == menu.input {
            Foreground::Panel
        } else if wins::pid(util::hwnd(front)) == menu.pid {
            Foreground::Owner
        } else {
            Foreground::Elsewhere
        };
        match menu.focus.change(foreground, settled, wins::exists(menu.window)) {
            tray_menu::Action::KeepWaiting => {}
            tray_menu::Action::TrackOwner => {
                menu.focus = MenuFocus::App;
                self.cancel(Tick::TrayMenu);
            }
            tray_menu::Action::WaitForExit => self.later(Tick::TrayMenu, 120),
            tray_menu::Action::Clear => self.clear_tray_menu(),
            tray_menu::Action::Close => self.close(false),
            tray_menu::Action::Restore => {
                let input = menu.input;
                self.clear_tray_menu();
                if self.tray_in_panel() {
                    win::focus(input);
                }
            }
        }
    }

    fn tray(&mut self, e: tray::Event) {
        match e {
            tray::Event::Icons(v) => {
                let mut icons = self.st.icons.borrow_mut();
                icons.retain(|k, _| !k.starts_with("tray:"));
                for (i, t) in v.iter().enumerate() {
                    let b = t.image.as_ref().map(|p| Bitmap::new(p.w, p.h, p.bgra.clone()));
                    icons.insert(format!("tray:{i}"), b);
                }
                drop(icons);
                self.st.tray = v;
                self.dirty |= topic::TRAY;
            }
            tray::Event::Balloon { .. } if !self.st.cfg.alerts.codes && !self.st.cfg.alerts.in_pill => (),
            tray::Event::Balloon { hwnd, title, body } => {
                let exe = self.st.tray.iter().find(|i| i.hwnd == hwnd).and_then(|i| util::process_path(tray::owner_pid(i))).unwrap_or_default();
                let id = self.st.apps.iter().find(|a| a.target.eq_ignore_ascii_case(&exe)).map_or(exe, |a| a.id.clone());
                if !self.st.cfg.alerts.muted.contains(&id) {
                    let app = self.st.app_name(&id);
                    self.toast(notify::Note { id: 0, app, aumid: id, title, body, at: util::now(), face: None, link: None });
                }
            }
        }
    }
    /// Say when a limit is nearly used up, and when it is back.
    fn limits(&mut self) {
        let now = util::now();
        let seats = usage::seats(&self.st.cfg.ai, &self.st.accounts);
        let mut news = vec![];
        for (p, seat) in self.st.accounts.iter().zip(seats) {
            for w in &p.windows {
                let is = w.current(now);
                let was = self.used_up.insert((p.id.clone(), w.label.clone(), w.length), is.used);
                if let Some(t) = was.and_then(|was| usage::turn(was, is.used)).filter(|_| seat != Seat::Hidden) {
                    news.push((p.name.clone(), t, is));
                }
            }
        }
        if self.st.cfg.ai.warn && !self.quiet() {
            for (name, t, w) in news {
                let what = crate::views::widgets::window_name(&w);
                let limit = |used| crate::views::bar::limit(&self.st.cfg.ai, used);
                match t {
                    Turn::NearlyOut if w.resets_at > now => self.say(
                        &format!("{name}: {}", tr("limit nearly used up")),
                        &format!("{what}: {}, {}", limit(w.used), tr("resets in {}").replace("{}", &desktop_bar_core::i18n::span(w.resets_at - now))),
                    ),
                    Turn::NearlyOut => self.say(&format!("{name}: {}", tr("limit nearly used up")), &format!("{what}: {}", limit(w.used))),
                    Turn::Fresh => self.say(&format!("{name}: {}", tr("limit is back")), &what),
                }
            }
        }
    }
    /// Agents have moved on. What matters most is told, unless the user is looking at T3 Code anyway.
    fn agents(&mut self, now: Option<Vec<Agent>>) {
        let was = std::mem::replace(&mut self.st.agents, now);
        self.dirty |= topic::APPS | topic::PILL;
        let (Some(was), Some(now)) = (was, &self.st.agents) else { return };
        let mut news = desktop_bar_core::agents::news(&was, now);
        news.retain(|a| a.phase.wanted(self.st.cfg.alerts.agents));
        let Some(a) = news.into_iter().max_by_key(|a| (a.phase.waits(), a.phase == Phase::Failed)).cloned() else { return };
        let app = self.st.t3().map_or(String::new(), |a| a.id.clone());
        let looking = !app.is_empty() && self.st.owner.get(&self.st.active) == Some(&app);
        if looking || self.quiet() {
            return;
        }
        let body = [crate::views::bar::doing(a.phase), a.project.as_str()].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" · ");
        self.say(&a.title, &body);
        if let Some(t) = &mut self.st.toast {
            (t.note.app, t.note.aumid, t.to) = ("T3 Code".into(), app, To::Thread(a.id));
        }
    }
    fn arrived(&mut self) {
        let kept = file("timer.json");
        if kept.exists() {
            let t: KeptTimer = store::load(&kept);
            let _ = std::fs::remove_file(kept);
            if let Some(ms) = t.now(util::now()) {
                let left = Duration::from_millis(ms as u64);
                self.st.timer = Some(Timer { total: t.total, ends: Instant::now() + left, paused: t.paused.then_some(left), focus: t.focus });
            }
        }
    }
    /// A timer goes on in the next copy.
    fn keep_timer(&self) {
        if let Some(t) = &self.st.timer {
            let t = KeptTimer { total: t.total, left: t.left().as_millis() as i64, at: util::now(), paused: t.paused.is_some(), focus: t.focus };
            let _ = store::save(&file("timer.json"), &t);
        }
    }

    fn timer_done(&mut self) {
        let Some(t) = self.st.timer.take() else { return };
        unsafe {
            let _ = windows::Win32::System::Diagnostics::Debug::MessageBeep(MB_ICONASTERISK);
        }
        let len = desktop_bar_core::i18n::exact(t.total);
        self.say(if t.focus { tr("Focus is over") } else { tr("Time is up") }, &len);
        self.dirty |= topic::TIMER;
    }

    fn sync_readers(&self) {
        let cfg = &self.st.cfg;
        os::clipboard::watch(self.host, cfg.feeds.clipboard);
        keys::set_snip_tracking(cfg.feeds.clipboard && cfg.alerts.shots);
        tray::set_balloons(cfg.alerts.in_pill || cfg.alerts.codes);
    }

    pub fn screenshot(&mut self) {
        self.close(false);
        util::thread("snip", || {
            // Let the bar collapse before Windows freezes the display.
            std::thread::sleep(Duration::from_millis(230));
            util::open("ms-screenclip:");
        });
    }

    // Settings and files.

    /// Change the settings and do whatever follows from the change.
    pub fn set(&mut self, f: impl FnOnce(&mut Config)) {
        let was = self.st.cfg.clone();
        f(&mut self.st.cfg);
        self.st.cfg.repair();
        let now = self.st.cfg.clone();
        if was.bar.auto_close_panels != now.bar.auto_close_panels {
            self.reset_panel_leave();
        }
        if was == now {
            return;
        }
        if self.st.style_undo.is_some() && desktop_bar_core::preset::BarStyle::capture(&was) != desktop_bar_core::preset::BarStyle::capture(&now) {
            self.st.style_undo = None;
        }
        self.unsaved.config = true;
        self.after(Tick::Save, 400);
        if was.home.media != now.home.media {
            let _ = self.to.media.send(media::Cmd::Enabled(now.home.media));
            if !now.home.media {
                self.st.track = None;
                self.st.players.clear();
                self.st.cover = None;
                // Stop the level meter immediately, even before the next paint.
                if self.listening.take().is_some() {
                    audio::stop_listening();
                }
                self.st.levels = [0.0; audio::BANDS];
            }
        }
        if was.home.spectrum && !now.home.spectrum {
            if self.listening.take().is_some() {
                audio::stop_listening();
            }
            self.st.levels = [0.0; audio::BANDS];
        }
        if was.look != now.look || was.general.language != now.general.language {
            if was.look.font != now.look.font {
                self.gfx.shared.set_family(&now.look.font);
            }
            self.look();
            if was.look.glass != now.look.glass {
                self.wallpaper();
            }
            self.after(Tick::Restyle, 25);
        }
        let rebuild = was.general.size != now.general.size || was.bar.edge != now.bar.edge || was.bar.all_screens != now.bar.all_screens;
        let placement = was.bar.reserve_space != now.bar.reserve_space || was.bar.hide != now.bar.hide || was.general.replace_taskbar != now.general.replace_taskbar;
        if placement && !rebuild {
            self.hold_displays();
        }
        if (rebuild || placement) && was.bar.reserve_space && was.bar.hide == Hide::Never && was.general.replace_taskbar {
            self.remember_strips(was.bar.edge);
        }
        if rebuild {
            let open = self.shown.panel.clone();
            self.start_over();
            // Stay in the settings while trying things out.
            if let Some(p) = open {
                self.open(p.what, Some(p.monitor), None);
            }
        }
        let g = |c: &Config| {
            let g = &c.general;
            (g.win_key, g.alt_tab, g.media_keys, g.clips_key && c.feeds.clipboard, c.home.notifications)
        };
        if was.general.alt_tab && !now.general.alt_tab {
            self.switch_order = Default::default();
        }
        if was.general.replace_taskbar != now.general.replace_taskbar {
            self.take_over();
            self.look_around();
        } else {
            if g(&was) != g(&now) {
                self.take_keys();
            }
            if !rebuild && placement {
                self.look_around();
                self.reserve();
            }
        }
        self.sync_screen_activity();
        self.sync_batteries();
        if was.general.auto_update != now.general.auto_update {
            self.st.updates.reset();
            self.cancel(Tick::Updates);
            self.cancel(Tick::ApplyUpdate);
            if self.st.toast.as_ref().is_some_and(|t| t.to == To::Update) {
                self.st.toast = None;
            }
            if now.general.auto_update && !self.run.trial && !self.run.hands_off {
                self.after(Tick::Updates, 0);
            }
        }
        if was.feeds.clipboard != now.feeds.clipboard {
            self.clipboard_epoch = self.clipboard_epoch.wrapping_add(1);
            if now.feeds.clipboard {
                match crate::private_store::load() {
                    Ok(pins) => self.st.stash = pins,
                    Err(_) => {
                        self.st.cfg.feeds.clipboard = false;
                        self.take_over();
                        self.say(tr("Stash"), tr("That did not work"));
                        return;
                    }
                }
            }
            if !now.feeds.clipboard {
                self.save();
                if !self.unsaved.stash {
                    self.st.stash = Default::default();
                } else {
                    self.st.stash = self.st.stash.pinned();
                }
                self.forget_clips();
                crate::private_store::end_session();
            }
        }
        if was.history != now.history || was.feeds.clipboard != now.feeds.clipboard {
            self.st.stash.set_limits(now.history, util::now());
        }
        if !rebuild {
            let mut added = false;
            for s in &self.screens {
                let key = self.st.display_key(s.m.id);
                let before = was.bar.order_on(key).contains(&Island::Bin);
                let after = now.bar.order_on(key).contains(&Island::Bin);
                added |= !before && after;
                match (was.feeds.clipboard || before, now.feeds.clipboard || after) {
                    (false, true) => crate::drop::accept(s.input),
                    (true, false) => crate::drop::refuse(s.input),
                    _ => {}
                }
            }
            if added {
                self.after(Tick::Bin, 0);
            } else if !self.st.uses(Island::Bin) {
                self.cancel(Tick::Bin);
            }
        }
        if was.alerts != now.alerts || was.feeds.clipboard != now.feeds.clipboard {
            self.sync_readers();
            if !now.alerts.codes {
                self.st.code = None;
            }
            if !now.alerts.in_pill {
                self.st.toast = None;
            }
        }
        if !now.alerts.shots || !now.feeds.clipboard {
            self.drop_shot();
        }
        if now.reads_notifications() != self.to.notes.is_some() {
            self.cancel(Tick::NotificationWatch);
            self.to.notes = None;
            self.st.notes_ready = false;
            if now.reads_notifications() {
                self.connect_notes();
            }
            self.st.notes.clear();
            self.st.icons.borrow_mut().retain(|k, _| !k.starts_with(FACE));
            self.said.0.clear();
            self.st.notes_denied = false;
        }
        self.sync_banners();
        if was.alerts.agents != now.alerts.agents {
            self.after(Tick::Agents, 0);
        }
        if was.ai != now.ai {
            self.st.accounts.clear();
            self.st.found = Default::default();
            self.after(Tick::Limits, 0);
        }
        if was.bar.pins != now.bar.pins || was.bar.hidden_apps != now.bar.hidden_apps {
            self.windows();
        }
        if was.bar.pins != now.bar.pins || was.bar.start_pins != now.bar.start_pins {
            crate::search::pins_changed(&mut self.st);
        }
        if (was.bar.order != now.bar.order || was.bar.layouts != now.bar.layouts || was.bar.disk != now.bar.disk) && self.st.uses(Island::Disk) {
            self.later(Tick::Stats, 0);
        }
        if was.bar.icons != now.bar.icons || was.bar.magnify != now.bar.magnify || was.bar.icon_size != now.bar.icon_size {
            self.after(Tick::Restyle, 0);
        }
        self.dirty = topic::ALL;
    }

    pub fn save(&mut self) {
        let u = std::mem::take(&mut self.unsaved);
        let st = &self.st;
        let mut ok = true;
        if u.config {
            ok &= st.cfg.save(&file("config.toml")).is_ok();
        }
        if u.todos {
            ok &= store::save(&file("todos.json"), &st.todos).is_ok();
        }
        if u.own {
            ok &= store::save(&file("events.json"), &st.own).is_ok();
        }
        if u.stash {
            ok &= crate::private_store::save(&st.stash).is_ok();
        }
        if u.screen {
            ok &= store::save(&file("screen.json"), &st.screen).is_ok();
        }
        if !ok {
            // The disk may be full or busy; what is not written yet is not forgotten.
            self.unsaved = u;
            self.later(Tick::Save, 30_000);
        }
    }

    pub fn quit(&mut self) {
        self.set_admin_key(false);
        win::retiring();
        self.quit = true;
    }

    fn virtual_frames(&self) -> Vec<wins::VirtualFrame> {
        let mut frames = Vec::new();
        if self.st.win11 && self.reserves_space() && !self.run.hands_off {
            for screen in &self.screens {
                let id = screen.m.id;
                let Some(&game) = self.presentations.get(&id) else { continue };
                let owner = wins::pid(util::hwnd(game));
                if owner == 0 || screen.reserved() {
                    continue;
                }
                let strip = edge_offset(self.st.cfg.bar.edge, screen.strip_height());
                for win in self.st.wins.iter().filter(|win| win.monitor == id && win.hwnd != game) {
                    if let Some(frame) = wins::VirtualFrame::capture(win, strip, owner, &self.st.cfg.games.exes) {
                        frames.push(frame);
                    }
                }
            }
        }
        frames
    }

    fn leave(&mut self) {
        self.set_admin_key(false);
        win::retiring();
        self.frame_edges.refresh([]);
        self.banners.update(false);
        self.screen_time();
        self.keep_timer();
        os::clipboard::watch(self.host, false);
        keys::set_snip_tracking(false);
        tray::set_balloons(false);
        self.save();
        if self.st.cfg.feeds.clipboard {
            crate::private_store::end_session();
        }
        audio::stop_listening();
        keys::stop();
        tray::stop();
        let frames = self.virtual_frames();
        // ABM_REMOVE needs its registered HWND to still exist.
        for s in &mut self.screens {
            s.forget_strip();
        }
        if !self.run.trial {
            taskbar::finish(Duration::from_millis(300));
        }
        self.screens.clear();
        if !self.run.trial {
            taskbar::give_back(Duration::from_secs(2));
            for frame in frames {
                frame.restore();
            }
        }
    }

    // For the parts of the program that live in other files.

    pub fn link_host(&self) -> isize {
        self.host
    }
    /// Whose keyboard it was before a panel took it, or 0.
    pub fn before(&self) -> isize {
        self.before
    }
}

/// Only a persistent replacement bar on Windows 11 needs the extra lookup.
fn keep_presentation(win11: bool, reserve: bool, visible: Option<isize>, background: impl FnOnce() -> Option<isize>) -> Option<isize> {
    if win11 && reserve {
        visible.or_else(background)
    } else {
        None
    }
}

/// Only a confirmed presentation that already fits with a settled strip
/// may keep it. A missing or displaced edge still follows the release path.
fn can_retain_edge(presentation: Option<isize>, settled: impl FnOnce() -> bool, spans: impl FnOnce(isize) -> bool) -> bool {
    presentation.is_some_and(|h| settled() && spans(h))
}

/// On a display without a safe, existing reservation, keep the work area
/// at monitor size until the last full-size borderless client leaves.
fn yield_edge(id: isize, covered: &[isize], presentations: &HashMap<isize, isize>) -> bool {
    covered.contains(&id) || presentations.contains_key(&id)
}

/// A disappearing HWND is not permission to resize a game. Allow a brief
/// handoff to its successor without preserving a stale HWND or resetting
/// the deadline every time a window event is delivered.
fn return_deadline(now: Instant, previous: Option<Instant>, had_presentation: bool, needs_registration: bool) -> Option<Instant> {
    if !needs_registration {
        return None;
    }
    let due = previous.or_else(|| had_presentation.then(|| now + Duration::from_millis(220)))?;
    (now < due).then_some(due)
}

/// Hide the visual and input windows immediately, but wait for a second
/// sample before changing the work area for an ambiguous fullscreen window.
/// Known games and displaced borderless apps need their edge immediately.
fn strip_deadline(now: Instant, previous: Option<Instant>, reserved_full: bool, immediate: bool) -> Option<Instant> {
    if !reserved_full || immediate {
        return None;
    }
    let due = previous.unwrap_or(now + Duration::from_millis(120));
    (now < due).then_some(due)
}

/// Signed physical displacement, using the same rounding as Overlay::reserve.
fn edge_offset(edge: Edge, height: i32) -> i32 {
    if edge == Edge::Top {
        height
    } else {
        -height
    }
}

/// Whether Desktop Bar should step aside for a game.
/// While already stepped aside, keep hands off as long as a native Windows shell overlay (Start
/// menu, Search, Task View) holds foreground focus so a second `Win` press closes the native menu
/// instead of opening Desktop Bar's bar and Start menu underneath it.
fn step_aside_game(enabled: bool, was_game: bool, covered: bool, front_is_game: bool, front_is_shell_overlay: bool) -> bool {
    enabled && (covered && front_is_game || was_game && front_is_shell_overlay)
}

/// Start the interface and stay in it until the end.
pub fn start(run: Run, previous: Option<crate::restart::Previous>) -> Result<()> {
    unsafe { RoInitialize(RO_INIT_SINGLETHREADED)? };
    // Animations need it for as long as the thread runs.
    let _queue =
        unsafe { CreateDispatcherQueueController(DispatcherQueueOptions { dwSize: size_of::<DispatcherQueueOptions>() as u32, threadType: DQTYPE_THREAD_CURRENT, apartmentType: DQTAT_COM_STA })? };
    // For dragging things onto the bar.
    unsafe { windows::Win32::System::Ole::OleInitialize(None)? };
    let mut app = App::new(run)?;
    if let Some(previous) = previous {
        previous.retire();
        crate::install::repair_startup();
        app.say(desktop_bar_core::APP, &format!("{} · {}", tr("Up to date"), env!("CARGO_PKG_VERSION")));
    }
    app.main_loop();
    Ok(())
}

/// Only large working sets warrant paging cold data back out. Leave room
/// for normal idle variation and avoid page churn when reopening panels.
fn reclaim_at(now: Instant, last: Option<Instant>, private: Option<usize>) -> Option<Instant> {
    const MIB: usize = 1024 * 1024;
    let limit = if last.is_none() { 26 } else { 28 };
    if private? < limit * MIB {
        return None;
    }
    Some(last.map_or(now, |t| (t + Duration::from_secs(120)).max(now)))
}

fn active_levels(listening: bool, playing: bool, incoming: [f32; os::audio::BANDS]) -> Option<[f32; os::audio::BANDS]> {
    (listening && playing).then_some(incoming)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_gap_in_a_presentation_does_not_bounce_the_work_area() {
        let t = Instant::now();
        assert_eq!(return_deadline(t, None, false, true), None);
        let due = return_deadline(t, None, true, true).unwrap();
        assert_eq!(return_deadline(t + Duration::from_millis(60), Some(due), false, true), Some(due));
        assert_eq!(return_deadline(t, Some(due), false, false), None);
        assert_eq!(return_deadline(due, Some(due), false, true), None);
        assert_eq!(return_deadline(t, None, true, false), None);
    }

    #[test]
    fn copy_can_reveal_a_hidden_island_without_other_alerts() {
        let mut st = State::new(Default::default(), os::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None });
        st.cfg.bar.hide = Hide::Always;
        st.cfg.feeds.clipboard = true;
        st.copy_until = Some(Instant::now() + Duration::from_secs(1));
        assert!(App::news(&st));
        st.cfg.alerts.do_not_disturb = true;
        assert!(!App::news(&st));
        st.cfg.alerts.do_not_disturb = false;
        st.copy_until = Some(Instant::now());
        assert!(!App::news(&st));
    }

    #[test]
    fn desktop_click_only_retries_the_same_blocking_game_once() {
        let started = Instant::now();
        let check = DesktopCheck { monitor: 2, window: 80, pid: 5, front: 80, started };
        let t = started + Duration::from_millis(400);
        assert!(check.still_blocking(t, Some(80), 5, 80, false));
        assert!(check.still_blocking(t, Some(80), 5, 1, true));
        assert!(!check.still_blocking(t, None, 5, 1, true)); // Successful Show Desktop.
        assert!(!check.still_blocking(t, Some(81), 5, 80, false)); // Another fullscreen app.
        assert!(!check.still_blocking(t, Some(80), 5, 81, false)); // User switched tasks.
        assert!(!check.still_blocking(t, Some(80), 6, 80, false)); // Reused handle.
        assert!(!check.still_blocking(t + Duration::from_secs(1), Some(80), 5, 80, false));
    }
    #[test]
    fn a_second_heavy_panel_gets_one_delayed_recheck_without_reclaiming_small_sets() {
        let start = Instant::now();
        let closed = start + Duration::from_secs(15);
        let due = start + Duration::from_secs(120);
        let high = Some(38 * 1024 * 1024);
        let low = Some(21 * 1024 * 1024);
        assert_eq!(reclaim_at(start, None, high), Some(start));
        assert_eq!(reclaim_at(closed, Some(start), high), Some(due));
        assert_eq!(reclaim_at(due, Some(start), high), Some(due));
        // Windows may already have reclaimed the pages in the meantime.
        assert_eq!(reclaim_at(due, Some(start), low), None);
        assert_eq!(reclaim_at(closed, Some(start), low), None);
        assert_eq!(reclaim_at(due, Some(start), None), None);
    }

    #[test]
    fn windows_banners_need_live_access_explicit_opt_in_and_both_destinations() {
        let mut c = Config::default();
        let run = Run::default();
        c.alerts.in_pill = true;
        c.home.notifications = true;
        assert!(!bar_only(&c, run, true));
        c.alerts.bar_only = true;
        assert!(bar_only(&c, run, true));
        assert!(!bar_only(&c, run, false));
        assert!(!bar_only(&c, Run { trial: true, ..run }, true));
        assert!(!bar_only(&c, Run { hands_off: true, ..run }, true));
        c.home.notifications = false;
        assert!(!bar_only(&c, run, true));
        c.home.notifications = true;
        c.alerts.in_pill = false;
        assert!(!bar_only(&c, run, true));
    }
    #[test]
    fn clipping_holds_visibility_until_both_windows_and_focus_have_settled() {
        let mut hold = SnipHold::default();
        let now = Instant::now();
        assert!(!hold.active());
        assert!(hold.begin(1));
        assert!(!hold.begin(1));
        assert!(hold.begin(2));
        let later = hold.poll(now, |w| w == 2).unwrap();
        assert!(hold.active());
        let resume = hold.poll(later, |_| false).unwrap();
        assert!(resume > later && hold.active());
        assert!(hold.begin(3)); // a second snip during the grace period
        let next = hold.poll(resume, |_| true).unwrap();
        let end = hold.poll(next, |_| false).unwrap();
        assert!(hold.active());
        assert_eq!(hold.poll(end, |_| false), None);
        assert!(!hold.active());
    }

    #[test]
    fn snipping_keeps_default_placement_for_bottom_bars_and_trials() {
        assert!(lower_snipping_toolbar(Edge::Top, false));
        assert!(!lower_snipping_toolbar(Edge::Bottom, false));
        assert!(!lower_snipping_toolbar(Edge::Top, true));
    }

    #[test]
    fn display_rebuild_keeps_the_last_good_set_until_every_screen_is_ready() {
        let mut current = vec![1, 2];
        assert!(replace_screens(&mut current, std::iter::empty()).is_err());
        assert_eq!(current, [1, 2]);
        let failed = Err(windows::Win32::Foundation::E_FAIL.into());
        assert!(replace_screens(&mut current, [Ok(3), failed].into_iter()).is_err());
        assert_eq!(current, [1, 2]);
        replace_screens(&mut current, [Ok(4)].into_iter()).unwrap();
        assert_eq!(current, [4]);
    }

    #[test]
    fn only_preserve_a_work_area_that_already_coexists_with_a_fullscreen_client() {
        // No Win11 presentation record on Win10. Don't look at another monitor.
        assert!(!can_retain_edge(None, || panic!(), |_| panic!()));
        // Starting the bar mid-game, Explorer resets and pending placements.
        assert!(!can_retain_edge(Some(101), || false, |_| panic!()));
        // A game using just the work area, or offset by it, must get the edge back.
        assert!(!can_retain_edge(Some(101), || true, |_| false));
        for visible in [true, false, true, false] {
            let p = keep_presentation(true, true, visible.then_some(101), || Some(101));
            assert!(can_retain_edge(p, || true, |h| h == 101));
        }
    }

    #[test]
    fn switching_to_a_regular_app_shows_the_bar_without_reserving_the_games_edge() {
        let mut presentations = HashMap::new();
        let game = 101;
        for active in [true, false, true, false] {
            let covered = if active { vec![1] } else { vec![] };
            let hwnd = keep_presentation(true, true, active.then_some(game), || {
                assert!(!active);
                Some(game)
            });
            presentations.insert(1, hwnd.unwrap());
            assert_eq!(covered.contains(&1), active);
            assert!(yield_edge(1, &covered, &presentations));
            assert!(!yield_edge(2, &covered, &presentations));
        }
        assert!(keep_presentation(true, true, None, || None).is_none());
        presentations.clear();
        assert!(!yield_edge(1, &[], &presentations));
    }

    #[test]
    fn windows_10_and_unreserved_bars_keep_the_original_visibility_policy() {
        for (win11, reserve) in [(false, true), (false, false), (true, false)] {
            for visible in [Some(101), None] {
                assert_eq!(keep_presentation(win11, reserve, visible, || panic!("unexpected background scan")), None);
            }
            assert!(yield_edge(1, &[1], &HashMap::new()));
            assert!(!yield_edge(1, &[], &HashMap::new()));
        }
    }

    #[test]
    fn first_frames_keep_the_work_area_until_fullscreen_is_confirmed() {
        let now = Instant::now();
        let first = strip_deadline(now, None, true, false).unwrap();
        let tick = now + Duration::from_millis(16);
        assert_eq!(strip_deadline(tick, Some(first), true, false), Some(first));
        assert_eq!(strip_deadline(tick, Some(first), false, false), None);
        assert_eq!(strip_deadline(first, Some(first), true, false), None);
        assert_eq!(strip_deadline(now, None, true, true), None);
        assert_eq!(strip_deadline(now, None, false, false), None);
    }
    #[test]
    fn sign_in_can_precede_explorer_and_repeated_broadcasts_keep_the_work_area() {
        let bar = (72, 1432);
        assert_eq!(explorer_change(None, None), ExplorerChange::Wait);
        assert_eq!(explorer_change(None, Some(bar)), ExplorerChange::Attach(bar));
        assert_eq!(explorer_change(Some(bar), Some(bar)), ExplorerChange::Check);
        assert_eq!(explorer_change(Some(bar), None), ExplorerChange::Wait);
        // Either a recreated taskbar or a restarted process needs a new registration.
        for next in [(85, bar.1), (bar.0, 2492)] {
            assert_eq!(explorer_change(Some(bar), Some(next)), ExplorerChange::Attach(next));
            assert_eq!(explorer_change(Some(next), Some(next)), ExplorerChange::Check);
        }
    }
    #[test]
    fn fullscreen_correction_matches_the_scaled_appbar() {
        use desktop_bar_core::config::Size;
        let normal = crate::layout::Band::new(Size::Normal);
        let small = crate::layout::Band::new(Size::Small);
        assert_eq!(small.pixels(Size::Small.factor()), 51);
        for (dpi, expected) in [(1.0, 30), (1.25, 38), (1.5, 45), (1.75, 53), (2.0, 60)] {
            let strip = crate::layout::Band::new(Size::Veyqn).pixels(dpi * Size::Veyqn.factor());
            assert_eq!(edge_offset(Edge::Top, strip), expected);
            assert_eq!(edge_offset(Edge::Bottom, strip), -expected);
        }
        assert_eq!(edge_offset(Edge::Top, normal.pixels(1.0)), 58);
        assert_eq!(edge_offset(Edge::Bottom, normal.pixels(1.0)), -58);
        assert_eq!(edge_offset(Edge::Top, normal.pixels(1.25)), 73);
        assert_eq!(edge_offset(Edge::Bottom, normal.pixels(1.5)), -87);
        assert_eq!(edge_offset(Edge::Top, normal.pixels(2.0)), 116);
    }
    #[test]
    fn step_aside_survives_native_start_menu_until_focus_leaves() {
        // Enter game mode when a fullscreen game covers a screen.
        assert!(step_aside_game(true, false, true, true, false));
        // Native Start opens over a borderless fullscreen game (still covered) -> stay stepped aside.
        assert!(step_aside_game(true, true, true, false, true));
        // Native Start opens after an exclusive fullscreen game minimizes (not covered) -> stay stepped aside.
        assert!(step_aside_game(true, true, false, false, true));
        // Focus leaves native Start for the desktop or a regular app -> exit game mode.
        assert!(!step_aside_game(true, true, false, false, false));
        assert!(!step_aside_game(true, true, true, false, false));
        // Native Start opened outside a game (or over a non-game fullscreen video) -> never enter game mode.
        assert!(!step_aside_game(true, false, false, false, true));
        assert!(!step_aside_game(true, false, true, false, true));
        // Disabling the setting exits game mode immediately even while native Start is open.
        assert!(!step_aside_game(false, true, true, true, false));
        assert!(!step_aside_game(false, true, true, false, true));
    }
    #[test]
    fn stale_levels_after_pause_are_ignored() {
        let live = [0.7; audio::BANDS];
        assert_eq!(active_levels(true, true, live), Some(live));
        assert_eq!(active_levels(false, false, live), None);
        assert_eq!(active_levels(true, false, live), None);
        assert_eq!(active_levels(false, true, live), None);
    }
    fn bat(percent: u8, charging: bool, plugged: bool, saver: bool, minutes: Option<u32>) -> power::Battery {
        power::Battery { percent, charging, plugged, saver, minutes }
    }

    #[test]
    fn power_source_changed_tracks_ac_saver_and_presence() {
        let dc = Some(bat(80, false, false, false, Some(240)));
        let ac = Some(bat(80, false, true, false, Some(240)));
        assert!(power_source_changed(dc, ac));
        assert!(power_source_changed(ac, dc));

        let dc_saver = Some(bat(80, false, false, true, Some(240)));
        assert!(power_source_changed(dc, dc_saver));
        assert!(power_source_changed(dc_saver, dc));

        assert!(power_source_changed(None, dc));
        assert!(power_source_changed(dc, None));
    }

    #[test]
    fn power_source_changed_ignores_level_charging_or_none() {
        let base = Some(bat(80, false, false, false, Some(240)));
        assert!(!power_source_changed(base, Some(bat(79, false, false, false, Some(240)))));
        assert!(!power_source_changed(base, Some(bat(80, false, false, false, Some(230)))));
        assert!(!power_source_changed(base, Some(bat(80, true, false, false, Some(240)))));
        assert!(!power_source_changed(base, Some(bat(81, true, false, false, None))));
        assert!(!power_source_changed(None, None));
    }
}
