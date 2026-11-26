// SPDX-License-Identifier: MIT
//! Bounded capture scenes shared by clients with identical output parameters.
use super::*;
use smithay::backend::renderer::{Blit, ErasedContextId, TextureFilter};
use smithay::wayland::shm::{BufferData, with_buffer_contents};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Instant,
};

type Rect = Rectangle<i32, BufferCoords>;
type Error = Box<dyn std::error::Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    scene: u64,
    revision: u64,
}

/// Last successful image for an ext session or wlr manager. Failed requests
/// never advance it. A different scene/evicted history conservatively damages
/// the full buffer, including when a manager switches outputs or regions.
#[derive(Clone, Default)]
pub struct CaptureHistory(Arc<Mutex<Option<Stamp>>>);

#[derive(Clone, PartialEq)]
pub(super) struct Key {
    pub output: Output,
    pub geometry: CaptureGeometry,
    pub output_geo: Rectangle<i32, Logical>,
    pub origin: Point<i32, Logical>,
    pub size: Size<i32, Physical>,
    pub cursor: bool,
    pub context: ErasedContextId,
}

#[derive(Default)]
pub struct CaptureCache {
    scenes: VecDeque<Scene>,
    next_id: u64,
}

impl CaptureCache {
    pub(super) fn take(&mut self, key: Key, scale: Scale<f64>) -> Scene {
        if let Some(index) = self.scenes.iter().position(|scene| scene.key == key) {
            return self.scenes.remove(index).unwrap();
        }
        self.next_id += 1;
        Scene {
            tracker: OutputDamageTracker::new(key.size, scale, Transform::Normal),
            key,
            stamp: Stamp {
                scene: self.next_id,
                revision: 0,
            },
            damage: VecDeque::new(),
            buffer: None,
            pixels: Arc::default(),
            unread: None,
            borders: BorderBuffers::default(),
        }
    }

    pub(super) fn put(&mut self, scene: Scene) {
        self.scenes.push_back(scene);
        // At most four variants and 128 MiB of image storage. Retain one
        // scene even when a single large output exceeds that byte budget.
        while self.scenes.len() > 1
            && (self.scenes.len() > 4
                || self
                    .scenes
                    .iter()
                    .map(|s| s.key.size.w as usize * s.key.size.h as usize * 4 + s.pixels.len())
                    .sum::<usize>()
                    > 128 * 1024 * 1024)
        {
            self.scenes.pop_front();
        }
    }

    pub fn clear(&mut self, output: Option<&Output>) {
        self.scenes
            .retain(|scene| output.is_some_and(|o| o != &scene.key.output));
    }
}

pub(super) struct Scene {
    pub key: Key,
    pub borders: BorderBuffers,
    tracker: OutputDamageTracker,
    stamp: Stamp,
    damage: VecDeque<(u64, Rect)>,
    buffer: Option<GlesRenderbuffer>,
    pixels: Arc<Vec<u8>>,
    unread: Option<Rect>,
}

fn full(size: Size<i32, Physical>) -> Rect {
    Rectangle::from_size((size.w, size.h).into())
}

/// Clip client-supplied rectangles without overflowing their i32 extents.
pub(super) fn clipped(rect: Rect, size: Size<i32, Physical>) -> Option<Rect> {
    let x = i64::from(rect.loc.x).max(0);
    let y = i64::from(rect.loc.y).max(0);
    let right = (i64::from(rect.loc.x) + i64::from(rect.size.w)).min(i64::from(size.w));
    let bottom = (i64::from(rect.loc.y) + i64::from(rect.size.h)).min(i64::from(size.h));
    (right > x && bottom > y).then(|| {
        Rectangle::new(
            (x as i32, y as i32).into(),
            ((right - x) as i32, (bottom - y) as i32).into(),
        )
    })
}

