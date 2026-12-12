// SPDX-License-Identifier: MIT
//! Optional visual feedback for text-input-v3. Never inspect surrounding text.
use crate::{MindeState, render::MindeRenderElements};
use smithay::{
    backend::renderer::{
        ImportAll, ImportMem, Renderer,
        element::{
            Kind,
            solid::{SolidColorBuffer, SolidColorRenderElement},
        },
    },
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::{
            ContentHint, ContentPurpose, Request, ZwpTextInputV3,
        },
        wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Point, Rectangle, Scale},
    wayland::{seat::WaylandFocus, text_input::TextInputSeat},
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

type Rect = Rectangle<i32, Logical>;
type Quad = [[f64; 2]; 4];

#[derive(Default)]
struct Input {
    serial: u32,
    entered: bool,
    enabled: bool,
    safe: bool,
    pending: Option<Rect>,
}

struct TrailColor([f32; 4]);

impl Default for TrailColor {
    fn default() -> Self {
        Self([
            0x92 as f32 / 255.,
            0xae as f32 / 255.,
            0xde as f32 / 255.,
            1.,
        ])
    }
}

impl TrailColor {
    fn parse(value: &str) -> Option<Self> {
        let hex = value.strip_prefix('#')?;
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let rgb = u32::from_str_radix(hex, 16).ok()?;
        let channel = |shift: u32| ((rgb >> shift) & 255) as f32 / 255.;
        Some(Self([channel(16), channel(8), channel(0), 1.]))
    }
}

#[derive(Default)]
pub(crate) struct Caret {
    color: TrailColor,
    pub methods: usize,
    inputs: HashMap<ObjectId, Input>,
    owner: Option<ObjectId>,
    target: Option<Rect>,
    // Only the last confirmed, non-sensitive geometry survives a focus hop.
    handoff: Option<(Rect, Instant)>,
    motion: Option<Motion>,
    ticking: bool,
    awaiting: Option<ObjectId>,
}

impl Caret {
    pub fn from_env() -> Option<Self> {
        (std::env::var("MINDE_CARET_TRAIL").as_deref() == Ok("1")).then(|| Self {
            color: std::env::var("MINDE_CARET_COLOR")
                .ok()
                .and_then(|v| TrailColor::parse(&v))
                .unwrap_or_default(),
            ..Self::default()
        })
    }

    fn clear(&mut self) {
        self.awaiting = None;
        self.handoff = None;
        self.target = None;
        self.motion = None;
        self.owner = None;
    }

    // GTK can send the new rectangle before the corresponding browser frame.
    // Wait only on the visual layer. Never defer input or protocol replies.
    pub fn surface_committed(&mut self, root: &WlSurface) {
        if self.awaiting.as_ref() == Some(&root.id()) {
            self.awaiting = None;
            if let Some(m) = &mut self.motion {
                m.last = Instant::now();
            }
        }
    }

    fn tick(&mut self, now: Instant) -> bool {
        let Some(m) = &mut self.motion else {
            return false;
        };
        if self.awaiting.is_some() {
            // Some clients present the cursor before sending the position.
            if now.duration_since(m.last) < Duration::from_millis(40) {
                return true;
            }
            self.awaiting = None;
            m.last = now - Duration::from_millis(8);
        }
        // Preserve the expanding part of the trail when a slow client
        // commit or software frame consumes most of a refresh interval.
        // On a suspended desktop discard stale motion instead of replaying it.
        if now.duration_since(m.created) >= Duration::from_millis(550) {
            return false;
        }
        let dt = now.duration_since(m.last);
        let step = if m.elapsed < Duration::from_millis(65) {
            dt.min(Duration::from_secs_f64(1.0 / 60.0))
        } else {
            dt
        };
        let moving = m.advance(m.last + step);
        m.last = now;
        moving
    }

    pub fn forget(&mut self, id: &ObjectId) {
        self.inputs.remove(id);
        if self.owner.as_ref() == Some(id) {
            self.clear();
        }
    }

    pub fn reset(&mut self) {
        self.clear();
        for input in self.inputs.values_mut() {
            *input = Input {
                serial: input.serial,
                ..Default::default()
            };
        }
    }

