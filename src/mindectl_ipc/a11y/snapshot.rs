// SPDX-License-Identifier: GPL-3.0-or-later
//! Decode the modern AT-SPI cache into a request-local parent index. A
//! missing list and a validated empty list have different meanings.
use super::{
    atspi::Node,
    dbus::Bus,
    wire::{Reader, malformed},
};
use std::{
    collections::{HashMap, HashSet},
    io::{self, ErrorKind},
    rc::Rc,
};

const ITEMS: &str = "a((so)(so)(so)iiassusau)";
fn reference<'a>(r: &mut Reader<'a>) -> io::Result<(&'a str, &'a str)> {
    r.align(8)?;
    Ok((r.text()?, r.text()?))
}
pub struct Row {
    pub name: String,
    pub role: u32,
    parent: Node,
    count: i32,
}
pub struct Snapshot {
    pub rows: HashMap<Node, Row>,
    pub children: HashMap<Node, Vec<(i32, Node)>>,
}
impl Snapshot {
    pub fn load(bus: &mut Bus, app: &str, pid: u32) -> std::io::Result<Option<Self>> {
        let items = |bus: &mut Bus, dest: &str| {
            bus.call(
                dest,
                "/org/a11y/atspi/cache",
                "org.a11y.atspi.Cache",
                "GetItems",
                &[],
            )
        };
        let result = match items(bus, app) {
            Ok(items) => items,
            Err(e) if matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::NotFound) => {
                // GTK bridges may export the cache only on their private peer.
                let address = bus.one(
                    app,
                    super::atspi::ROOT,
                    "org.a11y.atspi.Application",
                    "GetApplicationBusAddress",
                    &[],
                )?;
                let Ok(mut peer) = Bus::open(address.text()?, bus.deadline, Some(pid)) else {
                    return Ok(None);
                };
                let Ok(result) = items(&mut peer, "") else {
                    return Ok(None);
                };
                result
            }
            Err(e) => return Err(e),
        };
        if result.signature != ITEMS {
            return Ok(None);
        }
        Ok(Self::parse(result.reader(), app).ok())
    }

    fn parse(mut reader: Reader<'_>, app: &str) -> io::Result<Self> {
        let mut items = reader.array_region(8)?;
        if !reader.done() {
            return Err(malformed());
        }
        let bus: Rc<str> = app.into();
        let mut rows: HashMap<Node, Row> = HashMap::new();
        let mut children: HashMap<Node, Vec<(i32, Node)>> = HashMap::new();
        let mut invalid = HashSet::new();
        let mut total = 0;
        while !items.done() {
            total += 1;
            if total > 32768 {
                return Err(malformed());
            }
            let (owner, path) = reference(&mut items)?;
            let _application = reference(&mut items)?;
            let (parent_bus, parent_path) = reference(&mut items)?;
            let index = items.word()? as i32;
            let count = items.word()? as i32;
            let mut interfaces = items.array_region(4)?;
            while !interfaces.done() {
                interfaces.text()?;
            }
            let name = items.text()?;
            let role = items.word()?;
            let _description = items.text()?;
            let mut states = items.array_region(4)?;
            let mut state_count = 0;
            let mut flags = 0;
            while !states.done() {
                let word = states.word()?;
                if state_count == 0 {
                    flags = word;
                }
                state_count += 1;
            }
            if owner != app {
                continue;
            }
            let key = Node {
                bus: bus.clone(),
                path: path.into(),
            };
            let parent = Node {
                bus: if parent_bus == app {
                    bus.clone()
                } else {
                    parent_bus.into()
                },
                path: parent_path.into(),
            };
            // DEFUNCT or STALE invalidates both lists. MANAGES_DESCENDANTS
            // invalidates only the object's own advertised children.
            if state_count < 2 || flags & ((1 << 6) | (1 << 27)) != 0 {
                invalid.insert(parent.clone());
                invalid.insert(key.clone());
            }
            if key == parent || flags & (1 << 31) != 0 {
                invalid.insert(key.clone());
            }
            if let Some(previous) = rows.insert(
                key.clone(),
                Row {
                    name: name.into(),
                    role,
                    parent: parent.clone(),
                    count,
                },
            ) {
                invalid.extend([key.clone(), parent.clone(), previous.parent]);
            }
            children.entry(parent).or_default().push((index, key));
        }
        for key in rows.keys() {
            children.entry(key.clone()).or_default();
        }
        children.retain(|key, entries| {
            if invalid.contains(key)
                || rows
                    .get(key)
                    .is_none_or(|r| r.count != entries.len() as i32)
            {
                return false;
            }
            entries.sort_unstable_by_key(|(i, _)| *i);
            entries
                .iter()
                .enumerate()
                .all(|(i, (index, _))| i as i32 == *index)
        });
        Ok(Self { rows, children })
    }
}
