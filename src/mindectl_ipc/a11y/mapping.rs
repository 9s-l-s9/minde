// SPDX-License-Identifier: GPL-3.0-or-later
//! Correlate GTK3's WINDOW extents with the committed Wayland root surface.
//! Other bridges can still return useful relative bounds and named actions.

use super::{
    Failure, Res,
    atspi::{Node, ROOT, state},
    dbus::Bus,
    ipc,
    names::STATES,
};
use crate::sexp::Datum;
use std::{
    io::{self, ErrorKind},
    path::Path,
    time::Instant,
};

type Rect = [i32; 4];

#[derive(Clone, Copy)]
pub(super) enum Bounds {
    Window(Rect),
    ScreenFallback(Rect),
}

impl Bounds {
    pub fn json(self) -> String {
        let (Self::Window([x, y, w, h]) | Self::ScreenFallback([x, y, w, h])) = self;
        format!(r#"{{"x": {x}, "y": {y}, "width": {w}, "height": {h}, "space": "window"}}"#)
    }
}

pub(super) struct Mapper<'a> {
    pub socket: &'a Path,
    pub window: Option<&'a str>,
    pub deadline: Instant,
}

fn unavailable(reason: &str) -> String {
    format!(r#"{{"status": "unavailable", "reason": "{reason}"}}"#)
}

fn gtk3(bus: &mut Bus, frame: &Node) -> Res<bool> {
    let app = Node {
        bus: frame.bus.clone(),
        path: ROOT.into(),
    };
    let mut prop = |name| -> Res<String> {
        match app.property(bus, "org.a11y.atspi.Application", name) {
            Ok(value) => Ok(value.text()?.into()),
            Err(e) if matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::NotFound) => {
                Ok(String::new())
            }
            Err(e) => Err(e.into()),
        }
    };
    Ok(prop("ToolkitName")?.eq_ignore_ascii_case("gtk") && prop("Version")?.starts_with("3."))
}

fn showing(bus: &mut Bus, node: &Node) -> io::Result<bool> {
    let bits = node.states(bus)?;
    Ok(STATES
        .iter()
        .enumerate()
        .filter(|(_, s)| matches!(**s, "visible" | "showing"))
        .all(|(i, _)| state(&bits, i)))
}

fn contains([x, y, w, h]: Rect, [cx, cy, cw, ch]: Rect) -> bool {
    let end = |at, size| i64::from(at) + i64::from(size);
    x <= cx && y <= cy && end(cx, cw) <= end(x, w) && end(cy, ch) <= end(y, h)
}

// A widget can still report visible and showing when partially clipped.
// A GTK menu can also report WINDOW coordinates relative to another
// surface while remaining a descendant of the original accessible frame.
fn check_path(
    bus: &mut Bus,
    frame: &Node,
    title: &str,
    path: &[(i32, Node)],
    rect: Rect,
) -> io::Result<Option<&'static str>> {
    if frame.name(bus)? != title {
        return Ok(Some("changed"));
    }
    if !showing(bus, frame)? {
        return Ok(Some("hidden"));
    }
    let mut parent = frame;
    for (index, node) in path {
        if node.bus != frame.bus || parent.child(bus, *index)? != *node {
            return Ok(Some("changed"));
        }
        match node.role(bus)?.as_str() {
            "menu" | "popup-menu" | "dialog" | "frame" | "window" | "tool-tip" => {
                return Ok(Some("separate-surface"));
            }
            "scroll-pane" | "viewport" => {
                if !node.rect(bus, 1)?.is_some_and(|clip| contains(clip, rect)) {
                    return Ok(Some("clipped"));
                }
            }
            _ => {}
        }
        parent = node;
    }
    if !showing(bus, parent)? {
        return Ok(Some("hidden"));
    }
    Ok(None)
}

fn changed(error: io::Error) -> Res<String> {
    match error.kind() {
        ErrorKind::NotFound | ErrorKind::Unsupported => Ok(unavailable("changed")),
        _ => Err(error.into()),
    }
}

impl Mapper<'_> {
    pub fn locate(
        &self,
        bus: &mut Bus,
        node: &Node,
        frame: &Node,
        bounds: Option<Bounds>,
        path: &[(i32, Node)],
        title: &str,
    ) -> Res<String> {
        let Some(Bounds::Window(rect)) = bounds else {
            return Ok(unavailable(if bounds.is_some() {
                "screen-fallback"
            } else {
                "no-bounds"
            }));
        };
        let Some(id) = self.window else {
            return Ok(unavailable("no-window-id"));
        };
        if !gtk3(bus, frame)? {
            return Ok(unavailable("unsupported-toolkit"));
        }
        let size = match frame.rect(bus, 1) {
            Ok(Some([0, 0, w, h])) => [w, h],
            Err(e) if e.kind() != ErrorKind::Unsupported => return Err(e.into()),
            _ => return Ok(unavailable("no-surface-extent")),
        };
        match check_path(bus, frame, title, path, rect) {
            Ok(None) => {}
            Ok(Some(why)) => return Ok(unavailable(why)),
            Err(error) => return changed(error),
        }
        let Some(first) = self.project(id, rect, size)? else {
            return Ok(unavailable("unverified-surface"));
        };
        // Re-read live data before returning. A successful read does not
        // authorize a later click after a scroll, relayout or group switch.
        let [w, h] = size;
        let reread = (|| -> io::Result<bool> {
            Ok(node.rect(bus, 1)? == Some(rect)
                && frame.rect(bus, 1)? == Some([0, 0, w, h])
                && check_path(bus, frame, title, path, rect)?.is_none())
        })();
        let stable = match reread {
            Ok(stable) => stable,
            Err(error) => return changed(error),
        };
        if !stable || self.project(id, rect, size)? != Some(first) {
            return Ok(unavailable("changed"));
        }
        let (epoch, [x, y, w, h]) = first;
        Ok(format!(
            r#"{{"status": "verified", "geometry-revision": {epoch}, "bounds": {{"x": {x}, "y": {y}, "width": {w}, "height": {h}, "space": "logical"}}}}"#
        ))
    }

    fn project(
        &self,
        id: &str,
        [x, y, w, h]: Rect,
        [sw, sh]: [i32; 2],
    ) -> Res<Option<(u64, Rect)>> {
        // The CLI validates the window ID as decimal digits before lookup.
        let expr = format!(
            "(if (wm-session-locked?) 'locked (and (defined? 'wm-map-surface-rect) (wm-map-surface-rect {id} {x} {y} {w} {h} {sw} {sh})))"
        );
        let invalid = || Failure::transport("invalid surface mapping from compositor");
        match ipc::reply(self.socket, &expr, self.deadline)? {
            d if d.is_sym("locked") => Err(Failure::new("locked", "session is locked")),
            Datum::Bool(false) => Ok(None),
            Datum::List(fields, None) => {
                let [
                    Datum::Int(epoch),
                    Datum::Int(x),
                    Datum::Int(y),
                    Datum::Int(width),
                    Datum::Int(height),
                ] = fields.as_slice()
                else {
                    return Err(invalid());
                };
                let epoch = epoch.parse().map_err(|_| invalid())?;
                let x: i32 = x.parse().map_err(|_| invalid())?;
                let y: i32 = y.parse().map_err(|_| invalid())?;
                if width.parse::<i32>().ok() != Some(w)
                    || height.parse::<i32>().ok() != Some(h)
                    || x.checked_add(w).is_none()
                    || y.checked_add(h).is_none()
                {
                    return Err(invalid());
                }
                Ok(Some((epoch, [x, y, w, h])))
            }
            _ => Err(invalid()),
        }
    }
}
