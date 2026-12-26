// SPDX-License-Identifier: MIT

use smithay::wayland::seat::WaylandFocus;
use std::{
    collections::VecDeque,
    ffi::OsString,
    sync::{Arc, Mutex},
    time::Duration,
};

use smithay::{
    desktop::{LayerSurface, PopupManager, Space, WeakWindow, Window, WindowSurfaceType},
    input::{
        Seat, SeatState,
        keyboard::{XkbConfig, xkb},
    },
    reexports::{
        calloop::{
            EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction,
            channel::Event as ChannelEvent, generic::Generic,
        },
        wayland_server::{
            Display, DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER},
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        fractional_scale::FractionalScaleManagerState,
        idle_inhibit::IdleInhibitManagerState,
        output::OutputManagerState,
        selection::data_device::DataDeviceState,
        session_lock::{LockSurface, SessionLockManagerState},
        shell::xdg::XdgShellState,
        shm::ShmState,
        socket::ListeningSocketSource,
        viewporter::ViewporterState,
    },
};

use crate::guile::{self, WmCommand};
use crate::input::{PointerButtonSource, PointerButtons};
use crate::synthetic_keymap::{Lookup, SyntheticKeymaps, SyntheticLayout};

mod takeover;

struct KeyboardLayoutSnapshot {
    keymap: usize,
    active: usize,
    names: Arc<[String]>,
}

impl KeyboardLayoutSnapshot {
    fn update(
        previous: Option<&Self>,
        keymap: usize,
        active: usize,
        read_names: impl FnOnce() -> Arc<[String]>,
    ) -> Option<Self> {
        let names = match previous.filter(|previous| previous.keymap == keymap) {
            Some(previous) if previous.active == active => return None,
            Some(previous) => Arc::clone(&previous.names),
            None => read_names(),
        };
        Some(Self {
            keymap,
            active,
            names,
        })
    }
}

#[derive(Debug)]
enum SyntheticAction {
    Key {
        code: u32,
        pressed: bool,
    },
    ChordKey {
        code: u32,
        pressed: bool,
        mods: u32,
    },
    Button {
        code: u32,
        pressed: bool,
    },
    // Button owned by the fixed manual source, so a later wm-button-release
    // (a separate command with its own sequence) balances wm-button-press.
    ManualButton {
        code: u32,
        pressed: bool,
    },
    // Absolute and relative pointer motion; queued so drags and batched warps
    // stay ordered against queued synthetic clicks and keys.
    Move {
        x: f64,
        y: f64,
    },
    // Window-relative pointer motion resolved against live geometry at
    // dispatch time, refusing to land outside or over an occluding client.
    MoveInWindow {
        window_id: u64,
        rx: f64,
        ry: f64,
    },
    MoveRel {
        dx: f64,
        dy: f64,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    Unicode {
        ch: char,
    },
    // Re-sends a motion frame at the current pointer position. Queued ahead
    // of clicks so hover-sensitive clients (custom React controls) see
    // hover->settle->press instead of a press out of nowhere.
    Hover,
    // No-op pacing/settle boundary inside a structured input sequence.
    Wait,
    // Starts activity observation for an adaptive `wait-quiet` input sequence
    // before its first step dispatches, so fast repaints during step pacing
    // are not missed when FinishSequence arms the quiet window.
    BeginActivityTrack {
        window_id: u64,
        target_parent: Option<u64>,
        target_pid: Option<u32>,
    },
    // Terminal barrier for `WmCommand::InputSequence`: runs once every prior
    // step and settle delay elapsed, either completing the automation token
    // immediately, arming adaptive quiet-settle, or handing it to a trailing
    // screenshot capture.
    FinishSequence {
        token: u64,
        window_id: u64,
        target_parent: Option<u64>,
        target_pid: Option<u32>,
        step_count: u32,
        settle_ms: u64,
        wait_quiet_ms: u64,
        screenshot: Option<crate::guile::SequenceScreenshot>,
    },
}

/// Activity observed while an adaptive `wait-quiet` sequence is dispatching
/// its steps, carried into `PendingQuietSettle` when `FinishSequence` runs.
struct ActiveSequenceActivity {
    sequence: u64,
    window_id: u64,
    target_parent: Option<u64>,
    target_pid: Option<u32>,
    saw_activity: bool,
}

/// Active compositor-native adaptive quiet-settle barrier for `send-input!`.
struct PendingQuietSettle {
    token: u64,
    window_id: u64,
    target_parent: Option<u64>,
    target_pid: Option<u32>,
    step_count: u32,
    screenshot: Option<crate::guile::SequenceScreenshot>,
    quiet_ms: u64,
    deadline: std::time::Instant,
    saw_activity: bool,
    timer: Option<smithay::reexports::calloop::RegistrationToken>,
}

/// Returns true when a committed damage bounding box is small enough to be a
/// blinking text cursor at 1x or 2x scale, so ambient caret blinks do not
/// keep adaptive quiet-settle waiting indefinitely.
pub(crate) fn is_caret_only_damage_rect(w: i32, h: i32) -> bool {
    w > 0 && h > 0 && w <= 8 && h <= 48
}

/// Restricts adaptive quiet-settle observation to the visible target window,
/// its transient parent/child chain, or a same-PID window that currently
/// holds live seat keyboard focus (never inactive/hidden same-PID windows).
#[allow(clippy::too_many_arguments)]
fn quiet_settle_window_relevant(
    target_id: u64,
    target_parent: Option<u64>,
    target_pid: Option<u32>,
    wid: u64,
    w_parent: Option<u64>,
    w_pid: Option<u32>,
    w_visible: bool,
    live_focused: Option<u64>,
    is_unmap: bool,
) -> bool {
    let active_or_closing = w_visible || is_unmap;
    if !active_or_closing {
        return false;
    }
    if wid == target_id || target_parent == Some(wid) || w_parent == Some(target_id) {
        return true;
    }
    target_pid.is_some_and(|pid| w_pid == Some(pid))
        && (live_focused == Some(wid) || (is_unmap && live_focused == Some(target_id)))
}

/// Authorizes `(screenshot . focused)` after `send-input!` against the live
/// seat keyboard focus, allowing only the target window, its transient
/// parent (after a modal dialog closes), a transient child dialog, or a
/// same-PID sibling/parent window snapshotted before the sequence ran.
fn focused_capture_target_allowed(
    window_id: u64,
    target_parent: Option<u64>,
    target_pid: Option<u32>,
    focused_id: u64,
    focused_parent: Option<u64>,
    focused_pid: Option<u32>,
) -> bool {
    focused_id == window_id
        || target_parent == Some(focused_id)
        || focused_parent == Some(window_id)
        || target_pid.is_some_and(|pid| focused_pid == Some(pid))
}

/// Placement hints reported by `wm-window-hints`.
pub(crate) struct WindowHints {
    pub parent: Option<u64>,
    /// `normal`, `dialog`, `utility`, `splash` or `other`.
    pub kind: &'static str,
    pub size: Option<(i32, i32)>,
}

/// Owner of buttons held by `wm-button-press` until `wm-button-release`.
/// Sequence numbers start at 1, so 0 never collides with a queued gesture.
const MANUAL_BUTTON_SOURCE: PointerButtonSource = PointerButtonSource::Synthetic(0);

/// evdev code for the 1/2/3 button numbering shared with `wm-click`.
fn synthetic_button_code(button: u32) -> u32 {
    const CODES: [u32; 3] = [0x110, 0x112, 0x111]; // BTN_LEFT/MIDDLE/RIGHT
    CODES[(button - 1) as usize]
}

#[derive(Debug)]
struct QueuedSyntheticAction {
    sequence: u64,
    action: SyntheticAction,
    delay_after_ms: u64,
    // Outer None means unpinned; Some(None) pins the absence of focus too.
    keyboard_focus: Option<Option<WlSurface>>,
    // When set (`send-input!`), pointer/scroll/keyboard steps verify live
    // target ownership and seat cleanliness before dispatch.
    target_window: Option<u64>,
    // True on the final low-level action of one `send-input!` InputStep.
    completes_step: bool,
}

/// MIME types the compositor offers for the text it owns (clipboard,
/// primary selection, synthetic paste).
const TEXT_MIME_TYPES: [&str; 3] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];

fn text_mime_types() -> Vec<String> {
    TEXT_MIME_TYPES.iter().map(|m| m.to_string()).collect()
}

/// The mapped window whose root `wl_surface` is `surface`: an xdg toplevel's
/// surface, or an X11 window's once the xwayland-shell association happened.
/// The one lookup behind every "which window owns this surface" question
/// (commit routing, popups, grabs, activation).
pub fn window_for_surface(surface: &WlSurface) -> Option<Window> {
    smithay::wayland::compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<SurfaceWindow>()?
            .0
            .lock()
            .unwrap()
            .as_ref()?
            .upgrade()
    })
}

// Weak ownership avoids a surface -> Window -> surface reference cycle.
// Clear explicitly on unmap: a grab may still retain a strong Window handle.
#[derive(Default)]
struct SurfaceWindow(Mutex<Option<WeakWindow>>);

pub(crate) fn remember_surface_window(window: &Window) {
    if let Some(surface) = window.wl_surface() {
        smithay::wayland::compositor::with_states(&surface, |states| {
            states.data_map.insert_if_missing(SurfaceWindow::default);
            *states
                .data_map
                .get::<SurfaceWindow>()
                .unwrap()
                .0
                .lock()
                .unwrap() = Some(window.downgrade());
        });
    }
}

pub(crate) fn forget_surface_window(window: &Window) {
    if let Some(surface) = window.wl_surface() {
        smithay::wayland::compositor::with_states(&surface, |states| {
            if let Some(cached) = states.data_map.get::<SurfaceWindow>() {
                let mut cached = cached.0.lock().unwrap();
                if cached.as_ref().and_then(WeakWindow::upgrade).as_ref() == Some(window) {
                    *cached = None;
                }
            }
        });
    }
}

/// Prefer the largest overlap, keeping output order on ties or offscreen.
pub(crate) fn largest_output_overlap<T>(
    root: Rectangle<i32, Logical>,
    outputs: impl IntoIterator<Item = (T, Rectangle<i32, Logical>)>,
) -> Option<T> {
    outputs
        .into_iter()
        .enumerate()
        .max_by_key(|(index, (_, bounds))| {
            let area = bounds.intersection(root).map_or(0, |intersection| {
                i64::from(intersection.size.w) * i64::from(intersection.size.h)
            });
            (area, std::cmp::Reverse(*index))
        })
        .map(|(_, (output, _))| output)
}

/// Shared scene/input policy: fullscreen covers desktop panels and the
/// tiling border, but Overlay-layer surfaces (notifications/OSD) stay above.
/// Ignore fullscreen windows parked off this output by the layout.
pub(crate) fn output_has_fullscreen(
    space: &Space<Window>,
    output: Rectangle<i32, Logical>,
) -> bool {
    use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
    space.elements().any(|window| {
        let fullscreen = window.x11_surface().is_some_and(|x| x.is_fullscreen())
            || window.toplevel().is_some_and(|t| {
                t.with_committed_state(|s| s.is_some_and(|s| s.states.contains(State::Fullscreen)))
            });
        fullscreen
            && space
                .element_geometry(window)
                .is_some_and(|g| g.overlaps(output))
    })
}

type SurfaceTarget = (WlSurface, Point<f64, Logical>);

pub(crate) enum SurfaceOwner<W = Window, L = LayerSurface> {
    Lock,
    Window(W),
    Layer(L),
}

pub(crate) struct SurfaceHit {
    pub(crate) target: SurfaceTarget,
    pub(crate) owner: SurfaceOwner,
}

fn upper_layer_hit<T>(
    mut hit: impl FnMut(smithay::wayland::shell::wlr_layer::Layer) -> Option<T>,
    fullscreen: impl FnOnce() -> bool,
) -> Option<T> {
    use smithay::wayland::shell::wlr_layer::Layer;

    hit(Layer::Overlay).or_else(|| hit(Layer::Top).filter(|_| !fullscreen()))
}

/// Clamp a point to the nearest mapped output.  Treating outputs as a summed
/// horizontal strip breaks for negative origins, vertical arrangements and
/// gaps, so keep this calculation independent and table-testable.
/// How far inside an output's far edge a clamped pointer lands.
const EDGE_INSET: f64 = 1e-3;

pub(crate) fn clamp_point_to_rectangles(
    pos: Point<f64, Logical>,
    rectangles: impl IntoIterator<Item = Rectangle<i32, Logical>>,
) -> Point<f64, Logical> {
    let (x, y) = pos.into();
    let mut nearest: Option<(f64, Point<f64, Logical>)> = None;

    for rectangle in rectangles {
        let rectangle = rectangle.to_f64();
        if rectangle.contains(pos) {
            return pos;
        }
        let left = rectangle.loc.x;
        let top = rectangle.loc.y;
        let right = left + rectangle.size.w;
        let bottom = top + rectangle.size.h;
        // Rectangle::contains is exclusive on the far edges, so clamp
        // strictly inside: a pointer parked exactly on `right`/`bottom`
        // would belong to no output and no head would draw the cursor.
        let inside = |v: f64, lo: f64, hi: f64| v.clamp(lo, (hi - EDGE_INSET).max(lo));
        let candidate: Point<f64, Logical> =
            (inside(x, left, right), inside(y, top, bottom)).into();
        let dx = candidate.x - x;
        let dy = candidate.y - y;
        let distance = dx * dx + dy * dy;
        if nearest
            .as_ref()
            .is_none_or(|(best_distance, _)| distance < *best_distance)
        {
            nearest = Some((distance, candidate));
        }
    }

    nearest.map_or(pos, |(_, point)| point)
}

/// Choose the output whose scene and scale a screenshot captures. A targeted
/// window uses its largest intersection with an enabled output; the pointer
/// only selects an output for untargeted captures. A parked/offscreen window
/// has no capture source. Ties preserve output order for predictable behavior.
fn screenshot_output_index(
    pointer: Point<f64, Logical>,
    window: Option<Rectangle<i32, Logical>>,
    outputs: &[Rectangle<i32, Logical>],
) -> Option<usize> {
    match window {
        Some(window) => outputs
            .iter()
            .enumerate()
            .filter_map(|(index, output)| {
                let intersection = output.intersection(window)?;
                let area = i64::from(intersection.size.w) * i64::from(intersection.size.h);
                (area > 0).then_some((index, area))
            })
            .max_by_key(|(index, area)| (*area, std::cmp::Reverse(*index)))
            .map(|(index, _)| index),
        None => outputs
            .iter()
            .position(|output| output.to_f64().contains(pointer))
            .or_else(|| (!outputs.is_empty()).then_some(0)),
    }
}

/// Compositor state. Adapted from Smithay's `smallvil` example
/// (https://github.com/Smithay/Smithay, MIT licensed); see NOTICE for details.
pub struct MindeState {
    pub(crate) caret: Option<crate::caret::Caret>,
    pub(crate) transfers: crate::transfer::Transfers,
    owned_selections: [Option<crate::transfer::Payload>; 2],
    pub start_time: std::time::Instant,
    pub socket_name: OsString,
    pub display_handle: DisplayHandle,

    pub space: Space<Window>,
    pub loop_signal: LoopSignal,
    /// Handle into the compositor's own event loop, used by the udev
    /// backend to register per-device DRM event sources and repaint
    /// timers after startup (see `src/udev.rs`).
    pub handle: LoopHandle<'static, MindeState>,

    // Smithay protocol state
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    /// Keeps the xdg-dialog global alive; the hint itself lives on the
    /// toplevel's role attributes (read by `window_hints`).
    pub xdg_dialog_state: smithay::wayland::shell::xdg::dialog::XdgDialogState,
    pub shm_state: ShmState,
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<Self>,
    pub data_device_state: DataDeviceState,
    /// Primary selection (`zwp_primary_selection_device_manager_v1`):
    /// middle-click paste between Wayland clients, mirrored to/from
    /// Xwayland. Registered unconditionally in `new`.
    pub primary_selection_state:
        smithay::wayland::selection::primary_selection::PrimarySelectionState,
    /// `wlr-data-control-unstable-v1` manager state: lets clipboard
    /// managers (cliphist, `wl-paste --watch`) observe and set the
    /// clipboard and primary selection without holding keyboard focus.
    pub data_control_state: smithay::wayland::selection::wlr_data_control::DataControlState,
    /// `ext-data-control-v1` manager state: the standardized successor to
    /// wlr-data-control, for newer clipboard managers. Both are advertised.
    pub ext_data_control_state: smithay::wayland::selection::ext_data_control::DataControlState,
    pub xdg_decoration_state: smithay::wayland::shell::xdg::decoration::XdgDecorationState,
    pub xdg_activation_state: smithay::wayland::xdg_activation::XdgActivationState,
    pub xwayland_shell_state: smithay::wayland::xwayland_shell::XWaylandShellState,
    /// The X11 window manager connection, once Xwayland is up.
    pub xwm: Option<smithay::xwayland::X11Wm>,
    /// Wayland connection owned by the embedded X server, retired on failure.
    pub(crate) xwayland_client: Option<smithay::reexports::wayland_server::Client>,
    /// The X display number (":N") Xwayland serves, once ready.
    pub xdisplay: Option<u32>,
    pub layer_shell_state: smithay::wayland::shell::wlr_layer::WlrLayerShellState,
    pub popups: PopupManager,

    /// `ext-session-lock-v1` manager global state (registered in `new`).
    pub session_lock_state: SessionLockManagerState,
    /// Whether the session is locked. While set, both backends render ONLY
    /// each output's lock surface (or solid black if none is committed / the
    /// lock client died), and `process_input_event` delivers nothing to
    /// regular clients or the Scheme keybinding layer. This is the security
    /// boundary: no desktop pixel and no stray input while locked.
    pub locked: bool,
    pub(crate) session_lock: crate::handlers::session_lock::LockState,
    /// Committed lock surfaces, one per output (keyed by the compositor
    /// `Output`). A missing or dead entry for an output means "draw solid
    /// black" -- the spec forbids ever flashing desktop content while
    /// locked. See `src/handlers/session_lock.rs`.
    pub lock_surfaces: Vec<(smithay::output::Output, LockSurface)>,

    pub seat: Seat<Self>,

    /// Registry of mapped toplevels by their stable id, assigned in
    /// the shell's map path. Scheme addresses windows only by
    /// this id (see `wm-place-window` &c. in `guile::mod`). A `BTreeMap`
    /// gives O(log n) id lookup (`window_by_id` was a linear scan over a
    /// `Vec`) while keeping iteration in id order, which -- since ids are
    /// assigned monotonically and never reused (`next_window_id`) -- is the
    /// same order windows were mapped in; several callers (the
    /// foreign-toplevel manager's initial announce, `activate_only`) rely on
    /// a stable enumeration order. The reverse direction (window -> id) is
    /// O(1) via `WindowId` stashed in `Window::user_data()` (5.5).
    pub windows: std::collections::BTreeMap<u64, Window>,
    pub(crate) x11_windows: std::collections::HashMap<(smithay::xwayland::xwm::XwmId, u32), Window>,
    pub(crate) x11_pids: crate::handlers::xwayland::PidCache,
    /// The override-redirect window most recently activated by Space.
    pub(crate) activated_override_redirect: Option<Window>,
    pub(crate) parked_frames: crate::frame_callbacks::ParkedFrames,
    pub(crate) geometry_events: crate::geometry_events::GeometryEvents,
    pub next_window_id: u64,
    /// Ids Scheme marked floating (`wm-set-floating`); gates the
    /// super+drag move/resize grabs in `input.rs`. Float geometry itself
    /// lives on the Scheme side (`%floating`).
    pub floating_ids: std::collections::HashSet<u64>,
    /// Window last focused via `wm-focus-window`; gets the border drawn
    /// around it in the render pass.
    pub focused_window: Option<Window>,
    /// Rectangle of the currently-selected frame (sent from Scheme's
    /// `sync-frames!` via `wm-focus-rect`); the focus border is drawn
    /// around this so an empty frame is still visibly selected.
    pub focus_rect: Option<Rectangle<i32, Logical>>,
    /// Currently displayed message overlay (StumpWM echo window), if any.
    /// The generation counter lets the hide timer verify it isn't
    /// clearing a newer message.
    pub message: Option<crate::render::MessageState>,
    pub message_generation: u64,
    message_timer: Option<smithay::reexports::calloop::RegistrationToken>,
    /// Independent, expiring annotations with per-output presentation state.
    pub(crate) guidance: crate::guidance::Guidance,
    /// Positioned text overlays (fselect/expose frame-number labels):
    /// global logical position -> rasterized label. Accumulated via
    /// `wm-add-overlay`, dropped via `wm-clear-overlays`.
    pub overlays: Vec<(Point<i32, Logical>, crate::render::MessageState)>,
    /// Last observed usable-head list. Record empty lists too, even though
    /// Scheme retains its last nonempty layout while every output is disabled.
    pub observed_heads: Vec<guile::HeadInfo>,
    observed_output_geometry: Vec<(smithay::output::WeakOutput, Rectangle<i32, Logical>)>,
    /// Set while `apply_output_configuration` runs its per-head loop
    /// (and revert), so `enable_head`/`disable_head` defer their
    /// notifications: a half-applied layout must not reach Scheme or
    /// wlr-output-management clients (the post-apply
    /// `output_configuration_applied` reports the final state once).
    pub(crate) applying_output_config: bool,
    /// Effective output state captured before the last apply; consumed by
    /// `output_configuration_applied` to skip work for unchanged state.
    pub(crate) output_apply_before: Option<Vec<crate::handlers::output_management::OutputSig>>,
    /// Post-apply steps executed (work counter for tests/benchmarks).
    pub(crate) post_apply_steps: u64,
    /// IDs outlive individual Output objects so reconnecting a connector
    /// restores its Scheme head instead of creating an empty workspace.
    output_ids: OutputIds,
    /// Focus border color; Scheme flips it while the prefix key is armed
    /// (StumpWM's pointer-box equivalent).
    pub border_color: [f32; 4],
    pub appearance: crate::render::Appearance,

    /// Last title/app-id reported to Scheme per window id. Clients set
    /// them before or after the first buffer commit and retitle at will;
    /// commit and X11 property handlers compare against this and call
    /// `handle-window-title-change!` on change.
    pub reported_titles: std::collections::HashMap<u64, (String, String)>,

    /// Compositor-side auto-repeat for consumed key presses (prompts and
    /// armed keymaps -- clients repeat held keys themselves, but keys the
    /// compositor swallows never come back from libinput as repeats).
    /// Toggled from Scheme via `wm-set-key-repeat`; the active repeat is
    /// the held raw keycode plus its calloop timer's token.
    pub key_repeat_enabled: bool,
    pub keyboard_repeat: crate::input::KeyboardRepeat,
    pub key_repeat: Option<(u32, smithay::reexports::calloop::RegistrationToken)>,
    pub(crate) keyboard_presses: crate::input::KeyboardPresses,
    pub(crate) touch_contacts: crate::touch::TouchContacts,

    /// True while `handle-keyboard-layout-changed!` is running. A hook
    /// that itself calls `set-keyboard-layout!` re-enters
    /// [`Self::refresh_keyboard_layouts`] on the direct command path
    /// (same shape as `guile`'s `APPLYING` flag); the nested hook fire
    /// is suppressed so a non-idempotent hook cannot recurse without
    /// bound. The snapshot update itself still happens.
    in_layout_changed_hook: bool,
    keyboard_layout_snapshot: Option<KeyboardLayoutSnapshot>,

