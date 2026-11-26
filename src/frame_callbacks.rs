// SPDX-License-Identifier: MIT
//! Window frame eligibility and demand-driven pacing for parked windows.

use crate::MindeState;
use std::time::Duration;

use smithay::{
    desktop::{PopupManager, Space, Window, space::SpaceElement},
    output::Output,
    reexports::calloop::{
        LoopHandle, RegistrationToken,
        timer::{TimeoutAction, Timer},
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Rectangle},
    wayland::{
        compositor::{SurfaceAttributes, SurfaceData, TraversalAction, with_surface_tree_downward},
        seat::WaylandFocus,
    },
};

/// Keep powered-off outputs in the layout for visibility checks, but select
/// one rendering output to service windows parked outside every output.
pub(crate) struct FrameCallbacks<'a, E: SpaceElement> {
    space: &'a Space<E>,
    output_geometry: Option<Rectangle<i32, Logical>>,
    other_outputs: Option<Vec<Rectangle<i32, Logical>>>,
}

impl<'a, E: SpaceElement + PartialEq> FrameCallbacks<'a, E> {
    pub(crate) fn new(
        space: &'a Space<E>,
        output: &Output,
        can_render: impl Fn(&Output) -> bool,
    ) -> Self {
        Self::with_output_geometry(space, output, can_render, |o| space.output_geometry(o))
    }

    pub(super) fn with_output_geometry(
        space: &'a Space<E>,
        output: &Output,
        can_render: impl Fn(&Output) -> bool,
        mut geometry: impl FnMut(&Output) -> Option<Rectangle<i32, Logical>>,
    ) -> Self {
        let output_geometry = geometry(output).filter(|_| can_render(output));
        // Only the parked-window owner needs these rectangles. Include dark
        // outputs since their windows are still in the desktop layout.
        let other_outputs = (output_geometry.is_some()
            && space.outputs().find(|o| can_render(o)) == Some(output))
        .then(|| {
            space
                .outputs()
                .filter(|o| *o != output)
                .filter_map(&mut geometry)
                .collect()
        });
        Self {
            space,
            output_geometry,
            other_outputs,
        }
    }

    /// The boolean distinguishes visible windows from parked windows.
    pub(crate) fn windows(&self) -> impl Iterator<Item = (&E, bool)> {
        self.output_geometry
            .into_iter()
            .flat_map(move |output_geometry| {
                self.space.elements().filter_map(move |window| {
                    // Space owns the live mapped origin, including moves since
                    // its last refresh. Cached output membership uses the bbox.
                    let geometry = self.space.element_geometry(window)?;
                    if geometry.overlaps(output_geometry) {
                        Some((window, true))
                    } else {
                        self.other_outputs
                            .as_ref()
                            .filter(|others| !others.iter().any(|other| geometry.overlaps(*other)))
                            .map(|_| (window, false))
                    }
                })
            })
    }

    pub(super) fn dispatch_visible(
        &self,
        timer_armed: bool,
        mut send: impl FnMut(&E),
        mut pending_frames: impl FnMut(&E) -> bool,
    ) -> bool {
        let mut parked_pending = false;
        for (window, visible) in self.windows() {
            if visible {
                send(window);
            } else if !timer_armed && !parked_pending {
                parked_pending = pending_frames(window);
            }
        }
        parked_pending
    }
}

fn surface_tree_any(surface: &WlSurface, mut matches: impl FnMut(&SurfaceData) -> bool) -> bool {
    let mut found = false;
    with_surface_tree_downward(
        surface,
        (),
        |_, states, &()| {
            if matches(states) {
                found = true;
                TraversalAction::Break
            } else {
                TraversalAction::DoChildren(())
            }
        },
        |_, _, &()| {},
        |_, _, &()| true,
    );
    found
}

fn pending_in_tree(surface: &WlSurface) -> bool {
    surface_tree_any(surface, |states| {
        !states
            .cached_state
            .get::<SurfaceAttributes>()
            .current()
            .frame_callbacks
            .is_empty()
    })
}

fn pending_frames(window: &Window) -> bool {
    window.wl_surface().is_some_and(|surface| {
        pending_in_tree(&surface)
            || PopupManager::popups_for_surface(&surface)
                .any(|(popup, _)| pending_in_tree(popup.wl_surface()))
    })
}

impl FrameCallbacks<'_, Window> {
    /// Send visible frames immediately and report whether hidden requests need
    /// a timer. Traversing the whole window includes popups and subsurfaces.
    pub(crate) fn send_visible(
        &self,
        output: &Output,
        now: Duration,
        parked: &ParkedFrames,
    ) -> bool {
        self.dispatch_visible(
            parked.token.is_some(),
            |window| {
                window.send_frame(output, now, Some(Duration::ZERO), |_, _| {
                    Some(output.clone())
                })
            },
            pending_frames,
        )
    }
}

/// A single timer batches all pending hidden-window callbacks. Timers are
/// armed only for pending requests, and no GPU work is needed to wake
/// a hidden client on an otherwise idle desktop.
#[derive(Default)]
pub(crate) struct ParkedFrames {
    token: Option<RegistrationToken>,
    last_sent: Option<Duration>,
}

