// SPDX-License-Identifier: MIT
use super::*;
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::utils::Transform;

fn output(name: &str, size: (i32, i32)) -> Output {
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
            size: size.into(),
            refresh: 60_000,
        }),
        None,
        None,
        None,
    );
    output
}
fn rule(name: &str, target: Option<&str>) -> InputRule {
    InputRule {
        match_name: name.into(),
        map_to_output: target.map(str::to_owned),
        ..Default::default()
    }
}
fn center(
    mappings: &AbsoluteInputMappings,
    space: &Space<Window>,
    id: &str,
) -> Option<Point<f64, Logical>> {
    mappings.position(space, id, (0.5, 0.5).into())
}

#[test]
fn device_associations_and_ordered_overrides_beat_hotplug_order() {
    let external = output("HDMI-A-1", (1200, 800));
    let panel = output("eDP-1", (800, 600));
    let drawing = output("DP-1", (600, 400));
    let mut space = Space::default();
    space.map_output(&external, (0, 0));
    space.map_output(&drawing, (-600, -400));
    space.map_output(&panel, (1200, 0));
    let mut mappings = AbsoluteInputMappings::default();
    mappings.configure("event1".into(), "touchscreen", Some("HDMI-A-1".into()), &[]);
    mappings.configure("event2".into(), "pen", Some("eDP-1".into()), &[]);
    mappings.configure("event3".into(), "absolute pointer", None, &[]);
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((600.0, 400.0).into())
    );
    assert_eq!(
        center(&mappings, &space, "event2"),
        Some((1600.0, 300.0).into())
    );
    assert_eq!(
        center(&mappings, &space, "event3"),
        Some((1600.0, 300.0).into())
    );

    let mut rules = vec![
        rule("", Some("DP-1")),
        rule("pen", Some("HDMI-A-1")),
        rule("pe", None),
    ];
    mappings.configure("event2".into(), "pen", Some("eDP-1".into()), &rules);
    assert_eq!(
        center(&mappings, &space, "event2"),
        Some((600.0, 400.0).into())
    );
    rules.push(rule("pen", Some("")));
    mappings.configure("event2".into(), "pen", Some("eDP-1".into()), &rules);
    assert_eq!(
        center(&mappings, &space, "event2"),
        Some((1600.0, 300.0).into())
    );
    mappings.configure(
        "event1".into(),
        "touchscreen",
        Some("HDMI-A-1".into()),
        &rules,
    );
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((-300.0, -200.0).into())
    );
}

#[test]
fn output_and_device_lifecycle_re_resolve_the_mapping() {
    let external = output("HDMI-A-1", (1200, 800));
    let panel = output("DSI-1", (800, 600));
    let drawing = output("DP-1", (600, 400));
    let mut space = Space::default();
    space.map_output(&external, (0, 0));
    space.map_output(&panel, (1200, 0));
    space.map_output(&drawing, (-600, -400));
    let mut mappings = AbsoluteInputMappings::default();
    mappings.configure(
        "event1".into(),
        "pen",
        Some("HDMI-A-1".into()),
        &[rule("pen", Some("DP-1"))],
    );
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((-300.0, -200.0).into())
    );
    space.unmap_output(&drawing);
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((600.0, 400.0).into())
    );
    space.unmap_output(&external);
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((1600.0, 300.0).into())
    );
    space.unmap_output(&panel);
    assert_eq!(center(&mappings, &space, "event1"), None);
    // A reconnected connector can be a new Output object with the same name.
    let reconnected = output("DP-1", (1000, 500));
    space.map_output(&reconnected, (200, -500));
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((700.0, -250.0).into())
    );
    reconnected.change_current_state(None, None, Some(Scale::Integer(2)), None);
    space.map_output(&reconnected, (-500, 100));
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((-250.0, 225.0).into())
    );
    mappings.remove("event1");
    space.map_output(&panel, (1200, 0));
    mappings.configure(
        "event1".into(),
        "replacement touchscreen",
        Some("DSI-1".into()),
        &[],
    );
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((1600.0, 300.0).into())
    );
    // With no internal panel or association, connector order is stable.
    space.unmap_output(&panel);
    space.map_output(&external, (0, 0));
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((-250.0, 225.0).into())
    );
}