    /// FIFO for compositor-generated input. A single timer advances it so
    /// separate Scheme requests retain ordering and never interleave.
    synthetic_actions: VecDeque<QueuedSyntheticAction>,
    synthetic_timer: Option<smithay::reexports::calloop::RegistrationToken>,
    active_sequence_activity: Option<ActiveSequenceActivity>,
    pending_quiet_settle: Option<PendingQuietSettle>,
    sequence_completed_steps: std::collections::HashMap<u64, u32>,
    pub(crate) active_popup_grab: Option<(smithay::utils::Serial, Option<u64>)>,
    pub(crate) cursor_owner: Option<smithay::reexports::wayland_server::backend::ClientId>,
    pub(crate) cursor_request_client: Option<smithay::reexports::wayland_server::backend::ClientId>,
    pub(crate) text_input_states: std::collections::HashMap<
        smithay::reexports::wayland_server::backend::ObjectId,
        (Option<bool>, Option<bool>),
    >,
    next_synthetic_sequence: u64,
    takeover: Option<takeover::Takeover>,
    synthetic_keys: Vec<(u64, u32)>,
    synthetic_keymaps: SyntheticKeymaps,
    keymap_generation: u64,
    unicode_keymaps: crate::unicode_input::UnicodeKeymapCache,
    pub(crate) unicode_stroke: Option<crate::unicode_input::UnicodeStroke>,
    /// Client-only modifier projection for one synthetic chord event. The
    /// physical XKB state and press ownership remain authoritative.
    pub(crate) synthetic_key_modifiers: Option<(
        smithay::input::keyboard::ModifiersState,
        smithay::input::keyboard::ModifiersState,
    )>,
    pending_unicode: Option<crate::unicode_input::UnicodeStroke>,
    pub(crate) pointer_buttons: PointerButtons,
    pub(crate) active_automation_dnd: Option<crate::automation_dnd::AutomationDndSource>,

    /// Pointer location in the global (logical) coordinate space. Updated
    /// by every pointer-motion input event (absolute in winit, relative in
    /// the udev/libinput backend) and used to render the cursor.
    pub pointer_location: Point<f64, Logical>,
    pub(crate) absolute_pointer_motion: crate::input::AbsolutePointerMotion,
    pub(crate) absolute_inputs: crate::absolute_input::AbsoluteInputMappings,
    /// Current pointer cursor image (default fallback vs. client surface),
    /// set via `SeatHandler::cursor_image`; consulted by the udev render
    /// pass.
    pub cursor_state: crate::render::CursorState,

    /// The libseat session handle, set by the udev backend after it takes
    /// over a VT. `None` under winit, which makes VT-switch keysyms a no-op
    /// there (see `input.rs`).
    pub session: Option<smithay::backend::session::libseat::LibSeatSession>,
    /// Backend-private state for the udev/DRM backend; `None` under winit.
    pub udev_data: Option<crate::udev::UdevBackendData>,
    /// Optional GPU buffer import for an accelerated nested session.
    pub(crate) winit_dmabuf: Option<crate::winit::WinitDmabuf>,

    /// Screencopy (`ext-image-copy-capture-v1`) delegate state and the
    /// `ext-image-capture-source-v1` source managers. `capture_sessions`
    /// parks the owned [`Session`](smithay::wayland::image_copy_capture::Session)
    /// handles (dropping one sends `stopped`); `pending_captures` holds frames
    /// queued by clients, satisfied after the next render of their output.
    /// See `handlers::screencopy`.
    pub image_capture_source_state: smithay::wayland::image_capture_source::ImageCaptureSourceState,
    pub output_capture_source_state:
        smithay::wayland::image_capture_source::OutputCaptureSourceState,
    pub image_copy_capture_state: smithay::wayland::image_copy_capture::ImageCopyCaptureState,
    pub window_sources: crate::handlers::screencopy::WindowSources,
    pub capture_sessions: Vec<smithay::wayland::image_copy_capture::Session>,
    pub pending_captures: crate::handlers::screencopy::PendingCaptures,
    pub capture_cache: crate::handlers::screencopy::CaptureCache,

    /// Active `wlr-gamma-control-unstable-v1` controls, one per output
    /// (blue-light tools: gammastep, wlsunset). Only ever populated under
    /// the udev backend, which alone advertises the manager global. See
    /// `handlers::gamma_control`.
    pub gamma_controls: crate::handlers::gamma_control::GammaControls,

    /// `wlr-foreign-toplevel-management-unstable-v1` manager state: mirrors
    /// the window registry into taskbar/switcher handles. See
    /// `handlers::foreign_toplevel`.
    pub foreign_toplevel: crate::handlers::foreign_toplevel::ForeignToplevelManagerState,

    /// `wlr-output-management-unstable-v1` manager state: lets wlr-randr,
    /// kanshi and wdisplays query and set the output layout. See
    /// `handlers::output_management`.
    pub output_management: crate::handlers::output_management::OutputManagementState,

    /// `wlr-output-power-management-unstable-v1` state: lets wlopm and
    /// swayidle switch outputs to DPMS off/on without changing the layout.
    /// See `handlers::output_power`.
    pub output_power: crate::handlers::output_power::OutputPowerState,
    /// Power every output back on at the first keyboard press, pointer
    /// button or pointer motion (see `handlers::output_power` and
    /// `process_input_event`). Default `true`; intended to become togglable
    /// from Scheme (a `wm-set-wake-on-input!` primitive, not yet added).
    pub wake_on_input: bool,
    /// winit backend: the single output is DPMS off -- the redraw paints
    /// black and sends no frame callbacks (like a disabled head), until
    /// power comes back. Never set under udev (which drops the head's
    /// render surface instead).
    pub winit_powered_off: bool,
    /// A desktop repaint takes precedence over an offscreen-only capture
    /// when both requests arrive during the same winit pacing interval.
    pub(crate) winit_display_pending: bool,
    /// Coalesced wake-up for the nested backend; absent on DRM.
    pub winit_redraw_ping: Option<(
        smithay::output::Output,
        smithay::reexports::calloop::ping::Ping,
    )>,

    /// `zwp_pointer_constraints_v1` global state (pointer lock/confinement)
    /// and `zwp_relative_pointer_manager_v1` global state (raw relative
    /// motion). Both are per-surface client protocols for games and
    /// pointer-lock clients; the input integration lives in
    /// `handlers::pointer_constraints` and `input.rs`.
    pub pointer_constraints_state: smithay::wayland::pointer_constraints::PointerConstraintsState,
    pub relative_pointer_manager_state:
        smithay::wayland::relative_pointer::RelativePointerManagerState,
    /// `wp-fractional-scale-v1` manager global: lets clients request a
    /// fractional buffer scale and learn each surface's preferred scale.
    /// Advertised on both backends; handlers::fractional_scale refreshes
    /// preferences after binding, role assignment, placement and output changes.
    pub fractional_scale_manager_state: FractionalScaleManagerState,
    /// `wp-viewporter` global: lets clients crop/scale their buffer to a
    /// logical destination size. Registered unconditionally; Smithay's
    /// commit buffer handler validates and applies the viewport, and its
    /// surface render elements honor the destination size automatically.
    pub viewporter_state: ViewporterState,

    /// Constraint resource identities, activation origins and committed hints.
    pub(crate) pointer_constraint_records: crate::handlers::pointer_constraints::ConstraintRecords,

    /// Whether the current stylus tip-down was delivered as an emulated
    /// BTN_LEFT press (tablet-unaware client under the tool). Tip-up releases
    /// iff the press was emulated, even if the client's tablet awareness or
    /// the surface under the tool changed mid-stroke -- recomputing the route
    /// on tip-up could leave a stuck button.
    pub stylus_tip_emulated: bool,

    /// `ext-idle-notify-v1` notifier state: per-seat idle timers that fire
    /// `idled`/`resumed` to clients (swayidle &c.). Reset on every input
    /// event from `process_input_event`; suppressed while an idle inhibitor
    /// is active. See `handlers::idle`.
    pub idle_notifier_state: crate::idle_notify::IdleNotifyState<Self>,
    /// `zwp_idle_inhibit_manager_v1` global state. Clients (fullscreen
    /// video/calls) create per-surface inhibitors; we track the counts of
    /// surfaces with a live inhibitor and, while non-empty, mark the idle
    /// notifier inhibited. See `handlers::idle`.
    pub idle_inhibit_state: IdleInhibitManagerState,
    /// Number of live inhibitors per surface. Entries always have a positive
    /// count; non-empty means idle notifications are suppressed.
    pub idle_inhibitors: std::collections::HashMap<WlSurface, usize>,
    /// `wp_cursor_shape_manager_v1` global state. Kept alive so the global
    /// stays advertised; requests route to `SeatHandler::cursor_image`.
    pub cursor_shape_manager_state: smithay::wayland::cursor_shape::CursorShapeManagerState,

    /// `zwp_text_input_manager_v3` and `zwp_input_method_manager_v2` global
    /// state (IME: fcitx5/ibus, on-screen keyboards). Kept alive so both
    /// globals stay advertised; per-seat `TextInputHandle`/`InputMethodHandle`
    /// live in the seat user-data. Text-input focus follows keyboard focus via
    /// `set_text_input_focus`; the candidate-window popup is handled in
    /// `handlers::input_method`.
    pub text_input_manager_state: smithay::wayland::text_input::TextInputManagerState,
    pub input_method_manager_state: smithay::wayland::input_method::InputMethodManagerState,

    /// `zwp_virtual_keyboard_manager_v1` global state (wtype/ydotool-style
    /// automation and accessibility tools). Kept alive so the global stays
    /// advertised; Smithay's virtual-keyboard handle injects keys straight
    /// into the focused surface's `wl_keyboard` (see the module docs in
    /// `handlers::virtual_keyboard`). The client filter admits every client:
    /// these are user-session automation tools, the same stance taken for the
    /// input-method manager.
    pub virtual_keyboard_manager_state:
        smithay::wayland::virtual_keyboard::VirtualKeyboardManagerState,
    /// `zwp_keyboard_shortcuts_inhibit_manager_v1` global state
    /// (remote-desktop/VM clients). Inhibitors are auto-granted but only
    /// *active* while their surface holds keyboard focus; an active inhibitor
    /// makes `process_input_event` bypass the prefix grab and every Scheme
    /// shortcut. See `handlers::keyboard_shortcuts_inhibit`.
    pub keyboard_shortcuts_inhibit_state:
        smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState,
    /// The inhibitor currently activated because its surface holds keyboard
    /// focus, if any. Tracked so it can be deactivated the instant focus
    /// leaves the surface (the protocol forbids an inhibitor surviving focus
    /// loss). See `update_keyboard_shortcuts_inhibitors`.
    pub active_shortcuts_inhibitor:
        Option<smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor>,
    /// `zwp_tablet_manager_v2` global state. Advertised on both backends; the
    /// winit backend simply never adds any tablet/tool devices. Tablets are
    /// registered from libinput `TabletTool`-capable devices (see
    /// `libinput_device_added`) and tools on first proximity; input routing and
    /// the pointer-emulation fallback live in `process_input_event`. See
    /// `handlers::mod`'s `TabletSeatHandler` for the tool cursor callback.
    pub tablet_manager_state: smithay::wayland::tablet_manager::TabletManagerState,
    pub(crate) tablet_clients: crate::handlers::tablet::TabletClients,
}

impl MindeState {
    pub fn new(
        event_loop: &mut EventLoop<'static, Self>,
        display: Display<Self>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let start_time = std::time::Instant::now();
        let transfers = crate::transfer::Transfers::new(&event_loop.handle())
            .map_err(|error| format!("failed to initialize selection transfers: {error}"))?;

        let dh = display.handle();

        let compositor_state = CompositorState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_dialog_state =
            smithay::wayland::shell::xdg::dialog::XdgDialogState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let popups = PopupManager::default();

        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        // Primary selection plus both data-control managers. Data control
        // is told about primary selection so clipboard managers can also
        // manage the middle-click selection; the `|_| true` filters admit
        // every client (these are unprivileged desktop tools here).
        let primary_selection_state =
            smithay::wayland::selection::primary_selection::PrimarySelectionState::new::<Self>(&dh);
        let data_control_state =
            smithay::wayland::selection::wlr_data_control::DataControlState::new::<Self, _>(
                &dh,
                Some(&primary_selection_state),
                |_| true,
            );
        let ext_data_control_state =
            smithay::wayland::selection::ext_data_control::DataControlState::new::<Self, _>(
                &dh,
                Some(&primary_selection_state),
                |_| true,
            );
        let xdg_decoration_state =
            smithay::wayland::shell::xdg::decoration::XdgDecorationState::new::<Self>(&dh);
        let xdg_activation_state =
            smithay::wayland::xdg_activation::XdgActivationState::new::<Self>(&dh);
        let xwayland_shell_state =
            smithay::wayland::xwayland_shell::XWaylandShellState::new::<Self>(&dh);
        let layer_shell_state =
            smithay::wayland::shell::wlr_layer::WlrLayerShellState::new::<Self>(&dh);
        // Register the ext-session-lock-v1 manager global. The filter admits
        // every client; a lock client (swaylock &c.) binds it to lock.
        let session_lock_state = SessionLockManagerState::new::<Self, _>(&dh, |_| true);

        // Both output and isolated window sources share ext-image-copy-capture.
        let window_sources = crate::handlers::screencopy::WindowSources::new(&dh);
        let image_capture_source_state =
            smithay::wayland::image_capture_source::ImageCaptureSourceState::new();
        let output_capture_source_state =
            smithay::wayland::image_capture_source::OutputCaptureSourceState::new::<Self>(&dh);
        let image_copy_capture_state =
            smithay::wayland::image_copy_capture::ImageCopyCaptureState::new::<Self>(&dh);
        // Also serve the legacy wlr-screencopy protocol (wf-recorder,
        // xdg-desktop-portal-wlr) on both backends; see handlers::wlr_screencopy.
        let _ = crate::handlers::wlr_screencopy::init_wlr_screencopy_manager(&dh);
        // wlr-foreign-toplevel-management: advertised on both backends so
        // external bars/switchers can enumerate and control windows.
        let foreign_toplevel =
            crate::handlers::foreign_toplevel::init_foreign_toplevel_manager(&dh);
        // wlr-output-management: advertised on both backends. Under winit the
        // output size is fixed, so mode changes fail rather than lie; scale,
        // transform and position still apply.
        let output_management = crate::handlers::output_management::init_output_management(&dh);
        // wlr-output-power-management: advertised on both backends (winit
        // paints black while "off").
        let output_power = crate::handlers::output_power::init_output_power(&dh);

        // Pointer constraints (lock/confine) and relative pointer. Both are
        // advertised on both backends; the relative-motion source differs
        // (true libinput deltas under udev, deltas synthesized from absolute
        // motion under winit -- see input.rs).
        let pointer_constraints_state =
            smithay::wayland::pointer_constraints::PointerConstraintsState::new::<Self>(&dh);
        let relative_pointer_manager_state =
            smithay::wayland::relative_pointer::RelativePointerManagerState::new::<Self>(&dh);

        // Fractional scale and viewporter: advertised on both backends.
        // Fractional scale reports each surface's preferred scale (following
        // its output); viewporter lets clients render at a logical
        // destination size independent of buffer scale.
        let fractional_scale_manager_state = FractionalScaleManagerState::new::<Self>(&dh);
        let viewporter_state = ViewporterState::new::<Self>(&dh);

        // ext-idle-notify-v1 and zwp_idle_inhibit_manager_v1: both advertised
        // on both backends. The notifier owns per-seat idle timers on the
        // event loop; the inhibit manager lets clients suppress them. See
        // handlers::idle for the input/inhibit wiring.
        let idle_notifier_state =
            crate::idle_notify::IdleNotifyState::<Self>::new(&dh, event_loop.handle());
        let idle_inhibit_state = IdleInhibitManagerState::new::<Self>(&dh);

        // wp_cursor_shape_manager_v1: clients request a named cursor shape
        // instead of attaching their own surface; Smithay routes the request
        // to `SeatHandler::cursor_image` as `CursorImageStatus::Named`, which
        // the render path resolves through the Xcursor theme. See
        // `crate::render::CursorState`.
        let cursor_shape_manager_state =
            smithay::wayland::cursor_shape::CursorShapeManagerState::new::<Self>(&dh);

        // text-input-v3 + input-method-v2: both advertised on both backends.
        // The input-method manager admits every client (privileged; the
        // protocol enforces one active IME per seat). See handlers::input_method.
        let (text_input_manager_state, input_method_manager_state) =
            crate::handlers::input_method::init_input_method(&dh);

        // virtual-keyboard + virtual-pointer: automation/accessibility tools
        // (wtype, ydotool, wlrctl). The virtual-keyboard filter admits every
        // client -- these are user-session tools, and their injected keys go
        // to the focused surface honestly (gated by focus, never bypassing the
        // session lock; a locked session's focus is its lock surface). The
        // virtual-pointer manager is hand-rolled (Smithay ships no server
        // module); its global id is discarded like the other wlr globals.
        let virtual_keyboard_manager_state =
            smithay::wayland::virtual_keyboard::VirtualKeyboardManagerState::new::<Self, _>(
                &dh,
                |_client| true,
            );
        let _ = crate::handlers::virtual_pointer::init_virtual_pointer_manager(&dh);

        // wp-tearing-control-v1: advertised on both backends so tearing-aware
        // clients (games) find the protocol. Advisory only -- the DRM backend
        // cannot perform async page flips at this Smithay revision, so the hint
        // is recorded but never acted upon (see handlers::tearing_control and
        // the capability matrix). wp-presentation-time and linux-drm-syncobj
        // are udev-only and registered in `init_udev` (they need real vblank
        // timestamps and a syncobj-capable DRM device respectively).
        let _ = crate::handlers::tearing_control::init_tearing_control_manager(&dh);

        // keyboard-shortcuts-inhibit: remote-desktop/VM clients. Inhibitors
        // are auto-granted, but only take effect while their surface has
        // keyboard focus (see handlers::keyboard_shortcuts_inhibit).
        let keyboard_shortcuts_inhibit_state =
            smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState::new::<Self>(
                &dh,
            );

        // zwp_tablet_manager_v2: advertised on both backends so tablet-aware
        // clients (Krita/GIMP, laptop pencils) find the protocol. The udev
        // backend adds real tablet/tool devices from libinput; winit has none.
        let tablet_manager_state =
            smithay::wayland::tablet_manager::TabletManagerState::new::<Self>(&dh);

        let mut seat_state = SeatState::new();
        let mut seat: Seat<Self> = seat_state.new_wl_seat(&dh, "winit");

        // Build the seat keymap from the session's standard XKB_DEFAULT_* values.
        let env = |k: &str| std::env::var(k).unwrap_or_default();
        let (rules, model, layout, variant) = (
            env("XKB_DEFAULT_RULES"),
            env("XKB_DEFAULT_MODEL"),
            env("XKB_DEFAULT_LAYOUT"),
            env("XKB_DEFAULT_VARIANT"),
        );
        let xkb_config = XkbConfig {
            rules: &rules,
            model: &model,
            layout: &layout,
            variant: &variant,
            options: std::env::var("XKB_DEFAULT_OPTIONS").ok(),
        };
        let keyboard_repeat = crate::input::KeyboardRepeat::default();
        if let Err(error) = seat.add_keyboard(
            xkb_config.clone(),
            keyboard_repeat.delay,
            keyboard_repeat.rate,
        ) {
            tracing::warn!(
                %error,
                XKB_DEFAULT_RULES = %rules,
                XKB_DEFAULT_MODEL = %model,
                XKB_DEFAULT_LAYOUT = %layout,
                XKB_DEFAULT_VARIANT = %variant,
                XKB_DEFAULT_OPTIONS = ?xkb_config.options,
                "could not initialize the requested keymap; falling back to the US keymap"
            );
            // XkbConfig::default() would reuse the failing environment. Even
            // an empty variant can inherit XKB_DEFAULT_VARIANT, so disable
            // environment-name lookup as well as selecting explicit defaults.
            seat.add_keyboard_with_context_flags(
                XkbConfig {
                    rules: "evdev",
                    model: "pc105",
                    layout: "us",
                    variant: "",
                    options: Some(String::new()),
                },
                keyboard_repeat.delay,
                keyboard_repeat.rate,
                xkb::CONTEXT_NO_ENVIRONMENT_NAMES,
            )
            .inspect_err(|error| {
                tracing::error!(%error, "could not initialize the fallback US keymap; aborting startup");
            })?;
        }
        seat.add_pointer();
        // (Layout snapshot is published by refresh_keyboard_layouts once
        // the state exists; see the end of MindeState::new.)
        // wl_touch capability: touchscreens on the udev backend and touch
        // events synthesized by the winit backend both route through here.
        seat.add_touch();

        let space = Space::default();

        let socket_name = Self::init_wayland_listener(display, event_loop)?;
        let loop_signal = event_loop.get_signal();
        let handle = event_loop.handle();

        Self::init_command_channel(event_loop)?;

        Ok(Self {
            start_time,
            transfers,
            owned_selections: [None, None],
            display_handle: dh,

            space,
            loop_signal,
            handle,
            socket_name,

            compositor_state,
            xdg_shell_state,
            xdg_dialog_state,
            shm_state,
            output_manager_state,
            seat_state,
            data_device_state,
            primary_selection_state,
            data_control_state,
            ext_data_control_state,
            xdg_decoration_state,
            xdg_activation_state,
            xwayland_shell_state,
            xwm: None,
            xwayland_client: None,
            xdisplay: None,
            layer_shell_state,
            popups,
            session_lock_state,
            locked: false,
            session_lock: Default::default(),
            lock_surfaces: Vec::new(),
            seat,

            windows: std::collections::BTreeMap::new(),
            x11_windows: Default::default(),
            x11_pids: Default::default(),
            activated_override_redirect: None,
            parked_frames: Default::default(),
            geometry_events: Default::default(),
            next_window_id: 0,
            floating_ids: std::collections::HashSet::new(),
            focused_window: None,
            focus_rect: None,
            message: None,
            message_generation: 0,
            message_timer: None,
            guidance: Default::default(),
            overlays: Vec::new(),
            caret: crate::caret::Caret::from_env(),
            observed_heads: Vec::new(),
            observed_output_geometry: Vec::new(),
            applying_output_config: false,
            output_apply_before: None,
            post_apply_steps: 0,
            output_ids: OutputIds::default(),
            border_color: crate::render::BORDER_COLOR,
            appearance: crate::render::Appearance::default(),
            reported_titles: std::collections::HashMap::new(),
            key_repeat_enabled: false,
            keyboard_repeat,
            key_repeat: None,
            keyboard_presses: Default::default(),
            touch_contacts: Default::default(),
            in_layout_changed_hook: false,
            keyboard_layout_snapshot: None,
            synthetic_actions: VecDeque::new(),
            synthetic_timer: None,
            active_sequence_activity: None,
            pending_quiet_settle: None,
            sequence_completed_steps: std::collections::HashMap::new(),
            active_popup_grab: None,
            cursor_owner: None,
            cursor_request_client: None,
            text_input_states: std::collections::HashMap::new(),
            next_synthetic_sequence: 0,
            takeover: None,
            synthetic_keys: Vec::new(),
            synthetic_keymaps: SyntheticKeymaps::default(),
            // Both startup keyboard installation paths above produce one seat map.
            keymap_generation: 1,
            unicode_keymaps: Default::default(),
            unicode_stroke: None,
            synthetic_key_modifiers: None,
            pending_unicode: None,
            pointer_buttons: PointerButtons::default(),
            active_automation_dnd: None,

            pointer_location: (0.0, 0.0).into(),
            absolute_pointer_motion: Default::default(),
            absolute_inputs: Default::default(),
            cursor_state: crate::render::CursorState::default(),
            session: None,
            udev_data: None,
            winit_dmabuf: None,
            image_capture_source_state,
            output_capture_source_state,
            image_copy_capture_state,
            window_sources,
            capture_sessions: Vec::new(),
            pending_captures: Default::default(),
            capture_cache: Default::default(),
            gamma_controls: Default::default(),
            foreign_toplevel,
            output_management,
            output_power,
            wake_on_input: true,
            winit_powered_off: false,
            winit_redraw_ping: None,
            winit_display_pending: false,
            pointer_constraints_state,
            relative_pointer_manager_state,
            fractional_scale_manager_state,
            viewporter_state,
            pointer_constraint_records: Default::default(),
            stylus_tip_emulated: false,
            idle_notifier_state,
            idle_inhibit_state,
            idle_inhibitors: std::collections::HashMap::new(),
            cursor_shape_manager_state,
            text_input_manager_state,
            input_method_manager_state,
            virtual_keyboard_manager_state,
            keyboard_shortcuts_inhibit_state,
            active_shortcuts_inhibitor: None,
            tablet_manager_state,
            tablet_clients: Default::default(),
        })
    }

