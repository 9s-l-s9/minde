// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use smithay::{
    reexports::{
        rustix::time::{ClockId, clock_gettime},
        wayland_protocols::xdg::shell::server::xdg_wm_base::XdgWmBase,
        wayland_server::{
            Display,
            protocol::{wl_compositor::WlCompositor, wl_seat::WlSeat},
        },
    },
    utils::Serial,
    wayland::{
        GlobalData,
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            XdgWmBaseUserData,
        },
    },
};
use std::{hint::black_box, io::Write, os::unix::net::UnixStream, sync::Arc, time::Duration};

struct State {
    compositor: CompositorState,
    xdg: XdgShellState,
    popups: PopupManager,
}

smithay::delegate_dispatch2!(State);

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    fn commit(&mut self, _: &WlSurface) {}
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg
    }

    fn new_toplevel(&mut self, _: ToplevelSurface) {}

    fn new_popup(&mut self, popup: PopupSurface, _: PositionerState) {
        self.popups.track_popup(PopupKind::Xdg(popup)).unwrap();
    }

    fn grab(&mut self, _: PopupSurface, _: WlSeat, _: Serial) {}

    fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
}

fn request(bytes: &mut Vec<u8>, object: u32, opcode: u16, payload: &[u32]) {
    let header = ((payload.len() as u32 + 2) * 4) << 16 | u32::from(opcode);
    for word in [object, header].iter().chain(payload) {
        bytes.extend_from_slice(&word.to_ne_bytes());
    }
}

struct PopupScene {
    _display: Display<State>,
    state: State,
    _peer: UnixStream,
    toplevel: WlSurface,
    popups: Vec<WlSurface>,
}

impl PopupScene {
    fn new(count: u32) -> Self {
        let mut display = Display::<State>::new().unwrap();
        let mut handle = display.handle();
        let mut state = State {
            compositor: CompositorState::new::<State>(&handle),
            xdg: XdgShellState::new::<State>(&handle),
            popups: PopupManager::default(),
        };
        let (server, mut peer) = UnixStream::pair().unwrap();
        let client = handle
            .insert_client(server, Arc::new(ClientState::default()))
            .unwrap();
        let compositor = client
            .create_resource::<WlCompositor, _, State>(&handle, 4, GlobalData)
            .unwrap();
        let shell = client
            .create_resource::<XdgWmBase, _, State>(&handle, 3, XdgWmBaseUserData::default())
            .unwrap();
        let compositor = compositor.id().protocol_id();
        let shell = shell.id().protocol_id();
        let mut bytes = Vec::new();
        request(&mut bytes, shell, 1, &[2]); // create_positioner
        request(&mut bytes, 2, 1, &[60, 40]); // set_size
        request(&mut bytes, 2, 2, &[10, 10, 60, 40]); // set_anchor_rect
        // One painting toplevel, one unrelated owner per pair of popups.
        for i in 0..=count.div_ceil(2) {
            let root = if i == 0 { 3 } else { 6 + (i - 1) * 9 };
            request(&mut bytes, compositor, 0, &[root]);
            request(&mut bytes, shell, 2, &[root + 1, root]);
            request(&mut bytes, root + 1, 1, &[root + 2]); // get_toplevel
            if i > 0 {
                for depth in 0..2 {
                    if (i - 1) * 2 + depth >= count {
                        break;
                    }
                    let surface = root + 3 + 3 * depth;
                    let parent = if depth == 0 { root + 1 } else { root + 4 };
                    request(&mut bytes, compositor, 0, &[surface]);
                    request(&mut bytes, shell, 2, &[surface + 1, surface]);
                    request(&mut bytes, surface + 1, 2, &[surface + 2, parent, 2]);
                }
            }
            // Keep each dispatch bounded even when hundreds of requests
            // exceed the backend's per-dispatch input capacity.
            peer.write_all(&bytes).unwrap();
            bytes.clear();
            display.dispatch_clients(&mut state).unwrap();
        }
        let toplevel = client
            .object_from_protocol_id::<WlSurface>(&handle, 3)
            .unwrap();
        let popups = (0..count)
            .map(|i| {
                let surface = 9 + (i / 2) * 9 + 3 * (i % 2);
                client
                    .object_from_protocol_id::<WlSurface>(&handle, surface)
                    .unwrap()
            })
            .collect();
        Self {
            _display: display,
            state,
            _peer: peer,
            toplevel,
            popups,
        }
    }
}

