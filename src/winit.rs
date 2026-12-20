// SPDX-License-Identifier: MIT

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        SwapBuffersError,
        allocator::{dmabuf::Dmabuf, format::FormatSet},
        drm::{DrmNode, NodeType},
        egl::{EGLDevice, ffi::egl},
        renderer::{
            Bind, ImportDma,
            damage::{Error as DamageError, OutputDamageTracker},
            gles::{GlesError, GlesRenderer, GlesTarget},
        },
        winit::{self, WinitEvent, WinitGraphicsBackend},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::calloop::{
        EventLoop, LoopHandle, RegistrationToken,
        ping::make_ping,
        timer::{TimeoutAction, Timer},
    },
    utils::{Clock, Monotonic, Physical, Rectangle, Transform},
    wayland::dmabuf::{DmabufGlobal, DmabufState},
};

use crate::MindeState;
use crate::guile;
use crate::handlers::output_management::HeadChange;
use crate::render::BorderBuffers;

/// Use only the node of the actual EGL display. A nested session has no
/// seat or primary GPU of its own. Never guess a node from device order.
pub(crate) struct WinitDmabuf {
    pub(crate) protocol: (DmabufState, DmabufGlobal),
    pub(crate) node: DrmNode,
    pub(crate) targets: FormatSet,
    backend: Rc<RefCell<WinitGraphicsBackend<GlesRenderer>>>,
}

impl WinitDmabuf {
    fn new(
        state: &MindeState,
        backend: &Rc<RefCell<WinitGraphicsBackend<GlesRenderer>>>,
    ) -> Option<Self> {
        let mut graphics = backend.borrow_mut();
        let renderer = graphics.renderer();
        let device = EGLDevice::device_for_display(renderer.egl_context().display()).ok()?;
        if device.is_software() {
            return None;
        }
        let node = device.try_get_render_node().ok()??;
        if node.ty() != NodeType::Render {
            return None;
        }
        let targets = Bind::<Dmabuf>::supported_formats(renderer)?;
        targets.iter().next()?;
        let protocol =
            crate::udev::dmabuf_global(&state.display_handle, node, renderer.dmabuf_formats())?;
        tracing::info!(%node, "nested DMA-BUF import and capture enabled");
        Some(Self {
            protocol,
            node,
            targets,
            backend: backend.clone(),
        })
    }

    pub(crate) fn import(&self, dma: &Dmabuf) -> bool {
        self.backend
            .try_borrow_mut()
            .is_ok_and(|mut backend| backend.renderer().import_dmabuf(dma, None).is_ok())
    }
}

/// Backend hook for `MindeState::apply_output_configuration` under winit.
/// The host window fixes the output size, so a differing mode is refused;
/// enable/disable needs nothing backend-side (the generic caller unmaps
/// the output from the space and the redraw paints black); adaptive sync
/// is never supported (already rejected by validation).
pub fn realize_head(
    state: &mut MindeState,
    output: &Output,
    change: &HeadChange,
) -> Result<(), String> {
    if let Some(mode) = change.requested_mode()
        && Some(mode) != output.current_mode()
    {
        return Err("mode changes are not supported on the winit backend".into());
    }
    if change.adaptive_sync == Some(true) {
        return Err("adaptive sync is not supported on the winit backend".into());
    }
    if !change.enabled {
        // Like udev's disable_head: DPMS state is forgotten on disable so
        // a re-enabled head always lights up.
        if std::mem::take(&mut state.winit_powered_off) {
            state.output_power_notify(output, true);
        }
    }
    state.schedule_redraw();
    Ok(())
}

struct RedrawPacing {
    pending: Cell<bool>,
    timer: Cell<Option<RegistrationToken>>,
    last_redraw: Cell<Instant>,
}

impl RedrawPacing {
    fn new() -> Self {
        Self {
            pending: Cell::new(false),
            timer: Cell::new(None),
            last_redraw: Cell::new(Instant::now()),
        }
    }

    fn redrawn<Data>(&self, handle: &LoopHandle<'_, Data>) {
        // The host can deliver a redraw before our pacing deadline.
        // It satisfies this request, including its outstanding timer.
        if let Some(token) = self.timer.take() {
            handle.remove(token);
        }
        self.pending.set(false);
        self.last_redraw.set(Instant::now());
    }

