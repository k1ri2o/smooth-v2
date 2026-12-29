//! Pinned-app folders and horizontal scrolling. A folder is only a view of
//! real pins. It never becomes a launcher or a task in its own right.
use crate::tasks::Task;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Dock {
    pub compact: bool,
    pub folders: Vec<Folder>,
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Folder {
    pub name: String,
    pub apps: Vec<String>,
}

pub fn folder_name(name: &str) -> Option<&str> {
    let name = name.trim();
    (!name.is_empty() && name.chars().count() <= 32 && !name.chars().any(char::is_control)).then_some(name)
}

impl Dock {
    /// Preserve the first association for each pin on a malformed import.
    pub fn repair(&mut self, pins: Option<&[String]>) {
        if self.folders.is_empty() {
            return;
        }
        let pins: HashSet<_> = pins.unwrap_or_default().iter().collect();
        let mut assigned = HashSet::new();
        let mut names = HashSet::new();
        self.folders.retain_mut(|f| {
            let Some(name) = folder_name(&f.name) else { return false };
            let key = name.to_lowercase();
            if names.contains(&key) {
                return false;
            }
            f.name = name.to_owned();
            f.apps.retain(|a| pins.contains(a) && assigned.insert(a.clone()));
            !f.apps.is_empty() && names.insert(key)
        });
    }

    pub fn find(&self, name: &str) -> Option<&Folder> {
        self.folders.iter().find(|f| f.name == name)
    }

    pub fn owner(&self, id: &str) -> Option<&Folder> {
        self.folders.iter().find(|f| f.apps.iter().any(|a| a == id))
    }

    pub fn can_name(&self, old: Option<&str>, name: &str) -> bool {
        folder_name(name).is_some_and(|n| {
            let key = n.to_lowercase();
            self.folders.iter().all(|f| Some(f.name.as_str()) == old || f.name.to_lowercase() != key)
        })
    }

    /// Selecting a pin belonging to another folder moves it. Unchecked apps
    /// remain pinned individually. Deleting a folder never deletes its apps.
    pub fn save(&mut self, old: Option<&str>, name: &str, apps: Vec<String>, pins: &[String]) -> bool {
        if !self.can_name(old, name) || !apps.iter().any(|id| pins.contains(id)) || old.is_some_and(|n| self.find(n).is_none()) {
            return false;
        }
        self.folders.retain(|f| Some(f.name.as_str()) != old);
        for f in &mut self.folders {
            f.apps.retain(|id| !apps.contains(id));
        }
        self.folders.push(Folder { name: name.trim().to_string(), apps });
        self.repair(Some(pins));
        true
    }

    /// Project after filtering by display, preserving task order. A folder
    /// occupies the position of its first visible member on that display.
    pub fn project<'a>(&'a self, tasks: &'a [Task]) -> Vec<Item<'a>> {
        if self.folders.is_empty() {
            return tasks.iter().map(Item::App).collect();
        }
        let folders: HashMap<_, _> = self.folders.iter().flat_map(|f| f.apps.iter().map(move |a| (a, f.name.as_str()))).collect();
        let mut out = Vec::with_capacity(tasks.len());
        let mut indices = HashMap::new();
        for t in tasks {
            let Some(&name) = folders.get(&t.id).filter(|_| t.pinned) else {
                out.push(Item::App(t));
                continue;
            };
            let index = *indices.entry(name).or_insert_with(|| {
                out.push(Item::Group(name, Vec::new()));
                out.len() - 1
            });
            if let Item::Group(_, members) = &mut out[index] {
                members.push(t);
            }
        }
        out
    }
}

#[derive(Debug)]
pub enum Item<'a> {
    App(&'a Task),
    Group(&'a str, Vec<&'a Task>),
}

impl Item<'_> {
    pub fn any(&self, test: impl Fn(&Task) -> bool) -> bool {
        match self {
            Self::App(t) => test(t),
            Self::Group(_, tasks) => tasks.iter().any(|t| test(t)),
        }
    }
}

/// One display's viewport. A deliberate wheel scroll survives repaints and
/// background icon loads. Only a new foreground task or a resize recentres it.
#[derive(Clone, Default)]
pub struct Viewport {
    first: usize,
    capacity: usize,
    active: Option<(isize, usize)>,
    remainder: i32,
}