#[test]
fn popup_commit_lookup_is_role_gated_and_preserves_nested_owners() {
    let scene = PopupScene::new(10);
    let manager = &scene.state.popups;
    assert!(surface_popup(manager, &scene.toplevel, get_role(&scene.toplevel)).is_none());
    let mut lookups = 0;
    let mut lookup = |surface: &WlSurface| {
        let root = subsurface_root(surface);
        popup_for_role(get_role(&root), || {
            lookups += 1;
            manager.find_popup(&root)
        })
    };
    assert!(lookup(&scene.toplevel).is_none());
    for pair in scene.popups.chunks_exact(2) {
        let top = lookup(&pair[0]).unwrap();
        let nested = lookup(&pair[1]).unwrap();
        let PopupKind::Xdg(nested_role) = &nested else {
            unreachable!("the fixture creates xdg popups");
        };
        assert_eq!(nested_role.get_parent_surface().as_ref(), Some(&pair[0]));
        assert_eq!(popup_owner(Some(&nested)), popup_owner(Some(&top)));
    }
    assert_eq!(lookups, 10);

    // An IME role still takes the common popup lookup for redraw routing.
    let mut ime_lookup = false;
    popup_for_role(Some(INPUT_POPUP_SURFACE_ROLE), || {
        ime_lookup = true;
        None
    });
    assert!(ime_lookup);
}

fn interleaved_cpu_nanos(iterations: usize, mut run: impl FnMut(usize)) -> [f64; 2] {
    fn cpu_time() -> Duration {
        clock_gettime(ClockId::ThreadCPUTime).try_into().unwrap()
    }

    let mut samples = [Vec::new(), Vec::new()];
    for round in 0..10 {
        for variant in [round % 2, (round + 1) % 2] {
            let start = cpu_time();
            for _ in 0..iterations {
                run(variant);
            }
            if round >= 2 {
                samples[variant].push((cpu_time() - start).as_secs_f64() * 1e9 / iterations as f64);
            }
        }
    }
    samples.map(|mut sample| {
        sample.sort_by(f64::total_cmp);
        (sample[3] + sample[4]) * 0.5
    })
}

#[test]
#[ignore = "measurement only; run with --ignored --nocapture"]
fn bench_commit_popup_gate() {
    for live in [0, 10, 100] {
        let mut scene = PopupScene::new(live);
        let manager = &mut scene.state.popups;
        let root = &scene.toplevel;
        assert_eq!(scene.popups.len(), live as usize);
        let iterations = if live == 100 { 1024 } else { 8192 };
        let mut lookups = [0; 2];
        let medians = interleaved_cpu_nanos(iterations, |variant| {
            let root = black_box(root);
            if variant == 0 {
                // Mapped non-popup root: handshake and redraw independently
                // queried every popup tree after the commit.
                manager.commit(root);
                lookups[variant] += 1;
                black_box(manager.find_popup(root));
                black_box(get_role(root)); // DnD role check in redraw
                lookups[variant] += 1;
                black_box(manager.find_popup(root));
            } else {
                black_box(popup_for_role(get_role(root), || {
                    lookups[variant] += 1;
                    manager.find_popup(root)
                }));
            }
        });
        let lookups_per_commit = lookups.map(|count| count / (iterations * 10));
        assert_eq!(lookups_per_commit, [2, 0]);
        println!(
            "{live:3} unrelated live popups: {:.1} -> {:.1} CPU ns/commit, {:?} global lookups/commit, {} -> 0 popup candidates/commit",
            medians[0],
            medians[1],
            lookups_per_commit,
            live * 2
        );
    }
}

#[test]
#[ignore = "measurement only; run with --ignored --nocapture"]
fn bench_commit_window_placement_snapshot() {
    for count in [1, 12, 100] {
        let scene = PopupScene::new((count - 1) * 2);
        let mut space = Space::default();
        for (i, toplevel) in scene.state.xdg.toplevel_surfaces().iter().enumerate() {
            let window = Window::new_wayland_window(toplevel.clone());
            space.map_element(window, (i as i32 * 100, (i % 4) as i32 * 200), false);
        }
        let window = space.elements().next_back().unwrap();
        let legacy_geometry = space.element_geometry(window).unwrap();
        let legacy_origin = space.element_location(window).unwrap() - window.geometry().loc;
        let placement = WindowPlacement::in_space(&space, window).unwrap();
        assert_eq!(placement.geometry, legacy_geometry);
        assert_eq!(placement.surface_origin, legacy_origin);
        let iterations = 8192;
        let mut lookups = [0; 2];
        let medians = interleaved_cpu_nanos(iterations, |variant| {
            let window = black_box(window);
            if variant == 0 {
                black_box(space.element_geometry(window)); // fractional scale
                black_box(space.element_geometry(window)); // geometry observation
                black_box(
                    // redraw origin
                    space
                        .element_location(window)
                        .map(|location| location - window.geometry().loc),
                );
                lookups[variant] += 3;
            } else {
                black_box(WindowPlacement::in_space(&space, window));
                lookups[variant] += 1;
            }
        });
        let lookups_per_commit = lookups.map(|count| count / (iterations * 10));
        assert_eq!(lookups_per_commit, [3, 1]);
        println!(
            "{count:3} mapped windows: {:.1} -> {:.1} CPU ns/placement snapshot, {:?} Space lookups/commit",
            medians[0], medians[1], lookups_per_commit
        );
    }
}