    fn service(&self, state: &mut MindeState, backend: &mut WinitGraphicsBackend<GlesRenderer>) {
        // Decide at the deadline, so a client commit, lock or indicator
        // change can promote a capture wakeup to a full repaint. Host
        // Redraw events themselves always render the desktop.
        if !state.winit_display_pending
            && let Some((output, _)) = state.winit_redraw_ping.clone()
            && state.capture_windows_offscreen(backend.renderer(), &output)
        {
            self.redrawn(&state.handle);
        } else {
            backend.window().request_redraw();
        }
    }
}

pub fn init_winit(
    event_loop: &mut EventLoop<MindeState>,
    state: &mut MindeState,
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut backend, winit) = winit::init::<GlesRenderer>()?;
    let supports_age = backend.renderer().egl_context().display().supports_damage();

    let mode = Mode {
        size: backend.window_size(),
        refresh: 60_000,
    };

    let output = Output::new(
        "winit".to_string(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Smithay".into(),
            model: "Winit".into(),
            serial_number: "Unknown".into(),
        },
    );
    let _global = output.create_global::<MindeState>(&state.display_handle);
    output.change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        None,
        Some((0, 0).into()),
    );
    output.set_preferred(mode);

    state.space.map_output(&output, (0, 0));
    state.output_management_add_output(&output);

    // Announce the initial usable area (full output; no layers yet).
    state.update_usable_area();

    // Autostart hook: run once the first (and only, for winit) output is up.
    guile::on_startup();

    // Scene changes wake the backend through calloop, without borrowing the
    // renderer inside an input/commit callback. A pending redraw coalesces
    // bursts; pacing also bounds clients that commit undamaged frames.
    let backend = Rc::new(RefCell::new(backend));
    if std::env::var("MINDE_WINIT_DMABUF").as_deref() == Ok("1") {
        state.winit_dmabuf = Some(
            WinitDmabuf::new(state, &backend)
                .ok_or("nested DMA-BUF requested without a usable EGL render node")?,
        );
    }
    let pacing = Rc::new(RedrawPacing::new());
    let interval = Duration::from_nanos(1_000_000_000 / 60);
    let (ping, source) = make_ping()?;
    state.winit_redraw_ping = Some((output.clone(), ping));
    let redraw_backend = backend.clone();
    let requested = pacing.clone();
    event_loop
        .handle()
        .insert_source(source, move |_, _, state| {
            if requested.pending.replace(true) {
                return;
            }
            let deadline = requested.last_redraw.get() + interval;
            if deadline <= Instant::now() {
                requested.service(state, &mut redraw_backend.borrow_mut());
            } else {
                let backend = redraw_backend.clone();
                let fired = requested.clone();
                match state.handle.insert_source(
                    Timer::from_deadline(deadline),
                    move |_, _, state| {
                        fired.timer.take();
                        fired.service(state, &mut backend.borrow_mut());
                        TimeoutAction::Drop
                    },
                ) {
                    Ok(token) => requested.timer.set(Some(token)),
                    // Keep a failed timer registration from stranding the scene.
                    Err(_) => redraw_backend.borrow().window().request_redraw(),
                }
            }
        })?;

    let mut damage = WindowDamage::new(&output);

    // Persistent buffers for the 4 border edges (stable element ids keep
    // damage tracking incremental).
    let mut border_buffers = BorderBuffers::default();

    event_loop
        .handle()
        .insert_source(winit, move |event, _, state| {
            let _render_measurement = matches!(&event, WinitEvent::Redraw)
                .then(|| crate::timing::Measurement::start(crate::timing::Probe::Render));
            let mut backend = backend.borrow_mut();
            if matches!(&event, WinitEvent::Redraw) {
                state.winit_display_pending = false;
                pacing.redrawn(&state.handle);
            }
            match event {
                WinitEvent::Resized { size, .. } => {
                    state.absolute_pointer_motion.reset();
                    let mode = Mode {
                        size,
                        refresh: 60_000,
                    };
                    // The host size is the only realizable mode. Set its
                    // preference before change_current_state emits the
                    // wl_output mode flags; output-management retires the
                    // old resources when it observes the changed list.
                    for old in output.modes() {
                        if old != mode {
                            output.delete_mode(old);
                        }
                    }
                    if output.current_mode() != Some(mode) {
                        damage = WindowDamage::new(&output);
                    }
                    output.set_preferred(mode);
                    output.change_current_state(Some(mode), None, None, None);
                    // Re-derive the usable area from the new size (layer
                    // exclusive zones re-arranged inside).
                    state.invalidate_lock_presentation();
                    state.observed_heads.clear();
                    state.update_usable_area();
                    // Re-send preferred fractional scales (surface/output
                    // association may have shifted with the geometry).
                    state.update_fractional_scales();
                    // Keep any lock surface covering the whole (resized) output.
                    state.reconfigure_lock_surfaces();
                    state.schedule_redraw();
                }
                WinitEvent::Input(event) => state.process_input_event(event),
                WinitEvent::Redraw => {
                    if let Err((stage, error)) = render_frame(
                        &mut backend, state, &output, &mut damage, &mut border_buffers, supports_age,
                    ) {
                        // Rendering can advance the damage history before a
                        // failed swap. The replacement EGL surface needs a
                        // complete redraw, even if clients commit nothing else.
                        damage = WindowDamage::new(&output);
                        if matches!(error, SwapBuffersError::ContextLost(_)) {
                            tracing::error!(stage, %error,
                                "graphics context lost; stopping nested compositor");
                            state.loop_signal.stop();
                        } else {
                            tracing::warn!(stage, %error, "temporary winit frame failure; retrying");
                            // Use the existing paced wakeup, not an immediate
                            // redraw loop when a driver keeps returning errors.
                            state.schedule_redraw();
                        }
                    }
                }
                WinitEvent::CloseRequested => {
                    state.loop_signal.stop();
                }
                _ => (),
            };
        })?;

    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowScene {
    Desktop,
    Locked(u64),
    Black,
}

