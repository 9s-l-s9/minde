// SPDX-License-Identifier: GPL-3.0-or-later

//! Short-lived batches of hints, independent of frame labels and echo.
//! Only the compositor thread can resolve a live input target.

use crate::{MindeState, render::hints::Drawing, state::SurfaceOwner};
use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    output::Output,
    reexports::calloop::{
        RegistrationToken,
        timer::{TimeoutAction, Timer},
    },
    utils::{Logical, Point, Rectangle},
};
use std::{cell::Cell, time::Duration};

pub(crate) const MAX_MARKS: usize = 32;
type Rect = Rectangle<i32, Logical>;

pub(crate) struct Request {
    pub window: Option<u64>,
    pub rect: Rect,
    pub label: String,
}

struct Mark {
    window: Option<u64>,
    output: Output,
    bounds: Rect,
    scale: f64,
    drawing: Drawing,
    presented: Cell<bool>,
}

struct Batch {
    id: i64,
    timer: RegistrationToken,
    marks: Vec<Mark>,
}

#[derive(Default)]
pub(crate) struct Guidance {
    next: i64,
    batches: Vec<Batch>,
}

impl Guidance {
    pub fn drawings<'a>(&'a self, output: &'a Output) -> impl Iterator<Item = &'a Drawing> + Clone {
        self.batches
            .iter()
            .rev()
            .flat_map(|b| &b.marks)
            .filter(move |mark| &mark.output == output)
            .map(|mark| &mark.drawing)
    }

    pub fn contains(&self, id: i64) -> bool {
        self.batches.iter().any(|b| b.id == id)
    }

    /// Record exactly which generations made it into a submitted frame. A
    /// late page flip must not acknowledge a replacement still being drawn.
    pub fn pending_frame(&self, output: &Output) -> Vec<i64> {
        self.batches
            .iter()
            .filter_map(|batch| {
                let mut pending = false;
                for mark in batch.marks.iter().filter(|m| &m.output == output) {
                    if !mark.drawing.complete.get() {
                        return None;
                    }
                    pending |= !mark.presented.get();
                }
                pending.then_some(batch.id)
            })
            .collect()
    }

    pub fn presented(&self, output: &Output, ids: &[i64]) {
        for batch in self.batches.iter().filter(|b| ids.contains(&b.id)) {
            for mark in batch.marks.iter().filter(|m| &m.output == output) {
                mark.presented.set(true);
            }
        }
    }

    pub fn shown(&self, id: i64) -> bool {
        self.batches
            .iter()
            .any(|b| b.id == id && b.marks.iter().all(|m| m.presented.get()))
    }

    fn remove(&mut self, id: i64) -> Option<RegistrationToken> {
        let index = self.batches.iter().position(|b| b.id == id)?;
        Some(self.batches.remove(index).timer)
    }
}

fn target_samples(rect: Rect) -> impl Iterator<Item = Point<f64, Logical>> {
    let (w, h) = (rect.size.w, rect.size.h);
    // Use the same centre as the widget client, including even dimensions.
    [
        (w / 2, h / 2),
        (0, 0),
        (0, h - 1),
        (w - 1, 0),
        (w - 1, h - 1),
    ]
    .into_iter()
    .map(move |offset| (rect.loc + Point::from(offset)).to_f64())
}

impl MindeState {
    pub(crate) fn window_at(&self, point: Point<f64, Logical>) -> Option<u64> {
        if self.locked
            || !self.space.outputs().any(|out| {
                self.space
                    .output_geometry(out)
                    .is_some_and(|geo| geo.to_f64().contains(point))
            })
        {
            return None;
        }
        let SurfaceOwner::Window(window) = self.surface_hit(point)?.owner else {
            return None;
        };
        self.id_for_window(&window)
    }

    fn hint_target(&self, id: u64, rect: Rect) -> bool {
        let Some([x, y, w, h]) = self.window_geometry(id) else {
            return false;
        };
        let window = Rect::new((x, y).into(), (w, h).into());
        // The arrow can point to any corner. A floating client covering just
        // that edge must invalidate the step even when the centre is clear.
        window.contains_rect(rect) && target_samples(rect).all(|p| self.window_at(p) == Some(id))
    }

