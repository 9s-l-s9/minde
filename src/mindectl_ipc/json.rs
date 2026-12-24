// SPDX-License-Identifier: GPL-3.0-or-later

//! Port of `scheme/minde/control-json.scm`.

use std::borrow::Cow;
use std::fmt::Write as _;

use super::sexp::{self, Datum};

/// Guile raised an exception while projecting (for example `cadr` of a
/// non-list); the caller reports it as the Scheme client would.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectionError;

type Res = Result<(), ProjectionError>;

/// `(control-json value kind)`; KIND is the symbol name, such as `"desktop"`,
/// `"action"`, `"raw"` or `"ipc-error"`.
pub fn control_json(value: &Datum, kind: &str) -> Result<String, ProjectionError> {
    let mut out = String::new();
    let value = V::D(value);
    match kind {
        "raw" | "help" => raw_scheme_json(value, &mut out),
        "search" => record_array(value, "summary", &mut out),
        "ipc-error" => ipc_error(value, &mut out),
        _ => record(value, kind, &mut out),
    }?;
    Ok(out)
}

/// A datum, or the suffix of a list: `(cdr entry)` of `(key a b)` is a list
/// that is not stored anywhere, so it is viewed rather than cloned.
#[derive(Clone, Copy)]
enum V<'a> {
    D(&'a Datum),
    /// `items` followed by `tail`; kept non-empty unless it is `()`.
    Rest(&'a [Datum], Option<&'a Datum>),
}

impl<'a> V<'a> {
    fn rest(items: &'a [Datum], tail: Option<&'a Datum>) -> V<'a> {
        match (items.is_empty(), tail) {
            (true, Some(tail)) => V::D(tail),
            _ => V::Rest(items, tail),
        }
    }

    /// `(car v)` and `(cdr v)`.
    fn pair(self) -> Option<(V<'a>, V<'a>)> {
        let (items, tail) = match self {
            V::D(Datum::List(items, tail)) => (items.as_slice(), tail.as_deref()),
            V::Rest(items, tail) => (items, tail),
            V::D(_) => return None,
        };
        let (first, rest) = items.split_first()?;
        Some((V::D(first), V::rest(rest, tail)))
    }

    /// The elements iff `(list? v)`.
    fn proper(self) -> Option<&'a [Datum]> {
        match self {
            V::D(Datum::List(items, None)) => Some(items),
            V::Rest(items, None) => Some(items),
            _ => None,
        }
    }

    fn is_false(self) -> bool {
        matches!(self, V::D(Datum::Bool(false)))
    }

    fn is_sym(self, name: &str) -> bool {
        matches!(self, V::D(d) if d.is_sym(name))
    }

    fn datum(self) -> Cow<'a, Datum> {
        match self {
            V::D(datum) => Cow::Borrowed(datum),
            V::Rest(items, tail) => Cow::Owned(Datum::List(
                items.to_vec(),
                tail.map(|tail| Box::new(tail.clone())),
            )),
        }
    }
}

#[derive(Clone, Copy)]
enum Proj<'k> {
    Record(&'k str),
    Scalar,
    Raw,
    Type,
}

fn json_string(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // The `(zero? start)` shortcut in the Scheme writer displays the
            // string whole only when nothing needed escaping, so it is a
            // plain pass-through here.
            '\0'..='\x1f' => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
}

fn array(values: V, proj: Proj, out: &mut String) -> Res {
    out.push('[');
    if let V::D(Datum::Vector(items)) = values {
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            project(V::D(item), proj, out)?;
        }
    } else {
        // `for-each` raises on a non-list and on an improper list.
        let items = values.proper().ok_or(ProjectionError)?;
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            project(V::D(item), proj, out)?;
        }
    }
    out.push(']');
    Ok(())
}

fn project(value: V, proj: Proj, out: &mut String) -> Res {
    match proj {
        Proj::Record(kind) => record(value, kind, out),
        Proj::Scalar => scalar(value, out),
        Proj::Raw => raw_scheme_json(value, out),
        Proj::Type => {
            if value.proper().is_some() {
                array(value, Proj::Type, out)
            } else {
                scalar(value, out)
            }
        }
    }
}

fn record_array(values: V, kind: &str, out: &mut String) -> Res {
    array(values, Proj::Record(kind), out)
}

fn raw_json_value(value: V, out: &mut String) {
    if let V::D(Datum::Str(text)) = value {
        json_string(text, out);
    } else {
        out.push_str("{\"$scheme\":");
        json_string(&sexp::to_written(&value.datum()), out);
        out.push('}');
    }
}

/// `write-raw-scheme-json` and `raw-scheme-json` print the same bytes.
fn raw_scheme_json(value: V, out: &mut String) -> Res {
    match value {
        V::D(Datum::Int(digits)) => out.push_str(digits),
        V::D(Datum::Bool(flag)) => out.push_str(if *flag { "true" } else { "false" }),
        V::D(Datum::Float(number)) if number.is_finite() => {
            sexp::write(&Datum::Float(*number), out);
        }
        _ => raw_json_value(value, out),
    }
    Ok(())
}

