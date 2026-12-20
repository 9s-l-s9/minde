// SPDX-License-Identifier: GPL-3.0-or-later

//! Passive annotations. These are render elements, never Wayland surfaces,
//! so neither seat routing nor the client's input region changes.

use super::*;
use std::cell::{Cell, OnceCell, RefCell};

type Rect = Rectangle<i32, Logical>;
type Pos = Point<i32, Logical>;
const SIDE: i32 = 52;
const INK: [u8; 4] = [22, 27, 38, 255];
const GOLD: [u8; 4] = [255, 202, 62, 255];
const PREVIEW: [u8; 4] = [94, 227, 219, 255];

/// An arrow runs diagonally from the near edge of a caption to a corner
/// of the outline. Prefer a corner with room outside the target. For a
/// full-window outline put the caption and arrow inside instead.
#[derive(Clone, Copy, Debug)]
struct Layout {
    label: Pos,
    arrow: Option<(Pos, bool, bool)>,
}

impl Layout {
    fn areas(self, size: (i32, i32)) -> impl Iterator<Item = Rect> {
        std::iter::once(Rect::new(self.label, size.into())).chain(
            self.arrow
                .map(|(at, ..)| Rect::new(at, (SIDE, SIDE).into())),
        )
    }
}

fn layout(frame: Rect, output: Rect, size: (i32, i32), point: bool, variant: u8) -> Layout {
    let (w, h) = size;
    let (width, height) = (output.size.w, output.size.h);
    let at = frame.loc - output.loc;
    let (right, bottom) = (at.x + frame.size.w, at.y + frame.size.h);
    let clamp =
        |x: i32, y: i32| output.loc + Pos::from((x.clamp(0, width - w), y.clamp(0, height - h)));
    if point && width >= SIDE && height >= SIDE {
        // Prefer the roomier corner. Only try the opposite direction
        // when there is space there for the whole arrow.
        let toward_start = |start: i32, end: i32, flip: u8| {
            (start > end) ^ (variant & flip != 0 && start.min(end) >= SIDE)
        };
        let left = toward_start(at.x, width - right, 1);
        let above = toward_start(at.y, height - bottom, 2);
        let side_space = if left { at.x } else { width - right };
        let end_space = if above { at.y } else { height - bottom };
        // Keep the label away from the target on at least one axis.
        let (x, flip_x) = if side_space >= SIDE {
            if left {
                (at.x - SIDE, false)
            } else {
                (right, true)
            }
        } else {
            (at.x.min(width - SIDE), true)
        };
        let (y, flip_y) = if end_space >= SIDE {
            if above {
                (at.y - SIDE, false)
            } else {
                (bottom, true)
            }
        } else {
            (at.y.min(height - SIDE), true)
        };
        let (cx, cy) = if side_space >= SIDE + w && (end_space < SIDE + h || variant & 4 != 0) {
            (
                if flip_x { x + SIDE } else { x - w },
                if flip_y { y + SIDE - h / 2 } else { y - h / 2 },
            )
        } else {
            (
                if flip_x { x + SIDE - w / 2 } else { x - w / 2 },
                if flip_y { y + SIDE } else { y - h },
            )
        };
        return Layout {
            label: clamp(cx, cy),
            arrow: Some((output.loc + Pos::from((x, y)), flip_x, flip_y)),
        };
    }
    Layout {
        // The confirmation prompt occupies the middle of the output.
        label: clamp(at.x + (frame.size.w - w) / 2, at.y + (frame.size.h - h) / 5),
        arrow: None,
    }
}

