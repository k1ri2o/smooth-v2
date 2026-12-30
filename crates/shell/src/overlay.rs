//! One screen: its two windows, the islands and whatever is open above them.
use crate::clips::Flight;
use crate::layout;
use crate::state::*;
use crate::surface::{px, Cx, Place, Surface};
use crate::ui::{Ctx, Spot};
use crate::views;
use crate::win;
use desktop_bar_compose::parts::{Frame, Lens};
use desktop_bar_compose::play::{Carrier, Held, Touch};
use desktop_bar_compose::{Backdrop, Bitmap, Gfx, Glass, GlassStyle, Layer, Shape, Thumbs};
use desktop_bar_core::config::{Edge, Island};
use desktop_bar_core::{rect, Rect};
use desktop_bar_motion::Motion;
use desktop_bar_platform::taskbar::Strip;
use desktop_bar_platform::util::Monitor;
use desktop_bar_platform::wins::Landing;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;

/// Something open on a screen.
#[derive(Clone, Debug, PartialEq)]
pub struct Panel {
    pub what: What,
    pub monitor: isize,
    /// What it belongs to: an island, a button, the point of a click.
    pub from: Rect,
    /// The actual bar surface that was clicked. None for keyboard or panel actions.
    pub source: Option<Island>,
}

/// Geometry belongs to an opening, not to a paint. A track, statistic,
/// tray pin or incoming message can change while a button is being pressed.
/// Hold the entire hit layout, including the resolved trigger, until dismissal.
/// Each display owns its own snapshot and rebuilds it on display changes.
struct OpenRow {
    panel: Panel,
    row: layout::Row,
    owner: Option<Island>,
    edge: Edge,
    screen: (f32, f32),
}

impl OpenRow {
    fn matches(&self, st: &State, ctx: Ctx, next: &Panel, owner: Option<Island>) -> bool {
        self.edge == st.cfg.bar.edge
            && self.owner == owner
            && self.screen == (ctx.w, ctx.h)
            && self.panel.monitor == next.monitor
            && self.panel.source == next.source
            && (self.panel.what == next.what || self.panel.continues(next.monitor, &next.what))
    }
}

// A button can move after another panel closes, a dock is scrolled, or
// widgets collapse. Resolve actions in the painted row of this display only.
fn opens(act: &Act, what: &What, dock: &crate::dock::Page) -> bool {
    match (act, what) {
        (Act::Toggle(What::Quick(Quick::Main)) | Act::Open(What::Quick(Quick::Main)), What::Quick(_)) => true,
        (Act::Toggle(target) | Act::Open(target), _) => target == what,
        (Act::App(id), What::Windows(app)) => id == app,
        (Act::Dock(crate::dock::Action::Show(page)), What::Widget(Island::Apps)) => page == dock,
        _ => false,
    }
}

fn button_in<'a>(row: Rect, buttons: impl Iterator<Item = (&'a Act, Rect)>, what: &What, dock: &crate::dock::Page) -> Option<Rect> {
    buttons.filter(|(act, _)| opens(act, what, dock)).map(|(_, r)| r.offset(row.x, row.y)).next()
}

// Only related views can animate inside an existing surface. A panel
// opened from a different button starts with its own glass and origin.
fn shares_glass(old: &What, next: &What) -> bool {
    old == next
        || matches!((old, next), (What::Quick(_), What::Quick(_)) | (What::Settings(_), What::Settings(_)) | (What::Welcome(_), What::Welcome(_)) | (What::Windows(_), What::Windows(_)))
        || views::flows(old, next)
}

impl Panel {
    pub fn continues(&self, monitor: isize, next: &What) -> bool {
        self.monitor == monitor && matches!((&self.what, next), (What::Quick(_), What::Quick(_)))
    }
    /// Only the user's switch selects floating placement. Width, overflow,
    /// an imported layout or a missing keyboard trigger cannot change it.
    fn expansion(&self, st: &State) -> Option<Island> {
        if st.cfg.bar.floating_panels {
            return None;
        }
        match (&self.what, self.source) {
            // Quick settings can come from the tray, and the same shortcut
            // can be exposed on another widget. Stay at the actual button.
            (What::Home | What::Quick(_), Some(button)) => Some(button),
            _ => panel_owner(&self.what),
        }
    }
    /// Closing an expanded panel can move the row of apps. Use the
    /// icon's new position, unless the click is still over that app or it is
    /// in the overflow panel and has no button in the row.
    fn follow_app<'a>(&mut self, row: Rect, buttons: impl Iterator<Item = (&'a Act, Rect)>) {
        if self.source != Some(Island::Apps) {
            return;
        }
        let What::Menu(Menu::App(id)) = &self.what else { return };
        for (act, r) in buttons {
            if matches!(act, Act::App(app) if app == id) {
                let icon = r.offset(row.x, row.y);
                if !icon.contains(self.from.x, self.from.y) {
                    self.from = rect(icon.cx(), icon.cy(), 0.0, 0.0);
                }
                break;
            }
        }
    }
}

/// A window taken from the bar by its picture, on its way to another place.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cargo {
    pub win: isize,
    /// The pointer, on the desktop, and where on the picture it holds it, in units of the interface.
    pub at: (i32, i32),
    pub grip: (f32, f32),
    /// The part of the desktop where letting go puts it back.
    pub home: Rect,
    /// Where it goes when it is let go now, if anywhere.
    pub to: Option<Landing>,
}

/// The island that normally expands, even when the panel is set to float.
pub fn panel_owner(w: &What) -> Option<Island> {
    match w {
        What::Home | What::Code | What::Shot | What::Clips => Some(Island::Pill),
        What::Quick(_) | What::Agenda | What::Weather => Some(Island::Status),
        What::Start | What::Windows(_) => Some(Island::Apps),
        What::Widget(i) => Some(*i),
        _ => None,
    }
}
pub fn in_the_middle(w: &What) -> bool {
    matches!(w, What::Settings(_) | What::Welcome(_) | What::Switcher)
}

/// How much of the bar a screen shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Here,
    /// Only the pill, because it has something to say.
    Pill,
    /// Nothing of it, but there is a panel in the middle of the screen.
    Panel,
    /// Nothing at all, and the window is gone too.
    Gone,
}

/// What decides about that.
#[derive(Clone, Copy, Debug, Default)]
pub struct Scene {
    /// The bar is not wanted right now.
    pub away: bool,
    /// The pointer called it back.
    pub revealed: bool,
    /// Something belonging to the bar is open.
    pub used: bool,
    pub middle: bool,
    pub news: bool,
}

/// Ignore brief changes in overlap while windows are moving or switching.
/// Each screen has its own deadline so a busy screen cannot delay another.
#[derive(Default)]
pub struct AutoHide {
    pub away: bool,
    change_at: Option<Instant>,
}
impl AutoHide {
    pub fn update(&mut self, now: Instant, away: bool, immediate: bool) -> Option<Instant> {
        if self.away != away && !immediate {
            let at = *self.change_at.get_or_insert(now + Duration::from_millis(120));
            if now < at {
                return Some(at);
            }
        }
        self.away = away;
        self.change_at = None;
        None
    }
}

impl Side {
    pub fn of(s: Scene) -> Side {
        match s {
            _ if !s.away || s.revealed || s.used => Side::Here,
            _ if s.news => Side::Pill,
            _ if s.middle => Side::Panel,
            _ => Side::Gone,
        }
    }
    pub fn shows(self, i: Island) -> bool {
        match self {
            Side::Here => true,
            Side::Pill => i == Island::Pill,
            Side::Panel | Side::Gone => false,
        }
    }
    /// A fullscreen app gets every pixel of its own monitor, even if Windows
    /// doesn't classify it as a game. An ordinary hidden bar keeps its edge.
    pub fn suspend_input(self, full: bool) -> bool {
        full && self == Side::Gone
    }
}

#[derive(Default, Clone)]
pub struct Shown {
    pub panel: Option<Panel>,
    pub menu: Option<Panel>,
    pub tip: Option<Panel>,
    /// The colour preview outlives hover and the bar itself.
    pub picker: Option<Panel>,
    /// Only the drag source knows what this monitor-local pointer position means.
    pub held: Option<(isize, Island, f32)>,
    pub cargo: Option<Cargo>,
}

impl Shown {
    fn held_on(&self, monitor: isize) -> Option<(Island, f32)> {
        self.held.and_then(|(id, island, x)| (id == monitor).then_some((island, x)))
    }
}

/// The layers of a screen, from the top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Menu,
    Sheet,
    Pop,
    Bar(Island),
}

pub struct Overlay {
    pub m: Monitor,
    pub scale: f32,
    band: layout::Band,
    pub ctx: Ctx,
    open_row: Option<OpenRow>,
    pub show: isize,
    pub input: isize,
    pub input_bounds: (i32, i32, i32, i32),
    /// Stable input origin for consecutive bottom menus.
    panel_top: Option<i32>,
    gfx: Rc<Gfx>,
    _target: DesktopWindowTarget,
    /// The islands, and what opens above them.
    bars: ContainerVisual,
    panels: ContainerVisual,
    touch: Touch,
    style: GlassStyle,
    wall: Option<Layer>,
    edge_wall: Layer,
    edge_visible: bool,
    lens: Lens,
    thumbs: Thumbs,
    thumbs_at: Option<Instant>,
    thumbs_for: Vec<(isize, Rect)>,
    thumb_sources: HashMap<isize, (u32, bool)>,
    strip: Option<Strip>,
    strip_due: Option<Instant>,
    pub bar: Vec<(Island, Surface)>,
    /// What takes each of them over the edge and back.
    carriers: Vec<(Island, Carrier)>,
    pop: Option<Surface>,
    sheet: Option<Surface>,
    menu: Option<Surface>,
    tip: Option<Surface>,
    /// The picture under the pointer, and the outline and the shade of the place the window goes to.
    cargo: Option<Surface>,
    target: Option<[Frame; 2]>,
    leaving: Vec<(Surface, Option<Carrier>)>,
    /// Only the backdrop can outlive a replaced popup. No page or hit targets.
    folding: Option<Glass>,
    /// Drag previews fading out after a drop, and when to remove them.
    fading_drags: Vec<(ContainerVisual, Instant)>,
    /// Only one screenshot can own the pill. Fading clipboard drags are independent.
    shot_flight: Option<ContainerVisual>,
    /// What is being dragged out of the stash.
    held: Option<Held>,
    bin_armed: bool,
    bin_zone: Option<(Rect, crate::landing::Zone)>,
    bin_hint: Option<crate::landing::Feedback>,
    region: Vec<(i32, i32, i32, i32, i32)>,
    pub side: Side,
    pub auto_hide: AutoHide,
    pub reveal: crate::reveal::Reveal,
    reveal_layer: Option<Layer>,
    bubble: Option<crate::game_note::Bubble>,
    /// The pill is out without the others, so it takes the middle of the screen.
    alone: bool,
    /// What was out of sight goes to its new place unseen.
    unseen: bool,
    /// Something is full screen here, and the edge belongs to it.
    kept_off: bool,
    input_hidden: bool,
    published: bool,
    first_focus: Option<isize>,
    hide_at: Option<Instant>,
}

fn strip_recheck(now: Instant, due: Option<Instant>, pending: impl FnOnce() -> bool) -> Option<Instant> {
    if due.is_some_and(|at| at > now) {
        return due;
    }
    pending().then(|| now + Duration::from_millis(500))
}

impl Overlay {
    pub fn new(gfx: &Rc<Gfx>, st: &State, m: &Monitor) -> Result<Overlay> {
        let (show, input) = win::pair(m.x, m.y, m.w, m.h)?;
        // Construct both HWNDs hidden. The first coverage pass runs after
        // all monitors have been created, including after a settings rebuild.
        Self::inside(gfx, st, m, show, input).inspect_err(|_| {
            win::destroy(input);
            win::destroy(show);
        })
    }
    fn inside(gfx: &Rc<Gfx>, st: &State, m: &Monitor, show: isize, input: isize) -> Result<Overlay> {
        let scale = m.scale * st.cfg.general.size.factor();
        let c = &gfx.compositor;
        // Not the topmost layer: live pictures of windows go above it.
        let target = unsafe { c.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(desktop_bar_platform::util::hwnd(show), false)? };
        let root = c.CreateContainerVisual()?;
        target.SetRoot(&root)?;
        let (bars, panels) = (c.CreateContainerVisual()?, c.CreateContainerVisual()?);
        let glow = st.pal.accent;
        let touch = Touch::new(gfx, (620.0 * scale, 150.0 * scale), glow.alpha(0.55))?;
        let edge_wall = gfx.layer()?;
        edge_wall.visual.SetIsVisible(false)?;
        root.Children()?.InsertAtBottom(&edge_wall.visual)?;
        root.Children()?.InsertAtTop(&touch.visual)?;
        root.Children()?.InsertAtTop(&bars)?;
        root.Children()?.InsertAtTop(&panels)?;
        let o = Overlay {
            ctx: Ctx { apps: 0, monitor: m.id, w: m.w as f32 / scale, h: m.h as f32 / scale },
            open_row: None,
            m: m.clone(),
            scale,
            band: layout::band(st),
            show,
            input,
            input_bounds: (0, 0, 1, 1),
            panel_top: None,
            gfx: gfx.clone(),
            _target: target,
            bars,
            panels,
            touch,
            style: GlassStyle::new(Backdrop::Solid, scale),
            wall: None,
            edge_wall,
            edge_visible: false,
            lens: Lens::new(gfx)?,
            thumbs: Thumbs::new(show),
            thumbs_at: None,
            thumbs_for: vec![],
            thumb_sources: HashMap::new(),
            strip: None,
            strip_due: None,
            bar: vec![],
            carriers: vec![],
            pop: None,
            sheet: None,
            menu: None,
            tip: None,
            cargo: None,
            target: None,
            leaving: vec![],
            folding: None,
            fading_drags: vec![],
            shot_flight: None,
            held: None,
            bin_armed: false,
            bin_zone: None,
            bin_hint: None,
            region: vec![],
            side: Side::Here,
            auto_hide: AutoHide::default(),
            reveal: Default::default(),
            reveal_layer: None,
            bubble: None,
            alone: false,
            unseen: false,
            kept_off: false,
            input_hidden: false,
            published: false,
            first_focus: None,
            hide_at: None,
        };
        Ok(o)
    }
    /// Pixels of the window as units of the interface.
    pub fn point(&self, x: i32, y: i32) -> (f32, f32) {
        (x as f32 / self.scale, y as f32 / self.scale)
    }
    /// Pixels of the desktop as units of the interface on this screen.
    pub fn desktop_point(&self, sx: i32, sy: i32) -> (f32, f32) {
        self.point(sx - self.m.x, sy - self.m.y)
    }

    /// Windows may have moved either window while a monitor was asleep, even
    /// when the final display configuration matches our cached geometry.
    pub fn restore_bounds(&self) {
        let m = &self.m;
        win::place(self.show, m.x, m.y, m.w, m.h);
        let (x, y, w, h) = self.input_bounds;
        let _ = win::region(self.input, (x, y), &self.region, Some((m.x + x, m.y + y, w, h)));
    }

    /// Glass made of a blurred picture of the wallpaper; `None` for live blur or a plain colour.
    pub fn restyle(&mut self, st: &State, motion: Motion, solid: bool, wall: Option<&Rc<Bitmap>>) -> Result<()> {
        self.wall = None;
        let backdrop = match wall {
            _ if solid => Backdrop::Solid,
            Some(b) => {
                let l = self.gfx.layer()?;
                l.paint(b.w as f32, b.h as f32, 1.0, |p| p.image(b, p.area(), 0.0, 1.0))?;
                // Only the layer is sampled from here on. Re-upload the
                // source from its CPU copy if the graphics device changes.
                b.release_upload();
                l.stretch()?;
                let brush = l.brush().cast()?;
                self.wall = Some(l);
                Backdrop::Wallpaper(brush)
            }
            None => Backdrop::Live,
        };
        self.style = GlassStyle::new(backdrop, self.scale);
        if self.edge_visible {
            self.paint_edge(st)?;
        }
        let cx = Cx { gfx: &self.gfx, st, motion, ctx: self.ctx, scale: self.scale, lens: &self.lens };
        for s in self.bar.iter_mut().map(|b| &mut b.1).chain([&mut self.pop, &mut self.sheet, &mut self.menu, &mut self.tip, &mut self.cargo].into_iter().flatten()) {
            s.redo(&cx, &self.style)?;
        }
        self.remove_target();
        Ok(())
    }

    // Without an Explorer reservation, the gaps between islands would show
    // the running game, other apps' menus and the invisible resize border.
    // Draw into the existing click-through visual, never into the game.
    pub fn virtual_edge(&mut self, st: &State, show: bool) -> Result<()> {
        if self.edge_visible != show {
            if show {
                self.paint_edge(st)?;
            }
            self.edge_wall.visual.SetIsVisible(show)?;
            self.edge_visible = show;
        }
        Ok(())
    }

    fn paint_edge(&self, st: &State) -> Result<()> {
        let (w, h) = (self.m.w as f32, self.m.h as f32);
        let height = self.strip_height() as f32;
        let y = if st.cfg.bar.edge == Edge::Bottom { h - height } else { 0.0 };
        self.edge_wall.visual.SetOffset(windows_numerics::Vector3 { X: 0.0, Y: y, Z: 0.0 })?;
        self.edge_wall.paint(w, height, 1.0, |p| {
            p.fill(p.area(), 0.0, st.pal.solid.alpha(1.0));
            if st.look.transparency && st.cfg.look.glass != desktop_bar_core::config::Glass::Solid && self.m.primary {
                if let Some(wall) = &st.wallpaper {
                    p.image(wall, rect(0.0, -y, w, h), 0.0, 0.85);
                }
            }
        })
    }

    fn remove_target(&mut self) {
        // The children collection owns a separate reference to each frame.
        if let Some(frames) = self.target.take() {
            for f in frames {
                let _ = self.panels.Children().and_then(|c| c.Remove(&f.visual));
            }
        }
    }

