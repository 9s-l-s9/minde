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
/// States a widget needs before the user can operate it: ENABLED, SENSITIVE,
/// SHOWING and VISIBLE. All four live in the first state word.
pub const OPERABLE: u32 = (1 << 8) | (1 << 24) | (1 << 25) | (1 << 30);
/// `ATSPI_STATE_EDITABLE` (bit 7) and `ATSPI_STATE_FOCUSED` (bit 12) in word 0.
pub const EDITABLE_BIT: u32 = 1 << 7;
pub const FOCUSED_BIT: u32 = 1 << 12;
/// `ATSPI_STATE_READ_ONLY` (bit 43 -> bit 11 of the second state word).
pub const READ_ONLY_WORD1: u32 = 1 << (43 - 32);
pub const IFACE_EDITABLE_TEXT: u8 = 1 << 1;
/// Bit for an interface through which a widget accepts input, otherwise 0.
/// `Value` alone is omitted because read-only indicators (such as progress bars)
/// expose it; writable value controls (sliders, spin buttons, dials) match by role.
pub fn input_interface(name: &str) -> u8 {
    match name.strip_prefix("org.a11y.atspi.").unwrap_or(name) {
        "Action" => 1,
        "EditableText" => IFACE_EDITABLE_TEXT,
        "Selection" => 1 << 2,
        _ => 0,
    }
}
pub struct Row {
    pub name: String,
    pub role: u32,
    /// Union of `input_interface` bits.
    pub interfaces: u8,
    /// The `OPERABLE` subset of the first state word.
    pub states: u32,
    /// Whether `ATSPI_STATE_FOCUSED` is set in word 0.
    pub focused: bool,
    /// Whether `ATSPI_STATE_EDITABLE` is set in word 0.
    pub editable: bool,
    /// Whether `ATSPI_STATE_READ_ONLY` is set in the second state word.
    pub read_only: bool,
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
            let mut names = items.array_region(4)?;
            let mut interfaces = 0;
            while !names.done() {
                interfaces |= input_interface(names.text()?);
            }
            let name = items.text()?;
            let role = items.word()?;
            let _description = items.text()?;
            let mut states = items.array_region(4)?;
            let mut state_count = 0;
            let mut flags = 0;
            let mut flags1 = 0;
            while !states.done() {
                let word = states.word()?;
                if state_count == 0 {
                    flags = word;
                } else if state_count == 1 {
                    flags1 = word;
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
                    interfaces,
                    states: flags & OPERABLE,
                    focused: flags & FOCUSED_BIT != 0,
                    editable: flags & EDITABLE_BIT != 0,
                    read_only: flags1 & READ_ONLY_WORD1 != 0,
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
