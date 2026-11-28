// SPDX-License-Identifier: GPL-3.0-or-later
//! GPU-free checks and measurements of the Smithay Space membership walk
//! used for DRM presentation feedback. Elements model window identities and
//! geometry; timing excludes actual surface traversal and GPU work.

use crate::frame_callbacks::FrameCallbacks;
use smithay::{
    desktop::{Space, space::SpaceElement},
    output::{Mode, Output, PhysicalProperties, Subpixel},
    utils::{IsAlive, Logical, Point, Rectangle, Transform},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Element(usize);

impl IsAlive for Element {
    fn alive(&self) -> bool {
        true
    }
}

impl SpaceElement for Element {
    fn geometry(&self) -> Rectangle<i32, Logical> {
        Rectangle::new((8, 6).into(), (100, 100).into())
    }
    fn bbox(&self) -> Rectangle<i32, Logical> {
        Rectangle::new((-8, -2).into(), (132, 124).into())
    }
    fn is_in_input_region(&self, point: &Point<f64, Logical>) -> bool {
        self.bbox().to_f64().contains(*point)
    }
    fn set_activate(&self, _: bool) {}
    fn output_enter(&self, _: &Output, _: Rectangle<i32, Logical>) {}
    fn output_leave(&self, _: &Output) {}
}

pub(crate) fn scene<const N: usize>(count: usize) -> (Space<Element>, [Output; N]) {
    let mut space = Space::default();
    let outputs = std::array::from_fn(|index| {
        let output = Output::new(
            format!("bench-{index}"),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
                serial_number: "test".into(),
            },
        );
        output.change_current_state(
            Some(Mode {
                size: (200, 200).into(),
                refresh: 60_000,
            }),
            Some(Transform::Normal),
            None,
            None,
        );
        space.map_output(&output, (index as i32 * 200, 0));
        output
    });
    for id in 0..count {
        // First output, spanning both, second output, and parked offscreen.
        let x = [0, 150, 220, -10_000][id % 4];
        space.map_element(Element(id), (x, 0), false);
    }
    space.refresh();
    (space, outputs)
}

fn legacy_members(space: &Space<Element>, output: &Output) -> Vec<usize> {
    space
        .elements()
        .filter(|window| space.outputs_for_element(window).contains(output))
        .map(|window| window.0)
        .collect()
}