impl ParkedFrames {
    pub(crate) fn schedule(&mut self, handle: &LoopHandle<'static, MindeState>, now: Duration) {
        if self.token.is_some() {
            return;
        }
        let due = self
            .last_sent
            .unwrap_or(now)
            .saturating_add(Duration::from_secs(1));
        self.token = handle
            .insert_source(
                Timer::from_duration(due.saturating_sub(now)),
                |_, _, state| {
                    state.parked_frames.token = None;
                    state.send_parked_frames();
                    TimeoutAction::Drop
                },
            )
            .ok();
    }
}

impl MindeState {
    /// Hidden commits need callback pacing without waking a rendering output.
    pub(crate) fn schedule_parked_window_frames(&mut self, window: &Window) {
        if !self.locked && self.parked_frames.token.is_none() && pending_frames(window) {
            self.parked_frames
                .schedule(&self.handle, self.start_time.elapsed());
        }
    }

    fn send_parked_frames(&mut self) {
        if self.locked {
            return;
        }
        let Some(output) = self
            .space
            .outputs()
            .find(|o| self.output_can_render(o))
            .cloned()
        else {
            return;
        };
        let frames = FrameCallbacks::new(&self.space, &output, |o| self.output_can_render(o));
        let now = self.start_time.elapsed();
        let mut sent = false;
        for (window, visible) in frames.windows() {
            if !visible && pending_frames(window) {
                window.send_frame(&output, now, Some(Duration::ZERO), |_, _| {
                    Some(output.clone())
                });
                sent = true;
            }
        }
        if sent {
            self.parked_frames.last_sent = Some(now);
        }
        let _ = self.display_handle.flush_clients();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use smithay::{
        reexports::wayland_server::{
            Client, Display, Resource,
            protocol::{wl_compositor::WlCompositor, wl_subcompositor::WlSubcompositor},
        },
        wayland::{
            GlobalData,
            compositor::{CompositorClientState, CompositorHandler, CompositorState},
        },
    };
    use std::{io::Write, os::unix::net::UnixStream, sync::Arc};

    struct State(CompositorState);
    smithay::delegate_dispatch2!(State);
    impl CompositorHandler for State {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.0
        }
        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client
                .get_data::<crate::state::ClientState>()
                .unwrap()
                .compositor_state
        }
        fn commit(&mut self, _: &WlSurface) {}
    }

    pub(crate) struct TestSurfaceTree {
        display: Display<State>,
        state: State,
        peer: UnixStream,
        pub(crate) surfaces: [WlSurface; 3],
    }

    fn request(peer: &mut UnixStream, object: u32, opcode: u16, payload: &[u32]) {
        let header = ((payload.len() as u32 + 2) * 4) << 16 | u32::from(opcode);
        for word in [object, header].iter().chain(payload) {
            peer.write_all(&word.to_ne_bytes()).unwrap();
        }
    }

    impl TestSurfaceTree {
        /// Live root, synchronized child and synchronized grandchild.
        pub(crate) fn new() -> Self {
            let mut display = Display::<State>::new().unwrap();
            let mut handle = display.handle();
            let mut state = State(CompositorState::new::<State>(&handle));
            let (server, mut peer) = UnixStream::pair().unwrap();
            let client = handle
                .insert_client(server, Arc::new(crate::state::ClientState::default()))
                .unwrap();
            let compositor = client
                .create_resource::<WlCompositor, _, State>(&handle, 4, GlobalData)
                .unwrap();
            let subcompositor = client
                .create_resource::<WlSubcompositor, _, State>(&handle, 1, GlobalData)
                .unwrap();
            for id in 2..=4 {
                request(&mut peer, compositor.id().protocol_id(), 0, &[id]);
            }
            request(&mut peer, subcompositor.id().protocol_id(), 1, &[5, 3, 2]);
            request(&mut peer, subcompositor.id().protocol_id(), 1, &[6, 4, 3]);
            display.dispatch_clients(&mut state).unwrap();
            let surfaces = [2, 3, 4].map(|id| {
                client
                    .object_from_protocol_id::<WlSurface>(&handle, id)
                    .unwrap()
            });
            Self {
                display,
                state,
                peer,
                surfaces,
            }
        }
    }

    #[test]
    fn callback_probe_breaks_through_subtrees_and_reads_applied_state() {
        let mut tree = TestSurfaceTree::new();
        let root = &tree.surfaces[0];
        request(&mut tree.peer, 3, 3, &[7]); // wl_surface.frame
        request(&mut tree.peer, 3, 6, &[]); // wl_surface.commit
        tree.display.dispatch_clients(&mut tree.state).unwrap();
        assert!(!pending_in_tree(root));
        request(&mut tree.peer, 2, 6, &[]);
        tree.display.dispatch_clients(&mut tree.state).unwrap();
        assert!(pending_in_tree(root));
        for stop in [1, 2, 3, 4] {
            let mut visits = 0;
            let found = surface_tree_any(root, |_| {
                visits += 1;
                visits == stop
            });
            assert_eq!(found, stop <= 3);
            assert_eq!(visits, stop.min(3));
        }
    }
}
