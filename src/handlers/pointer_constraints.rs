// SPDX-License-Identifier: MIT

//! `zwp_pointer_constraints_v1` (pointer lock / confinement) and
//! `zwp_relative_pointer_manager_v1` glue.
//!
//! The protocol state and dispatch live in Smithay's
//! `wayland::pointer_constraints` and `wayland::relative_pointer` modules;
//! the globals are registered in [`MindeState::new`] and dispatched
//! through `handlers::dispatch`, which also tracks constraint resource
//! ownership before delegating their requests and destruction. This file
//! supplies Smithay's handler trait plus the input-path integration:
//! activating a constraint when the pointer enters its surface, keeping a
//! locked pointer parked (while still forwarding relative motion so games
//! read deltas), clamping a confined pointer to its region, and warping to
//! the client's cursor-position hint on unlock.
//!
//! No Scheme policy surface: pointer constraints are per-surface client
//! requests activated by pointer focus, not compositor policy, so there is
//! nothing to route through `(minde ...)`.

use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::input::pointer::PointerHandle;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle};
use smithay::wayland::compositor::{
    RectangleKind, RegionAttributes, SurfaceAttributes, with_states,
};
use smithay::wayland::pointer_constraints::{
    PointerConstraint, PointerConstraintsHandler, with_pointer_constraint,
};

use crate::state::MindeState;

mod ownership;
pub(crate) use ownership::ConstraintRecords;

impl PointerConstraintsHandler for MindeState {
    fn new_constraint(&mut self, surface: &WlSurface, _pointer: &PointerHandle<Self>) {
        // Per the protocol the constraint takes effect once the surface has
        // pointer focus; if the pointer is already over it, activate now.
        self.activate_pointer_constraint_if_entered(&Some((
            surface.clone(),
            match self.surface_under(self.pointer_location) {
                Some((s, origin)) if &s == surface => origin,
                _ => return,
            },
        )));
    }

    // Resource dispatch snapshots an active, valid hint before this callback:
    // Smithay has already removed the surface/seat entry when it runs.
    fn remove_constraint(&mut self, _: &WlSurface, _: &PointerHandle<Self>) {}

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        let active = with_pointer_constraint(surface, pointer, |constraint| {
            constraint.is_some_and(|constraint| {
                constraint.is_active() && matches!(&*constraint, PointerConstraint::Locked(_))
            })
        });
        if let Some(record) = self
            .pointer_constraint_records
            .current_mut(surface, pointer)
        {
            record.hint = active.then_some(location);
        }
    }
}

impl MindeState {
    /// Apply any active pointer constraint on the surface currently holding
    /// pointer focus to a proposed new pointer location. Returns the
    /// (possibly clamped) location and whether the pointer is *locked* in
    /// place -- in which case the caller must suppress the absolute motion
    /// but still forward relative motion. `under` supplies a fresh origin
    /// when the hit-test agrees with pointer focus. An occluded focused lock
    /// keeps the origin recorded on activation instead of constraining the
    /// unrelated surface now under the cursor.
    pub fn constrain_pointer(
        &mut self,
        under: Option<&(WlSurface, Point<f64, Logical>)>,
        proposed: Point<f64, Logical>,
    ) -> (Point<f64, Logical>, bool) {
        let Some(pointer) = self.seat.get_pointer() else {
            return (proposed, false);
        };
        let Some(surface) = pointer.current_focus() else {
            return (proposed, false);
        };
        // Check Smithay's live constraint before reading any surface geometry.
        let Some(locked) = with_pointer_constraint(&surface, &pointer, |constraint| {
            let constraint = constraint.filter(|constraint| constraint.is_active())?;
            Some(matches!(&*constraint, PointerConstraint::Locked(_)))
        }) else {
            return (proposed, false);
        };
        let origin = under
            .filter(|(under, _)| under == &surface)
            .map(|(_, origin)| *origin)
            .or_else(|| {
                self.pointer_constraint_records
                    .current(&surface, &pointer)
                    .and_then(|record| record.origin)
            });
        let Some(origin) = origin else {
            return (proposed, false);
        };
        let current = self.pointer_location;
        let local = current - origin;
        // Smithay holds the surface-state lock inside with_pointer_constraint.
        // Collect input geometry separately; a lock only needs a point query.
        let (input_contains_point, input_region) = if locked {
            (surface_input_contains(&surface, local), Vec::new())
        } else {
            (false, surface_input_region(&surface))
        };
        let mut deactivated = false;
        let out = with_pointer_constraint(&surface, &pointer, |constraint| {
            let Some(constraint) = constraint.filter(|constraint| constraint.is_active()) else {
                return (proposed, false);
            };
            if locked {
                if input_contains_point && region_contains(constraint.region(), local) {
                    return (current, true);
                }
            } else {
                let region = constraint_region(input_region, constraint.region());
                if region.iter().any(|r| r.to_f64().contains(local)) {
                    return (
                        confine_motion(local, proposed - origin, &region) + origin,
                        false,
                    );
                }
            }
            // A committed input/constraint region can exclude the parked
            // pointer. Release it instead of retaining an impossible grab.
            constraint.deactivate();
            deactivated = true;
            (proposed, false)
        });
        if deactivated
            && let Some(record) = self
                .pointer_constraint_records
                .current_mut(&surface, &pointer)
        {
            record.hint = None;
        }
        out
    }