fn segment(x: f32, y: f32, (a, b): (f32, f32), (c, d): (f32, f32)) -> f32 {
    let (dx, dy) = (c - a, d - b);
    let t = (((x - a) * dx + (y - b) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    (x - a - t * dx).hypot(y - b - t * dy)
}

/// Rasterize only the small arrow tile, regardless of the window size.
/// Store premultiplied edge coverage for the transparent ARGB texture.
fn arrow(flip_x: bool, flip_y: bool, density: i32) -> MessageBuffer {
    let n = SIDE * density;
    let mut memory = MemoryBuffer::new(smithay::backend::allocator::Fourcc::Argb8888, (n, n));
    let coord = |p: i32, flip| ((if flip { n - 1 - p } else { p }) as f32 + 0.5) / density as f32;
    for y in 0..n {
        for x in 0..n {
            let (px, py) = (coord(x, flip_x), coord(y, flip_y));
            let tip = (46., 46.);
            let d = segment(px, py, (5., 5.), tip)
                .min(segment(px, py, (26., 42.), tip))
                .min(segment(px, py, (42., 26.), tip));
            let coverage = |radius: f32| ((radius - d) * density as f32 + 0.5).clamp(0., 1.);
            let outer = coverage(4.5);
            let inner = coverage(2.5);
            let color = std::array::from_fn(|i| {
                (inner * GOLD[i] as f32 + (outer - inner) * INK[i] as f32).round() as u8
            });
            put_px(&mut memory, n as usize * 4, x, y, color);
        }
    }
    MessageBuffer {
        bytes: memory.len(),
        buffer: MemoryRenderBuffer::from_memory(
            memory,
            density,
            smithay::utils::Transform::Normal,
            None,
        ),
        size: (SIDE, SIDE),
    }
}

pub(crate) struct Drawing {
    pub rect: Rect,
    point: bool,
    label: MessageState,
    placement: OnceCell<Layout>,
    borders: RefCell<[BorderBuffers; 2]>,
    arrow: OnceCell<MessageBuffer>,
    pub(crate) complete: Cell<bool>,
}

impl Drawing {
    fn accent(&self) -> [u8; 4] {
        if self.point { GOLD } else { PREVIEW }
    }

    pub fn new(rect: Rect, text: &str, point: bool) -> Self {
        Self {
            rect,
            point,
            label: MessageState::new(
                text,
                0,
                if point {
                    (540, 180)
                } else {
                    (
                        (rect.size.w - 12).clamp(1, 540),
                        (rect.size.h - 12).clamp(1, 180),
                    )
                },
            ),
            placement: OnceCell::new(),
            borders: Default::default(),
            arrow: OnceCell::new(),
            complete: Cell::new(false),
        }
    }

    fn caption(&self, output: Rect, density: i32) -> MessageBuffer {
        let style = MessageStyle {
            foreground: [255; 4],
            background: INK,
            border_color: self.accent(),
            padding: 8,
            wrap_words: true,
            ..Default::default()
        };
        self.label.prepare(
            style,
            Scale::from(f64::from(density)),
            (output.size.w, output.size.h),
        )
    }

    fn prepare(&self, output: Rect, density: i32) -> (MessageBuffer, Layout) {
        let label = self.caption(output, density);
        let place = self
            .placement
            .get_or_init(|| layout(self.rect, output, label.size, self.point, 0));
        (label, *place)
    }

    pub fn append<R>(
        &self,
        renderer: &mut R,
        out: &mut Vec<MindeRenderElements<R>>,
        output: Rect,
        base: Pos,
        scale: Scale<f64>,
    ) where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        let density = cursor_scale(scale).min(3);
        let (label, layout) = self.prepare(output, density);
        let label = overlay_element(renderer, &label, layout.label - base, scale);
        let mut complete = label.is_some();
        out.extend(label);
        if let Some((pos, xf, yf)) = layout.arrow {
            let tile = self.arrow.get_or_init(|| arrow(xf, yf, density));
            let arrow = overlay_element(renderer, tile, pos - base, scale);
            complete &= arrow.is_some();
            out.extend(arrow);
        }
        self.append_outline(out, base, scale);
        self.complete.set(complete);
    }

    fn append_outline<R>(&self, out: &mut Vec<MindeRenderElements<R>>, base: Pos, scale: Scale<f64>)
    where
        R: Renderer + ImportAll + ImportMem,
    {
        let mut borders = self.borders.borrow_mut();
        let mut rect = self.rect;
        rect.loc -= base;
        borders[0].append_elements(
            out,
            rect,
            scale,
            self.accent().map(|c| f32::from(c) / 255.),
            3,
        );
        borders[1].append_elements(out, rect, scale, INK.map(|c| f32::from(c) / 255.), 5);
    }
}

/// Place each new label once, before positioning the prompt or rendering
/// arrows. Dismissing an independent step must not move existing labels.
pub(crate) fn place_labels<'a>(
    output: Rect,
    scale: Scale<f64>,
    drawings: impl Iterator<Item = &'a Drawing> + Clone,
) {
    if drawings.clone().all(|d| d.placement.get().is_some()) {
        return;
    }
    let density = cursor_scale(scale).min(3);
    let mut occupied = Vec::new();
    for d in drawings.clone() {
        if d.point {
            // Buttons can share a border. Leave space for the arrowhead
            // so both arrows prefer the distinct outer corners.
            let margin = Pos::from((12, 12));
            occupied.push(Rect::from_extremities(
                d.rect.loc - margin,
                d.rect.loc + d.rect.size + margin,
            ));
        }
        if !d.point || d.placement.get().is_some() {
            let (label, place) = d.prepare(output, density);
            occupied.extend(place.areas(label.size));
        }
    }
    for d in drawings.filter(|d| d.placement.get().is_none()) {
        let size = d.caption(output, density).size;
        // Four corners and two anchor directions. Minimize the obscured
        // area on crowded outputs where not all marks can fit separately.
        let best = (0..8)
            .map(|variant| layout(d.rect, output, size, true, variant))
            .min_by_key(|candidate| {
                candidate
                    .areas(size)
                    .flat_map(|area| {
                        occupied
                            .iter()
                            .filter_map(move |other| area.intersection(*other))
                    })
                    .map(|r| i64::from(r.size.w) * i64::from(r.size.h))
                    .sum::<i64>()
            })
            .unwrap();
        occupied.extend(best.areas(size));
        d.placement.set(best).unwrap();
    }
}

