//! Where the islands of one screen go.
use crate::state::State;
use crate::ui::Ctx;
use crate::views::bar;
use desktop_bar_compose::painter::Shared;
use desktop_bar_core::arrange::{Plan, Zone};
use desktop_bar_core::config::{Edge, Island, Size};
use desktop_bar_core::layout::{fit_apps, Item, Placed};
use desktop_bar_core::{rect, Rect};

#[cfg(test)]
const GAP: f32 = 8.0;
pub const MARGIN: f32 = 8.0;
/// The strip kept free for the bar.
pub const STRIP: f32 = bar::PILL_H + MARGIN * 2.0 - 4.0;

/// Dimensions in the same logical coordinates as the glass and its hit
/// targets. Windows gets the rounded strip once per monitor. Expanded
/// panels and notifications never change the desktop reservation.
#[derive(Clone, Copy)]
pub struct Band {
    pub button: f32,
    pub pill: f32,
    pub inset: f32,
    strip: f32,
}

impl Band {
    pub fn new(size: Size) -> Self {
        if size == Size::Veyqn {
            // Match the Windows 10 small taskbar at 100% DPI, while keeping
            // text and popovers readable. Vertical padding is only 1–2 px.
            let k = size.factor();
            Self { button: 26.0 / k, pill: 28.0 / k, inset: 1.0 / k, strip: 30.0 / k }
        } else {
            Self { button: bar::H, pill: bar::PILL_H, inset: MARGIN, strip: STRIP }
        }
    }
    pub fn pixels(self, scale: f32) -> i32 {
        (self.strip * scale).round() as i32
    }
}

pub fn band(st: &State) -> Band {
    Band::new(st.cfg.general.size)
}

/// A joined button travels with its glass. Protect the whole group, even
/// when the user put Show Desktop in the middle of it on just one display.
fn desktop_group(plan: &Plan) -> Option<Island> {
    let at = plan.order.iter().position(|&i| i == Island::ShowDesktop)?;
    plan.order[..=at].iter().rev().copied().find(|&i| !plan.joined(i))
}

/// Keep tray switches under the pointer as pins change. Limit that shift
/// before it can push Show Desktop past either edge of the monitor.
pub fn anchor_tray(st: &State, ctx: Ctx, places: &mut Vec<(Island, Rect)>, old_x: f32) {
    let Some((_, status)) = places.iter().find(|p| p.0 == Island::Status) else { return };
    let desktop = desktop_group(&st.cfg.bar.plan(st.display_key(ctx.monitor)));
    let mut dx = old_x - status.x;
    for &(i, r) in places.iter() {
        if i == Island::Status || i == Island::ShowDesktop || Some(i) == desktop {
            dx = dx.clamp((MARGIN - r.x).min(0.0), (ctx.w - MARGIN - r.right()).max(0.0));
        }
    }
    places.retain_mut(|(_, r)| {
        r.x += dx;
        r.x >= MARGIN - 0.001 && r.right() <= ctx.w - MARGIN + 0.001
    });
}

/// Pin the outer lanes to their own edges. The middle sits on the
/// monitor centre unless a longer side actually needs that space.
fn arrange(items: &[Item<Island>], plan: &Plan, screen: f32, gap: f32) -> Vec<Placed<Island>> {
    let mut row = Vec::with_capacity(items.len());
    let lane = |zone| items.iter().filter(move |p| plan.zone(p.kind) == zone);
    let width = |zone| (lane(zone).map(|p| p.w + gap).sum::<f32>() - gap).max(0.0);
    let right = screen - MARGIN - width(Zone::Right);
    let center = width(Zone::Center);
    let min = MARGIN + width(Zone::Left) + if lane(Zone::Left).next().is_some() { gap } else { 0.0 };
    let max = right - center - if lane(Zone::Right).next().is_some() { gap } else { 0.0 };
    let mid = ((screen - center) / 2.0).clamp(min, max.max(min));
    for (zone, mut x) in [(Zone::Left, MARGIN), (Zone::Center, mid), (Zone::Right, right)] {
        for item in lane(zone) {
            row.push(Placed { kind: item.kind, x, w: item.w });
            x += item.w + gap;
        }
    }
    row
}

#[derive(Clone)]
pub struct Row {
    pub places: Vec<(Island, Rect)>,
    /// A dedicated island can turn into its own panel.
    pub expanded: Option<Island>,
    /// Separate input page, either in a shared lane or joined to its inner edge.
    pub adjacent: Option<Rect>,
    /// Source of a continuous backdrop. The page and its buttons stay independent.
    pub attached: Option<Island>,
    /// The app strip borrows a narrower slot only for this opening.
    pub compact_slot: Option<f32>,
}

/// The dock and a joined group remain single items for lane alignment.
/// Split the reserved panel out only after aligning all three lanes.
struct SharedPanel {
    lead: Island,
    original: f32,
    before: bool,
    width: f32,
    height: f32,
}

impl Row {
    /// Keep the slots that the user saw when they opened a panel. Changes in
    /// task count can use those slots (including More) without moving Start.
    /// The vertical extent of an expanded page can still follow its content.
    pub fn update(&mut self, st: &State, ctx: &mut Ctx, request: Option<(Island, (f32, f32))>) {
        let resize = |r: &mut Rect| {
            if let Some((_, (_, h))) = request {
                let bottom = st.cfg.bar.edge == Edge::Bottom;
                let inset = if bottom { ctx.h - r.bottom() } else { r.y };
                r.h = h.min((ctx.h - MARGIN - inset).max(1.0));
                if bottom {
                    r.y = ctx.h - inset - r.h;
                }
            }
        };
        for (i, r) in &mut self.places {
            if *i == Island::Apps {
                let slot = self.compact_slot.unwrap_or_else(|| bar::dock_slot(st, ctx.monitor));
                ctx.apps = fit_apps(bar::dock_count(st, ctx.monitor), slot, 10.0 + slot, r.w + 0.001);
            }
            if Some(*i) == self.expanded {
                resize(r);
            }
        }
        if let Some(r) = &mut self.adjacent {
            resize(r);
        }
    }
}

pub fn islands(st: &State, sh: &Shared, ctx: &mut Ctx, request: Option<(Island, (f32, f32))>) -> Row {
    layout_row(st, sh, ctx, request)
}

/// Start is a continuation of the app strip. The closed layout is authoritative:
/// opening it cannot move a button, compact a widget or change overflow.
pub fn start_row(st: &State, sh: &Shared, ctx: &mut Ctx, size: (f32, f32)) -> Row {
    let mut row = islands(st, sh, ctx, None);
    if !st.cfg.bar.floating_panels {
        row.attach(*ctx, st.cfg.bar.edge, Island::Apps, size, true);
    }
    row
}