    pub fn trim_inactive(&mut self) {
        if self.cargo.is_none() {
            self.remove_target();
        }
        if self.thumbs_at.is_none() && self.thumbs_for.is_empty() && self.wanted_pictures().is_empty() {
            // Do not keep a second compositor tree after closing Alt+Tab.
            self.thumbs.recover();
        }
    }

    /// Does this monitor currently request a strip, including one still being registered?
    pub fn reserved(&self) -> bool {
        self.strip.is_some()
    }

    pub fn strip_settled(&self) -> bool {
        self.strip.as_ref().is_some_and(Strip::settled)
    }

    /// Keep the geometry of this specific overlay until its replacement
    /// takes over, even if the configured size has already changed.
    pub fn strip_height(&self) -> i32 {
        self.band.pixels(self.scale)
    }

    /// Keep maximised windows off the bar.
    pub fn reserve(&mut self, st: &State, on: bool) {
        if !on {
            self.forget_strip();
            return;
        }
        let height = self.strip_height();
        if self.strip.get_or_insert_with(|| Strip::new(self.show, win::STRIP)).set(&self.m, st.cfg.bar.edge == Edge::Top, height) {
            self.strip_due = Some(Instant::now() + Duration::from_millis(100));
        }
    }
    /// Explorer may report a change before its new work area is observable.
    /// Preserve a deadline for that notification instead of losing the check.
    pub fn check_strip(&mut self, st: &State) -> Option<Instant> {
        let height = self.strip_height();
        let strip = self.strip.as_mut()?;
        self.strip_due = strip_recheck(Instant::now(), self.strip_due, || strip.ensure(&self.m, st.cfg.bar.edge == Edge::Top, height));
        self.strip_due
    }
    /// Bypass the normal settling delay when a new app needs the correct work
    /// area immediately. A fullscreen or auto-hidden screen has no strip.
    pub fn ensure_strip(&mut self, st: &State) -> bool {
        self.strip_due = None;
        self.check_strip(st).is_some()
    }
    /// The part of the monitor the bar needs, down to the edge: `left, top, right, bottom`.
    pub fn area(&self, st: &State) -> (i32, i32, i32, i32) {
        let (m, h) = (&self.m, ((self.band.inset + self.band.pill) * self.scale).round() as i32);
        match st.cfg.bar.edge {
            Edge::Bottom => (m.x, m.y + m.h - h, m.x + m.w, m.y + m.h),
            Edge::Top => (m.x, m.y, m.x + m.w, m.y + h),
        }
    }
    pub fn forget_strip(&mut self) {
        self.strip = None;
        self.strip_due = None;
    }

    /// A settings rebuild can reopen a panel before the replacement
    /// input HWND is visible. Never steal focus back from a newer app.
    pub fn focus(&mut self, front: isize) {
        if self.published {
            win::focus(self.input);
        } else {
            self.first_focus = Some(front);
        }
    }

    /// Only publish a fully drawn frame and its matching input region.
    /// If a game was already here, the normal wake path owns first show.
    pub fn present(&mut self, st: &State, motion: Motion, shown: &Shown, dirty: u32) -> Result<()> {
        self.refresh(st, motion, shown, dirty)?;
        if !std::mem::replace(&mut self.published, true) {
            let focus = self.first_focus.take();
            if !self.input_hidden {
                if self.side != Side::Gone || self.reveal_layer.is_some() {
                    win::visible(self.show, true);
                }
                win::visible(self.input, true);
                if focus.is_some_and(|old| desktop_bar_platform::wins::foreground() == old) && shown.panel.as_ref().is_some_and(|p| p.monitor == self.m.id) {
                    win::focus(self.input);
                }
            }
        }
        Ok(())
    }

    fn clear_fold(&mut self) {
        if let Some(g) = self.folding.take() {
            let _ = self.bars.Children().and_then(|c| c.Remove(&g.root));
        }
    }

    /// Cancel even an in-flight dismissal when Explorer owns Start. Leave
    /// unrelated popovers and drag carriers alone.
    pub fn yield_start(&mut self) {
        self.clear_fold();
        if let Some(s) = self.pop.take_if(|s| s.what == What::Start) {
            let _ = self.panels.Children().and_then(|c| c.Remove(&s.glass.root));
        }
        self.leaving.retain(|(s, carrier)| {
            if carrier.is_some() || s.what != What::Start {
                return true;
            }
            let _ = self.panels.Children().and_then(|c| c.Remove(&s.glass.root));
            false
        });
        for (_, surface) in &mut self.bar {
            let _ = surface.yield_start();
        }
    }

    /// Bring everything on this screen in line with the state.
    pub fn refresh(&mut self, st: &State, motion: Motion, shown: &Shown, dirty: u32) -> Result<()> {
        let sh = self.gfx.shared.clone();
        let mine = |p: &Option<Panel>| p.clone().filter(|p| p.monitor == self.m.id);
        let (mut panel, mut menu, tip) = (mine(&shown.panel), mine(&shown.menu), mine(&shown.picker).or_else(|| mine(&shown.tip)));
        // A handoff to another monitor is a replacement too. A local
        // dismissal fade would put the old panel on screen beside the new one.
        let mode_changed = self.open_row.as_ref().zip(panel.as_ref()).is_some_and(|(held, next)| held.panel.what == next.what && held.owner != next.expansion(st));
        let switching = mode_changed
            || (shown.panel.is_some() && panel.is_none())
            || (shown.menu.is_some() && menu.is_none())
            || panel.as_ref().is_some_and(|p| !self.pop.iter().chain(self.sheet.iter()).chain(self.bar.iter().map(|(_, s)| s)).any(|s| s.what == p.what))
            || menu.as_ref().is_some_and(|p| self.menu.as_ref().is_none_or(|s| s.what != p.what));
        let local_menu = panel.as_ref().is_some_and(|p| panel_owner(&p.what).is_some());
        if switching || motion.reduced {
            self.clear_fold();
        }
        if switching {
            // A quick close and reopen can straddle two refreshes. Remove
            // fading panels before showing a replacement, retaining drags.
            self.leaving.retain(|(s, carrier)| {
                if carrier.is_some() || matches!(s.what, What::Carried(_)) {
                    return true;
                }
                let _ = self.panels.Children().and_then(|c| c.Remove(&s.glass.root));
                false
            });
        }
        let request = panel.as_ref().and_then(|p| Some((p.expansion(st)?, views::size(st, &sh, self.ctx, &p.what))));
        let drag = shown.held_on(self.m.id);
        let stable = drag.is_none() && panel.as_ref().is_some_and(|p| !in_the_middle(&p.what) && !matches!(p.what, What::Windows(_)));
        let owner = request.map(|r| r.0);
        let closing_shared = self.open_row.as_ref().is_some_and(|held| held.row.adjacent.is_some() || held.panel.what == What::Start);
        let current = self.open_row.as_mut().zip(panel.as_mut()).filter(|(held, next)| stable && held.matches(st, self.ctx, next, owner));
        let resuming = current.is_some();
        let layout::Row { mut places, expanded, mut adjacent, attached, compact_slot } = if let Some((held, next)) = current {
            next.from = held.panel.from;
            // Typing must not move the search box or the app strip on bottom bars.
            let resize = request.filter(|_| next.what != What::Start);
            held.row.update(st, &mut self.ctx, resize);
            held.row.clone()
        } else {
            self.open_row = None;
            if let Some((Island::Apps, size)) = request.filter(|_| panel.as_ref().is_some_and(|p| p.what == What::Start)) {
                layout::start_row(st, &sh, &mut self.ctx, size)
            } else {
                layout::islands(st, &sh, &mut self.ctx, request)
            }
        };
        // Keep panel-only scroll changes isolated, including partial wheel steps.
        let dirty = if st.dock.set_panel_slot(self.m.id, compact_slot) { dirty | views::topic::APPS } else { dirty };
        // Adding a pin changes the width of the whole bar. Keep the switches under the pointer.
        if expanded == Some(Island::Status) && matches!(panel.as_ref().map(|p| &p.what), Some(What::Quick(Quick::Tray))) {
            let old = self.surface(Slot::Bar(Island::Status)).filter(|s| s.what == What::Quick(Quick::Tray));
            if let Some(old) = old {
                layout::anchor_tray(st, self.ctx, &mut places, old.rect.x);
            }
        }
        if self.alone {
            if let Some(p) = places.iter_mut().find(|p| p.0 == Island::Pill) {
                p.1.x = (self.ctx.w - p.1.w) / 2.0;
            }
        }
        if let Some((i, x)) = drag {
            if let Some(p) = places.iter_mut().find(|p| p.0 == i) {
                p.1.x = x - p.1.w / 2.0;
            }
        }
        let bottom = st.cfg.bar.edge == Edge::Bottom;
        let edge = if bottom { (0.5, 1.0) } else { (0.5, 0.0) };
        let cx = Cx { gfx: &self.gfx, st, motion, ctx: self.ctx, scale: self.scale, lens: &self.lens };
        let size = (self.m.w as f32, self.m.h as f32);
        let first = self.bar.is_empty();
        let unseen = std::mem::take(&mut self.unseen);

        // Capture the button before the dock or group moves. Its final
        // position is resolved again below for hit testing and dismissal.
        let origin = panel.as_ref().filter(|_| !resuming).and_then(|p| {
            if p.what == What::Start {
                self.button(Some(Island::Apps), &p.what, &st.dock.page)
            } else if adjacent.is_some() {
                self.button(p.source, &p.what, &st.dock.page)
            } else {
                None
            }
        });
        // Keep input anchored to the new layout. A switch on this display
        // still animates both ends, just like closing and opening separately.
        let returning = expanded.is_none() && self.bar.iter().any(|(_, s)| !matches!(s.what, What::Island(_)));
        let was_joined = self.bar.iter().find(|(_, s)| s.has_dock_frame()).map(|(i, _)| *i);
        let mut old = std::mem::take(&mut self.bar);
        for (i, r) in &places {
            let what = panel.as_ref().filter(|_| expanded == Some(*i)).map(|p| p.what.clone()).unwrap_or(What::Island(*i));
            match old.iter().position(|b| b.0 == *i) {
                Some(k) => {
                    let (_, mut s) = old.remove(k);
                    let held = drag.is_some_and(|h| h.0 == *i);
                    let opens = matches!(s.what, What::Island(_)) && !matches!(what, What::Island(_));
                    let closes = matches!(what, What::Island(_)) && !matches!(s.what, What::Island(_));
                    // Growing swings a little, going back does not.
                    let spring = if held || unseen || switching && returning && !local_menu {
                        None
                    } else if returning || closes || panel.is_none() && r.w <= s.rect.w && r.h <= s.rect.h {
                        motion.retreat()
                    } else {
                        motion.panel()
                    };
                    s.update(&cx, &what, *r, dirty, spring)?;
                    if opens || held {
                        s.glass.lift(0.0, motion.feedback())?;
                        // Panels lie above the other islands.
                        if let Some((_, c)) = self.carriers.iter().find(|c| c.0 == *i) {
                            self.bars.Children()?.Remove(&c.visual)?;
                            self.bars.Children()?.InsertAtTop(&c.visual)?;
                        }
                    }
                    if *i == Island::Apps {
                        s.page.turn(&cx, panel.as_ref().is_some_and(|p| p.what == What::Start))?;
                    }
                    self.bar.push((*i, s));
                }
                None => {
                    let s = Surface::new(&cx, &self.style, size, &what, *r, edge)?;
                    let c = Carrier::new(&self.gfx, &s.glass)?;
                    self.bars.Children()?.InsertAtTop(&c.visual)?;
                    if first || !self.side.shows(*i) {
                        c.stow()?;
                        s.glass.show()?;
                    } else {
                        s.glass.pop_in(px(*r, self.scale).center_point(), motion.popover())?;
                    }
                    self.carriers.push((*i, c));
                    self.bar.push((*i, s));
                }
            }
        }
        for (i, s) in old {
            s.glass.pop_out(motion.popover())?;
            let c = self.carriers.iter().position(|c| c.0 == i).map(|k| self.carriers.remove(k).1);
            self.leaving.push((s, c));
        }

        if first {
            self.carry(st, motion, None, |i| self.side.shows(i).then_some(true));
        }
        let cx = Cx { gfx: &self.gfx, st, motion, ctx: self.ctx, scale: self.scale, lens: &self.lens };

        if let Some(p) = panel.as_mut().filter(|_| !resuming && expanded.is_none()) {
            // Use the new coordinates, after the expanded panel has returned
            // to its normal width. A grouped widget has its own button.
            // A folder opened inside More apps keeps the original grid anchor.
            if p.what == What::Start {
                // Both the Windows key and a click follow the live Start button
                // on this display, including after closing an expanded panel.
                if let Some(button) = self.button(None, &What::Start, &st.dock.page) {
                    p.from = button;
                }
            } else if p.what == What::Agenda {
                // Quick settings can replace the clock while open. Resolve the
                // clock after restoring the row, even for keyboard shortcuts.
                p.from = self.button(None, &What::Agenda, &st.dock.page).unwrap_or_else(|| rect(self.ctx.w / 2.0, if bottom { self.ctx.h } else { 0.0 }, 0.0, 0.0));
            } else if p.what == What::Clips {
                // Win+V can interrupt an expanded Home or an overflowing row.
                // Anchor to the restored pill, never the old panel's bounds.
                p.from = self.island(Island::Pill).unwrap_or_else(|| rect(self.ctx.w / 2.0, if bottom { self.ctx.h } else { 0.0 }, 0.0, 0.0));
            } else if !matches!(p.what, What::Widget(Island::Apps)) && (p.source.is_some() || matches!(p.what, What::Widget(_))) {
                if let Some(button) = self.button(p.source, &p.what, &st.dock.page) {
                    p.from = button;
                }
            }
        }
        // A group or app can have several buttons. Centre the joined page on
        // the button after restoring the row, never on the old expanded panel.
        if !resuming {
            if let (Some(p), Some(lead), Some(body)) = (&panel, attached, adjacent) {
                if p.what != What::Start && self.island(lead).is_some_and(|r| r.contains(p.from.cx(), p.from.cy())) {
                    adjacent = Some(layout::joined_body(&places, self.ctx, st.cfg.bar.edge, p.from.cx(), (body.w, body.h)));
                }
            }
            if let Some(p) = panel.as_ref().filter(|_| stable) {
                let row = layout::Row { places: places.clone(), expanded, adjacent, attached, compact_slot };
                self.open_row = Some(OpenRow { panel: p.clone(), row, owner, edge: st.cfg.bar.edge, screen: (self.ctx.w, self.ctx.h) });
            }
        }

        // A joined panel and its buttons have independent input pages on one
        // animated outline. Only the previous and current owners can need work.
        let dismiss = !unseen && panel.as_ref().map_or(!switching, |_| local_menu && owner.is_some());
        let continue_frame = self.pop.as_ref().zip(panel.as_ref()).is_some_and(|(s, p)| shares_glass(&s.what, &p.what));
        let mut joined = None;
        for (i, surface) in &mut self.bar {
            if attached != Some(*i) && !surface.has_frame() {
                continue;
            }
            let body = adjacent.filter(|_| attached == Some(*i)).zip(panel.as_ref()).map(|(r, p)| (&p.what, r));
            if surface.extend_bar(&cx, &self.style, body, dismiss, continue_frame)? {
                surface.glass.lift(0., None)?;
                joined = Some(*i);
            }
        }
        let dock_glass = self.bar.iter().find(|(i, _)| Some(*i) == joined).map(|(_, s)| &s.glass);
        // What floats: at most one popover, one sheet, one menu, one tooltip.
        if let Some(menu) = &mut menu {
            if let Some((_, row)) = self.bar.iter().find(|b| b.0 == Island::Apps) {
                menu.follow_app(row.rect, row.page.out.spots.iter().map(|s| (&s.act, s.r)));
            }
        }
        let floating = |p: &Option<Panel>, sheet: bool| p.clone().filter(|p| expanded.is_none() && in_the_middle(&p.what) == sheet);
        let apps = places.iter().find(|i| i.0 == Island::Apps && st.cfg.bar.magnify).map(|i| i.1);
        let pill = places.iter().find(|i| i.0 == Island::Pill).map_or(self.band.pill, |i| i.1.h);
        let rect_of = |p: &Panel, inline: Option<Rect>| {
            if let Some(r) = inline {
                return r;
            }
            let s = views::size(st, &sh, cx.ctx, &p.what);
            match &p.what {
                w if in_the_middle(w) => layout::middle(cx.ctx, s),
                What::Menu(_) => layout::at(st, cx.ctx, p.from.x, p.from.y, s),
                // Magnified apps reach above the bar.
                What::Tip(_) => layout::above(st, cx.ctx, p.from, s, if apps.is_some_and(|a| a.contains(p.from.cx(), p.from.cy())) { 19.0 } else { 9.0 }),
                // Bar panels with Floating panels off already have a row rectangle.
                _ => layout::row_popover(st, cx.ctx, p.from, s, pill),
            }
        };
        let button_shape = |button| {
            let rect = px(button, self.scale);
            Shape { rect, radius: rect.h.min(rect.w) / 2.0 }
        };
        let seam = |r: Rect| {
            let mut r = px(r, self.scale);
            if bottom {
                r.y = r.bottom() - 1.;
            }
            r.h = 1.;
            Shape { rect: r, radius: 0.5 }
        };
        // An attached page already has a retreating frame on its owner.
        // For other switches keep a single empty shell behind the row.
        // The outgoing content must never flash under the incoming page.
        let replacing = switching && local_menu && self.pop.as_ref().zip(panel.as_ref()).is_some_and(|(s, p)| !shares_glass(&s.what, &p.what));
        if !unseen && !motion.reduced && (replacing || panel.is_none() && !switching) {
            if let Some(s) = self.pop.as_ref().filter(|s| panel_owner(&s.what).is_some()) {
                if was_joined.is_some() {
                    s.glass.move_to(seam(s.rect), motion.retreat())?;
                } else {
                    let button = if closing_shared { self.button(None, &s.what, &st.dock.page).map(button_shape) } else { None };
                    s.glass.fold(button, self.scale, motion)?;
                    if replacing {
                        let glass = self.pop.take().unwrap().glass;
                        self.panels.Children()?.Remove(&glass.root)?;
                        glass.content.Children()?.RemoveAll()?;
                        glass.above.Children()?.RemoveAll()?;
                        glass.pop_out(motion.popover())?;
                        self.bars.Children()?.InsertAtBottom(&glass.root)?;
                        self.folding = Some(glass);
                    }
                }
            }
        }
        let slots = [
            (&mut self.pop, floating(&panel, false), edge, adjacent),
            (&mut self.sheet, floating(&panel, true), (0.5, 0.5), None),
            (&mut self.menu, menu, (0.0, 0.0), None),
            (&mut self.tip, tip, edge, None),
        ];
        for (slot, want, anchor, inline) in slots {
            if let (Some(old), Some(next)) = (slot.as_ref(), want.as_ref()) {
                if !shares_glass(&old.what, &next.what) {
                    self.panels.Children()?.Remove(&old.glass.root)?;
                    *slot = None;
                }
            }
            match (slot.as_mut(), want) {
                (Some(s), Some(p)) => {
                    // Switching between the grid and search must leave the
                    // field under the pointer, even when Start floats.
                    let r = if resuming && p.what == What::Start { s.rect } else { rect_of(&p, inline) };
                    if panel_owner(&p.what).is_some() && (joined != was_joined || joined.is_some() && s.rect != r) {
                        s.glass.skin(joined.is_none())?;
                        s.glass.follow_dock(dock_glass)?;
                    }
                    // DWM switcher thumbnails cannot follow a spring.
                    let quick = s.what == p.what || matches!((&s.what, &p.what), (What::Windows(_), What::Windows(_)));
                    s.update(&cx, &p.what, r, dirty, if p.what == What::Switcher { None } else { motion.follow().filter(|_| quick).or(motion.panel()) })?;
                }
                (None, Some(p)) => {
                    let r = rect_of(&p, inline);
                    let s = Surface::new(&cx, &self.style, size, &p.what, r, anchor)?;
                    let at = match &p.what {
                        What::Menu(_) => (p.from.x, p.from.y),
                        _ if anchor == (0.5, 0.5) => (r.cx(), r.cy()),
                        _ => (p.from.cx(), if bottom { r.bottom() } else { r.y }),
                    };
                    let time = if p.what == What::Switcher { switcher_open(motion) } else { motion.popover() };
                    if joined.is_some() && inline.is_some() {
                        s.glass.skin(false)?;
                        s.glass.follow_dock(dock_glass)?;
                        s.glass.grow_from(seam(r), motion)?;
                    } else if inline.is_some() && attached.is_some() {
                        // A compositor without path clips still opens at the same seam.
                        s.glass.grow_from(seam(r), motion)?;
                    } else if inline.is_some() || p.what == What::Start && origin.is_some() {
                        s.glass.grow_from(button_shape(origin.unwrap_or(p.from)), motion)?;
                    } else if panel_owner(&p.what).is_some() {
                        s.glass.unfold(self.scale, motion)?;
                    } else {
                        s.glass.pop_in((at.0 * self.scale, at.1 * self.scale), time)?;
                    }
                    self.panels.Children()?.InsertAtTop(&s.glass.root)?;
                    *slot = Some(s);
                }
                (Some(_), None) => {
                    let s = slot.take().unwrap();
                    if switching || s.what == What::Switcher {
                        // Only fade out on a standalone dismissal.
                        self.panels.Children()?.Remove(&s.glass.root)?;
                    } else {
                        s.glass.pop_out(motion.popover().mul_f32(0.8))?;
                        self.leaving.push((s, None));
                    }
                }
                (None, None) => {}
            }
        }
        self.haul(st, motion, shown.cargo.as_ref(), dirty)?;
        if self.cargo.is_none() {
            self.pictures(st, motion)?;
        }
        self.mask(st);
        Ok(())
    }