    /// Activate the constraint on the surface the pointer just entered, if it
    /// is present, inactive, and the pointer is inside its region. Called
    /// after every real pointer move.
    pub fn activate_pointer_constraint_if_entered(
        &mut self,
        under: &Option<(WlSurface, Point<f64, Logical>)>,
    ) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some((surface, origin)) = under else {
            return;
        };
        if pointer.current_focus().as_ref() != Some(surface) {
            return;
        }
        let Some(active) = with_pointer_constraint(surface, &pointer, |constraint| {
            constraint.map(|constraint| constraint.is_active())
        }) else {
            return;
        };
        let local = self.pointer_location - *origin;
        let activated = !active
            && surface_input_contains(surface, local)
            && with_pointer_constraint(surface, &pointer, |constraint| {
                let Some(constraint) = constraint.filter(|constraint| !constraint.is_active())
                else {
                    return false;
                };
                if !region_contains(constraint.region(), local) {
                    return false;
                }
                constraint.activate();
                true
            });
        if let Some(record) = self
            .pointer_constraint_records
            .current_mut(surface, &pointer)
        {
            record.origin = Some(*origin);
            if activated {
                record.hint = None;
            }
        }
    }
}

/// The effective region is the intersection of the surface bounds, its
/// committed input region, and the optional constraint region. A null region
/// means the whole input region, not "unconfined".
fn surface_input_region(surface: &WlSurface) -> Vec<Rectangle<i32, Logical>> {
    let Some(size) = with_renderer_surface_state(surface, |data| data.surface_size()).flatten()
    else {
        return Vec::new();
    };
    with_states(surface, |states| {
        let mut attributes = states.cached_state.get::<SurfaceAttributes>();
        region_rectangles(
            Rectangle::from_size(size),
            attributes.current().input_region.as_ref(),
        )
    })
}

fn surface_input_contains(surface: &WlSurface, point: Point<f64, Logical>) -> bool {
    let Some(size) = with_renderer_surface_state(surface, |data| data.surface_size()).flatten()
    else {
        return false;
    };
    Rectangle::from_size(size).to_f64().contains(point)
        && with_states(surface, |states| {
            let mut attributes = states.cached_state.get::<SurfaceAttributes>();
            region_contains(attributes.current().input_region.as_ref(), point)
        })
}

/// For a single point, only the last operation covering it matters.
fn region_contains(region: Option<&RegionAttributes>, point: Point<f64, Logical>) -> bool {
    region.is_none_or(|region| {
        region
            .rects
            .iter()
            .rev()
            .find(|(_, rect)| rect.to_f64().contains(point))
            .is_some_and(|(kind, _)| matches!(kind, RectangleKind::Add))
    })
}

fn constraint_region(
    input: Vec<Rectangle<i32, Logical>>,
    constraint: Option<&RegionAttributes>,
) -> Vec<Rectangle<i32, Logical>> {
    let Some(constraint) = constraint else {
        return input;
    };
    input
        .into_iter()
        .flat_map(|rect| region_rectangles(rect, Some(constraint)))
        .collect()
}

/// Preserve ordered add/subtract operations; a bounding box would fill holes
/// and join disjoint islands, allowing the pointer through forbidden space.
fn region_rectangles(
    bounds: Rectangle<i32, Logical>,
    region: Option<&RegionAttributes>,
) -> Vec<Rectangle<i32, Logical>> {
    let Some(region) = region else {
        return vec![bounds];
    };
    let mut rectangles = Vec::new();
    for (kind, rect) in &region.rects {
        let Some(rect) = bounds.intersection(*rect) else {
            continue;
        };
        match kind {
            RectangleKind::Add => rectangles.push(rect),
            RectangleKind::Subtract => {
                rectangles = Rectangle::subtract_rects_many(rectangles, [rect]);
            }
        }
    }
    rectangles
}