impl Row {
    /// On a narrow display, unfold away from the row using one outline.
    /// A keyboard shortcut can outlive its hidden button. In that case use
    /// the centre of this display's row, never a coordinate from another one.
    fn attach(&mut self, ctx: Ctx, edge: Edge, lead: Island, (preferred, height): (f32, f32), start: bool) {
        let limit = preferred.min(ctx.w - 2. * MARGIN).max(1.);
        let button = self.places.iter().find(|(i, _)| *i == lead).or_else(|| self.places.iter().min_by(|a, b| (a.1.cx() - ctx.w / 2.).abs().total_cmp(&(b.1.cx() - ctx.w / 2.).abs())));
        let Some(&(i, bar)) = button else {
            // Even with every button hidden, the keyboard page grows from the edge.
            let h = height.min(ctx.h - MARGIN).max(1.);
            self.adjacent = Some(rect((ctx.w - limit) / 2., if edge == Edge::Bottom { ctx.h - h } else { 0. }, limit, h));
            return;
        };
        self.attached = Some(i);
        let grid = start && i == Island::Apps;
        let width = if grid { bar.w.clamp(420_f32.min(limit), limit) } else { limit };
        let center = if grid { bar.cx().min(bar.x + width / 2.) } else { bar.cx() };
        self.adjacent = Some(joined_body(&self.places, ctx, edge, center, (width, height)));
    }
}

pub fn joined_body(places: &[(Island, Rect)], ctx: Ctx, edge: Edge, center: f32, (width, height): (f32, f32)) -> Rect {
    let x = (center - width / 2.).clamp(MARGIN, (ctx.w - MARGIN - width).max(MARGIN));
    let bottom = edge == Edge::Bottom;
    let depth = |r: Rect| if bottom { ctx.h - r.y } else { r.bottom() };
    // A wider page can pass under a taller neighbour, including a live notification.
    let seam = places.iter().filter(|(_, r)| r.x < x + width && r.right() > x).map(|(_, r)| depth(*r)).fold(0., f32::max);
    let h = height.min(ctx.h - seam - MARGIN).max(1.);
    rect(x, if bottom { ctx.h - seam - h } else { seam }, width, h)
}

/// Preserve as many whole buttons as possible, then use the most generous
/// pitch that fits. Start and More are real slots, including at the last pixel.
/// Do not touch the closed row if even that minimum cannot fit.
fn borrow_dock(st: &State, ctx: &mut Ctx, items: &mut [Item<Island>], count: usize, slot: f32, needed: f32) -> Option<f32> {
    let dock = items.iter_mut().find(|item| item.kind == Island::Apps)?;
    let room = dock.w - needed;
    let min = bar::panel_min_slot(st, ctx.monitor);
    let current = 1 + ctx.apps + usize::from(ctx.apps < count);
    let buttons = (((room - 10. + 0.001) / min).floor() as usize).min(current);
    if buttons < 1 + usize::from(count > 0) {
        return None;
    }
    let pitch = ((room - 10.) / buttons as f32).clamp(min, slot);
    dock.w = 10. + pitch * buttons as f32;
    ctx.apps = fit_apps(count, pitch, 10. + pitch, dock.w + 0.001);
    Some(pitch)
}

