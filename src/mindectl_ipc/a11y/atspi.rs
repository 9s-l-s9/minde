// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    Failure, Res,
    dbus::{Bus, DBUS, DBUS_PATH},
    wire::{Value as V, malformed},
};
use std::io::{self, ErrorKind};
use std::rc::Rc;

pub const ROOT: &str = "/org/a11y/atspi/accessible/root";
pub const ACCESS: &str = "org.a11y.atspi.Accessible";
pub const COMPONENT: &str = "org.a11y.atspi.Component";
pub const ACTION: &str = "org.a11y.atspi.Action";
pub const TEXT: &str = "org.a11y.atspi.Text";
pub const EDIT: &str = "org.a11y.atspi.EditableText";
pub const SELECTION: &str = "org.a11y.atspi.Selection";
pub const VALUE: &str = "org.a11y.atspi.Value";

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct Node {
    pub bus: Rc<str>,
    pub path: Rc<str>,
}
pub enum LiveChildren {
    List(std::vec::IntoIter<(i32, Node)>),
    Indexed {
        parent: Node,
        indices: std::ops::Range<i32>,
    },
}
impl LiveChildren {
    pub fn next(&mut self, bus: &mut Bus) -> Res<Option<(i32, Node)>> {
        match self {
            Self::List(it) => Ok(it.next()),
            Self::Indexed { parent, indices } => {
                for i in indices {
                    let n = parent.child(bus, i)?;
                    if !n.null() {
                        return Ok(Some((i, n)));
                    }
                }
                Ok(None)
            }
        }
    }
}

