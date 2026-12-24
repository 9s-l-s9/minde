// SPDX-License-Identifier: MIT

use crate::{MindeState, grabs::resize_grab, state::ClientState};
use smithay::{
    backend::renderer::utils::{RendererSurfaceStateUserData, on_commit_buffer_handler},
    desktop::{
        PopupKind, PopupManager, Space, Window, WindowSurfaceType, find_popup_root_surface,
        layer_map_for_output,
    },
    input::pointer::CursorImageStatus,
    output::{Output, WeakOutput},
    reexports::{
        calloop::Interest,
        wayland_server::{
            Client, Resource,
            protocol::{wl_buffer, wl_surface::WlSurface},
        },
    },
    utils::{Logical, Point, Rectangle},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
            SurfaceAttributes, TraversalAction, add_blocker, add_pre_commit_hook, get_parent,
            get_role, is_sync_subsurface, with_states, with_surface_tree_downward,
        },
        dmabuf::get_dmabuf,
        drm_syncobj::DrmSyncobjCachedState,
        input_method::INPUT_POPUP_SURFACE_ROLE,
        shell::{
            wlr_layer::{KeyboardInteractivity, Layer, LayerSurfaceCachedState},
            xdg::{XDG_POPUP_ROLE, XDG_TOPLEVEL_ROLE},
        },
        shm::{ShmHandler, ShmState},
    },
};
use std::sync::Mutex;

use super::{
    layer_shell::layer_output,
    xdg_shell::{configure_committed_popup, take_title_dirty},
};

#[cfg(test)]
mod tests;

/// Probe the fence itself: the last signalled timeline value can be zero
/// even while the fence at point zero is pending.
fn acquire_ready(wait: impl FnOnce(i64) -> std::io::Result<()>) -> bool {
    wait(0).is_ok()
}

#[derive(Default)]
struct CommitOutputs(Mutex<Vec<WeakOutput>>);

// Configure acknowledgements do not change layer placement. Compare only
// the layout fields, not the serial or keyboard-interactivity bookkeeping.
fn same_layer_layout(a: &LayerSurfaceCachedState, b: &LayerSurfaceCachedState) -> bool {
    a.size == b.size
        && a.anchor == b.anchor
        && a.exclusive_zone == b.exclusive_zone
        && a.exclusive_edge == b.exclusive_edge
        && a.layer == b.layer
        && (a.margin.top, a.margin.right, a.margin.bottom, a.margin.left)
            == (b.margin.top, b.margin.right, b.margin.bottom, b.margin.left)
}

#[derive(Default)]
struct LayerCommit(Mutex<Option<(LayerSurfaceCachedState, Option<Layer>)>>);

fn subsurface_root(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    root
}

fn popup_for_role(
    role: Option<&str>,
    find: impl FnOnce() -> Option<PopupKind>,
) -> Option<PopupKind> {
    // IME popups share redraw routing but have no xdg configure handshake.
    match role {
        Some(XDG_POPUP_ROLE | INPUT_POPUP_SURFACE_ROLE) => find(),
        _ => None,
    }
}

fn surface_popup(popups: &PopupManager, root: &WlSurface, role: Option<&str>) -> Option<PopupKind> {
    popup_for_role(role, || popups.find_popup(root))
}

fn popup_owner(popup: Option<&PopupKind>) -> Option<WlSurface> {
    popup.and_then(|popup| find_popup_root_surface(popup).ok())
}

#[derive(Clone, Copy)]
struct WindowPlacement {
    geometry: Rectangle<i32, Logical>,
    surface_origin: Point<i32, Logical>,
}

impl WindowPlacement {
    fn in_space(space: &Space<Window>, window: &Window) -> Option<Self> {
        let location = space.element_location(window)?;
        let mut geometry = window.geometry();
        let surface_origin = location - geometry.loc;
        geometry.loc = location;
        Some(Self {
            geometry,
            surface_origin,
        })
    }

    fn redraw_bounds(self, window: &Window) -> Rectangle<i32, Logical> {
        let mut bounds = window.bbox_with_popups();
        bounds.loc += self.surface_origin;
        bounds
    }
}