    /// WINDOW coordinates in a verified GTK3 frame refer to the committed
    /// root surface. Space instead positions the inset xdg window geometry.
    pub(crate) fn map_surface_rect(
        &self,
        id: u64,
        [x, y, w, h]: [i32; 4],
        [sw, sh]: [i32; 2],
    ) -> Option<[i32; 4]> {
        let window = self.windows.get(&id)?;
        let root = window.toplevel()?.wl_surface();
        let size = with_renderer_surface_state(root, |s| s.surface_size())??;
        if [size.w, size.h] != [sw, sh]
            || x < 0
            || y < 0
            || w < 1
            || h < 1
            || x.checked_add(w)? > sw
            || y.checked_add(h)? > sh
        {
            return None;
        }
        let at = self.space.element_location(window)?;
        let inset = window.geometry().loc;
        let x = at.x.checked_sub(inset.x)?.checked_add(x)?;
        let y = at.y.checked_sub(inset.y)?.checked_add(y)?;
        x.checked_add(w)?;
        y.checked_add(h)?;
        let rect = Rect::new((x, y).into(), (w, h).into());
        // A popup can have the same owning window but a distinct origin.
        (self.hint_target(id, rect)
            && target_samples(rect)
                .all(|p| self.surface_hit(p).is_some_and(|s| s.target.0 == *root))
            && self.space.outputs().any(|out| {
                self.capture_output_available(out)
                    && self
                        .space
                        .output_geometry(out)
                        .is_some_and(|g| g.contains_rect(rect))
            }))
        .then_some([x, y, w, h])
    }

    fn make_mark(&self, request: Request) -> Option<Mark> {
        let Request {
            window,
            rect,
            label,
        } = request;
        if rect.size.w < 3
            || rect.size.h < 3
            || label.trim().is_empty()
            || label.len() > 256
            || label.chars().any(char::is_control)
            || window.is_some_and(|id| !self.hint_target(id, rect))
        {
            return None;
        }
        let (output, bounds) = self.space.outputs().find_map(|output| {
            let bounds = self.space.output_geometry(output)?;
            (bounds.contains_rect(rect) && self.capture_output_available(output))
                .then_some((output, bounds))
        })?;
        Some(Mark {
            window,
            output: output.clone(),
            bounds,
            scale: output.current_scale().fractional_scale(),
            drawing: Drawing::new(rect, &label, window.is_some()),
            presented: Cell::new(false),
        })
    }

    pub(crate) fn show_hints(
        &mut self,
        requests: Vec<Request>,
        ms: u64,
        replace: Option<i64>,
    ) -> Option<i64> {
        self.prune_hints();
        if self.locked
            || requests.is_empty()
            || !(1..=60_000).contains(&ms)
            || replace.is_some_and(|old| !self.guidance.contains(old))
        {
            return None;
        }
        let existing: usize = self
            .guidance
            .batches
            .iter()
            .filter(|b| Some(b.id) != replace)
            .map(|b| b.marks.len())
            .sum();
        if existing + requests.len() > MAX_MARKS {
            return None;
        }
        let marks = requests
            .into_iter()
            .map(|r| self.make_mark(r))
            .collect::<Option<Vec<_>>>()?;
        let id = self.guidance.next.checked_add(1)?;
        let timer = self
            .handle
            .insert_source(
                Timer::from_duration(Duration::from_millis(ms)),
                move |_, _, state| {
                    if state.guidance.remove(id).is_some() {
                        state.check_takeover();
                        state.schedule_redraw();
                    }
                    TimeoutAction::Drop
                },
            )
            .ok()?;
        // Do not touch the previous batch until the replacement is complete.
        if let Some(old) = replace.and_then(|old| self.guidance.remove(old)) {
            self.handle.remove(old);
        }
        self.guidance.next = id;
        self.guidance.batches.push(Batch { id, timer, marks });
        self.check_takeover();
        self.schedule_redraw();
        Some(id)
    }