    fn leave_window(&mut self, now: Instant) {
        let target = self.target;
        self.reset();
        self.handoff = target.map(|r| (r, now));
    }

    fn resume_window(&mut self, now: Instant) {
        let previous = self.handoff.take();
        self.clear();
        // An unrelated field opened later should appear at rest.
        if let Some((r, left)) = previous
            && now.duration_since(left) <= Duration::from_millis(350)
        {
            self.target = Some(r);
        }
    }

    fn aim(&mut self, r: Rect, viewport: Rect, now: Instant) {
        if self.target == Some(r) {
            return;
        }
        let old = self.target.replace(r);
        let Some(old) = old else { return };
        let dx = (r.loc.x - old.loc.x).abs();
        let dy = (r.loc.y - old.loc.y).abs();
        // Browsers often report a zero-width insertion caret.
        let cell = if r.size.w <= 3 {
            r.size.h / 2
        } else {
            r.size.w
        };
        // GTK may publish the old line and the reflowed line in consecutive
        // commits after a focus change. Retarget the pending jump from its
        // original position. A typed character on the same line still parks.
        let reflow = dy > 0 && self.motion.as_ref().is_some_and(|m| m.elapsed.is_zero());
        if !reflow && dx <= 2 * cell && dy <= 2 * r.size.h {
            self.motion = None;
            return;
        }
        let (points, size) = self
            .motion
            .take()
            .map(|mut m| {
                if !m.elapsed.is_zero() {
                    m.advance(now);
                }
                (m.points, m.size)
            })
            .unwrap_or_else(|| (corners(old), [old.size.w as f64, old.size.h as f64]));
        self.motion = Some(Motion {
            points,
            size,
            created: now,
            elapsed: Duration::ZERO,
            goal: corners(r),
            last: now,
            viewport,
        });
    }
}

impl MindeState {
    // Smithay sends enter/leave/done itself only with an attached input
    // method. Support lazy binding too, without grabbing the IME slot.
    pub(crate) fn caret_enter(&mut self) {
        let Some(c) = self.caret.as_mut() else { return };
        if c.methods != 0 || self.locked {
            return;
        }
        self.seat.text_input().with_focused_text_input(|ti, s| {
            let input = c.inputs.entry(ti.id()).or_default();
            if !input.entered {
                ti.enter(s);
                input.entered = true;
            }
        });
    }

    pub(crate) fn caret_leave(&mut self, changing_window: bool) {
        let Some(c) = self.caret.as_mut() else { return };
        if c.methods == 0 {
            self.seat.text_input().with_focused_text_input(|ti, s| {
                if c.inputs.get(&ti.id()).is_some_and(|v| v.entered) {
                    ti.leave(s);
                }
            });
        }
        if changing_window && !self.locked {
            c.leave_window(Instant::now());
        } else {
            c.reset();
        }
    }