/// Clip the motion segment at the first exit from the union. In particular,
/// a large delta cannot jump across a hole into another valid rectangle.
fn confine_motion(
    current: Point<f64, Logical>,
    proposed: Point<f64, Logical>,
    region: &[Rectangle<i32, Logical>],
) -> Point<f64, Logical> {
    let clipped = clip_motion(current, proposed, region);
    // Retain tangential movement when pushing against an edge, as games
    // need to reach corners for edge scrolling.
    let horizontal = clip_motion(clipped, (proposed.x, clipped.y).into(), region);
    clip_motion(horizontal, (horizontal.x, proposed.y).into(), region)
}

fn clip_motion(
    current: Point<f64, Logical>,
    proposed: Point<f64, Logical>,
    region: &[Rectangle<i32, Logical>],
) -> Point<f64, Logical> {
    let delta = proposed - current;
    if delta == Point::from((0.0, 0.0)) {
        return current;
    }
    let mut intervals = Vec::new();
    for rect in region {
        let mut enter: f64 = 0.0;
        let mut leave: f64 = 1.0;
        for (p, d, lo, hi) in [
            (
                current.x,
                delta.x,
                rect.loc.x as f64,
                (rect.loc.x + rect.size.w) as f64,
            ),
            (
                current.y,
                delta.y,
                rect.loc.y as f64,
                (rect.loc.y + rect.size.h) as f64,
            ),
        ] {
            if d == 0.0 {
                if p < lo || p >= hi {
                    leave = -1.0;
                }
            } else {
                let a = (lo - p) / d;
                let b = (hi - p) / d;
                enter = enter.max(a.min(b));
                leave = leave.min(a.max(b));
            }
        }
        if enter <= leave {
            intervals.push((enter, leave));
        }
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut end: f64 = 0.0;
    for (enter, leave) in intervals {
        if enter > end {
            break;
        }
        end = end.max(leave);
    }
    let at = current + Point::from((delta.x * end, delta.y * end));
    if end == 1.0 && region.iter().any(|r| r.to_f64().contains(at)) {
        return at;
    }
    // wl_pointer coordinates have 1/256 pixel precision. Stay a full protocol
    // unit inside exclusive right/bottom edges, even after wire conversion.
    let inset = (1.0 / 256.0) / delta.x.abs().max(delta.y.abs());
    current
        + Point::from((
            delta.x * (end - inset).max(0.0),
            delta.y * (end - inset).max(0.0),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds() -> Rectangle<i32, Logical> {
        Rectangle::new((0, 0).into(), (200, 200).into())
    }

    #[test]
    fn point_membership_matches_effective_region_with_holes_and_edges() {
        let input = RegionAttributes {
            rects: vec![
                (RectangleKind::Add, bounds()),
                (
                    RectangleKind::Subtract,
                    Rectangle::new((25, 50).into(), (100, 100).into()),
                ),
                (
                    RectangleKind::Add,
                    Rectangle::new((50, 50).into(), (25, 25).into()),
                ),
            ],
        };
        let limit = RegionAttributes {
            rects: vec![
                (
                    RectangleKind::Add,
                    Rectangle::new((-25, 25).into(), (150, 100).into()),
                ),
                (
                    RectangleKind::Subtract,
                    Rectangle::new((50, 50).into(), (25, 25).into()),
                ),
            ],
        };
        for input in [None, Some(&input)] {
            for limit in [None, Some(&limit)] {
                let rectangles = constraint_region(region_rectangles(bounds(), input), limit);
                for x in [
                    -25.0, 0.0, 24.75, 25.0, 49.75, 50.0, 74.75, 75.0, 124.75, 125.0, 199.75, 200.0,
                ] {
                    for y in [-0.25, 25.0, 49.75, 50.0, 74.75, 75.0, 125.0, 149.75, 150.0] {
                        let point = (x, y).into();
                        assert_eq!(
                            bounds().to_f64().contains(point)
                                && region_contains(input, point)
                                && region_contains(limit, point),
                            rectangles.iter().any(|rect| rect.to_f64().contains(point)),
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "measurement only; run with --ignored --nocapture"]
    fn bench_pointer_constraint_geometry() {
        use std::{cell::Cell, hint::black_box};

        for rectangle_count in [1, 8, 32] {
            let input = RegionAttributes {
                rects: (0..rectangle_count)
                    .map(|x| {
                        (
                            RectangleKind::Add,
                            Rectangle::new((5 * x, 0).into(), (5, 200).into()),
                        )
                    })
                    .collect(),
            };
            let bounds = bounds();
            let point = (2.5, 100.0).into();
            let builds = Cell::new(0);
            for active in [false, true] {
                let legacy = |count| {
                    // The original path copied the input region out of Smithay state.
                    let input = black_box(&input).clone();
                    if count {
                        builds.set(builds.get() + 1);
                    }
                    let region = region_rectangles(bounds, Some(&input));
                    if !black_box(active) {
                        return false;
                    }
                    // The original constraint_region rebuilt even a null region.
                    let region: Vec<_> = region
                        .iter()
                        .flat_map(|rect| region_rectangles(*rect, None))
                        .collect();
                    if count {
                        builds.set(builds.get() + 1 + rectangle_count);
                    }
                    let point = black_box(point);
                    region.iter().any(|rect| rect.to_f64().contains(point))
                };
                let optimized = || {
                    black_box(active)
                        && bounds.to_f64().contains(black_box(point))
                        && region_contains(Some(black_box(&input)), black_box(point))
                };
                builds.set(0);
                assert_eq!(legacy(true), optimized());
                let before_builds = builds.get();
                assert_eq!(before_builds, if active { 2 + rectangle_count } else { 1 });
                let [before, after] =
                    crate::space_bench::paired_cpu_ns(5_000, || legacy(false), optimized);
                let constraint = if active { "active lock" } else { "absent" };
                println!(
                    "pointer constraint geometry, {constraint}, {rectangle_count} input rectangles: {before:.2} -> {after:.2} CPU ns/motion, {before_builds} -> 0 rectangle-vector builds/motion"
                );
            }
        }
    }

    #[test]
    fn null_region_confines_to_surface_edges() {
        let region = region_rectangles(bounds(), None);
        let result = confine_motion((50.0, 50.0).into(), (800.0, 50.0).into(), &region);
        assert!(result.x > 199.0 && result.x < 200.0);
        assert_eq!(result.y, 50.0);
        assert!(bounds().to_f64().contains(result));
    }

    #[test]
    fn movement_slides_along_an_edge() {
        let result = confine_motion(
            (199.99609375, 50.0).into(),
            (220.0, 90.0).into(),
            &[bounds()],
        );
        assert!(result.x < 200.0);
        assert_eq!(result.y, 90.0);
    }

    #[test]
    fn exclusive_edge_is_inside_at_wire_precision() {
        let result = confine_motion((50.0, 50.0).into(), (200.0, 200.0).into(), &[bounds()]);
        assert!(result.x <= 200.0 - 1.0 / 256.0);
        assert!(result.y <= 200.0 - 1.0 / 256.0);
    }

    #[test]
    fn region_holes_and_disjoint_islands_cannot_be_crossed() {
        let region = RegionAttributes {
            rects: vec![
                (RectangleKind::Add, bounds()),
                (
                    RectangleKind::Subtract,
                    Rectangle::new((80, 0).into(), (40, 200).into()),
                ),
            ],
        };
        let rectangles = region_rectangles(bounds(), Some(&region));
        // Both the hole and a valid point on its far side must stop at x=80.
        for x in [100.0, 150.0, 800.0] {
            let result = confine_motion((50.0, 50.0).into(), (x, 50.0).into(), &rectangles);
            assert!(result.x > 79.0 && result.x < 80.0);
        }
    }

    #[test]
    fn adjacent_rectangles_do_not_create_artificial_barriers() {
        let rects = [
            Rectangle::new((0, 0).into(), (100, 200).into()),
            Rectangle::new((100, 0).into(), (100, 200).into()),
        ];
        assert_eq!(
            confine_motion((50.0, 50.0).into(), (150.0, 50.0).into(), &rects),
            (150.0, 50.0).into()
        );
    }

    #[test]
    fn regions_are_clipped_to_surface_and_add_after_subtract_is_preserved() {
        let region = RegionAttributes {
            rects: vec![
                (
                    RectangleKind::Add,
                    Rectangle::new((-100, -100).into(), (500, 500).into()),
                ),
                (RectangleKind::Subtract, bounds()),
                (
                    RectangleKind::Add,
                    Rectangle::new((10, 10).into(), (20, 20).into()),
                ),
            ],
        };
        assert_eq!(
            region_rectangles(bounds(), Some(&region)),
            vec![Rectangle::new((10, 10).into(), (20, 20).into())]
        );
        assert!(region_rectangles(bounds(), Some(&RegionAttributes::default())).is_empty());
    }
}
