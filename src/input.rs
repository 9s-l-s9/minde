// SPDX-License-Identifier: MIT

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Device, Event, InputBackend,
        InputEvent, KeyState, KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent,
        PointerMotionEvent, ProximityState, TabletToolAxisEvent, TabletToolButtonEvent,
        TabletToolProximityEvent, TabletToolTipEvent, TabletToolTipState, TouchEvent,
    },
    desktop::Window,
    input::{
        keyboard::{FilterResult, keysyms as xkb},
        pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent},
        touch::{DownEvent, MotionEvent as TouchMotionEvent, UpEvent},
    },
    reexports::wayland_server::{backend::ObjectId, protocol::wl_surface::WlSurface},
    utils::{Logical, Point, SERIAL_COUNTER},
    wayland::tablet_manager::{TabletDescriptor, TabletSeatTrait},
};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::state::{SurfaceHit, SurfaceOwner};

type SurfaceTarget = Option<(WlSurface, Point<f64, Logical>)>;

/// Repeat settings shared by Wayland clients and consumed compositor keys.
#[derive(Debug, Clone, Copy)]
pub struct KeyboardRepeat {
    pub rate: i32,
    pub delay: i32,
}

impl Default for KeyboardRepeat {
    fn default() -> Self {
        Self {
            rate: 25,
            delay: 200,
        }
    }
}

impl KeyboardRepeat {
    pub fn new(rate: i32, delay: i32) -> Option<Self> {
        ((0..=1000).contains(&rate) && (0..=10000).contains(&delay)).then_some(Self { rate, delay })
    }

    fn interval(self) -> std::time::Duration {
        std::time::Duration::from_nanos(1_000_000_000 / self.rate.max(1) as u64)
    }
}

/// The first physical press decides whether its matching release reaches a
/// client. Keep this across focus, prompt, inhibitor and lock transitions.
#[derive(Default)]
pub(crate) struct KeyboardPresses(std::collections::HashMap<u32, bool>);

impl KeyboardPresses {
    pub(crate) fn is_physically_held(&self, code: u32) -> bool {
        self.0.contains_key(&code)
    }

    fn held(&self, code: u32) -> Option<bool> {
        self.0.get(&code).copied()
    }

    fn press(&mut self, code: u32, forwarded: bool) {
        self.0.entry(code).or_insert(forwarded);
    }

    fn release(&mut self, code: u32) -> bool {
        self.0.remove(&code).unwrap_or(false)
    }

    fn take(&mut self) -> std::collections::hash_map::IntoIter<u32, bool> {
        std::mem::take(&mut self.0).into_iter()
    }
}

/// BTN_LEFT/BTN_RIGHT in the libinput/evdev button namespace. Emulated as the tool's
/// tip-down/up "click" for tablet-unaware clients.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

/// Each input producer owns its presses until release or cancellation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PointerButtonSource {
    Device(String),
    Tablet(String),
    Virtual(ObjectId),
    Synthetic(u64),
    Automation(u64),
}

#[derive(Default)]
pub(crate) struct PointerButtons(Vec<(PointerButtonSource, u32)>);

impl PointerButtons {
    pub(crate) fn any_pressed(&self) -> bool {
        !self.0.is_empty()
    }

    pub(crate) fn only_owned_by(&self, source: PointerButtonSource) -> bool {
        !self.0.is_empty() && self.0.iter().all(|(owner, _)| *owner == source)
    }

    /// Forward only the first press and the last release of a shared button.
    fn update(&mut self, source: PointerButtonSource, button: u32, state: ButtonState) -> bool {
        let owner = self
            .0
            .iter()
            .position(|(owner, code)| owner == &source && *code == button);
        match (state, owner) {
            (ButtonState::Pressed, None) => {
                let already_pressed = self.0.iter().any(|(_, code)| *code == button);
                self.0.push((source, button));
                !already_pressed
            }
            (ButtonState::Released, Some(index)) => {
                self.0.remove(index);
                !self.0.iter().any(|(_, code)| *code == button)
            }
            _ => false,
        }
    }
}

/// Absolute samples belong to a device, not to the visible (possibly locked
/// or confined) cursor. Switching devices establishes a new baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AbsolutePointerSource {
    Device(String),
    Tablet(String),
    Virtual(ObjectId),
}

#[derive(Debug, Default)]
pub(crate) struct AbsolutePointerMotion {
    last: Option<(AbsolutePointerSource, Point<f64, Logical>)>,
}

impl AbsolutePointerMotion {
    fn sample(
        &mut self,
        source: AbsolutePointerSource,
        position: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        let delta = self
            .last
            .as_ref()
            .filter(|(previous, _)| previous == &source)
            .map(|(_, previous)| position - *previous)
            .unwrap_or_else(|| (0.0, 0.0).into());
        self.last = Some((source, position));
        delta
    }

    /// Warps, relative input and coordinate-space changes break the sample
    /// sequence. The next absolute event still positions the cursor, but
    /// must not manufacture a relative delta from an unrelated old sample.
    pub(crate) fn reset(&mut self) {
        self.last = None;
    }
}

/// Whether a tablet tool's input drives the real tablet protocol (the surface
/// under the tool is tablet-aware) or falls back to emulating the pointer so a
/// stylus still points and clicks in tablet-unaware apps. Factored out so the
/// decision is unit-testable without a live seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolRoute {
    Tablet,
    Pointer,
}

/// The tool routes to the real tablet protocol only when a tool resource is
/// registered *and* the focused surface's client has bound it; otherwise the
/// event is emulated on the pointer.
fn tool_route(tool_registered: bool, focus_is_tablet_aware: bool) -> ToolRoute {
    if tool_registered && focus_is_tablet_aware {
        ToolRoute::Tablet
    } else {
        ToolRoute::Pointer
    }
}

use crate::guile;
use crate::state::MindeState;