    pub(crate) fn caret_request(&mut self, ti: &ZwpTextInputV3, req: &Request) {
        let Some(c) = self.caret.as_mut() else { return };
        let id = ti.id();
        let input = c.inputs.entry(id.clone()).or_default();
        if matches!(req, Request::Commit) {
            input.serial = input.serial.wrapping_add(1);
        }
        let Some(s) = self
            .seat
            .text_input()
            .focus()
            .filter(|s| !self.locked && s.id().same_client_as(&id))
        else {
            return;
        };
        match req {
            Request::Enable | Request::Disable => {
                input.enabled = matches!(req, Request::Enable);
                input.safe = false;
                input.pending = None;
            }
            Request::SetContentType { hint, purpose } => {
                // Only draw after an explicit non-sensitive content type.
                input.safe = hint.into_result().is_ok_and(|flags| {
                    !flags.intersects(ContentHint::HiddenText | ContentHint::SensitiveData)
                }) && purpose.into_result().is_ok_and(|kind| {
                    !matches!(kind, ContentPurpose::Password | ContentPurpose::Pin)
                });
            }
            Request::SetCursorRectangle {
                x,
                y,
                width,
                height,
            } => {
                input.pending = Some(Rect::new((*x, *y).into(), (*width, *height).into()));
            }
            Request::Commit => {
                if c.methods == 0 && input.enabled && input.entered {
                    ti.done(input.serial);
                }
                let pending = input.pending.take();
                if !input.enabled || !input.safe {
                    if c.owner.as_ref() == Some(&id) || (input.enabled && c.handoff.is_some()) {
                        c.clear();
                    }
                    return;
                }
                let Some(r) = pending else { return };
                let Some((r, viewport)) = position(&self.space, &s, r) else {
                    c.clear();
                    return;
                };
                let now = Instant::now();
                if c.owner.as_ref() != Some(&id) {
                    c.resume_window(now);
                    c.owner = Some(id);
                }
                if c.target == Some(r) {
                    return;
                }
                c.aim(r, viewport, now);
                c.awaiting = c.motion.as_ref().map(|_| s.id());
                if c.motion.is_some() && !c.ticking {
                    let step = Duration::from_millis(8);
                    c.ticking = self
                        .handle
                        .insert_source(Timer::from_duration(step), move |_, _, state| {
                            let Some(c) = state.caret.as_mut() else {
                                return TimeoutAction::Drop;
                            };
                            let moving = c.tick(Instant::now());
                            if c.awaiting.is_some() {
                                return TimeoutAction::ToDuration(step);
                            }
                            c.ticking = moving;
                            if !moving {
                                c.motion = None;
                            }
                            state.schedule_redraw();
                            if moving {
                                TimeoutAction::ToDuration(step)
                            } else {
                                TimeoutAction::Drop
                            }
                        })
                        .is_ok();
                    if !c.ticking {
                        c.motion = None;
                    }
                }
            }
            _ => {}
        }
    }
}

fn position(
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    surface: &WlSurface,
    mut r: Rect,
) -> Option<(Rect, Rect)> {
    let w = space
        .elements()
        .find(|w| w.wl_surface().as_deref() == Some(surface))?;
    let geo = w.geometry();
    if !(0..=128).contains(&r.size.w) || !(1..=256).contains(&r.size.h) || !geo.contains(r.loc) {
        return None;
    }
    r.size.w = r.size.w.max(3);
    r.loc += space.element_location(w)? - geo.loc;
    let viewport = space
        .outputs()
        .filter_map(|o| space.output_geometry(o))
        .find(|v| v.contains(r.loc))?;
    Some((r, viewport))
}

fn corners(r: Rect) -> Quad {
    let (x, y) = (r.loc.x as f64, r.loc.y as f64);
    let (right, bottom) = (x + r.size.w as f64, y + r.size.h as f64);
    [[x, y], [right, y], [right, bottom], [x, bottom]]
}

struct Motion {
    points: Quad,
    size: [f64; 2],
    created: Instant,
    elapsed: Duration,
    goal: Quad,
    last: Instant,
    viewport: Rect,
}
impl Motion {
    // Kitty exponential decay, independently retimed for each corner.
    fn advance(&mut self, now: Instant) -> bool {
        self.elapsed += now - self.last;
        let dt = (now - self.last).as_secs_f64();
        self.last = now;
        let [w, h] = [self.viewport.size.w as f64, self.viewport.size.h as f64];
        // A terminal cell has stable proportions. Browser carets can be
        // almost widthless. Use a 1:2 reference cell for the projections,
        // and interpolate the actual dimensions separately. Otherwise a
        // shallow diagonal flips shape depending on the destination app.
        let axes = [[-1., -1.], [1., -1.], [1., 1.], [-1., 1.]];
        let goal_size = [
            self.goal[2][0] - self.goal[0][0],
            self.goal[2][1] - self.goal[0][1],
        ];
        let delta = [
            (self.size[0] - goal_size[0]) / 2.,
            (self.size[1] - goal_size[1]) / 2.,
        ];
        let displacement: Quad = std::array::from_fn(|i| {
            std::array::from_fn(|a| self.points[i][a] - self.goal[i][a] - axes[i][a] * delta[a])
        });
        let scores: [f64; 4] = std::array::from_fn(|i| {
            let dx = -displacement[i][0] / w;
            let dy = -displacement[i][1] / h;
            (dx * axes[i][0] / w + dy * axes[i][1] * 2. / h) / dx.hypot(dy).max(1e-8)
        });
        let lo = scores.into_iter().fold(f64::INFINITY, f64::min);
        let hi = scores.into_iter().fold(f64::NEG_INFINITY, f64::max);
        let resize = (-10. * dt / 0.25).exp2();
        self.size = std::array::from_fn(|a| goal_size[a] + 2. * delta[a] * resize);
        let mut moving = false;
        for (i, score) in scores.into_iter().enumerate() {
            let decay = 0.4 - 0.3 * (score - lo) / (hi - lo).max(1e-10);
            let left = (-10. * dt / decay).exp2();
            for (a, offset) in delta.iter().enumerate() {
                let residual = displacement[i][a] * left + axes[i][a] * offset * resize;
                self.points[i][a] = self.goal[i][a] + residual;
                moving |= residual.abs() >= 0.5;
            }
        }
        moving
    }
}

