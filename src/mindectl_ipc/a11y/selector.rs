// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    Failure, MAX_BODY, Options, Res,
    atspi::*,
    dbus::Bus,
    json::{quote, strings},
    mapping::{Bounds, Mapper},
    names::{ROLES, STATES},
    snapshot::{
        EDITABLE_BIT, FOCUSED_BIT, IFACE_EDITABLE_TEXT, OPERABLE, READ_ONLY_WORD1, Snapshot,
        input_interface,
    },
    wire::{Value as V, malformed},
};
use std::io::ErrorKind;

pub fn limit() -> Failure {
    Failure::new("tree-limit", "Accessibility tree exceeds 4096 nodes")
}
fn stale() -> Failure {
    Failure::new("stale-snapshot", "Cached child identity changed")
}
/// Roles that imply user input even if the toolkit exports no matching
/// interface. "button" and "switch" are live names newer than the ROLES table.
const INTERACTIVE_ROLES: &[&str] = &[
    "autocomplete",
    "button",
    "check-box",
    "check-menu-item",
    "combo-box",
    "date-editor",
    "dial",
    "entry",
    "link",
    "list-item",
    "menu",
    "menu-item",
    "page-tab",
    "password-text",
    "push-button",
    "push-button-menu",
    "radio-button",
    "radio-menu-item",
    "slider",
    "spin-button",
    "switch",
    "tearoff-menu-item",
    "terminal",
    "toggle-button",
    "tree-item",
];
struct Step {
    node: Node,
    index: i32,
    cached: bool,
}
struct Visit<'a> {
    trail: &'a [Step],
    snapshot: Option<&'a Snapshot>,
}
impl Visit<'_> {
    fn step(&self) -> &Step {
        self.trail.last().unwrap()
    }
    fn name(&self, b: &mut Bus) -> Res<String> {
        let s = self.step();
        if s.cached {
            return Ok(self.snapshot.unwrap().rows[&s.node].name.clone());
        }
        Ok(s.node.name(b)?)
    }
    fn role(&self, b: &mut Bus) -> Res<String> {
        let s = self.step();
        if s.cached {
            let row = &self.snapshot.unwrap().rows[&s.node];
            if let Some(&role) = ROLES.get(row.role as usize)
                && role != "extended"
            {
                return Ok(role.to_string());
            }
            self.verify(b)?;
        }
        Ok(s.node.role(b)?)
    }
    fn operable(&self, b: &mut Bus) -> Res<bool> {
        let s = self.step();
        if s.cached {
            let row = &self.snapshot.unwrap().rows[&s.node];
            return Ok(row.states & OPERABLE == OPERABLE && !row.read_only);
        }
        let words = s.node.states(b)?;
        let w0 = words.first().copied().unwrap_or(0);
        let w1 = words.get(1).copied().unwrap_or(0);
        Ok(w0 & OPERABLE == OPERABLE && w1 & READ_ONLY_WORD1 == 0)
    }
    fn accepts_input(&self, b: &mut Bus, role: &str) -> Res<bool> {
        if INTERACTIVE_ROLES.contains(&role) {
            return Ok(true);
        }
        let s = self.step();
        if s.cached {
            return Ok(self.snapshot.unwrap().rows[&s.node].interfaces != 0);
        }
        Ok(s.node
            .interfaces(b)?
            .iter()
            .any(|name| input_interface(name) != 0))
    }
    fn focused_and_editable(&self, b: &mut Bus) -> Res<(bool, bool)> {
        let s = self.step();
        if s.cached {
            let row = &self.snapshot.unwrap().rows[&s.node];
            let editable =
                !row.read_only && (row.editable || row.interfaces & IFACE_EDITABLE_TEXT != 0);
            return Ok((row.focused, editable));
        }
        let words = s.node.states(b)?;
        let w0 = words.first().copied().unwrap_or(0);
        let w1 = words.get(1).copied().unwrap_or(0);
        let focused = w0 & FOCUSED_BIT != 0;
        let read_only = w1 & READ_ONLY_WORD1 != 0;
        let editable = !read_only
            && (w0 & EDITABLE_BIT != 0
                || s.node
                    .interfaces(b)?
                    .iter()
                    .any(|name| input_interface(name) == IFACE_EDITABLE_TEXT));
        Ok((focused, editable))
    }
    fn verify(&self, b: &mut Bus) -> Res<()> {
        // A live child is a new anchor. Check every subsequent cached edge,
        // including ancestors removed or reparented since GetItems.
        let anchor = self.trail.iter().rposition(|s| !s.cached).unwrap();
        for pair in self.trail[anchor..].windows(2) {
            match pair[0].node.child(b, pair[1].index) {
                Ok(n) if n == pair[1].node => {}
                Err(e) if !matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::NotFound) => {
                    return Err(e.into());
                }
                _ => return Err(stale()),
            }
        }
        Ok(())
    }
}