impl CompositorHandler for MindeState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        // The Xwayland connection is created by smithay itself and
        // carries XWaylandClientData instead of our ClientState.
        if let Some(state) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return &state.compositor_state;
        }
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            state.block_until_buffer_ready(surface);
        });
    }

    fn new_subsurface(&mut self, surface: &WlSurface, _parent: &WlSurface) {
        self.update_surface_fractional_scale(surface);
        self.enter_layer_surface_output(surface);
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        self.idle_surface_destroyed(surface);
        // A disappearing popup/subsurface may send no final commit. Include
        // its owner's current footprint and the last committed footprint.
        let root = subsurface_root(surface);
        let role = get_role(&root);
        let outputs = self
            .special_surface_outputs(&root, role)
            .unwrap_or_else(|| {
                let popup = surface_popup(&self.popups, &root, role);
                let parent = popup_owner(popup.as_ref());
                let owner = parent.as_ref().unwrap_or(&root);
                if let Some(window) = crate::state::window_for_surface(owner) {
                    let bounds = WindowPlacement::in_space(&self.space, &window)
                        .map(|p| p.redraw_bounds(&window));
                    super::foreign_toplevel::outputs_for_geometry(&self.space, bounds)
                } else {
                    layer_output(owner).into_iter().collect()
                }
            });
        self.redraw_surface_outputs(surface, outputs);
    }

    fn commit(&mut self, surface: &WlSurface) {
        // Inspect pending buffer and damage before on_commit_buffer_handler
        // drains them: ignore bufferless callback-only commits and tiny
        // single-region blinking-caret repaints for adaptive quiet-settle.
        let meaningful_damage = with_states(surface, |states| {
            let mut guard = states.cached_state.get::<SurfaceAttributes>();
            let attrs = guard.current();
            let has_new_buffer = matches!(attrs.buffer, Some(BufferAssignment::NewBuffer(_)));
            if attrs.damage.is_empty() {
                return has_new_buffer;
            }
            let mut buf_bounds: Option<(i32, i32, i32, i32)> = None;
            let mut surf_bounds: Option<(i32, i32, i32, i32)> = None;
            for damage in &attrs.damage {
                let (slot, rect) = match damage {
                    smithay::wayland::compositor::Damage::Buffer(r) => {
                        (&mut buf_bounds, (r.loc.x, r.loc.y, r.size.w, r.size.h))
                    }
                    smithay::wayland::compositor::Damage::Surface(r) => {
                        (&mut surf_bounds, (r.loc.x, r.loc.y, r.size.w, r.size.h))
                    }
                };
                if rect.2 <= 0 || rect.3 <= 0 {
                    continue;
                }
                let x2 = rect.0.saturating_add(rect.2);
                let y2 = rect.1.saturating_add(rect.3);
                *slot = Some(match *slot {
                    Some((x1, y1, mx2, my2)) => {
                        (x1.min(rect.0), y1.min(rect.1), mx2.max(x2), my2.max(y2))
                    }
                    None => (rect.0, rect.1, x2, y2),
                });
            }
            match (buf_bounds, surf_bounds) {
                (Some((x1, y1, x2, y2)), None) | (None, Some((x1, y1, x2, y2))) => {
                    !crate::state::is_caret_only_damage_rect(
                        x2.saturating_sub(x1),
                        y2.saturating_sub(y1),
                    )
                }
                (None, None) => has_new_buffer,
                // Mixed coordinate spaces: treat conservatively as meaningful.
                (Some(_), Some(_)) => true,
            }
        });
        on_commit_buffer_handler::<Self>(surface);
        // A synchronized child is applied by its parent's commit. It must
        // not wake a renderer while its pending state is still invisible.
        if is_sync_subsurface(surface) {
            return;
        }
        let root = subsurface_root(surface);
        let role = get_role(&root);
        if let Some(caret) = &mut self.caret {
            caret.surface_committed(&root);
        }
        let mut committed_window = crate::state::window_for_surface(&root);
        if &root == surface && role == Some(XDG_TOPLEVEL_ROLE) {
            committed_window = self.handle_toplevel_commit(surface, committed_window);
        } else if let Some(window) = committed_window.as_ref().filter(|w| w.is_wayland()) {
            window.on_commit();
        }
        if let Some(window) = &committed_window
            && window.is_wayland()
            && take_title_dirty(&root)
        {
            self.report_title_if_changed(window);
        }

        let xdg_popup_commit = &root == surface && role == Some(XDG_POPUP_ROLE);
        if xdg_popup_commit {
            // Layer popups acquire their manager association at first commit.
            self.popups.commit(surface);
        }
        let popup = surface_popup(&self.popups, &root, role);
        if xdg_popup_commit && let Some(PopupKind::Xdg(popup)) = &popup {
            configure_committed_popup(popup);
        }
        resize_grab::handle_commit(self, surface, committed_window.as_ref());

        // Resolve placement after resize and the synchronous Scheme hooks.
        let parent = popup_owner(popup.as_ref());
        let owner = parent.as_ref().unwrap_or(&root);
        let window =
            committed_window.or_else(|| parent.as_ref().and_then(crate::state::window_for_surface));
        let outputs = if let Some(window) = &window {
            let special = self.special_surface_outputs(&root, role);
            self.route_window_commit(window, parent.is_none(), special)
        } else {
            let mut output = layer_output(owner);
            if owner == surface
                && let Some(layer_head) = &output
                && self.handle_layer_commit(surface, layer_head)
            {
                // The usable-area hook may have disabled or replaced this head.
                output = layer_output(owner);
            }
            self.special_surface_outputs(&root, role)
                .unwrap_or_else(|| output.into_iter().collect())
        };
        if let Some(window) = &window {
            self.captured_commit(window);
            self.note_quiet_settle_commit(window, meaningful_damage);
        }
        if outputs.is_empty()
            && let Some(window) = &window
        {
            self.schedule_parked_window_frames(window);
        }
        self.redraw_surface_outputs(surface, outputs);
    }
}