impl Caret {
    pub fn append<R: Renderer + ImportAll + ImportMem>(
        &self,
        out: &mut Vec<MindeRenderElements<R>>,
        base: Point<i32, Logical>,
        output: Rect,
        scale: Scale<f64>,
    ) {
        let Some(m) = &self.motion else { return };
        if self.awaiting.is_some() || m.elapsed.is_zero() {
            return;
        }
        let Some(target) = self.target else { return };
        // Scan convert the quad. Coalesce identical rows for horizontal jumps.
        let mut run: Option<Rect> = None;
        let mut emit = |r: Rect| {
            // Round both edges. Rounding each row height independently
            // leaves gaps in diagonal trails under fractional scaling.
            let origin = (r.loc - base).to_physical_precise_round(scale);
            let end: Point<i32, _> =
                (r.loc - base + r.size.to_point()).to_physical_precise_round(scale);
            let buf = SolidColorBuffer::new((end.x - origin.x, end.y - origin.y), self.color.0);
            out.push(
                SolidColorRenderElement::from_buffer(&buf, origin, 1., 1., Kind::Unspecified)
                    .into(),
            );
        };
        let ys = m.points.map(|p| p[1].round() as i32);
        let start = ys.into_iter().min().unwrap().max(output.loc.y);
        let end = ys
            .into_iter()
            .max()
            .unwrap()
            .min(output.loc.y + output.size.h);
        for y in start..end {
            let mid = y as f64 + 0.5;
            let (mut l, mut r) = (f64::INFINITY, f64::NEG_INFINITY);
            for i in 0..4 {
                let [x0, y0] = m.points[i];
                let [x1, y1] = m.points[(i + 1) % 4];
                if (y0 > mid) != (y1 > mid) {
                    let x = x0 + (x1 - x0) * (mid - y0) / (y1 - y0);
                    l = l.min(x);
                    r = r.max(x);
                }
            }
            let mut left = (l.round() as i32).max(output.loc.x);
            let mut right = (r.round() as i32).min(output.loc.x + output.size.w);
            if y >= target.loc.y && y < target.loc.y + target.size.h {
                if left < target.loc.x {
                    right = right.min(target.loc.x);
                } else {
                    left = left.max(target.loc.x + target.size.w);
                }
            }
            if right <= left {
                continue;
            }
            if let Some(row) = &mut run
                && row.loc.x == left
                && row.size.w == right - left
                && row.loc.y + row.size.h == y
            {
                row.size.h += 1;
            } else if let Some(prev) =
                run.replace(Rect::new((left, y).into(), (right - left, 1).into()))
            {
                emit(prev);
            }
        }
        if let Some(row) = run {
            emit(row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(x: i32) -> Rect {
        Rect::new((x, 40).into(), (10, 20).into())
    }

    #[test]
    fn only_a_recent_uninterrupted_focus_change_carries_position() {
        let mut c = Caret::default();
        let start = Instant::now();
        for (elapsed, expected) in [(25, Some(cell(50))), (351, None)] {
            c.target = Some(cell(50));
            c.leave_window(start);
            assert!(c.target.is_none() && c.motion.is_none());
            c.resume_window(start + Duration::from_millis(elapsed));
            assert_eq!(c.target, expected);
        }
        c.target = Some(cell(50));
        c.leave_window(start);
        c.reset(); // lock or IME transition
        c.resume_window(start);
        assert!(c.target.is_none());
    }

    #[test]
    fn reflow_before_first_frame_keeps_the_window_jump() {
        let mut c = Caret::default();
        let now = Instant::now();
        let view = Rect::new((0, 0).into(), (1280, 800).into());
        let end = Rect::new((266, 155).into(), (3, 30).into());
        let mut reflowed = end;
        reflowed.loc.y += 40;
        c.aim(cell(918), view, now);
        c.aim(end, view, now);
        c.aim(reflowed, view, now + Duration::from_millis(1));
        let m = c.motion.unwrap();
        assert_eq!(m.points, corners(cell(918)));
        assert_eq!(m.goal, corners(reflowed));
    }

    #[test]
    fn slow_frames_keep_the_expansion_and_resume_without_replaying() {
        let view = Rect::new((0, 0).into(), (1280, 800).into());
        let mut c = Caret::default();
        let start = Instant::now();
        c.aim(cell(918), view, start);
        c.aim(cell(266), view, start);
        assert!(c.tick(start + Duration::from_millis(75)));
        let m = c.motion.as_ref().unwrap();
        assert!(m.points[0][0] < 640. && m.points[1][0] > 640.);
        assert!(!c.tick(start + Duration::from_secs(2)));
    }

    #[test]
    fn both_directions_use_the_same_corner_timing() {
        let view = Rect::new((0, 0).into(), (1280, 800).into());
        let zen = Rect::new((266, 195).into(), (3, 30).into());
        let foot = Rect::new((918, 141).into(), (11, 23).into());
        let start = Instant::now();
        let jump = |from, to| {
            let mut c = Caret::default();
            c.aim(from, view, start);
            c.aim(to, view, start);
            c.motion.unwrap()
        };
        let mut go = jump(zen, foot);
        let mut back = jump(foot, zen);
        for ms in [8, 17, 33, 50, 80] {
            for m in [&mut go, &mut back] {
                m.advance(start + Duration::from_millis(ms));
            }
            for i in 0..4 {
                for axis in 0..2 {
                    let travel = |m: &Motion, j: usize| {
                        let sign = if matches!((j, axis), (0, _) | (3, 0) | (1, 1)) {
                            -1.
                        } else {
                            1.
                        };
                        m.points[j][axis]
                            - sign * m.size[axis] / 2.
                            - (m.goal[0][axis] + m.goal[2][axis]) / 2.
                    };
                    assert!((travel(&go, i) + travel(&back, (i + 2) % 4)).abs() < 1e-6);
                }
            }
        }
    }

    #[test]
    fn kitty_jump_and_reversal() {
        let view = Rect::new((0, 0).into(), (600, 200).into());
        let mut c = Caret::default();
        let start = Instant::now();
        c.aim(cell(50), view, start);
        assert!(c.motion.is_none());
        c.aim(cell(500), view, start);
        let t = start + Duration::from_millis(30);
        let m = c.motion.as_mut().unwrap();
        assert!(m.advance(t));
        assert_eq!(m.points[0][0].round(), 232.);
        assert_eq!(m.points[1][0].round(), 454.);
        let points = m.points;
        c.aim(cell(50), view, t);
        let m = c.motion.as_mut().unwrap();
        assert_eq!(m.points, points);
        assert!(!m.advance(t + Duration::from_secs(1)));
    }

    #[test]
    fn small_move_cancels_the_trail() {
        let view = Rect::new((0, 0).into(), (600, 200).into());
        let mut c = Caret::default();
        let start = Instant::now();
        c.aim(cell(50), view, start);
        c.aim(cell(500), view, start);
        c.aim(cell(510), view, start);
        assert!(c.motion.is_none());
        c.reset();
        assert!(c.target.is_none());
    }
}
