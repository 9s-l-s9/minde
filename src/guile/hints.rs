// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::guidance::{MAX_MARKS, Request};

pub(super) unsafe extern "C" fn wm_begin_takeover(handle: Scm, id: Scm) -> Scm {
    let (Some(handle), Some(id)) = (to_i64(handle), to_id(id)) else {
        return ffi::SCM_BOOL_F;
    };
    from_bool(with_state(|s| s.begin_takeover(handle, id)).unwrap_or(false))
}

pub(super) unsafe extern "C" fn wm_takeover_status(handle: Scm) -> Scm {
    let status = to_i64(handle)
        .and_then(|handle| with_state(|s| s.takeover_status(handle)))
        .unwrap_or("stopped");
    from_symbol(status)
}

pub(super) unsafe extern "C" fn wm_takeover_type(handle: Scm, text: Scm) -> Scm {
    let (Some(handle), Some(text)) = (to_i64(handle), to_string_lossy(text)) else {
        return ffi::SCM_BOOL_F;
    };
    from_bool(with_state(|s| s.takeover_type(handle, &text)).unwrap_or(false))
}

pub(super) unsafe extern "C" fn wm_takeover_move(handle: Scm, epoch: Scm, x: Scm, y: Scm) -> Scm {
    let (Some(handle), Some(epoch), Some(x), Some(y)) =
        (to_i64(handle), to_id(epoch), to_i32(x), to_i32(y))
    else {
        return ffi::SCM_BOOL_F;
    };
    from_bool(with_state(|s| s.takeover_move(handle, epoch, x, y)).unwrap_or(false))
}

pub(super) unsafe extern "C" fn wm_map_surface_rect(
    id: Scm,
    x: Scm,
    y: Scm,
    w: Scm,
    h: Scm,
    sw: Scm,
    sh: Scm,
) -> Scm {
    let (Some(id), Some(rect), Some(sw), Some(sh)) = (
        to_id(id),
        geometry_args([x, y, w, h]),
        to_i32(sw),
        to_i32(sh),
    ) else {
        return ffi::SCM_BOOL_F;
    };
    let Some(rect) = with_state(|s| s.map_surface_rect(id, rect, [sw, sh])).flatten() else {
        return ffi::SCM_BOOL_F;
    };
    let [x, y, w, h] = rect.map(|n| from_i64(i64::from(n)));
    scm_list(&[
        from_i64(crate::automation_observe::geometry_revision() as i64),
        x,
        y,
        w,
        h,
    ])
}

/// Bound both spines, including cyclic or improper lists from Scheme.
fn pop(pair: &mut Scm) -> Option<Scm> {
    if !to_bool(unsafe { ffi::scm_pair_p(*pair) }) {
        return None;
    }
    let car = unsafe { ffi::scm_car(*pair) };
    *pair = unsafe { ffi::scm_cdr(*pair) };
    Some(car)
}

fn parse(mut items: Scm) -> Option<Vec<Request>> {
    let mut requests = Vec::new();
    while !to_bool(unsafe { ffi::scm_null_p(items) }) {
        if requests.len() == MAX_MARKS {
            return None;
        }
        let mut row = pop(&mut items)?;
        let target = pop(&mut row)?;
        let window = if target == ffi::SCM_BOOL_F {
            None
        } else {
            Some(to_id(target)?)
        };
        let [x, y, w, h] = geometry_args([
            pop(&mut row)?,
            pop(&mut row)?,
            pop(&mut row)?,
            pop(&mut row)?,
        ])?;
        let label = to_string_lossy(pop(&mut row)?)?;
        if !to_bool(unsafe { ffi::scm_null_p(row) }) {
            return None;
        }
        requests.push(Request {
            window,
            rect: smithay::utils::Rectangle::new((x, y).into(), (w, h).into()),
            label,
        });
    }
    Some(requests)
}

pub(super) unsafe extern "C" fn wm_show_hints(rows: Scm, ttl: Scm, old: Scm) -> Scm {
    let Some(rows) = parse(rows) else {
        return from_bool(false);
    };
    let Some(ms) = to_id(ttl) else {
        return from_bool(false);
    };
    let replace = if old == ffi::SCM_UNDEFINED || old == ffi::SCM_BOOL_F {
        None
    } else if let Some(id) = to_i64(old) {
        Some(id)
    } else {
        return from_bool(false);
    };
    with_state(|state| state.show_hints(rows, ms, replace))
        .flatten()
        .map(from_i64)
        .unwrap_or(ffi::SCM_BOOL_F)
}

pub(super) unsafe extern "C" fn wm_dismiss_hints(id: Scm) -> Scm {
    from_bool(
        to_i64(id)
            .and_then(|id| with_state(|state| state.dismiss_hints(id)))
            .unwrap_or(false),
    )
}

pub(super) unsafe extern "C" fn wm_hints_active(id: Scm) -> Scm {
    hint_status(id, false)
}

pub(super) unsafe extern "C" fn wm_hints_shown(id: Scm) -> Scm {
    hint_status(id, true)
}

fn hint_status(id: Scm, presented: bool) -> Scm {
    from_bool(
        to_i64(id)
            .and_then(|id| {
                with_state(|state| {
                    state.prune_hints();
                    if presented {
                        state.guidance.shown(id)
                    } else {
                        state.guidance.contains(id)
                    }
                })
            })
            .unwrap_or(false),
    )
}