impl MindeState {
    // LayerMap::arrange used to send these enters as a side effect of every
    // parent repaint. New child roles must now receive them independently.
    pub(super) fn enter_layer_surface_output(&self, surface: &WlSurface) {
        if self.locked {
            return;
        }
        let root = self.surface_root(surface);
        if let Some(output) = layer_output(&root) {
            with_surface_tree_downward(
                surface,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |s, _, _| output.enter(s),
                |_, _, _| true,
            );
        }
    }

    pub(super) fn surface_root(&self, surface: &WlSurface) -> WlSurface {
        let root = subsurface_root(surface);
        let popup = surface_popup(&self.popups, &root, get_role(&root));
        popup_owner(popup.as_ref()).unwrap_or(root)
    }

    fn special_surface_outputs(&self, root: &WlSurface, role: Option<&str>) -> Option<Vec<Output>> {
        let cursor =
            matches!(self.cursor_state.status(), CursorImageStatus::Surface(s) if s == root);
        if self.locked && !cursor {
            return Some(
                self.lock_surfaces
                    .iter()
                    .filter(|(_, lock)| lock.wl_surface() == root)
                    .map(|(output, _)| output.clone())
                    .collect(),
            );
        }
        if cursor || role == Some(smithay::wayland::selection::data_device::DND_ICON_ROLE) {
            return Some(
                self.space
                    .outputs()
                    .filter(|o| {
                        self.space
                            .output_geometry(o)
                            .is_some_and(|r| r.to_f64().contains(self.pointer_location))
                    })
                    .cloned()
                    .collect(),
            );
        }
        None
    }