impl Scene {
    pub fn changed_since(&self, history: Option<&CaptureHistory>) -> Vec<Rect> {
        let previous = history.and_then(|history| *history.0.lock().unwrap());
        let Some(previous) = previous.filter(|s| s.scene == self.stamp.scene) else {
            return vec![full(self.key.size)];
        };
        if previous.revision == self.stamp.revision {
            return Vec::new();
        }
        if self
            .damage
            .front()
            .is_none_or(|(revision, _)| previous.revision + 1 < *revision)
        {
            return vec![full(self.key.size)];
        }
        self.damage
            .iter()
            .filter(|(revision, _)| *revision > previous.revision)
            .map(|(_, rect)| *rect)
            .reduce(Rect::merge)
            .into_iter()
            .collect()
    }

    pub fn delivered(&self, history: Option<&CaptureHistory>) {
        if let Some(history) = history {
            *history.0.lock().unwrap() = Some(self.stamp);
        }
    }

    pub fn render<R>(
        &mut self,
        renderer: &mut R,
        elements: &[MindeRenderElements<R>],
        background: [f32; 4],
    ) -> Result<(), Error>
    where
        R: Renderer + ImportAll + ImportMem + Offscreen<GlesRenderbuffer>,
        R::TextureId: Send + Clone + 'static,
        R::Error: Send + Sync + 'static,
    {
        if self.buffer.is_none() {
            self.buffer = Some(renderer.create_buffer(Fourcc::Argb8888, full(self.key.size).size)?);
        }
        let mut framebuffer = renderer.bind(self.buffer.as_mut().unwrap())?;
        let start = Instant::now();
        let result =
            self.tracker
                .render_output(renderer, &mut framebuffer, 1, elements, background)?;
        let damaged = result
            .damage
            .and_then(|rects| rects.iter().copied().reduce(Rectangle::merge));
        result.sync.wait()?;
        if let Some(rect) = damaged {
            crate::timing::record(crate::timing::Probe::CaptureRender, start);
            let rect = Rect::new(
                (rect.loc.x, rect.loc.y).into(),
                (rect.size.w, rect.size.h).into(),
            );
            self.stamp.revision += 1;
            self.damage.push_back((self.stamp.revision, rect));
            while self.damage.len() > 16 {
                self.damage.pop_front();
            }
            // Keep the newest changes, including damage accumulated while
            // only DMA clients were reading the GPU image.
            self.unread = Some(self.unread.map_or(rect, |old| old.merge(rect)));
        }
        Ok(())
    }

    fn read_pixels<R>(&mut self, renderer: &mut R) -> Result<(), Error>
    where
        R: Renderer + ExportMem + Offscreen<GlesRenderbuffer>,
        R::Error: Send + Sync + 'static,
    {
        let region = if self.pixels.is_empty() {
            full(self.key.size)
        } else if let Some(region) = self.unread {
            region
        } else {
            return Ok(());
        };
        let _measurement = crate::timing::Measurement::start(crate::timing::Probe::CaptureReadback);
        let framebuffer = renderer.bind(self.buffer.as_mut().ok_or("capture not rendered")?)?;
        let mapping = renderer.copy_framebuffer(&framebuffer, region, Fourcc::Argb8888)?;
        drop(framebuffer);
        let pixels = renderer.map_texture(&mapping)?;
        update_pixels(&mut self.pixels, self.key.size, region, pixels)?;
        self.unread = None;
        Ok(())
    }