    pub(crate) fn dismiss_hints(&mut self, id: i64) -> bool {
        let Some(timer) = self.guidance.remove(id) else {
            return false;
        };
        self.handle.remove(timer);
        self.check_takeover();
        self.schedule_redraw();
        true
    }

    /// Drop an entire step when any of its targets has changed. Check on
    /// geometry publication too, to catch a move and revert between paints.
    pub(crate) fn invalidate_hints(&mut self, window: Option<u64>) {
        self.retain_hints(|_, mark| window.is_some() && window != mark.window);
    }

    pub(crate) fn prune_hints(&mut self) {
        self.retain_hints(|state, mark| {
            state.capture_output_available(&mark.output)
                && state.space.output_geometry(&mark.output) == Some(mark.bounds)
                && mark.output.current_scale().fractional_scale() == mark.scale
                && mark
                    .window
                    .is_none_or(|id| state.hint_target(id, mark.drawing.rect))
        });
    }

    fn retain_hints(&mut self, keep: impl Fn(&Self, &Mark) -> bool) {
        if self.guidance.batches.is_empty() {
            return;
        }
        let mut batches = std::mem::take(&mut self.guidance.batches);
        let before = batches.len();
        batches.retain(|batch| {
            let valid = batch.marks.iter().all(|m| keep(self, m));
            if !valid {
                self.handle.remove(batch.timer);
            }
            valid
        });
        self.guidance.batches = batches;
        if self.guidance.batches.len() != before {
            self.check_takeover();
            self.schedule_redraw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::{
        output::{Mode, PhysicalProperties, Scale, Subpixel},
        reexports::{calloop::EventLoop, wayland_server::Display},
    };

    #[test]
    fn one_batch_routes_marks_to_separate_outputs() {
        if !crate::isolated_test::in_child(
            "guidance::tests::one_batch_routes_marks_to_separate_outputs",
        ) {
            return;
        }
        crate::guile::boot();
        let mut event_loop = EventLoop::try_new().unwrap();
        let mut state = MindeState::new(&mut event_loop, Display::new().unwrap()).unwrap();
        let mut head = |name: &str, x, scale| {
            let output = Output::new(
                name.into(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "test".into(),
                    model: "test".into(),
                    serial_number: name.into(),
                },
            );
            output.change_current_state(
                Some(Mode {
                    size: (1500, 900).into(),
                    refresh: 60000,
                }),
                None,
                Some(Scale::Fractional(scale)),
                Some((x, 0).into()),
            );
            state.space.map_output(&output, (x, 0));
            output
        };
        let left = head("left", -1000, 1.5);
        let right = head("right", 0, 1.);
        let request = |x| Request {
            window: None,
            rect: Rect::new((x, 35).into(), (200, 80).into()),
            label: format!("at {x}"),
        };
        let id = state
            .show_hints(vec![request(-750), request(500)], 10000, None)
            .unwrap();
        for (output, x) in [(&left, -750), (&right, 500)] {
            let mut here = state.guidance.drawings(output);
            assert_eq!(here.next().unwrap().rect, request(x).rect);
            assert!(here.next().is_none());
            assert!(state.guidance.pending_frame(output).is_empty());
            state
                .guidance
                .drawings(output)
                .next()
                .unwrap()
                .complete
                .set(true);
            assert_eq!(state.guidance.pending_frame(output), [id]);
            assert!(!state.guidance.shown(id));
            state.guidance.presented(output, &[id]);
        }
        assert!(state.guidance.shown(id));
        // Spanning the seam cannot silently move an instruction to one side.
        assert_eq!(state.show_hints(vec![request(-20)], 1000, Some(id)), None);
        assert!(state.guidance.contains(id));
        let next = state
            .show_hints(vec![request(-750)], 10000, Some(id))
            .unwrap();
        state.guidance.presented(&left, &[id]);
        assert!(!state.guidance.shown(next));
        state.space.unmap_output(&left);
        state.prune_hints();
        assert!(!state.guidance.contains(next));
    }
}