fn scalar(value: V, out: &mut String) -> Res {
    match value {
        V::D(Datum::Sym(name)) if name == "null" => out.push_str("null"),
        V::D(Datum::Sym(name)) => json_string(name, out),
        _ => return raw_scheme_json(value, out),
    }
    Ok(())
}

fn action_alist_entries<'a>(value: V<'a>) -> Option<Vec<(&'a str, V<'a>)>> {
    let items = value.proper()?;
    if items.is_empty() {
        return None;
    }
    let mut seen = std::collections::HashSet::with_capacity(items.len());
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let (key, val) = V::D(item).pair()?;
        let V::D(Datum::Sym(name)) = key else {
            return None;
        };
        if name == "$scheme" || !seen.insert(name.as_str()) {
            return None;
        }
        entries.push((name.as_str(), val));
    }
    Some(entries)
}

fn action_alist_or_raw(value: V, out: &mut String) -> Res {
    let Some(entries) = action_alist_entries(value) else {
        return raw_scheme_json(value, out);
    };
    out.push_str("{\"$scheme\":");
    json_string(&sexp::to_written(&value.datum()), out);
    for (key, val) in entries {
        out.push(',');
        json_string(key, out);
        out.push(':');
        if matches!(val, V::D(Datum::Vector(_))) {
            array(val, Proj::Scalar, out)?;
        } else {
            scalar(val, out)?;
        }
    }
    out.push('}');
    Ok(())
}

fn record(value: V, kind: &str, out: &mut String) -> Res {
    if value.is_false() {
        out.push_str("false");
        return Ok(());
    }
    out.push('{');
    let entries = value.proper().ok_or(ProjectionError)?;
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        let (key, rest) = V::D(entry).pair().ok_or(ProjectionError)?;
        let V::D(Datum::Sym(key)) = key else {
            return Err(ProjectionError);
        };
        json_string(key, out);
        out.push(':');
        field(kind, key, rest, out)?;
    }
    out.push('}');
    Ok(())
}

/// The nth element of a possibly improper list, as `list-ref` finds it.
fn nth(value: V, index: usize) -> Result<V, ProjectionError> {
    let mut current = value;
    for _ in 0..index {
        current = current.pair().ok_or(ProjectionError)?.1;
    }
    Ok(current.pair().ok_or(ProjectionError)?.0)
}

fn ipc_error(value: V, out: &mut String) -> Res {
    // `(length value)` raises on anything but a proper list.
    let items = value.proper().ok_or(ProjectionError)?;
    out.push_str("{\"error\":{\"code\":");
    scalar(nth(value, 1)?, out)?;
    out.push_str(",\"arguments\":");
    raw_scheme_json(nth(value, 2)?, out)?;
    out.push_str(",\"message\":");
    let V::D(Datum::Str(message)) = nth(value, 3)? else {
        return Err(ProjectionError);
    };
    json_string(message, out);
    out.push_str(",\"metadata\":");
    if items.len() > 5 {
        record(nth(value, 5)?, "metadata", out)?;
    } else {
        out.push_str("{}");
    }
    out.push_str("}}");
    Ok(())
}

fn field(kind: &str, key: &str, value: V, out: &mut String) -> Res {
    let record_list = |sub: &str, out: &mut String| record_array(value, sub, out);
    match (kind, key) {
        ("desktop", "groups") => record_list("group", out),
        ("desktop", "windows") => record_list("window", out),
        ("desktop", "outputs") => record_list("output", out),
        ("group", "frames") => record_list("frame", out),
        ("group", "trees") => record_list("tree", out),
        ("desktop", "layout-definitions") => record_list("layout-definition", out),
        ("window", "locations") => record_list("location", out),
        ("windows", "windows") => record_list("window", out),
        ("capabilities", "actions" | "tools") => record_list("summary", out),
        ("description", "parameters") => {
            if value.is_false() {
                out.push_str("false");
                Ok(())
            } else {
                record_list("parameter", out)
            }
        }
        ("parameter", "type") => project(value, Proj::Type, out),
        ("parameter", "enum") => array(value, Proj::Raw, out),
        ("parameter", "default") => raw_scheme_json(value, out),
        ("description", "examples" | "preconditions" | "result-schema") => {
            raw_scheme_json(value, out)
        }
        ("events", "events") => record_list("event", out),
        ("event", "arguments") => array(value, Proj::Raw, out),
        ("action", "error") => record(value, "action-error", out),
        ("action", "value") => {
            if value.is_sym("null") {
                out.push_str("null");
                Ok(())
            } else {
                action_alist_or_raw(value, out)
            }
        }
        ("action-error", "details") => action_alist_or_raw(value, out),
        (
            _,
            "geometry"
            | "float-geometry"
            | "layouts"
            | "schema-types"
            | "schema-constructors"
            | "effects"
            | "arguments",
        ) => {
            if matches!(value, V::D(Datum::Vector(_))) || value.proper().is_some() {
                array(value, Proj::Scalar, out)
            } else {
                scalar(value, out)
            }
        }
        ("frame", "windows") => array(value, Proj::Scalar, out),
        _ => scalar(value, out),
    }
}