    pub fn copy<R>(
        &mut self,
        renderer: &mut R,
        buffer: &WlBuffer,
        repair: impl IntoIterator<Item = Rect>,
    ) -> FillOutcome
    where
        R: Renderer + ExportMem + Offscreen<GlesRenderbuffer> + Bind<Dmabuf> + Blit,
        R::Error: Send + Sync + 'static,
    {
        use smithay::backend::allocator::Buffer;
        let region = repair
            .into_iter()
            .filter_map(|r| clipped(r, self.key.size))
            .reduce(Rect::merge);
        let result = if let Ok(dma) = smithay::wayland::dmabuf::get_dmabuf(buffer) {
            if dma.size() != full(self.key.size).size {
                return FillOutcome::UnsupportedBuffer;
            }
            self.copy_dma(renderer, &mut dma.clone(), region)
        } else {
            // Read immutable buffer metadata once, outside the GPU readback.
            // Only the destination write below needs to map the pool again.
            let Ok(data) = with_buffer_contents(buffer, |_, _, data| data) else {
                return FillOutcome::UnsupportedBuffer;
            };
            if data.width != self.key.size.w || data.height != self.key.size.h {
                return FillOutcome::UnsupportedBuffer;
            }
            self.copy_shm(renderer, buffer, data, region)
        };
        match result {
            Ok(()) => FillOutcome::Ok(Vec::new()),
            Err(err) => {
                tracing::warn!(%err, "screencopy: copy failed");
                FillOutcome::RenderFailed
            }
        }
    }

    fn copy_dma<R>(
        &mut self,
        renderer: &mut R,
        dma: &mut Dmabuf,
        region: Option<Rect>,
    ) -> Result<(), Error>
    where
        R: Renderer + Offscreen<GlesRenderbuffer> + Bind<Dmabuf> + Blit,
        R::Error: Send + Sync + 'static,
    {
        let Some(region) = region else {
            return Ok(());
        };
        let source = renderer.bind(self.buffer.as_mut().ok_or("capture not rendered")?)?;
        let mut target = renderer.bind(dma)?;
        let rect = Rectangle::new(
            (region.loc.x, region.loc.y).into(),
            (region.size.w, region.size.h).into(),
        );
        renderer
            .blit(&source, &mut target, rect, rect, TextureFilter::Nearest)?
            .wait()?;
        Ok(())
    }

    fn copy_shm<R>(
        &mut self,
        renderer: &mut R,
        buffer: &WlBuffer,
        data: BufferData,
        region: Option<Rect>,
    ) -> Result<(), Error>
    where
        R: Renderer + ExportMem + Offscreen<GlesRenderbuffer>,
        R::Error: Send + Sync + 'static,
    {
        if !matches!(
            shm_format_to_fourcc(data.format),
            Some(Fourcc::Argb8888 | Fourcc::Xrgb8888)
        ) {
            return Err("unsupported capture format".into());
        }
        let Some(region) = region else {
            return Ok(());
        };
        self.read_pixels(renderer)?;
        with_buffer_contents_mut(buffer, |ptr, len, _| {
            copy_shm_region(&self.pixels, data, region, len, |offset, bytes| {
                // Safety: the entire destination region was checked against
                // this mapping. Never create a reference to client memory.
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.add(offset), bytes.len());
                }
            })
        })??;
        Ok(())
    }

    pub fn snapshot_bgra<R>(&mut self, renderer: &mut R) -> Result<Arc<Vec<u8>>, Error>
    where
        R: Renderer + ExportMem + Offscreen<GlesRenderbuffer>,
        R::Error: Send + Sync + 'static,
    {
        self.read_pixels(renderer)?;
        Ok(Arc::clone(&self.pixels))
    }
}

/// A worker retains a cheap, immutable snapshot. Only a later *partial* read
/// of a still-shared revision needs to copy existing pixels before patching.
fn update_pixels(
    pixels: &mut Arc<Vec<u8>>,
    size: Size<i32, Physical>,
    region: Rect,
    mapped: &[u8],
) -> Result<(), Error> {
    let width = (region.size.w as usize)
        .checked_mul(4)
        .ok_or("capture row overflow")?;
    let len = width
        .checked_mul(region.size.h as usize)
        .ok_or("capture size overflow")?;
    let mapped = mapped.get(..len).ok_or("short capture readback")?;
    if region == full(size) {
        if let Some(buffer) = Arc::get_mut(pixels) {
            buffer.clear();
            buffer.extend_from_slice(mapped);
        } else {
            *pixels = Arc::new(mapped.to_vec());
        }
    } else {
        // Partial reads are possible only after a successful full read.
        let stride = size.w as usize * 4;
        let offset = region.loc.y as usize * stride + region.loc.x as usize * 4;
        let target = &mut Arc::make_mut(pixels)[offset..];
        for (dst, src) in target.chunks_mut(stride).zip(mapped.chunks_exact(width)) {
            dst[..width].copy_from_slice(src);
        }
    }
    Ok(())
}

