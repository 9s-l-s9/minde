// SPDX-License-Identifier: GPL-3.0-or-later
//! One explicit, interruptible helper operation. Independent synthetic input
//! has its own sequence and must survive cancellation of this one.

use super::*;

pub(super) struct Takeover {
    indicator: i64,
    target: u64,
    sequence: Option<u64>,
    moved: bool,
}

impl MindeState {
    fn control_focus(&self, id: u64) -> bool {
        let Some(window) = self.windows.get(&id) else {
            return false;
        };
        let Some(surface) = window.wl_surface() else {
            return false;
        };
        !self.locked
            && self.window_geometry(id).is_some()
            && self.focused_window.as_ref() == Some(window)
            && self.keyboard_focus().as_ref() == Some(surface.as_ref())
            && self.seat.get_keyboard().is_some_and(|k| !k.is_grabbed())
    }

    // Recheck at dispatch. Another producer may have acquired the seat
    // while the first frame with the indicator was being submitted.
    fn takeover_seat_free(&self) -> bool {
        self.synthetic_timer.is_none()
            && self.synthetic_actions.is_empty()
            && self.synthetic_keys.is_empty()
            && !self.pointer_buttons.any_pressed()
            && self
                .seat
                .get_keyboard()
                .is_some_and(|k| k.pressed_keys().is_empty())
    }

    pub(crate) fn begin_takeover(&mut self, indicator: i64, target: u64) -> bool {
        self.prune_hints();
        self.check_takeover();
        if self.takeover.is_some()
            || !self.guidance.contains(indicator)
            || !self.control_focus(target)
            || !self.takeover_seat_free()
        {
            return false;
        }
        self.takeover = Some(Takeover {
            indicator,
            target,
            sequence: None,
            moved: false,
        });
        true
    }

    pub(crate) fn interrupt_takeover(&mut self) {
        let Some(run) = self.takeover.take() else {
            return;
        };
        self.dismiss_hints(run.indicator);
        // Lock handling clears grabs and focus before balancing all sources.
        if self.locked {
            return;
        }
        if let Some(seq) = run.sequence {
            self.synthetic_actions.retain(|step| step.sequence != seq);
            if self.synthetic_actions.is_empty()
                && self.pending_unicode.is_none()
                && let Some(timer) = self.synthetic_timer.take()
            {
                self.handle.remove(timer);
            }
            self.release_synthetic_keys(Some(seq));
            self.release_pointer_buttons(|owner| *owner == PointerButtonSource::Synthetic(seq));
        }
    }

    pub(crate) fn check_takeover(&mut self) {
        if let Some(run) = &self.takeover
            && (!self.guidance.contains(run.indicator)
                || !self.control_focus(run.target)
                || (run.sequence.is_none() && !run.moved && !self.takeover_seat_free()))
        {
            self.interrupt_takeover();
        }
    }

    pub(crate) fn takeover_status(&mut self, handle: i64) -> &'static str {
        self.prune_hints();
        self.check_takeover();
        let Some(run) = self.takeover.as_ref().filter(|r| r.indicator == handle) else {
            return "stopped";
        };
        if let Some(seq) = run.sequence {
            if self.synthetic_actions.iter().any(|a| a.sequence == seq) {
                "running"
            } else {
                "done"
            }
        } else if run.moved {
            "done"
        } else if self.guidance.shown(handle) {
            "ready"
        } else {
            "waiting"
        }
    }

    pub(crate) fn takeover_type(&mut self, handle: i64, text: &str) -> bool {
        if self.takeover_status(handle) != "ready"
            || text.is_empty()
            || text.chars().count() > 64
            || text.chars().any(char::is_control)
        {
            return false;
        }
        // Preflight the entire string. This path requires keys in the active
        // layout and never changes the clipboard or the client's keymap.
        let Some(actions) = self.string_actions(text, 160) else {
            return false;
        };
        if actions
            .iter()
            .any(|(a, _)| !matches!(a, SyntheticAction::Key { .. }))
        {
            return false;
        }
        self.takeover.as_mut().unwrap().sequence =
            Some(self.next_synthetic_sequence.wrapping_add(1));
        self.enqueue_synthetic(actions, true);
        true
    }

    pub(crate) fn takeover_move(&mut self, handle: i64, epoch: u64, x: i32, y: i32) -> bool {
        let position = Point::from((f64::from(x), f64::from(y)));
        if self.takeover_status(handle) != "ready"
            || epoch != crate::automation_observe::geometry_revision()
            || self.window_at(position) != self.takeover.as_ref().map(|t| t.target)
            || self.seat.get_pointer().is_none_or(|p| p.is_grabbed())
        {
            return false;
        }
        self.takeover.as_mut().unwrap().moved = true;
        self.warp_pointer(position);
        true
    }
}