    /// The picture of a carried window, if any of it is on this screen.
    fn card(&self, c: &Cargo) -> Option<Rect> {
        let (x, y) = self.point(c.at.0 - self.m.x, c.at.1 - self.m.y);
        let (w, h) = views::widgets::PREVIEW;
        let r = rect(x - c.grip.0, y - c.grip.1, w, h);
        (r.right() > 0.0 && r.x < self.ctx.w && r.bottom() > 0.0 && r.y < self.ctx.h).then_some(r)
    }
    pub fn concerns(&self, c: &Cargo) -> bool {
        c.to.is_some_and(|l| l.monitor == self.m.id) || self.card(c).is_some()
    }
    /// The pointer moves with a window, or without one again. Screens next to each other each show
    /// their part of the picture.
    pub fn haul(&mut self, st: &State, motion: Motion, cargo: Option<&Cargo>, dirty: u32) -> Result<()> {
        if cargo.is_none() && self.cargo.is_none() && self.target.is_none() {
            return Ok(());
        }
        let cx = Cx { gfx: &self.gfx, st, motion, ctx: self.ctx, scale: self.scale, lens: &self.lens };
        let size = (self.m.w as f32, self.m.h as f32);
        let card = cargo.and_then(|c| Some((What::Carried(c.win), self.card(c)?)));
        match (self.cargo.as_mut(), &card) {
            (Some(s), Some((what, r))) => s.update(&cx, what, *r, dirty, None)?,
            (None, Some((what, r))) => {
                // At once: it takes the place of what the pointer was on.
                let s = Surface::new(&cx, &self.style, size, what, *r, (0.0, 0.0))?;
                self.panels.Children()?.InsertAtTop(&s.glass.root)?;
                s.glass.show()?;
                self.cargo = Some(s);
            }
            (Some(_), None) => {
                let s = self.cargo.take().unwrap();
                s.glass.pop_out(motion.popover())?;
                self.leaving.push((s, None));
                self.thumbs.clear();
                self.thumbs_for.clear();
            }
            (None, None) => {}
        }
        if self.cargo.is_some() {
            self.thumbs_at = None;
            self.thumbs_for.clear();
            let list = self.wanted_pictures();
            self.thumbs.show(&list, 9.0 * self.scale);
            self.sync_thumbs(st)?;
        }

        let k = self.scale;
        let to = cargo.and_then(|c| c.to).filter(|l| l.monitor == self.m.id).map(|l| l.seen.offset(-self.m.x as f32, -self.m.y as f32).inset(3.0 * k, 3.0 * k));
        match (to, &self.target) {
            (Some(to), t) => {
                if t.is_none() {
                    let accent = st.pal.accent;
                    let f = [Frame::new(&self.gfx, size, (2.0 * k).round(), accent)?, Frame::new(&self.gfx, size, 0.0, accent.alpha(0.12))?];
                    for f in &f {
                        self.panels.Children()?.InsertAtBottom(&f.visual)?;
                    }
                    self.target = Some(f);
                }
                for f in self.target.iter().flatten() {
                    // It opens out of the picture.
                    if let (None, Some((_, r))) = (f.at(), &card) {
                        f.go(px(*r, k), 15.0 * k, None, motion.popover())?;
                    }
                    f.go(to, 11.0 * k, motion.follow(), motion.popover())?;
                }
            }
            (None, Some(t)) => {
                for f in t {
                    f.hide(motion.popover())?;
                }
            }
            (None, None) => {}
        }
        Ok(())
    }
    /// The open popover and what is between it and the edge, on the desktop.
    pub fn nest(&self, st: &State) -> Option<Rect> {
        let r = self.pop.as_ref()?.rect;
        let r = if st.cfg.bar.edge == Edge::Bottom { rect(r.x, r.y, r.w, self.ctx.h - r.y) } else { rect(r.x, 0.0, r.w, r.bottom()) };
        Some(px(r, self.scale).offset(self.m.x as f32, self.m.y as f32))
    }
    /// Drop the thumbnail composition device after a display or graphics reset and refresh any open preview.
    pub fn recover_thumbs(&mut self) {
        self.thumbs.recover();
        self.thumbs_for.clear();
        let list = self.wanted_pictures();
        if list.is_empty() {
            self.thumbs_at = None;
        } else {
            self.thumbs_for = list;
            self.thumbs_at = Some(Instant::now());
        }
    }
    /// Rebuild thumbnails only when their composition device has been lost.
    pub fn check_thumbs(&mut self) {
        if !self.thumbs.healthy() {
            self.recover_thumbs();
        }
    }
    /// Live pictures of windows belong to the compositor, not to our glass, so they are placed by hand. They
    /// cannot travel with it: they go when it sets out, and come when it is there.
    fn pictures(&mut self, st: &State, motion: Motion) -> Result<()> {
        let list = self.wanted_pictures();
        let shown = self.thumbs.shows(&list);
        // A restored window may now have a valid picture. A recycled HWND may belong
        // to a different process even if it occupies exactly the same grid position.
        let mut changed = false;
        self.thumb_sources.retain(|h, _| list.iter().any(|p| p.0 == *h));
        for &(h, _) in &list {
            if let Some(w) = st.wins.iter().find(|w| w.hwnd == h) {
                let source = (w.pid, w.minimized);
                if self.thumb_sources.insert(h, source).is_some_and(|old| old != source) {
                    self.thumbs.invalidate(h);
                    changed = true;
                }
            }
        }
        if shown && changed {
            return self.present_pictures(st, list, false);
        }
        let now = Instant::now();
        let there = self.pop.as_ref().map_or(Duration::ZERO, |s| s.glass.left(now));
        let delay = if self.sheet.is_some() { switcher_open(motion) } else { motion.popover().max(there) };
        match plan_thumbs(&list, shown, self.thumbs_at, &self.thumbs_for, now, delay) {
            ThumbPlan::Clear => {
                self.thumbs.clear();
                self.thumbs_at = None;
                self.thumbs_for.clear();
            }
            ThumbPlan::Shown => {
                self.thumbs_at = None;
                self.thumbs_for.clear();
                if self.thumbs.incomplete() {
                    self.sync_thumbs(st)?;
                }
            }
            ThumbPlan::Keep => {}
            ThumbPlan::Wait(at) => {
                if self.sheet.is_some() && self.thumbs.any(&list) {
                    // Filtering or closing one window changes the entire grid. Apply it as a
                    // unit so a window cannot linger above a different window's label.
                    return self.present_pictures(st, list, false);
                }
                self.thumbs.clear();
                self.thumbs_for = list;
                self.thumbs_at = Some(at);
            }
        }
        Ok(())
    }
    fn sync_thumbs(&mut self, st: &State) -> Result<()> {
        for s in [&mut self.sheet, &mut self.pop, &mut self.cargo].into_iter().flatten() {
            s.sync_thumbs(st, self.ctx, self.scale, &self.thumbs)?;
        }
        Ok(())
    }
    fn present_pictures(&mut self, st: &State, list: Vec<(isize, Rect)>, retry: bool) -> Result<()> {
        self.thumbs_at = None;
        self.thumbs_for.clear();
        let radius = 9.0 * self.scale;
        if retry {
            self.thumbs.retry_missing(radius);
        } else {
            self.thumbs.show(&list, radius);
            // Give windows that are still opening one retry. Never poll a protected window.
            if self.thumbs.incomplete() {
                self.thumbs_for = list;
                self.thumbs_at = Some(Instant::now() + Duration::from_millis(160));
            }
        }
        self.sync_thumbs(st)
    }
    fn wanted_pictures(&self) -> Vec<(isize, Rect)> {
        let k = self.scale;
        [&self.sheet, &self.pop, &self.cargo].into_iter().flatten().flat_map(|s| s.page.out.thumbs.iter().map(move |(h, r)| (*h, px(r.offset(s.rect.x, s.rect.y), k)))).collect()
    }

    /// Visible physical rectangles only. Do not route files to a hidden
    /// button, including when a different panel has grown across it.
    fn bin_rects(&self, st: &State) -> Option<(Rect, crate::landing::Zone)> {
        use crate::landing::{overlaps, zone};
        if self.kept_off || self.side != Side::Here || self.input_hidden || !st.order_on(self.m.id).contains(&Island::Bin) {
            return None;
        }
        let k = self.scale;
        let icon = self.bar.iter().filter(|(_, s)| matches!(s.what, What::Island(_))).find_map(|(_, s)| {
            let b = s.page.out.spots.iter().find(|b| matches!(b.act, Act::Toggle(What::Widget(Island::Bin))))?;
            Some(px(b.r.offset(s.rect.x, s.rect.y), k))
        })?;
        let mut obstacles = Vec::new();
        for s in self.bar.iter().map(|v| &v.1).filter(|s| !matches!(s.what, What::Island(_))).chain([&self.pop, &self.sheet, &self.menu].into_iter().flatten()) {
            let other = px(s.rect, k);
            if overlaps(icon, other) {
                return None;
            }
            obstacles.push(other);
        }
        let width = self.bin_armed.then(|| {
            for (_, s) in self.bar.iter().filter(|(_, s)| matches!(s.what, What::Island(_))) {
                let r = px(s.rect, k);
                if !overlaps(icon, r) {
                    obstacles.push(r);
                    continue;
                }
                // Left and right siblings of a grouped bin keep their own spots.
                if r.x < icon.x {
                    obstacles.push(rect(r.x, r.y, icon.x - r.x, r.h));
                }
                if r.right() > icon.right() {
                    obstacles.push(rect(icon.right(), r.y, r.right() - icon.right(), r.h));
                }
            }
            let width = |s| self.gfx.shared.measure(desktop_bar_core::i18n::tr(s), 12.5, 600, None).0;
            (width("Drop to recycle").max(width("Recycle Bin")).ceil() + 70.0).clamp(156.0, 280.0)
        });
        let z = zone(icon, (self.m.w, self.m.h), st.cfg.bar.edge == Edge::Bottom, k, self.strip_height(), width, &obstacles);
        Some((icon, z))
    }

    pub fn bin_hovering(&self) -> bool {
        self.bin_hint.as_ref().is_some_and(|v| v.hot)
    }
    pub fn accepts_bin(&self, st: &State, x: i32, y: i32) -> bool {
        self.bin_rects(st).is_some_and(|(_, z)| z.contains(x - self.m.x, y - self.m.y))
    }

    fn end_bin_hint(&mut self, motion: Motion, landed: bool) {
        if let Some(mut old) = self.bin_hint.take() {
            let time = old.leave(landed, motion).unwrap_or_default();
            self.fading_drags.push((old.root, Instant::now() + time));
            if old.hot && !landed {
                if let Some(held) = &self.held {
                    let _ = held.compact(false, motion);
                }
            }
        }
    }

    /// Pre-arm the extra strip during an OLE capture, but only paint when
    /// close to the bin. The lid opens *only* after OLE accepted the format.
    pub fn bin_feedback(&mut self, st: &State, motion: Motion, armed: bool, at: Option<(i32, i32)>, files: bool, landed: bool) {
        if !armed {
            self.end_bin_hint(motion, landed);
        }
        if std::mem::replace(&mut self.bin_armed, armed) != armed {
            self.mask(st);
        }
        let Some(((sx, sy), (icon, z))) = at.zip(self.bin_zone).filter(|_| armed) else {
            self.end_bin_hint(motion, false);
            return;
        };
        let (x, y) = (sx - self.m.x, sy - self.m.y);
        let hot = files && z.contains(x, y);
        let k = self.scale;
        let close = x >= 0 && x < self.m.w && y >= 0 && y < self.m.h && (x as f32 - icon.cx()).abs() < 190.0 * k && (y as f32 - icon.cy()).abs() < 158.0 * k;
        if !hot && (!close || z.pad.is_none()) {
            self.end_bin_hint(motion, false);
            return;
        }
        let look = crate::landing::Look { icon, pad: z.pad, full: st.bin.summary.count > 0, palette: st.pal };
        if self.bin_hint.as_ref().is_none_or(|v| v.look != look) {
            self.end_bin_hint(motion, false);
            let Ok(v) = crate::landing::Feedback::new(&self.gfx, look, k, motion) else { return };
            if self.panels.Children().and_then(|c| c.InsertAtTop(&v.root)).is_err() {
                return;
            }
            self.bin_hint = Some(v);
        }
        if let Some(v) = self.bin_hint.as_mut().filter(|v| v.hot != hot) {
            let _ = v.hover(hot, motion);
            if let Some(held) = &self.held {
                let _ = held.compact(hot, motion);
            }
        }
    }

    /// The transparent visual host alone can be shown over the game.
    /// Never wake the input window, reserve a strip or roll out the row.
    pub fn game_note(&mut self, st: &State, n: &desktop_bar_platform::notify::Note, motion: Motion) -> Result<()> {
        let Some(window) = self.reveal.source() else { return Ok(()) };
        if !self.input_hidden || self.side != Side::Gone || !self.kept_off {
            return Ok(());
        }
        let bubble = crate::game_note::Bubble::new(&self.gfx, st, self.ctx, self.scale, window, n, motion)?;
        self.panels.Children()?.InsertAtTop(&bubble.layer.visual)?;
        if let Some(old) = self.bubble.replace(bubble) {
            let _ = self.panels.Children().and_then(|v| v.Remove(&old.layer.visual));
        } else {
            win::visible(self.show, true);
            win::raise(self.show);
        }
        Ok(())
    }
    pub fn check_bubble(&mut self, st: &State, allowed: bool) {
        if self.bubble.as_ref().is_some_and(|b| !allowed || !b.allowed(st, self.reveal.source()) || self.side != Side::Gone || self.reveal.button().is_some()) {
            self.hide_bubble();
        }
    }
    pub fn hide_bubble(&mut self) {
        if let Some(old) = self.bubble.take() {
            let _ = self.panels.Children().and_then(|v| v.Remove(&old.layer.visual));
            if self.input_hidden {
                win::visible(self.show, false);
            }
        }
    }