fn layout_row(st: &State, sh: &Shared, ctx: &mut Ctx, request: Option<(Island, (f32, f32))>) -> Row {
    let plan = st.cfg.bar.plan(st.display_key(ctx.monitor));
    let desktop = desktop_group(&plan);
    let order = &plan.order;
    let mid = order.iter().position(|i| *i == Island::Pill).unwrap_or(order.len() / 2);
    let mut gap = plan.gap as f32;
    let budget = (ctx.w - MARGIN * 2.0).max(1.0);
    let mut tight = Vec::new();
    let mut items: Vec<_> = order
        .iter()
        .copied()
        .filter(|&i| !plan.joined(i))
        .filter_map(|i| {
            let (w, min) = if i == Island::Apps { (0.0, 0.0) } else { bar::widths(st, sh, *ctx, i, &plan) };
            if i == Island::Tray && w == 0.0 {
                return None;
            }
            if min + 1.0 < w {
                tight.push((i, min));
            }
            Some(Item { kind: i, w })
        })
        .collect();
    let apps = order.contains(&Island::Apps);
    let n = if apps { bar::dock_count(st, ctx.monitor) } else { 0 };
    let slot = bar::dock_slot(st, ctx.monitor);
    let pad = 10.0 + slot;
    let room_for_apps = |items: &[Item<Island>], gap: f32| budget - items.iter().filter(|p| p.kind != Island::Apps).map(|i| i.w).sum::<f32>() - items.len().saturating_sub(1) as f32 * gap;
    let capacity = |room: f32| if apps { fit_apps(n, slot, pad, room + 0.001) } else { 0 };
    let minimum = if apps { pad + if n == 0 { 0.0 } else { slot } } else { 0.0 };
    // Shrink the verbose widgets before taking away any buttons. Keep the
    // user's chosen widths in the plan so they return as soon as space allows.
    let far = |kind| order.iter().position(|&o| o == kind).unwrap_or(mid).abs_diff(mid);
    tight.sort_by_key(|&(kind, _)| (kind.fixed(), std::cmp::Reverse(far(kind))));
    for &(kind, min) in &tight {
        let space = room_for_apps(&items, gap);
        if space + 0.001 >= minimum && (kind.fixed() || !plan.collapse || capacity(space) >= n.min(10)) {
            break;
        }
        if plan.collapse || kind.fixed() {
            if let Some(p) = items.iter_mut().find(|p| p.kind == kind) {
                p.w = min;
            }
        }
    }
    loop {
        let space = room_for_apps(&items, gap);
        ctx.apps = capacity(space);
        if space + 0.001 >= minimum && ctx.apps >= n.min(4) {
            break;
        }
        let discard = items.iter().filter(|p| Some(p.kind) != desktop && !p.kind.fixed()).max_by_key(|p| far(p.kind)).map(|p| p.kind);
        let Some(out) = discard.filter(|_| items.len() > 1) else {
            break;
        };
        items.retain(|p| p.kind != out);
    }
    if let Some(p) = items.iter_mut().find(|p| p.kind == Island::Apps) {
        p.w = pad + slot * (ctx.apps + usize::from(ctx.apps < n)) as f32;
    }
    let total = |items: &[Item<Island>], gap: f32| items.iter().map(|p| p.w).sum::<f32>() + items.len().saturating_sub(1) as f32 * gap;
    // Fit the closed row first. Opening a panel must never change the
    // saved widths, order, grouping or set of visible widgets.
    if total(&items, gap) > budget + 0.001 {
        gap = 0.0;
    }
    while total(&items, gap) > budget + 0.001 && items.len() > 1 {
        let Some(drop) = items.iter().filter(|p| p.kind != Island::Apps && Some(p.kind) != desktop).max_by_key(|p| (!p.kind.fixed(), p.kind != Island::Pill, far(p.kind))).map(|p| p.kind) else {
            break;
        };
        items.retain(|p| p.kind != drop);
    }
    if total(&items, gap) > budget + 0.001 {
        // Only the dock and the protected group can remain.
        // On a narrow display, leave the button itself in the same lane.
        // The joined neighbours return automatically when the panel closes.
        if let Some(pin) = items.iter_mut().find(|p| Some(p.kind) == desktop) {
            pin.kind = Island::ShowDesktop;
            pin.w = bar::member(st, sh, *ctx, pin.kind, plan.width(pin.kind)).0.min(budget);
            let room = budget - pin.w - gap;
            if room < 1.0 || room < minimum {
                items.retain(|p| p.kind == Island::ShowDesktop);
            } else if let Some(dock) = items.iter_mut().find(|p| p.kind == Island::Apps) {
                dock.w = dock.w.min(room);
            }
        }
    }
    if let [one] = &mut items[..] {
        one.w = one.w.min(budget);
    }
    let mut shared = None;
    let mut grown = None;
    let mut compact_slot = None;
    let mut attach = None;
    if let Some((owner, (width, height))) = request {
        let index = items.iter().position(|p| plan.group(p.kind).contains(&owner));
        let lead = index.map_or(owner, |k| items[k].kind);
        // Opening More or a preview must never shrink its own trigger away.
        if let Some(k) = index.filter(|_| owner != Island::Apps) {
            let group = plan.group(lead);
            let separate = owner == Island::Tray || group.len() > 1;
            let cost = if separate { width + gap } else { width - items[k].w };
            let missing = cost - (budget - total(&items, gap));
            if missing > 0.001 {
                compact_slot = borrow_dock(st, ctx, &mut items, n, slot, missing);
            }
            if missing <= 0.001 || compact_slot.is_some() {
                if separate {
                    let before = group[..group.len().div_ceil(2)].contains(&owner);
                    shared = Some(SharedPanel { lead, original: items[k].w, before, width, height });
                } else {
                    grown = Some((owner, height));
                }
                items[k].w += cost;
            }
        }
        if grown.is_none() && shared.is_none() {
            attach = Some((lead, (width, height)));
        }
    }
    let placed = arrange(&items, &plan, ctx.w, gap);
    let bottom = st.cfg.bar.edge == Edge::Bottom;
    let row = band(st);
    let center = row.inset + row.pill / 2.0;
    let line = if bottom { ctx.h - center } else { center };
    let mut adjacent = None;
    let place = |mut p: Placed<Island>| {
        let rest = if p.kind == Island::Pill { row.pill } else { row.button };
        let bounds = |x, w, h: f32| {
            let h = h.min((ctx.h - MARGIN - (center - rest / 2.0)).max(1.0));
            rect(x, if bottom { line + rest / 2.0 - h } else { line - rest / 2.0 }, w, h)
        };
        if let Some(s) = shared.as_ref().filter(|s| s.lead == p.kind) {
            adjacent = Some(bounds(if s.before { p.x } else { p.x + s.original + gap }, s.width, s.height));
            if s.before {
                p.x += s.width + gap;
            }
            p.w = s.original;
        }
        let h = match grown {
            Some((i, h)) if i == p.kind => h,
            _ if p.kind == Island::Pill => bar::pill_height(st),
            _ => row.button,
        };
        // Panels grow away from the edge.
        (p.kind, bounds(p.x, p.w, h))
    };
    let mut result = Row { places: placed.into_iter().map(place).collect(), expanded: grown.map(|(i, _)| i), adjacent, attached: None, compact_slot };
    if let Some((lead, size)) = attach {
        result.attach(*ctx, st.cfg.bar.edge, lead, size, false);
    }
    result
}

#[cfg(test)]
pub fn popover(st: &State, ctx: Ctx, from: Rect, size: (f32, f32)) -> Rect {
    row_popover(st, ctx, from, size, bar::pill_height(st))
}

/// Keep the whole painted row clear, including when a notification
/// expires after opening the menu.
pub fn row_popover(st: &State, ctx: Ctx, from: Rect, size: (f32, f32), pill: f32) -> Rect {
    let gap = if st.cfg.bar.magnify { 16.0 } else { 10.0 };
    beside(st, ctx, rect(from.cx(), if st.cfg.bar.edge == Edge::Bottom { ctx.h } else { 0.0 }, 0.0, 0.0), size, gap, pill)
}

/// One bounded viewport for painting, clipping, scrolling and hit testing.
/// All measurements are logical pixels, including the inset on a scaled output.
fn fit(ctx: Ctx, s: (f32, f32), edge: f32) -> (f32, f32) {
    (s.0.min((ctx.w - 2.0 * MARGIN).max(1.0)), s.1.min((ctx.h - edge - MARGIN).max(1.0)))
}

/// A panel of size `s` that floats next to `from`, away from the edge.
pub fn above(st: &State, ctx: Ctx, from: Rect, s: (f32, f32), gap: f32) -> Rect {
    beside(st, ctx, from, s, gap, bar::pill_height(st))
}