fn render_error(error: DamageError<GlesError>) -> SwapBuffersError {
    match error {
        DamageError::Rendering(error) => error.into(),
        DamageError::OutputNoMode(error) => SwapBuffersError::TemporaryFailure(Box::new(error)),
    }
}

struct WindowDamage {
    tracker: OutputDamageTracker,
    last: Option<WindowScene>,
}

impl WindowDamage {
    fn new(output: &Output) -> Self {
        Self {
            tracker: OutputDamageTracker::from_output(output),
            last: None,
        }
    }

    /// Keep the display's swap history only while its contents, lock owner
    /// and native dimensions have the same meaning. A fresh tracker records
    /// full damage in history so even older swapchain buffers can recover.
    fn prepare(&mut self, output: &Output, scene: WindowScene) -> bool {
        if self.last == Some(scene) {
            return true;
        }
        if self.last.replace(scene).is_some() {
            self.tracker = OutputDamageTracker::from_output(output);
        }
        false
    }
}

/// Winit takes top-left native window rectangles and performs the EGL Y
/// flip itself. Match the GLES output projection, including the window's
/// vertical flip (the default Flipped180 output therefore maps identically).
fn window_damage<'a>(
    output: &Output,
    same_scene: bool,
    damage: &'a [Rectangle<i32, Physical>],
) -> Option<Cow<'a, [Rectangle<i32, Physical>]>> {
    if !same_scene {
        return None;
    }
    let transform = output.current_transform() + Transform::Flipped180;
    if transform == Transform::Normal {
        return Some(Cow::Borrowed(damage));
    }
    let scene_size = transform.transform_size(output.current_mode()?.size);
    Some(Cow::Owned(
        damage
            .iter()
            .map(|&r| transform.transform_rect_in(r, &scene_size))
            .collect(),
    ))
}

/// Smithay resizes the native window in bind(), but its GLES target only
/// wraps the EGL surface. Query the current window *after* that resize:
/// querying before it can latch a stale buffer, e.g. on Mesa Wayland.
fn bind_window(
    backend: &mut WinitGraphicsBackend<GlesRenderer>,
    read_age: bool,
) -> Result<(&mut GlesRenderer, GlesTarget<'_>, usize), (&'static str, SwapBuffersError)> {
    let surface = backend.egl_surface().get_surface_handle();
    let (renderer, target) = backend.bind().map_err(|error| ("bind", error))?;
    let mut age = 0;
    // SAFETY: the backend owns the EGL window and its renderer on this
    // thread. The public surface handle is valid until destruction or a
    // swap; bind only resizes the native window. No swap can run while
    // this target is borrowed. Smithay exposes no safe age query on the
    // returned target and backend.buffer_age() would borrow it again.
    if read_age
        && !surface.is_null()
        && unsafe { std::ptr::eq(egl::GetCurrentSurface(egl::DRAW as _), surface) }
    {
        let display = renderer.egl_context().display().get_display_handle();
        unsafe {
            if egl::QuerySurface(**display, surface, egl::BUFFER_AGE_EXT as _, &mut age)
                == egl::FALSE
            {
                // Consume the error, as EGLSurface::buffer_age does.
                egl::GetError();
                age = 0;
            }
        }
    }
    Ok((renderer, target, usize::try_from(age).unwrap_or(0)))
}