fn copy_shm_region(
    pixels: &[u8],
    data: BufferData,
    region: Rect,
    pool_len: usize,
    mut write: impl FnMut(usize, &[u8]),
) -> Result<(), Error> {
    // Dimensions and region were validated against the scene before readback.
    let stride = (data.width as usize)
        .checked_mul(4)
        .ok_or("capture stride overflow")?;
    let dst_stride = usize::try_from(data.stride)?;
    if dst_stride < stride || data.offset < 0 {
        return Err("invalid capture stride".into());
    }
    let x = region.loc.x as usize * 4;
    let y = region.loc.y as usize;
    let width = region.size.w as usize * 4;
    let rows = region.size.h as usize;
    let start = |stride: usize, offset: usize, limit: usize| -> Option<usize> {
        let first = offset.checked_add(y.checked_mul(stride)?)?.checked_add(x)?;
        let end = first
            .checked_add((rows - 1).checked_mul(stride)?)?
            .checked_add(width)?;
        (end <= limit).then_some(first)
    };
    let from = start(stride, 0, pixels.len()).ok_or("short capture readback")?;
    let to = start(dst_stride, data.offset as usize, pool_len).ok_or("short capture buffer")?;
    if width == stride && width == dst_stride {
        write(to, &pixels[from..from + width * rows]);
    } else {
        for row in 0..rows {
            let row_start = from + row * stride;
            write(to + row * dst_stride, &pixels[row_start..row_start + width]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn client_damage_extents_cannot_overflow_or_escape_the_buffer() {
        let size = (640, 480).into();
        assert_eq!(
            clipped(
                Rect::new((630, 470).into(), (i32::MAX, i32::MAX).into()),
                size
            ),
            Some(Rect::new((630, 470).into(), (10, 10).into()))
        );
        assert_eq!(
            clipped(Rect::new((i32::MAX, 0).into(), (i32::MAX, 10).into()), size),
            None
        );
        assert_eq!(
            clipped(Rect::new((-10, -10).into(), (20, 20).into()), size),
            Some(Rect::from_size((10, 10).into()))
        );
        assert_eq!(
            clipped(Rect::new((0, 0).into(), (0, 480).into()), size),
            None
        );
    }

    use smithay::reexports::wayland_server::protocol::wl_shm;
    use std::hint::black_box;

    fn buffer_data(w: i32, h: i32, padding: i32) -> BufferData {
        BufferData {
            width: w,
            height: h,
            stride: w * 4 + padding,
            offset: 23,
            format: wl_shm::Format::Argb8888,
        }
    }

    fn previous_shm_copy(
        pixels: &[u8],
        data: BufferData,
        region: Rect,
        len: usize,
        mut write: impl FnMut(usize, &[u8]),
    ) -> Result<(), Error> {
        let stride = data.width as usize * 4;
        if data.stride < data.width * 4 || data.offset < 0 {
            return Err("invalid capture stride".into());
        }
        let width = region.size.w as usize * 4;
        for row in region.loc.y as usize..(region.loc.y + region.size.h) as usize {
            let from = row * stride + region.loc.x as usize * 4;
            let to = data.offset as usize + row * data.stride as usize + region.loc.x as usize * 4;
            if to.checked_add(width).is_none_or(|end| end > len) {
                return Err("short capture buffer".into());
            }
            write(to, &pixels[from..from + width]);
        }
        Ok(())
    }

    #[test]
    fn shm_copies_preserve_guards_padding_and_unrepaired_pixels() {
        let size = (17, 8).into();
        let src: Vec<_> = (0..17 * 8 * 4).map(|x| x as u8).collect();
        for pad in [0, 7] {
            let data = buffer_data(17, 8, pad);
            for rect in [
                full(size),
                Rect::new((0, 3).into(), (17, 2).into()),
                Rect::new((3, 2).into(), (9, 6).into()),
            ] {
                let mut expected = vec![0xfe; (data.offset + data.stride * 8 + 23) as usize];
                let mut actual = expected.clone();
                previous_shm_copy(&src, data, rect, expected.len(), |to, bytes| {
                    expected[to..to + bytes.len()].copy_from_slice(bytes)
                })
                .unwrap();
                let mut copies = 0;
                copy_shm_region(&src, data, rect, actual.len(), |to, bytes| {
                    copies += 1;
                    actual[to..to + bytes.len()].copy_from_slice(bytes);
                })
                .unwrap();
                assert_eq!(actual, expected);
                assert_eq!(
                    copies,
                    if pad == 0 && rect.size.w == 17 {
                        1
                    } else {
                        rect.size.h
                    }
                );
            }
            // Refuse a truncated final row before the first write.
            assert!(
                copy_shm_region(&src, data, full(size), 24, |_, _| panic!(
                    "out-of-bounds copy"
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn shared_pixels_survive_partial_full_and_failed_readback() {
        let size = (3, 2).into();
        let initial: Vec<_> = (0..24).collect();
        let mut cache = Arc::default();
        update_pixels(&mut cache, size, full(size), &initial).unwrap();
        let snapshot = Arc::clone(&cache);
        let second = Arc::clone(&cache);
        assert!(Arc::ptr_eq(&snapshot, &second));
        let rect = Rect::new((1, 0).into(), (1, 2).into());
        assert!(update_pixels(&mut cache, size, rect, &[0; 7]).is_err());
        assert!(Arc::ptr_eq(&snapshot, &cache));
        update_pixels(&mut cache, size, rect, &[99; 8]).unwrap();
        assert_eq!(&*snapshot, &initial);
        let mut patched = initial.clone();
        patched[4..8].fill(99);
        patched[16..20].fill(99);
        assert_eq!(*cache, patched);
        let partial = Arc::clone(&cache);
        update_pixels(&mut cache, size, full(size), &[7; 24]).unwrap();
        assert_eq!(*partial, patched);
        assert_eq!(*cache, [7; 24]);
        assert_eq!(*second, initial);
    }

    #[test]
    #[ignore = "GPU-free SHM delivery benchmark"]
    fn benchmark_shm_copy() {
        for (w, h) in [(1920, 1080), (3840, 2160)] {
            let size = (w, h).into();
            let src = vec![0x5a; (w * h * 4) as usize];
            for pad in [0, 64] {
                let data = buffer_data(w, h, pad);
                let mut pool = vec![0xff; (data.offset + data.stride * h) as usize];
                let len = pool.len();
                let mut times = [Vec::new(), Vec::new()];
                let mut counts = [0, 0];
                for round in 0..10 {
                    for path in [round % 2, 1 - round % 2] {
                        let start = Instant::now();
                        for _ in 0..4 {
                            let mut copies = 0;
                            let write = |to: usize, bytes: &[u8]| {
                                pool[to..to + bytes.len()].copy_from_slice(bytes);
                                copies += 1;
                            };
                            if path == 0 {
                                previous_shm_copy(black_box(&src), data, full(size), len, write)
                                    .unwrap();
                            } else {
                                copy_shm_region(black_box(&src), data, full(size), len, write)
                                    .unwrap();
                            }
                            black_box(&pool);
                            counts[path] = copies;
                        }
                        let elapsed = start.elapsed().as_nanos() / 4;
                        if round >= 2 {
                            times[path].push(elapsed);
                        }
                    }
                }
                times.iter_mut().for_each(|t| t.sort_unstable());
                eprintln!(
                    "SHM {w}x{h} padding={pad} bytes={} copy calls {}->{} median ns {}->{}",
                    src.len(),
                    counts[0],
                    counts[1],
                    (times[0][3] + times[0][4]) / 2,
                    (times[1][3] + times[1][4]) / 2
                );
            }
        }
    }
}
