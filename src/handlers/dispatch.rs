// SPDX-License-Identifier: MIT
//! Smithay dispatch delegation with session-lock and constraint ownership checks.
//!
//! The pinned Smithay `SessionLockState` calls `unlock()` even after posting
//! `InvalidUnlock`. Intercept lock requests here so rejected or stale objects
//! cannot reach that callback. Track pointer-constraint resource ownership so
//! retired objects cannot alter their replacements, and snapshot unlock hints
//! before removal. Tablet binding and surface lifetimes invalidate the input
//! awareness cache. Other requests retain `delegate_dispatch2!` behavior;
//! no changes to the untracked vendor tree are needed.

use std::any::Any;
use smithay::reexports::{
    wayland_protocols::wp::cursor_shape::v1::server::wp_cursor_shape_device_v1 as cs,
    wayland_protocols::wp::text_input::zv3::server::{zwp_text_input_v3 as ti,zwp_text_input_manager_v3 as tm},
    wayland_protocols_misc::zwp_input_method_v2::server::{zwp_input_method_manager_v2 as im,zwp_input_method_v2::ZwpInputMethodV2},
};
use smithay::reexports::wayland_protocols_misc::zwp_virtual_keyboard_v1::server::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;

use smithay::{
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        backend::ClientId,
        protocol::{wl_pointer, wl_seat, wl_surface},
    },
    utils::SERIAL_COUNTER,
    wayland::{Dispatch2, GlobalDispatch2},
};

use super::session_lock::{ExtSessionLockV1, LockRequest};
use crate::MindeState;

