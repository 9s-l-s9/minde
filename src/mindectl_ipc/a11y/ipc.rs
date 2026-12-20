// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Failure, Res};
use crate::{sexp::Datum, transport};
use std::path::Path;
use std::time::Instant;

pub(super) fn reply(path: &Path, expr: &str, end: Instant) -> Res<Datum> {
    let path = path
        .canonicalize()
        .map_err(|e| Failure::transport(e.to_string()))?;
    let remaining = super::dbus::remaining(end)?.as_millis();
    let r = transport::request_until(
        &path,
        expr,
        transport::now_ms() + remaining.min(2000) as i64,
    );
    if r.raw
        .as_ref()
        .is_some_and(|b| b.trim_ascii_start().starts_with(b"(error "))
    {
        return Err(unknown());
    }
    match r.verdict {
        transport::Verdict::Reply(Datum::List(mut fields, None))
            if fields.len() == 2 && fields[0].is_sym("ok") =>
        {
            Ok(fields.remove(1))
        }
        transport::Verdict::Error(e) if remaining <= 2000 && e.code == "timeout" => Err(
            Failure::new("timeout", "AT-SPI request exceeded its time limit"),
        ),
        transport::Verdict::Error(e) => Err(Failure::transport(e.message)),
        _ => Err(Failure::transport("invalid compositor reply")),
    }
}
fn unknown() -> Failure {
    Failure::new(
        "unknown-window",
        "cannot resolve window identity (unknown window, PID unavailable, or incompatible compositor)",
    )
}
fn locked() -> Failure {
    Failure::new("locked", "session is locked")
}
pub fn lock(path: &Path, end: Instant) -> Res<()> {
    match reply(path, "(wm-session-locked?)", end) {
        Ok(Datum::Bool(false)) => Ok(()),
        Ok(Datum::Bool(true)) => Err(locked()),
        Err(e) if matches!(e.code, "transport" | "timeout") => Err(e),
        _ => Err(Failure::transport("invalid lock reply from compositor")),
    }
}
pub fn identity(path: &Path, id: &str, end: Instant) -> Res<(u32, String)> {
    let expr = format!(
        "(if (wm-session-locked?) 'locked (let ((title (wm-window-title {id})) (pid (wm-window-pid {id}))) (and title pid (list pid (map char->integer (string->list (car title)))))))"
    );
    let invalid = || Failure::transport("invalid window identity reply from compositor");
    match reply(path, &expr, end)? {
        d if d.is_sym("locked") => Err(locked()),
        Datum::Bool(false) => Err(unknown()),
        Datum::List(fields, None) => {
            let [Datum::Int(pid), title] = fields.as_slice() else {
                return Err(invalid());
            };
            let pid: u32 = pid.parse().map_err(|_| invalid())?;
            if pid == 0 {
                return Err(unknown());
            }
            let s = match title {
                Datum::Str(s) => s.clone(),
                Datum::List(points, None) => points
                    .iter()
                    .map(|p| {
                        let Datum::Int(n) = p else {
                            return Err(invalid());
                        };
                        n.parse().ok().and_then(char::from_u32).ok_or_else(invalid)
                    })
                    .collect::<Res<String>>()?,
                _ => return Err(invalid()),
            };
            Ok((pid, s))
        }
        _ => Err(invalid()),
    }
}