fn beside(st: &State, ctx: Ctx, from: Rect, s: (f32, f32), gap: f32, pill: f32) -> Rect {
    let bottom = st.cfg.bar.edge == Edge::Bottom;
    let extent = (band(st).inset + pill + gap).max(MARGIN);
    let (w, h) = fit(ctx, s, extent);
    let x = (from.cx() - w / 2.0).clamp(MARGIN, (ctx.w - w - MARGIN).max(MARGIN));
    let offset = if bottom { ctx.h - from.y } else { from.bottom() };
    let inset = (offset + gap).clamp(extent, (ctx.h - h - MARGIN).max(extent));
    rect(x, if bottom { ctx.h - inset - h } else { inset }, w, h)
}
/// A menu at a point: beside the pointer, or next to the bar, never off the screen.
pub fn at(st: &State, ctx: Ctx, x: f32, y: f32, s: (f32, f32)) -> Rect {
    let bottom = st.cfg.bar.edge == Edge::Bottom;
    let row = band(st);
    let strip = row.strip.max(row.inset + bar::pill_height(st));
    if if bottom { y > ctx.h - strip } else { y < strip } {
        return above(st, ctx, rect(x, if bottom { ctx.h - strip } else { strip }, 0.0, 0.0), s, 4.0);
    }
    let (w, h) = fit(ctx, s, strip + 4.0);
    let (lo, hi) = if bottom { (MARGIN, ctx.h - strip - 4.0) } else { (strip + 4.0, ctx.h - MARGIN) };
    let top = if y + h > hi { y - h } else { y };
    rect(x.clamp(MARGIN, (ctx.w - w - MARGIN).max(MARGIN)), top.clamp(lo, (hi - h).max(lo)), w, h)
}
pub fn middle(ctx: Ctx, s: (f32, f32)) -> Rect {
    let s = fit(ctx, s, MARGIN);
    rect(((ctx.w - s.0) / 2.0).round(), ((ctx.h - s.1) / 2.0 - 12.0).max(MARGIN).round(), s.0, s.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use desktop_bar_compose::Gfx;
    fn screen(w: f32, h: f32) -> (Ctx, State) {
        let look = desktop_bar_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None };
        (Ctx { apps: 0, monitor: 0, w, h }, State::new(Default::default(), look))
    }
    fn shared() -> Shared {
        Gfx::fonts().unwrap()
    }
    #[test]
    fn veyqn_keeps_the_windows_small_taskbar_footprint_on_either_edge() {
        let sh = shared();
        let (_, mut st) = screen(1920.0, 1080.0);
        st.cfg.general.size = Size::Veyqn;
        st.tasks = (0..80).map(|i| desktop_bar_core::tasks::Task { id: format!("Task {i}"), windows: vec![i], pinned: true }).collect();
        for dpi in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let k = dpi * st.cfg.general.size.factor();
            let pixels = band(&st).pixels(k);
            assert_eq!(pixels, (30.0 * dpi).round() as i32);
            for edge in [Edge::Top, Edge::Bottom] {
                st.cfg.bar.edge = edge;
                let mut ctx = Ctx { apps: 0, monitor: 0, w: 1920.0 / k, h: 1080.0 / k };
                let list = islands(&st, &sh, &mut ctx, None).places;
                assert!(list.windows(2).all(|pair| pair[0].1.right() <= pair[1].1.x + 0.01));
                assert!(ctx.apps > 0 && ctx.apps < 80);
                let apps = list.iter().find(|(i, _)| *i == Island::Apps).unwrap().1;
                assert_eq!(apps.w, bar::size(&st, &sh, ctx, Island::Apps).0);
                for (i, r) in &list {
                    let r = crate::surface::px(*r, k);
                    assert!(r.y >= 0.0 && r.bottom() <= 1080.0);
                    let depth = if edge == Edge::Top { r.bottom() } else { 1080.0 - r.y };
                    assert!(depth <= pixels as f32, "{i:?} at {r:?}, DPI scale {dpi}");
                    if dpi == 1.0 && *i == Island::Apps {
                        assert_eq!((r.h, depth), (26.0, 28.0));
                    }
                }
                let popup = popover(&st, ctx, apps, (380.0, 450.0));
                assert!(if edge == Edge::Top { popup.y > apps.bottom() } else { popup.bottom() < apps.y });
            }
        }
    }

    #[test]
    fn mixed_monitors_presets_and_overflow_never_expand_the_strip() {
        use desktop_bar_core::arrange::Preset;
        let sh = shared();
        let (_, mut st) = screen(1920.0, 1080.0);
        st.displays = vec![(0, "desktop".into()), (1, "game".into())];
        st.tasks = (0..72).map(|i| desktop_bar_core::tasks::Task { id: format!("Task {i}"), windows: vec![i], pinned: true }).collect();
        let original = st.cfg.bar.plan("");
        for preset in [Preset::Productivity, Preset::Minimal, Preset::Mac, Preset::Custom] {
            st.cfg.bar.use_preset("game", preset);
            assert_eq!(st.cfg.bar.plan("desktop"), original);
            for edge in [Edge::Top, Edge::Bottom] {
                st.cfg.bar.edge = edge;
                for w in [540.0, 768.0, 960.0, 1280.0, 1536.4, 1920.0, 2560.0] {
                    for compact in [false, true] {
                        st.cfg.dock.compact = compact;
                        let mut ctx = Ctx { monitor: 1, w, h: 1080.0, apps: 0 };
                        let list = islands(&st, &sh, &mut ctx, None).places;
                        assert!(list.windows(2).all(|p| p[0].1.right() <= p[1].1.x + 0.01), "{list:?}");
                        assert!(list.iter().all(|(_, r)| r.x >= MARGIN - 0.01 && r.right() <= w - MARGIN + 0.01));
                        let apps = list.iter().find(|(i, _)| *i == Island::Apps).unwrap().1;
                        assert_eq!(apps.w, bar::size(&st, &sh, ctx, Island::Apps).0);
                        assert!(ctx.apps < 72 && ctx.apps >= 1, "{w} {list:?}");
                        assert_eq!(STRIP, 58.0);
                        assert!(list.iter().all(|(_, r)| if edge == Edge::Top { r.bottom() <= STRIP } else { r.y >= ctx.h - STRIP }));
                        if preset == Preset::Productivity {
                            assert_eq!(apps.x, MARGIN);
                        }
                        if preset == Preset::Mac && w >= 960.0 {
                            assert!(list.iter().any(|&(i, r)| i == Island::Downloads && r.w == 80.0));
                            assert!(!list.iter().any(|&(i, _)| i == Island::Bin));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn collapse_keeps_a_small_button_and_restores_it_without_changing_settings() {
        let sh = shared();
        let (mut ctx, mut st) = screen(970.0, 1080.0);
        st.tasks = (0..23).map(|i| desktop_bar_core::tasks::Task { id: i.to_string(), windows: vec![], pinned: true }).collect();
        let before = st.cfg.bar.clone();
        let cpu = |v: Vec<(Island, Rect)>| v.iter().find(|(i, _)| *i == Island::Cpu).unwrap().1.w;
        let small = cpu(islands(&st, &sh, &mut ctx, None).places);
        ctx.w = 1920.0;
        let full = cpu(islands(&st, &sh, &mut ctx, None).places);
        assert_eq!(small, bar::H);
        assert!(full > small);
        assert_eq!(st.cfg.bar, before);
        ctx.w = 1000.0;
        let mut p = st.cfg.bar.plan("");
        p.collapse = false;
        st.cfg.bar.save_plan("", p);
        assert_eq!(cpu(islands(&st, &sh, &mut ctx, None).places), full);
    }

    #[test]
    fn downloads_has_a_round_hit_target_and_its_panel_stays_on_screen() {
        let sh = shared();
        for (w, h) in [(1920.0, 1080.0), (1280.0, 720.0), (960.0, 540.0)] {
            let (mut ctx, mut st) = screen(w, h);
            for edge in [Edge::Top, Edge::Bottom] {
                st.cfg.bar.edge = edge;
                let row = islands(&st, &sh, &mut ctx, None).places;
                let (_, button) = row.iter().find(|(kind, _)| *kind == Island::Downloads).unwrap();
                assert_eq!((button.w, button.h), (bar::H, bar::H));
                let size = crate::views::downloads::size(ctx);
                let menu = above(&st, ctx, *button, size, GAP);
                assert!(menu.x >= 0.0 && menu.y >= 0.0 && menu.right() <= w && menu.bottom() <= h);
                assert!(menu.y >= button.bottom() || menu.bottom() <= button.y);
            }
        }
    }

    #[test]
    fn tray_only_takes_space_for_visible_pins() {
        let sh = shared();
        let (mut ctx, mut st) = screen(1920.0, 1080.0);
        let original = islands(&st, &sh, &mut ctx, None).places;
        st.cfg.bar.toggle_tray_pin("app:chat:1");
        assert_eq!(islands(&st, &sh, &mut ctx, None).places, original);
        let mut icon = desktop_bar_platform::tray::Icon::default();
        icon.pin_key = "app:chat:1".into();
        icon.image = Some(desktop_bar_platform::image::Pixels { w: 1, h: 1, bgra: vec![255; 4] }.into());
        st.tray.push(icon);
        let shown = islands(&st, &sh, &mut ctx, None).places;
        assert!(shown.iter().any(|(i, r)| *i == Island::Tray && r.w > 0.0));
        st.tray[0].hidden = true;
        assert_eq!(islands(&st, &sh, &mut ctx, None).places, original);
        st.tray[0].hidden = false;
        assert_eq!(islands(&st, &sh, &mut ctx, None).places, shown);
        for i in 2..=30 {
            let mut other = st.tray[0].clone();
            other.pin_key = format!("app:chat:{i}");
            st.cfg.bar.toggle_tray_pin(&other.pin_key);
            st.tray.push(other);
        }
        let width = bar::size(&st, &sh, ctx, Island::Tray).0;
        assert!(width > 42.0 && width <= ctx.w * 0.2);
    }

    #[test]
    fn inline_panels_only_expand_with_enough_space() {
        let sh = shared();
        for (w, h) in [(1920.0, 1080.0), (2560.0, 1440.0), (1366.0, 768.0), (1080.0, 1920.0)] {
            for grown in [None, Some((Island::Pill, (456.0, 700.0))), Some((Island::Status, (384.0, 500.0)))] {
                let (mut ctx, st) = screen(w, h);
                let Row { places: v, expanded, .. } = islands(&st, &sh, &mut ctx, grown);
                assert!(v.iter().any(|i| i.0 == Island::Pill));
                let (left, right) = (v[0].1.x, w - v.last().unwrap().1.right());
                assert!((left - right).abs() < 0.001, "{grown:?} on {w}: {left} vs {right}");
                if let Some((i, s)) = grown {
                    if expanded.is_none() {
                        assert_eq!(v, islands(&st, &sh, &mut ctx, None).places);
                        assert!(w < 1920.0);
                        continue;
                    }
                    assert_eq!(expanded, Some(i));
                    let r = v.iter().find(|x| x.0 == i).unwrap().1;
                    assert_eq!((r.w, r.h), s);
                }
                for (i, r) in &v {
                    assert!(r.x >= 0.0 && r.right() <= w && r.y >= 0.0 && r.bottom() <= h, "{i:?} {r:?} on {w}x{h}");
                }
            }
        }
    }
    #[test]
    fn shared_panels_borrow_only_the_missing_width_and_apps_keep_their_trigger() {
        use Island::*;
        let sh = shared();
        let (mut ctx, mut st) = screen(3600., 900.);
        st.tasks = (0..3).map(|i| desktop_bar_core::tasks::Task { id: format!("App {i}"), windows: vec![i], pinned: true }).collect();
        for zone in [Zone::Left, Zone::Center, Zone::Right] {
            let mut plan = st.cfg.bar.plan("");
            for (n, button) in [Apps, Disk, Memory, ShowDesktop].into_iter().enumerate() {
                plan.place(button, zone, n);
                plan.set_joined(button, n >= 2);
            }
            st.cfg.bar.save_plan("", plan.clone());
            assert_eq!(plan.group(Disk), &[Disk, Memory, ShowDesktop]);
            for size in [Size::Veyqn, Size::Small, Size::Normal, Size::Large, Size::Larger] {
                st.cfg.general.size = size;
                for edge in [Edge::Top, Edge::Bottom] {
                    st.cfg.bar.edge = edge;
                    ctx.w = 3600.;
                    let base = islands(&st, &sh, &mut ctx, None);
                    let needed = 2. * MARGIN + base.places.iter().map(|(_, r)| r.w + plan.gap as f32).sum::<f32>();
                    for (owner, width) in [(Apps, 640.), (Disk, 330.), (Memory, 340.)] {
                        for delta in [-1., 0., 1., 400.] {
                            ctx.w = needed + width + delta;
                            let closed = islands(&st, &sh, &mut ctx, None);
                            let count = ctx.apps;
                            let mut row = islands(&st, &sh, &mut ctx, Some((owner, (width, 500.))));
                            assert_eq!(ctx.apps, count);
                            assert_eq!(row.expanded, None);
                            let panel = row.adjacent.expect("a crowded bar must still open in the row");
                            assert_eq!(panel.w, width);
                            if owner == Apps {
                                assert_eq!(row.attached, Some(Apps));
                                assert_eq!(closed.places, row.places);
                                let dock = row.places.iter().find(|p| p.0 == Apps).unwrap().1;
                                assert!(if edge == Edge::Top { panel.y >= dock.bottom() } else { panel.bottom() <= dock.y + 0.001 });
                                continue;
                            }
                            assert_eq!(row.attached, None);
                            assert_eq!(row.compact_slot.is_some(), delta < 0.);
                            for ((i, original), (j, next)) in closed.places.iter().zip(&row.places) {
                                assert_eq!(i, j);
                                let expected = if *i == Apps { original.w + delta.min(0.) } else { original.w };
                                assert!((next.w - expected).abs() < 0.001);
                            }
                            assert!(panel.x >= MARGIN - 0.001 && panel.right() <= ctx.w - MARGIN + 0.001);
                            assert!(row.places.iter().all(|(_, r)| r.right() <= panel.x + 0.001 || r.x >= panel.right() - 0.001));
                            let lane = row.places.iter().find(|p| p.0 == if owner == Apps { Apps } else { Disk }).unwrap().1;
                            let gap = (lane.x - panel.right()).max(panel.x - lane.right());
                            assert!((gap - plan.gap as f32).abs() < 0.001);
                            let anchor = |r: Rect| if edge == Edge::Top { r.y } else { r.bottom() };
                            assert!((anchor(lane) - anchor(panel)).abs() < 0.001);
                            let old = row.places.clone();
                            for height in [100., 650., 500., 1800.] {
                                row.update(&st, &mut ctx, Some((owner, (width, height))));
                                assert_eq!(old, row.places);
                                let next = row.adjacent.unwrap();
                                assert_eq!((next.x, next.w), (panel.x, width));
                                assert!((anchor(next) - anchor(panel)).abs() < 0.001);
                                assert!(next.y >= 0. && next.bottom() <= ctx.h + 0.001);
                                assert_eq!(ctx.apps, count);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tight_rows_use_spacing_then_more_then_a_joined_page_without_changing_the_plan() {
        use desktop_bar_core::arrange::Width;
        use Island::*;
        let sh = shared();
        let (mut ctx, mut st) = screen(1600., 1000.);
        st.cfg.bar.floating_panels = false;
        st.cfg.bar.order = vec![Pill, Apps, ShowDesktop];
        st.tasks = (0..12).map(|i| desktop_bar_core::tasks::Task { id: i.to_string(), windows: vec![], pinned: true }).collect();
        for size in [Size::Veyqn, Size::Small, Size::Normal, Size::Large, Size::Larger] {
            st.cfg.general.size = size;
            for width in [Width::Small, Width::Normal, Width::Large] {
                let mut plan = st.cfg.bar.plan("");
                plan.set_width(Apps, width);
                st.cfg.bar.save_plan("", plan);
                for compact in [false, true] {
                    st.cfg.dock.compact = compact;
                    let slot = bar::dock_slot(&st, ctx.monitor);
                    let min = bar::panel_min_slot(&st, ctx.monitor);
                    assert!(min <= slot && min >= slot - 8.);
                    for edge in [Edge::Top, Edge::Bottom] {
                        st.cfg.bar.edge = edge;
                        let config = st.cfg.clone();
                        let closed = islands(&st, &sh, &mut ctx, None);
                        assert_eq!(ctx.apps, 12);
                        let dock = |row: &Row| row.places.iter().find(|p| p.0 == Apps).unwrap().1;
                        let available = ctx.w - 2. * MARGIN - closed.places.iter().find(|p| p.0 == ShowDesktop).unwrap().1.w - 2. * st.cfg.bar.plan("").gap as f32;
                        for room in [dock(&closed).w, 10. + min * 13., 10. + min * 13. - 0.05, 10. + min * 6., 10. + min * 2., 10. + min * 2. - 0.05] {
                            let width = available - room;
                            let request = Some((Pill, (width, 520.)));
                            let mut row = islands(&st, &sh, &mut ctx, request);
                            let slots = ((room - 10. + 0.001) / min).floor() as usize;
                            if slots < 2 {
                                assert_eq!(row.attached, Some(Pill));
                                assert!(row.adjacent.is_some() && row.expanded.is_none() && row.compact_slot.is_none());
                                assert_eq!(row.places, closed.places);
                            } else {
                                assert_eq!(row.expanded, Some(Pill));
                                assert!(row.adjacent.is_none() && row.attached.is_none());
                                assert_eq!(ctx.apps, if slots >= 13 { 12 } else { slots - 2 });
                                let pitch = row.compact_slot.unwrap_or(slot);
                                assert!((min..=slot).contains(&pitch));
                                assert!(dock(&row).w <= room + 0.001);
                                let buttons = 1 + ctx.apps + usize::from(ctx.apps < 12);
                                assert!((dock(&row).w - 10. - buttons as f32 * pitch).abs() < 0.001);
                            }
                            let count = ctx.apps;
                            let saved = row.places.clone();
                            row.update(&st, &mut ctx, request);
                            assert_eq!(row.places, saved);
                            assert_eq!(ctx.apps, count);
                            assert_eq!(islands(&st, &sh, &mut ctx, None).places, closed.places);
                            assert_eq!(ctx.apps, 12);
                        }
                        assert_eq!(st.cfg, config);
                    }
                }
            }
        }
    }

    #[test]
    fn popovers_clear_the_bar_on_both_edges() {
        let sh = shared();
        for (w, h) in [(1920.0, 1080.0), (1366.0, 768.0), (800.0, 600.0), (540.0, 960.0)] {
            let (mut ctx, mut st) = screen(w, h);
            for edge in [Edge::Bottom, Edge::Top] {
                st.cfg.bar.edge = edge;
                let row = islands(&st, &sh, &mut ctx, None).places;
                for (_, from) in &row {
                    for size in [(640.0, 740.0), (800.0, 478.0), (384.0, 500.0)] {
                        let r = popover(&st, ctx, *from, size);
                        assert!(r.x >= MARGIN && r.right() <= w - MARGIN && r.y >= MARGIN && r.bottom() <= h - MARGIN, "{r:?} on {w}x{h}");
                        for (_, island) in &row {
                            match edge {
                                Edge::Bottom => assert!(r.bottom() + 10.0 <= island.y),
                                Edge::Top => assert!(r.y >= island.bottom() + 10.0),
                            }
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn start_extends_the_same_app_strip_for_three_and_twelve_pins() {
        use Island::*;
        let sh = shared();
        let (mut ctx, mut st) = screen(1920., 1080.);
        st.win11 = true;
        st.cfg.bar.floating_panels = false;
        st.cfg.bar.order = vec![Disk, Memory, Cpu, Status, Pill, Apps, Downloads, Bin, Batteries, ShowDesktop];
        for edge in [Edge::Top, Edge::Bottom] {
            st.cfg.bar.edge = edge;
            for count in [1, 3, 10, 14, 26, 80] {
                st.tasks = (0..count).map(|i| desktop_bar_core::tasks::Task { id: format!("App {i}"), windows: vec![i], pinned: true }).collect();
                for pins in [3, 12, 45] {
                    st.cfg.bar.start_pins = Some((0..pins).map(|i| format!("App {i}")).collect());
                    let plan = st.cfg.bar.clone();
                    let closed = islands(&st, &sh, &mut ctx, None);
                    let buttons = ctx.apps;
                    let natural = crate::views::start::size(&st, ctx);
                    assert_eq!(natural, (640., 615.));
                    let mut open = start_row(&st, &sh, &mut ctx, natural);
                    let panel = open.adjacent.unwrap();
                    let dock = closed.places.iter().find(|p| p.0 == Apps).unwrap().1;
                    assert_eq!(open.places, closed.places);
                    assert_eq!(ctx.apps, buttons);
                    assert_eq!(panel.h, 615.);
                    assert_eq!(panel.w, dock.w.clamp(420., 640.));
                    if (420. ..=640.).contains(&dock.w) {
                        assert_eq!((panel.x, panel.w), (dock.x, dock.w));
                    }
                    assert_eq!(st.cfg.bar, plan);
                    open.update(&st, &mut ctx, None);
                    assert_eq!(open.adjacent, Some(panel));
                    assert_eq!(open.places, closed.places);
                }
            }
        }
    }

    #[test]
    fn start_is_clear_of_app_buttons_at_both_edges_and_every_dock_position() {
        use Island::*;
        let sh = shared();
        let (_, mut st) = screen(1920., 1080.);
        st.win11 = true;
        st.cfg.bar.floating_panels = false;
        st.cfg.bar.order = vec![Disk, Memory, Cpu, Status, Pill, Apps, Downloads, Bin, Batteries, ShowDesktop];
        for count in [0, 3, 7, 13, 29, 80] {
            st.tasks = (0..count).map(|i| desktop_bar_core::tasks::Task { id: format!("App {i}"), windows: vec![i], pinned: true }).collect();
            for zone in [Zone::Left, Zone::Center, Zone::Right] {
                let mut plan = st.cfg.bar.plan("");
                plan.place(Apps, zone, if zone == Zone::Left { 0 } else { 5 });
                st.cfg.bar.save_plan("", plan);
                for edge in [Edge::Top, Edge::Bottom] {
                    st.cfg.bar.edge = edge;
                    for (w, h) in [(1280., 720.), (1366., 768.), (1920., 1080.), (2560., 1440.), (3840., 2160.)] {
                        for scale in [1., 1.25, 1.5, 1.75, 2.] {
                            let mut ctx = Ctx { apps: 0, monitor: 0, w: w / scale, h: h / scale };
                            let size = crate::views::start::size(&st, ctx);
                            let before = islands(&st, &sh, &mut ctx, None);
                            let open = start_row(&st, &sh, &mut ctx, size);
                            let panel = open.adjacent.unwrap_or_else(|| panic!("missing {w} {scale} {zone:?} {count}"));
                            let app = open.places.iter().find(|p| p.0 == Apps).unwrap().1;
                            assert_eq!(open.places, before.places);
                            let seam = if edge == Edge::Top { panel.y - app.bottom() } else { app.y - panel.bottom() };
                            assert!((-0.01..=6.01).contains(&seam), "seam {seam} {w} {scale} {zone:?} {count}");
                            assert!(panel.x <= app.x + 0.01 && panel.right() >= app.right().min(app.x + panel.w) - 0.01);
                            assert!(panel.x >= -0.01 && panel.right() <= ctx.w + 0.01 && panel.y >= -0.01 && panel.bottom() <= ctx.h + 0.01);
                            assert!(open.places.iter().any(|p| p.0 == ShowDesktop));
                            assert!(open.places.iter().all(|(_, r)| r.right() <= panel.x + 0.01 || panel.right() <= r.x + 0.01 || r.bottom() <= panel.y + 0.01 || panel.bottom() <= r.y + 0.01));
                            assert!(ctx.apps <= count as usize);
                            assert_eq!(islands(&st, &sh, &mut ctx, None).places, before.places);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn start_and_search_share_an_anchor() {
        let (ctx, mut st) = screen(1920.0, 1080.0);
        st.cfg.bar.magnify = false;
        for edge in [Edge::Bottom, Edge::Top] {
            st.cfg.bar.edge = edge;
            let button = rect(902.0, if edge == Edge::Top { 15.0 } else { 1033.0 }, 36.0, 32.0);
            for size in [(640.0, 615.0), (800.0, 478.0)] {
                let r = popover(&st, ctx, button, size);
                assert_eq!((r.w, r.h), size);
                assert_eq!(r.cx(), button.cx());
                assert_eq!(if edge == Edge::Top { r.y } else { ctx.h - r.bottom() }, MARGIN + bar::PILL_H + 10.0);
            }
        }
    }
    #[test]
    fn the_button_for_the_desktop_goes_to_the_corner() {
        let sh = shared();
        let (mut ctx, mut st) = screen(1536.4, 864.0);
        let before = islands(&st, &sh, &mut ctx, None).places;
        st.cfg.bar.order.push(Island::ShowDesktop);
        let mut after = islands(&st, &sh, &mut ctx, None).places;
        let closed = after.clone();
        let (i, r) = after.pop().unwrap();
        assert_eq!((i, r.w, r.h), (Island::ShowDesktop, bar::H, bar::H));
        assert!((ctx.w - MARGIN - 1.0..=ctx.w - MARGIN).contains(&r.right()));
        assert_eq!(after, before, "the others do not make room for it");
        // Even a panel as wide as this monitor must leave the button in reach.
        for w in [300.0, 1500.0, 1700.0] {
            let Row { places: v, expanded, .. } = islands(&st, &sh, &mut ctx, Some((Island::Pill, (w, 500.0))));
            assert_eq!(v.last(), Some(&(Island::ShowDesktop, r)));
            let panel = v.iter().find(|p| p.0 == Island::Pill).unwrap().1;
            assert!(panel.right() + GAP <= r.x + 0.001);
            if w == 300.0 {
                assert_eq!(expanded, Some(Island::Pill));
                assert_eq!(panel.w, w);
            } else {
                assert_eq!(expanded, None);
                assert_eq!(v, closed);
            }
        }
        // Anywhere else, and without room to stand apart, it is one of the row.
        st.cfg.bar.order.rotate_right(1);
        let v = islands(&st, &sh, &mut ctx, None).places;
        assert_eq!((v[0].0, v[0].1.right() + GAP), (Island::ShowDesktop, v[1].1.x));
        st.cfg.bar.order.rotate_left(1);
        let w = before.last().unwrap().1.right() - before[0].1.x + 2.0 * MARGIN + GAP + bar::H;
        let v = islands(&st, &sh, &mut screen(w, 864.0).0, None).places;
        assert_eq!(v[v.len() - 2].1.right() + GAP, v[v.len() - 1].1.x);
    }
    #[test]
    fn desktop_stays_enabled_per_display_with_a_long_dock_and_grouped_widgets() {
        use desktop_bar_core::arrange::Width;
        use Island::*;
        let sh = shared();
        let (mut ctx, mut st) = screen(540.0, 900.0);
        st.displays = vec![(0, "primary".into()), (1, "game".into())];
        st.tasks = (0..80).map(|i| desktop_bar_core::tasks::Task { id: format!("App {i}"), windows: vec![i], pinned: true }).collect();
        assert!(!islands(&st, &sh, &mut ctx, None).places.iter().any(|p| p.0 == ShowDesktop));
        ctx.monitor = 1;
        for zone in [Zone::Left, Zone::Center, Zone::Right] {
            for collapse in [false, true] {
                let mut plan = st.cfg.bar.plan("");
                plan.collapse = collapse;
                for (index, i) in [Downloads, ShowDesktop, Bin].into_iter().enumerate() {
                    plan.place(i, zone, index);
                    plan.set_joined(i, index != 0);
                }
                plan.set_width(ShowDesktop, Width::Large);
                st.cfg.bar.save_plan("game", plan.clone());
                assert_eq!(desktop_group(&plan), Some(Downloads));
                for size in [Size::Normal, Size::Veyqn] {
                    st.cfg.general.size = size;
                    let button = band(&st).button + 16.0;
                    for w in [320.0, 540.0, 768.0, 1366.0, 1920.0] {
                        ctx.w = w;
                        for grown in [None, Some((Pill, (800.0, 500.0))), Some((Status, (380.0, 500.0)))] {
                            let Row { places: v, expanded, .. } = islands(&st, &sh, &mut ctx, grown);
                            assert!(v.windows(2).all(|p| p[0].1.right() <= p[1].1.x + 0.001), "{v:?}");
                            assert!(v.iter().all(|p| p.1.x >= MARGIN - 0.001 && p.1.right() <= w - MARGIN + 0.001));
                            let pin = v.iter().find(|p| matches!(p.0, Downloads | ShowDesktop)).unwrap();
                            assert_eq!(pin.1.w, if pin.0 == ShowDesktop { button } else { button + 2.0 * band(&st).button });
                            if zone == Zone::Left {
                                assert_eq!(pin.1.x, MARGIN);
                            }
                            if let Some((owner, size)) = grown {
                                let remaining = ctx.apps;
                                let closed = islands(&st, &sh, &mut ctx, None).places;
                                assert_eq!(v.len(), closed.len());
                                if let Some(lead) = expanded {
                                    assert_eq!(owner, lead);
                                    assert_eq!(v.iter().find(|p| p.0 == lead).unwrap().1.w, size.0);
                                    assert!(remaining <= ctx.apps);
                                } else {
                                    assert_eq!(v, closed);
                                }
                            } else {
                                let apps = v.iter().find(|p| p.0 == Apps).unwrap();
                                assert_eq!(apps.1.w, bar::size(&st, &sh, ctx, Apps).0);
                            }
                        }
                    }
                }
                assert_eq!(st.cfg.bar.plan("game"), plan);
            }
        }
        ctx.monitor = 0;
        assert!(!islands(&st, &sh, &mut ctx, None).places.iter().any(|p| p.0 == ShowDesktop));
    }

    #[test]
    fn changing_tray_pins_cannot_push_show_desktop_off_the_screen() {
        let (ctx, mut st) = screen(900.0, 600.0);
        for side in [Zone::Left, Zone::Right] {
            let mut plan = st.cfg.bar.plan("");
            plan.place(Island::Downloads, side, 0);
            plan.place(Island::ShowDesktop, side, 1);
            plan.set_joined(Island::ShowDesktop, true);
            st.cfg.bar.save_plan("", plan);
            let x = if side == Zone::Right { ctx.w - MARGIN - 80.0 } else { MARGIN };
            let mut places = vec![(Island::Status, rect(300.0, 8.0, 380.0, 480.0)), (Island::Downloads, rect(x, 8.0, 80.0, 40.0))];
            anchor_tray(&st, ctx, &mut places, if side == Zone::Right { 360.0 } else { 240.0 });
            assert_eq!(places.len(), 2);
            assert_eq!(places[1].1.x, x);
        }
    }
    #[test]
    fn a_full_bar_gives_up_widgets_before_apps() {
        let sh = shared();
        let mut st = screen(0.0, 0.0).1;
        // One that may stand apart from the row has a test of its own.
        st.cfg.bar.order = Island::ALL.iter().copied().filter(|i| *i != Island::ShowDesktop).collect();
        for w in [1920.0, 1366.0, 1080.0, 800.0] {
            let mut ctx = screen(w, 900.0).0;
            let v = islands(&st, &sh, &mut ctx, None).places;
            for must in [Island::Pill, Island::Status, Island::Apps] {
                assert!(v.iter().any(|i| i.0 == must), "{must:?} on {w}");
            }
            let (first, last) = (v[0].1, v[v.len() - 1].1);
            assert!(first.x >= MARGIN && (first.x - (w - last.right())).abs() <= 1.0, "{first:?} {last:?} on {w}");
        }
    }
    #[test]
    fn panels_and_menus_stay_on_the_screen() {
        for (w, h) in [(1366.0, 768.0), (960.0, 540.0), (512.0, 288.0)] {
            let (ctx, mut st) = screen(w, h);
            for edge in [Edge::Top, Edge::Bottom] {
                st.cfg.bar.edge = edge;
                let bottom = edge == Edge::Bottom;
                for x in [0.0, w / 2.0, w] {
                    for size in [(400.0, 600.0), (800.0, 900.0), (200.0, 300.0)] {
                        for r in [
                            above(&st, ctx, rect(x, if bottom { h - 48.0 } else { 8.0 }, 40.0, 40.0), size, 10.0),
                            at(&st, ctx, x, h - 1.0, size),
                            at(&st, ctx, x, 1.0, size),
                            at(&st, ctx, x, h / 2.0, size),
                        ] {
                            assert!(r.x >= MARGIN && r.right() <= w - MARGIN && r.y >= MARGIN && r.bottom() <= h - MARGIN, "{r:?}");
                            assert!(if bottom { r.bottom() <= h - STRIP } else { r.y >= STRIP }, "{r:?}");
                        }
                    }
                }
            }
        }
    }
}