    /// Clamps `pos` to the union of all mapped outputs' geometry, mirroring
    /// anvil's `clamp_coords`. Both relative and absolute motion must stay
    /// on a mapped output, including client-supplied virtual coordinates.
    pub fn clamp_to_outputs(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        clamp_point_to_rectangles(
            pos,
            self.space
                .outputs()
                .filter_map(|output| self.space.output_geometry(output)),
        )
    }

    /// Sets up the calloop channel used to carry `WmCommand`s from Scheme
    /// (running on the main Guile thread, or the REPL's own thread) into the
    /// compositor's event loop, where they're applied against
    /// `&mut MindeState`.
    fn init_command_channel(
        event_loop: &mut EventLoop<Self>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (sender, channel) = smithay::reexports::calloop::channel::channel::<WmCommand>();

        event_loop
            .handle()
            .insert_source(channel, |event, _, state| {
                if let ChannelEvent::Msg(cmd) = event {
                    let started = std::time::Instant::now();
                    let name = cmd.name();
                    state.apply_wm_command(cmd);
                    crate::timing::record_with(crate::timing::Probe::ApplyCommand, started, || {
                        name.to_owned()
                    });
                }
            })
            .map_err(|error| format!("failed to register the wm command channel: {error}"))?;
        guile::set_command_sender(sender);
        Ok(())
    }