/// Draw and submit one frame. Never acknowledge presentation or send frame
/// callbacks when binding, rendering or submission failed.
fn render_frame(
    backend: &mut WinitGraphicsBackend<GlesRenderer>,
    state: &mut MindeState,
    output: &Output,
    damage: &mut WindowDamage,
    border_buffers: &mut BorderBuffers,
    supports_age: bool,
) -> Result<(), (&'static str, SwapBuffersError)> {
    let scene = if state.locked {
        WindowScene::Locked(state.lock_generation())
    } else if !state.output_enabled(output) || state.winit_powered_off {
        WindowScene::Black
    } else {
        WindowScene::Desktop
    };
    let same = damage.prepare(output, scene);
    if !same {
        backend.window().set_cursor_visible(!state.locked);
    }
    if scene != WindowScene::Desktop {
        // Locks take precedence over disabled/DPMS-off outputs. Draw only the
        // lock surface, or solid black until one exists. An unlocked disabled
        // output likewise paints black, without sending client frame callbacks.
        let lock = if state.locked {
            state.lock_surface_for(output).cloned()
        } else {
            None
        };
        let (damage, age) = {
            let (renderer, mut framebuffer, age) = bind_window(backend, same && supports_age)?;
            let elements = crate::render::lock_elements(
                &mut *renderer,
                lock.as_ref().map(|lock| lock.wl_surface()),
                state.space.output_geometry(output).unwrap_or_default(),
                output.current_scale().fractional_scale().into(),
                &mut state.cursor_state,
                state.pointer_location,
            );
            let result = damage
                .tracker
                .render_output(
                    &mut *renderer,
                    &mut framebuffer,
                    age,
                    &elements,
                    [0.0, 0.0, 0.0, 1.0],
                )
                .map_err(|error| ("render", render_error(error)))?;
            (result.damage, age)
        };
        tracing::trace!(
            age,
            locked = state.locked,
            pixels = damage
                .into_iter()
                .flatten()
                .map(|r| u64::from(r.size.w as u32) * u64::from(r.size.h as u32))
                .sum::<u64>(),
            "nested lock/black damage"
        );
        if let Some(damage) = damage {
            backend
                .submit(window_damage(output, same, damage).as_deref())
                .map_err(|error| ("submit", error))?;
            if state.locked {
                state.lock_frame_presented(output, state.lock_generation());
            }
        }
        if state.locked {
            crate::render::send_lock_frames(
                output,
                state.space.output_geometry(output).unwrap_or_default(),
                lock.as_ref().map(|lock| lock.wl_surface()),
                &state.cursor_state,
                state.pointer_location,
                state.start_time.elapsed(),
            );
        }
        let _ = state.display_handle.flush_clients();
        return Ok(());
    }
    // Honor the output's fractional scale (wlr-randr --scale,
    // via wlr-output-management) so the nested scene renders
    // at the same density fractional-scale clients paint at.
    let fscale = output.current_scale().fractional_scale();
    let scale = smithay::utils::Scale::from(fscale);
    let Some(output_geo) = state.space.output_geometry(output) else {
        return Ok(());
    };
    let focus = state.focus_rect.or_else(|| {
        state
            .focused_window
            .as_ref()
            .and_then(|w| state.space.element_geometry(w))
    });

    state.prune_hints();
    let desktop = crate::handlers::screencopy::OutputScene {
        caret: state.caret.as_ref(),
        output,
        output_geo,
        scale,
        fullscreen: crate::state::output_has_fullscreen(&state.space, output_geo),
        space: &state.space,
        message: state.message.as_ref(),
        overlays: &state.overlays,
        guidance: Some(&state.guidance),
        focus,
        border_color: state.border_color,
        appearance: &state.appearance,
    };
    // The host draws the nested pointer. Import its elements only for a
    // waiting zero-origin capture that actually requested the cursor.
    let capture_cursor = state
        .pending_captures
        .for_output(output)
        .iter()
        .any(|c| c.draw_cursor && c.origin == (0, 0).into());
    let mut elements;
    let shown;
    let damage = {
        let (renderer, mut framebuffer, age) = bind_window(backend, same && supports_age)?;
        elements = desktop.elements(
            &mut *renderer,
            None,
            capture_cursor.then_some((&mut state.cursor_state, state.pointer_location)),
            border_buffers,
        );
        shown = desktop.show_indicator(
            &mut elements,
            &mut *renderer,
            state.window_sources.indicator.as_ref(),
        );
        damage
            .tracker
            .render_output(
                &mut *renderer,
                &mut framebuffer,
                age,
                elements.view(false),
                state.appearance.background,
            )
            .map_err(|error| ("render", render_error(error)))?
            .damage
    };
    // Submit only what changed (tracked against the buffer
    // age); an unchanged scene skips the swap entirely.
    if let Some(damage) = damage {
        backend
            .submit(window_damage(output, same, damage).as_deref())
            .map_err(|error| ("submit", error))?;
        state
            .guidance
            .presented(output, &state.guidance.pending_frame(output));
    }

    elements.remove_indicator(shown);
    // Update shared capture images and satisfy queued buffers for this output.
    if !state.pending_captures.for_output(output).is_empty() {
        let time = Clock::<Monotonic>::new().now();
        crate::handlers::screencopy::satisfy_output_captures(
            backend.renderer(),
            &desktop,
            &elements,
            time,
            &mut state.pending_captures,
            &mut state.capture_cache,
            &mut state.cursor_state,
            state.pointer_location,
        );
        let _ = state.display_handle.flush_clients();
    }

    let now = state.start_time.elapsed();
    let frames = crate::frame_callbacks::FrameCallbacks::new(&state.space, output, |o| {
        state.output_can_render(o)
    });
    if frames.send_visible(output, now, &state.parked_frames) {
        state.parked_frames.schedule(&state.handle, now);
    }

    // Layer surfaces need frame callbacks too, or clients
    // like fuzzel draw once and then never repaint.
    for layer in smithay::desktop::layer_map_for_output(output).layers() {
        layer.send_frame(
            output,
            state.start_time.elapsed(),
            Some(Duration::ZERO),
            |_, _| Some(output.clone()),
        )
    }

    state.space.refresh();
    state.popups.cleanup();
    let _ = state.display_handle.flush_clients();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::{
        backend::renderer::element::solid::SolidColorRenderElement,
        utils::{Physical, Size},
    };

    #[test]
    fn host_redraw_cancels_only_the_outstanding_timer() {
        let mut event_loop = EventLoop::<usize>::try_new().unwrap();
        let handle = event_loop.handle();
        let pacing = RedrawPacing::new();
        let register = || {
            handle
                .insert_source(Timer::from_duration(Duration::ZERO), |_, _, calls| {
                    *calls += 1;
                    TimeoutAction::Drop
                })
                .unwrap()
        };
        pacing.pending.set(true);
        pacing.timer.set(Some(register()));
        pacing.redrawn(&handle);
        assert!(!pacing.pending.get());
        assert!(pacing.timer.get().is_none());

        let mut wakeups = 0;
        event_loop.dispatch(Duration::ZERO, &mut wakeups).unwrap();
        assert_eq!(wakeups, 0);
        let _token = register();
        event_loop.dispatch(Duration::ZERO, &mut wakeups).unwrap();
        assert_eq!(wakeups, 1);
    }

    fn monitor(size: Size<i32, Physical>) -> Output {
        let output = Output::new(
            "test".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        );
        output.change_current_state(
            Some(Mode {
                size,
                refresh: 60_000,
            }),
            None,
            None,
            None,
        );
        output
    }

    #[test]
    fn swap_damage_covers_native_window_on_lock_entry_and_rotation() {
        let native = (1920, 1080).into();
        let output = monitor(native);
        let mut history = WindowDamage::new(&output);
        let patch = Rectangle::new((10, 20).into(), (30, 40).into());
        for (transform, location) in [
            (Transform::Normal, (10, 1020)),
            (Transform::_90, (20, 10)),
            (Transform::_180, (1880, 20)),
            (Transform::_270, (1860, 1040)),
            (Transform::Flipped, (1880, 1020)),
            (Transform::Flipped90, (20, 1040)),
            (Transform::Flipped180, (10, 20)),
            (Transform::Flipped270, (1860, 10)),
        ] {
            output.change_current_state(None, Some(transform), None, None);
            for scene in [
                WindowScene::Desktop,
                WindowScene::Locked(1),
                WindowScene::Black,
            ] {
                let same = history.prepare(&output, scene);
                let full = Rectangle::from_size(transform.transform_size(native));
                assert!(window_damage(&output, same, &[full]).is_none());
                let same = history.prepare(&output, scene);
                assert_eq!(
                    window_damage(&output, same, &[full]).unwrap().as_ref(),
                    &[Rectangle::from_size(native)]
                );
                assert_eq!(
                    window_damage(&output, same, &[patch]).unwrap().as_ref(),
                    &[Rectangle::new(
                        location.into(),
                        transform.transform_size(patch.size)
                    )]
                );
            }
        }
        output.change_current_state(None, Some(Transform::Flipped180), None, None);
        assert!(matches!(
            window_damage(&output, true, &[patch]),
            Some(Cow::Borrowed(_))
        ));
    }

    fn blank_area(
        damage: &mut WindowDamage,
        output: &Output,
        scene: WindowScene,
        age: usize,
    ) -> i64 {
        let same = damage.prepare(output, scene);
        damage
            .tracker
            .damage_output::<SolidColorRenderElement>(if same { age } else { 0 }, &[])
            .unwrap()
            .0
            .into_iter()
            .flatten()
            .map(|r| i64::from(r.size.w) * i64::from(r.size.h))
            .sum()
    }

    #[test]
    fn lock_damage_replaces_stale_buffers_on_entry_takeover_resize_and_retry() {
        let mode = (3840, 2160).into();
        const FULL: i64 = 3840 * 2160;
        let output = monitor(mode);
        let mut damage = WindowDamage::new(&output);
        let black = WindowScene::Black;
        let locked = WindowScene::Locked(1);
        let takeover = WindowScene::Locked(2);
        assert_eq!(blank_area(&mut damage, &output, black, 1), FULL);
        assert_eq!(blank_area(&mut damage, &output, black, 1), 0);
        assert_eq!(blank_area(&mut damage, &output, locked, 1), FULL);
        assert_eq!(blank_area(&mut damage, &output, locked, 2), FULL);
        assert_eq!(blank_area(&mut damage, &output, locked, 2), 0);
        assert_eq!(blank_area(&mut damage, &output, takeover, 1), FULL);
        assert_eq!(blank_area(&mut damage, &output, takeover, 1), 0);
        output.change_current_state(
            Some(Mode {
                size: (1280, 800).into(),
                refresh: 60_000,
            }),
            None,
            None,
            None,
        );
        damage = WindowDamage::new(&output);
        assert_eq!(blank_area(&mut damage, &output, takeover, 1), 1280 * 800);
        assert_eq!(blank_area(&mut damage, &output, takeover, 1), 0);
        damage = WindowDamage::new(&output);
        assert_eq!(blank_area(&mut damage, &output, takeover, 1), 1280 * 800);
        assert_eq!(blank_area(&mut damage, &output, takeover, 0), 1280 * 800);
    }
    #[test]
    #[ignore = "GPU-free alternating lock damage benchmark"]
    fn measure_lock_damage() {
        use smithay::backend::renderer::element::{Kind, solid::SolidColorBuffer};
        fn replay(buffer_age: usize) -> (usize, i64) {
            let size = (3840, 2160).into();
            let output = monitor(size);
            let mut damage = WindowDamage::new(&output);
            let mut widget = SolidColorBuffer::new((16, 12), [0.0, 0.0, 0.0, 1.0]);
            let mut swaps = 0;
            let mut pixels = 0;
            for frame in 0..1000 {
                let color = ((frame / 2) % 2) as f32;
                widget.set_color([color, color, color, 1.0]);
                let element = SolidColorRenderElement::from_buffer(
                    &widget,
                    (20, 20),
                    1.0,
                    1.0,
                    Kind::Unspecified,
                );
                let same = damage.prepare(&output, WindowScene::Locked(1));
                if let Some(rects) = damage
                    .tracker
                    .damage_output(if same { buffer_age } else { 0 }, &[element])
                    .unwrap()
                    .0
                {
                    swaps += 1;
                    pixels += rects
                        .iter()
                        .map(|r| i64::from(r.size.w) * i64::from(r.size.h))
                        .sum::<i64>();
                }
            }
            (swaps, pixels)
        }
        let full = 3840 * 2160;
        let expected = [(1000, 1000 * full), (500, full + 499 * 16 * 12)];
        for round in 0..12 {
            for age in [round % 2, 1 - round % 2] {
                assert_eq!(replay(age), expected[age]);
            }
        }
        eprintln!(
            "1,000 lock frames at 4K, age 0 -> valid age 1: swaps {} -> {}, damaged pixels {} -> {}",
            expected[0].0, expected[1].0, expected[0].1, expected[1].1
        );
    }
}