/// X11-style modifier bitmask mirrored for the Scheme side: shift=1, ctrl=4,
/// alt=8, super=64.
fn modifier_bitmask(shift: bool, ctrl: bool, alt: bool, logo: bool) -> u32 {
    let mut mask = 0u32;
    if shift {
        mask |= 1;
    }
    if ctrl {
        mask |= 4;
    }
    if alt {
        mask |= 8;
    }
    if logo {
        mask |= 64;
    }
    mask
}

fn mods_bitmask(mods: &smithay::input::keyboard::ModifiersState) -> u32 {
    modifier_bitmask(mods.shift, mods.ctrl, mods.alt, mods.logo)
}

// Available before Guile starts, including when policy fails to load. Store the
// whole chord together so a REPL update cannot expose half of a new binding.
const DEFAULT_EMERGENCY_EXIT: u64 = (12_u64 << 32) | xkb::KEY_BackSpace as u64;
static EMERGENCY_EXIT: AtomicU64 = AtomicU64::new(DEFAULT_EMERGENCY_EXIT);

fn emergency_exit_binding(mods: u32, name: &str) -> Option<u64> {
    if mods & !(1 | 4 | 8 | 64) != 0 || name.is_empty() || name.contains('\0') {
        return None;
    }
    let sym = smithay::input::keyboard::xkb::keysym_from_name(
        name,
        smithay::input::keyboard::xkb::KEYSYM_NO_FLAGS,
    );
    (sym.raw() != xkb::KEY_NoSymbol).then_some((u64::from(mods) << 32) | u64::from(sym.raw()))
}

pub(crate) fn configure_emergency_exit(binding: Option<(u32, &str)>) -> bool {
    let value = match binding {
        Some((mods, name)) => match emergency_exit_binding(mods, name) {
            Some(value) => value,
            None => return false,
        },
        None => 0,
    };
    EMERGENCY_EXIT.store(value, Ordering::Relaxed);
    true
}

fn emergency_exit_matches(binding: u64, mods: u32, sym: u32) -> bool {
    binding != 0
        && (binding >> 32) as u32 == mods
        && (binding as u32 == sym
            // XKB's terminate:ctrl_alt_bksp option translates the default
            // chord. It must not revive the exit after disabling/rebinding it.
            || (binding == DEFAULT_EMERGENCY_EXIT && sym == xkb::KEY_Terminate_Server))
}

/// Whether `event` counts as user activity that should wake DPMS-off
/// outputs: key/button presses, pointer motion and touch-down. Releases,
/// scrolling, continuing touch contacts and tablet events do not.
fn wakes_outputs<I: InputBackend>(event: &InputEvent<I>) -> bool {
    match event {
        InputEvent::Keyboard { event } => event.state() == KeyState::Pressed,
        InputEvent::PointerButton { event } => event.state() == ButtonState::Pressed,
        InputEvent::PointerMotion { .. }
        | InputEvent::PointerMotionAbsolute { .. }
        | InputEvent::TouchDown { .. } => true,
        _ => false,
    }
}