    /// Applies a single `WmCommand` enqueued from Scheme. Anything that
    /// changes the scene schedules a redraw (see `udev` repaint scheduling);
    /// the per-command work lives in the helpers below.
    ///
    /// Returns `false` when the command named a window that does not exist,
    /// so a direct caller (see `guile::send_command`) can report it.
    pub(crate) fn apply_wm_command(&mut self, cmd: WmCommand) -> bool {
        if self.locked
            && matches!(
                cmd,
                WmCommand::SendString { .. }
                    | WmCommand::SendKey { .. }
                    | WmCommand::Click { .. }
                    | WmCommand::ButtonPress { .. }
                    | WmCommand::ButtonRelease { .. }
                    | WmCommand::Drag { .. }
                    | WmCommand::PasteKey
                    | WmCommand::Scroll { .. }
                    | WmCommand::WarpPointer { .. }
                    | WmCommand::WarpPointerRel { .. }
            )
        {
            return false;
        }
        match cmd {
            WmCommand::Place { id, x, y, w, h } => {
                return self.place_window(id, Rectangle::new((x, y).into(), (w, h).into()), true);
            }
            WmCommand::PlaceFloat { id, x, y, w, h } => {
                return self.place_window(id, Rectangle::new((x, y).into(), (w, h).into()), false);
            }
            WmCommand::Raise { id } => {
                let Some(window) = self.window_by_id(id) else {
                    tracing::warn!(id, "wm-raise-window: unknown window id");
                    return false;
                };
                self.space.raise_element(&window, false);
                self.schedule_redraw();
            }
            WmCommand::SetFloating { id, on } => {
                if on {
                    if !self.windows.contains_key(&id) {
                        tracing::warn!(id, "wm-set-floating: unknown window id");
                        return false;
                    }
                    self.floating_ids.insert(id);
                } else {
                    self.floating_ids.remove(&id);
                }
            }
            WmCommand::Focus { id } => self.focus_window(id),
            WmCommand::ClearFocus => self.clear_focus(),
            WmCommand::PresentFrame { start, selected } => self.present_frame(start, selected),
            WmCommand::WithdrawFrame => self.withdraw_frame(),
            WmCommand::StopSharing => self.stop_sharing(),
            WmCommand::FocusRect { x, y, w, h } => {
                self.focus_rect = Some(Rectangle::new((x, y).into(), (w, h).into()));
                self.schedule_redraw();
            }
            WmCommand::Message { text, timeout_ms } => self.show_message(&text, timeout_ms),
            other @ (WmCommand::ClearMessage
            | WmCommand::AddOverlay { .. }
            | WmCommand::ClearOverlays
            | WmCommand::BorderColor { .. }
            | WmCommand::Spawn { .. }) => self.apply_message_or_spawn_command(other),
            WmCommand::ChildExited { token, status } => guile::on_child_exit(token, status),
            WmCommand::Close { id } => {
                let Some(window) = self.window_by_id(id) else {
                    tracing::warn!(id, "wm-close-window: unknown window id");
                    return false;
                };
                if let Some(toplevel) = window.toplevel() {
                    toplevel.send_close();
                } else if let Some(x11) = window.x11_surface() {
                    let _ = x11.close();
                }
            }
            WmCommand::RunAfter { ms, token } => {
                let timer = smithay::reexports::calloop::timer::Timer::from_duration(
                    std::time::Duration::from_millis(ms),
                );
                let _ = self.handle.insert_source(timer, move |_, _, _| {
                    guile::on_timer(token);
                    smithay::reexports::calloop::timer::TimeoutAction::Drop
                });
            }
            WmCommand::Fullscreen { id, on } => self.set_fullscreen(id, on),
            WmCommand::Kill { id } => self.kill_window(id),
            WmCommand::WarpPointer { x, y } => {
                if self.synthetic_timer.is_some() || !self.synthetic_actions.is_empty() {
                    self.enqueue_synthetic(
                        vec![(
                            SyntheticAction::Move {
                                x: x as f64,
                                y: y as f64,
                            },
                            0,
                        )],
                        false,
                    );
                } else {
                    self.warp_pointer((x as f64, y as f64).into());
                }
            }
            WmCommand::WarpPointerRel { dx, dy } => {
                if self.synthetic_timer.is_some() || !self.synthetic_actions.is_empty() {
                    self.enqueue_synthetic(
                        vec![(
                            SyntheticAction::MoveRel {
                                dx: dx as f64,
                                dy: dy as f64,
                            },
                            0,
                        )],
                        false,
                    );
                } else {
                    let pos = self.pointer_location + Point::from((dx as f64, dy as f64));
                    self.warp_pointer(pos);
                }
            }
            WmCommand::SendString { text, delay_ms } => self.send_string(&text, delay_ms),
            WmCommand::SendKey { mods, keysym } => self.send_key(mods, &keysym),
            WmCommand::SetKeyRepeat { on } => {
                self.key_repeat_enabled = on;
                if !on {
                    self.cancel_key_repeat();
                }
            }
            WmCommand::SetKeyboardRepeat(settings) => {
                self.cancel_key_repeat();
                self.keyboard_repeat = settings;
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.change_repeat_info(settings.rate, settings.delay);
                }
            }
            WmCommand::ConfigureAppearance(changes) => {
                for change in changes {
                    change.apply(&mut self.appearance);
                }
                self.schedule_redraw();
            }
            WmCommand::Click { button, count } => self.synthetic_click(button, count),
            WmCommand::ButtonPress { button } => {
                // Hover/settle first, as for wm-click.
                self.enqueue_synthetic(
                    vec![
                        (SyntheticAction::Hover, 100),
                        (
                            SyntheticAction::ManualButton {
                                code: synthetic_button_code(button),
                                pressed: true,
                            },
                            0,
                        ),
                    ],
                    false,
                );
            }
            WmCommand::ButtonRelease { button } => self.enqueue_synthetic(
                vec![(
                    SyntheticAction::ManualButton {
                        code: synthetic_button_code(button),
                        pressed: false,
                    },
                    0,
                )],
                false,
            ),
            WmCommand::Drag {
                x1,
                y1,
                x2,
                y2,
                steps,
            } => self.synthetic_drag((x1 as f64, y1 as f64), (x2 as f64, y2 as f64), steps),
            WmCommand::PasteKey => self.send_key(4, "v"),
            WmCommand::Scroll { dx, dy } => {
                self.enqueue_synthetic(vec![(SyntheticAction::Scroll { dx, dy }, 0)], false);
            }
            WmCommand::Drop { x, y, source } => self.start_automation_dnd(x, y, source),
            WmCommand::Screenshot {
                destination,
                window_id,
                token,
                grid_step,
                crop,
                zoom,
            } => self.queue_screenshot(
                destination,
                window_id,
                token,
                grid_step,
                crop,
                zoom,
                crate::automation_dnd::AutomationOperation::Screenshot,
                None,
                crate::automation_dnd::AutomationMeta::default(),
            ),
            WmCommand::InputSequence {
                window_id,
                steps,
                settle_ms,
                wait_quiet_ms,
                screenshot,
                token,
            } => self.run_input_sequence(
                window_id,
                steps,
                settle_ms,
                wait_quiet_ms,
                screenshot,
                token,
            ),
            WmCommand::ReapplyInputConfig => self.reapply_input_config(),
            WmCommand::SetKeyboardLayout { spec } => self.set_keyboard_layout(spec),
            WmCommand::ConfigureOutput { name, spec } => {
                self.configure_output_from_scheme(&name, &spec)
            }
            other @ (WmCommand::Paste
            | WmCommand::SetClipboard { .. }
            | WmCommand::SetPrimary { .. }) => self.apply_clipboard_command(other),
        }
        true
    }

    /// The message/overlay/spawn arms of [`apply_wm_command`](Self::apply_wm_command):
    /// no shared logic between them, just grouped here to keep that match's
    /// body shorter. `cmd` is always one of the variants named at the call
    /// site; other variants are unreachable and panic.
    fn apply_message_or_spawn_command(&mut self, cmd: WmCommand) {
        match cmd {
            WmCommand::ClearMessage => {
                self.cancel_message_timer();
                self.message = None;
                self.schedule_redraw();
            }
            WmCommand::AddOverlay { x, y, text } => {
                // Keep labels within a small logical layout budget.
                self.overlays.push((
                    Point::from((x, y)),
                    crate::render::MessageState::new(&text, 0, (400, 200)),
                ));
                self.schedule_redraw();
            }
            WmCommand::ClearOverlays => {
                self.overlays.clear();
                self.schedule_redraw();
            }
            WmCommand::BorderColor { rgba } => {
                self.border_color = rgba;
                self.schedule_redraw();
            }
            WmCommand::Spawn { argv, token } => {
                // The REPL caller already received #t for the queued request.
                if !guile::spawn_on_main_thread(&argv, token)
                    && let Some(token) = token
                {
                    guile::on_child_exit(token, None);
                }
            }
            _ => unreachable!("apply_message_or_spawn_command called with an unrelated WmCommand"),
        }
    }

    /// The clipboard/primary-selection arms of
    /// [`apply_wm_command`](Self::apply_wm_command): grouped here for the
    /// same reason as [`apply_message_or_spawn_command`](Self::apply_message_or_spawn_command).
    fn apply_clipboard_command(&mut self, cmd: WmCommand) {
        match cmd {
            WmCommand::Paste => self.request_paste(),
            WmCommand::SetClipboard { text } => self.set_clipboard_text(text),
            WmCommand::SetPrimary { text } => {
                let payload =
                    self.own_selection(smithay::wayland::selection::SelectionTarget::Primary, text);
                smithay::wayland::selection::primary_selection::set_primary_selection(
                    &self.display_handle,
                    &self.seat,
                    text_mime_types(),
                    crate::handlers::SelectionOwner::Text(payload),
                );
            }
            _ => unreachable!("apply_clipboard_command called with an unrelated WmCommand"),
        }
    }

    /// Invalidate old bytes even when stale protocol offers still reference them.
    pub(crate) fn cancel_selection_transfers(
        &mut self,
        target: smithay::wayland::selection::SelectionTarget,
    ) {
        let index = match target {
            smithay::wayland::selection::SelectionTarget::Clipboard => 0,
            smithay::wayland::selection::SelectionTarget::Primary => 1,
        };
        if let Some(payload) = self.owned_selections[index].take() {
            payload.cancel();
        }
    }

    fn own_selection(
        &mut self,
        target: smithay::wayland::selection::SelectionTarget,
        text: String,
    ) -> crate::transfer::Payload {
        self.cancel_selection_transfers(target);
        let payload = crate::transfer::Payload::new(text.into_bytes());
        let index = match target {
            smithay::wayland::selection::SelectionTarget::Clipboard => 0,
            smithay::wayland::selection::SelectionTarget::Primary => 1,
        };
        self.owned_selections[index] = Some(payload.clone());
        payload
    }

    /// Makes the compositor the owner of the clipboard selection with `text`.
    fn set_clipboard_text(&mut self, text: String) {
        let payload = self.own_selection(
            smithay::wayland::selection::SelectionTarget::Clipboard,
            text,
        );
        smithay::wayland::selection::data_device::set_data_device_selection(
            &self.display_handle,
            &self.seat,
            text_mime_types(),
            crate::handlers::SelectionOwner::Text(payload),
        );
    }

    /// `wm-place-window` (`tiled`) / `wm-place-float`: configure the window
    /// to `rect` and map it there. Scheme re-places every window of every
    /// head on each sync, so the common case is "nothing changed": Smithay
    /// already elides an unchanged xdg configure, and when neither the
    /// configure nor the location changed the map and foreign-toplevel
    /// refresh are skipped. Geometry observation still checks visibility,
    /// since an output can move or disappear without moving this window.
    fn place_window(&mut self, id: u64, rect: Rectangle<i32, Logical>, tiled: bool) -> bool {
        let Some(window) = self.window_by_id(id) else {
            tracing::warn!(id, "wm-place-window: unknown window id");
            return false;
        };
        let configured = if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|state| {
                state.size = Some(rect.size);
                // Tiled on all edges: Firefox-family clients (zen) only obey
                // exact configure sizes and drop their CSD shadow margins
                // when tiled. A floating window keeps its CSD shadows and
                // rounding; exact-size obedience matters less since nothing
                // tiles around it.
                use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as XdgState;
                for edge in [
                    XdgState::TiledLeft,
                    XdgState::TiledRight,
                    XdgState::TiledTop,
                    XdgState::TiledBottom,
                ] {
                    if tiled {
                        state.states.set(edge);
                    } else {
                        state.states.unset(edge);
                    }
                }
            });
            toplevel.send_pending_configure().is_some()
        } else if let Some(x11) = window.x11_surface() {
            let changed = x11.geometry() != rect;
            if changed {
                tracing::debug!(id, ?rect, "x11 place");
                let _ = x11.configure(rect);
            }
            changed
        } else {
            false
        };
        let moved = self.space.element_location(&window) != Some(rect.loc);
        if !configured && !moved {
            self.publish_window_geometry(id);
            return true;
        }
        self.space.map_element(window.clone(), rect.loc, false);
        self.update_window_fractional_scale(&window);
        self.publish_window_geometry(id);
        self.schedule_redraw();
        true
    }

    /// Marks `window` (if any) as the sole activated toplevel and lets every
    /// client render its focused/unfocused state.
    fn activate_only(&self, window: Option<&Window>) {
        for w in self.windows.values() {
            w.set_activated(Some(w) == window);
            if let Some(t) = w.toplevel() {
                t.send_pending_configure();
            }
        }
    }

    /// `wm-focus-window`: keyboard focus, raise, activation and the
    /// foreign-toplevel `activated` state.
    fn focus_window(&mut self, id: u64) {
        let Some(window) = self.window_by_id(id) else {
            tracing::warn!(id, "wm-focus-window: unknown window id");
            return;
        };
        // Both window kinds expose a wl_surface -- X11 ones only once the
        // xwayland-shell association happened, which can lag the map. Still
        // record/raise/activate in that case; the keyboard focus is applied
        // retroactively in `surface_associated` (handlers/xwayland.rs), or
        // emacs & co. think they're unfocused (hollow cursor) forever.
        if !self.locked
            && let Some(surface) = self
                .exclusive_layer_focus()
                .or_else(|| window.wl_surface().map(|s| s.into_owned()))
        {
            let serial = SERIAL_COUNTER.next_serial();
            self.set_keyboard_focus(Some(surface), serial);
        }
        self.space.raise_element(&window, false);
        if let Some(override_redirect) = self.activated_override_redirect.take() {
            override_redirect.set_activated(false);
        }
        self.activate_only(Some(&window));
        self.focused_window = Some(window);
        self.foreign_toplevel_focus(Some(id));
        self.schedule_redraw();
    }

    pub(crate) fn raise_window_for_drag(&mut self, window: &Window) {
        self.space.raise_element(window, true);
        self.activated_override_redirect = None;
    }

    /// `wm-clear-focus`: no window holds the keyboard or is activated.
    fn clear_focus(&mut self) {
        if self.locked {
            self.activate_only(None);
            self.focused_window = None;
            self.foreign_toplevel_focus(None);
            self.schedule_redraw();
            return;
        }
        let serial = SERIAL_COUNTER.next_serial();
        let layer = self.exclusive_layer_focus();
        self.set_keyboard_focus(layer, serial);
        self.activate_only(None);
        self.focused_window = None;
        self.foreign_toplevel_focus(None);
        self.schedule_redraw();
    }

    fn cancel_message_timer(&mut self) {
        if let Some(token) = self.message_timer.take() {
            self.handle.remove(token);
        }
    }

    /// `wm-message`: show the echo-window text, auto-hidden after
    /// `timeout_ms` unless a newer message replaced it first.
    fn show_message(&mut self, text: &str, timeout_ms: u64) {
        self.cancel_message_timer();
        self.message_generation += 1;
        let generation = self.message_generation;
        self.message = Some(crate::render::MessageState::new(
            text,
            generation,
            (i32::MAX, i32::MAX),
        ));
        self.schedule_redraw();
        if timeout_ms > 0 {
            let timer = smithay::reexports::calloop::timer::Timer::from_duration(
                std::time::Duration::from_millis(timeout_ms),
            );
            self.message_timer = self
                .handle
                .insert_source(timer, move |_, _, state| {
                    if state.message.as_ref().map(|m| m.generation) == Some(generation) {
                        state.message_timer = None;
                        state.message = None;
                        state.schedule_redraw();
                    }
                    smithay::reexports::calloop::timer::TimeoutAction::Drop
                })
                .ok();
        }
    }

    /// Full geometry of the output containing `point` (the first output when
    /// `None` or when no output contains it), or a 1280x720 stand-in before
    /// any output exists.
    pub(crate) fn output_rect_containing(
        &self,
        point: Option<Point<i32, Logical>>,
    ) -> Rectangle<i32, Logical> {
        self.space
            .outputs()
            .find(|o| match (point, self.space.output_geometry(o)) {
                (Some(p), Some(g)) => g.contains(p),
                _ => false,
            })
            .or_else(|| self.space.outputs().next())
            .and_then(|o| self.space.output_geometry(o))
            .unwrap_or_else(|| Rectangle::new((0, 0).into(), (1280, 720).into()))
    }

    /// `wm-set-fullscreen`: cover the full geometry of the output showing the
    /// window (not the usable area: fullscreen covers reserved bar space).
    /// Leaving fullscreen only clears the state; Scheme re-syncs the frame
    /// geometry right after.
    fn set_fullscreen(&mut self, id: u64, on: bool) {
        let Some(window) = self.window_by_id(id) else {
            tracing::warn!(id, "wm-set-fullscreen: unknown window id");
            return;
        };
        self.foreign_toplevel_fullscreen(id, on);
        use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as XdgState;
        let window_center = self
            .space
            .element_geometry(&window)
            .map(|g| Point::from((g.loc.x + g.size.w / 2, g.loc.y + g.size.h / 2)));
        let geo = self.output_rect_containing(window_center);
        // X11 windows: set the fullscreen hint and apply the full rect
        // through configure.
        if let Some(x11) = window.x11_surface() {
            let _ = x11.set_fullscreen(on);
            if on {
                let _ = x11.configure(geo);
                self.space.map_element(window.clone(), geo.loc, false);
                self.update_window_fractional_scale(&window);
                self.space.raise_element(&window, false);
                self.publish_window_geometry(id);
                self.schedule_redraw();
            }
            return;
        }
        let Some(toplevel) = window.toplevel() else {
            return;
        };
        if on {
            toplevel.with_pending_state(|state| {
                state.states.set(XdgState::Fullscreen);
                state.size = Some(geo.size);
            });
            toplevel.send_pending_configure();
            self.space.map_element(window.clone(), geo.loc, false);
            self.update_window_fractional_scale(&window);
            self.space.raise_element(&window, false);
            self.publish_window_geometry(id);
        } else {
            toplevel.with_pending_state(|state| {
                state.states.unset(XdgState::Fullscreen);
            });
            toplevel.send_pending_configure();
        }
        self.schedule_redraw();
    }

    /// `wm-kill-window`: drop a Wayland client's connection; close an X11
    /// window politely (every X11 app shares the one Xwayland client, and
    /// dropping that connection would take down all of them).
    fn kill_window(&mut self, id: u64) {
        let Some(window) = self.window_by_id(id) else {
            tracing::warn!(id, "wm-kill-window: unknown window id");
            return;
        };
        if let Some(toplevel) = window.toplevel() {
            use smithay::reexports::wayland_server::Resource;
            if let Ok(client) = self.display_handle.get_client(toplevel.wl_surface().id()) {
                tracing::info!(id, "wm-kill-window: dropping client connection");
                self.display_handle
                    .backend_handle()
                    .kill_client(client.id(), DisconnectReason::ConnectionClosed);
            }
        } else if let Some(x11) = window.x11_surface() {
            tracing::info!(id, "wm-kill-window: X11 window, closing politely");
            let _ = x11.close();
        }
    }

    /// `wm-drag`: warp to the start, settle, press the left button, move in
    /// `steps` paced motion events (many toolkits only start a drag after
    /// several motions beyond a threshold), settle, release. Events take the
    /// normal seat path, so native Wayland and XWayland clients see the same
    /// input.
    fn synthetic_drag(&mut self, from: (f64, f64), to: (f64, f64), steps: u32) {
        const STEP_MS: u64 = 15;
        let code = synthetic_button_code(1);
        let mut actions = Vec::with_capacity(steps as usize + 4);
        actions.push((
            SyntheticAction::Move {
                x: from.0,
                y: from.1,
            },
            150,
        ));
        actions.push((
            SyntheticAction::Button {
                code,
                pressed: true,
            },
            60,
        ));
        for step in 1..=steps {
            let t = step as f64 / steps as f64;
            actions.push((
                SyntheticAction::Move {
                    x: from.0 + (to.0 - from.0) * t,
                    y: from.1 + (to.1 - from.1) * t,
                },
                if step == steps { 80 } else { STEP_MS },
            ));
        }
        actions.push((
            SyntheticAction::Button {
                code,
                pressed: false,
            },
            0,
        ));
        self.enqueue_synthetic(actions, false);
    }

    /// `wm-click`: `count` clicks of `button` (1=left 2=middle 3=right, as
    /// StumpWM ratclick counts them) at the current pointer position.
    fn synthetic_click(&mut self, button: u32, count: u32) {
        let code = synthetic_button_code(button);
        // hover->settle->press: give hover-sensitive clients (custom React
        // radios/pills) event-loop turns to update their hit target before
        // the press lands; hold/gap are sized so multi-clicks register as
        // double-clicks (GTK ~400 ms).
        let mut actions = Vec::with_capacity(count as usize * 2 + 1);
        actions.push((SyntheticAction::Hover, 150));
        for click in 0..count {
            actions.push((
                SyntheticAction::Button {
                    code,
                    pressed: true,
                },
                40,
            ));
            actions.push((
                SyntheticAction::Button {
                    code,
                    pressed: false,
                },
                if click + 1 < count { 80 } else { 0 },
            ));
        }
        self.enqueue_synthetic(actions, false);
    }

    /// Queues a `wm-screenshot` capture of the output under the pointer, or
    /// the full rectangle of `window_id` using that window's output. A window
    /// spanning outputs uses the scene/scale of its largest intersection.
    /// Completion lands in the automation-result registry after writing PNG.
    #[allow(clippy::too_many_arguments)]
    fn queue_screenshot(
        &mut self,
        destination: crate::screenshot::Destination,
        window_id: Option<u64>,
        token: u64,
        grid_step: Option<u32>,
        crop: Option<[i32; 4]>,
        zoom: u32,
        operation: crate::automation_dnd::AutomationOperation,
        settle: Option<crate::automation_dnd::SettleOutcome>,
        meta: crate::automation_dnd::AutomationMeta,
    ) {
        use crate::automation_dnd::{
            AutomationMeta, AutomationOperation, AutomationPhase, AutomationStatus, FailureReason,
            record_and_publish_meta,
        };
        let fail = |token| {
            let failure_meta = if operation == AutomationOperation::InputSequence {
                AutomationMeta {
                    phase: Some(AutomationPhase::Capture),
                    reason: Some(FailureReason::CaptureFailed),
                    completed_steps: meta.completed_steps,
                    pointer_shape: None,
                    text_input: None,
                }
            } else {
                AutomationMeta::default()
            };
            record_and_publish_meta(
                token,
                operation,
                AutomationStatus::Failed,
                None,
                if operation == AutomationOperation::InputSequence {
                    settle
                } else {
                    None
                },
                failure_meta,
            );
        };
        if !(1..=4).contains(&zoom) {
            return fail(token);
        }
        let window_rect = match window_id {
            Some(id) => {
                let Some(window) = self.window_by_id(id) else {
                    return fail(token);
                };
                let Some(rect) = self.space.element_geometry(&window) else {
                    return fail(token);
                };
                Some(rect)
            }
            None => None,
        };
        let outputs: Vec<_> = self
            .space
            .outputs()
            .filter_map(|output| {
                self.space
                    .output_geometry(output)
                    .map(|geometry| (output.clone(), geometry))
            })
            .collect();
        let rectangles: Vec<_> = outputs.iter().map(|(_, geometry)| *geometry).collect();
        let Some(index) = screenshot_output_index(self.pointer_location, window_rect, &rectangles)
        else {
            return fail(token);
        };
        let (output, output_geo) = outputs[index].clone();
        if !self.capture_output_available(&output) {
            return fail(token);
        }
        let (base_origin, base_size) = match window_rect {
            None => (Point::from((0, 0)), output_geo.size),
            Some(rect) => (rect.loc - output_geo.loc, rect.size),
        };
        let (origin, logical_size, grid_origin) = match crop {
            None => (base_origin, base_size, (0u32, 0u32)),
            Some([rx, ry, rw, rh]) => {
                if rx < 0
                    || ry < 0
                    || rw <= 0
                    || rh <= 0
                    || rx.saturating_add(rw) > base_size.w
                    || ry.saturating_add(rh) > base_size.h
                {
                    return fail(token);
                }
                (
                    Point::from((base_origin.x + rx, base_origin.y + ry)),
                    smithay::utils::Size::from((rw, rh)),
                    (rx as u32, ry as u32),
                )
            }
        };
        let scale = output.current_scale().fractional_scale();
        let size: smithay::utils::Size<i32, smithay::utils::Physical> = (
            (logical_size.w as f64 * scale).round() as i32,
            (logical_size.h as f64 * scale).round() as i32,
        )
            .into();
        if size.w <= 0
            || size.h <= 0
            || (size.w as u64).saturating_mul(u64::from(zoom)) > 8192
            || (size.h as u64).saturating_mul(u64::from(zoom)) > 8192
        {
            return fail(token);
        }
        self.enqueue_capture(crate::handlers::screencopy::PendingCapture::new(
            output,
            crate::handlers::screencopy::CaptureFrame::File {
                destination,
                token,
                operation,
                captured_window: window_id,
                settle,
                meta,
                grid_step,
                grid_origin,
                zoom,
                scale,
            },
            false,
            origin,
            size,
        ));
    }

    /// Warps the pointer to a global logical position (clamped to the
    /// outputs) and emits the matching motion event.
    pub(crate) fn warp_pointer(&mut self, pos: Point<f64, Logical>) {
        if self.locked {
            return;
        }
        let pos = self.clamp_to_outputs(pos);
        let old_pos = self.pointer_location;
        if pos != old_pos {
            self.absolute_pointer_motion.reset();
        }
        self.pointer_location = pos;
        crate::automation_observe::set_pointer_position(pos.x, pos.y);
        self.schedule_redraw_at(&[old_pos, pos]);
        let under = self.surface_under(pos);
        if let Some(pointer) = self.seat.get_pointer() {
            let serial = SERIAL_COUNTER.next_serial();
            let time = self.start_time.elapsed().as_millis() as u32;
            pointer.motion(
                self,
                under.clone(),
                &smithay::input::pointer::MotionEvent {
                    location: pos,
                    serial,
                    time,
                },
            );
            self.activate_pointer_constraint_if_entered(&under);
            pointer.frame(self);
        }
    }

    fn start_automation_dnd(
        &mut self,
        x: i32,
        y: i32,
        source: crate::automation_dnd::AutomationDndSource,
    ) {
        use smithay::backend::input::ButtonState;
        use smithay::input::dnd::DnDGrab;
        use smithay::input::pointer::Focus;

        let source = source.with_transfers(self.transfers.clone());
        let token = source.token();
        let pointer = self.seat.get_pointer();
        // Replacing a client drag synchronously calls its cancellation hook.
        // Do not arm our token, warp, or press a button while another producer
        // owns a grab or press (including one left over after grab teardown).
        if self.locked
            || self.active_automation_dnd.is_some()
            || self.pointer_buttons.any_pressed()
            || pointer.as_ref().is_some_and(|pointer| pointer.is_grabbed())
        {
            source.report_result(crate::automation_dnd::AutomationStatus::Cancelled);
            return;
        }
        let Some(pointer) = pointer else {
            source.report_result(crate::automation_dnd::AutomationStatus::NoTarget);
            return;
        };
        self.warp_pointer((x as f64, y as f64).into());
        let Some((target, _)) = self.surface_under(self.pointer_location) else {
            source.report_result(crate::automation_dnd::AutomationStatus::NoTarget);
            return;
        };
        use smithay::reexports::wayland_server::Resource;
        let is_xwayland = self
            .display_handle
            .get_client(target.id())
            .ok()
            .is_some_and(|client| {
                client
                    .get_data::<smithay::xwayland::XWaylandClientData>()
                    .is_some()
            });
        if is_xwayland {
            source.report_result(crate::automation_dnd::AutomationStatus::UnsupportedTarget);
            return;
        }
        let time = self.start_time.elapsed().as_millis() as u32;
        self.pointer_button_event(
            PointerButtonSource::Automation(token),
            0x110,
            ButtonState::Pressed,
            time,
        );
        let Some(start_data) = pointer.grab_start_data() else {
            self.release_pointer_buttons(|source| {
                *source == PointerButtonSource::Automation(token)
            });
            source.report_result(crate::automation_dnd::AutomationStatus::Cancelled);
            return;
        };
        self.active_automation_dnd = Some(source.clone());
        let grab = DnDGrab::new_pointer(
            &self.display_handle,
            start_data,
            source.clone(),
            self.seat.clone(),
        );
        pointer.set_grab(self, grab, SERIAL_COUNTER.next_serial(), Focus::Keep);
        // Up to ~1 s of dragover dwell: browser dropzones only accept once
        // their JS dragover handler ran preventDefault, which needs real
        // motion events and event-loop turns (issue-wm-drop-files-rejected-
        // by-dropzones.md).
        self.continue_automation_dnd(source, 40);
    }

    /// Give the target several dispatch turns to accept its offer. Browser
    /// drop zones commonly negotiate only after their dragover handler runs.
    /// One periodic timer drives all the dwell steps.
    fn continue_automation_dnd(
        &mut self,
        source: crate::automation_dnd::AutomationDndSource,
        motions_left: u8,
    ) {
        use smithay::backend::input::ButtonState;
        use smithay::input::dnd::DndAction;
        use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

        const DWELL: Duration = Duration::from_millis(25);
        let mut motions_left = motions_left;
        let _ = self
            .handle
            .insert_source(Timer::from_duration(DWELL), move |_, _, state| {
                // A lock or another grab can cancel the drag between ticks.
                // Its old timer must not move the pointer after unlocking.
                if state.locked
                    || state
                        .active_automation_dnd
                        .as_ref()
                        .map(|active| active.token())
                        != Some(source.token())
                {
                    state.release_pointer_buttons(|owner| {
                        *owner == PointerButtonSource::Automation(source.token())
                    });
                    return TimeoutAction::Drop;
                }
                // Wiggle by one device pixel so the client sees a real
                // coordinate change each turn -- browsers fire dragover per
                // motion event and may coalesce same-position motions.
                let jitter = if motions_left.is_multiple_of(2) {
                    1.0
                } else {
                    -1.0
                };
                let pos = state.pointer_location + Point::from((jitter, 0.0));
                state.warp_pointer(pos);
                if source.selected_action() == DndAction::Copy || motions_left <= 1 {
                    let time = state.start_time.elapsed().as_millis() as u32;
                    state.pointer_button_event(
                        PointerButtonSource::Automation(source.token()),
                        0x110,
                        ButtonState::Released,
                        time,
                    );
                    TimeoutAction::Drop
                } else {
                    motions_left -= 1;
                    TimeoutAction::ToDuration(DWELL)
                }
            });
    }

    /// Read current committed bounds, not the size of a pending configure.
    /// This is the same Space geometry used by targeted screenshot capture.
    /// Windows parked outside every output are intentionally reported hidden.
    pub(crate) fn window_geometry(&self, id: u64) -> Option<[i32; 4]> {
        let window = self.window_by_id(id)?;
        self.visible_window_geometry(self.space.element_geometry(&window))
    }

    pub(crate) fn visible_window_geometry(
        &self,
        rect: Option<Rectangle<i32, Logical>>,
    ) -> Option<[i32; 4]> {
        let rect = rect?;
        let visible = rect.size.w > 0
            && rect.size.h > 0
            && self
                .space
                .outputs()
                .filter_map(|output| self.space.output_geometry(output))
                .any(|output| rect.overlaps(output));
        visible.then_some([rect.loc.x, rect.loc.y, rect.size.w, rect.size.h])
    }

    /// Drops the active compositor-side key-repeat timer, if any.
    /// Switches the seat keyboard's active XKB layout group
    /// (`wm-set-keyboard-layout!`). Out-of-range indices are logged and
    /// ignored; the modifiers event Smithay broadcasts on exit tells the
    /// focused client about the new group.
    pub(crate) fn set_keyboard_layout(&mut self, spec: guile::KeyboardLayoutSpec) {
        self.restore_unicode_keymap();
        use guile::KeyboardLayoutSpec;
        use smithay::input::keyboard::Layout;
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        keyboard.with_xkb_state(self, |mut ctx| match spec {
            KeyboardLayoutSpec::Next => ctx.cycle_next_layout(),
            KeyboardLayoutSpec::Prev => ctx.cycle_prev_layout(),
            KeyboardLayoutSpec::Index(idx) => {
                let count = ctx.xkb().lock().unwrap().layouts().count();
                if idx < count {
                    ctx.set_layout(Layout(idx as u32));
                } else {
                    tracing::warn!(idx, count, "set-keyboard-layout!: no such layout group");
                }
            }
        });
        self.refresh_keyboard_layouts();
    }

    /// Refresh on seat keymap installation and on an effective group change.
    pub(crate) fn refresh_keyboard_layouts(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let previous = self.keyboard_layout_snapshot.take();
        let update = keyboard.with_xkb_state(self, |ctx| {
            let xkb = ctx.xkb().lock().unwrap();
            // Used only as an identity. Smithay constructs the new keymap
            // before replacing the old one.
            let keymap = unsafe { xkb.keymap() }.get_raw_ptr() as usize;
            let active = xkb.active_layout().0 as usize;
            KeyboardLayoutSnapshot::update(previous.as_ref(), keymap, active, || {
                xkb.layouts()
                    .map(|layout| xkb.layout_name(layout).to_owned())
                    .collect()
            })
        });
        let Some(update) = update else {
            self.keyboard_layout_snapshot = previous;
            return;
        };
        // The helper preflighted key codes using the previous layout.
        self.interrupt_takeover();
        // Layout-group switches and virtual keyboards leave the physical
        // seat keymap intact. A replacement starts a fresh generation.
        if previous
            .as_ref()
            .is_some_and(|old| old.keymap != update.keymap)
        {
            self.keymap_generation += 1;
        }
        let active = update.active;
        let names = Arc::clone(&update.names);
        self.keyboard_layout_snapshot = Some(update);
        if guile::set_keyboard_layouts(Arc::clone(&names), active) {
            let name = names.get(active).map(String::as_str).unwrap_or_default();
            // Re-entrancy guard: a hook that itself switches layouts runs
            // this function again on the direct command path. The snapshot
            // above is still updated, but the nested hook fire is
            // suppressed -- otherwise a hook that always switches to a
            // *different* layout would recurse without bound.
            if self.in_layout_changed_hook {
                tracing::warn!(
                    layout = %name,
                    "handle-keyboard-layout-changed! switched layouts from \
                     inside itself; suppressing the nested hook fire"
                );
                return;
            }
            self.in_layout_changed_hook = true;
            guile::on_keyboard_layout_changed(name);
            self.in_layout_changed_hook = false;
        }
    }

    pub(crate) fn keyboard_layout_group_changed(&self, active: u32) -> bool {
        self.keyboard_layout_snapshot
            .as_ref()
            .is_none_or(|snapshot| snapshot.active != active as usize)
    }

    pub fn cancel_key_repeat(&mut self) {
        if let Some((_, token)) = self.key_repeat.take() {
            self.handle.remove(token);
        }
    }

    fn enqueue_synthetic(
        &mut self,
        actions: Vec<(SyntheticAction, u64)>,
        pin_keyboard_focus: bool,
    ) {
        if self.locked || actions.is_empty() {
            return;
        }
        self.next_synthetic_sequence = self.next_synthetic_sequence.wrapping_add(1);
        let sequence = self.next_synthetic_sequence;
        let keyboard_focus = pin_keyboard_focus.then(|| self.keyboard_focus());
        self.synthetic_actions
            .extend(
                actions
                    .into_iter()
                    .map(|(action, delay_after_ms)| QueuedSyntheticAction {
                        sequence,
                        action,
                        delay_after_ms,
                        keyboard_focus: keyboard_focus.clone(),
                        target_window: None,
                        completes_step: false,
                    }),
            );
        if self.synthetic_timer.is_none() && self.pending_quiet_settle.is_none() {
            self.advance_synthetic_input();
        }
    }

    /// Resolves a toplevel, subsurface, or popup surface back to the owning
    /// managed window ID.
    pub(crate) fn window_id_for_surface_or_popup(&self, surface: &WlSurface) -> Option<u64> {
        let root = self.surface_root(surface);
        if let Some(window) = window_for_surface(&root) {
            return self.id_for_window(&window);
        }
        let popup = self.popups.find_popup(&root)?;
        let popup_root = smithay::desktop::find_popup_root_surface(&popup).ok()?;
        let window = window_for_surface(&popup_root)?;
        self.id_for_window(&window)
    }

    /// Live focused window ID, resolving an open popup back to its root
    /// toplevel and tolerating a freshly destroyed submenu while the root's
    /// `PopupKeyboardGrab` is still installed on the seat.
    fn focused_window_or_popup_id(&self) -> Option<u64> {
        use smithay::reexports::wayland_server::Resource;
        if let Some(surface) = self.keyboard_focus()
            && surface.is_alive()
            && let Some(id) = self.window_id_for_surface_or_popup(&surface)
        {
            return Some(id);
        }
        if let Some(keyboard) = self.seat.get_keyboard()
            && let Some((serial, Some(root_wid))) = self.active_popup_grab
            && keyboard.has_grab(serial)
            && keyboard
                .with_grab(|_, grab| {
                    grab.downcast_ref::<smithay::desktop::PopupKeyboardGrab<MindeState>>()
                        .is_some()
                })
                .unwrap_or(false)
            && self.window_geometry(root_wid).is_some()
        {
            return Some(root_wid);
        }
        None
    }

    fn pointer_grab_failure_reason(
        &self,
        window_id: u64,
    ) -> Option<crate::automation_dnd::FailureReason> {
        use crate::automation_dnd::FailureReason;
        let Some(pointer) = self.seat.get_pointer() else {
            return Some(FailureReason::PointerGrab);
        };
        if !pointer.is_grabbed() {
            return None;
        }
        let is_popup_grab = pointer
            .with_grab(|_, grab| {
                grab.downcast_ref::<smithay::desktop::PopupPointerGrab<MindeState>>()
                    .is_some()
            })
            .unwrap_or(false);
        if is_popup_grab
            && let Some((serial, root)) = self.active_popup_grab
            && pointer.has_grab(serial)
        {
            return if root == Some(window_id) {
                None
            } else {
                Some(FailureReason::PopupGrab)
            };
        }
        Some(if is_popup_grab {
            FailureReason::PopupGrab
        } else {
            FailureReason::PointerGrab
        })
    }

    fn keyboard_interference_reason(
        &self,
        sequence: u64,
        target_window: Option<u64>,
    ) -> Option<crate::automation_dnd::FailureReason> {
        use crate::automation_dnd::FailureReason;
        let Some(keyboard) = self.seat.get_keyboard() else {
            return Some(FailureReason::UserInput);
        };
        if keyboard.is_grabbed() {
            let is_popup_grab = keyboard
                .with_grab(|_, grab| {
                    grab.downcast_ref::<smithay::desktop::PopupKeyboardGrab<MindeState>>()
                        .is_some()
                })
                .unwrap_or(false);
            let own_popup = is_popup_grab
                && target_window.is_some_and(|wid| {
                    self.active_popup_grab.is_some_and(|(serial, root)| {
                        root == Some(wid) && keyboard.has_grab(serial)
                    })
                });
            if !own_popup {
                return Some(if is_popup_grab {
                    FailureReason::PopupGrab
                } else {
                    FailureReason::UserInput
                });
            }
        }
        if keyboard.pressed_keys().iter().any(|kc| {
            !self
                .synthetic_keys
                .iter()
                .any(|(seq, code)| *seq == sequence && *code == kc.raw())
        }) {
            return Some(FailureReason::UserInput);
        }
        None
    }

    fn keyboard_focus_matches_target(
        &self,
        current: Option<&WlSurface>,
        expected: Option<&WlSurface>,
        target_window: Option<u64>,
    ) -> bool {
        if current == expected {
            return true;
        }
        let Some(wid) = target_window else {
            return false;
        };
        self.focused_window_or_popup_id() == Some(wid)
    }

    fn snapshot_pointer_shape(
        &self,
        target_window: u64,
        captured_window: Option<u64>,
    ) -> Option<&'static str> {
        use smithay::input::pointer::{CursorIcon, CursorImageStatus};
        use smithay::reexports::wayland_server::Resource;
        if self.locked {
            return None;
        }
        let focus_surface = self.seat.get_pointer()?.current_focus()?;
        if !focus_surface.is_alive() {
            return None;
        }
        let pointed = self.window_id_for_surface_or_popup(&focus_surface)?;
        if pointed != target_window && captured_window != Some(pointed) {
            return None;
        }
        if self.window_at(self.pointer_location) != Some(pointed) {
            return None;
        }
        let focus_client = self
            .display_handle
            .get_client(focus_surface.id())
            .ok()
            .map(|c| c.id());
        let status = self.cursor_state.status();
        let owner_matches = self.cursor_owner.is_some() && self.cursor_owner == focus_client;
        let is_unowned_default = self.cursor_owner.is_none()
            && matches!(status, CursorImageStatus::Named(CursorIcon::Default));
        if !owner_matches && !is_unowned_default {
            return None;
        }
        match status {
            CursorImageStatus::Named(icon) => Some(icon.name()),
            CursorImageStatus::Hidden => Some("hidden"),
            CursorImageStatus::Surface(surface) => surface.is_alive().then_some("surface"),
        }
    }

    fn snapshot_text_input_state(
        &self,
        target_window: u64,
        captured_window: Option<u64>,
    ) -> Option<&'static str> {
        use smithay::reexports::wayland_server::Resource;
        use smithay::wayland::text_input::TextInputSeat;
        if self.locked {
            return None;
        }
        let focused = self.focused_window_or_popup_id()?;
        if focused != target_window && captured_window != Some(focused) {
            return None;
        }
        let mut saw_committed = false;
        let mut any_enabled = false;
        self.seat.text_input().with_focused_text_input(|ti, _| {
            if let Some(&(_, Some(committed))) = self.text_input_states.get(&ti.id()) {
                saw_committed = true;
                if committed {
                    any_enabled = true;
                }
            }
        });
        if any_enabled {
            Some("enabled")
        } else if saw_committed {
            Some("disabled")
        } else {
            None
        }
    }

    fn cancel_synthetic_sequence(
        &mut self,
        sequence: u64,
        status: crate::automation_dnd::AutomationStatus,
        reason: crate::automation_dnd::FailureReason,
    ) {
        use crate::automation_dnd::{
            AutomationMeta, AutomationOperation, AutomationPhase, failure_reason_name,
            record_and_publish_meta,
        };
        if self
            .active_sequence_activity
            .as_ref()
            .is_some_and(|a| a.sequence == sequence)
        {
            self.active_sequence_activity = None;
        }
        let completed_steps = self.sequence_completed_steps.remove(&sequence);
        tracing::debug!(
            sequence,
            reason = failure_reason_name(reason),
            completed_steps = completed_steps.unwrap_or(0),
            "synthetic input sequence terminated"
        );
        for item in &self.synthetic_actions {
            if item.sequence == sequence
                && let SyntheticAction::FinishSequence { token, .. } = item.action
            {
                record_and_publish_meta(
                    token,
                    AutomationOperation::InputSequence,
                    status,
                    None,
                    None,
                    AutomationMeta {
                        phase: Some(AutomationPhase::Input),
                        reason: Some(reason),
                        completed_steps: Some(completed_steps.unwrap_or(0)),
                        pointer_shape: None,
                        text_input: None,
                    },
                );
            }
        }
        self.synthetic_actions
            .retain(|item| item.sequence != sequence);
        self.release_synthetic_keys(Some(sequence));
        self.release_pointer_buttons(|source| *source == PointerButtonSource::Synthetic(sequence));
    }

    fn advance_synthetic_input(&mut self) {
        use crate::automation_dnd::{
            AutomationMeta, AutomationOperation, AutomationPhase, AutomationStatus, FailureReason,
            record_and_publish_meta,
        };

        const MAX_ZERO_DELAY_STEPS_PER_TURN: usize = 64;
        let mut steps = 0usize;
        loop {
            self.restore_unicode_keymap();
            if self.locked {
                self.cancel_synthetic_input();
                return;
            }
            // Never let later queued input overtake an active adaptive settle.
            if self.pending_quiet_settle.is_some() {
                self.synthetic_timer = None;
                return;
            }
            self.check_takeover();
            let Some(queued) = self.synthetic_actions.pop_front() else {
                self.synthetic_timer = None;
                return;
            };

            // Never cancel the release of a key this sequence itself pressed:
            // opening a submenu or closing a dialog on press shifts focus before
            // the paired release arrives 8 ms later.  If focus left the target
            // window, still release without projecting synthetic chord modifiers
            // onto the unrelated surface.
            let is_key_release = matches!(
                queued.action,
                SyntheticAction::Key { pressed: false, .. }
                    | SyntheticAction::ChordKey { pressed: false, .. }
            );
            let mut release_focus_lost = false;
            if let Some(expected) = queued.keyboard_focus.as_ref() {
                let current = self.keyboard_focus();
                let focus_lost = !self.keyboard_focus_matches_target(
                    current.as_ref(),
                    expected.as_ref(),
                    queued.target_window,
                );
                if is_key_release {
                    release_focus_lost = focus_lost;
                } else {
                    let interfered_reason = queued.target_window.and_then(|_| {
                        self.keyboard_interference_reason(queued.sequence, queued.target_window)
                    });
                    if focus_lost || interfered_reason.is_some() {
                        let reason = interfered_reason.unwrap_or(FailureReason::FocusChanged);
                        let completed_steps =
                            self.sequence_completed_steps.get(&queued.sequence).copied();
                        if let SyntheticAction::FinishSequence { token, .. } = queued.action {
                            record_and_publish_meta(
                                token,
                                AutomationOperation::InputSequence,
                                AutomationStatus::Cancelled,
                                None,
                                None,
                                AutomationMeta {
                                    phase: Some(AutomationPhase::Input),
                                    reason: Some(reason),
                                    completed_steps: Some(completed_steps.unwrap_or(0)),
                                    pointer_shape: None,
                                    text_input: None,
                                },
                            );
                        }
                        self.cancel_synthetic_sequence(
                            queued.sequence,
                            AutomationStatus::Cancelled,
                            reason,
                        );
                        continue;
                    }
                }
            }

            let time = self.start_time.elapsed().as_millis() as u32;
            match queued.action {
                SyntheticAction::Key { code, pressed } => {
                    self.synthetic_key(queued.sequence, code, pressed, None);
                }
                SyntheticAction::ChordKey {
                    code,
                    pressed,
                    mods,
                } => {
                    let effective_mods = if !pressed && release_focus_lost {
                        None
                    } else {
                        Some(mods)
                    };
                    self.synthetic_key(queued.sequence, code, pressed, effective_mods);
                }
                SyntheticAction::Button { code, pressed } => {
                    if pressed && let Some(wid) = queued.target_window {
                        let fail_reason = if self.window_geometry(wid).is_none() {
                            Some(FailureReason::TargetHidden)
                        } else if self.pointer_buttons.any_pressed() {
                            Some(FailureReason::UserInput)
                        } else if let Some(grab_reason) = self.pointer_grab_failure_reason(wid) {
                            Some(grab_reason)
                        } else if self.window_at(self.pointer_location) != Some(wid) {
                            Some(FailureReason::TargetObscured)
                        } else {
                            None
                        };
                        if let Some(reason) = fail_reason {
                            self.cancel_synthetic_sequence(
                                queued.sequence,
                                AutomationStatus::Cancelled,
                                reason,
                            );
                            continue;
                        }
                    }
                    self.pointer_button_event(
                        PointerButtonSource::Synthetic(queued.sequence),
                        code,
                        if pressed {
                            smithay::backend::input::ButtonState::Pressed
                        } else {
                            smithay::backend::input::ButtonState::Released
                        },
                        time,
                    );
                }
                SyntheticAction::ManualButton { code, pressed } => self.pointer_button_event(
                    MANUAL_BUTTON_SOURCE,
                    code,
                    if pressed {
                        smithay::backend::input::ButtonState::Pressed
                    } else {
                        smithay::backend::input::ButtonState::Released
                    },
                    time,
                ),
                SyntheticAction::Move { x, y } => self.warp_pointer((x, y).into()),
                SyntheticAction::MoveInWindow { window_id, rx, ry } => {
                    let Some([wx, wy, ww, wh]) = self.window_geometry(window_id) else {
                        self.cancel_synthetic_sequence(
                            queued.sequence,
                            AutomationStatus::Cancelled,
                            FailureReason::TargetHidden,
                        );
                        continue;
                    };
                    if rx < 0.0 || ry < 0.0 || rx >= f64::from(ww) || ry >= f64::from(wh) {
                        self.cancel_synthetic_sequence(
                            queued.sequence,
                            AutomationStatus::Failed,
                            FailureReason::OutOfBounds,
                        );
                        continue;
                    }
                    let pos = Point::from((f64::from(wx) + rx, f64::from(wy) + ry));
                    let own_button_held = self
                        .pointer_buttons
                        .only_owned_by(PointerButtonSource::Synthetic(queued.sequence));
                    let foreign_button_held =
                        self.pointer_buttons.any_pressed() && !own_button_held;
                    let fail_reason = if foreign_button_held {
                        Some(FailureReason::UserInput)
                    } else if let Some(grab_reason) = self.pointer_grab_failure_reason(window_id) {
                        Some(grab_reason)
                    } else if !own_button_held && self.window_at(pos) != Some(window_id) {
                        Some(FailureReason::TargetObscured)
                    } else {
                        None
                    };
                    if let Some(reason) = fail_reason {
                        self.cancel_synthetic_sequence(
                            queued.sequence,
                            AutomationStatus::Cancelled,
                            reason,
                        );
                        continue;
                    }
                    self.warp_pointer(pos);
                }
                SyntheticAction::MoveRel { dx, dy } => {
                    let pos = self.pointer_location + Point::from((dx, dy));
                    self.warp_pointer(pos);
                }
                SyntheticAction::Scroll { dx, dy } => {
                    if let Some(wid) = queued.target_window {
                        let fail_reason = if self.window_geometry(wid).is_none() {
                            Some(FailureReason::TargetHidden)
                        } else if let Some(grab_reason) = self.pointer_grab_failure_reason(wid) {
                            Some(grab_reason)
                        } else if self.window_at(self.pointer_location) != Some(wid) {
                            Some(FailureReason::TargetObscured)
                        } else {
                            None
                        };
                        if let Some(reason) = fail_reason {
                            self.cancel_synthetic_sequence(
                                queued.sequence,
                                AutomationStatus::Cancelled,
                                reason,
                            );
                            continue;
                        }
                    }
                    use smithay::backend::input::{Axis, AxisSource};
                    // dx/dy are wheel notches (1.0 = one physical wheel click).
                    // Browsers (Firefox/Zen) ignore purely continuous axis values
                    // from a Wheel source; they key off the discrete value120
                    // amount, so send both plus the conventional ~15 px/notch
                    // continuous value in the same frame.
                    const PX_PER_NOTCH: f64 = 15.0;
                    let mut frame =
                        smithay::input::pointer::AxisFrame::new(time).source(AxisSource::Wheel);
                    if dx != 0.0 {
                        frame = frame
                            .value(Axis::Horizontal, dx * PX_PER_NOTCH)
                            .v120(Axis::Horizontal, (dx * 120.0).round() as i32);
                    }
                    if dy != 0.0 {
                        frame = frame
                            .value(Axis::Vertical, dy * PX_PER_NOTCH)
                            .v120(Axis::Vertical, (dy * 120.0).round() as i32);
                    }
                    self.pointer_axis_frame(frame);
                }
                SyntheticAction::Unicode { ch } => {
                    if !self.synthetic_unicode(ch) && queued.target_window.is_some() {
                        self.cancel_synthetic_sequence(
                            queued.sequence,
                            AutomationStatus::Failed,
                            FailureReason::KeymapUnavailable,
                        );
                        continue;
                    }
                }
                SyntheticAction::Hover => {
                    if let Some(wid) = queued.target_window {
                        let fail_reason = if self.window_geometry(wid).is_none() {
                            Some(FailureReason::TargetHidden)
                        } else if let Some(grab_reason) = self.pointer_grab_failure_reason(wid) {
                            Some(grab_reason)
                        } else if self.window_at(self.pointer_location) != Some(wid) {
                            Some(FailureReason::TargetObscured)
                        } else {
                            None
                        };
                        if let Some(reason) = fail_reason {
                            self.cancel_synthetic_sequence(
                                queued.sequence,
                                AutomationStatus::Cancelled,
                                reason,
                            );
                            continue;
                        }
                    }
                    let pos = self.pointer_location;
                    self.warp_pointer(pos);
                }
                SyntheticAction::Wait => {}
                SyntheticAction::BeginActivityTrack {
                    window_id,
                    target_parent,
                    target_pid,
                } => {
                    self.active_sequence_activity = Some(ActiveSequenceActivity {
                        sequence: queued.sequence,
                        window_id,
                        target_parent,
                        target_pid,
                        saw_activity: false,
                    });
                }
                SyntheticAction::FinishSequence {
                    token,
                    window_id,
                    target_parent,
                    target_pid,
                    step_count,
                    settle_ms,
                    wait_quiet_ms,
                    screenshot,
                } => {
                    self.sequence_completed_steps.remove(&queued.sequence);
                    let prior_activity = self
                        .active_sequence_activity
                        .take()
                        .is_some_and(|a| a.sequence == queued.sequence && a.saw_activity);
                    if wait_quiet_ms > 0 {
                        self.arm_quiet_settle(
                            token,
                            window_id,
                            target_parent,
                            target_pid,
                            step_count,
                            settle_ms,
                            wait_quiet_ms,
                            prior_activity,
                            screenshot,
                        );
                        // Pause queue dispatch until this adaptive barrier settles.
                        if self.pending_quiet_settle.is_some() {
                            self.synthetic_timer = None;
                            return;
                        }
                    } else {
                        self.complete_input_sequence(
                            token,
                            window_id,
                            target_parent,
                            target_pid,
                            step_count,
                            screenshot,
                            None,
                        );
                    }
                }
            }
            if queued.completes_step {
                *self
                    .sequence_completed_steps
                    .entry(queued.sequence)
                    .or_insert(0) += 1;
            }

            let mut delay = if self.pending_unicode.is_some() {
                // X11 clients look up keycodes in the server's current map.
                // For consecutive strokes Xwayland has to load the restored
                // map and the next override first. Flush before starting the
                // timer so rendering does not shorten the lookup interval.
                let _ = self.display_handle.flush_clients();
                queued.delay_after_ms.max(120)
            } else {
                queued.delay_after_ms
            };
            if self.synthetic_actions.is_empty() && self.pending_unicode.is_none() {
                self.synthetic_timer = None;
                return;
            }
            steps += 1;
            if delay == 0 && steps < MAX_ZERO_DELAY_STEPS_PER_TURN {
                continue;
            }
            if delay == 0 {
                delay = 1;
            }
            let timer = smithay::reexports::calloop::timer::Timer::from_duration(
                Duration::from_millis(delay),
            );
            match self.handle.insert_source(timer, |_, _, state| {
                state.synthetic_timer = None;
                state.advance_synthetic_input();
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            }) {
                Ok(token) => {
                    self.synthetic_timer = Some(token);
                    return;
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to schedule synthetic input");
                    self.synthetic_timer = None;
                    self.interrupt_takeover();
                    if queued.target_window.is_some() {
                        self.cancel_synthetic_sequence(
                            queued.sequence,
                            AutomationStatus::Failed,
                            FailureReason::InternalError,
                        );
                    }
                    steps = 0;
                }
            }
        }
    }

    fn synthetic_key(&mut self, sequence: u64, code: u32, pressed: bool, mods: Option<u32>) {
        use smithay::{
            backend::input::KeyState,
            input::keyboard::{FilterResult, xkb},
        };
        if !pressed {
            let Some(index) = self
                .synthetic_keys
                .iter()
                .position(|entry| *entry == (sequence, code))
            else {
                return;
            };
            self.synthetic_keys.remove(index);
            // If the user physically holds the same keycode, drop synthetic
            // ownership without synthesizing an early release into the seat.
            if self.keyboard_presses.is_physically_held(code) {
                return;
            }
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let keycode = xkb::Keycode::new(code);
        if pressed {
            // A physically held modifier is borrowed, never owned/released.
            if keyboard.pressed_keys().contains(&keycode) {
                return;
            }
            self.synthetic_keys.push((sequence, code));
        }
        let time = self.start_time.elapsed().as_millis() as u32;
        let projected_mask = mods.map(|wanted| {
            keyboard.with_xkb_state(self, |ctx| {
                let xkb = ctx.xkb().lock().unwrap();
                let keymap = unsafe { xkb.keymap() };
                [
                    (1, xkb::MOD_NAME_SHIFT),
                    (4, xkb::MOD_NAME_CTRL),
                    (8, xkb::MOD_NAME_ALT),
                    (64, xkb::MOD_NAME_LOGO),
                ]
                .into_iter()
                .filter(|(bit, _)| wanted & bit != 0)
                .filter_map(|(_, name)| {
                    let index = keymap.mod_get_index(name);
                    (index < 32).then(|| 1u32 << index)
                })
                .fold(0, |mask, bit| mask | bit)
            })
        });
        keyboard.input::<(), _>(
            self,
            keycode,
            if pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            },
            SERIAL_COUNTER.next_serial(),
            time,
            |data, actual, _| {
                data.synthetic_key_modifiers = mods.zip(projected_mask).map(|(wanted, mask)| {
                    let mut projected = *actual;
                    projected.shift = wanted & 1 != 0;
                    projected.ctrl = wanted & 4 != 0;
                    projected.alt = wanted & 8 != 0;
                    projected.logo = wanted & 64 != 0;
                    projected.iso_level3_shift = false;
                    projected.iso_level5_shift = false;
                    projected.serialized.depressed = mask;
                    projected.serialized.latched = 0;
                    (projected, *actual)
                });
                FilterResult::Forward
            },
        );
        self.synthetic_key_modifiers = None;
    }

    fn release_synthetic_keys(&mut self, sequence: Option<u64>) {
        while let Some(&(owner, code)) = self
            .synthetic_keys
            .iter()
            .rfind(|(owner, _)| sequence.is_none_or(|sequence| sequence == *owner))
        {
            self.synthetic_key(owner, code, false, None);
        }
    }

    fn synthetic_unicode(&mut self, ch: char) -> bool {
        use smithay::{backend::input::KeyState, reexports::wayland_server::Resource};
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        let Some(client) = self.keyboard_focus().and_then(|surface| surface.client()) else {
            return false;
        };
        let keyboards: Vec<_> = keyboard.client_keyboards(&client).collect();
        let pressed = keyboard.pressed_keys();
        let modifiers = keyboard.modifier_state().serialized;
        let deferred = client
            .get_data::<smithay::xwayland::XWaylandClientData>()
            .is_some();
        // The closure receives `self` as its data argument, so lend it the cache.
        let generation = self.keymap_generation;
        let mut cache = std::mem::take(&mut self.unicode_keymaps);
        self.unicode_stroke = keyboard.with_xkb_state(self, |ctx| {
            let guard = ctx.xkb().lock().unwrap();
            // The keymap stays inside its owning guard throughout preparation.
            let original = unsafe { guard.keymap() };
            let keycode = (9..=255).find(|code| {
                let code = xkb::Keycode::new(*code);
                !pressed.contains(&code) && original.key_get_name(code).is_some()
            })?;
            let (temporary, restore) = cache.lookup(generation, original, keycode, ch)?;
            crate::unicode_input::UnicodeStroke::prepare(
                temporary,
                restore,
                modifiers,
                keyboards.clone(),
                keycode,
                deferred,
            )
        });
        self.unicode_keymaps = cache;
        if self.unicode_stroke.is_none() {
            // Never log the typed character.
            tracing::warn!("cannot prepare Unicode keymap");
            return false;
        }
        // Pass through Smithay's normal forwarding/grab path first: it
        // restores the seat keymap if a virtual keyboard was last active.
        // KeyboardFocusTarget replaces this reserved stroke with the complete
        // temporary-map transaction. No physical XKB state is updated.
        for state in [KeyState::Pressed, KeyState::Released] {
            keyboard.input_forward(
                self,
                xkb::Keycode::new(crate::unicode_input::KEYCODE),
                state,
                SERIAL_COUNTER.next_serial(),
                self.start_time.elapsed().as_millis() as u32,
                false,
            );
        }
        let stroke = self.unicode_stroke.take();
        if deferred {
            self.pending_unicode = stroke;
        }
        true
    }

    pub(crate) fn restore_unicode_keymap(&mut self) {
        if let Some(stroke) = self.pending_unicode.take() {
            stroke.restore();
        }
    }

    /// Cancel queued automation and balance only the presses it owns.
    pub(crate) fn cancel_synthetic_input(&mut self) {
        use crate::automation_dnd::{
            AutomationMeta, AutomationOperation, AutomationPhase, AutomationStatus, FailureReason,
            record_and_publish_meta,
        };
        let reason = if self.locked {
            FailureReason::Locked
        } else {
            FailureReason::UserInput
        };
        self.restore_unicode_keymap();
        self.active_sequence_activity = None;
        self.cancel_quiet_settle(AutomationStatus::Cancelled, reason);
        let mut completed_map = std::mem::take(&mut self.sequence_completed_steps);
        for item in self.synthetic_actions.drain(..) {
            if let SyntheticAction::FinishSequence {
                token, step_count, ..
            } = item.action
            {
                let completed = completed_map.remove(&item.sequence).unwrap_or(0);
                let phase = if completed >= step_count {
                    AutomationPhase::Settle
                } else {
                    AutomationPhase::Input
                };
                record_and_publish_meta(
                    token,
                    AutomationOperation::InputSequence,
                    AutomationStatus::Cancelled,
                    None,
                    None,
                    AutomationMeta {
                        phase: Some(phase),
                        reason: Some(reason),
                        completed_steps: Some(completed),
                        pointer_shape: None,
                        text_input: None,
                    },
                );
            }
        }
        if let Some(timer) = self.synthetic_timer.take() {
            self.handle.remove(timer);
        }
        self.release_synthetic_keys(None);
        self.release_pointer_buttons(|source| matches!(source, PointerButtonSource::Synthetic(_)));
    }

    #[allow(clippy::too_many_arguments)]
    fn complete_input_sequence(
        &mut self,
        token: u64,
        window_id: u64,
        target_parent: Option<u64>,
        target_pid: Option<u32>,
        step_count: u32,
        screenshot: Option<crate::guile::SequenceScreenshot>,
        settle: Option<crate::automation_dnd::SettleOutcome>,
    ) {
        use crate::automation_dnd::{
            AutomationMeta, AutomationOperation, AutomationPhase, AutomationStatus, FailureReason,
            record_and_publish_meta,
        };
        if self.locked {
            record_and_publish_meta(
                token,
                AutomationOperation::InputSequence,
                AutomationStatus::Cancelled,
                None,
                settle,
                AutomationMeta {
                    phase: Some(if settle.is_some() {
                        AutomationPhase::Settle
                    } else {
                        AutomationPhase::Capture
                    }),
                    reason: Some(FailureReason::Locked),
                    completed_steps: Some(step_count),
                    pointer_shape: None,
                    text_input: None,
                },
            );
            return;
        }
        match screenshot {
            Some(shot) => {
                let target = if shot.capture_focused {
                    // Use live seat keyboard focus (never stale desktop
                    // selection while a layer surface holds focus), resolving
                    // an open popup back to its root toplevel, and restrict
                    // capture to the target window, its parent (when closing a
                    // dialog), a transient child, or a same-PID window
                    // snapshotted before unmap.
                    let focused_id = self.focused_window_or_popup_id();
                    let effective_pid = target_pid.or_else(|| self.window_pid(window_id));
                    let allowed = focused_id.filter(|&fid| {
                        focused_capture_target_allowed(
                            window_id,
                            target_parent,
                            effective_pid,
                            fid,
                            self.window_hints(fid).and_then(|h| h.parent),
                            self.window_pid(fid),
                        )
                    });
                    let Some(target_id) = allowed else {
                        record_and_publish_meta(
                            token,
                            AutomationOperation::InputSequence,
                            AutomationStatus::Failed,
                            None,
                            settle,
                            AutomationMeta {
                                phase: Some(AutomationPhase::Capture),
                                reason: Some(FailureReason::CaptureUnauthorized),
                                completed_steps: Some(step_count),
                                pointer_shape: None,
                                text_input: None,
                            },
                        );
                        return;
                    };
                    Some(target_id)
                } else {
                    // Fail closed if the target window disappeared or hid;
                    // never silently widen capture scope to an entire output.
                    Some(window_id)
                };
                let pointer_shape = self.snapshot_pointer_shape(window_id, target);
                let text_input = self.snapshot_text_input_state(window_id, target);
                let meta = AutomationMeta {
                    phase: None,
                    reason: None,
                    completed_steps: Some(step_count),
                    pointer_shape,
                    text_input,
                };
                self.queue_screenshot(
                    shot.destination,
                    target,
                    token,
                    shot.grid_step,
                    None,
                    1,
                    AutomationOperation::InputSequence,
                    settle,
                    meta,
                );
            }
            None => {
                let pointer_shape = self.snapshot_pointer_shape(window_id, None);
                let text_input = self.snapshot_text_input_state(window_id, None);
                record_and_publish_meta(
                    token,
                    AutomationOperation::InputSequence,
                    AutomationStatus::Done,
                    None,
                    settle,
                    AutomationMeta {
                        phase: None,
                        reason: None,
                        completed_steps: None,
                        pointer_shape,
                        text_input,
                    },
                );
            }
        }
    }

    fn cancel_quiet_settle(
        &mut self,
        status: crate::automation_dnd::AutomationStatus,
        reason: crate::automation_dnd::FailureReason,
    ) {
        use crate::automation_dnd::{
            AutomationMeta, AutomationOperation, AutomationPhase, record_and_publish_meta,
        };
        if let Some(mut pending) = self.pending_quiet_settle.take() {
            if let Some(timer) = pending.timer.take() {
                self.handle.remove(timer);
            }
            record_and_publish_meta(
                pending.token,
                AutomationOperation::InputSequence,
                status,
                None,
                None,
                AutomationMeta {
                    phase: Some(AutomationPhase::Settle),
                    reason: Some(reason),
                    completed_steps: Some(pending.step_count),
                    pointer_shape: None,
                    text_input: None,
                },
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn arm_quiet_settle(
        &mut self,
        token: u64,
        window_id: u64,
        target_parent: Option<u64>,
        target_pid: Option<u32>,
        step_count: u32,
        settle_ms: u64,
        wait_quiet_ms: u64,
        prior_activity: bool,
        screenshot: Option<crate::guile::SequenceScreenshot>,
    ) {
        use crate::automation_dnd::{
            AutomationMeta, AutomationOperation, AutomationPhase, AutomationStatus, FailureReason,
            record_and_publish_meta,
        };
        self.cancel_quiet_settle(AutomationStatus::Cancelled, FailureReason::UserInput);
        if self.locked {
            record_and_publish_meta(
                token,
                AutomationOperation::InputSequence,
                AutomationStatus::Cancelled,
                None,
                None,
                AutomationMeta {
                    phase: Some(AutomationPhase::Settle),
                    reason: Some(FailureReason::Locked),
                    completed_steps: Some(step_count),
                    pointer_shape: None,
                    text_input: None,
                },
            );
            return;
        }
        let quiet_ms = settle_ms.clamp(80, 1000);
        let now = std::time::Instant::now();
        let deadline = now + Duration::from_millis(wait_quiet_ms);
        let initial_wait_ms = if prior_activity {
            wait_quiet_ms.min(quiet_ms)
        } else {
            wait_quiet_ms.min(quiet_ms.max(450))
        };
        self.pending_quiet_settle = Some(PendingQuietSettle {
            token,
            window_id,
            target_parent,
            target_pid,
            step_count,
            screenshot,
            quiet_ms,
            deadline,
            saw_activity: prior_activity,
            timer: None,
        });
        self.schedule_quiet_settle_timer(Duration::from_millis(initial_wait_ms));
    }

    fn schedule_quiet_settle_timer(&mut self, delay: Duration) {
        let Some(pending) = self.pending_quiet_settle.as_mut() else {
            return;
        };
        if let Some(old) = pending.timer.take() {
            self.handle.remove(old);
        }
        let expected_token = pending.token;
        let timer = smithay::reexports::calloop::timer::Timer::from_duration(delay);
        match self.handle.insert_source(timer, move |_, _, state| {
            if state
                .pending_quiet_settle
                .as_ref()
                .is_some_and(|p| p.token == expected_token)
            {
                state.finish_quiet_settle();
            }
            smithay::reexports::calloop::timer::TimeoutAction::Drop
        }) {
            Ok(reg) => {
                if let Some(pending) = self.pending_quiet_settle.as_mut() {
                    pending.timer = Some(reg);
                }
            }
            Err(error) => {
                tracing::warn!(%error, "failed to schedule quiet-settle timer");
                self.cancel_quiet_settle(
                    crate::automation_dnd::AutomationStatus::Failed,
                    crate::automation_dnd::FailureReason::InternalError,
                );
                if !self.locked
                    && self.synthetic_timer.is_none()
                    && self.pending_quiet_settle.is_none()
                    && !self.synthetic_actions.is_empty()
                {
                    self.advance_synthetic_input();
                }
            }
        }
    }

    fn finish_quiet_settle(&mut self) {
        let Some(mut pending) = self.pending_quiet_settle.take() else {
            return;
        };
        if let Some(timer) = pending.timer.take() {
            self.handle.remove(timer);
        }
        let outcome = if !pending.saw_activity {
            crate::automation_dnd::SettleOutcome::NoChange
        } else if std::time::Instant::now() >= pending.deadline {
            crate::automation_dnd::SettleOutcome::Timeout
        } else {
            crate::automation_dnd::SettleOutcome::Quiet
        };
        self.complete_input_sequence(
            pending.token,
            pending.window_id,
            pending.target_parent,
            pending.target_pid,
            pending.step_count,
            pending.screenshot,
            Some(outcome),
        );
        // Resume any subsequent queued input now that this barrier has completed.
        if !self.locked
            && self.synthetic_timer.is_none()
            && self.pending_quiet_settle.is_none()
            && !self.synthetic_actions.is_empty()
        {
            self.advance_synthetic_input();
        }
    }

    pub(crate) fn note_quiet_settle_commit(&mut self, window: &Window, meaningful_damage: bool) {
        if !meaningful_damage
            || (self.pending_quiet_settle.is_none() && self.active_sequence_activity.is_none())
        {
            return;
        }
        if let Some(wid) = self.id_for_window(window) {
            self.note_quiet_settle_window_event(wid, false);
        }
    }

    fn note_quiet_settle_window_event(&mut self, wid: u64, is_unmap: bool) {
        if self.locked {
            self.active_sequence_activity = None;
            self.cancel_quiet_settle(
                crate::automation_dnd::AutomationStatus::Cancelled,
                crate::automation_dnd::FailureReason::Locked,
            );
            return;
        }
        if self.active_sequence_activity.is_none() && self.pending_quiet_settle.is_none() {
            return;
        }
        let w_parent = self.window_hints(wid).and_then(|h| h.parent);
        let w_pid = self.window_pid(wid);
        let w_visible = self.window_geometry(wid).is_some();
        let live_focused = self
            .keyboard_focus()
            .and_then(|surface| self.window_id_for_surface_or_popup(&surface));

        if let Some((target_id, target_parent, target_pid)) = self
            .active_sequence_activity
            .as_ref()
            .map(|a| (a.window_id, a.target_parent, a.target_pid))
        {
            let effective_pid = target_pid.or_else(|| self.window_pid(target_id));
            if quiet_settle_window_relevant(
                target_id,
                target_parent,
                effective_pid,
                wid,
                w_parent,
                w_pid,
                w_visible,
                live_focused,
                is_unmap,
            ) && let Some(active) = self.active_sequence_activity.as_mut()
            {
                active.saw_activity = true;
            }
        }

        let Some((target_id, target_parent, target_pid)) = self
            .pending_quiet_settle
            .as_ref()
            .map(|p| (p.window_id, p.target_parent, p.target_pid))
        else {
            return;
        };
        let effective_pid = target_pid.or_else(|| self.window_pid(target_id));
        if !quiet_settle_window_relevant(
            target_id,
            target_parent,
            effective_pid,
            wid,
            w_parent,
            w_pid,
            w_visible,
            live_focused,
            is_unmap,
        ) {
            return;
        }
        let now = std::time::Instant::now();
        let Some((deadline, quiet_ms)) = self.pending_quiet_settle.as_mut().map(|p| {
            p.saw_activity = true;
            (p.deadline, p.quiet_ms)
        }) else {
            return;
        };
        if now >= deadline {
            self.finish_quiet_settle();
        } else {
            let remaining = deadline.saturating_duration_since(now);
            let next = remaining.min(Duration::from_millis(quiet_ms));
            self.schedule_quiet_settle_timer(next);
        }
    }

    fn synthetic_keymap(&mut self, lookup: Lookup) -> Option<&SyntheticLayout> {
        let keyboard = self.seat.get_keyboard()?;
        let mut cache = std::mem::take(&mut self.synthetic_keymaps);
        let layout = keyboard.with_xkb_state(self, |ctx| {
            let guard = ctx.xkb().lock().unwrap();
            // The borrowed keymap is only used inside this guard.
            let keymap = unsafe { guard.keymap() };
            let layout = guard.active_layout().0;
            cache.prepare(keymap, layout, &lookup);
            layout
        });
        self.synthetic_keymaps = cache;
        Some(self.synthetic_keymaps.layout(layout))
    }

    /// Synthesizes one key press/release pair, wrapped in the requested
    /// modifiers (Scheme bitmask: shift=1 ctrl=4 alt=8 super=64), into the
    /// focused window (send-raw-key / meta / remapped keys).
    fn send_key(&mut self, mods: u32, keysym_name: &str) {
        if let Some(actions) = self.key_actions(mods, keysym_name) {
            self.enqueue_synthetic(actions, true);
        }
    }

    fn key_actions(&mut self, mods: u32, keysym_name: &str) -> Option<Vec<(SyntheticAction, u64)>> {
        use smithay::input::keyboard::xkb;

        let normalized_name = if keysym_name == "Enter" {
            "Return"
        } else {
            keysym_name
        };
        let target = xkb::keysym_from_name(normalized_name, xkb::KEYSYM_NO_FLAGS);
        if target.raw() == xkb::keysyms::KEY_NoSymbol {
            tracing::warn!(keysym_name, "wm-send-key: unknown keysym name");
            return None;
        }
        let keymap = self.synthetic_keymap(Lookup::Shortcuts)?;
        let found = keymap.shortcut(target);
        let shift = keymap.modifier(xkb::keysyms::KEY_Shift_L);
        let ctrl = keymap.modifier(xkb::keysyms::KEY_Control_L);
        let alt = keymap.modifier(xkb::keysyms::KEY_Alt_L);
        let superk = keymap.modifier(xkb::keysyms::KEY_Super_L);

        let Some((kc, shifted)) = found else {
            tracing::warn!(keysym_name, "wm-send-key: keysym not in the active layout");
            return None;
        };
        let mut mod_keys = [xkb::Keycode::new(0); 4];
        let mut mod_count = 0;
        for (bit, key) in [(1u32, shift), (4, ctrl), (8, alt), (64, superk)] {
            if mods & bit != 0 {
                let Some(kc) = key else {
                    tracing::warn!(mods, "wm-send-key: modifier key not found in layout");
                    return None;
                };
                mod_keys[mod_count] = kc;
                mod_count += 1;
            }
        }
        // A shift-level keysym ("A", "colon" on some layouts) needs Shift
        // held even when the caller didn't ask for it.
        if shifted && mods & 1 == 0 {
            let Some(s) = shift else {
                tracing::warn!(keysym_name, "wm-send-key: no Shift key found");
                return None;
            };
            mod_keys[mod_count] = s;
            mod_count += 1;
        }

        let mod_keys = &mod_keys[..mod_count];
        let mut actions = Vec::with_capacity(2 * (mod_count + 1));
        for &m in mod_keys {
            actions.push((
                SyntheticAction::Key {
                    code: m.raw(),
                    pressed: true,
                },
                8,
            ));
        }
        actions.push((
            SyntheticAction::ChordKey {
                code: kc.raw(),
                pressed: true,
                mods: mods | u32::from(shifted),
            },
            8,
        ));
        actions.push((
            SyntheticAction::ChordKey {
                code: kc.raw(),
                pressed: false,
                mods: mods | u32::from(shifted),
            },
            8,
        ));
        for &m in mod_keys.iter().rev() {
            actions.push((
                SyntheticAction::Key {
                    code: m.raw(),
                    pressed: false,
                },
                8,
            ));
        }
        Some(actions)
    }

    /// Executes a typed, window-bound input sequence: translates
    /// window-relative coordinates against the window's live geometry,
    /// pre-builds every key/pointer action before queueing, pins keyboard
    /// focus on keyboard steps only (so a click opening a dialog still
    /// settles and captures), and signals completion on `token`.
    fn run_input_sequence(
        &mut self,
        window_id: u64,
        steps: Vec<crate::guile::InputStep>,
        settle_ms: u64,
        wait_quiet_ms: u64,
        screenshot: Option<crate::guile::SequenceScreenshot>,
        token: u64,
    ) {
        use crate::automation_dnd::{
            AutomationMeta, AutomationOperation, AutomationPhase, AutomationStatus, FailureReason,
            record_and_publish_meta,
        };
        use crate::guile::InputStep;

        let fail_with = |status: AutomationStatus, reason: FailureReason| {
            record_and_publish_meta(
                token,
                AutomationOperation::InputSequence,
                status,
                None,
                None,
                AutomationMeta {
                    phase: Some(AutomationPhase::Input),
                    reason: Some(reason),
                    completed_steps: Some(0),
                    pointer_shape: None,
                    text_input: None,
                },
            );
        };
        if self.locked {
            fail_with(AutomationStatus::Cancelled, FailureReason::Locked);
            return;
        }
        let Some([_wx, _wy, ww, wh]) = self.window_geometry(window_id) else {
            fail_with(AutomationStatus::Failed, FailureReason::TargetHidden);
            return;
        };
        let expected_focus = self
            .window_by_id(window_id)
            .and_then(|window| window.wl_surface().map(|surface| surface.into_owned()));
        let target_parent = self.window_hints(window_id).and_then(|h| h.parent);
        let target_pid = self.window_pid(window_id);
        let step_count = steps.len() as u32;

        // (action, delay_after_ms, pin_keyboard_focus, completes_step)
        let mut planned: Vec<(SyntheticAction, u64, bool, bool)> = Vec::new();
        if wait_quiet_ms > 0 {
            planned.push((
                SyntheticAction::BeginActivityTrack {
                    window_id,
                    target_parent,
                    target_pid,
                },
                0,
                false,
                false,
            ));
        }
        let mut needs_keyboard = false;
        let in_bounds = |x: i32, y: i32| x >= 0 && y >= 0 && x < ww && y < wh;

        for step in steps {
            let before_len = planned.len();
            match step {
                InputStep::Move { x, y } => {
                    if !in_bounds(x, y) {
                        fail_with(AutomationStatus::Failed, FailureReason::OutOfBounds);
                        return;
                    }
                    planned.push((
                        SyntheticAction::MoveInWindow {
                            window_id,
                            rx: f64::from(x),
                            ry: f64::from(y),
                        },
                        30,
                        false,
                        false,
                    ));
                }
                InputStep::Click {
                    x,
                    y,
                    button,
                    count,
                } => {
                    if let (Some(rx), Some(ry)) = (x, y) {
                        if !in_bounds(rx, ry) {
                            fail_with(AutomationStatus::Failed, FailureReason::OutOfBounds);
                            return;
                        }
                        planned.push((
                            SyntheticAction::MoveInWindow {
                                window_id,
                                rx: f64::from(rx),
                                ry: f64::from(ry),
                            },
                            80,
                            false,
                            false,
                        ));
                    } else {
                        planned.push((SyntheticAction::Hover, 80, false, false));
                    }
                    let code = synthetic_button_code(button);
                    for click in 0..count {
                        planned.push((
                            SyntheticAction::Button {
                                code,
                                pressed: true,
                            },
                            35,
                            false,
                            false,
                        ));
                        planned.push((
                            SyntheticAction::Button {
                                code,
                                pressed: false,
                            },
                            if click + 1 < count { 70 } else { 40 },
                            false,
                            false,
                        ));
                    }
                }
                InputStep::Drag {
                    x1,
                    y1,
                    x2,
                    y2,
                    steps,
                } => {
                    if !in_bounds(x1, y1) || !in_bounds(x2, y2) {
                        fail_with(AutomationStatus::Failed, FailureReason::OutOfBounds);
                        return;
                    }
                    const STEP_MS: u64 = 15;
                    let from = (f64::from(x1), f64::from(y1));
                    let to = (f64::from(x2), f64::from(y2));
                    let code = synthetic_button_code(1);
                    planned.push((
                        SyntheticAction::MoveInWindow {
                            window_id,
                            rx: from.0,
                            ry: from.1,
                        },
                        80,
                        false,
                        false,
                    ));
                    planned.push((
                        SyntheticAction::Button {
                            code,
                            pressed: true,
                        },
                        50,
                        false,
                        false,
                    ));
                    for idx in 1..=steps {
                        let t = f64::from(idx) / f64::from(steps);
                        planned.push((
                            SyntheticAction::MoveInWindow {
                                window_id,
                                rx: from.0 + (to.0 - from.0) * t,
                                ry: from.1 + (to.1 - from.1) * t,
                            },
                            if idx == steps { 60 } else { STEP_MS },
                            false,
                            false,
                        ));
                    }
                    planned.push((
                        SyntheticAction::Button {
                            code,
                            pressed: false,
                        },
                        40,
                        false,
                        false,
                    ));
                }
                InputStep::Key { mods, keysym } => {
                    needs_keyboard = true;
                    let Some(actions) = self.key_actions(mods, &keysym) else {
                        fail_with(AutomationStatus::Failed, FailureReason::KeymapUnavailable);
                        return;
                    };
                    for (action, delay) in actions {
                        planned.push((action, delay, true, false));
                    }
                    if let Some(last) = planned.last_mut() {
                        last.1 = last.1.max(30);
                    }
                }
                InputStep::Type { text, delay_ms } => {
                    needs_keyboard = true;
                    if text.is_empty() {
                        planned.push((SyntheticAction::Wait, 0, true, false));
                    } else {
                        let Some(actions) = self.string_actions(&text, delay_ms) else {
                            fail_with(AutomationStatus::Failed, FailureReason::KeymapUnavailable);
                            return;
                        };
                        for (action, delay) in actions {
                            planned.push((action, delay, true, false));
                        }
                        if let Some(last) = planned.last_mut() {
                            last.1 = last.1.max(30);
                        }
                    }
                }
                InputStep::Replace { text, delay_ms } => {
                    needs_keyboard = true;
                    let Some(select_all) = self.key_actions(4, "a") else {
                        fail_with(AutomationStatus::Failed, FailureReason::KeymapUnavailable);
                        return;
                    };
                    let Some(backspace) = self.key_actions(0, "BackSpace") else {
                        fail_with(AutomationStatus::Failed, FailureReason::KeymapUnavailable);
                        return;
                    };
                    for (action, delay) in select_all {
                        planned.push((action, delay, true, false));
                    }
                    planned.push((SyntheticAction::Wait, 40, true, false));
                    for (action, delay) in backspace {
                        planned.push((action, delay, true, false));
                    }
                    planned.push((SyntheticAction::Wait, 40, true, false));
                    if !text.is_empty() {
                        let Some(typed) = self.string_actions(&text, delay_ms) else {
                            fail_with(AutomationStatus::Failed, FailureReason::KeymapUnavailable);
                            return;
                        };
                        for (action, delay) in typed {
                            planned.push((action, delay, true, false));
                        }
                        if let Some(last) = planned.last_mut() {
                            last.1 = last.1.max(30);
                        }
                    }
                }
                InputStep::Paste => {
                    needs_keyboard = true;
                    let Some(actions) = self.key_actions(4, "v") else {
                        fail_with(AutomationStatus::Failed, FailureReason::KeymapUnavailable);
                        return;
                    };
                    for (action, delay) in actions {
                        planned.push((action, delay, true, false));
                    }
                    if let Some(last) = planned.last_mut() {
                        last.1 = last.1.max(40);
                    }
                }
                InputStep::Scroll { x, y, dx, dy } => {
                    if let (Some(rx), Some(ry)) = (x, y) {
                        if !in_bounds(rx, ry) {
                            fail_with(AutomationStatus::Failed, FailureReason::OutOfBounds);
                            return;
                        }
                        planned.push((
                            SyntheticAction::MoveInWindow {
                                window_id,
                                rx: f64::from(rx),
                                ry: f64::from(ry),
                            },
                            40,
                            false,
                            false,
                        ));
                    }
                    planned.push((SyntheticAction::Scroll { dx, dy }, 40, false, false));
                }
                InputStep::Sleep { ms } => {
                    planned.push((SyntheticAction::Wait, ms, false, false));
                    // Increment completed-steps only after the sleep elapses.
                    planned.push((SyntheticAction::Wait, 0, false, false));
                }
            }
            if planned.len() > before_len
                && let Some(last) = planned.last_mut()
            {
                last.3 = true;
            }
        }

        if needs_keyboard && expected_focus.is_none() {
            fail_with(AutomationStatus::Failed, FailureReason::TargetHidden);
            return;
        }
        if wait_quiet_ms == 0 && settle_ms > 0 {
            planned.push((SyntheticAction::Wait, settle_ms, false, false));
        }
        planned.push((
            SyntheticAction::FinishSequence {
                token,
                window_id,
                target_parent,
                target_pid,
                step_count,
                settle_ms,
                wait_quiet_ms,
                screenshot,
            },
            0,
            false,
            false,
        ));

        self.next_synthetic_sequence = self.next_synthetic_sequence.wrapping_add(1);
        let sequence = self.next_synthetic_sequence;
        self.sequence_completed_steps.insert(sequence, 0);
        let pinned_focus = Some(expected_focus);
        self.synthetic_actions.extend(planned.into_iter().map(
            |(action, delay_after_ms, pin, completes_step)| QueuedSyntheticAction {
                sequence,
                action,
                delay_after_ms,
                keyboard_focus: if pin { pinned_focus.clone() } else { None },
                target_window: Some(window_id),
                completes_step,
            },
        ));
        if self.synthetic_timer.is_none() && self.pending_quiet_settle.is_none() {
            self.advance_synthetic_input();
        }
    }

    /// Types TEXT into the focused window (StumpWM window-send-string) by
    /// synthesizing key press/release pairs. XKB supplies the modifier mask
    /// for every level, so Shift and AltGr characters work across layouts.
    fn send_string(&mut self, text: &str, delay_ms: u64) {
        if let Some(actions) = self.string_actions(text, delay_ms) {
            self.enqueue_synthetic(actions, true);
        }
    }

    fn string_actions(&mut self, text: &str, delay_ms: u64) -> Option<Vec<(SyntheticAction, u64)>> {
        let keymap = self.synthetic_keymap(Lookup::Text)?;
        let mut actions = Vec::new();
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            let Some((kc, modifiers)) = keymap.character(ch) else {
                // Keep a timer boundary even at zero pacing: long runs of
                // unmapped text must not recurse through the whole queue.
                // The final character also keeps the requested delay when
                // Xwayland needs deferred keymap restoration.
                actions.push((SyntheticAction::Unicode { ch }, delay_ms.max(1)));
                continue;
            };
            let trailing = if chars.peek().is_some() { delay_ms } else { 0 };
            for modifier in modifiers {
                actions.push((
                    SyntheticAction::Key {
                        code: modifier.raw(),
                        pressed: true,
                    },
                    0,
                ));
            }
            actions.push((
                SyntheticAction::Key {
                    code: kc.raw(),
                    pressed: true,
                },
                8,
            ));
            actions.push((
                SyntheticAction::Key {
                    code: kc.raw(),
                    pressed: false,
                },
                if modifiers.is_empty() { trailing } else { 0 },
            ));
            for (modifier_index, modifier) in modifiers.iter().rev().enumerate() {
                actions.push((
                    SyntheticAction::Key {
                        code: modifier.raw(),
                        pressed: false,
                    },
                    if modifier_index + 1 == modifiers.len() {
                        trailing
                    } else {
                        0
                    },
                ));
            }
        }
        Some(actions)
    }

    /// Reads the current clipboard selection and delivers it to Scheme via
    /// `(handle-paste! text)`. A client-owned selection is piped through a
    /// calloop source (never blocking the loop); a compositor-owned one
    /// short-circuits to its stored text.
    fn request_paste(&mut self) {
        use smithay::reexports::rustix;
        use smithay::wayland::selection::data_device::{
            SelectionRequestError, current_data_device_selection_userdata,
            request_data_device_client_selection,
        };

        let (read_fd, write_fd) = match rustix::pipe::pipe() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(%e, "wm-request-paste: pipe failed");
                guile::on_paste("");
                return;
            }
        };
        match request_data_device_client_selection(
            &self.seat,
            "text/plain;charset=utf-8".to_string(),
            write_fd,
        ) {
            Ok(()) => self.deliver_pipe_to_scheme(read_fd),
            Err(SelectionRequestError::ServerSideSelection) => {
                // We registered the selection ourselves: either literal
                // text (wm-set-clipboard) or a mirror of an X11 copy.
                let owner = current_data_device_selection_userdata(&self.seat).map(|o| o.clone());
                match owner {
                    Some(crate::handlers::SelectionOwner::Text(text)) => {
                        guile::on_paste(&String::from_utf8_lossy(text.bytes()))
                    }
                    Some(crate::handlers::SelectionOwner::X11) => {
                        // The first pipe's write end was consumed by the
                        // failed request; use a fresh one for Xwayland.
                        let forwarded = rustix::pipe::pipe().ok().and_then(|(r, w)| {
                            let ok = self.xwm.as_mut().is_some_and(|xwm| {
                                xwm.send_selection(
                                    smithay::wayland::selection::SelectionTarget::Clipboard,
                                    "text/plain;charset=utf-8".to_string(),
                                    w,
                                )
                                .is_ok()
                            });
                            ok.then_some(r)
                        });
                        match forwarded {
                            Some(r) => self.deliver_pipe_to_scheme(r),
                            None => guile::on_paste(""),
                        }
                    }
                    None => guile::on_paste(""),
                }
            }
            Err(e) => {
                tracing::info!(%e, "wm-request-paste: no usable selection");
                guile::on_paste("");
            }
        }
    }

    /// Streams READ_FD through a calloop source and delivers the collected
    /// text to Scheme on EOF, at the size limit, or after a bounded wait.
    fn deliver_pipe_to_scheme(&mut self, read_fd: std::os::fd::OwnedFd) {
        if let Err(error) = self.transfers.read(&self.handle, read_fd, |bytes, _| {
            guile::on_paste(&String::from_utf8_lossy(&bytes));
        }) {
            tracing::warn!(%error, "wm-request-paste: transfer could not start");
            guile::on_paste("");
        }
    }

    fn window_by_id(&self, id: u64) -> Option<Window> {
        self.windows.get(&id).cloned()
    }

    /// The registered id of WINDOW, if any (reverse of `window_by_id`). O(1):
    /// reads the `WindowId` stashed on the window's user data at
    /// registration instead of scanning the registry.
    pub fn id_for_window(&self, window: &Window) -> Option<u64> {
        window.user_data().get::<WindowId>().map(|id| id.0)
    }

    /// The registered id owning TOPLEVEL's wl_surface, if any.
    pub fn id_for_toplevel(
        &self,
        toplevel: &smithay::wayland::shell::xdg::ToplevelSurface,
    ) -> Option<u64> {
        window_for_surface(toplevel.wl_surface()).and_then(|w| self.id_for_window(&w))
    }

    /// Registers a newly-mapped toplevel window and returns its assigned id.
    pub fn register_window(&mut self, window: Window) -> u64 {
        let id = self.next_window_id;
        self.next_window_id += 1;
        // Metadata is known at map time for ordinary clients; later changes
        // still arrive through the title-change hooks.
        let (title, app_id) = self.window_title_app_id(&window);
        window.user_data().insert_if_missing(|| WindowId(id));
        remember_surface_window(&window);
        self.windows.insert(id, window);
        self.reported_titles
            .insert(id, (title.clone(), app_id.clone()));
        self.window_sources.register(id, &title, &app_id);
        self.foreign_toplevel_created(id, title, app_id);
        self.note_quiet_settle_window_event(id, false);
        id
    }

    /// Dialog-related facts for `wm-window-hints`: the parent window's id
    /// (xdg parent or X11 WM_TRANSIENT_FOR), the window type, and the
    /// client's own current size. Scheme decides what to do with them.
    pub(crate) fn window_hints(&self, id: u64) -> Option<WindowHints> {
        use smithay::wayland::shell::xdg::{XdgToplevelSurfaceData, dialog::ToplevelDialogHint};
        use smithay::xwayland::xwm::WmWindowType;
        let window = self.window_by_id(id)?;
        let size = window.geometry().size;
        let size = (size.w > 0 && size.h > 0).then_some((size.w, size.h));
        if let Some(toplevel) = window.toplevel() {
            let (parent, hint) =
                smithay::wayland::compositor::with_states(toplevel.wl_surface(), |states| {
                    states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        .and_then(|d| d.lock().ok())
                        .map(|d| (d.parent.clone(), d.dialog_hint))
                        .unwrap_or_default()
                });
            let parent = parent
                .and_then(|surface| window_for_surface(&surface))
                .and_then(|w| self.id_for_window(&w))
                .filter(|parent| *parent != id);
            let kind = match hint {
                ToplevelDialogHint::Unknown => "normal",
                ToplevelDialogHint::Dialog | ToplevelDialogHint::Modal => "dialog",
            };
            return Some(WindowHints { parent, kind, size });
        }
        let x11 = window.x11_surface()?;
        let parent = x11.is_transient_for().and_then(|xid| {
            self.windows
                .iter()
                .find(|(_, w)| w.x11_surface().is_some_and(|s| s.window_id() == xid))
                .map(|(&pid, _)| pid)
                .filter(|parent| *parent != id)
        });
        let kind = match x11.window_type() {
            Some(WmWindowType::Dialog) => "dialog",
            Some(WmWindowType::Utility) => "utility",
            Some(WmWindowType::Splash) => "splash",
            Some(WmWindowType::Normal) | None => "normal",
            Some(_) => "other",
        };
        Some(WindowHints { parent, kind, size })
    }

    /// Best-effort current title/app-id for a window, from whichever shell
    /// backs it. Used to seed the foreign-toplevel handle at map time.
    fn window_title_app_id(&self, window: &Window) -> (String, String) {
        if let Some(toplevel) = window.toplevel() {
            use smithay::wayland::compositor::with_states;
            use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;
            return with_states(toplevel.wl_surface(), |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .and_then(|d| d.lock().ok())
                    .map(|d| {
                        (
                            d.title.clone().unwrap_or_default(),
                            d.app_id.clone().unwrap_or_default(),
                        )
                    })
                    .unwrap_or_default()
            });
        }
        if let Some(x11) = window.x11_surface() {
            return (x11.title(), x11.class());
        }
        (String::new(), String::new())
    }

    /// Removes a window (by Wayland surface identity) from the registry,
    /// returning its id if it was registered. Called on unmap/destroy.
    pub fn unregister_window(&mut self, window: &Window) -> Option<u64> {
        if self.focused_window.as_ref() == Some(window) {
            self.focused_window = None;
        }
        let id = self.id_for_window(window)?;
        self.note_quiet_settle_window_event(id, true);
        self.windows.remove(&id)?;
        self.invalidate_hints(Some(id));
        self.floating_ids.remove(&id);
        self.reported_titles.remove(&id);
        self.forget_geometry_events(id);
        crate::automation_observe::set_window_geometry(id, None);
        self.close_window_source(id);
        self.foreign_toplevel_closed(id);
        Some(id)
    }

    /// Process owning the native client connection, or the X client behind
    /// XWayland. XRes resolves the owner on the server, unlike _NET_WM_PID.
    pub fn window_pid(&self, id: u64) -> Option<u32> {
        use smithay::reexports::wayland_server::Resource;
        let window = self.window_by_id(id)?;
        if let Some(x11) = window.x11_surface() {
            return self.x11_client_pid(x11);
        }
        let client = window.toplevel()?.wl_surface().client()?;
        let pid = client.get_credentials(&self.display_handle).ok()?.pid;
        u32::try_from(pid).ok().filter(|pid| *pid > 0)
    }

    /// The title and app-id (X11 class) window `id` currently carries, as
    /// the client set them: the one source `(wm-window-title)` reads.
    pub fn window_title(&self, id: u64) -> Option<(String, String)> {
        self.window_by_id(id)
            .map(|window| self.window_title_app_id(&window))
    }

    /// Reports a toplevel's title/app-id to Scheme when either changed
    /// since the last report (see `reported_titles`). Called from the
    /// xdg commit and X11 property handlers, after shell metadata updates.
    pub fn report_title_if_changed(&mut self, window: &Window) {
        use smithay::wayland::compositor::with_states;
        use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;
        let Some(id) = self.id_for_window(window) else {
            return;
        };
        // Compare in place when the xdg metadata is dirty, coalescing
        // multiple title/app-id requests before the next commit.
        let reported = self.reported_titles.get(&id);
        let changed = if let Some(toplevel) = window.toplevel() {
            with_states(toplevel.wl_surface(), |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .and_then(|d| {
                        let d = d.lock().unwrap();
                        let title = d.title.as_deref().unwrap_or_default();
                        let app_id = d.app_id.as_deref().unwrap_or_default();
                        let same = reported.is_some_and(|(t, a)| t == title && a == app_id);
                        (!same).then(|| (title.to_string(), app_id.to_string()))
                    })
            })
        } else {
            let current = self.window_title_app_id(window);
            (reported != Some(&current)).then_some(current)
        };
        if let Some(current) = changed {
            guile::on_window_title(id, &current.0, &current.1);
            self.foreign_toplevel_title(id, &current.0, &current.1);
            self.reported_titles.insert(id, current);
        }
    }

    fn init_wayland_listener(
        display: Display<Self>,
        event_loop: &mut EventLoop<Self>,
    ) -> Result<OsString, Box<dyn std::error::Error>> {
        let listening_socket = ListeningSocketSource::new_auto().map_err(|error| {
            format!("cannot bind a Wayland socket (wayland-1 through wayland-32): {error}")
        })?;
        let socket_name = listening_socket.socket_name().to_os_string();
        let loop_handle = event_loop.handle();

        loop_handle
            .insert_source(listening_socket, move |client_stream, _, state| {
                if let Err(error) = state
                    .display_handle
                    .insert_client(client_stream, Arc::new(ClientState::default()))
                {
                    tracing::warn!(%error, "failed to register Wayland client");
                }
            })
            .map_err(|error| format!("failed to register the Wayland listener: {error}"))?;

        loop_handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    // Safety: we don't drop the display
                    unsafe {
                        if let Err(error) = display.get_mut().dispatch_clients(state) {
                            tracing::warn!(%error, "failed to dispatch Wayland clients");
                        }
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|error| format!("failed to register the Wayland display: {error}"))?;

        Ok(socket_name)
    }

    /// Spawns the embedded Xwayland server (anvil's `start_xwayland`,
    /// trimmed): once it reports Ready, an X11 window manager connection
    /// is attached (see `XwmHandler` in handlers/xwayland.rs) and
    /// DISPLAY is exported for children. Failure to start is logged and
    /// the compositor runs on without X11 support.
    pub fn start_xwayland(&mut self) {
        use smithay::xwayland::{X11Wm, XWayland, XWaylandEvent};

        if std::env::var_os("MINDE_NO_XWAYLAND").is_some() {
            guile::set_xwayland_status("disabled", None);
            tracing::info!("MINDE_NO_XWAYLAND set; skipping Xwayland");
            guile::publish_status();
            return;
        }

        guile::set_xwayland_status("starting", None);
        guile::publish_status();

        let spawn_result = XWayland::spawn(
            &self.display_handle,
            None,
            std::iter::empty::<(String, String)>(),
            std::iter::empty::<String>(),
            true,
            std::process::Stdio::null(),
            std::process::Stdio::null(),
            |_| (),
        );
        let (xwayland, client) = match spawn_result {
            Ok(x) => x,
            Err(err) => {
                guile::set_xwayland_status("failed", None);
                tracing::warn!(%err, "failed to start Xwayland; X11 apps unavailable");
                guile::publish_status();
                return;
            }
        };
        self.xwayland_client = Some(client.clone());

        let display_handle = self.display_handle.clone();
        let ret = self
            .handle
            .insert_source(xwayland, move |event, _, state| match event {
                XWaylandEvent::Ready {
                    x11_socket,
                    display_number,
                } => {
                    match X11Wm::start_wm(
                        state.handle.clone(),
                        &display_handle,
                        x11_socket,
                        client.clone(),
                    ) {
                        Ok(mut wm) => {
                            tracing::info!(display_number, "xwayland ready");
                            // Default X11 root cursor: without this, hovering an
                            // X11 window that sets no cursor of its own shows a
                            // hollow box (anvil sets one too). Reuse the embedded
                            // fallback arrow (64x64 RGBA, hotspot at the tip).
                            if let Err(err) = wm.set_cursor(
                                crate::render::FALLBACK_CURSOR_RGBA,
                                smithay::utils::Size::from((64u16, 64u16)),
                                smithay::utils::Point::from((0u16, 0u16)),
                            ) {
                                tracing::warn!(%err, "failed to set the Xwayland default cursor");
                            }
                            state.xwm = Some(wm);
                            state.xdisplay = Some(display_number);
                            guile::set_xwayland_status("ready", Some(display_number));
                            // Children get DISPLAY via wm-spawn's runtime state.
                            // NEVER set it process-wide: in nested (winit)
                            // mode the compositor is itself an X client, and
                            // mesa/EGL lazily open X connections from
                            // $DISPLAY -- pointing that at our own Xwayland
                            // deadlocks eglSwapBuffers against ourselves
                            // (same class as the WAYLAND_DISPLAY/winit
                            // startup deadlock).
                            guile::publish_status();
                        }
                        Err(err) => {
                            tracing::warn!(%err, "failed to attach the X11 window manager");
                            state.fail_xwayland();
                        }
                    }
                }
                XWaylandEvent::Error => {
                    tracing::warn!("Xwayland crashed on startup; X11 apps unavailable");
                    state.fail_xwayland();
                }
            });
        if let Err(err) = ret {
            tracing::warn!(%err, "failed to insert the Xwayland event source");
            self.fail_xwayland();
        }
    }

    /// Post-success sequence shared by every output configuration path
    /// (the wlr-output-management `apply` and `configure-output!`): reflow
    /// the Scheme head model and re-advertise to output-management clients
    /// (`update_usable_area` does both, each only when its state actually
    /// changed -- a no-op re-apply of the same profile must not re-fire
    /// the Scheme hooks or bump the manager serial), push the new scale to
    /// fractional-scale clients, keep lock surfaces covering each output,
    /// then tell Scheme.
    pub(crate) fn output_configuration_applied(&mut self) {
        use crate::handlers::output_management::classify_apply;
        let before = self.output_apply_before.take();
        let after = self.output_apply_signature();
        let mut work = classify_apply(before.as_deref(), &after);
        // A head that is dark after the apply may have been woken or
        // re-driven by the backend; keep the redraw when in doubt.
        if after.iter().any(|head| head.enabled && !head.powered) {
            work.redraw = true;
        }
        self.post_apply_steps += work.count();
        if work.lock_presentation {
            self.invalidate_lock_presentation();
        }
        if work.usable_area || self.output_management_needs_refresh() {
            self.update_usable_area();
        }
        if work.fractional_scales {
            self.update_fractional_scales();
        }
        if work.lock_surfaces {
            self.reconfigure_lock_surfaces();
        }
        if work.pointer {
            // A smaller mode or a moved head can leave the pointer outside
            // every output.
            self.absolute_pointer_motion.reset();
            self.pointer_location = self.clamp_to_outputs(self.pointer_location);
        }
        if work.parked_gate {
            self.sync_parked_frames();
        }
        if work.redraw {
            self.schedule_redraw();
        }
        self.start_udev_if_ready();
        guile::on_output_configured();
    }

    /// Records that `output`'s position was chosen explicitly, exempting it
    /// from [`Self::repack_auto_outputs`].
    pub(crate) fn mark_position_explicit(&self, output: &smithay::output::Output) {
        output
            .user_data()
            .insert_if_missing(|| ExplicitPosition(std::sync::atomic::AtomicBool::new(false)));
        self.set_position_explicit(output, true);
    }

    /// Returns `output` to the auto layout. Used when a configuration that
    /// positioned it is reverted, so a failed apply does not permanently
    /// exempt the head from [`Self::repack_auto_outputs`].
    pub(crate) fn mark_position_auto(&self, output: &smithay::output::Output) {
        self.set_position_explicit(output, false);
    }

    fn set_position_explicit(&self, output: &smithay::output::Output, explicit: bool) {
        if let Some(flag) = output.user_data().get::<ExplicitPosition>() {
            flag.0.store(explicit, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Whether `output`'s position was chosen explicitly (and never
    /// reverted back to auto).
    pub(crate) fn position_is_explicit(&self, output: &smithay::output::Output) -> bool {
        output
            .user_data()
            .get::<ExplicitPosition>()
            .map(|flag| flag.0.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// Re-packs every mapped output whose position was never set
    /// explicitly: auto heads keep their left-to-right order and are laid
    /// out edge to edge at y = 0, starting right of the rightmost explicit
    /// head. Idempotent; only touches outputs whose location changes, and
    /// only when the layout is unsound (see [`layout_needs_repack`]) -- a
    /// sound layout is left alone, so a head whose profile omits its
    /// position does not jump on every layer-surface commit.
    pub(crate) fn repack_auto_outputs(&mut self) {
        let mut heads = Vec::new();
        for output in self.space.outputs() {
            if let Some(geo) = self.space.output_geometry(output) {
                heads.push((self.position_is_explicit(output), geo));
            }
        }
        if !layout_needs_repack(&heads) {
            return;
        }
        let mut explicit_right = 0;
        let mut auto: Vec<(i32, smithay::output::Output)> = Vec::new();
        for output in self.space.outputs() {
            let Some(geo) = self.space.output_geometry(output) else {
                continue;
            };
            if self.position_is_explicit(output) {
                explicit_right = explicit_right.max(geo.loc.x + geo.size.w);
            } else {
                auto.push((geo.loc.x, output.clone()));
            }
        }
        auto.sort_by_key(|(x, _)| *x);
        let mut x = explicit_right;
        for (_, output) in auto {
            let Some(geo) = self.space.output_geometry(&output) else {
                continue;
            };
            let target: Point<i32, Logical> = (x, 0).into();
            if geo.loc != target {
                output.change_current_state(None, None, None, Some(target));
                self.space.map_output(&output, target);
            }
            x += geo.size.w;
        }
    }

    /// `(wm-configure-output! name alist)` arriving on the compositor
    /// thread: resolves the head by name among every known head (disabled
    /// ones too), turns the parsed spec into a `HeadChange` and applies it
    /// through the same validated, revert-on-failure routine the protocol
    /// uses. This is the user's own policy speaking, so it bypasses
    /// `output-configuration-allowed?` (that gates external clients). A
    /// rejection is logged and reported to Scheme via
    /// `handle-output-configure-failed!`.
    fn configure_output_from_scheme(
        &mut self,
        name: &str,
        spec: &guile::output_config::OutputChangeSpec,
    ) {
        use crate::handlers::output_management::HeadChange;

        let Some(output) = self
            .output_management
            .heads_all()
            .iter()
            .find(|o| o.name() == name)
            .cloned()
        else {
            let reason = format!("no output head named {name:?}");
            tracing::warn!(output = name, "configure-output!: {reason}");
            guile::on_output_configure_failed(name, &reason);
            return;
        };
        let enabled = spec.enabled.unwrap_or_else(|| self.output_enabled(&output));
        let mut change = HeadChange::new(output.clone(), enabled);
        // Resolve dimensions and optional refresh through the same rules
        // as external clients, including preferred-mode selection.
        change.custom_mode = spec.mode;
        change.position = spec.position;
        change.scale = spec.scale;
        change.transform = spec.transform.map(Into::into);
        change.adaptive_sync = spec.adaptive_sync;

        match self.apply_output_configuration(&[change], false) {
            Ok(()) => {
                tracing::info!(output = name, ?spec, "configure-output!: applied");
                self.output_configuration_applied();
            }
            Err(reason) => {
                tracing::warn!(output = name, %reason, "configure-output!: rejected");
                guile::on_output_configure_failed(name, &reason.0);
            }
        }
    }

    /// Preserve a connector's layout when immutable monitor metadata
    /// requires replacing its Output. The caller restores only supported
    /// modes; identity, scale and explicit positioning survive separately.
    pub(crate) fn inherit_output_layout(
        old: &smithay::output::Output,
        new: &smithay::output::Output,
    ) {
        if let Some(id) = old.user_data().get::<OutputId>() {
            new.user_data().insert_if_missing(|| OutputId(id.0));
        }
        new.change_current_state(
            None,
            Some(old.current_transform()),
            Some(old.current_scale()),
            Some(old.current_location()),
        );
        if let Some(flag) = old.user_data().get::<ExplicitPosition>() {
            let explicit = flag.0.load(std::sync::atomic::Ordering::Relaxed);
            new.user_data().insert_if_missing(|| {
                ExplicitPosition(std::sync::atomic::AtomicBool::new(explicit))
            });
        }
    }

    /// The stable id of OUTPUT, assigning the next free one on first use.
    pub fn output_id(&mut self, output: &smithay::output::Output) -> u64 {
        self.output_ids.assign(output, None)
    }

    pub(crate) fn connector_output_id(
        &mut self,
        output: &smithay::output::Output,
        device: libc::dev_t,
    ) -> u64 {
        self.output_ids.assign(output, Some(device))
    }

    /// DPMS switch for `output` (wlr-output-power-management, and the
    /// wake-on-input path). Power is orthogonal to enabled: the head stays
    /// mapped and advertised, only the backend stops driving it. Under
    /// udev the head's CRTC is switched off/re-initialised
    /// (`udev_set_output_power`); under winit the redraw paints black
    /// while off. `Err` for a disabled or unknown output.
    pub(crate) fn set_output_power(
        &mut self,
        output: &smithay::output::Output,
        on: bool,
    ) -> Result<(), String> {
        if self.udev_data.is_some() {
            self.udev_set_output_power(output, on)?;
            if !on {
                self.fail_pending_captures(
                    Some(output),
                    smithay::wayland::image_copy_capture::CaptureFailureReason::Unknown,
                );
            }
            self.invalidate_lock_presentation();
            self.sync_parked_frames();
            return Ok(());
        }
        if !self.output_enabled(output) {
            return Err("output is disabled".into());
        }
        if self.winit_powered_off != on {
            return Ok(());
        }
        tracing::info!(output = %output.name(), on, "winit output power");
        self.winit_powered_off = !on;
        if !on {
            self.fail_pending_captures(
                Some(output),
                smithay::wayland::image_copy_capture::CaptureFailureReason::Unknown,
            );
        }
        self.sync_parked_frames();
        self.schedule_redraw();
        Ok(())
    }

    /// Whether `output` is powered on (DPMS). Disabled outputs count as
    /// "on" (their power state is irrelevant until they are enabled).
    pub(crate) fn output_power_is_on(&self, output: &smithay::output::Output) -> bool {
        if let Some(udev) = &self.udev_data {
            return !udev.powered_off.contains(output);
        }
        !self.winit_powered_off || !self.output_enabled(output)
    }

    /// Whether `output` is a head some backend drives (a power control
    /// can be created for it).
    pub(crate) fn output_power_is_known(&self, output: &smithay::output::Output) -> bool {
        self.output_management.heads_all().contains(output)
    }

    /// Every enabled output that is currently powered off.
    pub(crate) fn powered_off_outputs(&self) -> Vec<smithay::output::Output> {
        if self
            .udev_data
            .as_ref()
            .map_or(!self.winit_powered_off, |udev| udev.powered_off.is_empty())
        {
            return Vec::new();
        }
        self.space
            .outputs()
            .filter(|output| !self.output_power_is_on(output))
            .cloned()
            .collect()
    }

    /// Reflow output topology and arrange every affected layer map.
    pub fn update_usable_area(&mut self) {
        let _measurement = crate::timing::Measurement::start(crate::timing::Probe::ArrangeLayers);
        self.repack_auto_outputs();
        let outputs: Vec<_> = self.space.outputs().cloned().collect();
        let mut heads = Vec::with_capacity(outputs.len());
        let mut output_geometry = Vec::with_capacity(outputs.len());
        for output in outputs {
            let Some(geo) = self.space.output_geometry(&output) else {
                continue;
            };
            let zone = {
                let mut map = smithay::desktop::layer_map_for_output(&output);
                map.arrange();
                map.non_exclusive_zone()
            };
            heads.push(self.usable_head(&output, geo, zone));
            output_geometry.push((output.downgrade(), geo));
        }
        let topology_changed = self.observed_output_geometry != output_geometry;
        self.observed_output_geometry = output_geometry;
        self.publish_usable_heads(heads);
        if topology_changed {
            self.refresh_foreign_toplevel_outputs();
        }
        if self.output_management_needs_refresh() {
            self.output_management_refresh();
        }
    }

    /// Layer maps arrange on map/unmap. Reuse the resulting local zone
    /// without touching other heads or the output-management serial.
    pub(crate) fn update_output_usable_area(
        &mut self,
        output: &smithay::output::Output,
        zone: Rectangle<i32, Logical>,
    ) {
        let Some(geo) = self.space.output_geometry(output) else {
            return;
        };
        let head = self.usable_head(output, geo, zone);
        if let Some(index) = self.observed_heads.iter().position(|h| h.id == head.id)
            && self.observed_heads[index] != head
        {
            let mut heads = self.observed_heads.clone();
            heads[index] = head;
            self.publish_usable_heads(heads);
        }
    }

    fn usable_head(
        &mut self,
        output: &smithay::output::Output,
        geo: Rectangle<i32, Logical>,
        zone: Rectangle<i32, Logical>,
    ) -> guile::HeadInfo {
        guile::HeadInfo {
            id: self.output_id(output),
            x: geo.loc.x + zone.loc.x,
            y: geo.loc.y + zone.loc.y,
            w: zone.size.w.max(0) as u32,
            h: zone.size.h.max(0) as u32,
            name: output.name(),
        }
    }

    fn publish_usable_heads(&mut self, heads: Vec<guile::HeadInfo>) {
        if heads == self.observed_heads {
            return;
        }
        self.observed_heads = heads.clone();
        // With every head disabled or none yet, Scheme keeps its last list.
        if !heads.is_empty() {
            guile::on_heads_changed(heads);
        }
    }

    pub fn surface_under(&self, pos: Point<f64, Logical>) -> Option<SurfaceTarget> {
        self.hit_test(pos, |target, _| target)
    }

    pub(crate) fn surface_hit(&self, pos: Point<f64, Logical>) -> Option<SurfaceHit> {
        self.hit_test(pos, |target, owner| SurfaceHit {
            target,
            owner: match owner {
                SurfaceOwner::Lock => SurfaceOwner::Lock,
                SurfaceOwner::Window(window) => SurfaceOwner::Window(window.clone()),
                SurfaceOwner::Layer(layer) => SurfaceOwner::Layer(layer.clone()),
            },
        })
    }

    fn hit_test<T>(
        &self,
        pos: Point<f64, Logical>,
        make_hit: impl Fn(SurfaceTarget, SurfaceOwner<&Window, &LayerSurface>) -> T,
    ) -> Option<T> {
        use smithay::wayland::shell::wlr_layer::Layer;

        if self.locked {
            return self
                .lock_surface_under(pos)
                .map(|target| make_hit(target, SurfaceOwner::Lock));
        }

        // The output under the pointer owns the layer surfaces there;
        // fall back to the first output when between heads.
        let mut outputs = self
            .space
            .outputs()
            .map(|output| (output, self.space.output_geometry(output)));
        let first = outputs.next()?;
        let contains = |geo: Option<Rectangle<i32, Logical>>| {
            geo.is_some_and(|geo| geo.to_f64().contains(pos))
        };
        let (output, output_geo) = if contains(first.1) {
            first
        } else {
            outputs.find(|(_, geo)| contains(*geo)).unwrap_or(first)
        };
        let output_geo = output_geo?;
        let layers = smithay::desktop::layer_map_for_output(output);
        let local = pos - output_geo.loc.to_f64();

        let layer_surface_under = |kind| {
            let layer = layers.layer_under(kind, local)?;
            let layer_loc = layers.layer_geometry(layer)?.loc;
            let (surface, offset) =
                layer.surface_under(local - layer_loc.to_f64(), WindowSurfaceType::ALL)?;
            Some((
                (surface, (offset + layer_loc + output_geo.loc).to_f64()),
                layer,
            ))
        };

        upper_layer_hit(layer_surface_under, || {
            output_has_fullscreen(&self.space, output_geo)
        })
        .map(|(target, layer)| make_hit(target, SurfaceOwner::Layer(layer)))
        .or_else(|| {
            let (window, location) = self.space.element_under(pos)?;
            let (surface, offset) =
                window.surface_under(pos - location.to_f64(), WindowSurfaceType::ALL)?;
            Some(make_hit(
                (surface, (offset + location).to_f64()),
                SurfaceOwner::Window(window),
            ))
        })
        .or_else(|| {
            layer_surface_under(Layer::Bottom)
                .or_else(|| layer_surface_under(Layer::Background))
                .map(|(target, layer)| make_hit(target, SurfaceOwner::Layer(layer)))
        })
    }
}

/// Stable per-output id handed to Scheme, also cached by connector below.
struct OutputId(u64);

#[derive(Default)]
struct OutputIds {
    next: u64,
    // Use connector names rather than kernel object handles, which can
    // change when a dock re-enumerates. Device scope avoids collisions
    // between e.g. two GPUs' DP-1 connectors. Layout follows the port,
    // including monitor/EDID changes behind a KVM.
    connectors: std::collections::HashMap<(libc::dev_t, String), u64>,
}

impl OutputIds {
    fn assign(&mut self, output: &smithay::output::Output, device: Option<libc::dev_t>) -> u64 {
        let key = device.map(|device| (device, output.name()));
        let id = output
            .user_data()
            .get::<OutputId>()
            .map(|id| id.0)
            .or_else(|| {
                key.as_ref()
                    .and_then(|key| self.connectors.get(key).copied())
            })
            .unwrap_or_else(|| {
                let id = self.next;
                self.next += 1;
                id
            });
        output.user_data().insert_if_missing(|| OutputId(id));
        if let Some(key) = key {
            self.connectors.insert(key, id);
        }
        id
    }
}

/// Stable per-window id handed to Scheme, stashed in the `Window`'s user
/// data at `register_window` time so `id_for_window` is O(1) instead of a
/// linear scan over the registry (5.5).
struct WindowId(u64);
/// Marker in an output's user data: its position was set explicitly (by an
/// output-management client or `configure-output!`). Heads without it are
/// "auto" and get re-packed left to right whenever the layout changes, so
/// a scale or mode change on one head never leaves a hole the pointer
/// cannot cross -- the same rule wlroots' auto layout applies.
/// The flag is mutable (an `AtomicBool`, since `UserDataMap` entries
/// cannot be removed) so a reverted configuration can hand the head back
/// to the auto layout via [`MindeState::mark_position_auto`].
struct ExplicitPosition(std::sync::atomic::AtomicBool);

/// Whether the output layout has a hole or an overlap that
/// [`MindeState::repack_auto_outputs`] should close. Each head is
/// `(explicit, geometry)`. Unsound means: two heads overlap, or an auto
/// head is detached -- its left edge sits neither at x = 0 nor against
/// the right edge of a head it vertically overlaps with (the pointer
/// could then be clamped into a gap no head draws). Explicit heads are
/// wherever the user put them and never count as detached.
fn layout_needs_repack(heads: &[(bool, Rectangle<i32, Logical>)]) -> bool {
    for (i, (_, a)) in heads.iter().enumerate() {
        if heads[i + 1..].iter().any(|(_, b)| a.overlaps(*b)) {
            return true;
        }
    }
    heads.iter().enumerate().any(|(i, (explicit, geo))| {
        if *explicit || geo.loc.x == 0 {
            return false;
        }
        let anchored = heads.iter().enumerate().any(|(j, (_, other))| {
            j != i
                && other.loc.x + other.size.w == geo.loc.x
                && other.loc.y < geo.loc.y + geo.size.h
                && geo.loc.y < other.loc.y + other.size.h
        });
        !anchored
    })
}

/// Data associated with a wayland client that connects to us.
/// One instance of this type per client.
#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    use smithay::wayland::shell::wlr_layer::Layer;

    #[test]
    fn keyboard_snapshot_reuses_names_until_the_keymap_changes() {
        let first = KeyboardLayoutSnapshot::update(None, 1, 0, || {
            Arc::from(["English (US)".into(), "German".into()])
        })
        .unwrap();
        assert!(KeyboardLayoutSnapshot::update(Some(&first), 1, 0, || unreachable!()).is_none());
        let switched =
            KeyboardLayoutSnapshot::update(Some(&first), 1, 1, || unreachable!()).unwrap();
        assert!(Arc::ptr_eq(&first.names, &switched.names));
        let replaced =
            KeyboardLayoutSnapshot::update(Some(&switched), 2, 1, || Arc::from(["French".into()]))
                .unwrap();
        assert_eq!(replaced.names.as_ref(), ["French"]);
    }

    #[test]
    #[ignore = "measurement only; run with --ignored --nocapture"]
    fn bench_keyboard_layout_snapshot() {
        use std::hint::black_box;

        const PRESSES: usize = 4096;
        const GROUP_INTERVAL: usize = 256;
        let keymap = xkb::Keymap::new_from_names(
            &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            "",
            "",
            "us,de",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let read_names = |keymap: &xkb::Keymap| {
            (0..keymap.num_layouts())
                .map(|layout| keymap.layout_get_name(layout).to_owned())
                .collect::<Vec<_>>()
        };
        let baseline = Mutex::new((read_names(&keymap), 1));
        let initial = Arc::<[_]>::from(read_names(&keymap));
        let keymap = Mutex::new(keymap);
        let publication = Mutex::new((Arc::clone(&initial), 1));
        let [old_ns, new_ns] = crate::space_bench::paired_cpu_ns(
            100,
            || {
                for press in 0..PRESSES {
                    let active = black_box((press / GROUP_INTERVAL) % 2);
                    let names = read_names(&keymap.lock().unwrap());
                    let mut published = baseline.lock().unwrap();
                    let name = names.get(active).cloned().unwrap_or_default();
                    if published.0 != names || published.1 != active {
                        *published = (names, active);
                    }
                    black_box(name);
                }
            },
            || {
                let mut snapshot = KeyboardLayoutSnapshot {
                    keymap: 1,
                    active: 1,
                    names: Arc::clone(&initial),
                };
                for press in 0..PRESSES {
                    let active = black_box((press / GROUP_INTERVAL) % 2);
                    if active != snapshot.active {
                        let live_keymap = keymap.lock().unwrap();
                        let update =
                            KeyboardLayoutSnapshot::update(Some(&snapshot), 1, active, || {
                                Arc::from(read_names(&live_keymap))
                            })
                            .unwrap();
                        drop(live_keymap);
                        *publication.lock().unwrap() = (Arc::clone(&update.names), active);
                        black_box(update.names.get(active));
                        snapshot = update;
                    }
                }
            },
        );
        println!(
            "keyboard layout, {PRESSES} presses, two groups: {:.2} -> {:.2} CPU ns/press, {} -> 0 layout-name reads, {PRESSES} -> {} publication locks",
            old_ns / PRESSES as f64,
            new_ns / PRESSES as f64,
            PRESSES * 2,
            PRESSES / GROUP_INTERVAL,
        );
    }

    fn legacy_upper_layer_hit<T>(
        mut hit: impl FnMut(Layer) -> Option<T>,
        fullscreen: impl FnOnce() -> bool,
    ) -> Option<T> {
        let fullscreen = fullscreen();
        hit(Layer::Overlay).or_else(|| (!fullscreen).then(|| hit(Layer::Top)).flatten())
    }

    #[test]
    fn pointer_upper_layers_preserve_precedence_and_skip_irrelevant_fullscreen_queries() {
        use std::cell::Cell;

        for (overlay, top, fullscreen, expected, queries) in [
            (true, true, false, Some(Layer::Overlay), 0),
            (true, true, true, Some(Layer::Overlay), 0),
            (false, false, true, None, 0),
            (false, true, false, Some(Layer::Top), 1),
            (false, true, true, None, 1),
        ] {
            let lookups = Cell::new(0);
            let hit = |kind| match kind {
                Layer::Overlay => overlay.then_some(kind),
                Layer::Top => top.then_some(kind),
                _ => unreachable!(),
            };
            let fullscreen = || {
                lookups.set(lookups.get() + 1);
                fullscreen
            };
            assert_eq!(upper_layer_hit(hit, fullscreen), expected);
            assert_eq!(lookups.get(), queries);
            assert_eq!(legacy_upper_layer_hit(hit, fullscreen), expected);
        }
    }

    #[test]
    #[ignore = "measurement only; run with --ignored --nocapture"]
    fn bench_pointer_upper_layers() {
        use std::{cell::Cell, hint::black_box, sync::Mutex};

        for window_count in [1, 12, 100] {
            let windows: Vec<_> = (0..window_count).map(|_| Mutex::new(false)).collect();
            // Overlay, desktop, a Top hit, and the desktop again.
            let samples = [(true, true), (false, false), (false, true), (false, false)];
            let candidates = Cell::new(0);
            let lookup = |legacy: bool, overlay: bool, top: bool, count: bool| {
                let hit = |kind| match kind {
                    Layer::Overlay => black_box(overlay).then_some(kind),
                    Layer::Top => black_box(top).then_some(kind),
                    _ => unreachable!(),
                };
                let fullscreen = || {
                    black_box(windows.as_slice()).iter().any(|window| {
                        if count {
                            candidates.set(candidates.get() + 1);
                        }
                        *window.lock().unwrap()
                    })
                };
                if legacy {
                    legacy_upper_layer_hit(hit, fullscreen)
                } else {
                    upper_layer_hit(hit, fullscreen)
                }
            };
            let counts = [true, false].map(|legacy| {
                candidates.set(0);
                for (overlay, top) in samples {
                    black_box(lookup(legacy, overlay, top, true));
                }
                candidates.get()
            });
            assert_eq!(counts, [4 * window_count, window_count]);
            let run = |legacy| {
                for (overlay, top) in black_box(samples) {
                    black_box(lookup(legacy, overlay, top, false));
                }
            };
            let [before, after] =
                crate::space_bench::paired_cpu_ns(25_000, || run(true), || run(false));
            println!(
                "pointer upper layers, {window_count} windows: {:.2} -> {:.2} CPU ns/hit, {} -> {} fullscreen candidates/four hits",
                before / 4.0,
                after / 4.0,
                counts[0],
                counts[1]
            );
        }
    }

    #[test]
    fn connector_ids_survive_output_destruction_and_monitor_changes() {
        use smithay::output::{Output, PhysicalProperties, Subpixel};
        let output = |name: &str, model: &str| {
            Output::new(
                name.into(),
                PhysicalProperties {
                    size: (600, 340).into(),
                    subpixel: Subpixel::Unknown,
                    make: "TST".into(),
                    model: model.into(),
                    serial_number: "1".into(),
                },
            )
        };
        let mut ids = OutputIds::default();
        let first = output("DP-1", "Original");
        let original = ids.assign(&first, Some(1));
        let weak = first.downgrade();
        drop(first);
        assert!(
            weak.upgrade().is_none(),
            "the registry must not retain old Outputs"
        );
        let returned = output("DP-1", "Replacement");
        assert_eq!(ids.assign(&returned, Some(1)), original);
        assert_eq!(ids.assign(&returned, None), original);
        let other_port = ids.assign(&output("DP-2", "Original"), Some(1));
        let other_gpu = ids.assign(&output("DP-1", "Original"), Some(2));
        let nested = ids.assign(&output("DP-1", "Original"), None);
        assert_eq!([original, other_port, other_gpu, nested], [0, 1, 2, 3]);
        let refreshed = output("DP-1", "Metadata refresh");
        MindeState::inherit_output_layout(&returned, &refreshed);
        assert_eq!(ids.assign(&refreshed, Some(1)), original);
        drop(returned);
        drop(refreshed);
        assert_eq!(ids.assign(&output("DP-1", "Original"), Some(1)), original);
    }

    #[test]
    fn replaced_monitor_keeps_layout_and_head_id_but_not_stale_modes() {
        use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
        use smithay::utils::Transform;
        use std::sync::atomic::{AtomicBool, Ordering};

        let physical = PhysicalProperties {
            size: (600, 340).into(),
            subpixel: Subpixel::Unknown,
            make: "TST".into(),
            model: "Monitor".into(),
            serial_number: "1".into(),
        };
        let old = Output::new("DP-1".into(), physical.clone());
        let new = Output::new("DP-1".into(), physical);
        old.user_data().insert_if_missing(|| OutputId(42));
        old.user_data()
            .insert_if_missing(|| ExplicitPosition(AtomicBool::new(true)));
        old.change_current_state(
            Some(Mode {
                size: (1920, 1080).into(),
                refresh: 60_000,
            }),
            Some(Transform::_90),
            Some(Scale::Fractional(1.5)),
            Some((-800, 200).into()),
        );
        MindeState::inherit_output_layout(&old, &new);
        assert_eq!(new.user_data().get::<OutputId>().unwrap().0, 42);
        assert_eq!(new.current_location(), old.current_location());
        assert_eq!(new.current_scale().fractional_scale(), 1.5);
        assert_eq!(
            new.current_scale().integer_scale(),
            old.current_scale().integer_scale()
        );
        assert_eq!(new.current_transform(), old.current_transform());
        assert_eq!(new.current_mode(), None);
        assert!(new.modes().is_empty());
        let flag = &new.user_data().get::<ExplicitPosition>().unwrap().0;
        assert!(flag.load(Ordering::Relaxed));
        flag.store(false, Ordering::Relaxed);
        assert!(
            old.user_data()
                .get::<ExplicitPosition>()
                .unwrap()
                .0
                .load(Ordering::Relaxed)
        );
    }

    fn rectangle(x: i32, y: i32, width: i32, height: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (width, height).into())
    }

    #[test]
    fn screenshot_window_chooses_its_output_even_when_pointer_is_elsewhere() {
        let outputs = [rectangle(0, 0, 1280, 720), rectangle(-800, 100, 800, 600)];
        assert_eq!(
            screenshot_output_index(
                (400.0, 200.0).into(),
                Some(rectangle(-750, 200, 300, 250)),
                &outputs,
            ),
            Some(1)
        );
        assert_eq!(
            screenshot_output_index((400.0, 200.0).into(), None, &outputs),
            Some(0)
        );
    }

    #[test]
    fn screenshot_spanning_window_uses_largest_overlap_with_stable_ties() {
        let outputs = [rectangle(0, 0, 800, 600), rectangle(800, 0, 800, 600)];
        assert_eq!(
            screenshot_output_index(
                (100.0, 100.0).into(),
                Some(rectangle(700, 0, 400, 300)),
                &outputs,
            ),
            Some(1)
        );
        assert_eq!(
            screenshot_output_index(
                (1000.0, 100.0).into(),
                Some(rectangle(700, 0, 200, 300)),
                &outputs,
            ),
            Some(0)
        );
    }

    #[test]
    fn screenshot_parked_window_fails_instead_of_capturing_pointer_output() {
        let outputs = [rectangle(0, 0, 800, 600)];
        assert_eq!(
            screenshot_output_index(
                (100.0, 100.0).into(),
                Some(rectangle(-10000, -10000, 300, 250)),
                &outputs,
            ),
            None
        );
        // An untargeted screenshot keeps its historical first-output fallback.
        assert_eq!(
            screenshot_output_index((-100.0, -100.0).into(), None, &outputs),
            Some(0)
        );
        assert_eq!(screenshot_output_index((0.0, 0.0).into(), None, &[]), None);
    }

    #[test]
    fn output_clamp_handles_gaps_vertical_layouts_and_negative_origins() {
        let outputs = [rectangle(-800, 0, 800, 600), rectangle(200, 700, 1200, 900)];

        assert_eq!(
            clamp_point_to_rectangles((-400.0, 300.0).into(), outputs),
            (-400.0, 300.0).into()
        );
        assert_eq!(
            clamp_point_to_rectangles((100.0, 300.0).into(), outputs),
            (0.0 - EDGE_INSET, 300.0).into()
        );
        assert_eq!(
            clamp_point_to_rectangles((500.0, 650.0).into(), outputs),
            (500.0, 700.0).into()
        );
        assert_eq!(
            clamp_point_to_rectangles((1800.0, 1800.0).into(), outputs),
            (1400.0 - EDGE_INSET, 1600.0 - EDGE_INSET).into()
        );
    }

    #[test]
    fn output_clamp_lands_strictly_inside_an_output() {
        // A pointer pushed past the right edge must end up where some
        // output still contains it, or no head would draw the cursor.
        let outputs = [rectangle(0, 0, 960, 540), rectangle(1920, 0, 3840, 2160)];
        let clamped = clamp_point_to_rectangles((1000.0, 300.0).into(), outputs);
        assert!(
            outputs.iter().any(|r| r.to_f64().contains(clamped)),
            "{clamped:?}"
        );
    }

    #[test]
    fn sound_layouts_are_not_repacked() {
        // Edge-to-edge row: sound.
        assert!(!layout_needs_repack(&[
            (false, rectangle(0, 0, 1920, 1080)),
            (false, rectangle(1920, 0, 3840, 2160)),
        ]));
        // Vertical stack with an explicit head below: the auto head at the
        // origin must not jump right of the explicit one (it used to be
        // packed to (1920, 0) although nothing was wrong).
        assert!(!layout_needs_repack(&[
            (false, rectangle(0, 0, 3840, 2160)),
            (true, rectangle(0, 2160, 1920, 1080)),
        ]));
        // A lone head anywhere but the origin is fine when explicit...
        assert!(!layout_needs_repack(&[(
            true,
            rectangle(500, 300, 800, 600)
        )]));
        // ...and empty layouts are trivially sound.
        assert!(!layout_needs_repack(&[]));
    }

    #[test]
    fn holes_and_overlaps_are_repacked() {
        // The motivating bug of the auto layout: a scale-only change shrank
        // the left head, detaching its neighbour.
        assert!(layout_needs_repack(&[
            (false, rectangle(0, 0, 1920, 1080)),
            (false, rectangle(3840, 0, 3840, 2160)),
        ]));
        // Overlapping heads are always unsound, explicit or not.
        assert!(layout_needs_repack(&[
            (true, rectangle(0, 0, 1920, 1080)),
            (false, rectangle(100, 100, 1920, 1080)),
        ]));
        // A lone auto head stranded off-origin (its anchor was disabled).
        assert!(layout_needs_repack(&[(
            false,
            rectangle(3840, 0, 1920, 1080)
        )]));
        // Touching corners is not a vertical overlap: the left edge rests
        // against nothing, so the head is detached.
        assert!(layout_needs_repack(&[
            (false, rectangle(0, 0, 1920, 1080)),
            (false, rectangle(1920, 1080, 1920, 1080)),
        ]));
    }

    #[test]
    fn output_clamp_without_outputs_preserves_the_point() {
        assert_eq!(
            clamp_point_to_rectangles((12.5, -7.0).into(), []),
            (12.5, -7.0).into()
        );
    }

    #[test]
    fn focused_capture_allows_parent_and_same_pid_after_dialog_unmap() {
        // Target itself is always allowed.
        assert!(focused_capture_target_allowed(1, None, None, 1, None, None));
        // Closing a transient dialog (window 1, parent 0) returns focus to 0.
        assert!(focused_capture_target_allowed(
            1,
            Some(0),
            None,
            0,
            None,
            None
        ));
        // Closing a same-PID dialog without xdg parent returns focus to sibling/parent 0.
        assert!(focused_capture_target_allowed(
            1,
            None,
            Some(4242),
            0,
            None,
            Some(4242)
        ));
        // Opening a transient child dialog (window 2, parent 0) captures dialog 2.
        assert!(focused_capture_target_allowed(
            0,
            None,
            Some(4242),
            2,
            Some(0),
            Some(9999)
        ));
        // Unrelated window (different PID, no parent relation) is refused.
        assert!(!focused_capture_target_allowed(
            1,
            Some(0),
            Some(4242),
            3,
            None,
            Some(7777)
        ));
        assert!(!focused_capture_target_allowed(
            1,
            None,
            None,
            3,
            Some(0),
            Some(7777)
        ));
    }

    #[test]
    fn caret_only_damage_filter_ignores_blinking_cursors_only() {
        assert!(is_caret_only_damage_rect(2, 18));
        assert!(is_caret_only_damage_rect(4, 36));
        assert!(is_caret_only_damage_rect(8, 48));
        assert!(!is_caret_only_damage_rect(0, 18));
        assert!(!is_caret_only_damage_rect(16, 16));
        assert!(!is_caret_only_damage_rect(120, 32));
        assert!(!is_caret_only_damage_rect(4, 80));
    }

    #[test]
    fn quiet_settle_ignores_inactive_or_hidden_same_pid_windows() {
        // Visible target window is relevant.
        assert!(quiet_settle_window_relevant(
            1,
            None,
            Some(500),
            1,
            None,
            Some(500),
            true,
            Some(1),
            false
        ));
        // Hidden target window commit is ignored unless unmapping.
        assert!(!quiet_settle_window_relevant(
            1,
            None,
            Some(500),
            1,
            None,
            Some(500),
            false,
            Some(1),
            false
        ));
        assert!(quiet_settle_window_relevant(
            1,
            None,
            Some(500),
            1,
            None,
            Some(500),
            false,
            Some(0),
            true
        ));
        // Inactive same-PID window (e.g., background browser window) is ignored.
        assert!(!quiet_settle_window_relevant(
            1,
            None,
            Some(500),
            2,
            None,
            Some(500),
            true,
            Some(1),
            false
        ));
        // Live-focused same-PID dialog is relevant.
        assert!(quiet_settle_window_relevant(
            1,
            None,
            Some(500),
            2,
            None,
            Some(500),
            true,
            Some(2),
            false
        ));
        // Direct transient child dialog is relevant when visible.
        assert!(quiet_settle_window_relevant(
            1,
            None,
            Some(500),
            2,
            Some(1),
            Some(999),
            true,
            Some(1),
            false
        ));
    }
}
