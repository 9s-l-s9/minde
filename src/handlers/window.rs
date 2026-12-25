// SPDX-License-Identifier: MIT

//! Shared cleanup of mapped native and X11 windows.

use crate::{
    MindeState,
    grabs::{MoveSurfaceGrab, ResizeSurfaceGrab},
    guile,
    input::PointerButtonSource,
};
use smithay::{
    desktop::{PopupManager, Window},
    input::pointer::MotionEvent,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::SERIAL_COUNTER,
    wayland::compositor::get_parent,
    wayland::seat::WaylandFocus,
};

impl MindeState {
    pub(crate) fn unmap_window(&mut self, window: &Window) {
        if let Some(id) = self.id_for_window(window)
            && self
                .active_popup_grab
                .is_some_and(|(_, root)| root == Some(id))
        {
            self.active_popup_grab = None;
        }
        crate::state::forget_surface_window(window);
        if window.is_x11() {
            self.forget_x11_window(window);
        }
        self.space.unmap_elem(window);
        self.schedule_redraw();
        // Unmapped native and X11 windows may retain live surfaces. Grabs cannot
        // rely on surface destruction to end, and a stale move grab could even
        // map the old Window back into Space on its next motion.
        let surfaces = WindowSurfaces::new(window);
        let owns = |surface: &WlSurface| surfaces.contains(surface);
        if let Some(pointer) = self.seat.get_pointer() {
            let grabbed = pointer
                .with_grab(|_, grab| {
                    grab.start_data()
                        .focus
                        .as_ref()
                        .is_some_and(|(surface, _)| owns(surface))
                        || grab
                            .downcast_ref::<MoveSurfaceGrab>()
                            .is_some_and(|grab| &grab.window == window)
                        || grab
                            .downcast_ref::<ResizeSurfaceGrab>()
                            .is_some_and(|grab| &grab.window == window)
                })
                .unwrap_or(false);
            let automation = self
                .active_automation_dnd
                .as_ref()
                .filter(|_| grabbed)
                .map(|source| source.token());
            if grabbed || pointer.current_focus().as_ref().is_some_and(owns) {
                let serial = SERIAL_COUNTER.next_serial();
                let time = self.start_time.elapsed().as_millis() as u32;
                if grabbed {
                    pointer.unset_grab(self, serial, time);
                }
                pointer.motion(
                    self,
                    None,
                    &MotionEvent {
                        location: self.pointer_location,
                        serial,
                        time,
                    },
                );
                pointer.frame(self);
                if let Some(token) = automation {
                    // Release cancelled synthetic presses with no focused
                    // surface, before policy focuses the next desktop window.
                    self.release_pointer_buttons(|owner| {
                        *owner == PointerButtonSource::Automation(token)
                    });
                }
            }
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            if keyboard
                .grab_start_data()
                .and_then(|start| start.focus)
                .as_ref()
                .is_some_and(|focus| owns(focus.surface()))
            {
                keyboard.unset_grab(self);
            }
            if self.keyboard_focus().as_ref().is_some_and(owns) {
                self.set_keyboard_focus(None, SERIAL_COUNTER.next_serial());
            }
        }
        if let Some(touch) = self.seat.get_touch()
            && touch
                .grab_start_data()
                .and_then(|start| start.focus)
                .is_some_and(|(surface, _)| owns(&surface))
        {
            self.cancel_touch_input();
        }
        if let Some(toplevel) = window.toplevel() {
            let root = toplevel.wl_surface();
            let popups: Vec<_> = PopupManager::popups_for_surface(root).collect();
            for (popup, _) in popups {
                let _ = PopupManager::dismiss_popup(root, &popup);
            }
        }
        if let Some(id) = self.unregister_window(window) {
            guile::on_window_unmap(id);
            tracing::info!(
                component = "window",
                protocol = if window.x11_surface().is_some() {
                    "xwayland"
                } else {
                    "wayland"
                },
                window_id = id,
                "managed toplevel unmapped"
            );
        }
    }
}

/// The surfaces of a window as `Window::with_surfaces` visits them: the
/// toplevel's subsurface tree and the subsurface trees of its popups.
///
/// Membership follows the queried surface's few parent links instead of
/// cloning every surface of the window up front. The popup roots are
/// captured at construction, like the former list, because ending a grab
/// during the unmap may already dismiss popups.
struct WindowSurfaces {
    top: Option<WlSurface>,
    popups: Vec<WlSurface>,
}

