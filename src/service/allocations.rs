//! Which index a room has, for good: ports and AirPlay ID hang on it, so iPhones recognise the room after a restart.
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::util::atomic_write_json;

pub struct Allocations {
    path: PathBuf,
    max_rooms: i64,
    rooms: BTreeMap<String, i64>,
    /// least recently added first; the index of a vanished room is taken only when all are in use
    order: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub struct Ports {
    pub port: i64,
    pub udp_port_base: i64,
    pub airplay_device_id_offset: i64,
}

pub const UDP_PORT_RANGE: i64 = 20;

pub fn ports_for(index: i64, base_port: i64) -> Ports {
    Ports {
        port: base_port + index,
        udp_port_base: 6100 + index * UDP_PORT_RANGE,
        airplay_device_id_offset: 10 + index,
    }
}

fn read(path: &Path) -> Result<(BTreeMap<String, i64>, Vec<String>), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e.to_string()),
    };
    let all: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let rooms = all.get("rooms").and_then(Value::as_object).ok_or("no rooms in it")?;
    let rooms = rooms.iter().map(|(slug, index)| Some((slug.clone(), index.as_i64()?)));
    let rooms: BTreeMap<String, i64> = rooms.collect::<Option<_>>().ok_or("an index is not a number")?;
    let listed = all.get("order").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    let mut order: Vec<String> = Vec::new();
    for slug in listed.chain(rooms.keys().map(String::as_str)) {
        if rooms.contains_key(slug) && !order.iter().any(|o| o == slug) {
            order.push(slug.into());
        }
    }
    Ok((rooms, order))
}

impl Allocations {
    pub fn new(path: &Path, max_rooms: i64) -> Self {
        let (rooms, order) = read(path).unwrap_or_else(|e| {
            log!("allocations: {} unreadable ({e}), starting fresh", path.display());
            Default::default()
        });
        Allocations { path: path.into(), max_rooms, rooms, order }
    }

    /// An index for every room; rooms that do not fit are left out.
    pub fn assign<'a>(&mut self, slugs: impl IntoIterator<Item = &'a str>) -> BTreeMap<String, i64> {
        let active: BTreeSet<&str> = slugs.into_iter().collect();
        let fits = |index: i64| index < self.max_rooms;
        let (known, new): (Vec<&str>, Vec<&str>) =
            active.iter().partition(|&&s| self.rooms.get(s).is_some_and(|&i| fits(i)));
        let mut out: BTreeMap<String, i64> = known.iter().map(|&s| (s.into(), self.rooms[s])).collect();
        for slug in new {
            let Some(index) = self.free_index().or_else(|| self.reclaim(&active)) else {
                log!("allocations: max_rooms={} reached, no index for '{slug}'", self.max_rooms);
                continue;
            };
            self.rooms.insert(slug.into(), index);
            self.order.retain(|s| s != slug);
            self.order.push(slug.into());
            out.insert(slug.into(), index);
        }
        out
    }

    fn free_index(&self) -> Option<i64> {
        (0..self.max_rooms).find(|i| !self.rooms.values().any(|used| used == i))
    }

    fn reclaim(&mut self, active: &BTreeSet<&str>) -> Option<i64> {
        let gone = |s: &&String| !active.contains(s.as_str()) && self.rooms[*s] < self.max_rooms;
        let slug = self.order.iter().find(gone)?.clone();
        self.order.retain(|s| *s != slug);
        let index = self.rooms.remove(&slug)?;
        log!("allocations: index {index} reclaimed from vanished room '{slug}'");
        Some(index)
    }

    pub fn save(&self) -> io::Result<()> {
        atomic_write_json(&self.path, &json!({"order": self.order, "rooms": self.rooms}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempDir;

    #[test]
    fn stays_across_restarts_and_changes() {
        let dir = TempDir::new();
        let path = dir.0.join("state/allocations.json");
        let mut a = Allocations::new(&path, 20);
        let first = a.assign(["lounge", "buero", "hall"]);
        assert_eq!(first.values().copied().collect::<BTreeSet<_>>(), BTreeSet::from([0, 1, 2]));
        a.save().unwrap();
        let mut b = Allocations::new(&path, 20);
        let second = b.assign(["hall", "lounge", "kitchen"]);
        assert_eq!((second["lounge"], second["hall"]), (first["lounge"], first["hall"]));
        assert_eq!(second["kitchen"], 3); // that of buero stays reserved
        b.save().unwrap();
        assert_eq!(Allocations::new(&path, 20).assign(["buero"])["buero"], first["buero"]);
    }

    #[test]
    fn reclaims_only_when_full() {
        let dir = TempDir::new();
        let mut a = Allocations::new(&dir.0.join("a.json"), 2);
        a.assign(["a", "b"]);
        assert_eq!(a.assign(["b", "c"]), BTreeMap::from([("b".into(), 1), ("c".into(), 0)]));
        let mut one = Allocations::new(&dir.0.join("b.json"), 1);
        assert_eq!(one.assign(["a", "b"]), BTreeMap::from([("a".into(), 0)]));
    }

    #[test]
    fn index_beyond_the_limit_is_replaced() {
        let dir = TempDir::new();
        let path = dir.0.join("a.json");
        std::fs::write(&path, r#"{"rooms": {"a": 5, "old": 0, "b": 1}, "order": ["old", "a", "b"]}"#).unwrap();
        assert_eq!(Allocations::new(&path, 2).assign(["a", "b"]), BTreeMap::from([("a".into(), 0), ("b".into(), 1)]));
    }
}