    pub fn click_reveal(&mut self, x: i32, y: i32, down: bool, motion: Motion) -> bool {
        let open = self.reveal.click(x - self.m.x, y - self.m.y, down);
        if let Some(layer) = &self.reveal_layer {
            let _ = desktop_bar_compose::glass::scale(&layer.visual, None, if down { 0.94 } else { 1.0 }, motion.feedback(), Duration::ZERO);
        }
        open
    }

    /// Reuse the non-activating overlay with a single small input region.
    /// All island carriers stay stowed until a complete click on the button.
    pub fn sync_reveal(&mut self, st: &State, motion: Motion) {
        if self.side != Side::Gone && !self.reveal.open() {
            self.reveal.clear();
        }
        let button = self.reveal.button();
        if self.reveal_layer.is_some() && (button.is_none() || self.reveal_layer.as_ref().is_some_and(Layer::stale)) {
            if let Some(layer) = self.reveal_layer.take() {
                let _ = self.panels.Children().and_then(|v| v.Remove(&layer.visual));
            }
            self.mask(st);
        }
        if let Some(r) = button.filter(|_| self.reveal_layer.is_none()) {
            let layer = crate::reveal::make(&self.gfx, st.pal, st.cfg.bar.edge, r, self.m.scale, motion).and_then(|l| {
                self.panels.Children()?.InsertAtTop(&l.visual)?;
                Ok(l)
            });
            if let Ok(layer) = layer {
                self.reveal_layer = Some(layer);
                self.mask(st);
                self.wake();
            } else {
                // No invisible input region if drawing failed.
                self.reveal.clear();
            }
        }
        // A permanent bar has no edge gesture while waiting for a stable
        // desktop after fullscreen. Keep both windows hidden in that gap.
        let suspended = self.kept_off || st.cfg.bar.hide == desktop_bar_core::config::Hide::Never;
        self.vanish(self.side.suspend_input(suspended) && self.reveal_layer.is_none());
    }

    /// Take clicks exactly where there is glass.
    fn mask(&mut self, st: &State) {
        let k = self.scale;
        let mut v: Vec<_> = vec![];
        if self.reveal_layer.is_some() {
            if let Some(r) = self.reveal.button() {
                v.push((r.x as i32, r.y as i32, r.right() as i32, r.bottom() as i32, 0));
            }
        }
        if self.side != Side::Here && !self.kept_off {
            // A thread at the edge brings the bar back.
            let strip = (2.0 * k).round().max(2.0) as i32;
            let y = if st.cfg.bar.edge == Edge::Bottom { self.m.h - strip } else { 0 };
            v.push((0, y, self.m.w, y + strip, 0));
        }
        let bin = self.bin_rects(st);
        // A fullscreen transition or layout change invalidates both the
        // animated visual and hit testing in this same update.
        if bin != self.bin_zone {
            if let Some(old) = self.bin_hint.take() {
                let _ = self.panels.Children().and_then(|c| c.Remove(&old.root));
                if let Some(held) = &self.held {
                    let _ = held.restore_size();
                }
            }
            self.bin_zone = bin;
        }
        crate::drop::bin_area(self.input, bin.map(|(_, z)| (z.offset(self.m.x as f32, self.m.y as f32), !st.bin.busy)));
        if let Some((_, z)) = bin.filter(|_| self.bin_armed) {
            for r in std::iter::once(z.shaft).chain(z.pad) {
                v.push((r.x as i32, r.y as i32, r.right() as i32, r.bottom() as i32, 0));
            }
        }
        let resting: Vec<Rect> = self.bar.iter().filter(|b| self.side.shows(b.0) && matches!(b.1.what, What::Island(_))).map(|b| self.to_the_edge(st, b.0, b.1.rect)).collect();
        for r in resting {
            let r = px(r, k);
            v.push((r.x as i32, r.y as i32, r.right() as i32, r.bottom() as i32, 0));
        }
        if let Some((_, bridge)) = self.dock_join() {
            let r = px(bridge, k);
            v.push((r.x as i32, r.y as i32, r.right() as i32, r.bottom() as i32, 0));
        }
        for s in self.bar.iter().filter(|b| self.side.shows(b.0)).map(|b| &b.1).chain([&self.pop, &self.sheet, &self.menu].into_iter().flatten()) {
            let r = px(s.rect, k);
            v.push((r.x as i32, r.y as i32, r.right() as i32, r.bottom() as i32, (views::radius(&s.what, s.rect.h) * k) as i32));
        }
        if v != self.region {
            let mut bounds = desktop_bar_core::layout::input_bounds(&v, self.m.w, self.m.h);
            // Keep a stable origin between bottom panels to avoid needless
            // window moves. Only the exact regions take clicks.
            let bottom_menu =
                self.side == Side::Here && !self.kept_off && self.menu.is_none() && self.open_row.as_ref().is_some_and(|row| row.edge == Edge::Bottom && panel_owner(&row.panel.what).is_some());
            if bottom_menu && bounds.1 > 0 && bounds.1 + bounds.3 == self.m.h {
                let top = self.panel_top.unwrap_or_else(|| {
                    let grid = layout::row_popover(st, self.ctx, Rect::default(), views::start::grid_size(self.ctx), self.band.pill);
                    // Don't turn a small panel on a short display into a
                    // nearly fullscreen input window.
                    (px(grid, k).y as i32).max(self.strip_height())
                });
                bounds.1 = top.min(bounds.1);
                bounds.3 = self.m.h - bounds.1;
                self.panel_top = Some(bounds.1);
            } else {
                self.panel_top = None;
            }
            let placement = (bounds != self.input_bounds).then_some((self.m.x + bounds.0, self.m.y + bounds.1, bounds.2, bounds.3));
            if win::region(self.input, (bounds.0, bounds.1), &v, placement) {
                self.input_bounds = bounds;
                self.region = v;
            }
        }
    }

    /// The part between the middle of an island and the edge of the screen. It belongs to the island
    /// too: the edge is easy to hit, and the pointer is there when it has called the bar. The button for the
    /// desktop has all of its corner.
    fn to_the_edge(&self, st: &State, i: Island, r: Rect) -> Rect {
        let corner = i == Island::ShowDesktop && r.right() > self.ctx.w - layout::MARGIN - 1.0;
        let r = if corner { rect(r.x, r.y, self.ctx.w - r.x, r.h) } else { r };
        match st.cfg.bar.edge {
            Edge::Bottom => rect(r.x, r.cy(), r.w, self.ctx.h - r.cy()),
            Edge::Top => rect(r.x, 0.0, r.w, r.cy()),
        }
    }

    /// The places whose list changed under its chrome since anyone asked.
    pub fn swapped(&mut self) -> Vec<Slot> {
        let mut out = vec![];
        for (i, s) in &mut self.bar {
            if std::mem::take(&mut s.swapped) {
                out.push(Slot::Bar(*i));
            }
        }
        for (slot, s) in [(Slot::Pop, &mut self.pop), (Slot::Sheet, &mut self.sheet), (Slot::Menu, &mut self.menu)] {
            if let Some(s) = s {
                if std::mem::take(&mut s.swapped) {
                    out.push(slot);
                }
            }
        }
        for s in [&mut self.tip, &mut self.cargo].into_iter().flatten() {
            s.swapped = false;
        }
        out
    }
    pub fn surface(&self, s: Slot) -> Option<&Surface> {
        match s {
            Slot::Menu => self.menu.as_ref(),
            Slot::Sheet => self.sheet.as_ref(),
            Slot::Pop => self.pop.as_ref(),
            Slot::Bar(i) => self.bar.iter().find(|b| b.0 == i).map(|b| &b.1),
        }
    }
    /// Do something to a surface that may paint.
    pub fn with<R>(&mut self, st: &State, motion: Motion, s: Slot, f: impl FnOnce(&Cx, &mut Surface) -> R) -> Option<R> {
        let cx = Cx { gfx: &self.gfx, st, motion, ctx: self.ctx, scale: self.scale, lens: &self.lens };
        let surface = match s {
            Slot::Menu => self.menu.as_mut(),
            Slot::Sheet => self.sheet.as_mut(),
            Slot::Pop => self.pop.as_mut(),
            Slot::Bar(i) => self.bar.iter_mut().find(|b| b.0 == i).map(|b| &mut b.1),
        }?;
        Some(f(&cx, surface))
    }
    /// What is at a point, from the top layer down.
    pub fn hit(&self, st: &State, x: f32, y: f32) -> Option<(Slot, Option<Place>)> {
        let mut slots = vec![Slot::Menu, Slot::Sheet, Slot::Pop];
        // An open panel covers its neighbours.
        let (open, rest): (Vec<_>, Vec<_>) = self.bar.iter().filter(|b| self.side.shows(b.0)).partition(|b| !matches!(b.1.what, What::Island(_)));
        slots.extend(open.into_iter().chain(rest).map(|b| Slot::Bar(b.0)));
        slots
            .into_iter()
            .find_map(|s| {
                let f = self.surface(s)?;
                let below = || {
                    let What::Island(i) = f.what else { return None };
                    self.to_the_edge(st, i, f.rect).contains(x, y).then(|| ((x - f.rect.x).min(f.rect.w - 1.0), f.rect.h / 2.0))
                };
                let (lx, ly) = f.local(x, y).or_else(below)?;
                Some((s, f.page.hit(lx, ly)))
            })
            .or_else(|| self.dock_join().filter(|(_, bridge)| bridge.contains(x, y)).map(|_| (Slot::Pop, None)))
    }
    pub fn spot(&self, s: Slot, p: Place) -> Option<(&Spot, Rect)> {
        let f = self.surface(s)?;
        Some((f.page.spot(p)?, f.page.place(p)?.offset(f.rect.x, f.rect.y)))
    }
    pub fn button(&self, source: Option<Island>, what: &What, dock: &crate::dock::Page) -> Option<Rect> {
        self.bar.iter().find_map(|(i, s)| {
            if source.is_some_and(|wanted| wanted != *i) || !matches!(s.what, What::Island(_)) {
                return None;
            }
            button_in(s.rect, s.page.out.spots.iter().map(|b| (&b.act, b.r)), what, dock)
        })
    }
    pub fn island(&self, i: Island) -> Option<Rect> {
        self.bar.iter().find(|b| b.0 == i).map(|b| b.1.rect)
    }
    /// Fill the input seam too. Two independent rounded regions leave
    /// holes where the user crosses from their icons to the search box.
    fn dock_join(&self) -> Option<(Rect, Rect)> {
        let a = self.bar.iter().find(|(_, s)| s.has_dock_frame())?.1.rect;
        let page = self.pop.as_ref()?;
        let b = page.rect;
        let inset = |d: f32| (d.abs() * 0.5).min(a.h * 0.36);
        let x = a.x.max(b.x) + inset(a.x - b.x);
        let right = a.right().min(b.right()) - inset(a.right() - b.right());
        let depth = views::radius(&page.what, b.h).min(b.h * 0.5);
        let far = if a.y < b.y { b.y + depth } else { b.bottom() - depth };
        (right > x).then(|| (a, rect(x, a.cy().min(far), right - x, (a.cy() - far).abs())))
    }
    /// Use the displayed panel and its live trigger, never a neighbouring
    /// button or a previous menu's coordinates. Inline glass is its own trigger.
    pub fn panel_zone(&self, what: &What, pos: (i32, i32)) -> Option<crate::panel_leave::Zone> {
        let (x, y) = self.desktop_point(pos.0, pos.1);
        let surface = self.pop.iter().chain(self.bar.iter().map(|(_, s)| s)).find(|s| s.what == *what)?;
        if self.pop.as_ref().is_some_and(|p| p.what == *what) {
            if let Some((dock, bridge)) = self.dock_join() {
                if dock.contains(x, y) {
                    return Some(crate::panel_leave::Zone::Trigger);
                }
                if bridge.contains(x, y) {
                    return Some(crate::panel_leave::Zone::Panel);
                }
            }
        }
        let from = self.open_row.as_ref().filter(|held| held.row.expanded.is_none() && (held.panel.what == *what || held.panel.continues(self.m.id, what))).map(|held| held.panel.from);
        Some(crate::panel_leave::zone(surface.rect, views::radius(what, surface.rect.h), from.filter(|r| r.w > 0. && r.h > 0.), x, y))
    }

    /// The pointer is over the apps, at `x` in units of the interface, or no longer there.
    pub fn magnify(&self, x: Option<f32>, motion: Motion) {
        let _ = match x {
            Some(x) => {
                let left = self.island(Island::Apps).map_or(0.0, |r| r.x);
                self.lens.follow((x - left) * self.scale)
            }
            None => Ok(()),
        }
        .and_then(|_| self.lens.strength(x.is_some() as u8 as f32, motion.popover()));
    }
    pub fn lens_to(&self, x: f32) {
        let left = self.island(Island::Apps).map_or(0.0, |r| r.x);
        let _ = self.lens.follow((x - left) * self.scale);
    }

    pub fn levels(&self, v: &[f32; desktop_bar_platform::audio::BANDS], time: Duration) {
        for (_, s) in &self.bar {
            s.page.levels(v, time);
        }
    }
    pub fn has_wave(&self) -> bool {
        self.bar.iter().any(|b| self.side.shows(b.0) && b.1.page.has_wave())
    }

    /// Send islands over the edge (`false`) or bring them back (`true`), in a wave that starts at
    /// `from`, a place along the bar, or ends there. Returns how long the last one is on its way.
    fn carry(&self, st: &State, motion: Motion, from: Option<f32>, which: impl Fn(Island) -> Option<bool>) -> Duration {
        let x = from.unwrap_or(self.ctx.w / 2.0);
        let dy = self.strip_height() as f32 * if st.cfg.bar.edge == Edge::Bottom { 1.0 } else { -1.0 };
        // The pill alone comes out from below itself.
        let far = |r: Rect| if self.alone { 0.0 } else { (r.x - x).max(x - r.right()).max(0.0) };
        let list: Vec<_> = self.bar.iter().filter_map(|(i, s)| Some((far(s.rect), &self.carriers.iter().find(|c| c.0 == *i)?.1, which(*i)?))).collect();
        let (first, last) = list.iter().map(|l| l.0).fold((f32::MAX, 0.0f32), |a, f| (a.0.min(f), a.1.max(f)));
        let mut longest = Duration::ZERO;
        // Keep icons aligned with their hit targets horizontally. Moving the entire
        // group together lets a partially hidden row reverse without resetting icons.
        for (f, c, on) in list {
            let _ = if on {
                let after = motion.wave(f - first);
                let near = (1.0 - f / 600.0).max(0.0);
                c.enter(dy, motion.emerge(near), after, motion.content_in())
            } else {
                // The furthest go first, the last one is where the pointer was.
                let after = motion.wave((last - f) * 0.4);
                longest = longest.max(after);
                c.leave(dy, motion.sink(), after, motion.popover())
            };
        }
        longest + motion.popover()
    }