#[test]
fn pending_acquire_at_zero_keeps_the_blocker() {
    use std::io::ErrorKind;

    // Both a pending fence and an ioctl failure must take the blocker path.
    for error in [ErrorKind::TimedOut, ErrorKind::InvalidInput] {
        assert!(!acquire_ready(|timeout| {
            assert_eq!(timeout, 0);
            Err(error.into())
        }));
    }
    assert!(acquire_ready(|timeout| {
        assert_eq!(timeout, 0);
        Ok(())
    }));
}

fn open_render_node() -> std::io::Result<smithay::backend::drm::DrmDeviceFd> {
    let node = std::fs::read_dir("/dev/dri")?
        .flatten()
        .find(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
        .ok_or(std::io::ErrorKind::NotFound)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(node.path())?;
    Ok(smithay::backend::drm::DrmDeviceFd::new(
        smithay::utils::DeviceFd::from(std::os::fd::OwnedFd::from(file)),
    ))
}

#[test]
#[ignore = "requires a DRM render node with timeline syncobjs"]
fn point_zero_wait_checks_the_current_fence() {
    use smithay::reexports::drm::control::Device;

    let device = open_render_node().unwrap();
    let obj = device.create_syncobj(false).unwrap();
    let ready = || {
        acquire_ready(|timeout| {
            device
                .syncobj_timeline_wait(&[obj], &[0], timeout, false, false, false)
                .map(|_| ())
        })
    };
    let mut last = [u64::MAX];
    device
        .syncobj_timeline_query(&[obj], &mut last, false)
        .unwrap();
    assert_eq!(last, [0]);
    assert!(!ready());
    device.syncobj_signal(&[obj]).unwrap();
    assert!(ready());
}

/// Per commit whose explicit acquire point already signalled. Legacy: one
/// eventfd, one syncobj-eventfd registration, one calloop source, one extra
/// loop wakeup and the source removal. Now: one non-blocking wait.
#[test]
#[ignore = "measurement only; needs a DRM render node with timeline syncobjs"]
fn bench_signaled_acquire_point() {
    use smithay::{
        reexports::{
            calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
            drm::control::Device as _,
            rustix::event::{EventfdFlags, eventfd},
        },
        wayland::drm_syncobj::DrmTimeline,
    };
    use std::os::fd::AsFd;

    let setup = || -> std::io::Result<_> {
        let device = open_render_node()?;
        let syncobj = device.create_syncobj(false)?;
        let timeline = DrmTimeline::new(&device, device.syncobj_to_fd(syncobj, false)?)?;
        device.syncobj_timeline_signal(&[syncobj], &[1])?;
        Ok((device, syncobj, timeline))
    };
    let (device, syncobj, timeline) = match setup() {
        Ok(setup) => setup,
        Err(err) => {
            println!("signalled acquire point: skipped ({err})");
            return;
        }
    };
    assert_eq!(timeline.query_signalled_point().unwrap(), 1);

    let mut event_loop = EventLoop::<u64>::try_new().unwrap();
    let handle = event_loop.handle();
    let mut wakeups = 0_u64;
    let mut blocked = 0_u64;
    let [before, after] = crate::space_bench::paired_cpu_ns(
        2_000,
        || {
            let fd = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).unwrap();
            device
                .syncobj_eventfd(syncobj, 1, fd.as_fd(), false)
                .unwrap();
            handle
                .insert_source(
                    Generic::new(fd, Interest::READ, Mode::Level),
                    |_, _, wakeups| {
                        *wakeups += 1;
                        Ok(PostAction::Remove)
                    },
                )
                .unwrap();
            blocked += 1;
            event_loop
                .dispatch(Some(Duration::from_secs(1)), &mut wakeups)
                .unwrap();
            true
        },
        || {
            acquire_ready(|timeout| {
                device
                    .syncobj_timeline_wait(&[syncobj], &[1], timeout, false, false, false)
                    .map(|_| ())
            })
        },
    );
    assert_eq!(wakeups, blocked, "every legacy blocker costs a loop wakeup");
    println!(
        "signalled acquire point: {before:.0} -> {after:.0} CPU ns/commit, \
         1 -> 0 eventfds, 1 -> 0 calloop sources, 1 -> 0 loop wakeups"
    );
}