#[test]
fn physical_coordinates_follow_all_output_transforms_and_fractional_scale() {
    let panel = output("LVDS-1", (800, 600));
    let mut space = Space::default();
    space.map_output(&panel, (-300, 200));
    let mut mappings = AbsoluteInputMappings::default();
    mappings.configure("event1".into(), "touchscreen", None, &[]);
    for (transform, expected) in [
        (Transform::Normal, (-172.0, 344.0)),
        (Transform::_90, (36.0, 328.0)),
        (Transform::_180, (212.0, 536.0)),
        (Transform::_270, (-156.0, 712.0)),
        (Transform::Flipped, (212.0, 344.0)),
        (Transform::Flipped90, (-156.0, 328.0)),
        (Transform::Flipped180, (-172.0, 536.0)),
        (Transform::Flipped270, (36.0, 712.0)),
    ] {
        panel.change_current_state(None, Some(transform), Some(Scale::Fractional(1.25)), None);
        let point = mappings
            .position(&space, "event1", (0.2, 0.3).into())
            .unwrap();
        assert!(
            (point.x - expected.0).abs() < 1e-9 && (point.y - expected.1).abs() < 1e-9,
            "{transform:?}: {point:?} != {expected:?}"
        );
        for normalized in [(0.0, 0.0), (1.0, 1.0), (-2.0, 5.0)] {
            let point = mappings
                .position(&space, "event1", normalized.into())
                .unwrap();
            assert!(
                space
                    .output_geometry(&panel)
                    .unwrap()
                    .to_f64()
                    .contains(point)
            );
        }
    }
    for point in [(f64::NAN, 0.0), (0.0, f64::INFINITY)] {
        assert_eq!(mappings.position(&space, "event1", point.into()), None);
    }
}

#[test]
fn nested_input_ignores_the_framebuffer_flip() {
    let output = output("winit", (800, 600));
    output.change_current_state(None, Some(Transform::Flipped180), None, None);
    let mut space = Space::default();
    space.map_output(&output, (-1000, 200));
    let mappings = AbsoluteInputMappings::default();
    assert_eq!(
        mappings.position(&space, "winit", (0.2, 0.3).into()),
        Some((-840.0, 380.0).into())
    );
    assert_eq!(
        mappings.position(&space, "winit", (1.25, 0.5).into()),
        Some((0.0, 500.0).into())
    );
}

fn topology(count: usize) -> (Space<Window>, Vec<Output>) {
    let mut space = Space::default();
    let outputs: Vec<_> = (0..count)
        .map(|index| output(&format!("DP-{}", index + 1), (800, 600)))
        .collect();
    for (index, output) in outputs.iter().enumerate() {
        space.map_output(output, (index as i32 * 800, 0));
    }
    (space, outputs)
}

#[test]
fn output_selection_is_cached_per_topology() {
    for count in [1, 4, 8] {
        let (space, _outputs) = topology(count);
        let mut mappings = AbsoluteInputMappings::default();
        mappings.configure("event1".into(), "pen", None, &[]);
        for _ in 0..1000 {
            assert!(center(&mappings, &space, "event1").is_some());
        }
        // Before the cache every sample walked the outputs: 1000 scans.
        assert_eq!(mappings.scans.get(), 1, "{count} outputs");
    }
}

#[test]
fn topology_and_device_changes_invalidate_the_selection() {
    let (mut space, outputs) = topology(2);
    let mut mappings = AbsoluteInputMappings::default();
    mappings.configure("event1".into(), "pen", Some("DP-2".into()), &[]);
    let at =
        |mappings: &AbsoluteInputMappings, space: &Space<Window>| center(mappings, space, "event1");
    assert_eq!(at(&mappings, &space), Some((1200.0, 300.0).into()));
    assert_eq!(at(&mappings, &space), Some((1200.0, 300.0).into()));
    assert_eq!(mappings.scans.get(), 1);
    // Disable the associated output: falls back to the lexicographic one.
    space.unmap_output(&outputs[1]);
    assert_eq!(at(&mappings, &space), Some((400.0, 300.0).into()));
    assert_eq!(mappings.scans.get(), 2);
    // Re-enable: the associated output wins again.
    space.map_output(&outputs[1], (800, 0));
    assert_eq!(at(&mappings, &space), Some((1200.0, 300.0).into()));
    assert_eq!(mappings.scans.get(), 3);
    // Moving an output keeps the selection but uses the current geometry.
    space.map_output(&outputs[1], (0, 1000));
    assert_eq!(at(&mappings, &space), Some((400.0, 1300.0).into()));
    assert_eq!(mappings.scans.get(), 3);
    // A device configuration change drops the cached choice.
    mappings.configure("event1".into(), "pen", None, &[rule("pen", Some("DP-1"))]);
    assert_eq!(at(&mappings, &space), Some((400.0, 300.0).into()));
    assert_eq!(mappings.scans.get(), 4);
}