enum Children<'a> {
    Live(LiveChildren),
    Cached(std::slice::Iter<'a, (i32, Node)>),
}
impl Children<'_> {
    fn next(&mut self, b: &mut Bus) -> Res<Option<Step>> {
        let cached = matches!(self, Self::Cached(_));
        let item = match self {
            Self::Live(it) => it.next(b)?,
            Self::Cached(it) => it.next().cloned(),
        };
        Ok(item.map(|(index, node)| Step {
            index,
            node,
            cached,
        }))
    }
}

#[derive(Clone, Copy)]
enum Traversal<'a> {
    Live,
    // A shallow query in a large application often touches a small dialog.
    // Avoid fetching every window's cache until this lookup visits 64 nodes.
    Probe,
    Cached(&'a Snapshot),
}

fn walk(
    b: &mut Bus,
    root: &Node,
    depth: Option<usize>,
    traversal: Traversal<'_>,
    mut visit: impl FnMut(&mut Bus, &Visit<'_>) -> Res<()>,
) -> Res<()> {
    let snapshot = match traversal {
        Traversal::Cached(snapshot) => Some(snapshot),
        _ => None,
    };
    let mut stack = vec![Children::Live(LiveChildren::List(
        vec![(-1, root.clone())].into_iter(),
    ))];
    let mut trail = Vec::new();
    let mut count = 0;
    while let Some(it) = stack.last_mut() {
        let Some(step) = it.next(b)? else {
            stack.pop();
            trail.pop();
            continue;
        };
        count += 1;
        if count == 64 && matches!(traversal, Traversal::Probe) {
            return Err(Failure::new("load-cache", ""));
        }
        if count > 4096 {
            return Err(limit());
        }
        trail.push(step);
        let v = Visit {
            trail: &trail,
            snapshot,
        };
        visit(b, &v)?;
        if depth.is_none_or(|d| trail.len() - 1 < d) {
            let node = &v.step().node;
            let children = if let Some(cached) = snapshot.and_then(|s| s.children.get(node)) {
                Children::Cached(cached.iter())
            } else {
                v.verify(b)?;
                let queued: usize = stack
                    .iter()
                    .map(|it| match it {
                        Children::Live(LiveChildren::List(nodes)) => nodes.len(),
                        _ => 0,
                    })
                    .sum();
                Children::Live(node.children(b, 4096usize.saturating_sub(count + queued))?)
            };
            stack.push(children);
        } else {
            trail.pop();
        }
    }
    Ok(())
}

struct Selection {
    node: Node,
    // Live indices relative to the starting node. A scoped search joins
    // both halves so a clipping container above the scope is not lost.
    path: Vec<(i32, Node)>,
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn format_match_candidate(
    b: &mut Bus,
    index: usize,
    role: &str,
    name: &str,
    ancestors: &[Node],
) -> String {
    const MAX_ANCESTORS: usize = 4;
    const MAX_NAME_CHARS: usize = 48;
    let mut trail = Vec::new();
    // Walk nearest-first so deep trees do not query or retain irrelevant outer wrappers.
    for ancestor in ancestors.iter().rev() {
        if trail.len() >= MAX_ANCESTORS {
            break;
        }
        if let Ok(aname) = ancestor.name(b)
            && !aname.is_empty()
        {
            trail.push(truncate_label(&aname, MAX_NAME_CHARS));
        }
    }
    trail.reverse();
    let short_name = truncate_label(name, MAX_NAME_CHARS);
    if trail.is_empty() {
        format!("{index}) {role} {}", quote(&short_name))
    } else {
        format!(
            "{index}) {role} {} under {}",
            quote(&short_name),
            strings(&trail)
        )
    }
}

const LABELLED_ROLES: &[&str] = &[
    "text",
    "password-text",
    "entry",
    "spin-button",
    "combo-box",
    "check-box",
    "radio-button",
    "toggle-button",
    "slider",
    "push-button",
];

fn resolved_label_if_unnamed(
    b: &mut Bus,
    v: &Visit<'_>,
    role: &str,
    name: &str,
) -> Res<Option<String>> {
    if !name.is_empty() || v.step().cached || !LABELLED_ROLES.contains(&role) {
        return Ok(None);
    }
    Ok(v.step().node.labelled_by(b)?)
}

#[allow(clippy::too_many_arguments)]
fn lookup(
    b: &mut Bus,
    root: &Node,
    role: Option<&str>,
    name: Option<&str>,
    label: &str,
    depth: Option<usize>,
    traversal: Traversal<'_>,
    verify_target: &impl Fn() -> Res<()>,
) -> Res<Selection> {
    const MAX_CANDIDATES: usize = 5;
    const MAX_DIAGNOSTIC_BYTES: usize = 1024;
    let mut found: Option<(Selection, String, String)> = None;
    let mut candidates: Vec<String> = Vec::new();
    let mut diag_bytes = 0usize;
    let mut truncated = false;
    let mut stopped_ambiguous = false;
    let mut cached_has_unnamed_label_candidate = false;
    let walk_result = walk(b, root, depth, traversal, |b, v| {
        let matched_role = match role {
            Some(wanted) => {
                let actual = v.role(b)?;
                if actual != wanted {
                    return Ok(());
                }
                actual
            }
            None => String::new(),
        };
        let matched_name = match name {
            Some(wanted) => {
                let actual = v.name(b)?;
                if actual == wanted {
                    actual
                } else if actual.is_empty() {
                    let eff_role = if matched_role.is_empty() {
                        v.role(b)?
                    } else {
                        matched_role.clone()
                    };
                    if matches!(traversal, Traversal::Cached(_)) {
                        if LABELLED_ROLES.contains(&eff_role.as_str()) {
                            cached_has_unnamed_label_candidate = true;
                        }
                        return Ok(());
                    }
                    match resolved_label_if_unnamed(b, v, &eff_role, &actual)? {
                        Some(lbl) if lbl == wanted => lbl,
                        _ => return Ok(()),
                    }
                } else {
                    return Ok(());
                }
            }
            None => String::new(),
        };
        if found.is_some() || !candidates.is_empty() {
            if matches!(traversal, Traversal::Cached(_)) {
                return Err(Failure::ambiguous(label));
            }
            v.verify(b)?;
            let actual_role = if matched_role.is_empty() {
                v.role(b)?
            } else {
                matched_role
            };
            let actual_name = if matched_name.is_empty() {
                v.name(b)?
            } else {
                matched_name
            };
            if let Some((first, first_role, first_name)) = found.take() {
                let first_ancestors: Vec<Node> = first
                    .path
                    .iter()
                    .take(first.path.len().saturating_sub(1))
                    .map(|(_, n)| n.clone())
                    .collect();
                let entry =
                    format_match_candidate(b, 1, &first_role, &first_name, &first_ancestors);
                diag_bytes += entry.len();
                candidates.push(entry);
            }
            if candidates.len() >= MAX_CANDIDATES || diag_bytes >= MAX_DIAGNOSTIC_BYTES {
                truncated = true;
                stopped_ambiguous = true;
                return Err(Failure::ambiguous(label));
            }
            let ancestors: Vec<Node> = v
                .trail
                .iter()
                .skip(1)
                .take(v.trail.len().saturating_sub(2))
                .map(|s| s.node.clone())
                .collect();
            let idx = candidates.len() + 1;
            let entry = format_match_candidate(b, idx, &actual_role, &actual_name, &ancestors);
            if diag_bytes + entry.len() > MAX_DIAGNOSTIC_BYTES {
                truncated = true;
                stopped_ambiguous = true;
                return Err(Failure::ambiguous(label));
            }
            diag_bytes += entry.len();
            candidates.push(entry);
            return Ok(());
        }
        v.verify(b)?;
        let s = v.step();
        if s.cached
            && (role.is_some() && role != Some(&s.node.role(b)?)
                || name.is_some() && name != Some(&s.node.name(b)?))
        {
            return Err(stale());
        }
        let first_role = if matched_role.is_empty() && !s.cached {
            v.role(b)?
        } else {
            matched_role
        };
        let first_name = if matched_name.is_empty() && !s.cached {
            v.name(b)?
        } else {
            matched_name
        };
        found = Some((
            Selection {
                node: s.node.clone(),
                path: v
                    .trail
                    .iter()
                    .skip(1)
                    .map(|s| (s.index, s.node.clone()))
                    .collect(),
            },
            first_role,
            first_name,
        ));
        Ok(())
    });
    match walk_result {
        Ok(()) => {}
        Err(e) if stopped_ambiguous && e.code == "ambiguous" => {}
        Err(e) if !candidates.is_empty() && e.code == "tree-limit" => {
            truncated = true;
        }
        Err(e) => return Err(e),
    }
    if !candidates.is_empty() {
        verify_target()?;
        return Err(Failure::ambiguous_matches(label, &candidates, truncated));
    }
    if let Some((sel, _, _)) = found {
        // Cached snapshots omit AT-SPI relations: if an eligible unnamed
        // widget also exists in this cached subtree, fall back to live walk
        // so a labelled sibling cannot hide ambiguity.
        if cached_has_unnamed_label_candidate {
            return Err(stale());
        }
        return Ok(sel);
    }
    if let (Some(wanted_role), Some(wanted_name)) = (role, name)
        && !matches!(traversal, Traversal::Cached(_))
    {
        let mut mismatched_roles: Vec<String> = Vec::new();
        let mut stopped_hints = false;
        let hint_walk = walk(b, root, depth, traversal, |b, v| {
            let Ok(actual_role) = v.role(b) else {
                return Ok(());
            };
            if actual_role == wanted_role || mismatched_roles.iter().any(|r| r == &actual_role) {
                return Ok(());
            }
            if v.name(b)
                .is_ok_and(|actual_name| actual_name == wanted_name)
            {
                mismatched_roles.push(actual_role);
                if mismatched_roles.len() >= 3 {
                    stopped_hints = true;
                    return Err(Failure::missing(label));
                }
            }
            Ok(())
        });
        let hint_ok = match hint_walk {
            Ok(()) => true,
            Err(_) if stopped_hints => true,
            Err(ref e) if e.code == "tree-limit" => true,
            Err(_) => false,
        };
        if hint_ok && !mismatched_roles.is_empty() {
            verify_target()?;
            return Err(Failure::missing_with_reason(
                "role-mismatch",
                format!(
                    "No matching {label} with role {}; found {} as role {}",
                    quote(wanted_role),
                    quote(&truncate_label(wanted_name, 48)),
                    strings(&mismatched_roles)
                ),
            ));
        }
    }
    Err(Failure::missing(label))
}
fn bounds(b: &mut Bus, node: &Node, frame: &Node) -> Res<Option<Bounds>> {
    if !has(&node.interfaces(b)?, "Component") {
        return Ok(None);
    }
    // Some bridges only implement screen coordinates or return the invalid
    // rectangle sentinel for WINDOW. Translate valid screen extents against
    // the matched frame with checked arithmetic.
    let extents = |b: &mut Bus, n: &Node, coord| match n.rect(b, coord) {
        Err(e) if e.kind() == ErrorKind::Unsupported => Ok(None),
        other => other,
    };
    if let Some(rect) = extents(b, node, 1)? {
        Ok(Some(Bounds::Window(rect)))
    } else if let Some([x, y, w, h]) = extents(b, node, 0)?
        && let Some([fx, fy, _, _]) = extents(b, frame, 0)?
    {
        Ok(x.checked_sub(fx)
            .zip(y.checked_sub(fy))
            .map(|(x, y)| Bounds::ScreenFallback([x, y, w, h])))
    } else {
        Ok(None)
    }
}
fn inspect(b: &mut Bus, node: &Node, desc: &str) -> Res<String> {
    let states = node.states(b)?;
    let mut states: Vec<String> = STATES
        .iter()
        .enumerate()
        .filter(|(i, _)| state(&states, *i))
        .map(|(_, s)| s.to_string())
        .collect();
    states.sort();
    let interfaces = node.interfaces(b)?;
    let actions = node.actions(b, &interfaces)?;
    let (mut text, mut truncated, mut value) = ("null".into(), false, "null".into());
    let V::U32(role) = node.call(b, ACCESS, "GetRole", &[])? else {
        return Err(malformed().into());
    };
    if role != 40 {
        if has(&interfaces, "Text") {
            let V::I32(n) = node.property(b, TEXT, "CharacterCount")? else {
                return Err(malformed().into());
            };
            if n >= 0 {
                text = quote(
                    node.call(b, TEXT, "GetText", &[V::I32(0), V::I32(n.min(4096))])?
                        .text()?,
                );
                truncated = n > 4096;
            }
        }
        if has(&interfaces, "Value") {
            let V::Double(n) = node.property(b, VALUE, "CurrentValue")? else {
                return Err(malformed().into());
            };
            if n.is_finite() {
                let decimal = format!("{n:?}");
                value = if let Some((m, e)) = decimal.split_once('e') {
                    format!("{m}e{:+03}", e.parse::<i32>().unwrap())
                } else {
                    decimal
                };
            }
        }
    }
    Ok(format!(
        r#"{{{desc}, "states": {}, "interfaces": {}, "actions": {}, "text": {text}, "text_truncated": {truncated}, "value": {value}}}"#,
        strings(&states),
        strings(&interfaces),
        strings(&actions)
    ))
}
fn unsupported(s: &str) -> Failure {
    Failure::new("unsupported-action", s)
}
fn activate(b: &mut Bus, n: &Node) -> Res<i32> {
    let interfaces = n.interfaces(b)?;
    n.actions(b, &interfaces)?
        .iter()
        .position(|s| matches!(s.to_lowercase().as_str(), "click" | "press" | "activate"))
        .map(|i| i as i32)
        .ok_or_else(|| unsupported("Widget exports no click, press or activate action"))
}
fn mutate(
    b: &mut Bus,
    node: Node,
    o: &Options,
    recheck: &mut impl FnMut() -> Res<()>,
) -> Res<String> {
    if !state(&node.states(b)?, 8) {
        return Err(Failure::new("disabled", "The target widget is disabled"));
    }
    let mut selected_child = None;
    let (target, iface, method, args) = match o.op.as_str() {
        "click" => {
            let i = activate(b, &node)?;
            (node, ACTION, "DoAction", vec![V::I32(i)])
        }
        "invoke" => {
            let interfaces = node.interfaces(b)?;
            let actions = node.actions(b, &interfaces)?;
            let mut found = actions
                .iter()
                .enumerate()
                .filter(|(_, s)| Some(*s) == o.action.as_ref());
            let (i, _) = found
                .next()
                .ok_or_else(|| unsupported("Widget does not export this action"))?;
            if found.next().is_some() {
                return Err(Failure::ambiguous("action"));
            }
            (node, ACTION, "DoAction", vec![V::I32(i as i32)])
        }
        "focus" => {
            if !has(&node.interfaces(b)?, "Component") {
                return Err(unsupported("Widget does not expose Component"));
            }
            (node, COMPONENT, "GrabFocus", vec![])
        }
        "set-text" => {
            if !has(&node.interfaces(b)?, "EditableText") {
                return Err(unsupported("Widget does not expose EditableText"));
            }
            (
                node,
                EDIT,
                "SetTextContents",
                vec![V::Str(o.value.clone().unwrap())],
            )
        }
        "select" => {
            let mut selected = None;
            walk(b, &node, None, Traversal::Live, |b, v| {
                let [.., parent, item] = v.trail else {
                    return Ok(());
                };
                if Some(&v.name(b)?) != o.value.as_ref() {
                    return Ok(());
                }
                let role = v.role(b)?;
                let selection = has(&parent.node.interfaces(b)?, "Selection");
                if selection
                    || matches!(role.as_str(), "menu-item" | "list-item" | "radio-menu-item")
                {
                    let select_child =
                        selection && !matches!(role.as_str(), "menu-item" | "radio-menu-item");
                    if selected
                        .replace((
                            select_child,
                            parent.node.clone(),
                            item.index,
                            item.node.clone(),
                        ))
                        .is_some()
                    {
                        return Err(Failure::ambiguous("selectable entry"));
                    }
                }
                Ok(())
            })?;
            let (select, parent, index, item) =
                selected.ok_or_else(|| Failure::missing("selectable entry"))?;
            if select {
                selected_child = Some((index, item));
                (parent, SELECTION, "SelectChild", vec![V::I32(index)])
            } else {
                let i = activate(b, &item)?;
                (item, ACTION, "DoAction", vec![V::I32(i)])
            }
        }
        _ => unreachable!(),
    };
    recheck()?;
    if let Some((index, expected)) = selected_child
        && target.child(b, index)? != expected
    {
        return Err(Failure::new("stale-target", "Selectable child changed"));
    }
    match target.call(b, iface, method, &args)? {
        V::Bool(true) => Ok("true".into()),
        V::Bool(false) => Err(Failure::new(
            "action-failed",
            "The application declined the action",
        )),
        _ => Err(malformed().into()),
    }
}
pub fn request(
    b: &mut Bus,
    target: &(u32, String),
    o: &Options,
    use_cache: bool,
    mapper: &Mapper<'_>,
    verify_target: &impl Fn() -> Res<()>,
    recheck: &mut impl FnMut() -> Res<()>,
) -> Res<String> {
    let mut window = super::atspi::window(b, target.0, &target.1)?;
    let mut run = |b: &mut Bus, window: &Node, traversal: Traversal| {
        let depth = o.depth.map(|d| d as usize);
        let mut scope = if o.within_role.is_some() || o.within_name.is_some() {
            lookup(
                b,
                window,
                o.within_role.as_deref(),
                o.within_name.as_deref(),
                "scope",
                depth,
                traversal,
                verify_target,
            )?
        } else {
            Selection {
                node: window.clone(),
                path: Vec::new(),
            }
        };
        if o.op == "tree" {
            const MAX_BOUNDS_ROWS: usize = 256;
            let mut result = String::from("[");
            let mut emitted = 0usize;
            let mut capped_bounds = false;
            let walk_res = walk(b, &scope.node, depth.or(Some(6)), traversal, |b, v| {
                // Skip only the row. The walk still descends, so widgets in
                // plain containers appear with their original depth.
                if o.interactive && !v.operable(b)? {
                    return Ok(());
                }
                let role = v.role(b)?;
                if o.interactive && !v.accepts_input(b, &role)? {
                    return Ok(());
                }
                if o.bounds && emitted >= MAX_BOUNDS_ROWS {
                    capped_bounds = true;
                    return Err(Failure::too_large());
                }
                let row = if o.bounds {
                    let (focused, editable) = v.focused_and_editable(b)?;
                    let node_name = v.name(b)?;
                    let label_json = resolved_label_if_unnamed(b, v, &role, &node_name)
                        .ok()
                        .flatten()
                        .map(|lbl| format!(r#", "label": {}"#, quote(&lbl)))
                        .unwrap_or_default();
                    let rect = bounds(b, &v.step().node, window)?;
                    let (rect_json, source_json) = match rect {
                        Some(r @ Bounds::Window(_)) => (r.json(), "\"window\""),
                        Some(r @ Bounds::ScreenFallback(_)) => (r.json(), "\"screen\""),
                        None => ("null".into(), "null"),
                    };
                    format!(
                        r#"{{"depth": {}, "role": {}, "name": {}{label_json}, "focused": {focused}, "editable": {editable}, "bounds": {rect_json}, "bounds_source": {source_json}}}"#,
                        v.trail.len() - 1,
                        quote(&role),
                        quote(&node_name)
                    )
                } else {
                    format!(
                        r#"{{"depth": {}, "role": {}, "name": {}}}"#,
                        v.trail.len() - 1,
                        quote(&role),
                        quote(&v.name(b)?)
                    )
                };
                if result.len() + row.len() + 3 > MAX_BODY {
                    return Err(Failure::too_large());
                }
                if result.len() > 1 {
                    result.push_str(", ");
                }
                result.push_str(&row);
                emitted += 1;
                Ok(())
            });
            match walk_res {
                Ok(()) => {}
                Err(_) if capped_bounds => {}
                Err(e) => return Err(e),
            }
            verify_target()?;
            result.push(']');
            return Ok(result);
        }
        let Selection { node, path } = lookup(
            b,
            &scope.node,
            o.role.as_deref(),
            o.name.as_deref(),
            "widget",
            depth,
            traversal,
            verify_target,
        )?;
        if !o.read_only() {
            // Revalidate live widget role and name/labelled-by identity before
            // dispatching mutation so a recycled or relabelled node cannot be mutated.
            if let Some(wanted_role) = o.role.as_deref()
                && node.role(b)? != wanted_role
            {
                return Err(Failure::missing("widget"));
            }
            if let Some(wanted_name) = o.name.as_deref() {
                let live_name = node.name(b)?;
                if live_name != wanted_name {
                    let live_role = node.role(b)?;
                    if !live_name.is_empty()
                        || !LABELLED_ROLES.contains(&live_role.as_str())
                        || node.labelled_by(b)?.as_deref() != Some(wanted_name)
                    {
                        return Err(Failure::missing("widget"));
                    }
                }
            }
            return mutate(b, node, o, recheck);
        }
        let desc = format!(
            r#""role": {}, "name": {}"#,
            quote(&node.role(b)?),
            quote(&node.name(b)?)
        );
        if o.op == "inspect" {
            inspect(b, &node, &desc)
        } else {
            let rect = bounds(b, &node, window)?;
            let relative = rect.map_or_else(|| "null".into(), Bounds::json);
            let mapping = if o.op == "locate" {
                scope.path.extend(path);
                let result = mapper.locate(b, &node, window, rect, &scope.path, &target.1)?;
                recheck()?;
                format!(r#", "mapping": {result}"#)
            } else {
                String::new()
            };
            Ok(format!(r#"{{{desc}, "bounds": {relative}{mapping}}}"#))
        }
    };
    // A cached tree can omit a new sibling, and --bounds needs live
    // component extents paired with live labels/roles.
    let use_cache = use_cache && o.read_only() && o.op != "locate" && !o.bounds;
    if use_cache && o.depth.is_some_and(|d| d > 0) {
        let result = run(b, &window, Traversal::Probe);
        if !matches!(&result, Err(e) if e.code == "load-cache") {
            return result;
        }
    }
    let snapshot = if use_cache && o.depth != Some(0) {
        match Snapshot::load(b, &window.bus, target.0) {
            Ok(snapshot) => snapshot,
            Err(_) => {
                // A timeout can leave half a frame on this socket. Reconnect
                // and resolve the window again before doing the live walk.
                *b = Bus::atspi(b.deadline)?;
                window = super::atspi::window(b, target.0, &target.1)?;
                None
            }
        }
    } else {
        None
    };
    let result = run(
        b,
        &window,
        snapshot.as_ref().map_or(Traversal::Live, Traversal::Cached),
    );
    if snapshot.is_some()
        && matches!(&result,Err(e) if matches!(e.code,"ambiguous"|"not-found"|"stale-snapshot"))
    {
        run(b, &window, Traversal::Live)
    } else {
        result
    }
}