/// Keep the usual centred prompt when possible. A point in the middle
/// of a window often sits directly behind it, so also try the margins.
pub(crate) fn message_position<'a>(
    output: Rect,
    size: (i32, i32),
    scale: Scale<f64>,
    drawings: impl Iterator<Item = &'a Drawing>,
) -> Pos {
    let x = (output.size.w - size.0) / 2;
    let free = output.size.h - size.1;
    let inset = 12.min(free / 2);
    let mut candidates = [free / 2, free - inset, inset].map(|y| (Pos::from((x, y)), 0));
    for drawing in drawings {
        let (label, positions) = drawing.prepare(output, cursor_scale(scale).min(3));
        let caption = Rect::new(positions.label, label.size.into());
        for (pos, cost) in &mut candidates {
            let area = Rect::new(output.loc + *pos, size.into());
            if area.overlaps(caption) {
                *cost += 1;
            }
            if let Some((at, ..)) = positions.arrow
                && (area.overlaps(Rect::new(at, (SIDE, SIDE).into()))
                    || area.overlaps(drawing.rect))
            {
                *cost += 1;
            }
        }
    }
    candidates
        .into_iter()
        .min_by_key(|(_, cost)| *cost)
        .unwrap()
        .0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adjacent_controls_keep_both_instructions_readable() {
        let output = Rect::new((0, 0).into(), (1280, 800).into());
        let scale = Scale::from(1.0);
        for (one, two, size, independent) in [
            ((560, 480), (668, 480), (24, 24), false),
            ((500, 300), (500, 340), (120, 32), true),
            ((452, 192), (452, 226), (103, 34), false),
        ] {
            let first = Drawing::new(
                Rect::new(one.into(), size.into()),
                "1   Click the first button to choose the group",
                true,
            );
            let second = Drawing::new(
                Rect::new(two.into(), size.into()),
                "2   Click the next button to confirm the group",
                true,
            );
            if independent {
                place_labels(output, scale, [&first].into_iter());
            }
            place_labels(output, scale, [&first, &second].into_iter());
            let areas = |d: &Drawing| {
                let (label, place) = d.prepare(output, 1);
                place.areas(label.size).collect::<Vec<_>>()
            };
            let a = areas(&first);
            let b = areas(&second);
            for area in a.iter().chain(&b) {
                assert!(output.contains_rect(*area));
                assert!(!area.overlaps(first.rect) && !area.overlaps(second.rect));
            }
            assert!(a.iter().all(|r| b.iter().all(|s| !r.overlaps(*s))));
            if one.1 + size.1 == two.1 {
                assert!(a[1].loc.y < one.1);
                assert!(b[1].loc.y >= two.1 + size.1);
            }
            place_labels(output, scale, [&second].into_iter());
            assert_eq!(b, areas(&second));
        }
    }

    #[test]
    fn prompt_avoids_a_central_point() {
        let output = Rect::new((-1250, 220).into(), (1250, 780).into());
        let target = Rect::new((-700, 610).into(), (3, 3).into());
        let drawing = Drawing::new(target, "First", true);
        let pos = message_position(output, (800, 50), Scale::from(1.5), [&drawing].into_iter());
        let prompt = Rect::new(output.loc + pos, (800, 50).into());
        assert!(output.contains_rect(prompt));
        assert!(!prompt.overlaps(target));
    }
    #[test]
    fn caption_and_arrow_stay_on_the_target_output() {
        let output = Rect::new((-1250, 220).into(), (1250, 780).into());
        for (x, y) in [(0, 0), (1210, 0), (0, 754), (1210, 754), (590, 375)] {
            let target = Rect::new(output.loc + Pos::from((x, y)), (40, 26).into());
            let layout = layout(target, output, (180, 48), true, 0);
            let caption = Rect::new(layout.label, (180, 48).into());
            let (top, xf, yf) = layout.arrow.unwrap();
            let tile = Rect::new(top, (SIDE, SIDE).into());
            assert!(output.contains_rect(tile) && output.contains_rect(caption));
            assert!(!target.overlaps(caption));
            let tip = top + Pos::from((if xf { 0 } else { SIDE }, if yf { 0 } else { SIDE }));
            assert_eq!(
                tip - target.loc,
                Pos::from((if xf { 40 } else { 0 }, if yf { 26 } else { 0 }))
            );
        }
    }

    #[test]
    fn outline_is_relative_to_the_scaled_render_target() {
        use smithay::backend::renderer::{element::Element, gles::GlesRenderer};
        let target = Rect::new((-1180, 248).into(), (200, 80).into());
        let drawing = Drawing::new(target, "Here", true);
        let mut elements: Vec<MindeRenderElements<GlesRenderer>> = Vec::new();
        let scale = Scale::from(1.5);
        drawing.append_outline(&mut elements, (-1250, 220).into(), scale);
        assert_eq!(elements.len(), 8);
        let top = elements[0].geometry(scale);
        assert_eq!(top.loc, (105, 42).into());
        assert_eq!(top.size.w, 300);
        assert_eq!(elements[3].geometry(scale).loc, (401, 47).into());
    }
    #[test]
    fn frames_leave_room_for_the_prompt_and_have_no_arrows() {
        let output = Rect::new((100, 50).into(), (600, 400).into());
        let positions = layout(output, output, (100, 60), false, 0);
        assert_eq!(positions.label, Pos::from((350, 118)));
        assert!(positions.arrow.is_none());
    }
}