#[test]
fn replaced_and_newly_eligible_outputs_invalidate_the_selection() {
    let panel = output("eDP-1", (800, 600));
    let mut space = Space::default();
    space.map_output(&panel, (0, 0));
    let mut mappings = AbsoluteInputMappings::default();
    mappings.configure("event1".into(), "pen", Some("HDMI-A-1".into()), &[]);
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((400.0, 300.0).into())
    );
    // Unplug and replug, many times: a new Output may reuse the address of
    // a dropped one, and must still be told apart from it.
    for round in 0..64 {
        let other = output("DP-1", (640, 480));
        space.map_output(&other, (800, 0));
        assert_eq!(
            center(&mappings, &space, "event1"),
            Some((400.0, 300.0).into()),
            "round {round}"
        );
        space.unmap_output(&other);
        drop(other);
        let wanted = output("HDMI-A-1", (640, 480));
        space.map_output(&wanted, (800, 0));
        assert_eq!(
            center(&mappings, &space, "event1"),
            Some((1120.0, 240.0).into()),
            "round {round}"
        );
        space.unmap_output(&wanted);
    }
    // A mapped output without a mode is not a target until it gains one.
    let late = Output::new(
        "HDMI-A-1".into(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "test".into(),
            model: "test".into(),
            serial_number: "late".into(),
        },
    );
    space.map_output(&late, (800, 0));
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((400.0, 300.0).into())
    );
    late.change_current_state(
        Some(Mode {
            size: (640, 480).into(),
            refresh: 60_000,
        }),
        None,
        None,
        None,
    );
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((1120.0, 240.0).into())
    );
    // Losing the mode again falls back at once, and regaining it returns.
    let mode = late.current_mode().unwrap();
    late.delete_mode(mode);
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((400.0, 300.0).into())
    );
    late.change_current_state(Some(mode), None, None, None);
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((1120.0, 240.0).into())
    );
    // A second device that never selected it is unaffected by its loss,
    // and both follow its return.
    mappings.configure("event2".into(), "touch", Some("eDP-1".into()), &[]);
    assert_eq!(
        center(&mappings, &space, "event2"),
        Some((400.0, 300.0).into())
    );
    let scans = mappings.scans.get();
    late.delete_mode(mode);
    assert_eq!(
        center(&mappings, &space, "event2"),
        Some((400.0, 300.0).into())
    );
    assert_eq!(mappings.scans.get(), scans);
    mappings.configure("event3".into(), "pen 2", Some("HDMI-A-1".into()), &[]);
    assert_eq!(
        center(&mappings, &space, "event3"),
        Some((400.0, 300.0).into())
    );
    late.change_current_state(Some(mode), None, None, None);
    assert_eq!(
        center(&mappings, &space, "event3"),
        Some((1120.0, 240.0).into())
    );
    assert_eq!(
        center(&mappings, &space, "event1"),
        Some((1120.0, 240.0).into())
    );
    // The cache holds no strong reference to a removed output.
    let weak = late.downgrade();
    space.unmap_output(&late);
    drop(late);
    assert!(weak.upgrade().is_none());
}

#[test]
fn output_identity_is_its_address() {
    let (a, b) = (output("DP-1", (8, 8)), output("DP-1", (8, 8)));
    assert_ne!(address(&a), address(&b));
    assert_eq!(address(&a), address(&a.clone()));
    assert_eq!(address(&a), address(&a.downgrade().upgrade().unwrap()));
}

#[test]
#[ignore = "measurement only; run with --ignored --nocapture"]
fn bench_absolute_output_routing() {
    use std::hint::black_box;
    // "named": the device's output is the first one mapped, the cheapest
    // case for the former per-sample walk. "unnamed": no association, as
    // for most tablets, so the walk fell through to the lexicographic pass.
    for (label, associated) in [("named", Some("DP-1")), ("unnamed", None)] {
        for count in [1, 4, 8] {
            let (space, _outputs) = topology(count);
            let mut mappings = AbsoluteInputMappings::default();
            mappings.configure("event1".into(), "pen", associated.map(Into::into), &[]);
            let point: Point<f64, Logical> = (0.4, 0.6).into();
            let mapping = mappings.devices.get("event1").unwrap();
            let [before, after] = crate::space_bench::paired_cpu_ns(
                200_000,
                || {
                    // Legacy: resolve by name on every sample.
                    let output = select_output(black_box(&space), mapping).unwrap();
                    space
                        .output_geometry(&output)
                        .map(|g| g.loc.to_f64() + point)
                },
                || mappings.position(black_box(&space), "event1", black_box(point)),
            );
            println!(
                "absolute routing, {label}, {count} outputs: {before:.0} -> {after:.0} CPU ns/sample"
            );
        }
    }
}
