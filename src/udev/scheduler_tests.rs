// SPDX-License-Identifier: MIT

use super::{
    tests::{monitor, wl},
    *,
};

#[derive(Debug, Default, PartialEq, Eq)]
struct SelectorWork {
    geometry: usize,
    vec_growths: usize,
    scheduled: usize,
    checksum: usize,
}

fn selector_replay<const HEADS: usize>(
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    outputs: &[Output; HEADS],
    streamed: bool,
) -> SelectorWork {
    let mut work = SelectorWork::default();
    for turn in 0usize..1000 {
        let mut states: [_; HEADS] = std::array::from_fn(|_| RedrawState::Idle);
        let mut dirty = [false; HEADS];
        // The last head alternates disabled and DPMS-off (no OutputSurface),
        // and a paused session accumulates damage without an idle callback.
        let live = if turn.is_multiple_of(7) {
            HEADS - 1
        } else {
            HEADS
        };
        let paused = turn.is_multiple_of(17);
        let boundary = 200 * (1 + turn % HEADS);
        let points = [
            (boundary as f64 - 0.5, 2.0).into(),
            (boundary as f64, 2.0).into(),
        ];
        let named = &outputs[turn % HEADS..=turn % HEADS];
        let requests = [
            RedrawTargets::Outputs(named),
            RedrawTargets::Cursor(&points),
            RedrawTargets::All,
            RedrawTargets::All,
        ];
        for target in requests {
            let mut pending = Vec::new();
            let mut schedule = |i: usize| {
                work.scheduled += 1;
                work.checksum = work.checksum.wrapping_mul(31).wrapping_add(i);
            };
            for (i, output) in outputs[..live].iter().enumerate() {
                let mut geometry = || {
                    work.geometry += 1;
                    space.output_geometry(output)
                };
                let selected = if streamed {
                    target.includes(output, geometry)
                } else {
                    // Wave 2A already filtered explicit targets before the
                    // geometry read. Its Vec only grew on fresh requests.
                    match target {
                        RedrawTargets::Outputs(outputs) if !outputs.contains(output) => false,
                        RedrawTargets::Cursor(points) => geometry()
                            .is_some_and(|rect| points.iter().any(|p| rect.to_f64().contains(*p))),
                        _ => geometry().is_some(),
                    }
                };
                if selected && states[i].request(&mut dirty[i], paused, |_| unreachable!()) {
                    if streamed {
                        schedule(i);
                    } else {
                        work.vec_growths += usize::from(pending.len() == pending.capacity());
                        pending.push(i);
                    }
                }
            }
            for i in pending {
                schedule(i);
            }
        }
        assert!(dirty[..live].iter().all(|d| *d));
    }
    work
}

fn cooldown_replay(lazy: bool) -> usize {
    let event_loop = EventLoop::<()>::try_new().unwrap();
    let handle = event_loop.handle();
    let future = Instant::now() + Duration::from_secs(600);
    let mut registrations = 0;
    for frame in 0usize..10_000 {
        let mut arm = |until| {
            registrations += 1;
            Some(
                handle
                    .insert_source(Timer::from_deadline(until), |_, _, _| TimeoutAction::Drop)
                    .unwrap(),
            )
        };
        let mut state = if lazy {
            RedrawState::Cooldown { until: future }
        } else {
            RedrawState::WaitingForTimer {
                token: arm(future).unwrap(),
            }
        };
        // One in four empty frames sees a burst of requests before expiry.
        if frame.is_multiple_of(4) {
            let mut dirty = false;
            for _ in 0..3 {
                assert!(!state.request(&mut dirty, false, &mut arm));
            }
            assert!(dirty);
        }
        state.park(&handle);
    }
    registrations
}

#[test]
fn cooldown_handles_expiry_pause_and_registration_failure() {
    let mut dirty = false;
    let mut state = RedrawState::Cooldown {
        until: Instant::now(),
    };
    assert!(!state.request(&mut dirty, true, |_| unreachable!()));
    assert!(dirty);
    assert!(state.request(&mut dirty, false, |_| unreachable!()));
    let mut state = RedrawState::Cooldown {
        until: Instant::now() + Duration::from_secs(30),
    };
    assert!(state.request(&mut dirty, false, |_| None));
    assert!(matches!(state, RedrawState::Scheduled));
}

#[test]
#[ignore = "interleaved GPU-free DRM scheduling and calloop benchmark"]
fn measure_wave_2b_scheduler() {
    fn compare<T>(mut run: impl FnMut(bool) -> T) -> ([T; 2], [f64; 2]) {
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..12 {
            for variant in [round % 2, 1 - round % 2] {
                let start = Instant::now();
                std::hint::black_box(run(variant == 1));
                if round >= 2 {
                    times[variant].push(start.elapsed().as_nanos());
                }
            }
        }
        let medians = times.map(|mut ns| {
            ns.sort_unstable();
            (ns[4] + ns[5]) as f64 / 2000.0
        });
        ([run(false), run(true)], medians)
    }
    fn selectors<const HEADS: usize>() {
        let mut space = smithay::desktop::Space::default();
        let outputs = std::array::from_fn::<_, HEADS, _>(|i| {
            let output = monitor();
            output.change_current_state(Some(wl(200, 150, 60_000)), None, None, None);
            space.map_output(&output, (200 * i as i32, 0));
            output
        });
        let ([old, new], us) = compare(|streamed| selector_replay(&space, &outputs, streamed));
        assert_eq!((old.scheduled, old.checksum), (new.scheduled, new.checksum));
        assert!(old.geometry > new.geometry && old.vec_growths > 0);
        assert_eq!(new.vec_growths, 0);
        eprintln!(
            "{HEADS} heads, geometry {} -> {}, staging Vec growths {} -> {}, scheduled {}, median µs {:.2} -> {:.2}",
            old.geometry,
            new.geometry,
            old.vec_growths,
            new.vec_growths,
            new.scheduled,
            us[0],
            us[1]
        );
    }
    selectors::<1>();
    selectors::<2>();
    selectors::<8>();
    let (timers, us) = compare(cooldown_replay);
    assert_eq!(timers, [10_000, 2500]);
    eprintln!(
        "10,000 empty frames, calloop registrations {} -> {}, median µs {:.2} -> {:.2}",
        timers[0], timers[1], us[0], us[1]
    );
}