    fn route_window_commit(
        &mut self,
        window: &Window,
        observe: bool,
        special_outputs: Option<Vec<Output>>,
    ) -> Vec<Output> {
        let placement = WindowPlacement::in_space(&self.space, window);
        let geometry = placement.map(|p| p.geometry);
        let redraw_bounds = if special_outputs.is_none() {
            placement.map(|p| p.redraw_bounds(window))
        } else {
            None
        };
        let mut redraw_outputs = special_outputs.unwrap_or_default();
        let mut visible = false;
        let mut scale_output = None;
        let mut best_area = -1;
        let id = observe.then(|| self.id_for_window(window)).flatten();

        // Feed the authoritative ordered overlap comparison while computing
        // redraw and preferred scale from the same output rectangles.
        let foreign_change = if let Some(geometry) = geometry {
            let overlaps = self.space.outputs().filter_map(|output| {
                let bounds = self.space.output_geometry(output)?;
                if redraw_bounds.is_some_and(|window| bounds.overlaps(window)) {
                    redraw_outputs.push(output.clone());
                }
                if !observe {
                    return None;
                }
                let intersection = bounds.intersection(geometry);
                let area = intersection.map_or(0, |at| i64::from(at.size.w) * i64::from(at.size.h));
                if area > best_area {
                    scale_output = Some(output);
                    best_area = area;
                }
                intersection.map(|_| {
                    visible = true;
                    output
                })
            });
            self.changed_foreign_toplevel_overlap(id, overlaps)
        } else {
            self.changed_foreign_toplevel_overlap(id, std::iter::empty())
        };

        if observe {
            let scale = scale_output
                .or_else(|| self.space.outputs().next())
                .map_or(1.0, |output| output.current_scale().fractional_scale());
            self.apply_window_fractional_scale(window, scale);
            if let Some(id) = id {
                if let Some(outputs) = foreign_change {
                    self.apply_foreign_toplevel_overlap(id, outputs);
                }
                self.publish_committed_window_geometry(id, geometry, visible);
            }
        }
        redraw_outputs
    }

    fn redraw_surface_outputs(&mut self, surface: &WlSurface, mut current: Vec<Output>) {
        let affected = with_states(surface, |states| {
            states.data_map.insert_if_missing(CommitOutputs::default);
            let mut previous = states
                .data_map
                .get::<CommitOutputs>()
                .unwrap()
                .0
                .lock()
                .unwrap();
            let current_count = current.len();
            for output in previous.iter().filter_map(WeakOutput::upgrade) {
                if !current.contains(&output) {
                    current.push(output);
                }
            }
            previous.clear();
            previous.extend(current[..current_count].iter().map(Output::downgrade));
            current
        });
        self.schedule_redraw_outputs(&affected);
    }