    /// Step aside, or come back. `from`: where along the bar the pointer is, if it is on this screen.
    pub fn step_aside(&mut self, st: &State, motion: Motion, side: Side, from: Option<f32>) {
        let was = std::mem::replace(&mut self.side, side);
        if was == side {
            return;
        }
        if side.suspend_input(self.kept_off) {
            // A fullscreen handoff must not leave a slide-out over the first frames.
            self.vanish(true);
            self.mask(st);
            return;
        }
        if side.shows(Island::Pill) {
            let alone = side == Side::Pill;
            self.unseen |= !was.shows(Island::Pill) && self.alone != alone;
            self.alone = alone;
        }
        let time = self.carry(st, motion, from, |i| Some(side.shows(i)).filter(|on| *on != was.shows(i)));
        if side == Side::Gone {
            // Ordinary auto-hide keeps the edge interactive as the islands slide away.
            self.hide_at = Some(Instant::now() + time + Duration::from_millis(60));
            win::raise(self.input);
        } else if was == Side::Gone {
            self.wake();
        }
        self.mask(st);
    }
    fn wake(&mut self) {
        self.hide_at = None;
        self.vanish(false);
        if !self.published {
            return;
        }
        win::visible(self.show, true);
        win::raise(self.show);
        win::raise(self.input);
    }
    /// Leave the edge to what is full screen: neither the pointer nor clicks end up with us there.
    pub fn keep_off(&mut self, st: &State, on: bool) {
        if std::mem::replace(&mut self.kept_off, on) != on {
            self.mask(st);
        }
    }
    /// The pointer touches the edge where the bar is hidden: answer at once.
    pub fn touched(&mut self, st: &State, motion: Motion, x: f32) {
        let time = motion.bloom();
        if time.is_zero() || self.side == Side::Here || self.kept_off || self.input_hidden {
            return;
        }
        if self.side == Side::Gone {
            self.wake();
            self.hide_at = Some(Instant::now() + time);
        }
        let _ = self.touch.at(x * self.scale, if st.cfg.bar.edge == Edge::Bottom { self.m.h as f32 } else { 0.0 }, time);
    }
    /// An island rises to meet the pointer.
    pub fn lift(&self, st: &State, i: Island, up: bool, motion: Motion) {
        let Some(s) = self.surface(Slot::Bar(i)).filter(|s| i != Island::Apps && (!up || matches!(s.what, What::Island(_)) && !s.has_dock_frame())) else { return };
        let dy = if st.cfg.bar.edge == Edge::Bottom { -3.0 } else { 3.0 } * self.scale;
        let _ = s.glass.lift(if up && !motion.reduced { dy.round() } else { 0.0 }, motion.follow());
    }
    /// Would something of this size show here, with the pointer there on the desktop?
    pub fn touches(&self, (w, h): (f32, f32), at: (i32, i32)) -> bool {
        // As it leans, it takes a little more.
        let (x, y, r) = (at.0 - self.m.x, at.1 - self.m.y, (w.max(h) * self.scale) as i32 + 40);
        x > -r && x < self.m.w + r && y > -r && y < self.m.h + r
    }
    /// Something of the stash hangs on the pointer. Screens next to each other show their part of it.
    pub fn hold(&mut self, motion: Motion, b: &Bitmap, size: (f32, f32), at: (i32, i32), lean: f32) -> Result<()> {
        let k = self.scale;
        if self.held.is_none() {
            if !self.touches(size, at) {
                return Ok(());
            }
            let (w, h) = ((size.0 * k).round(), (size.1 * k).round());
            // By its lower part, so that the place it goes to can be seen.
            let v = Held::new(&self.gfx, b, (w, h), (w / 2.0, h * 0.86), k, motion.follow())?;
            self.panels.Children()?.InsertAtTop(&v.root)?;
            if self.bin_hint.as_ref().is_some_and(|v| v.hot) {
                let _ = v.compact(true, motion);
            }
            self.held = Some(v);
            // Over windows that stay on top as well.
            self.raise();
        }
        let v = self.held.as_ref().unwrap();
        v.at((at.0 - self.m.x) as f32, (at.1 - self.m.y) as f32)?;
        v.lean(lean, motion.swing())
    }
    /// The button is up. What was held goes into the program below, or is gone at once.
    pub fn let_go(&mut self, motion: Motion, gently: bool) {
        let Some(v) = self.held.take() else { return };
        let time = if gently { motion.popover() } else { Duration::ZERO };
        if !time.is_zero() {
            let _ = v.leave(motion.retreat(), time);
        }
        self.fading_drags.push((v.root, Instant::now() + time));
    }
    pub fn end_flight(&mut self) -> bool {
        let Some(v) = self.shot_flight.take() else { return false };
        let _ = self.panels.Children().and_then(|c| c.Remove(&v));
        true
    }
    /// The picture of a screenshot flies from the pointer into the pill. Says when it is there; `None`
    /// if it cannot go.
    pub fn fly(&mut self, st: &State, motion: Motion, f: &Flight) -> Option<Duration> {
        if st.pill() != Pill::Shot {
            return None;
        }
        let (b, at) = (&f.picture, f.at);
        let time = motion.flight();
        let k = self.scale;
        let pill = self.surface(Slot::Bar(Island::Pill)).filter(|s| !time.is_zero() && self.side.shows(Island::Pill) && matches!(s.what, What::Island(_)))?.rect;
        let to = px(views::bar::shot_place(st)?.offset(pill.x, pill.y), k);
        // As large as the pointer can hold, and all of it on the screen.
        let w = (f.width * k).min(self.m.w as f32 / 3.0);
        let h = w * to.h / to.w;
        let on = |at: i32, size: f32, all: i32| (at as f32 - size / 2.0).clamp(12.0 * k, (all as f32 - size - 12.0 * k).max(12.0 * k));
        let from = rect(on(at.0 - self.m.x, w, self.m.w), on(at.1 - self.m.y, h, self.m.h), w, h);
        let v = desktop_bar_compose::play::fly(&self.gfx, b, k, from, to, views::bar::SHOT_ROUND * k, f.fresh, time).ok()?;
        self.panels.Children().and_then(|c| c.InsertAtTop(&v)).ok()?;
        self.shot_flight = Some(v);
        Some(time)
    }
    /// Something has landed in an island: it gives way for a moment.
    pub fn land(&self, i: Island, motion: Motion) {
        if let Some(s) = self.surface(Slot::Bar(i)).filter(|_| !motion.reduced && self.side.shows(i)) {
            let _ = s.glass.press(true, None).and_then(|_| s.glass.press(false, motion.bounce()));
        }
    }
    /// Suspend both windows even when a regular auto-hide is still in flight.
    /// Returning the edge or keyboard alone must not reveal the visual window.
    pub fn vanish(&mut self, gone: bool) {
        if std::mem::replace(&mut self.input_hidden, gone) == gone {
            return;
        }
        if gone {
            self.clear_fold();
            self.hide_at = None;
            win::visible(self.show, false);
            // Resume from the edge, including a very quick switch back.
            for (_, carrier) in &self.carriers {
                let _ = carrier.stow();
            }
        }
        if self.published {
            win::visible(self.input, !gone);
        }
    }

    /// Finish what was scheduled. Returns when to look again.
    pub fn tick(&mut self, now: Instant, st: &State) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut soon = |t: Option<Instant>| {
            if let Some(t) = t {
                next = Some(next.map_or(t, |n| n.min(t)));
            }
        };
        if let Some(b) = &self.bubble {
            if now >= b.until {
                self.hide_bubble();
            } else {
                soon(Some(b.until));
            }
        }
        for s in self.bar.iter_mut().map(|b| &mut b.1).chain([&mut self.pop, &mut self.sheet, &mut self.menu, &mut self.tip, &mut self.cargo].into_iter().flatten()) {
            soon(s.tick(now));
        }
        if let Some(g) = &self.folding {
            if let Some(end) = g.tick(now).ok().flatten() {
                soon(Some(end));
            } else {
                self.clear_fold();
            }
        }
        self.leaving.retain_mut(|(s, c)| {
            let t = s.tick(now);
            soon(t);
            // A surface on its way out lives until its glass is hidden.
            let keep = s.glass.leaving();
            if !keep {
                let _ = match c {
                    Some(c) => self.bars.Children().and_then(|k| k.Remove(&c.visual)),
                    None => self.panels.Children().and_then(|k| k.Remove(&s.glass.root)),
                };
            }
            keep
        });
        if self.thumbs_at.is_some_and(|t| now >= t) {
            let list = self.wanted_pictures();
            let retry = self.thumbs.shows(&list) && self.thumbs.incomplete();
            let _ = self.present_pictures(st, list, retry);
        }
        soon(self.thumbs_at);
        let panels = &self.panels;
        self.fading_drags.retain(|(v, t)| {
            if now >= *t {
                let _ = panels.Children().and_then(|c| c.Remove(v));
            }
            now < *t
        });
        soon(self.fading_drags.iter().map(|f| f.1).min());
        if self.hide_at.is_some_and(|t| now >= t) {
            self.hide_at = None;
            win::visible(self.show, false);
        }
        soon(self.hide_at);
        next
    }
    pub fn raise(&self) {
        if self.input_hidden {
            return;
        }
        if self.side != Side::Gone {
            win::raise(self.show);
            win::raise(self.input);
        } else if !self.kept_off {
            win::raise(self.input);
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.thumbs.clear();
        self.strip = None;
        crate::uia::forget(self.input);
        crate::drop::refuse(self.input);
        win::destroy(self.input);
        win::destroy(self.show);
    }
}

#[derive(Debug, PartialEq)]
enum ThumbPlan {
    Clear,
    Shown,
    Keep,
    Wait(Instant),
}

fn switcher_open(motion: Motion) -> Duration {
    motion.popover().mul_f32(0.6)
}