impl Viewport {
    pub fn view(&mut self, items: &[Item], slots: usize, active: isize) -> std::ops::Range<usize> {
        let count = items.len().min(slots);
        self.first = self.first.min(items.len() - count);
        let current = items.iter().position(|item| item.any(|t| t.windows.contains(&active))).map(|pos| (active, pos));
        if self.capacity != count || self.active != current {
            self.capacity = count;
            self.active = current;
            if let Some((_, pos)) = current {
                self.first = self.first.min(pos).max((pos + 1).saturating_sub(count)).min(items.len() - count);
            }
        }
        self.first..self.first + count
    }

    pub fn wheel(&mut self, count: usize, slots: usize, delta: i32) -> bool {
        if count <= slots || slots == 0 {
            self.remainder = 0;
            return false;
        }
        self.remainder = self.remainder.saturating_add(delta);
        let steps = self.remainder / 120;
        self.remainder %= 120;
        let next = self.first.saturating_add_signed(-(steps as isize)).min(count - slots);
        let changed = self.first != next;
        self.first = next;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tasks(n: usize) -> Vec<Task> {
        (0..n).map(|i| Task { id: format!("app-{i}"), windows: vec![(1 + i) as isize], pinned: true }).collect()
    }

    #[test]
    fn view_tracks_focus_in_both_directions_and_allows_manual_scrolling() {
        let (dock, tasks) = (Dock::default(), tasks(90));
        let items = dock.project(&tasks);
        let mut v = Viewport::default();
        assert_eq!(v.view(&items, 8, 90), 82..90);
        assert!(!v.wheel(90, 8, 40));
        assert!(v.wheel(90, 8, 80));
        assert_eq!(v.view(&items, 8, 90), 81..89);
        assert_eq!(v.view(&items, 8, 90), 81..89);
        assert_eq!(v.view(&items, 8, 4), 3..11);
        assert!(v.wheel(90, 8, i32::MAX));
        assert_eq!(v.view(&items, 8, 4), 0..8);
        assert_eq!(v.view(&items[..2], 8, 4), 0..2);
        assert!(v.view(&items, 0, 90).is_empty());
    }

    #[test]
    fn grouping_filters_pins_without_fabricating_tasks_or_merging_profiles() {
        let mut dock = Dock::default();
        let mut tasks = tasks(7);
        tasks[2].id = crate::tasks::group_id("browser", "profile", 2);
        tasks[3].id = crate::tasks::group_id("browser", "profile", 3);
        let pins: Vec<_> = tasks.iter().map(|t| t.id.clone()).collect();
        assert!(dock.save(None, "Work", vec![pins[2].clone(), pins[6].clone(), "external".into()], &pins));
        assert!(!dock.save(None, "work", vec![pins[0].clone()], &pins));
        let items = dock.project(&tasks);
        assert_eq!(items.len(), 6);
        assert!(matches!(&items[2], Item::Group("Work", ts) if ts.len() == 2));
        assert!(matches!(&items[3], Item::App(t) if t.id == pins[3]));
        assert_eq!(Viewport::default().view(&items, 1, 7), 2..3);
        assert!(matches!(&dock.project(&tasks[6..])[0], Item::Group("Work", ts) if ts.len() == 1));
        assert!(dock.save(Some("Work"), "Desk", vec![pins[6].clone()], &pins));
        assert!(dock.owner(&pins[2]).is_none());
        assert!(dock.save(None, "Games", vec![pins[6].clone()], &pins));
        assert!(dock.find("Desk").is_none());
        dock.repair(Some(&pins[..6]));
        assert!(dock.folders.is_empty());
        assert_eq!(dock.project(&tasks).len(), tasks.len());
    }

    #[test]
    fn config_round_trip_keeps_compact_and_folders_and_drops_unknown_members() {
        let mut c = crate::config::Config::default();
        let pins = vec!["A".into(), "B".into()];
        c.bar.pins = Some(pins.clone());
        c.dock.compact = true;
        c.dock.save(None, "Games", pins.clone(), &pins);
        c.repair();
        let mut saved = crate::config::Config::parse(&toml::to_string_pretty(&c).unwrap());
        assert_eq!(saved.dock, c.dock);
        saved.bar.pins = Some(vec!["B".into()]);
        saved.repair();
        assert_eq!(saved.dock.find("Games").unwrap().apps, ["B"]);
    }
}