    /// Holds a commit that attaches a dmabuf until the client's GPU work on
    /// it has finished, so the buffer is never sampled or scanned out half
    /// drawn.  With `linux-drm-syncobj-v1` the wait is on the explicit
    /// acquire point: Smithay's renderer and DRM compositor assume it has
    /// already signalled when the transaction applies (see
    /// `smithay::wayland::drm_syncobj`), so without this blocker an
    /// explicit-sync client (Vulkan WSI, Xwayland) can be shown before it
    /// finished rendering.  Implicit-sync clients wait on the dmabuf's
    /// read fence instead, which keeps a slow client from stalling the
    /// compositor's own GPU work.
    fn block_until_buffer_ready(&mut self, surface: &WlSurface) {
        let (dmabuf, acquire_point) = with_states(surface, |states| {
            // Check the buffer kind first: SHM and buffer-less commits never
            // need the acquire point, so skip reading and cloning it.
            let dmabuf = states
                .cached_state
                .get::<SurfaceAttributes>()
                .pending()
                .buffer
                .as_ref()
                .and_then(|assignment| match assignment {
                    BufferAssignment::NewBuffer(buffer) => get_dmabuf(buffer).cloned().ok(),
                    _ => None,
                })?;
            let acquire_point = states
                .cached_state
                .get::<DrmSyncobjCachedState>()
                .pending()
                .acquire_point
                .clone();
            Some((dmabuf, acquire_point))
        })
        .unzip();
        let acquire_point = acquire_point.flatten();
        let Some(dmabuf) = dmabuf else {
            return;
        };
        let Some(client) = surface.client() else {
            return;
        };

        if let Some(point) = acquire_point.as_ref()
            && acquire_ready(|timeout| point.wait(timeout))
        {
            return;
        }

        if let Some(acquire_point) = acquire_point
            && let Ok((blocker, source)) = acquire_point.generate_blocker()
        {
            let client = client.clone();
            if self
                .handle
                .insert_source(source, move |_, _, state| {
                    let dh = state.display_handle.clone();
                    state
                        .client_compositor_state(&client)
                        .blocker_cleared(state, &dh);
                    Ok(())
                })
                .is_ok()
            {
                add_blocker(surface, blocker);
                return;
            }
        }

        if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ)
            && self
                .handle
                .insert_source(source, move |_, _, state| {
                    let dh = state.display_handle.clone();
                    state
                        .client_compositor_state(&client)
                        .blocker_cleared(state, &dh);
                    Ok(())
                })
                .is_ok()
        {
            add_blocker(surface, blocker);
        }
    }

    /// Layer-surface commit handling: arrange the output's layer map,
    /// send the initial configure if this was the first commit (required
    /// by the protocol before the client may attach a buffer), track
    /// exclusive-zone changes, and give exclusive-keyboard layers
    /// (fuzzel, swaylock) the keyboard.
    fn handle_layer_commit(&mut self, surface: &WlSurface, output: &Output) -> bool {
        use smithay::wayland::shell::wlr_layer::LayerSurfaceData;

        let (initial_configure_sent, layout_changed, focus_changed) =
            with_states(surface, |states| {
                let initial_configure_sent = states
                    .data_map
                    .get::<LayerSurfaceData>()
                    .is_none_or(|d| d.lock().unwrap().initial_configure_sent);
                let current = *states
                    .cached_state
                    .get::<LayerSurfaceCachedState>()
                    .current();
                states.data_map.insert_if_missing(LayerCommit::default);
                let mut previous = states
                    .data_map
                    .get::<LayerCommit>()
                    .unwrap()
                    .0
                    .lock()
                    .unwrap();
                let layout_changed = previous
                    .as_ref()
                    .is_none_or(|(old, _)| !same_layer_layout(old, &current));
                let eligible = (current.keyboard_interactivity == KeyboardInteractivity::Exclusive
                    && matches!(current.layer, Layer::Top | Layer::Overlay)
                    && states
                        .data_map
                        .get::<RendererSurfaceStateUserData>()
                        .is_some_and(|state| state.lock().unwrap().buffer().is_some()))
                .then_some(current.layer);
                let focus_changed = previous.as_ref().and_then(|(_, layer)| *layer) != eligible;
                *previous = Some((current, eligible));
                (initial_configure_sent, layout_changed, focus_changed)
            });
        let rearranged = !initial_configure_sent || layout_changed;
        if rearranged {
            let _measurement =
                crate::timing::Measurement::start(crate::timing::Probe::ArrangeLayers);
            let (zone, initial_layer) = {
                let mut map = layer_map_for_output(output);
                map.arrange();
                let initial_layer = (!initial_configure_sent)
                    .then(|| {
                        map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                            .cloned()
                    })
                    .flatten();
                (map.non_exclusive_zone(), initial_layer)
            };
            self.update_output_usable_area(output, zone);
            if let Some(layer) = initial_layer
                && layer_output(surface).as_ref() == Some(output)
            {
                layer.layer_surface().send_configure();
            }
        }

        // Content paints preserve eligibility. Reconsider exclusive focus
        // when a layer's kind, mode, or effective buffer presence changes.
        if focus_changed && !self.locked {
            let current = self.keyboard_focus();
            match self.exclusive_layer_focus() {
                Some(focus) if current.as_ref() != Some(&focus) => {
                    self.set_keyboard_focus(
                        Some(focus),
                        smithay::utils::SERIAL_COUNTER.next_serial(),
                    );
                }
                None if current.as_ref() == Some(surface) => self.restore_keyboard_focus(),
                _ => {}
            }
        }
        rearranged
    }
}

impl BufferHandler for MindeState {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for MindeState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}