/// Decide whether live window previews need a new reveal timer. Repeated refreshes while a popover
/// is still opening must keep the first deadline instead of pushing it forward indefinitely.
fn plan_thumbs(list: &[(isize, Rect)], shown: bool, pending_at: Option<Instant>, pending_for: &[(isize, Rect)], now: Instant, delay: Duration) -> ThumbPlan {
    if list.is_empty() {
        return ThumbPlan::Clear;
    }
    if pending_at.is_some() && pending_for == list {
        return ThumbPlan::Keep;
    }
    if shown {
        return ThumbPlan::Shown;
    }
    ThumbPlan::Wait(now + delay)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn switching_bar_menus_leaves_only_the_new_panel_and_preserves_every_button() -> Result<()> {
        use desktop_bar_core::config::Size;
        use windows::Win32::System::WinRT::*;
        // This test registers the host's window classes and creates real
        // desktop targets. Give them a process lifetime just like the app.
        // Reinitialising an offscreen compositor on a later test thread
        // in the same process can crash Windows.UI.Composition.
        const CHILD: &str = "DESKTOP_BAR_OVERLAY_TEST";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "overlay::tests::switching_bar_menus_leaves_only_the_new_panel_and_preserves_every_button", "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && log.contains("1 passed"), "{} {log} {}", output.status, String::from_utf8_lossy(&output.stderr));
            return Ok(());
        }
        unsafe { RoInitialize(RO_INIT_SINGLETHREADED)? };
        let _queue =
            unsafe { CreateDispatcherQueueController(DispatcherQueueOptions { dwSize: size_of::<DispatcherQueueOptions>() as u32, threadType: DQTYPE_THREAD_CURRENT, apartmentType: DQTAT_COM_STA })? };
        win::register()?;
        let gfx = Gfx::new()?;
        widget_panels(&gfx)?;
        crowded_panels(&gfx)?;
        crate::minimize::tests::rendered_targets(&gfx)?;
        let look = desktop_bar_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "fr", accent: None };
        let mut st = State::new(Default::default(), look);
        st.cfg.home.media = true;
        st.cfg.home.calendar = true;
        st.cfg.home.notifications = true;
        st.track = Some(desktop_bar_platform::media::Track {
            app: "Player".into(),
            title: "Track".into(),
            artist: "Artist".into(),
            cover: None,
            playing: true,
            position: 1.,
            duration: 120.,
            at: Instant::now(),
            can_next: true,
            can_prev: true,
            can_seek: true,
            sources: 1,
        });
        switch_animation(&gfx, &mut st)?;
        popup_switch_animation(&gfx, &mut st)?;
        live_panel_geometry(&gfx, &mut st)?;
        st.cfg.general.size = Size::Small;
        st.cfg.bar.order = vec![Island::Status, Island::Pill, Island::Apps];
        st.cfg.feeds.clipboard = true;
        st.tasks = (0..29).map(|i| desktop_bar_core::tasks::Task { id: i.to_string(), windows: vec![], pinned: true }).collect();
        let m = Monitor { id: 1, name: "Test".into(), x: 0, y: 0, w: 1920, h: 1080, scale: 1., primary: true };
        let motion = Motion::default();
        {
            // Startup in fullscreen must never publish a blank topmost
            // window or its hit target, even for a single event cycle.
            let mut ui = Overlay::new(&gfx, &st, &m)?;
            let invisible = |h| unsafe { !windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(desktop_bar_platform::util::hwnd(h)).as_bool() };
            assert!(invisible(ui.show) && invisible(ui.input));
            ui.keep_off(&st, true);
            ui.step_aside(&st, motion, Side::Gone, None);
            ui.present(&st, motion, &Shown::default(), views::topic::ALL)?;
            assert!(invisible(ui.show) && invisible(ui.input));
            ui.keep_off(&st, false);
            ui.sync_reveal(&st, motion);
            assert!(invisible(ui.show) && invisible(ui.input));
        }
        for (win11, floating, edge) in
            [(false, true), (false, false), (true, true), (true, false)].into_iter().flat_map(|(win11, floating)| [Edge::Top, Edge::Bottom].map(|edge| (win11, floating, edge)))
        {
            st.win11 = win11;
            st.cfg.bar.edge = edge;
            st.cfg.bar.floating_panels = floating;
            // Use the real composition target but never show either window.
            let (show, input) = win::pair(0, 0, m.w, m.h)?;
            let mut ui = Overlay::inside(&gfx, &st, &m, show, input)?;
            let mut shown = Shown::default();
            ui.refresh(&st, motion, &shown, views::topic::ALL)?;
            let music = ui.island(Island::Pill).unwrap();
            let start = ui.button(Some(Island::Apps), &What::Start, &st.dock.page).unwrap();
            let clock = ui.button(Some(Island::Status), &What::Agenda, &st.dock.page).unwrap();
            assert!(ui.button(Some(Island::Pill), &What::Home, &st.dock.page).is_some());
            // Text feedback temporarily replaces the painted title, never the
            // player target or its neighbours, including a compact music pill.
            st.copy_until = Some(Instant::now() + Duration::from_secs(2));
            ui.refresh(&st, motion, &shown, views::topic::PILL)?;
            assert!(st.copy_feedback());
            assert_eq!(ui.island(Island::Pill), Some(music));
            assert_eq!(ui.button(Some(Island::Status), &What::Agenda, &st.dock.page), Some(clock));
            assert!(ui.button(Some(Island::Pill), &What::Home, &st.dock.page).is_some());
            st.copy_until = None;
            ui.refresh(&st, motion, &shown, views::topic::PILL)?;
            // No delay or tick between clicks. Include a close followed immediately by Start.
            for what in [
                Some(What::Home),
                Some(What::Agenda),
                Some(What::Start),
                Some(What::Quick(Quick::Main)),
                Some(What::Agenda),
                Some(What::Home),
                Some(What::Clips),
                None,
                Some(What::Start),
                Some(What::Clips),
            ] {
                let prior = ui.pop.as_ref().map(|s| s.glass.root.clone());
                // A stale trigger must not move the clipboard away from the restored pill.
                shown.panel = what.clone().map(|what| Panel { what, monitor: m.id, from: start, source: None });
                ui.refresh(&st, motion, &shown, views::topic::VIEW)?;
                if what.is_some() {
                    if let Some(previous) = prior {
                        if let Some(g) = ui.folding.as_ref().filter(|g| g.root == previous) {
                            assert!(g.leaving());
                            assert_eq!(previous.Parent()?, ui.bars);
                            assert_eq!(g.content.Children()?.Count()?, 0);
                            assert_eq!(g.above.Children()?.Count()?, 0);
                        } else {
                            assert!(previous.Parent().is_err());
                        }
                    }
                    assert!(ui.leaving.is_empty());
                    assert_eq!(ui.panels.Children()?.Count()?, i32::from(ui.pop.is_some()));
                }
                if matches!(what, Some(What::Start | What::Clips | What::Agenda)) {
                    if !floating && what == Some(What::Start) {
                        let grid = ui.button(Some(Island::Apps), &What::Start, &st.dock.page).unwrap();
                        let r = ui.open_row.as_ref().unwrap().row.adjacent.expect("Start stays inline with 29 apps");
                        assert_eq!(ui.pop.as_ref().unwrap().rect, r);
                        let (dock, bridge) = ui.dock_join().expect("single live backdrop");
                        assert_eq!(grid, start);
                        assert!(r.x <= grid.cx() && r.right() >= grid.cx());
                        assert!(if edge == Edge::Top { r.y == dock.bottom() } else { r.bottom() == dock.y });
                        assert!(bridge.contains(grid.cx(), if edge == Edge::Top { r.y } else { r.bottom() }));
                        assert_eq!(ui.hit(&st, grid.cx(), grid.cy()).unwrap().0, Slot::Bar(Island::Apps));
                        assert_eq!(ui.hit(&st, r.cx(), r.cy()).unwrap().0, Slot::Pop);
                        continue;
                    }
                    if let Some(owner) = ui.open_row.as_ref().unwrap().row.expanded {
                        assert!(!floating);
                        assert_eq!(Some(owner), panel_owner(what.as_ref().unwrap()));
                        assert!(ui.pop.is_none());
                        let s = ui.surface(Slot::Bar(owner)).unwrap();
                        assert_eq!(Some(&s.what), what.as_ref());
                        assert!(ui.bar.iter().all(|(i, other)| *i == owner || other.rect.right() <= s.rect.x || other.rect.x >= s.rect.right()));
                        assert_eq!(ui.hit(&st, s.rect.cx(), s.rect.cy()).unwrap().0, Slot::Bar(owner));
                        continue;
                    }
                    let popup = ui.pop.as_ref().unwrap();
                    assert_eq!(Some(&popup.what), what.as_ref());
                    if !floating {
                        assert!(ui.dock_join().is_some());
                        assert_eq!(ui.open_row.as_ref().unwrap().row.adjacent, Some(popup.rect));
                        assert_eq!(ui.hit(&st, popup.rect.cx(), popup.rect.cy()).unwrap().0, Slot::Pop);
                        continue;
                    }
                    assert_eq!(ui.island(Island::Pill), Some(music));
                    assert_eq!(ui.surface(Slot::Bar(Island::Pill)).unwrap().what, What::Island(Island::Pill));
                    for (_, island) in &ui.bar {
                        assert!(match edge {
                            Edge::Top => popup.rect.y >= island.rect.bottom() + 9.9,
                            Edge::Bottom => popup.rect.bottom() <= island.rect.y - 9.9,
                        });
                    }
                    let anchor = match what {
                        Some(What::Start) => start,
                        Some(What::Agenda) => clock,
                        _ => music,
                    };
                    let expected = layout::popover(&st, ui.ctx, anchor, views::size(&st, &gfx.shared, ui.ctx, &popup.what));
                    assert_eq!(popup.rect, expected);
                    assert!(matches!(ui.hit(&st, popup.rect.cx(), popup.rect.cy()), Some((Slot::Pop, _))));
                }
            }
            if !floating {
                // A close and reopen between frames should switch directly
                // to the requested inline content without a leftover page.
                let mut extra_tasks = st.tasks.split_off(3);
                for (inline, owner, next) in [(What::Home, Island::Pill, What::Clips), (What::Quick(Quick::Main), Island::Status, What::Start)] {
                    shown.panel = Some(Panel { what: inline.clone(), monitor: m.id, from: music, source: None });
                    ui.refresh(&st, motion, &shown, views::topic::ALL)?;
                    assert_eq!(ui.surface(Slot::Bar(owner)).unwrap().what, inline);
                    for (_, island) in &ui.bar {
                        island.glass.move_to(island.glass.target(), None)?;
                    }
                    shown.panel = None;
                    ui.refresh(&st, motion, &shown, views::topic::VIEW)?;
                    shown.panel = Some(Panel { what: next.clone(), monitor: m.id, from: start, source: None });
                    ui.refresh(&st, motion, &shown, views::topic::VIEW)?;
                    assert!(ui.leaving.is_empty());
                    assert!(ui.bar.iter().all(|(_, s)| s.what != inline));
                    let held = &ui.open_row.as_ref().unwrap().row;
                    if next == What::Start {
                        assert_eq!(held.adjacent, Some(ui.pop.as_ref().unwrap().rect));
                        assert!(ui.button(Some(Island::Apps), &next, &st.dock.page).is_some());
                    } else {
                        assert_eq!(held.expanded, Some(Island::Pill));
                        assert_eq!(ui.surface(Slot::Bar(Island::Pill)).unwrap().what, next);
                    }
                }
                let order = std::mem::replace(&mut st.cfg.bar.order, vec![Island::Apps, Island::Status]);
                shown.panel = Some(Panel { what: What::Clips, monitor: m.id, from: start, source: None });
                ui.refresh(&st, motion, &shown, views::topic::ALL)?;
                assert!(ui.island(Island::Pill).is_none());
                let popup = ui.pop.as_ref().unwrap();
                let (button, _) = ui.dock_join().expect("shortcut stays attached when its button is hidden");
                assert!((popup.rect.cx() - button.cx()).abs() < 1.0);
                st.cfg.bar.order = order;
                st.tasks.append(&mut extra_tasks);
            }
            // Alternating focus between a game and the desktop never leaves a strip
            // over the game's frame, even when the bar edge is at the bottom.
            for show in [true, false, true, false] {
                ui.virtual_edge(&st, show)?;
                assert_eq!(ui.edge_wall.visual.IsVisible()?, show);
                let h = ui.strip_height() as f32;
                assert_eq!(ui.edge_wall.visual.Size()?.Y, h);
                assert_eq!(ui.edge_wall.visual.Offset()?.Y, if edge == Edge::Bottom { m.h as f32 - h } else { 0. });
            }
        }
        mixed_display_handoff(&gfx, &mut st)
    }

    // Compare the first, intermediate and destination shapes on each
    // switch. A final layout check alone misses an instant jump.
    fn switch_animation(gfx: &Rc<Gfx>, st: &mut State) -> Result<()> {
        use Island::*;
        let old = std::mem::replace(&mut st.cfg.bar.order, vec![Batteries, Status, Pill, Apps, ShowDesktop]);
        let m = Monitor { id: 9, name: "Motion".into(), x: -1920, y: 0, w: 1920, h: 1080, scale: 1.0, primary: false };
        st.win11 = true;
        st.cfg.bar.floating_panels = false;
        for edge in [Edge::Top, Edge::Bottom] {
            st.cfg.bar.edge = edge;
            for count in [4, 9, 15] {
                st.tasks = (0..count).map(|i| desktop_bar_core::tasks::Task { id: format!("sample{i}"), windows: vec![], pinned: true }).collect();
                let (show, input) = win::pair(0, 0, m.w, m.h)?;
                let mut ui = Overlay::inside(gfx, st, &m, show, input)?;
                let motion = Motion::default();
                let mut shown = Shown::default();
                ui.refresh(st, motion, &shown, views::topic::ALL)?;
                let check = |glass: &Glass, grows: bool| {
                    let now = Instant::now();
                    let a = glass.shape(now).rect;
                    let b = glass.shape(now + Duration::from_millis(65)).rect;
                    let c = glass.target().rect;
                    assert!(if grows { a.h < b.h && b.h < c.h } else { a.h > b.h && b.h > c.h }, "{edge:?} {count}: {a:?} -> {b:?} -> {c:?}");
                    let y = |r: Rect| if edge == Edge::Top { r.y } else { r.bottom() };
                    assert!((y(a) - y(c)).abs() < 1. && (y(b) - y(c)).abs() < 1.);
                };
                for what in [What::Home, What::Start, What::Widget(Batteries), What::Start, What::Home, What::Widget(Batteries), What::Home] {
                    let owner = panel_owner(&what).unwrap();
                    let prior = shown.panel.as_ref().map(|p| panel_owner(&p.what).unwrap());
                    let from = ui.button(Some(owner), &what, &st.dock.page).unwrap();
                    shown.panel = Some(Panel { what, monitor: m.id, from, source: Some(owner) });
                    ui.refresh(st, motion, &shown, views::topic::VIEW)?;
                    let glass = |i| {
                        let s = ui.surface(Slot::Bar(i)).unwrap();
                        if i == Apps {
                            s.dock_glass().expect("Start must keep its shared backdrop until folded")
                        } else {
                            &s.glass
                        }
                    };
                    if let Some(i) = prior {
                        check(glass(i), false);
                    }
                    check(glass(owner), true);
                    if owner == Apps {
                        check(&ui.pop.as_ref().unwrap().glass, true);
                    }
                    for (_, s) in &ui.bar {
                        s.glass.move_to(s.glass.target(), None)?;
                    }
                    if let Some(s) = &ui.pop {
                        s.glass.move_to(s.glass.target(), None)?;
                    }
                    glass(owner).move_to(glass(owner).target(), None)?;
                    ui.tick(Instant::now() + Duration::from_secs(2), st);
                    assert_eq!(ui.surface(Slot::Bar(Apps)).unwrap().dock_glass().is_some(), owner == Apps);
                }
                // Reverse a close before the compositor can finish. The same
                // outline must continue from its current position.
                let mut frame = None;
                for what in [What::Start, What::Widget(Batteries), What::Start] {
                    let owner = panel_owner(&what).unwrap();
                    let from = ui.button(Some(owner), &what, &st.dock.page).unwrap();
                    shown.panel = Some(Panel { what, monitor: m.id, from, source: Some(owner) });
                    ui.refresh(st, motion, &shown, views::topic::VIEW)?;
                    let g = ui.surface(Slot::Bar(Apps)).unwrap().dock_glass().unwrap();
                    assert_eq!(*frame.get_or_insert_with(|| g.root.clone()), g.root);
                    assert_eq!(g.target().rect.h > 100., owner == Apps);
                }
                ui.yield_start();
                assert!(frame.unwrap().Parent().is_err());
                assert!(ui.folding.is_none());
            }
        }
        st.cfg.bar.order = old;
        Ok(())
    }

    // An overflowing dock must still animate both halves of a switch.
    // A grouped battery can share its row without covering the other button.
    fn popup_switch_animation(gfx: &Rc<Gfx>, st: &mut State) -> Result<()> {
        use Island::*;
        let old = st.cfg.bar.clone();
        for (win11, floating, count, scale) in [(true, true, 9, 1.25), (false, false, 9, 1.5), (true, false, 80, 1.), (true, false, 4, 1.)] {
            let grouped = count == 4;
            st.win11 = win11;
            st.cfg.bar.floating_panels = floating;
            st.cfg.bar.order = vec![Batteries, Downloads, Status, Pill, Apps, ShowDesktop];
            let mut plan = st.cfg.bar.plan("");
            plan.set_joined(Downloads, grouped);
            st.cfg.bar.save_plan("", plan);
            st.tasks = (0..count).map(|i| desktop_bar_core::tasks::Task { id: format!("pin{i}"), windows: vec![], pinned: true }).collect();
            let m = Monitor { id: 10, name: "Popup".into(), x: 1920, y: 0, w: 1920, h: 1080, scale, primary: false };
            for (edge, reduced) in [Edge::Top, Edge::Bottom].into_iter().flat_map(|edge| [false, true].map(|reduced| (edge, reduced))) {
                st.cfg.bar.edge = edge;
                let mut ui = Overlay::new(gfx, st, &m)?;
                let motion = Motion { reduced, ..Default::default() };
                let mut shown = Shown::default();
                ui.refresh(st, motion, &shown, views::topic::ALL)?;
                let mut was_popup = false;
                let mut origin = None;
                for what in [What::Home, What::Widget(Batteries), What::Start, What::Widget(Batteries), What::Home, What::Start] {
                    let owner = panel_owner(&what).unwrap();
                    let from = ui.button(Some(owner), &what, &st.dock.page).unwrap();
                    shown.panel = Some(Panel { what: what.clone(), monitor: m.id, from, source: Some(owner) });
                    ui.refresh(st, motion, &shown, views::topic::VIEW)?;
                    let now = Instant::now();
                    let mid = now + Duration::from_millis(65);
                    if edge == Edge::Bottom && scale <= 1.25 {
                        assert_eq!(*origin.get_or_insert(ui.input_bounds.1), ui.input_bounds.1);
                        assert!(ui.input_bounds.1 >= ui.strip_height());
                    }
                    assert_eq!(ui.folding.is_some(), was_popup && !reduced);
                    if let Some(g) = &ui.folding {
                        assert!(g.shape(now).rect.h > g.shape(mid).rect.h && g.shape(mid).rect.h > g.target().rect.h);
                        assert_eq!(g.content.Children()?.Count()? + g.above.Children()?.Count()?, 0);
                    }
                    if owner == Batteries {
                        assert_eq!(ui.open_row.as_ref().unwrap().row.adjacent.is_some(), grouped);
                    }
                    let s = ui.pop.as_ref().unwrap_or_else(|| ui.surface(Slot::Bar(owner)).unwrap());
                    assert_eq!(s.what, what);
                    let g = &s.glass;
                    if reduced {
                        assert_eq!(g.shape(mid), g.target());
                    } else {
                        let (a, b, c) = (g.shape(now).rect, g.shape(mid).rect, g.target().rect);
                        assert!(a.h < b.h && b.h < c.h, "{what:?} {edge:?} {count} {scale}: {a:?} -> {b:?} -> {c:?}");
                    }
                    was_popup = ui.pop.is_some() && ui.dock_join().is_none();
                    // Advance both sides before checking another complete
                    // switch. tick services deadlines, not compositor springs.
                    for s in ui.bar.iter().map(|b| &b.1).chain(ui.pop.iter()) {
                        s.glass.move_to(s.glass.target(), None)?;
                    }
                    ui.tick(now + Duration::from_secs(2), st);
                    assert!(ui.folding.is_none());
                    assert_eq!(ui.bars.Children()?.Count()? as usize, ui.bar.len());
                }
                // A shorter menu must not leave a dead area where the taller
                // one used to be, even when we keep the window's origin.
                let tallest = ui.input_bounds;
                let what = What::Widget(Batteries);
                let from = ui.button(Some(Batteries), &what, &st.dock.page).unwrap();
                shown.panel = Some(Panel { what, monitor: m.id, from, source: Some(Batteries) });
                ui.refresh(st, motion, &shown, views::topic::VIEW)?;
                let tight = desktop_bar_core::layout::input_bounds(&ui.region, m.w, m.h);
                if edge == Edge::Bottom {
                    assert_eq!(ui.input_bounds.1, tallest.1);
                    assert!(tight.1 > tallest.1);
                    assert_eq!(ui.input_bounds.1 + ui.input_bounds.3, m.h);
                    assert!(ui.hit(st, from.cx(), tallest.1 as f32 / ui.scale).is_none());
                } else {
                    assert_eq!(ui.input_bounds, tight);
                }
                shown.panel = None;
                ui.refresh(st, motion, &shown, views::topic::VIEW)?;
                assert!(ui.panel_top.is_none());
                assert_eq!(ui.input_bounds, desktop_bar_core::layout::input_bounds(&ui.region, m.w, m.h));
            }
        }
        st.cfg.bar = old;
        Ok(())
    }

    // Check the rendered app buttons as well as the layout. Exercise
    // existing overflow, a full bar, and too little room for even More.
    fn crowded_panels(gfx: &Rc<Gfx>) -> Result<()> {
        use Island::*;
        let mut st = State::new(Default::default(), desktop_bar_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None });
        st.cfg.feeds.clipboard = true;
        st.cfg.bar.order = vec![Status, Pill, Apps, ShowDesktop];
        for (count, scale, narrow) in [(22, 1., false), (28, 1., false), (80, 1.25, false), (80, 2., true)] {
            let m = Monitor { id: 12, name: "Busy".into(), x: -1920, y: 0, w: if narrow { 1440 } else { 1920 }, h: 1080, scale, primary: false };
            st.tasks = (0..count).map(|i| desktop_bar_core::tasks::Task { id: format!("App {i}"), windows: vec![i as isize + 1], pinned: true }).collect();
            for (edge, reduced) in [Edge::Top, Edge::Bottom].into_iter().flat_map(|e| [false, true].map(|r| (e, r))) {
                st.cfg.bar.edge = edge;
                st.cfg.bar.floating_panels = false;
                let motion = Motion { reduced, ..Default::default() };
                let mut ui = Overlay::new(gfx, &st, &m)?;
                let mut shown = Shown::default();
                ui.refresh(&st, motion, &shown, views::topic::ALL)?;
                let geometry = |ui: &Overlay| ui.bar.iter().map(|(i, s)| (*i, s.rect)).collect::<Vec<_>>();
                let original = geometry(&ui);
                let normal = ui.island(Apps).unwrap();
                let visible = ui.ctx.apps;
                let strip = ui.strip_height();
                let from = ui.island(Pill).unwrap();
                let button = |ui: &Overlay, what| ui.button(Some(Apps), &what, &st.dock.page);
                let more = What::Widget(Apps);
                shown.panel = Some(Panel { what: What::Clips, monitor: m.id, source: None, from });
                for floating in [false, true, false] {
                    st.cfg.bar.floating_panels = floating;
                    ui.refresh(&st, motion, &shown, views::topic::VIEW)?;
                    let held = &ui.open_row.as_ref().unwrap().row;
                    let dock = ui.surface(Slot::Bar(Apps)).unwrap();
                    assert_eq!(held.compact_slot, st.dock.panel_slot(m.id));
                    assert_eq!(ui.strip_height(), strip);
                    assert!(ui.leaving.is_empty());
                    if floating || narrow {
                        assert_eq!(geometry(&ui), original);
                        assert_eq!(ui.ctx.apps, visible);
                        assert!(held.compact_slot.is_none());
                        let page = ui.pop.as_ref().unwrap();
                        assert_eq!(ui.dock_join().is_some(), !floating);
                        assert_eq!(held.adjacent, (!floating).then_some(page.rect));
                        if !floating {
                            let (source, bridge) = ui.dock_join().unwrap();
                            assert_eq!(source, from);
                            let at = if edge == Edge::Top { page.rect.y } else { page.rect.bottom() };
                            assert!(bridge.contains(from.cx(), at));
                            // On a bottom bar the seam itself is the first
                            // pixel of the trigger. Check one pixel each side.
                            let inward = if edge == Edge::Top { 1. } else { -1. } / ui.scale;
                            assert!(ui.hit(&st, bridge.cx(), at).is_some());
                            assert_eq!(ui.hit(&st, bridge.cx(), at + inward).unwrap().0, Slot::Pop);
                            assert_eq!(ui.hit(&st, bridge.cx(), at - inward).unwrap().0, Slot::Bar(Pill));
                        }
                    } else {
                        assert_eq!(held.expanded, Some(Pill));
                        assert!(held.compact_slot.is_some() && dock.rect.w < normal.w);
                        assert!(ui.pop.is_none());
                        if count == 22 {
                            assert_eq!(ui.ctx.apps, count, "spacing alone should keep every app visible");
                        } else {
                            assert!(ui.ctx.apps < visible, "only complete buttons can stay in the strip");
                        }
                        let now = Instant::now();
                        let start = dock.glass.shape(now).rect.w;
                        let mid = dock.glass.shape(now + Duration::from_millis(65)).rect.w;
                        let end = dock.glass.target().rect.w;
                        assert!(if reduced { start == end } else { start > mid && mid > end }, "{start} {mid} {end}");
                    }
                    assert!(ui.island(ShowDesktop).is_some());
                    assert_eq!(button(&ui, more.clone()).is_some(), ui.ctx.apps < count);
                    assert!(button(&ui, What::Start).is_some());
                    let spots = &dock.page.out.spots;
                    assert_eq!(spots.len(), 1 + ui.ctx.apps + usize::from(ui.ctx.apps < count));
                    // A compact panel borrows slots. Every task should still
                    // minimize into its current button or the overflow menu.
                    assert_eq!(dock.page.out.minimize.len(), count);
                    for &(hwnd, icon) in &dock.page.out.minimize {
                        let target = button(&ui, What::Windows(format!("App {}", hwnd - 1))).or_else(|| button(&ui, more.clone())).unwrap();
                        assert!(target.contains(dock.rect.x + icon.cx(), dock.rect.y + icon.cy()));
                    }
                    for spot in spots {
                        let r = spot.r.offset(dock.rect.x, dock.rect.y);
                        assert!(r.x >= dock.rect.x && r.right() <= dock.rect.right() + 0.01);
                        assert!(matches!(ui.hit(&st, r.cx(), r.cy()), Some((Slot::Bar(Apps), Some(_)))));
                    }
                    let during = geometry(&ui);
                    for topic in [views::topic::APPS, views::topic::PILL, views::topic::ALL] {
                        ui.refresh(&st, motion, &shown, topic)?;
                        assert_eq!(geometry(&ui), during);
                    }
                    for s in ui.bar.iter().map(|p| &p.1).chain(ui.pop.iter()) {
                        s.glass.move_to(s.glass.target(), None)?;
                        if let Some(g) = s.dock_glass() {
                            g.move_to(g.target(), None)?;
                        }
                    }
                }
                // Opening More restores the usual row, even when the last
                // button only existed because the previous panel needed room.
                if count != 22 {
                    let more_button = button(&ui, more.clone()).unwrap();
                    shown.panel = Some(Panel { what: more, monitor: m.id, source: Some(Apps), from: more_button });
                    ui.refresh(&st, motion, &shown, views::topic::VIEW)?;
                    assert_eq!(ui.dock_join().unwrap().0, normal);
                    assert_eq!(geometry(&ui), original);
                    assert_eq!(st.dock.panel_slot(m.id), None);
                    assert_eq!(crate::dock::matches(&st, m.id).len(), count);
                }
                shown.panel = None;
                ui.refresh(&st, motion, &shown, views::topic::VIEW)?;
                ui.tick(Instant::now() + Duration::from_secs(2), &st);
                assert!(ui.bar.iter().all(|(_, s)| !s.has_frame()));
                assert!(ui.pop.is_none() && ui.leaving.is_empty());
                assert_eq!(geometry(&ui), original);
                assert_eq!(ui.ctx.apps, visible);
                assert!(!st.cfg.bar.floating_panels);
            }
        }
        Ok(())
    }

    // Exercise the actual glass, logical hit targets and physical cursor
    // coordinates together. This display lives left of and above the main one.
    fn widget_panels(gfx: &Rc<Gfx>) -> Result<()> {
        use crate::panel_leave::Zone;
        use Island::*;
        let mut st = State::new(Default::default(), desktop_bar_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None });
        st.win11 = true;
        st.cfg.feeds.clipboard = true;
        st.cfg.feeds.screen_time = true;
        st.stats.disks = vec![Default::default(); 2];
        st.cfg.bar.order = vec![Disk, Memory, Cpu, Network, Status, Pill, Apps, Downloads, Bin, Ai, ScreenTime, Wallpaper, ShowDesktop];
        let m = Monitor { id: 7, name: "Left".into(), x: -3840, y: -600, w: 3840, h: 2160, scale: 1.25, primary: false };
        for edge in [Edge::Top, Edge::Bottom] {
            st.cfg.bar.edge = edge;
            let motion = Motion { reduced: edge == Edge::Bottom, ..Default::default() };
            let mut ui = Overlay::new(gfx, &st, &m)?;
            let mut shown = Shown::default();
            ui.refresh(&st, motion, &shown, views::topic::ALL)?;
            let strip = ui.strip_height();
            let to_screen = |r: Rect| (m.x + (r.cx() * m.scale).round() as i32, m.y + (r.cy() * m.scale).round() as i32);
            let widgets = [Disk, Memory, Cpu, Network, Downloads, Bin, Ai, ScreenTime, Wallpaper].map(What::Widget);
            for what in widgets.into_iter().chain([What::Clips, What::Agenda, What::Start, What::Home, What::Quick(Quick::Main)]) {
                let owner = panel_owner(&what).unwrap();
                let button = if what == What::Clips { ui.island(Pill) } else { ui.button(Some(owner), &what, &st.dock.page) }.unwrap();
                shown.panel = Some(Panel { what: what.clone(), monitor: m.id, from: button, source: (what != What::Clips).then_some(owner) });
                for floating in [false, true, false] {
                    st.cfg.bar.floating_panels = floating;
                    ui.refresh(&st, motion, &shown, views::topic::VIEW)?;
                    let slot = if floating || owner == Apps { Slot::Pop } else { Slot::Bar(owner) };
                    let surface = ui.surface(slot).unwrap();
                    let r = surface.rect;
                    assert_eq!(surface.what, what);
                    assert_eq!(ui.hit(&st, r.cx(), r.cy()).unwrap().0, slot);
                    assert_eq!(ui.panel_zone(&what, to_screen(r)), Some(Zone::Panel));
                    assert_eq!(ui.panel_zone(&what, (50, 50)), Some(Zone::Away));
                    assert_eq!(ui.strip_height(), strip);
                    if motion.reduced {
                        assert_eq!(surface.glass.shape(Instant::now()), surface.glass.target());
                    }
                    let held = ui.open_row.as_ref().unwrap();
                    assert_eq!(held.row.adjacent.is_some(), !floating && owner == Apps);
                    assert_eq!(held.row.expanded, (!floating && owner != Apps).then_some(owner));
                    if slot == Slot::Pop {
                        assert_eq!(ui.panel_zone(&what, to_screen(held.panel.from)), Some(Zone::Trigger));
                    }
                    let edge_distance = if edge == Edge::Top { r.y } else { ui.ctx.h - r.bottom() };
                    assert_eq!(edge_distance * ui.scale > strip as f32, floating, "{what:?} {r:?}");
                    for (_, other) in ui.bar.iter().filter(|(_, s)| s.what != what) {
                        assert!(!crate::landing::overlaps(r, other.rect), "{what:?} {:?} {:?}", r, other.rect);
                    }
                    assert!(ui.button(Some(Apps), &What::Start, &st.dock.page).is_some());
                    assert!(ui.island(ShowDesktop).is_some());
                    if what == What::Start {
                        assert_eq!(ui.dock_join().is_some(), !floating);
                        if let Some((dock, bridge)) = ui.dock_join() {
                            assert_eq!(ui.panel_zone(&what, to_screen(dock)), Some(Zone::Trigger));
                            assert_ne!(ui.panel_zone(&what, to_screen(bridge)), Some(Zone::Away));
                        }
                    }
                }
            }
            // Explorer can open its own menu before or after ours has
            // started to fade. No stale glass or dead icon row can remain.
            shown.panel = None;
            ui.refresh(&st, motion, &shown, views::topic::VIEW)?;
            for during_fade in [false, true] {
                let grid = ui.button(Some(Apps), &What::Start, &st.dock.page).unwrap();
                shown.panel = Some(Panel { what: What::Start, monitor: m.id, source: None, from: grid });
                ui.refresh(&st, motion, &shown, views::topic::VIEW)?;
                let page = ui.pop.as_ref().unwrap().glass.root.clone();
                assert_eq!(ui.button(Some(Apps), &What::Start, &st.dock.page), Some(grid));
                assert!(ui.dock_join().is_some());
                shown.panel = None;
                if during_fade {
                    ui.refresh(&st, motion, &shown, views::topic::VIEW)?;
                }
                ui.yield_start();
                assert!(page.Parent().is_err());
                assert!(ui.pop.is_none() && ui.dock_join().is_none());
                assert!(ui.leaving.iter().all(|(s, _)| s.what != What::Start));
                ui.refresh(&st, motion, &shown, views::topic::VIEW)?;
                assert_eq!(ui.button(Some(Apps), &What::Start, &st.dock.page), Some(grid));
            }
        }
        Ok(())
    }

    // The previous monitor can still have a fading panel when a second
    // shortcut arrives. Check the composition trees and hit regions together.
    fn mixed_display_handoff(gfx: &Rc<Gfx>, st: &mut State) -> Result<()> {
        use desktop_bar_core::arrange::Zone;
        st.win11 = true;
        st.cfg.bar.all_screens = true;
        st.cfg.bar.floating_panels = true;
        st.cfg.general.size = desktop_bar_core::config::Size::Normal;
        st.displays = vec![(1, "Main".into()), (2, "Left".into())];
        let mut plan = st.cfg.bar.plan("");
        plan.place(Island::Apps, Zone::Left, 0);
        st.cfg.bar.save_plan("Left", plan);
        let main = Monitor { id: 1, name: "Main".into(), x: 0, y: 0, w: 1920, h: 1080, scale: 1., primary: true };
        let left = Monitor { id: 2, name: "Left".into(), x: -2560, y: -360, w: 2560, h: 1440, scale: 1.5, primary: false };
        let motion = Motion::default();
        for edge in [Edge::Bottom, Edge::Top] {
            st.cfg.bar.edge = edge;
            let mut screens = [Overlay::new(gfx, st, &main)?, Overlay::new(gfx, st, &left)?];
            let mut shown = Shown::default();
            for ui in &mut screens {
                ui.refresh(st, motion, &shown, views::topic::ALL)?;
            }
            for (i, what) in [(0, What::Home), (1, What::Clips), (0, What::Start), (1, What::Start), (0, What::Clips), (1, What::Agenda)] {
                st.monitor = screens[i].m.id;
                // Simulate a stale origin from the other monitor's music panel.
                let from = screens[1 - i].island(Island::Pill).unwrap();
                shown.panel = Some(Panel { what: what.clone(), monitor: st.monitor, source: None, from });
                for ui in &mut screens {
                    ui.refresh(st, motion, &shown, views::topic::VIEW)?;
                    if ui.m.id != st.monitor {
                        assert!(ui.pop.is_none());
                        assert_eq!(ui.panels.Children()?.Count()?, 0, "old panel still drawn after changing monitors");
                        continue;
                    }
                    let panel = ui.pop.as_ref().unwrap();
                    let r = panel.rect;
                    assert_eq!(panel.what, what);
                    assert_eq!(ui.panels.Children()?.Count()?, 1);
                    let anchor = panel.glass.root.CenterPoint()?;
                    let near = if edge == Edge::Bottom { r.bottom() } else { r.y };
                    assert!((anchor.Y - near * ui.scale).abs() < 1.0);
                    for (_, bar) in &ui.bar {
                        assert!(if edge == Edge::Bottom { r.bottom() < bar.rect.y } else { r.y > bar.rect.bottom() });
                    }
                    let x = (r.cx() * ui.scale).round() as i32;
                    let y = (r.cy() * ui.scale).round() as i32;
                    let (lx, ly) = ui.desktop_point(x + ui.m.x, y + ui.m.y);
                    assert!(matches!(ui.hit(st, lx, ly), Some((Slot::Pop, _))));
                    assert!(ui.region.iter().any(|&(l, t, r, b, _)| l <= x && x < r && t <= y && y < b));
                    if what == What::Start && i == 1 {
                        assert_eq!(r.x, layout::MARGIN, "left-aligned Start must follow its own display");
                    }
                }
            }
        }
        Ok(())
    }

    // Use real composition targets on the test's existing dispatcher. The
    // original failure changed mode at 13 apps on 1080p or 4 at 125%.
    fn live_panel_geometry(gfx: &Rc<Gfx>, st: &mut State) -> Result<()> {
        st.win11 = true;
        st.cfg.home.spectrum = true;
        st.stats.disks = vec![Default::default()];
        let motion = Motion::default();
        for (scale, count, floating) in [(1.0, 13, false), (1.25, 4, false), (1.0, 2, false), (1.5, 44, true), (2.0, 36, false)] {
            let m = Monitor { id: 1, name: "Test".into(), x: 0, y: 0, w: 1920, h: 1080, scale, primary: true };
            for edge in [Edge::Top, Edge::Bottom] {
                st.cfg.bar.edge = edge;
                st.cfg.bar.floating_panels = floating;
                st.tasks = (0..count).map(|i| desktop_bar_core::tasks::Task { id: format!("task{i}"), windows: vec![], pinned: true }).collect();
                let (show, input) = win::pair(0, 0, m.w, m.h)?;
                let mut ui = Overlay::inside(gfx, st, &m, show, input)?;
                let mut shown = Shown::default();
                for what in [What::Quick(Quick::Main), What::Clips, What::Start, What::Home, What::Agenda] {
                    for short_first in [true, false] {
                        let mut titles = ["Hi", "A very long song title that exceeds the maximum width on this monitor"];
                        if !short_first {
                            titles.reverse()
                        }
                        st.track.as_mut().unwrap().title = titles[0].into();
                        shown.panel = None;
                        ui.refresh(st, motion, &shown, views::topic::ALL)?;
                        let source = panel_owner(&what);
                        let from = ui.button(source, &what, &st.dock.page).or_else(|| ui.island(Island::Pill)).unwrap();
                        shown.panel = Some(Panel { what: what.clone(), monitor: m.id, source, from });
                        ui.refresh(st, motion, &shown, views::topic::VIEW)?;
                        let geometry = |u: &Overlay| (u.pop.as_ref().map(|s| s.rect), u.bar.iter().map(|(i, s)| (*i, s.rect)).collect::<Vec<_>>());
                        let before = geometry(&ui);
                        let row = &ui.open_row.as_ref().unwrap().row;
                        if !floating && what == What::Start {
                            assert_eq!(row.adjacent, before.0);
                            assert!(row.adjacent.is_some());
                        } else if floating {
                            assert!(before.0.is_some() && row.adjacent.is_none());
                        } else {
                            assert!(row.expanded == source || row.attached.is_some(), "{what:?} should stay in the bar");
                            assert_eq!(row.adjacent, before.0);
                        }
                        if count == 2 {
                            if what == What::Start {
                                assert!(row.adjacent.is_some());
                                assert_eq!(row.adjacent, before.0);
                            } else {
                                assert_eq!(row.expanded, source);
                                assert!(before.0.is_none(), "{what:?} must expand on its own island");
                            }
                        }
                        st.track.as_mut().unwrap().title = titles[1].into();
                        ui.refresh(st, motion, &shown, views::topic::PILL)?;
                        assert_eq!(before, geometry(&ui), "{what:?} {edge:?} {scale} {count}");
                        if what == What::Start {
                            for text in ["a", "apps", ""] {
                                st.drafts.insert(Field::Search, desktop_bar_core::edit::TextBox::new(text));
                                ui.refresh(st, motion, &shown, views::topic::VIEW)?;
                                assert_eq!(before, geometry(&ui), "typing moved Start on {edge:?} at {scale}x floating={floating}");
                            }
                            st.drafts.remove(&Field::Search);
                        }
                        if what == What::Quick(Quick::Main) {
                            shown.panel.as_mut().unwrap().what = What::Quick(Quick::Sound);
                            ui.refresh(st, motion, &shown, views::topic::VIEW)?;
                            assert_eq!(before.0.map(|r| r.x), geometry(&ui).0.map(|r| r.x));
                            shown.panel.as_mut().unwrap().what = what.clone();
                            ui.refresh(st, motion, &shown, views::topic::VIEW)?;
                            assert_eq!(before, geometry(&ui));
                        }
                    }
                }
            }
        }
        st.track.as_mut().unwrap().title = "Track".into();
        Ok(())
    }

    #[test]
    fn unrelated_menus_do_not_reuse_the_previous_glass() {
        let panels = [
            What::Start,
            What::Home,
            What::Agenda,
            What::Quick(Quick::Main),
            What::Clips,
            What::Widget(Island::Bin),
            What::Widget(Island::Downloads),
            What::Widget(Island::Cpu),
            What::Windows("demo".into()),
            What::Switcher,
        ];
        for old in &panels {
            for next in &panels {
                assert_eq!(shares_glass(old, next), old == next, "{old:?} to {next:?}");
            }
        }
        assert!(shares_glass(&What::Quick(Quick::Sound), &What::Quick(Quick::Main)));
        assert!(shares_glass(&What::Settings(Page::General), &What::Settings(Page::Look)));
    }

    #[test]
    fn drag_coordinates_are_local_to_the_source_display() {
        let shown = Shown { held: Some((2, Island::Apps, 1520.0)), ..Default::default() };
        assert_eq!(shown.held_on(1), None);
        assert_eq!(shown.held_on(2), Some((Island::Apps, 1520.0)));
    }

    #[test]
    fn strip_notifications_keep_the_existing_deadline_until_explorer_settles() {
        let start = Instant::now();
        let due = start + Duration::from_millis(100);
        let next = strip_recheck(start, Some(due), || panic!("too early"));
        assert_eq!(next, Some(due));
        let retry = strip_recheck(due, next, || true);
        assert_eq!(retry, Some(due + Duration::from_millis(500)));
        assert_eq!(strip_recheck(due, retry, || panic!("still pending")), retry);
        assert_eq!(strip_recheck(retry.unwrap(), retry, || false), None);
        // A new launch checks immediately, even during the settling interval.
        assert_eq!(strip_recheck(start, None, || false), None);
        assert!(strip_recheck(start, None, || true).is_some());
    }

    #[test]
    fn transient_overlap_does_not_flicker_or_extend_the_hide_deadline() {
        let mut hide = AutoHide::default();
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        assert_eq!(hide.update(t, true, false), Some(at(120)));
        assert_eq!(hide.update(at(40), false, false), None);
        assert!(!hide.away);
        assert_eq!(hide.update(at(60), true, false), Some(at(180)));
        assert_eq!(hide.update(at(140), true, false), Some(at(180)));
        assert_eq!(hide.update(at(180), true, false), None);
        assert!(hide.away);
        assert_eq!(hide.update(at(220), false, false), Some(at(340)));
        assert_eq!(hide.update(at(250), true, false), None);
        assert!(hide.away);
        assert_eq!(hide.update(at(300), false, false), Some(at(420)));
        assert_eq!(hide.update(at(420), false, false), None);
        assert!(!hide.away);
        assert_eq!(hide.update(at(430), true, true), None, "fullscreen needs the edge immediately");
        assert!(hide.away);
    }

    #[test]
    fn grid_menu_keeps_the_click_even_if_the_same_app_has_a_button_beside_start() {
        let click = rect(1040.0, 412.0, 0.0, 0.0);
        let mut menu = Panel { what: What::Menu(Menu::App("Chat".into())), monitor: 2, from: click, source: None };
        let app = Act::App("Chat".into());
        menu.follow_app(rect(15.0, 7.0, 820.0, 40.0), [(&app, rect(47.0, 0.0, 42.0, 40.0))].into_iter());
        assert_eq!(menu.from, click);
    }

    #[test]
    fn grouped_buttons_follow_their_own_position_on_either_edge_after_start_closes() {
        use crate::dock::Page;
        let look = desktop_bar_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None };
        let mut st = State::new(Default::default(), look);
        let disk = What::Widget(Island::Disk);
        let ram = What::Widget(Island::Memory);
        let a = Act::Toggle(disk.clone());
        let b = Act::Toggle(ram.clone());
        let buttons = [(&a, rect(0., 0., 70., 40.)), (&b, rect(70., 0., 120., 40.))];
        for edge in [Edge::Top, Edge::Bottom] {
            st.cfg.bar.edge = edge;
            for (monitor, width, x) in [(1, 1920., 340.), (2, 1536., 52.)] {
                let ctx = Ctx { monitor, w: width, h: 1080., apps: 20 };
                let top = if edge == Edge::Top { 10. } else { 1030. };
                let row = rect(x, top, 190., 40.);
                for (what, offset) in [(&disk, 35.), (&ram, 130.)] {
                    let source = button_in(row, buttons.into_iter(), what, &Page::All).unwrap();
                    assert_eq!(source.cx(), x + offset);
                    let r = layout::above(&st, ctx, source, (280., 300.), 10.);
                    assert!(r.x <= source.cx() && source.cx() < r.right());
                    assert!(if edge == Edge::Top { r.y > row.bottom() } else { r.bottom() < row.y });
                }
            }
        }
    }

    #[test]
    fn quick_navigation_preserves_the_trigger_on_the_same_monitor_only() {
        let look = desktop_bar_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None };
        let mut st = State::new(Default::default(), look);
        st.win11 = true;
        st.cfg.bar.floating_panels = false;
        st.cfg.bar.order.push(Island::Tray);
        let mut p = Panel { what: What::Quick(Quick::Main), monitor: 2, from: rect(88., 10., 50., 40.), source: Some(Island::Tray) };
        for page in [Quick::Sound, Quick::Wifi, Quick::Microphone, Quick::Main] {
            let next = What::Quick(page);
            assert!(p.continues(2, &next));
            assert!(!p.continues(1, &next));
            assert_eq!(p.expansion(&st), Some(Island::Tray));
            p.what = next;
        }
        assert!(!p.continues(2, &What::Home));
        st.cfg.bar.order.retain(|&i| i != Island::Status);
        assert_eq!(p.expansion(&st), Some(Island::Tray));
        st.cfg.bar.order.push(Island::Status);
        p.source = Some(Island::Status);
        assert_eq!(p.expansion(&st), Some(Island::Status));
        p.what = What::Home;
        assert_eq!(p.expansion(&st), Some(Island::Status), "stay at the clock instead of opening on a distant media pill");
        p.what = What::Start;
        p.source = Some(Island::Apps);
        let clicked = p.expansion(&st);
        p.source = None;
        assert_eq!(clicked, Some(Island::Apps));
        assert_eq!(clicked, p.expansion(&st), "keep the same Start behavior on mouse and keyboard");
        st.cfg.bar.floating_panels = true;
        p.what = What::Quick(Quick::Main);
        assert_eq!(p.expansion(&st), None);
    }

    #[test]
    fn a_numbered_folder_uses_its_button_not_the_entire_app_row() {
        use crate::dock::Page;
        let folder = Page::Folder("Work".into());
        let start = Act::Toggle(What::Start);
        let more = Page::All.action();
        let work = folder.clone().action();
        let buttons = [(&start, rect(5., 0., 42., 40.)), (&work, rect(47., 0., 42., 40.)), (&more, rect(299., 0., 42., 40.))];
        let row = rect(222., 10., 346., 40.);
        let apps = What::Widget(Island::Apps);
        assert_eq!(button_in(row, buttons.into_iter(), &apps, &folder).unwrap().cx(), 290.);
        assert_eq!(button_in(row, buttons.into_iter(), &apps, &Page::All).unwrap().cx(), 542.);
    }

    #[test]
    fn app_menu_follows_the_icon_when_start_closes() {
        let act = Act::App("notes".into());
        let other = Act::App("files".into());
        let buttons = [(&other, rect(0.0, 0.0, 40.0, 40.0)), (&act, rect(42.0, 0.0, 40.0, 40.0))];
        let click = rect(156.0, 735.0, 0.0, 0.0);
        let mut menu = Panel { what: What::Menu(Menu::App("notes".into())), monitor: 1, from: click, source: Some(Island::Apps) };
        menu.follow_app(rect(100.0, 720.0, 112.0, 40.0), buttons.into_iter());
        assert_eq!(menu.from, click);
        let row = rect(360.0, 720.0, 112.0, 40.0);
        menu.follow_app(row, buttons.into_iter());
        assert_eq!(menu.from, rect(422.0, 740.0, 0.0, 0.0));
        let mut overflow = Panel { what: What::Menu(Menu::App("other".into())), monitor: 1, from: click, source: Some(Island::Apps) };
        overflow.follow_app(row, buttons.into_iter());
        assert_eq!(overflow.from, click);
    }

    #[test]
    fn refreshes_do_not_starve_pending_window_previews() {
        let t0 = Instant::now();
        let delay = Duration::from_millis(180);
        let a = [(1, rect(10.0, 20.0, 160.0, 90.0))];
        let b = [(2, rect(10.0, 20.0, 160.0, 90.0))];

        assert_eq!(plan_thumbs(&a, false, None, &[], t0, delay), ThumbPlan::Wait(t0 + delay));
        // Another refresh arrives before the reveal deadline: keep the original deadline.
        assert_eq!(plan_thumbs(&a, false, Some(t0 + delay), &a, t0 + Duration::from_millis(80), delay), ThumbPlan::Keep);
        // One or more sources failed. A refresh must preserve the one retry even
        // though the original list has been applied to a healthy device.
        assert_eq!(plan_thumbs(&a, true, Some(t0 + delay), &a, t0, delay), ThumbPlan::Keep);
        // Once shown on a healthy device, no extra timer is armed.
        assert_eq!(plan_thumbs(&a, true, None, &[], t0 + delay, delay), ThumbPlan::Shown);
        // Switching to another app reschedules for the new target.
        assert_eq!(plan_thumbs(&b, false, Some(t0 + delay), &a, t0 + Duration::from_millis(100), delay), ThumbPlan::Wait(t0 + Duration::from_millis(100) + delay));
        // If the preview device is lost (`shown == false`), a refresh schedules recovery immediately.
        assert_eq!(plan_thumbs(&a, false, None, &[], t0 + Duration::from_secs(5), delay), ThumbPlan::Wait(t0 + Duration::from_secs(5) + delay));
        assert_eq!(plan_thumbs(&[], false, Some(t0 + delay), &a, t0, delay), ThumbPlan::Clear);
    }
    #[test]
    fn clipboard_stays_in_the_bar_at_each_display_scale_unless_floating_is_on() {
        use desktop_bar_core::config::Size;
        let sh = Gfx::fonts().unwrap();
        let look = desktop_bar_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None };
        let mut st = State::new(Default::default(), look);
        st.win11 = true;
        st.cfg.feeds.clipboard = true;
        st.cfg.bar.order = vec![Island::Apps, Island::Pill, Island::Status];
        for (width, height, dpi, tasks) in [(3840., 2160., 1., 3), (1920., 1080., 1.25, 16), (1366., 768., 1.5, 40), (2560., 1440., 1.75, 6), (1920., 1080., 2., 60)] {
            st.tasks = (0..tasks).map(|i| desktop_bar_core::tasks::Task { id: i.to_string(), windows: vec![], pinned: true }).collect();
            for size in [Size::Veyqn, Size::Small, Size::Normal, Size::Large, Size::Larger] {
                st.cfg.general.size = size;
                let k = dpi * size.factor();
                let mut ctx = Ctx { monitor: 1, w: width / k, h: height / k, apps: 0 };
                for edge in [Edge::Top, Edge::Bottom] {
                    st.cfg.bar.edge = edge;
                    for floating in [false, true] {
                        st.cfg.bar.floating_panels = floating;
                        let closed = layout::islands(&st, &sh, &mut ctx, None).places;
                        let from = closed.iter().find(|p| p.0 == Island::Pill).map_or(rect(ctx.w / 2., 0., 0., 0.), |p| p.1);
                        let panel = Panel { what: What::Clips, monitor: ctx.monitor, from, source: None };
                        let size = views::size(&st, &sh, ctx, &panel.what);
                        let count = ctx.apps;
                        let open = layout::islands(&st, &sh, &mut ctx, panel.expansion(&st).map(|i| (i, size)));
                        assert!(ctx.apps <= count);
                        if open.compact_slot.is_none() {
                            assert_eq!(ctx.apps, count);
                        }
                        assert_eq!(open.places.len(), closed.len());
                        if width == 3840. && !floating {
                            assert_eq!(open.expanded, Some(Island::Pill));
                        }
                        if let Some(owner) = open.expanded {
                            assert_eq!(owner, Island::Pill);
                            assert!(!floating);
                            let r = open.places.iter().find(|p| p.0 == owner).unwrap().1;
                            assert_eq!(r.w, size.0);
                            assert!(if edge == Edge::Top { r.y == from.y } else { (r.bottom() - from.bottom()).abs() < 0.01 });
                            assert!(open.places.iter().all(|(i, a)| *i == owner || a.right() <= r.x || a.x >= r.right()));
                            continue;
                        }
                        assert_eq!(open.expanded, None);
                        assert_eq!(open.places, closed);
                        if !floating {
                            let r = open.adjacent.expect("unfold from the bar when even a compact dock won't fit");
                            assert!(open.attached.is_some());
                            assert!(r.x >= 0. && r.right() <= ctx.w && r.y >= 0. && r.bottom() <= ctx.h + 0.001);
                            for (_, island) in closed {
                                if island.x < r.right() && r.x < island.right() {
                                    assert!(if edge == Edge::Top { r.y >= island.bottom() } else { r.bottom() <= island.y + 0.001 });
                                }
                            }
                            continue;
                        }
                        assert!(open.adjacent.is_none());
                        let r = layout::popover(&st, ctx, from, size);
                        assert!(r.x >= 0. && r.right() <= ctx.w && r.y >= 0. && r.bottom() <= ctx.h);
                        for (_, island) in closed {
                            assert!(if edge == Edge::Top { r.y >= island.bottom() + 9.9 } else { r.bottom() <= island.y - 9.9 });
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn start_follows_the_preference_on_crowded_bars_on_both_windows_versions() {
        use desktop_bar_core::config::Size;
        let sh = Gfx::fonts().unwrap();
        let look = desktop_bar_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "fr", accent: None };
        let mut st = State::new(Default::default(), look);
        st.cfg.general.size = Size::Small;
        st.cfg.bar.order = vec![Island::Status, Island::Pill, Island::Apps];
        st.cfg.bar.floating_panels = false;
        st.cfg.bar.magnify = false;
        let k = st.cfg.general.size.factor();
        let mut ctx = Ctx { monitor: 1, w: 1920. / k, h: 1080. / k, apps: 0 };
        for count in [29, 30, 70] {
            st.tasks = (0..count).map(|i| desktop_bar_core::tasks::Task { id: i.to_string(), windows: vec![], pinned: true }).collect();
            for edge in [Edge::Top, Edge::Bottom] {
                st.cfg.bar.edge = edge;
                let closed = layout::islands(&st, &sh, &mut ctx, None).places;
                let row = closed.iter().find(|p| p.0 == Island::Apps).unwrap().1;
                let from = rect(row.x + 5., row.y, views::bar::dock_slot(&st, ctx.monitor), row.h);
                for win11 in [false, true] {
                    st.win11 = win11;
                    for floating in [false, true] {
                        st.cfg.bar.floating_panels = floating;
                        for source in [None, Some(Island::Apps)] {
                            let panel = Panel { what: What::Start, monitor: ctx.monitor, from, source };
                            let size = views::size(&st, &sh, ctx, &panel.what);
                            let open = layout::start_row(&st, &sh, &mut ctx, size);
                            assert_eq!(open.expanded, None);
                            if !floating {
                                let r = open.adjacent.expect("extend Start from the dock");
                                let dock = open.places.iter().find(|p| p.0 == Island::Apps).unwrap().1;
                                assert!(r.w >= 420. && r.w <= size.0);
                                assert_eq!(open.places, closed);
                                assert!(r.x <= from.cx() && r.right() >= from.cx() && r.y >= 0. && r.bottom() <= ctx.h);
                                assert!(if edge == Edge::Top { r.y >= dock.bottom() } else { r.bottom() <= dock.y + 0.01 });
                                assert!(ctx.apps > 0 && ctx.apps <= count);
                                assert_eq!(layout::islands(&st, &sh, &mut ctx, None).places, closed);
                                continue;
                            }
                            assert_eq!(open.places, closed);
                            assert!(open.attached.is_none() && open.adjacent.is_none());
                            let r = layout::popover(&st, ctx, from, size);
                            assert!(r.x <= from.cx() && r.right() >= from.cx());
                            assert_eq!((if edge == Edge::Top { r.y } else { ctx.h - r.bottom() } * k).round(), 56.);
                        }
                    }
                }
            }
        }
    }

    fn grows_from(st: &State, monitor: isize, w: &What) -> Option<Island> {
        Panel { what: w.clone(), monitor, from: Rect::default(), source: None }.expansion(st)
    }

    #[test]
    fn win10_honours_the_same_preference_and_start_tracks_its_own_button() {
        let look = desktop_bar_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None };
        let mut st = State::new(Default::default(), look);
        st.win11 = false;
        st.cfg.bar.all_screens = true;
        st.displays.push((2, "Other".into()));
        let start = Act::Toggle(What::Start);
        let buttons = [(&start, rect(5., 0., 42., 40.))];
        for floating in [false, true] {
            st.cfg.bar.floating_panels = floating;
            for edge in [Edge::Top, Edge::Bottom] {
                st.cfg.bar.edge = edge;
                for (monitor, x) in [(1, 8.), (2, 620.)] {
                    let ctx = Ctx { monitor, w: 1920., h: 1080., apps: 34 };
                    let row = rect(x, if edge == Edge::Top { 10. } else { 1030. }, 1018., 40.);
                    for w in [What::Start, What::Home, What::Clips, What::Code, What::Shot, What::Quick(Quick::Main), What::Quick(Quick::Sound)] {
                        assert_eq!(grows_from(&st, monitor, &w), panel_owner(&w).filter(|_| !floating));
                    }
                    let button = button_in(row, buttons.into_iter(), &What::Start, &crate::dock::Page::All).unwrap();
                    let panel = layout::popover(&st, ctx, button, (640., 680.));
                    assert_eq!(panel.x, (button.cx() - 320.).max(8.));
                    assert!(if edge == Edge::Top { panel.y >= row.bottom() } else { panel.bottom() <= row.y });
                }
            }
        }
    }

    #[test]
    fn floating_panels_leave_their_islands_in_place() {
        let look = desktop_bar_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None };
        let mut st = State::new(Default::default(), look);
        st.win11 = true;
        for floating in [false, true, false] {
            st.cfg.bar.floating_panels = floating;
            assert_eq!(grows_from(&st, 1, &What::Start), (!floating).then_some(Island::Apps));
            for what in [What::Home, What::Code, What::Shot, What::Clips] {
                assert_eq!(grows_from(&st, 1, &what), (!floating).then_some(Island::Pill));
            }
            for what in [What::Quick(Quick::Main), What::Agenda, What::Weather] {
                assert_eq!(grows_from(&st, 1, &what), (!floating).then_some(Island::Status));
            }
            for widget in [Island::Disk, Island::Memory, Island::Cpu, Island::Apps, Island::Downloads, Island::Bin, Island::Ai] {
                assert_eq!(grows_from(&st, 1, &What::Widget(widget)), (!floating).then_some(widget));
            }
            assert_eq!(grows_from(&st, 1, &What::Windows("demo".into())), (!floating).then_some(Island::Apps));
            for what in [What::Switcher, What::Tip("demo".into())] {
                assert_eq!(grows_from(&st, 1, &what), None);
            }
        }
    }
    #[test]
    fn hidden_owners_grow_from_the_correct_display_and_edge() {
        let look = desktop_bar_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None };
        let mut st = State::new(Default::default(), look);
        st.win11 = true;
        st.cfg.bar.floating_panels = false;
        st.cfg.bar.all_screens = true;
        st.displays.push((2, "Second".into()));
        let mut plan = st.cfg.bar.plan("");
        plan.show(Island::Pill, false);
        plan.show(Island::Status, false);
        plan.show(Island::Apps, false);
        plan.show(Island::Disk, false);
        st.cfg.bar.save_plan("Second", plan);
        let sh = Gfx::fonts().unwrap();
        for w in [What::Start, What::Home, What::Clips, What::Quick(Quick::Main), What::Widget(Island::Disk), What::Agenda] {
            assert_eq!(grows_from(&st, 1, &w), panel_owner(&w));
            assert_eq!(grows_from(&st, 2, &w), panel_owner(&w));
            for edge in [Edge::Top, Edge::Bottom] {
                st.cfg.bar.edge = edge;
                let mut ctx = Ctx { apps: 0, monitor: 2, w: 1280., h: 720. };
                let open = layout::islands(&st, &sh, &mut ctx, panel_owner(&w).map(|i| (i, (360., 400.))));
                let page = open.adjacent.unwrap();
                let anchor = open.places.iter().find(|p| Some(p.0) == open.attached).unwrap().1;
                assert!(page.x <= anchor.cx() && anchor.cx() <= page.right());
                assert!(if edge == Edge::Top { page.y >= anchor.bottom() } else { page.bottom() <= anchor.y + 0.001 });
            }
        }
        let ctx = Ctx { apps: 0, monitor: 2, w: 1920.0, h: 1080.0 };
        st.cfg.bar.edge = Edge::Bottom;
        let panel = layout::popover(&st, ctx, rect(1000.0, 1030.0, 40.0, 40.0), (360.0, 400.0));
        assert_eq!(panel.cx(), 1020.0);
        assert!(panel.y > ctx.h / 2.0 && panel.bottom() < 1030.0);
    }
    #[test]
    fn fullscreen_is_per_monitor_and_does_not_require_game_mode() {
        assert!(Side::Gone.suspend_input(true));
        assert!(!Side::Here.suspend_input(false));
        assert!(!Side::Gone.suspend_input(false), "the other monitor still needs its reveal strip");
        assert!(!Side::Panel.suspend_input(true), "Alt+Tab needs the keyboard");
        assert!(!Side::Here.suspend_input(true), "Start can open over a game");
    }
    #[test]
    fn leaving_fullscreen_restores_the_edge_before_the_bar() {
        let mut hide = AutoHide::default();
        let t = Instant::now();
        assert_eq!(hide.update(t, true, true), None);
        let side = |away| Side::of(Scene { away, ..Default::default() });
        assert!(side(hide.away).suspend_input(true));
        // A normal auto-hidden bar stays hidden, but the pointer can call it back.
        assert_eq!(hide.update(t, true, false), None);
        assert_eq!(side(hide.away), Side::Gone);
        assert!(!side(hide.away).suspend_input(false));
        // Otherwise keep the usual small delay before coming back.
        let due = hide.update(t, false, false).unwrap();
        assert_eq!(side(hide.away), Side::Gone);
        assert_eq!(hide.update(due, false, false), None);
        assert_eq!(side(hide.away), Side::Here);
    }
    #[test]
    fn the_bar_leaves_only_when_nobody_needs_it() {
        let away = Scene { away: true, ..Default::default() };
        assert_eq!(Side::of(Scene { news: true, middle: true, ..Default::default() }), Side::Here);
        assert_eq!(Side::of(away), Side::Gone);
        assert_eq!(Side::of(Scene { revealed: true, ..away }), Side::Here);
        assert_eq!(Side::of(Scene { used: true, news: true, ..away }), Side::Here);
        assert_eq!(Side::of(Scene { news: true, middle: true, ..away }), Side::Pill);
        assert_eq!(Side::of(Scene { middle: true, ..away }), Side::Panel);
        assert!(Side::Pill.shows(Island::Pill) && !Side::Pill.shows(Island::Apps));
    }
}