impl Node {
    pub fn parse(value: &V) -> io::Result<Self> {
        if let V::Struct(fields) = value
            && let [V::Str(bus), V::Path(path)] = fields.as_slice()
        {
            Ok(Self {
                bus: bus.as_str().into(),
                path: path.as_str().into(),
            })
        } else {
            Err(malformed())
        }
    }
    fn null(&self) -> bool {
        self.path.as_ref() == "/org/a11y/atspi/null"
    }
    pub fn call(&self, b: &mut Bus, iface: &str, member: &str, args: &[V]) -> io::Result<V> {
        b.one(&self.bus, &self.path, iface, member, args)
    }
    pub fn property(&self, b: &mut Bus, iface: &str, prop: &str) -> io::Result<V> {
        match self.call(
            b,
            "org.freedesktop.DBus.Properties",
            "Get",
            &[V::Str(iface.into()), V::Str(prop.into())],
        )? {
            V::Variant(v) => Ok(*v),
            _ => Err(malformed()),
        }
    }
    pub fn name(&self, b: &mut Bus) -> io::Result<String> {
        Ok(self.property(b, ACCESS, "Name")?.text()?.into())
    }
    /// Resolves AT-SPI `RELATION_LABELLED_BY` (2) target labels on the same
    /// bus for unnamed input widgets (for example GTK3 file-dialog `Name`
    /// entries).  Ignores foreign buses and non-label relations such as
    /// `CONTROLLED_BY` (4).
    pub fn labelled_by(&self, b: &mut Bus) -> io::Result<Option<String>> {
        const RELATION_LABELLED_BY: u32 = 2;
        let reply = match b.call(&self.bus, &self.path, ACCESS, "GetRelationSet", &[]) {
            Ok(v) => v,
            Err(e) if e.kind() == ErrorKind::Unsupported => return Ok(None),
            Err(e) => return Err(e),
        };
        if reply.signature != "a(ua(so))" {
            return Err(malformed());
        }
        let mut reader = reply.reader();
        let mut relations = reader.array_region(8)?;
        if !reader.done() {
            return Err(malformed());
        }
        let mut targets = Vec::new();
        while !relations.done() {
            relations.align(8)?;
            let kind = relations.word()?;
            let mut entries = relations.array_region(8)?;
            while !entries.done() {
                entries.align(8)?;
                let bus = entries.text()?;
                let path = entries.text()?;
                if kind == RELATION_LABELLED_BY
                    && bus == self.bus.as_ref()
                    && path != "/org/a11y/atspi/null"
                {
                    if targets.len() >= 4 {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "too many labelled-by relation targets",
                        ));
                    }
                    targets.push(Node {
                        bus: bus.into(),
                        path: path.into(),
                    });
                }
            }
        }
        let mut labels = Vec::new();
        for target in targets {
            let name = target.name(b)?;
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                labels.push(trimmed.to_owned());
            }
        }
        if labels.is_empty() {
            Ok(None)
        } else {
            Ok(Some(labels.join(" ")))
        }
    }
    pub fn role(&self, b: &mut Bus) -> io::Result<String> {
        Ok(self
            .call(b, ACCESS, "GetRoleName", &[])?
            .text()?
            .to_lowercase()
            .replace(' ', "-"))
    }
    pub fn child(&self, b: &mut Bus, index: i32) -> io::Result<Node> {
        Node::parse(&self.call(b, ACCESS, "GetChildAtIndex", &[V::I32(index)])?)
    }
    pub fn children(&self, b: &mut Bus, budget: usize) -> Res<LiveChildren> {
        match b.call(&self.bus, &self.path, ACCESS, "GetChildren", &[]) {
            Ok(v) => {
                let mut nodes = Vec::new();
                if v.signature != "a(so)" {
                    return Err(malformed().into());
                }
                let mut reader = v.reader();
                let mut rows = reader.array_region(8)?;
                if !reader.done() {
                    return Err(malformed().into());
                }
                let mut i = 0;
                while !rows.done() {
                    rows.align(8)?;
                    let bus = rows.text()?;
                    let path = rows.text()?;
                    if nodes.len() == budget && path != "/org/a11y/atspi/null" {
                        return Err(super::selector::limit());
                    }
                    let node = Node {
                        bus: bus.into(),
                        path: path.into(),
                    };
                    if !node.null() {
                        nodes.push((i, node));
                    }
                    i += 1;
                }
                Ok(LiveChildren::List(nodes.into_iter()))
            }
            Err(e) if e.kind() == ErrorKind::Unsupported => {
                let V::I32(count) = self.property(b, ACCESS, "ChildCount")? else {
                    return Err(malformed().into());
                };
                // Enumerate on demand. Duplicate matches may be found long
                // before the traversal reaches its node budget.
                Ok(LiveChildren::Indexed {
                    parent: self.clone(),
                    indices: 0..count,
                })
            }
            Err(e) => Err(e.into()),
        }
    }
    pub fn states(&self, b: &mut Bus) -> io::Result<Vec<u32>> {
        words(&self.call(b, ACCESS, "GetState", &[])?)
    }
    pub fn interfaces(&self, b: &mut Bus) -> io::Result<Vec<String>> {
        let v = self.call(b, ACCESS, "GetInterfaces", &[])?;
        let mut names = v
            .array("s")?
            .iter()
            .map(|v| {
                v.text()
                    .map(|s| s.strip_prefix("org.a11y.atspi.").unwrap_or(s).to_owned())
            })
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }
    pub fn actions(&self, b: &mut Bus, interfaces: &[String]) -> io::Result<Vec<String>> {
        if !has(interfaces, "Action") {
            return Ok(vec![]);
        }
        // GetActions returns localized labels on GTK3. Invoke needs the
        // canonical names from GetName, including their original case.
        let V::I32(count) = self.property(b, ACTION, "NActions")? else {
            return Err(malformed());
        };
        (0..count)
            .map(|i| {
                Ok(self
                    .call(b, ACTION, "GetName", &[V::I32(i)])?
                    .text()?
                    .to_owned())
            })
            .collect()
    }
    pub fn rect(&self, b: &mut Bus, coord: u32) -> io::Result<Option<[i32; 4]>> {
        let v = self.call(b, COMPONENT, "GetExtents", &[V::U32(coord)])?;
        if let V::Struct(f) = v
            && let [V::I32(x), V::I32(y), V::I32(w), V::I32(h)] = f.as_slice()
        {
            Ok((*x > i32::MIN && *y > i32::MIN && *w > 0 && *h > 0).then_some([*x, *y, *w, *h]))
        } else {
            Err(malformed())
        }
    }
}
pub fn has(ifaces: &[String], name: &str) -> bool {
    ifaces.iter().any(|i| i == name)
}
pub fn words(v: &V) -> io::Result<Vec<u32>> {
    v.array("u")?
        .iter()
        .map(|n| {
            if let V::U32(x) = n {
                Ok(*x)
            } else {
                Err(malformed())
            }
        })
        .collect()
}
pub fn state(words: &[u32], bit: usize) -> bool {
    words
        .get(bit / 32)
        .is_some_and(|w| w & (1 << (bit % 32)) != 0)
}
pub fn window(b: &mut Bus, pid: u32, title: &str) -> Res<Node> {
    let desktop = Node {
        bus: "org.a11y.atspi.Registry".into(),
        path: ROOT.into(),
    };
    let mut found = None;
    let mut saw_apps = false;
    let mut matched_pid = false;
    let label = "accessible window (check PID, title and toolkit accessibility)";
    let mut apps = desktop.children(b, 4096)?;
    while let Some((_, app)) = apps.next(b)? {
        saw_apps = true;
        // The bus daemon authenticates this PID. A toolkit-wide cache can
        // include multiple windows; resolve titles live on every operation.
        let n = b.one(
            DBUS,
            DBUS_PATH,
            DBUS,
            "GetConnectionUnixProcessID",
            &[V::Str(app.bus.to_string())],
        );
        let n = match n {
            Err(e) if e.kind() == ErrorKind::Unsupported => {
                app.call(b, "org.a11y.atspi.Application", "GetProcessId", &[])
            }
            n => n,
        };
        match n {
            Ok(V::U32(n)) if n == pid => matched_pid = true,
            Ok(V::U32(_)) => continue,
            Err(e) if matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::NotFound) => continue,
            Err(e) => return Err(e.into()),
            _ => return Err(malformed().into()),
        }
        let mut windows = app.children(b, 4096)?;
        while let Some((_, window)) = windows.next(b)? {
            if window.name(b)? == title && found.replace(window).is_some() {
                return Err(Failure::ambiguous(label));
            }
        }
    }
    found.ok_or_else(|| {
        if !saw_apps {
            Failure::missing_with_reason(
                "registry-empty",
                "AT-SPI registry has no registered applications (toolkit accessibility may be disabled)",
            )
        } else if !matched_pid {
            Failure::missing_with_reason(
                "app-not-found",
                "No AT-SPI application matches window PID (toolkit may not expose AT-SPI or runs in another process)",
            )
        } else {
            Failure::missing_with_reason(
                "frame-not-found",
                "AT-SPI application matched window PID, but no top-level accessible frame matched window title",
            )
        }
    })
}