impl MindeState {
    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        // This is the backend entry point. Synthetic events enter the seat
        // directly, so their own motion and releases cannot trip the stop.
        // Balance helper presses before handling even a matching user key.
        if !matches!(
            event,
            InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
        ) {
            self.interrupt_takeover();
        }
        guile::note_activity();
        // Reset the ext-idle-notify-v1 timers on any user activity (keyboard,
        // pointer motion/button/axis, touch). Done before the locked-state
        // gate so activity on the lock screen still counts as activity. See
        // handlers::idle.
        self.notify_idle_activity();
        // Hit testing and focus reconciliation restrict these input classes
        // to the owning lock client's surfaces. Tablet/gesture routes remain
        // blocked until they have equivalent lock-target handling.
        if self.locked
            && !matches!(
                event,
                InputEvent::Keyboard { .. }
                    | InputEvent::PointerMotion { .. }
                    | InputEvent::PointerMotionAbsolute { .. }
                    | InputEvent::PointerButton { .. }
                    | InputEvent::PointerAxis { .. }
                    | InputEvent::TouchDown { .. }
                    | InputEvent::TouchMotion { .. }
                    | InputEvent::TouchUp { .. }
                    | InputEvent::TouchFrame { .. }
                    | InputEvent::TouchCancel { .. }
            )
        {
            return;
        }
        self.enforce_lock_input_focus();
        // DPMS wake: a key/button press, pointer motion or touch-down powers
        // every output back on (wlr-output-power-management controllers are
        // told `mode(on)`), before the event is otherwise processed, so the
        // screen a blanked user is typing at lights up. Policy-togglable via
        // `wake_on_input`.
        if self.wake_on_input && wakes_outputs(&event) {
            self.output_power_wake();
        }
        match event {
            InputEvent::Keyboard { event, .. } => {
                self.restore_unicode_keymap();
                let serial = SERIAL_COUNTER.next_serial();
                let time = Event::time_msec(&event);
                let key_state = event.state();

                let key_code = event.key_code();

                let Some(keyboard) = self.seat.get_keyboard() else {
                    tracing::warn!("keyboard event received before keyboard initialization");
                    return;
                };
                if self.locked {
                    self.enforce_lock_focus();
                }
                let mut input_group = 0;
                let intercepted = keyboard.input::<(), _>(
                    self,
                    key_code,
                    key_state,
                    serial,
                    time,
                    |data, mods, keysym_handle| {
                        input_group = mods.serialized.layout_effective;
                        if key_state == KeyState::Released {
                            if data.key_repeat.as_ref().is_some_and(|(c, _)| *c == key_code.raw()) {
                                data.cancel_key_repeat();
                            }
                            return if data.keyboard_presses.release(key_code.raw()) {
                                FilterResult::Forward
                            } else {
                                FilterResult::Intercept(())
                            };
                        }
                        // A repeated press must not change ownership if policy,
                        // keyboard focus or an inhibitor changed while held.
                        if let Some(forwarded) = data.keyboard_presses.held(key_code.raw()) {
                            return if forwarded { FilterResult::Forward } else { FilterResult::Intercept(()) };
                        }
                        if key_state == KeyState::Pressed {
                            // Any new press ends the previous compositor-side
                            // repeat (prompts/armed keymaps; re-armed below
                            // if this press is consumed while repeat is on).
                            data.cancel_key_repeat();
                            let keysym = keysym_handle.modified_sym();

                            // Always available, even with broken Scheme policy,
                            // a session lock or a shortcuts inhibitor. Some XKB
                            // options translate this chord to Terminate_Server.
                            if emergency_exit_matches(
                                EMERGENCY_EXIT.load(Ordering::Relaxed),
                                mods_bitmask(mods),
                                keysym.raw(),
                            ) {
                                tracing::warn!(mods = mods_bitmask(mods), keysym = keysym.raw(), "emergency exit");
                                data.loop_signal.stop();
                                return FilterResult::Intercept(());
                            }

                            // VT switching: only meaningful (and only
                            // wired up) under the udev/libseat backend.
                            // xkb::KEY_XF86Switch_VT_1..=12 map to VTs 1..12.
                            if (xkb::KEY_XF86Switch_VT_1..=xkb::KEY_XF86Switch_VT_12)
                                .contains(&keysym.raw())
                            {
                                let vt = (keysym.raw() - xkb::KEY_XF86Switch_VT_1 + 1) as i32;
                                if let Some(session) = data.session.as_mut() {
                                    use smithay::backend::session::Session;
                                    if let Err(err) = session.change_vt(vt) {
                                        tracing::error!(vt, %err, "failed to switch vt");
                                    }
                                    return FilterResult::Intercept(());
                                }
                            }

                            // While locked, keys never reach the Scheme
                            // keybinding layer -- forward them straight to the
                            // focused lock surface (VT switching above still
                            // works, so you can leave for another TTY).
                            // Otherwise the WM prefix key would operate on the
                            // lock screen.
                            if data.locked {
                                return FilterResult::Forward;
                            }

                            // keyboard-shortcuts-inhibit: while an inhibitor is
                            // active for the focused surface, the compositor's
                            // own bindings (the prefix-key grab and every Scheme
                            // shortcut) are bypassed and keys are delivered
                            // straight to the client (remote-desktop/VM clients).
                            // An inhibitor is only ever marked active while its
                            // surface holds keyboard focus (see
                            // handlers::keyboard_shortcuts_inhibit), and this
                            // runs *after* the locked gate above, so it can
                            // never take effect on the lock surface.
                            let inhibited = {
                                use smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat;
                                data.seat.keyboard_shortcuts_inhibited()
                            };
                            if inhibited {
                                return FilterResult::Forward;
                            }

                            let m = mods_bitmask(mods);
                            if let Some((n, u)) = guile::handle_key_press(m, keysym) {
                                // Compositor-side auto-repeat: consumed keys
                                // never come back from libinput as repeats,
                                // so while a prompt/mode asked for repeat
                                // (wm-set-key-repeat) re-fire the handler
                                // from a timer until the key is released.
                                if data.key_repeat_enabled && data.keyboard_repeat.rate > 0 {
                                    let code = key_code.raw();
                                    let k = keysym.raw();
                                    let timer =
                                        smithay::reexports::calloop::timer::Timer::from_duration(
                                            std::time::Duration::from_millis(data.keyboard_repeat.delay as u64),
                                        );
                                    let token =
                                        data.handle.insert_source(timer, move |_, _, state| {
                                            use smithay::reexports::calloop::timer::TimeoutAction;
                                            let held = state
                                                .key_repeat
                                                .as_ref()
                                                .is_some_and(|(c, _)| *c == code);
                                            if state.key_repeat_enabled
                                                && state.keyboard_repeat.rate > 0
                                                && held
                                                && guile::handle_key(m, k, &n, &u)
                                            {
                                                TimeoutAction::ToDuration(
                                                    state.keyboard_repeat.interval(),
                                                )
                                            } else {
                                                if held {
                                                    state.key_repeat = None;
                                                }
                                                TimeoutAction::Drop
                                            }
                                        });
                                    if let Ok(token) = token {
                                        data.key_repeat = Some((code, token));
                                    }
                                }
                                return FilterResult::Intercept(());
                            }
                        }
                        FilterResult::Forward
                    },
                );
                if key_state == KeyState::Pressed {
                    self.keyboard_presses
                        .press(key_code.raw(), intercepted.is_none());
                }
                // The filter already received the effective XKB group.
                // Re-read the live state on a change because key policy
                // can switch the layout from inside that filter.
                if self.keyboard_layout_group_changed(input_group) {
                    self.refresh_keyboard_layouts();
                }
            }
            InputEvent::PointerMotion { event, .. } => {
                // Relative motion: only generated by the udev/libinput
                // backend (winit only ever produces absolute motion).
                self.pointer_relative_motion(
                    event.delta(),
                    event.delta_unaccel(),
                    event.time_msec(),
                    event.time(),
                );
            }
            InputEvent::PointerMotionAbsolute { event, .. } => {
                let device_id = event.device().id();
                let Some(proposed) = self.absolute_input_position_for(&device_id, &event) else {
                    return;
                };
                self.pointer_absolute_motion(
                    AbsolutePointerSource::Device(device_id),
                    proposed,
                    event.time_msec(),
                    event.time(),
                );
            }
            InputEvent::PointerButton { event, .. } => {
                self.pointer_button_event(
                    PointerButtonSource::Device(event.device().id()),
                    event.button_code(),
                    event.state(),
                    event.time_msec(),
                );
            }
            InputEvent::PointerAxis { event, .. } => {
                let source = event.source();

                let horizontal_amount = event.amount(Axis::Horizontal).unwrap_or_else(|| {
                    event.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.
                });
                let vertical_amount = event.amount(Axis::Vertical).unwrap_or_else(|| {
                    event.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.
                });
                let horizontal_amount_discrete = event.amount_v120(Axis::Horizontal);
                let vertical_amount_discrete = event.amount_v120(Axis::Vertical);

                let mut frame = AxisFrame::new(event.time_msec()).source(source);
                if horizontal_amount != 0.0 {
                    frame = frame.value(Axis::Horizontal, horizontal_amount);
                    if let Some(discrete) = horizontal_amount_discrete {
                        frame = frame.v120(Axis::Horizontal, discrete as i32);
                    }
                }
                if vertical_amount != 0.0 {
                    frame = frame.value(Axis::Vertical, vertical_amount);
                    if let Some(discrete) = vertical_amount_discrete {
                        frame = frame.v120(Axis::Vertical, discrete as i32);
                    }
                }

                if source == AxisSource::Finger {
                    if event.amount(Axis::Horizontal) == Some(0.0) {
                        frame = frame.stop(Axis::Horizontal);
                    }
                    if event.amount(Axis::Vertical) == Some(0.0) {
                        frame = frame.stop(Axis::Vertical);
                    }
                }

                self.pointer_axis_frame(frame);
            }
            InputEvent::TouchDown { event, .. } => {
                let Some(touch) = self.seat.get_touch() else {
                    return;
                };
                let Some(location) = self.absolute_input_position(&event) else {
                    return;
                };
                let serial = SERIAL_COUNTER.next_serial();
                let hit = self.surface_hit(location);

                // Tap-to-focus: a touch-down on an unfocused toplevel raises
                // and focuses it, mirroring click-to-focus in the
                // PointerButton arm.
                self.focus_surface_under(location, serial, Some(hit.as_ref()));

                let event = DownEvent {
                    slot: event.slot(),
                    location,
                    serial,
                    time: event.time_msec(),
                };
                self.touch_contacts.down(&event);
                touch.down(self, hit.map(|hit| hit.target), &event);
            }
            InputEvent::TouchMotion { event, .. } => {
                let Some(touch) = self.seat.get_touch() else {
                    return;
                };
                let Some(location) = self.absolute_input_position(&event) else {
                    return;
                };
                let event = TouchMotionEvent {
                    slot: event.slot(),
                    location,
                    time: event.time_msec(),
                };
                if self.touch_contacts.motion(&event) {
                    // The default grab uses the original down target and origin.
                    // Other grabs, including touch DnD, need the moving target.
                    let under = touch
                        .is_grabbed()
                        .then(|| self.surface_under(location))
                        .flatten();
                    touch.motion(self, under, &event);
                }
            }
            InputEvent::TouchUp { event, .. } => {
                if !self.touch_contacts.up(event.slot()) {
                    return;
                }
                let Some(touch) = self.seat.get_touch() else {
                    return;
                };
                let serial = SERIAL_COUNTER.next_serial();
                touch.up(
                    self,
                    &UpEvent {
                        slot: event.slot(),
                        serial,
                        time: event.time_msec(),
                    },
                );
            }
            InputEvent::TouchFrame { .. } => {
                if self.touch_contacts.take_frame()
                    && let Some(touch) = self.seat.get_touch()
                {
                    touch.frame(self);
                }
            }
            InputEvent::TouchCancel { .. } => self.cancel_touch_input(),
            InputEvent::TabletToolAxis { event, .. } => {
                self.on_tablet_tool_axis(&event);
            }
            InputEvent::TabletToolProximity { event, .. } => {
                self.on_tablet_tool_proximity(&event);
            }
            InputEvent::TabletToolTip { event, .. } => {
                self.on_tablet_tool_tip(&event);
            }
            InputEvent::TabletToolButton { event, .. } => {
                self.on_tablet_tool_button(&event);
            }
            InputEvent::DeviceAdded { device } => {
                tracing::info!(name = device.name(), "input device added");
            }
            InputEvent::DeviceRemoved { device } => {
                self.absolute_pointer_motion.reset();
                tracing::info!(name = device.name(), "input device removed");
            }
            _ => {}
        }
    }

    /// End every touch contact, including those in already completed frames.
    pub(crate) fn cancel_touch_input(&mut self) {
        let contacts = std::mem::take(&mut self.touch_contacts);
        if let Some(touch) = self.seat.get_touch() {
            contacts.cancel(&touch, self);
        }
    }

    /// Balance physical keys before suspending libinput, which may never send
    /// their releases. A later press starts a fresh policy decision. Locking
    /// does not suspend input, so it retains the ledger until real releases.
    pub(crate) fn reset_keyboard_input(&mut self) {
        self.cancel_key_repeat();
        let held = self.keyboard_presses.take();
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let time = self.start_time.elapsed().as_millis() as u32;
        for (code, forwarded) in held {
            keyboard.input::<(), _>(
                self,
                code.into(),
                KeyState::Released,
                SERIAL_COUNTER.next_serial(),
                time,
                |_, _, _| {
                    if forwarded {
                        FilterResult::Forward
                    } else {
                        FilterResult::Intercept(())
                    }
                },
            );
        }
    }

    /// Shared relative-motion pointer processing used by the real input path
    /// (udev/libinput deltas) and the hand-rolled virtual pointer
    /// (`zwlr_virtual_pointer_v1` motion). Forwards relative motion (games
    /// read deltas even while locked), then applies pointer
    /// lock/confinement before emitting absolute motion.
    pub fn pointer_relative_motion(
        &mut self,
        delta: Point<f64, Logical>,
        delta_unaccel: Point<f64, Logical>,
        time_msec: u32,
        utime: u64,
    ) {
        self.absolute_pointer_motion.reset();
        let mut proposed = self.pointer_location + delta;
        proposed = self.clamp_to_outputs(proposed);
        // One hit test for the pre-move position serves both the constraint
        // check and the relative-motion focus.
        let under_current = self.surface_under(self.pointer_location);
        // Apply any active pointer lock/confinement before moving.
        let (new_pos, locked) = self.constrain_pointer(under_current.as_ref(), proposed);

        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };

        // Relative motion always flows -- this is the whole point of
        // the relative-pointer protocol for pointer-lock games, which
        // read deltas while the cursor itself stays parked.
        pointer.relative_motion(
            self,
            under_current,
            &RelativeMotionEvent {
                delta,
                delta_unaccel,
                utime,
            },
        );

        if locked {
            // Cursor stays put; no absolute motion is sent so the
            // client's pointer never leaves its locked position.
            pointer.frame(self);
            return;
        }

        let old_pos = self.pointer_location;
        self.pointer_location = new_pos;
        crate::automation_observe::set_pointer_position(new_pos.x, new_pos.y);
        // The cursor moved: repaint the heads it left and entered.
        self.schedule_redraw_at(&[old_pos, new_pos]);
        let serial = SERIAL_COUNTER.next_serial();
        let under = self.surface_under(new_pos);
        pointer.motion(
            self,
            under.clone(),
            &MotionEvent {
                location: new_pos,
                serial,
                time: time_msec,
            },
        );
        // Activate a constraint the pointer just entered (focus-driven).
        self.activate_pointer_constraint_if_entered(&under);
        pointer.frame(self);
    }

    /// Shared absolute-motion pointer processing (winit absolute motion and
    /// `zwlr_virtual_pointer_v1` motion_absolute). Synthesizes a relative
    /// delta from consecutive positions so the relative-pointer protocol
    /// still works, then applies constraints.
    pub(crate) fn pointer_absolute_motion(
        &mut self,
        source: AbsolutePointerSource,
        proposed: Point<f64, Logical>,
        time_msec: u32,
        utime: u64,
    ) {
        self.pointer_absolute_motion_with_target(source, proposed, time_msec, utime, None);
    }

    /// Reuse a tablet's hit test when constraints leave its position intact.
    /// Some(None) records a known empty target and avoids another hit test.
    fn pointer_absolute_motion_with_target(
        &mut self,
        source: AbsolutePointerSource,
        proposed: Point<f64, Logical>,
        time_msec: u32,
        utime: u64,
        precomputed_target: Option<SurfaceTarget>,
    ) {
        let under_current = self.surface_under(self.pointer_location);
        // Keep the cursor in the output layout while retaining the original
        // device samples below for relative motion under a lock/confinement.
        let clamped = self.clamp_to_outputs(proposed);
        let (new_pos, locked) = self.constrain_pointer(under_current.as_ref(), clamped);

        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };

        // Keep sampling even while locked/confined: the logical cursor may
        // stay parked or hit an edge, but device motion must not accumulate
        // against that parked position. The first sample only establishes
        // a baseline; it still drives ordinary absolute pointer motion.
        let delta = self.absolute_pointer_motion.sample(source, proposed);
        pointer.relative_motion(
            self,
            under_current,
            &RelativeMotionEvent {
                delta,
                delta_unaccel: delta,
                utime,
            },
        );

        if locked {
            pointer.frame(self);
            return;
        }

        let old_pos = self.pointer_location;
        self.pointer_location = new_pos;
        crate::automation_observe::set_pointer_position(new_pos.x, new_pos.y);
        // The cursor moved: repaint the heads it left and entered.
        self.schedule_redraw_at(&[old_pos, new_pos]);
        let serial = SERIAL_COUNTER.next_serial();
        let under = precomputed_target
            .filter(|_| new_pos == proposed)
            .unwrap_or_else(|| self.surface_under(new_pos));
        pointer.motion(
            self,
            under.clone(),
            &MotionEvent {
                location: new_pos,
                serial,
                time: time_msec,
            },
        );
        self.activate_pointer_constraint_if_entered(&under);
        pointer.frame(self);
    }

    /// Shared axis (scroll) processing: submit a fully-built frame to the
    /// pointer. Used by the real input path and the virtual pointer.
    pub fn pointer_axis_frame(&mut self, frame: AxisFrame) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    /// Shared button processing (real pointer buttons and
    /// `zwlr_virtual_pointer_v1` button). Runs the same focus/raise and
    /// super+drag move/resize logic as a physical click so virtual clicks
    /// behave identically.
    pub(crate) fn pointer_button_event(
        &mut self,
        source: PointerButtonSource,
        button: u32,
        button_state: ButtonState,
        time_msec: u32,
    ) {
        self.pointer_button_event_with_hit(source, button, button_state, time_msec, None);
    }

    fn pointer_button_event_with_hit(
        &mut self,
        source: PointerButtonSource,
        button: u32,
        button_state: ButtonState,
        time_msec: u32,
        hit: Option<Option<&SurfaceHit>>,
    ) {
        if self.locked
            && button_state == ButtonState::Pressed
            && !matches!(source, PointerButtonSource::Device(_))
        {
            return;
        }
        if !self.pointer_buttons.update(source, button, button_state) {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };

        let serial = SERIAL_COUNTER.next_serial();

        if ButtonState::Pressed == button_state
            && !pointer.is_grabbed()
            && let Some((id, window)) =
                self.focus_surface_under(pointer.current_location(), serial, hit)
        {
            // Super+drag on a floating window: left = move,
            // right = resize from the bottom-right corner.
            // The grab consumes the click (Focus::Clear) but
            // the press is still forwarded through
            // pointer.button below so current_pressed()
            // tracks the drag button.
            if self.floating_ids.contains(&id)
                && !self.locked
                && !pointer.is_grabbed()
                && keyboard.modifier_state().logo
                && (button == BTN_LEFT || button == BTN_RIGHT)
                && let Some(rect) = self.space.element_geometry(&window)
            {
                let start_data = smithay::input::pointer::GrabStartData {
                    focus: None,
                    button,
                    location: pointer.current_location(),
                };
                self.raise_window_for_drag(&window);
                self.schedule_redraw();
                if button == BTN_LEFT {
                    let grab = crate::grabs::MoveSurfaceGrab {
                        start_data,
                        window,
                        initial_window_location: rect.loc,
                    };
                    pointer.set_grab(self, grab, serial, smithay::input::pointer::Focus::Clear);
                } else {
                    let grab = crate::grabs::ResizeSurfaceGrab::start(
                        start_data,
                        window,
                        crate::grabs::ResizeEdge::BOTTOM_RIGHT,
                        rect,
                    );
                    pointer.set_grab(self, grab, serial, smithay::input::pointer::Focus::Clear);
                }
                self.begin_geometry_grab(id);
                pointer.button(
                    self,
                    &ButtonEvent {
                        button,
                        state: button_state,
                        serial,
                        time: time_msec,
                    },
                );
                pointer.frame(self);
                return;
            }
        };

        pointer.button(
            self,
            &ButtonEvent {
                button,
                state: button_state,
                serial,
                time: time_msec,
            },
        );
        if button_state == ButtonState::Released {
            let under = self.surface_under(self.pointer_location);
            self.activate_pointer_constraint_if_entered(&under);
        }
        pointer.frame(self);
    }

    /// Release presses owned by vanished/cancelled producers. The ordinary
    /// release path also ends implicit and compositor move/resize grabs.
    pub(crate) fn release_pointer_buttons(
        &mut self,
        matches: impl Fn(&PointerButtonSource) -> bool,
    ) {
        let time = self.start_time.elapsed().as_millis() as u32;
        while let Some((source, code)) = self
            .pointer_buttons
            .0
            .iter()
            .rfind(|(source, _)| matches(source))
            .cloned()
        {
            self.pointer_button_event(source, code, ButtonState::Released, time);
        }
    }

    /// Map touch, tablet and absolute-pointer events through the same device
    /// association, output transform, logical scale and global output origin.
    fn absolute_input_position<I: InputBackend>(
        &self,
        event: &impl AbsolutePositionEvent<I>,
    ) -> Option<Point<f64, Logical>> {
        self.absolute_input_position_for(&event.device().id(), event)
    }

    /// Same, for callers that already hold the device id and reuse it, so
    /// the id string is allocated once per event.
    fn absolute_input_position_for<I: InputBackend>(
        &self,
        id: &str,
        event: &impl AbsolutePositionEvent<I>,
    ) -> Option<Point<f64, Logical>> {
        self.absolute_inputs
            .position(&self.space, id, event.position_transformed((1, 1).into()))
    }

    /// Clicks, taps and stylus tips share hit-testing and Scheme focus policy.
    /// Some(None) records a known miss.
    fn focus_surface_under(
        &mut self,
        location: Point<f64, Logical>,
        serial: smithay::utils::Serial,
        hit: Option<Option<&SurfaceHit>>,
    ) -> Option<(u64, Window)> {
        use smithay::wayland::shell::wlr_layer::{KeyboardInteractivity, Layer};

        if self.locked {
            let root = match hit {
                Some(hit) => hit.and_then(|hit| self.lock_input_root(&hit.target.0)),
                None => self.lock_root_at(location),
            };
            if let Some(surface) = root {
                self.set_keyboard_focus(Some(surface), serial);
            }
            return None;
        }
        self.seat.get_keyboard()?;
        if let Some(surface) = self.exclusive_layer_focus() {
            self.set_keyboard_focus(Some(surface), serial);
            return None;
        }
        let computed;
        let hit = match hit {
            Some(hit) => hit?,
            None => {
                computed = self.surface_hit(location)?;
                &computed
            }
        };
        match &hit.owner {
            SurfaceOwner::Layer(layer) => {
                let state = layer.cached_state();
                if state.keyboard_interactivity == KeyboardInteractivity::OnDemand
                    || (state.keyboard_interactivity == KeyboardInteractivity::Exclusive
                        && matches!(state.layer, Layer::Top | Layer::Overlay))
                {
                    self.set_keyboard_focus(Some(layer.wl_surface().clone()), serial);
                }
                None
            }
            SurfaceOwner::Window(window) => {
                let id = self.id_for_window(window)?;
                // Scheme can synchronously move or remove the hit window.
                guile::on_pointer_focus(id);
                self.windows.get(&id).map(|window| (id, window.clone()))
            }
            SurfaceOwner::Lock => None,
        }
    }

    /// Tablet tool axis (motion + pressure/tilt/distance/etc.). Transforms the
    /// absolute tool position into global space, always keeps the visible
    /// cursor following the stylus, and either delivers a real tablet motion to
    /// a tablet-aware client or emulates pointer motion for a tablet-unaware
    /// one. The tablet/tool must already be registered (tablet from
    /// DeviceAdded, tool from proximity) for the tablet path; otherwise this is
    /// pure pointer emulation.
    fn on_tablet_tool_axis<I: InputBackend>(&mut self, event: &impl TabletToolAxisEvent<I>) {
        let device_id = event.device().id();
        let Some(location) = self.absolute_input_position_for(&device_id, event) else {
            return;
        };
        let tablet_seat = self.seat.tablet_seat();
        let tablet = tablet_seat.get_tablet(&TabletDescriptor::from(&event.device()));
        let tool = tablet_seat.get_tool(&event.tool());
        let under = self.surface_under(location);
        // Decide against the surface's client *before* handing `under` to
        // motion() (which consumes it).
        let aware = tablet.is_some()
            && tool.is_some()
            && under
                .as_ref()
                .map(|(s, _)| self.client_is_tablet_aware(s))
                .unwrap_or(false);

        let route = if let (Some(tablet), Some(tool)) = (tablet, tool) {
            // Queue the axes so they ride the next motion frame (the tool
            // handle batches pending axes until motion is emitted).
            if event.pressure_has_changed() {
                tool.pressure(event.pressure());
            }
            if event.distance_has_changed() {
                tool.distance(event.distance());
            }
            if event.tilt_has_changed() {
                tool.tilt(event.tilt());
            }
            if event.slider_has_changed() {
                tool.slider_position(event.slider_position());
            }
            if event.rotation_has_changed() {
                tool.rotation(event.rotation());
            }
            if event.wheel_has_changed() {
                tool.wheel(event.wheel_delta(), event.wheel_delta_discrete());
            }
            let serial = SERIAL_COUNTER.next_serial();
            // motion() internally drives proximity_in/out; delivery to the
            // client is a no-op when it never bound the tool.
            tool.motion(location, under.clone(), &tablet, serial, event.time_msec());
            tool_route(true, aware)
        } else {
            tool_route(false, false)
        };

        match route {
            ToolRoute::Tablet => {
                // Tablet-aware client owns the tool events; move only the
                // visible cursor (no wl_pointer events, which would double up).
                self.absolute_pointer_motion.reset();
                let old_pos = self.pointer_location;
                self.pointer_location = location;
                crate::automation_observe::set_pointer_position(location.x, location.y);
                self.schedule_redraw_at(&[old_pos, location]);
            }
            ToolRoute::Pointer => {
                // Emulate the pointer so the stylus points in unaware apps.
                // This reuses the shared pointer path, so the cursor follows and
                // hover/enter-leave are delivered; constraints only ever apply
                // to real pointer focus, which a stylus never grabs.
                self.pointer_absolute_motion_with_target(
                    AbsolutePointerSource::Tablet(device_id),
                    location,
                    event.time_msec(),
                    event.time(),
                    Some(under),
                );
            }
        }
    }

    /// Tablet tool proximity in/out. On the first proximity-in the tool is
    /// registered with the seat (per the protocol, tools are advertised on
    /// use), and the tablet is ensured to exist (winit has no DeviceAdded
    /// tablet). Proximity-out notifies the focused client the tool left.
    fn on_tablet_tool_proximity<I: InputBackend>(
        &mut self,
        event: &impl TabletToolProximityEvent<I>,
    ) {
        let tablet_seat = self.seat.tablet_seat();
        let dh = self.display_handle.clone();
        self.absolute_pointer_motion.reset();
        let tablet_desc = TabletDescriptor::from(&event.device());
        // Idempotent: ensures a tablet exists even under winit / before a
        // DeviceAdded was seen for it.
        tablet_seat.add_tablet::<Self>(&dh, &tablet_desc);

        match event.state() {
            ProximityState::In => {
                let tool = tablet_seat.get_tool(&event.tool()).unwrap_or_else(|| {
                    let tool = tablet_seat.add_tool::<Self>(self, &dh, &event.tool());
                    self.tablet_clients.tool_added();
                    tool
                });
                // proximity_in requires a focused surface and an initial
                // motion; drive it through motion() when a surface is under the
                // tool so the client gets proximity_in + motion in one go.
                if let Some(location) = self.absolute_input_position(event) {
                    let under = self.surface_under(location);
                    if let Some(tablet) = tablet_seat.get_tablet(&tablet_desc) {
                        let serial = SERIAL_COUNTER.next_serial();
                        tool.motion(location, under, &tablet, serial, event.time_msec());
                    }
                }
            }
            ProximityState::Out => {
                if let Some(tool) = tablet_seat.get_tool(&event.tool()) {
                    tool.proximity_out(event.time_msec());
                }
            }
        }
    }

    /// Tablet tool tip down/up. Tip-down focuses the toplevel under the tool
    /// (tap-to-focus, like touch and click), then either sends a real tablet
    /// tip event to a tablet-aware client or emulates a BTN_LEFT press. Tip-up
    /// mirrors it so an emulated button is always released.
    fn on_tablet_tool_tip<I: InputBackend>(&mut self, event: &impl TabletToolTipEvent<I>) {
        let tablet_seat = self.seat.tablet_seat();
        let tool = tablet_seat.get_tool(&event.tool());
        let serial = SERIAL_COUNTER.next_serial();
        match event.tip_state() {
            TabletToolTipState::Down => {
                // The tool sits at the cursor (kept following the stylus by
                // the axis arm). The route is decided at tip-down and
                // remembered in `stylus_tip_emulated`: tip-up must release
                // iff the press was emulated, even if awareness or the
                // surface under the tool changes mid-stroke -- recomputing on
                // tip-up could leave a stuck emulated button.
                let location = self.pointer_location;
                let hit = self.surface_hit(location);
                let aware = hit
                    .as_ref()
                    .is_some_and(|hit| self.client_is_tablet_aware(&hit.target.0));
                let route = tool_route(tool.is_some(), aware);
                // Pointer emulation performs the focus step in the button path.
                if route == ToolRoute::Tablet {
                    self.focus_surface_under(location, serial, Some(hit.as_ref()));
                }
                if let Some(tool) = tool.as_ref() {
                    tool.tip_down(serial, event.time_msec());
                }
                self.stylus_tip_emulated = route == ToolRoute::Pointer;
                if self.stylus_tip_emulated {
                    // Tablet-only motion can move the visible cursor without
                    // moving the wl_pointer. Reuse a hit only at its location.
                    let pointer_hit = self
                        .seat
                        .get_pointer()
                        .filter(|pointer| pointer.current_location() == location)
                        .map(|_| hit.as_ref());
                    self.pointer_button_event_with_hit(
                        PointerButtonSource::Tablet(event.device().id()),
                        BTN_LEFT,
                        ButtonState::Pressed,
                        event.time_msec(),
                        pointer_hit,
                    );
                }
            }
            TabletToolTipState::Up => {
                if let Some(tool) = tool.as_ref() {
                    tool.tip_up(event.time_msec());
                }
                if self.stylus_tip_emulated {
                    self.stylus_tip_emulated = false;
                    self.pointer_button_event(
                        PointerButtonSource::Tablet(event.device().id()),
                        BTN_LEFT,
                        ButtonState::Released,
                        event.time_msec(),
                    );
                }
            }
        }
    }

    /// Tablet tool barrel button. Delivered to tablet-aware clients as a tool
    /// button; there is no sensible pointer mapping for a stylus barrel button,
    /// so unaware clients simply don't see it (no-op when no tool resource).
    fn on_tablet_tool_button<I: InputBackend>(&mut self, event: &impl TabletToolButtonEvent<I>) {
        let tablet_seat = self.seat.tablet_seat();
        if let Some(tool) = tablet_seat.get_tool(&event.tool()) {
            let serial = SERIAL_COUNTER.next_serial();
            tool.button(
                event.button(),
                event.button_state(),
                serial,
                event.time_msec(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AbsolutePointerMotion, AbsolutePointerSource, DEFAULT_EMERGENCY_EXIT, KeyboardPresses,
        ToolRoute, emergency_exit_binding, emergency_exit_matches, modifier_bitmask, tool_route,
        xkb,
    };

    #[test]
    fn physical_releases_keep_the_first_press_decision() {
        let mut keys = KeyboardPresses::default();
        keys.press(30, true);
        keys.press(42, false);
        // Policy can change while a key is held, including repeated presses.
        keys.press(30, false);
        keys.press(42, true);
        assert!(keys.release(30));
        assert!(!keys.release(42));
        assert!(!keys.release(30));
        assert!(!keys.release(99));
        keys.press(42, true);
        assert!(keys.release(42));
    }

    #[test]
    fn input_reset_balances_old_keys_and_starts_new_decisions() {
        let mut keys = KeyboardPresses::default();
        keys.press(30, true);
        keys.press(42, false);
        let mut releases: Vec<_> = keys.take().collect();
        releases.sort_unstable();
        assert_eq!(releases, [(30, true), (42, false)]);
        assert_eq!(keys.held(30), None);
        assert_eq!(keys.held(42), None);
        assert!(!keys.release(30));
        keys.press(30, false);
        assert!(!keys.release(30));
        keys.press(42, true);
        assert!(keys.release(42));
    }

    #[test]
    fn emergency_exit_requires_the_configured_chord() {
        for sym in [xkb::KEY_BackSpace, xkb::KEY_Terminate_Server] {
            assert!(emergency_exit_matches(DEFAULT_EMERGENCY_EXIT, 12, sym));
            for mods in [0, 4, 8, 13, 76] {
                assert!(!emergency_exit_matches(DEFAULT_EMERGENCY_EXIT, mods, sym));
            }
            assert!(!emergency_exit_matches(0, 12, sym));
        }
        let binding = emergency_exit_binding(4 | 8 | 1, "F12").unwrap();
        assert!(emergency_exit_matches(binding, 13, xkb::KEY_F12));
        assert!(!emergency_exit_matches(binding, 12, xkb::KEY_F12));
        assert!(!emergency_exit_matches(binding, 13, xkb::KEY_BackSpace));
        assert!(!emergency_exit_matches(
            binding,
            13,
            xkb::KEY_Terminate_Server
        ));
        assert_eq!(
            emergency_exit_binding(12, "BackSpace"),
            Some(DEFAULT_EMERGENCY_EXIT)
        );
        assert_eq!(
            emergency_exit_binding(0, "Page_Up"),
            emergency_exit_binding(0, "Prior")
        );
        for name in ["", "NoSymbol", "backspace", "Retrun", "F12\0ignored"] {
            assert_eq!(emergency_exit_binding(12, name), None);
        }
        assert_eq!(emergency_exit_binding(2, "F12"), None);
        assert_eq!(emergency_exit_binding(u32::MAX, "F12"), None);
    }

    #[test]
    fn absolute_deltas_follow_samples_while_cursor_is_parked() {
        let mut motion = AbsolutePointerMotion::default();
        let device = AbsolutePointerSource::Device("winit".into());
        assert_eq!(
            motion.sample(device.clone(), (50.0, 50.0).into()),
            (0.0, 0.0).into()
        );
        assert_eq!(
            motion.sample(device.clone(), (60.0, 50.0).into()),
            (10.0, 0.0).into()
        );
        assert_eq!(
            motion.sample(device.clone(), (70.0, 50.0).into()),
            (10.0, 0.0).into()
        );
        assert_eq!(
            motion.sample(device.clone(), (70.0, 50.0).into()),
            (0.0, 0.0).into()
        );
        assert_eq!(
            motion.sample(device, (65.0, 45.0).into()),
            (-5.0, -5.0).into()
        );
    }

    #[test]
    fn switching_absolute_devices_does_not_generate_a_jump() {
        let mut motion = AbsolutePointerMotion::default();
        let first = AbsolutePointerSource::Device("first".into());
        let second = AbsolutePointerSource::Device("second".into());
        motion.sample(first.clone(), (10.0, 10.0).into());
        assert_eq!(
            motion.sample(second.clone(), (900.0, 500.0).into()),
            (0.0, 0.0).into()
        );
        assert_eq!(
            motion.sample(second, (901.0, 502.0).into()),
            (1.0, 2.0).into()
        );
        assert_eq!(motion.sample(first, (12.0, 12.0).into()), (0.0, 0.0).into());
    }

    #[test]
    fn resetting_absolute_samples_does_not_generate_a_jump() {
        let mut motion = AbsolutePointerMotion::default();
        let device = AbsolutePointerSource::Device("winit".into());
        motion.sample(device.clone(), (50.0, 50.0).into());
        motion.reset();
        assert_eq!(
            motion.sample(device.clone(), (900.0, 700.0).into()),
            (0.0, 0.0).into()
        );
        assert_eq!(
            motion.sample(device, (905.0, 695.0).into()),
            (5.0, -5.0).into()
        );
    }

    #[test]
    fn modifier_translation_matches_the_scheme_contract() {
        assert_eq!(modifier_bitmask(false, false, false, false), 0);
        assert_eq!(modifier_bitmask(true, false, false, false), 1);
        assert_eq!(modifier_bitmask(false, true, true, false), 4 | 8);
        assert_eq!(modifier_bitmask(true, true, true, true), 1 | 4 | 8 | 64);
    }

    #[test]
    fn tablet_tool_routes_to_tablet_only_when_registered_and_aware() {
        // The real tablet protocol is used only when a tool resource exists and
        // the focused client has bound it.
        assert_eq!(tool_route(true, true), ToolRoute::Tablet);
        // A tablet-unaware client (bound no tool) falls back to the pointer,
        // so the stylus still points and clicks.
        assert_eq!(tool_route(true, false), ToolRoute::Pointer);
        // No registered tool yet (proximity not seen) is pure pointer emulation,
        // regardless of the awareness flag.
        assert_eq!(tool_route(false, false), ToolRoute::Pointer);
        assert_eq!(tool_route(false, true), ToolRoute::Pointer);
    }
}