fn assert_same_members(space: &Space<Element>, outputs: &[Output]) {
    for output in outputs {
        assert_eq!(
            legacy_members(space, output),
            space
                .elements_for_output(output)
                .map(|window| window.0)
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn parked_callbacks_follow_rendering_outputs_without_waking_powered_off_windows() {
    let (mut space, outputs) = scene::<2>(4);
    let selected = |space: &Space<Element>, output: &Output, live: &[Output]| {
        FrameCallbacks::new(space, output, |o| live.contains(o))
            .windows()
            .map(|(window, _)| window.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(selected(&space, &outputs[0], &outputs), vec![0, 1, 3]);
    assert_eq!(selected(&space, &outputs[1], &outputs), vec![1, 2]);

    // DPMS leaves both outputs mapped. Window 0 remains on the dark output;
    // only parked window 3 transfers to the second output's callback pass.
    assert!(selected(&space, &outputs[0], &outputs[1..]).is_empty());
    assert_eq!(selected(&space, &outputs[1], &outputs[1..]), vec![1, 2, 3]);
    for output in &outputs {
        assert!(selected(&space, output, &[]).is_empty());
    }
    assert_eq!(selected(&space, &outputs[0], &outputs[..1]), vec![0, 1, 3]);

    // Disabling removes the first output's geometry, so window 0 is now
    // parked too. Selection must use current geometry without a refresh.
    space.unmap_output(&outputs[0]);
    assert_eq!(
        selected(&space, &outputs[1], &outputs[1..]),
        vec![0, 1, 2, 3]
    );
    space.map_element(Element(0), (220, 0), false);
    space.map_output(&outputs[0], (0, 0));
    assert_eq!(selected(&space, &outputs[0], &outputs), vec![1]);
    assert_eq!(selected(&space, &outputs[1], &outputs), vec![1, 2, 3, 0]);
    space.unmap_output(&outputs[0]);
    space.unmap_output(&outputs[1]);
    assert!(selected(&space, &outputs[1], &outputs).is_empty());
}

#[test]
fn output_iterator_preserves_membership_and_order_through_scene_changes() {
    let (mut space, outputs) = scene::<2>(12);
    assert_eq!(legacy_members(&space, &outputs[0]), vec![0, 1, 4, 5, 8, 9]);
    assert_eq!(legacy_members(&space, &outputs[1]), vec![1, 2, 5, 6, 9, 10]);
    assert_same_members(&space, &outputs);
    space.map_element(Element(0), (220, 0), false);
    space.raise_element(&Element(5), false);
    // Both APIs read the same cached membership, even before refresh.
    assert_same_members(&space, &outputs);
    space.refresh();
    assert_same_members(&space, &outputs);
    space.unmap_elem(&Element(1));
    space.unmap_output(&outputs[0]);
    space.refresh();
    assert_same_members(&space, &outputs);
    assert!(space.elements_for_output(&outputs[0]).next().is_none());
}

#[test]
#[ignore = "measurement only; run with --ignored --nocapture"]
fn bench_output_membership() {
    use std::{hint::black_box, time::Instant};
    for count in [12, 100, 1000] {
        let (space, outputs) = scene::<2>(count);
        let iterations = 5000;
        for legacy in [true, false] {
            let start = Instant::now();
            for _ in 0..iterations {
                for output in &outputs {
                    let space = black_box(&space);
                    let selected = if legacy {
                        space
                            .elements()
                            .filter(|window| space.outputs_for_element(window).contains(output))
                            .count()
                    } else {
                        space.elements_for_output(output).count()
                    };
                    black_box(selected);
                }
            }
            println!(
                "{count} windows, two outputs, {}: {:.3} us/pass",
                if legacy { "legacy" } else { "iterator" },
                start.elapsed().as_secs_f64() * 1e6 / iterations as f64
            );
        }
    }
}

#[test]
fn geometry_selection_distinguishes_bbox_and_unrefreshed_moves() {
    let (mut space, [left, right]) = scene::<2>(1);
    space.map_element(Element(0), (201, 0), false);
    space.refresh();
    assert!(space.elements_for_output(&left).next().is_some());
    assert!(
        FrameCallbacks::new(&space, &left, |_| true)
            .windows()
            .next()
            .is_none()
    );
    space.relocate_element(&Element(0), (-200, 0));
    assert!(space.elements_for_output(&right).next().is_some());
    let frames = FrameCallbacks::new(&space, &left, |_| true);
    assert_eq!(frames.windows().next(), Some((&Element(0), false)));
}

#[test]
fn capture_window_origins_match_live_geometry_at_fractional_scale() {
    use crate::handlers::screencopy::window_render_origin;

    let (mut space, outputs) = scene::<2>(4);
    let check = |space: &Space<Element>| {
        for output in &outputs {
            let geo = space.output_geometry(output).unwrap();
            let base = geo.loc + Point::from((7, 5)); // region capture
            for scale in [1.0, 1.5].map(Into::into) {
                for window in space.elements().rev() {
                    let old = space
                        .element_geometry(window)
                        .filter(|g| g.overlaps(geo))
                        .and_then(|_| space.element_location(window))
                        .map(|loc| {
                            (loc - window.geometry().loc - base).to_physical_precise_round(scale)
                        });
                    assert_eq!(window_render_origin(space, window, geo, base, scale), old);
                }
            }
        }
    };
    check(&space);
    // Move the first window onto the right output. The bbox of the third
    // still overlaps the left edge even though its inner geometry does not.
    space.relocate_element(&Element(0), (220, 0));
    space.relocate_element(&Element(2), (201, 0));
    check(&space);
    let geo = space.output_geometry(&outputs[1]).unwrap();
    let base = geo.loc + Point::from((7, 5));
    assert_eq!(
        window_render_origin(&space, &Element(0), geo, base, 1.5.into()),
        Some((8, -17).into())
    );
    assert!(window_render_origin(&space, &Element(99), geo, base, 1.5.into()).is_none());
}

#[test]
fn parked_probe_stops_at_first_pending_or_when_armed_and_keeps_sending_visible() {
    let (space, outputs) = scene::<2>(16);
    let frames = FrameCallbacks::new(&space, &outputs[0], |_| true);
    for (armed, pending, probes) in [
        (false, None, vec![3, 7, 11, 15]),
        (false, Some(7), vec![3, 7]),
        (true, Some(7), vec![]),
    ] {
        let mut sent = Vec::new();
        let mut visited = Vec::new();
        let schedule = frames.dispatch_visible(
            armed,
            |w| sent.push(w.0),
            |w| {
                visited.push(w.0);
                Some(w.0) == pending
            },
        );
        assert_eq!(sent, vec![0, 1, 4, 5, 8, 9, 12, 13]);
        assert_eq!(visited, probes);
        assert_eq!(schedule, !armed && pending.is_some());
    }
}

// Match the pre-Wave-1C selector, including its fast path for visible windows.
fn legacy_callbacks<'a>(
    space: &'a Space<Element>,
    output: &'a Output,
    mut geometry: impl FnMut(&Output) -> Option<Rectangle<i32, Logical>> + 'a,
) -> impl Iterator<Item = (&'a Element, bool)> {
    let output_geometry = geometry(output).unwrap();
    let serves_parked = space.outputs().next() == Some(output);
    space.elements().filter_map(move |window| {
        let geo = space.element_geometry(window).unwrap();
        let visible = geo.overlaps(output_geometry);
        (visible
            || (serves_parked
                && !space
                    .outputs()
                    .filter_map(&mut geometry)
                    .any(|og| geo.overlaps(og))))
        .then_some((window, visible))
    })
}

fn check_callbacks_and_count_reads(space: &Space<Element>, outputs: &[Output]) -> [usize; 2] {
    let mut old_reads = 0;
    let mut new_reads = 0;
    for output in outputs {
        let expected = legacy_callbacks(space, output, |o| {
            old_reads += 1;
            space.output_geometry(o)
        })
        .collect::<Vec<_>>();
        let frames = FrameCallbacks::with_output_geometry(
            space,
            output,
            |_| true,
            |o| {
                new_reads += 1;
                space.output_geometry(o)
            },
        );
        assert_eq!(expected, frames.windows().collect::<Vec<_>>());
    }
    [old_reads, new_reads]
}

#[test]
fn parked_output_geometries_are_read_once_per_pass() {
    let (space, outputs) = scene::<4>(100);
    assert_eq!(check_callbacks_and_count_reads(&space, &outputs), [154, 7]);
}

#[test]
#[ignore = "measurement only; run with --ignored --nocapture"]
fn bench_frame_callback_selection() {
    use smithay::reexports::rustix::time::{ClockId, clock_gettime};
    use std::{hint::black_box, time::Duration};

    // Competing processes can deschedule the benchmark between paired
    // samples. Count only time spent executing this selector thread.
    fn cpu_time() -> Duration {
        clock_gettime(ClockId::ThreadCPUTime).try_into().unwrap()
    }
    fn checksum<'a>(windows: impl Iterator<Item = (&'a Element, bool)>) -> usize {
        windows.fold(0, |sum, (w, visible)| sum + 2 * w.0 + usize::from(visible))
    }
    fn bench<const N: usize>(count: usize, iterations: usize) {
        let (space, outputs) = scene::<N>(count);
        let reads = check_callbacks_and_count_reads(&space, &outputs);
        let mut samples = [Vec::new(), Vec::new()];
        for round in 0..10 {
            for variant in [round % 2, (round + 1) % 2] {
                let start = cpu_time();
                for _ in 0..iterations {
                    let space = black_box(&space);
                    for output in &outputs {
                        black_box(if variant == 0 {
                            checksum(legacy_callbacks(space, output, |o| {
                                space.output_geometry(o)
                            }))
                        } else {
                            checksum(FrameCallbacks::new(space, output, |_| true).windows())
                        });
                    }
                }
                if round >= 2 {
                    samples[variant]
                        .push((cpu_time() - start).as_secs_f64() * 1e6 / iterations as f64);
                }
            }
        }
        let medians = samples.map(|mut s| {
            s.sort_by(f64::total_cmp);
            (s[3] + s[4]) / 2.0
        });
        println!(
            "{count} windows, {N} outputs: {:.3} -> {:.3} CPU us/pass, {} -> {} output geometry reads",
            medians[0], medians[1], reads[0], reads[1]
        );
    }
    for (count, iterations) in [(12, 1024), (100, 128), (1000, 8)] {
        bench::<1>(count, iterations);
        bench::<2>(count, iterations);
        bench::<4>(count, iterations);
    }
}

/// Interleave A/B rounds and measure only CPU time spent on the test thread.
pub(crate) fn paired_cpu_ns<T>(
    iterations: usize,
    mut before: impl FnMut() -> T,
    mut after: impl FnMut() -> T,
) -> [f64; 2] {
    use smithay::reexports::rustix::time::{ClockId, clock_gettime};
    use std::{hint::black_box, time::Duration};

    let cpu_time = || -> Duration { clock_gettime(ClockId::ThreadCPUTime).try_into().unwrap() };
    let mut samples = [[0.0; 8]; 2];
    for round in 0..10 {
        for variant in [round % 2, (round + 1) % 2] {
            let start = cpu_time();
            if variant == 0 {
                for _ in 0..iterations {
                    black_box(before());
                }
            } else {
                for _ in 0..iterations {
                    black_box(after());
                }
            }
            if round >= 2 {
                samples[variant][round - 2] =
                    (cpu_time() - start).as_secs_f64() * 1e9 / iterations as f64;
            }
        }
    }
    samples.map(|mut ns| {
        ns.sort_by(f64::total_cmp);
        (ns[3] + ns[4]) / 2.0
    })
}