impl<I, UserData> Dispatch<I, UserData> for MindeState
where
    I: Resource + 'static,
    I::Request: 'static,
    UserData: Dispatch2<I, Self>,
{
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &I,
        request: I::Request,
        data: &UserData,
        dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if !state.locked
            && (resource as &dyn Any).is::<ti::ZwpTextInputV3>()
            && let Some(r) = (&request as &dyn Any).downcast_ref::<ti::Request>()
        {
            use smithay::wayland::text_input::TextInputSeat;
            let focused_client_matches = state
                .seat
                .text_input()
                .focus()
                .is_some_and(|s| s.id().same_client_as(&resource.id()));
            if focused_client_matches {
                let entry = state.text_input_states.entry(resource.id()).or_default();
                match r {
                    ti::Request::Enable => entry.0 = Some(true),
                    ti::Request::Disable => entry.0 = Some(false),
                    ti::Request::Commit => {
                        if let Some(pending) = entry.0 {
                            entry.1 = Some(pending);
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut new_input = false;
        if state.caret.is_some() {
            let req = &request as &dyn Any;
            new_input = matches!(
                req.downcast_ref::<tm::Request>(),
                Some(tm::Request::GetTextInput { .. })
            );
            if matches!(
                req.downcast_ref::<im::Request>(),
                Some(im::Request::GetInputMethod { .. })
            ) {
                state.caret_leave(false);
                if let Some(c) = &mut state.caret {
                    c.methods += 1;
                }
            }
            if let Some(ti) = (resource as &dyn Any).downcast_ref::<ti::ZwpTextInputV3>()
                && let Some(r) = req.downcast_ref::<ti::Request>()
            {
                state.caret_request(ti, r);
            }
        }
        let bound_pointer = if state.locked
            && matches!(
                (&request as &dyn Any).downcast_ref::<wl_seat::Request>(),
                Some(wl_seat::Request::GetPointer { .. })
            ) {
            state.seat.get_pointer().and_then(|pointer| {
                pointer.last_enter().map(|serial| {
                    (
                        pointer
                            .client_pointers(client)
                            .map(|p| p.id())
                            .collect::<Vec<_>>(),
                        serial,
                    )
                })
            })
        } else {
            None
        };
        // A virtual keyboard owns its own map; a pending restoration must
        // finish first so its later timer cannot overwrite that map.
        if (resource as &dyn Any).is::<ZwpVirtualKeyboardV1>() {
            state.restore_unicode_keymap();
        }
        state.tablet_clients.request(&client.id(), &request);
        state.track_pointer_constraint_request(client, &request, dhandle);
        if !state.pointer_constraint_request_allowed(&resource.id()) {
            return;
        }
        // Explicit surface destruction leaves the client's keyboard alive.
        // Send leave while the surface still exists; after destruction its ID
        // is no longer valid as a keyboard event argument.
        let destroying_surface = matches!(
            (&request as &dyn Any).downcast_ref::<wl_surface::Request>(),
            Some(wl_surface::Request::Destroy)
        );
        if state.locked
            && let Some(surface) = (resource as &dyn Any).downcast_ref::<wl_surface::WlSurface>()
            && destroying_surface
        {
            let contains = |focused| {
                let mut ancestor = Some(focused);
                while let Some(current) = ancestor {
                    if &current == surface {
                        return true;
                    }
                    ancestor = smithay::wayland::compositor::get_parent(&current);
                }
                false
            };
            if state
                .seat
                .get_pointer()
                .and_then(|pointer| pointer.current_focus())
                .is_some_and(contains)
            {
                state.clear_pointer_focus();
            }
            // wl_touch.cancel carries no surface reference and ends all
            // contacts before this resource (possibly a child) disappears.
            if state
                .seat
                .get_touch()
                .and_then(|touch| touch.grab_start_data())
                .and_then(|grab| grab.focus)
                .is_some_and(|(focus, _)| contains(focus))
            {
                state.cancel_touch_input();
            }
            state
                .lock_surfaces
                .retain(|(_, lock)| lock.wl_surface() != surface);
            if let Some(keyboard) = state.seat.get_keyboard()
                && state.keyboard_focus().as_ref() == Some(surface)
            {
                keyboard.unset_grab(state);
                state.set_keyboard_focus(None, SERIAL_COUNTER.next_serial());
            }
            state.schedule_redraw();
        }
        let is_cursor_request = matches!(
            (&request as &dyn Any).downcast_ref::<wl_pointer::Request>(),
            Some(wl_pointer::Request::SetCursor { .. })
        ) || matches!(
            (&request as &dyn Any).downcast_ref::<cs::Request>(),
            Some(cs::Request::SetShape { .. })
        );
        if let Some(lock) = (resource as &dyn Any).downcast_ref::<ExtSessionLockV1>() {
            let request: Box<dyn Any> = Box::new(request);
            let request = *request
                .downcast::<LockRequest>()
                .expect("lock request type");
            state.dispatch_lock_request(client, lock, request, dhandle, data_init);
        } else {
            let prev_cursor_client = if is_cursor_request {
                state.cursor_request_client.replace(client.id())
            } else {
                None
            };
            data.request(state, client, resource, request, dhandle, data_init);
            if is_cursor_request {
                state.cursor_request_client = prev_cursor_client;
            }
        }
        if new_input {
            state.caret_enter();
        }
        // An input-method client can install a keyboard grab in a protocol
        // request, even without text-input focus. Desktop grabs must never
        // survive to the next key delivery while locked (including virtual keys).
        // Surface destruction completes after this request callback. Do not
        // re-enter a child whose destructor has not removed it from the tree
        // yet; the event-loop reconciliation runs after that removal.
        if state.locked && !destroying_surface {
            state.enforce_lock_focus();
        }
        if let Some((previous, serial)) = bound_pointer {
            state.initialize_lock_pointer(client, &previous, serial);
        }
    }

    fn destroyed(state: &mut Self, client: ClientId, resource: &I, data: &UserData) {
        if (resource as &dyn Any).is::<ti::ZwpTextInputV3>() {
            state.text_input_states.remove(&resource.id());
        }
        if let Some(c) = &mut state.caret {
            if (resource as &dyn Any).is::<ti::ZwpTextInputV3>() {
                c.forget(&resource.id());
            }
            if (resource as &dyn Any).is::<ZwpInputMethodV2>() {
                c.methods = c.methods.saturating_sub(1);
                c.reset();
            }
        }
        state.tablet_clients.destroyed(&client, resource);
        let constraint = state.remove_pointer_constraint_record(&resource.id());
        if constraint.as_ref().is_none_or(|(current, _)| *current) {
            data.destroyed(state, client, resource);
            if state.caret.is_some() && (resource as &dyn Any).is::<ZwpInputMethodV2>() {
                state.caret_enter();
            }
        }
        if let Some((_, Some(position))) = constraint {
            state.warp_pointer(position);
        }
        // A disconnect destroys resources one at a time. Sending keyboard
        // leave here can reference a surface already removed from the client.
        // Reconcile focus after dispatch has finished tearing the client down.
    }
}

impl<I, UserData> GlobalDispatch<I, UserData> for MindeState
where
    I: Resource + 'static,
    UserData: GlobalDispatch2<I, Self>,
{
    fn bind(
        state: &mut Self,
        dhandle: &DisplayHandle,
        client: &Client,
        resource: New<I>,
        data: &UserData,
        data_init: &mut DataInit<'_, Self>,
    ) {
        data.bind(state, dhandle, client, resource, data_init);
    }

    fn can_view(client: Client, data: &UserData) -> bool {
        data.can_view(&client)
    }
}