impl WindowSurfaces {
    fn new(window: &Window) -> Self {
        let top = window.wl_surface().map(|surface| surface.into_owned());
        // Collecting no popups does not allocate.
        let popups = top
            .iter()
            .flat_map(PopupManager::popups_for_surface)
            .map(|(popup, _)| popup.wl_surface().clone())
            .collect();
        Self { top, popups }
    }

    fn contains(&self, surface: &WlSurface) -> bool {
        let Some(top) = self.top.as_ref() else {
            return false;
        };
        let is_root = |root: &WlSurface| root == top || self.popups.contains(root);
        // Parent links and child lists change together (Smithay's
        // `set_parent`, `unset_parent` and destruction cleanup), so a
        // surface is in a tree exactly when that tree's root is its
        // outermost subsurface ancestor, or the surface itself.
        let Some(mut root) = get_parent(surface) else {
            return is_root(surface);
        };
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        is_root(&root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_callbacks::tests::TestSurfaceTree;
    use smithay::wayland::compositor::{TraversalAction, with_surface_tree_downward};

    /// What `unmap_window` did before: clone every surface of the tree.
    fn collected(tree: &WlSurface) -> Vec<WlSurface> {
        let mut surfaces = Vec::new();
        with_surface_tree_downward(
            tree,
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |surface, _, _| surfaces.push(surface.clone()),
            |_, _, _| true,
        );
        surfaces
    }

    fn window_of(top: &WlSurface) -> WindowSurfaces {
        WindowSurfaces {
            top: Some(top.clone()),
            popups: Vec::new(),
        }
    }

    #[test]
    fn membership_matches_the_collected_surface_list() {
        let (own, foreign, popup) = (
            TestSurfaceTree::new(),
            TestSurfaceTree::new(),
            TestSurfaceTree::new(),
        );
        let root = &own.surfaces[0];
        let all = collected(root);
        assert_eq!(all.len(), 3);
        let window = window_of(root);
        let every = || {
            own.surfaces
                .iter()
                .chain(&foreign.surfaces)
                .chain(&popup.surfaces)
        };
        for surface in every() {
            assert_eq!(window.contains(surface), all.contains(surface));
        }
        // A popup's whole subsurface tree belongs to the window as well.
        let with_popup = WindowSurfaces {
            top: Some(root.clone()),
            popups: vec![popup.surfaces[0].clone()],
        };
        let mut all = all;
        all.extend(collected(&popup.surfaces[0]));
        assert_eq!(all.len(), 6);
        for surface in every() {
            assert_eq!(with_popup.contains(surface), all.contains(surface));
        }
        // Windows and popups are roots: a subsurface never owns a tree.
        let nested = window_of(&own.surfaces[1]);
        assert!(!nested.contains(root) && !nested.contains(&own.surfaces[2]));
        let none = WindowSurfaces {
            top: None,
            popups: Vec::new(),
        };
        assert!(!none.contains(root));
    }

    #[test]
    #[ignore = "measurement only; run with --ignored --nocapture"]
    fn bench_unmap_surface_ownership() {
        use std::hint::black_box;
        let (own, foreign) = (TestSurfaceTree::new(), TestSurfaceTree::new());
        let root = &own.surfaces[0];
        // Usual unmap: pointer focus and keyboard focus are asked about.
        // Worst case: both grabs and the touch grab as well (five).
        for (label, target, queries) in [
            ("own toplevel, 2 queries", root, 2),
            ("foreign toplevel, 2 queries", &foreign.surfaces[0], 2),
            ("own nested subsurface, 5 queries", &own.surfaces[2], 5),
            (
                "foreign nested subsurface, 5 queries",
                &foreign.surfaces[2],
                5,
            ),
        ] {
            let [before, after] = crate::space_bench::paired_cpu_ns(
                20_000,
                || {
                    let surfaces = collected(black_box(root));
                    (0..queries)
                        .filter(|_| surfaces.contains(black_box(target)))
                        .count()
                },
                || {
                    let window = window_of(black_box(root));
                    (0..queries)
                        .filter(|_| window.contains(black_box(target)))
                        .count()
                },
            );
            println!(
                "unmap ownership, 3-surface tree, {label}: {before:.0} -> {after:.0} CPU ns/unmap, 1 -> 0 Vec allocations, 3 -> 1 surface clones up front"
            );
        }
    }
}
