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
    pub content: Option<ContentKey>,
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
    sequence: u64,
}

impl CaptureCache {
    pub(super) fn take(&mut self, key: Key, scale: Scale<f64>) -> Scene {
        self.sequence += 1;
        if let Some(index) = self.scenes.iter().position(|scene| scene.key == key) {
            let mut scene = self.scenes.remove(index).unwrap();
            scene.last_use = self.sequence;
            return scene;
        }
        Scene {
            tracker: OutputDamageTracker::new(key.size, scale, Transform::Normal),
            key,
            stamp: Stamp {
                scene: self.sequence,
                revision: 0,
            },
            damage: VecDeque::new(),
            buffer: None,
            cpu: CpuPixels::default(),
            last_use: self.sequence,
            borders: BorderBuffers::default(),
        }
    }

    pub(super) fn put(&mut self, scene: Scene) {
        self.put_with_budget(scene, 128 * 1024 * 1024);
    }

    fn put_with_budget(&mut self, scene: Scene, budget: u64) {
        // Avoid discarding the CPU image just used by an active SHM recorder:
        // doing so would turn its next tiny update into a full readback.
        let hot_cpu = if scene.cpu.last_use == scene.last_use {
            scene.cpu.pixels.capacity() as u64
        } else {
            0
        };
        self.scenes.push_back(scene);
        if self.scenes.len() > 4 {
            self.scenes.pop_front();
        }
        if self.scenes.len() == 1 {
            return;
        }
        let gpu_bytes = |s: &Scene| area(full(s.key.size)) * 4;
        let (mut gpu, mut cpu) = self.scenes.iter().fold((0, 0), |(gpu, cpu), s| {
            (gpu + gpu_bytes(s), cpu + s.cpu.pixels.capacity() as u64)
        });
        // Remove only those targets that cannot fit alongside the hot CPU
        // image, even if all cold pixels were freed. Retain the existing
        // single-scene exception for oversized outputs.
        while gpu + hot_cpu > budget {
            let oldest = self.scenes.pop_front().unwrap();
            gpu -= gpu_bytes(&oldest);
            cpu -= oldest.cpu.pixels.capacity() as u64;
            if self.scenes.len() == 1 {
                return;
            }
        }
        let mut bytes = gpu + cpu;
        while bytes > budget {
            // A frequently captured DMA image can still have cold CPU pixels.
            let Some(cold) = self
                .scenes
                .iter_mut()
                .filter(|s| !s.cpu.pixels.is_empty())
                .min_by_key(|s| s.cpu.last_use)
            else {
                break;
            };
            bytes -= cold.cpu.pixels.capacity() as u64;
            cold.cpu = CpuPixels::default();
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
    damage: VecDeque<(u64, Damage)>,
    buffer: Option<GlesRenderbuffer>,
    cpu: CpuPixels,
    last_use: u64,
}

/// Submit one operation per region and wait once, on the last handle. If a
/// submission fails, the last successful handle is still waited on so no
/// earlier work is left in flight, and the submission error is returned.
fn submit_then_wait_last<S>(
    regions: &[Rect],
    mut submit: impl FnMut(&Rect) -> Result<S, Error>,
    mut wait: impl FnMut(S) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut last = None;
    for region in regions {
        match submit(region) {
            Ok(sync) => last = Some(sync),
            Err(err) => {
                if let Some(sync) = last {
                    let _ = wait(sync);
                }
                return Err(err);
            }
        }
    }
    last.map_or(Ok(()), wait)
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

fn area(rect: Rect) -> u64 {
    rect.size.w as u64 * rect.size.h as u64
}

/// A small collection of disjoint, clipped transfer rectangles.
#[derive(Default)]
struct Damage {
    rects: Vec<Rect>,
}

impl Damage {
    fn new(size: Size<i32, Physical>, rects: impl IntoIterator<Item = Rect>) -> Self {
        let mut damage = Self::default();
        damage.extend(size, rects);
        damage
    }

    fn extend(&mut self, size: Size<i32, Physical>, rects: impl IntoIterator<Item = Rect>) {
        const MAX_RECTS: usize = 8;
        // Allow up to one extra 256-byte transfer to save a mapping/blit.
        const MERGE_OVERHEAD_PIXELS: u64 = 64;
        let whole = full(size);
        let whole_area = area(whole);
        for mut rect in rects.into_iter().filter_map(|r| clipped(r, size)) {
            if self.rects.as_slice() == [whole] {
                break;
            }
            let mut index = 0;
            while index < self.rects.len() {
                let other = self.rects[index];
                let merged = rect.merge(other);
                if rect.overlaps(other)
                    || area(merged) <= area(rect) + area(other) + MERGE_OVERHEAD_PIXELS
                {
                    self.rects.swap_remove(index);
                    rect = merged;
                    // The larger bounding box may now overlap an earlier rect.
                    index = 0;
                } else {
                    index += 1;
                }
            }
            if self.rects.len() == MAX_RECTS {
                rect = self.rects.drain(..).fold(rect, Rect::merge);
            }
            self.rects.push(rect);
            // Trade at most 1/8 of the image for a single contiguous transfer.
            if self.rects.len() > 1
                && self.rects.iter().copied().map(area).sum::<u64>() >= whole_area - whole_area / 8
            {
                self.rects.clear();
                self.rects.push(whole);
                break;
            }
        }
    }
}

/// CPU backing is optional. On its first SHM use (also after eviction), a
/// single full transfer initializes every byte. Failed batches remain pending.
#[derive(Default)]
struct CpuPixels {
    pixels: Arc<Vec<u8>>,
    unread: Damage,
    last_use: u64,
}

impl CpuPixels {
    fn refresh(
        &mut self,
        size: Size<i32, Physical>,
        sequence: u64,
        read: impl FnOnce(&mut Arc<Vec<u8>>, &[Rect]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let whole = full(size);
        let regions = if self.pixels.is_empty() {
            std::slice::from_ref(&whole)
        } else {
            &self.unread.rects
        };
        if !regions.is_empty() {
            read(&mut self.pixels, regions)?;
            self.unread.rects.clear();
        }
        self.last_use = sequence;
        Ok(())
    }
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
        Damage::new(
            self.key.size,
            self.damage
                .iter()
                .filter(|(revision, _)| *revision > previous.revision)
                .flat_map(|(_, damage)| damage.rects.iter().copied()),
        )
        .rects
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
        result.sync.wait()?;
        drop(framebuffer);
        if let Some(rects) = result.damage {
            let damage = Damage::new(
                self.key.size,
                rects.iter().map(|rect| {
                    Rect::new(
                        (rect.loc.x, rect.loc.y).into(),
                        (rect.size.w, rect.size.h).into(),
                    )
                }),
            );
            if !damage.rects.is_empty() {
                crate::timing::record(crate::timing::Probe::CaptureRender, start);
                self.record_damage(damage);
            }
        }
        Ok(())
    }

    fn record_damage(&mut self, damage: Damage) {
        // An absent CPU image always gets a full read on its next use.
        if !self.cpu.pixels.is_empty() {
            self.cpu
                .unread
                .extend(self.key.size, damage.rects.iter().copied());
        }
        self.stamp.revision += 1;
        self.damage.push_back((self.stamp.revision, damage));
        if self.damage.len() > 16 {
            self.damage.pop_front();
        }
    }

    fn read_pixels<R>(&mut self, renderer: &mut R) -> Result<(), Error>
    where
        R: Renderer + ExportMem + Offscreen<GlesRenderbuffer>,
        R::Error: Send + Sync + 'static,
    {
        let size = self.key.size;
        self.cpu.refresh(size, self.last_use, |pixels, regions| {
            let _measurement =
                crate::timing::Measurement::start(crate::timing::Probe::CaptureReadback);
            let framebuffer = renderer.bind(self.buffer.as_mut().ok_or("capture not rendered")?)?;
            for &region in regions {
                let mapping = renderer.copy_framebuffer(&framebuffer, region, Fourcc::Argb8888)?;
                let mapped = renderer.map_texture(&mapping)?;
                update_pixels(pixels, size, region, mapped)?;
                let n = area(region) * 4;
                tracing::trace!(target: "minde::capture_transfer", "read {n} bytes");
            }
            Ok(())
        })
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
        let repair = Damage::new(self.key.size, repair);
        let result = if let Ok(dma) = smithay::wayland::dmabuf::get_dmabuf(buffer) {
            if dma.size() != full(self.key.size).size {
                return FillOutcome::UnsupportedBuffer;
            }
            self.copy_dma(renderer, &mut dma.clone(), &repair.rects)
                .inspect(|_| {
                    if !repair.rects.is_empty() {
                        tracing::trace!(target: "minde::capture_transfer", size = ?self.key.size,
                        format = ?dma.format(), "DMA-BUF blit");
                    }
                })
        } else {
            // Read immutable buffer metadata once, outside the GPU readback.
            // Only the destination write below needs to map the pool again.
            let Ok(data) = with_buffer_contents(buffer, |_, _, data| data) else {
                return FillOutcome::UnsupportedBuffer;
            };
            if data.width != self.key.size.w || data.height != self.key.size.h {
                return FillOutcome::UnsupportedBuffer;
            }
            self.copy_shm(renderer, buffer, data, &repair.rects)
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
        regions: &[Rect],
    ) -> Result<(), Error>
    where
        R: Renderer + Offscreen<GlesRenderbuffer> + Bind<Dmabuf> + Blit,
        R::Error: Send + Sync + 'static,
    {
        if regions.is_empty() {
            return Ok(());
        }
        let source = renderer.bind(self.buffer.as_mut().ok_or("capture not rendered")?)?;
        let mut target = renderer.bind(dma)?;
        // All blits run on the renderer's single ordered GL context and a
        // fence created after the last command only signals once every
        // earlier command finished, so only the final fence is waited on.
        submit_then_wait_last(
            regions,
            |region| {
                let rect = Rectangle::new(
                    (region.loc.x, region.loc.y).into(),
                    (region.size.w, region.size.h).into(),
                );
                Ok(renderer.blit(&source, &mut target, rect, rect, TextureFilter::Nearest)?)
            },
            |sync| Ok(sync.wait()?),
        )
    }

    fn copy_shm<R>(
        &mut self,
        renderer: &mut R,
        buffer: &WlBuffer,
        data: BufferData,
        regions: &[Rect],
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
        if regions.is_empty() {
            return Ok(());
        }
        self.read_pixels(renderer)?;
        with_buffer_contents_mut(buffer, |ptr, len, _| {
            for &region in regions {
                copy_shm_region(&self.cpu.pixels, data, region, len, |offset, bytes| {
                    // Safety: this region was checked against this mapping.
                    // Never create a reference to client memory.
                    unsafe {
                        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.add(offset), bytes.len());
                    }
                })?;
                let n = area(region) * 4;
                tracing::trace!(target: "minde::capture_transfer", "write {n} bytes");
            }
            Ok::<_, Error>(())
        })??;
        Ok(())
    }

    pub fn snapshot_bgra<R>(&mut self, renderer: &mut R) -> Result<Arc<Vec<u8>>, Error>
    where
        R: Renderer + ExportMem + Offscreen<GlesRenderbuffer>,
        R::Error: Send + Sync + 'static,
    {
        self.read_pixels(renderer)?;
        Ok(Arc::clone(&self.cpu.pixels))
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
    fn dma_blits_wait_once_per_destination() {
        let rects: Vec<Rect> = (0..4)
            .map(|i| Rect::new((i * 8, 0).into(), (8, 8).into()))
            .collect();
        let (mut submitted, mut waits) = (0, 0);
        submit_then_wait_last(
            &rects,
            |_| {
                submitted += 1;
                Ok(submitted)
            },
            |last| {
                waits += 1;
                assert_eq!(last, 4);
                Ok(())
            },
        )
        .unwrap();
        // Legacy: one wait per region (4); now one.
        assert_eq!((submitted, waits), (4, 1));

        let (mut n, mut waited) = (0, Vec::new());
        let err = submit_then_wait_last(
            &rects,
            |_| {
                n += 1;
                if n == 3 { Err("blit".into()) } else { Ok(n) }
            },
            |s| {
                waited.push(s);
                Ok(())
            },
        );
        assert!(err.is_err());
        assert_eq!(waited, [2]);
        assert!(submit_then_wait_last(&[], |_| Ok(0), |_| panic!()).is_ok());
    }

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

    fn key(w: i32, h: i32) -> Key {
        use smithay::{
            backend::renderer::{ContextId, gles::GlesTexture},
            output::{PhysicalProperties, Subpixel},
        };
        let output = Output::new(
            "capture-test".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        );
        Key {
            content: None,
            geometry: capture_geometry(&output),
            output,
            output_geo: Rectangle::from_size((w, h).into()),
            origin: (0, 0).into(),
            size: (w, h).into(),
            cursor: false,
            context: ContextId::<GlesTexture>::new().erased(),
        }
    }

    #[test]
    fn bounded_transfers_merge_nearby_regions_and_cover_the_original_damage() {
        let size = (400, 400).into();
        let tile = |x| Rect::new((x, 0).into(), (8, 8).into());
        let damage = Damage::new(size, [tile(0), tile(18), tile(12)]);
        assert_eq!(damage.rects, [Rect::from_size((26, 8).into())]);
        let tiles = (0..9).map(|i| tile(i * 40));
        let damage = Damage::new(size, tiles.clone());
        assert_eq!(damage.rects, [tiles.reduce(Rect::merge).unwrap()]);
        let damage = Damage::new(
            size,
            [
                Rect::from_size((400, 175).into()),
                Rect::new((0, 225).into(), (400, 175).into()),
            ],
        );
        assert_eq!(damage.rects, [full(size)]);
    }

    #[test]
    fn cold_cpu_images_can_be_lost_without_losing_revisions() {
        let key = key(40, 30);
        let size = key.size;
        let bytes = area(full(size)) as usize * 4;
        // Three targets and exactly one CPU image fit in this budget.
        let budget = 4 * bytes as u64;
        let mut cache = CaptureCache::default();
        let history = CaptureHistory::default();
        let mut keys = [key.clone(), key.clone(), key];
        keys[1].cursor = true;
        keys[2].origin.x = 1;
        for k in &keys[..2] {
            let mut scene = cache.take(k.clone(), 1.0.into());
            scene.cpu.pixels = Arc::new(vec![0x55; bytes]);
            scene.cpu.last_use = scene.last_use;
            scene.record_damage(Damage::new(size, [full(size)]));
            scene.cpu.unread.rects.clear();
            scene.delivered(Some(&history));
            cache.put_with_budget(scene, budget);
        }
        // DMA-only frames use the first key again, without reheating CPU pixels.
        let mut older = cache.take(keys[0].clone(), 1.0.into());
        older.delivered(Some(&history));
        let a = Rect::from_size((2, 2).into());
        let b = Rect::new((38, 28).into(), (2, 2).into());
        for tile in [a, b] {
            older.record_damage(Damage::new(size, [tile]));
        }
        assert_eq!(older.cpu.unread.rects, [a, b]);
        cache.put_with_budget(older, budget);
        let third = cache.take(keys[2].clone(), 1.0.into());
        cache.put_with_budget(third, budget);

        let mut old = cache.take(keys[0].clone(), 1.0.into());
        assert!(old.cpu.pixels.is_empty());
        old.cpu
            .refresh(size, old.last_use, |pixels, regions| {
                assert_eq!(regions, [full(size)]);
                update_pixels(pixels, size, regions[0], &vec![0x77; bytes])
            })
            .unwrap();
        assert_eq!(*old.cpu.pixels, vec![0x77; bytes]);
        assert_eq!(old.changed_since(Some(&history)), [a, b]);
        assert_eq!(old.changed_since(None), [full(size)]);
        let warm = cache.take(keys[1].clone(), 1.0.into());
        assert_eq!(warm.cpu.pixels.len(), bytes);
        assert_eq!(cache.scenes.len(), 1);
    }

    #[test]
    fn active_shm_pixels_survive_pressure_from_dormant_targets() {
        let key = key(40, 30);
        let size = key.size;
        let bytes = (area(full(size)) * 4) as usize;
        let budget = 4 * bytes as u64;
        let mut cache = CaptureCache::default();
        for x in 1..=3 {
            let mut dma_key = key.clone();
            dma_key.origin.x = x;
            let scene = cache.take(dma_key, 1.0.into());
            cache.put_with_budget(scene, budget);
        }
        let mut shm = cache.take(key.clone(), 1.0.into());
        shm.cpu
            .refresh(size, shm.last_use, |pixels, _| {
                *pixels = Arc::new(vec![0; bytes]);
                Ok(())
            })
            .unwrap();
        cache.put_with_budget(shm, budget);
        assert_eq!(cache.scenes.len(), 3);
        let mut shm = cache.take(key, 1.0.into());
        shm.cpu
            .refresh(size, shm.last_use, |_, _| {
                panic!("hot recorder forced full read")
            })
            .unwrap();
    }

    #[test]
    fn partial_read_failure_retries_all_unread_regions() {
        let size = (100, 100).into();
        let a = Rect::from_size((4, 4).into());
        let b = Rect::new((96, 96).into(), (4, 4).into());
        let mut cpu = CpuPixels {
            pixels: Arc::new(vec![0; 100 * 100 * 4]),
            unread: Damage::new(size, [a, b]),
            last_use: 1,
        };
        let result = cpu.refresh(size, 2, |pixels, regions| {
            update_pixels(pixels, size, regions[0], &[1; 64])?;
            Err("failed second mapping".into())
        });
        assert!(result.is_err());
        assert_eq!(cpu.last_use, 1);
        cpu.refresh(size, 3, |pixels, regions| {
            assert_eq!(regions, [a, b]);
            for &rect in regions {
                update_pixels(pixels, size, rect, &[2; 64])?;
            }
            Ok(())
        })
        .unwrap();
        assert!(cpu.unread.rects.is_empty());
        cpu.refresh(size, 4, |_, _| panic!("read clean image again"))
            .unwrap();
        assert_eq!(cpu.last_use, 4);
    }

    #[test]
    #[ignore = "GPU-free interleaved sparse capture benchmark"]
    fn benchmark_sparse_capture() {
        let size = (3840, 2160).into();
        let whole = full(size);
        let tiles = [
            Rect::from_size((16, 12).into()),
            Rect::new((3824, 2148).into(), (16, 12).into()),
        ];
        let repair = Rect::new((1900, 1000).into(), (7, 5).into());
        let len = area(whole) as usize * 4;
        let data = BufferData {
            offset: 0,
            ..buffer_data(size.w, size.h, 0)
        };
        let mut source = vec![0x44; len];
        for (index, tile) in tiles.iter().enumerate() {
            for y in tile.loc.y..tile.loc.y + tile.size.h {
                let from = ((y * size.w + tile.loc.x) * 4) as usize;
                source[from..from + 16 * 4].fill(index as u8);
            }
        }
        let small_maps: [Vec<u8>; 2] = std::array::from_fn(|i| vec![i as u8; 16 * 12 * 4]);
        let mut cpu = Arc::new(vec![0x44; len]);
        let mut clients = [vec![0x44; len], vec![0x44; len]];
        let mut times = [Vec::new(), Vec::new()];
        let mut counts = [(0, 0, 0, 0); 2];
        for round in 0..10 {
            for path in [round % 2, 1 - round % 2] {
                // Poison each changed tile and the first client's distant repair.
                for buffer in clients
                    .iter_mut()
                    .chain(std::iter::once(Arc::make_mut(&mut cpu)))
                {
                    for tile in tiles {
                        for y in tile.loc.y..tile.loc.y + tile.size.h {
                            let start = ((y * size.w + tile.loc.x) * 4) as usize;
                            buffer[start..start + 16 * 4].fill(0xff);
                        }
                    }
                }
                for y in repair.loc.y..repair.loc.y + repair.size.h {
                    let start = ((y * size.w + repair.loc.x) * 4) as usize;
                    clients[0][start..start + 7 * 4].fill(0xee);
                }
                let group = |rects: &[Rect]| {
                    if path == 0 {
                        vec![rects.iter().copied().reduce(Rect::merge).unwrap()]
                    } else {
                        Damage::new(size, rects.iter().copied()).rects
                    }
                };
                let start = Instant::now();
                let reads = group(&tiles);
                let mut read_bytes = 0;
                for (i, &rect) in reads.iter().enumerate() {
                    let mapped = if rect == whole {
                        &source
                    } else {
                        &small_maps[i]
                    };
                    update_pixels(&mut cpu, size, rect, black_box(mapped)).unwrap();
                    read_bytes += mapped.len();
                }
                let mut writes = 0;
                let mut written = 0;
                for (i, client) in clients.iter_mut().enumerate() {
                    let mut repair_regions = reads.clone();
                    if i == 0 {
                        repair_regions.push(repair);
                    }
                    for rect in group(&repair_regions) {
                        writes += 1;
                        copy_shm_region(&cpu, data, rect, len, |to, bytes| {
                            client[to..to + bytes.len()].copy_from_slice(bytes);
                            written += bytes.len();
                        })
                        .unwrap();
                    }
                }
                let elapsed = start.elapsed().as_nanos();
                assert_eq!(*cpu, source);
                assert!(clients.iter().all(|c| *c == source));
                counts[path] = (reads.len(), read_bytes, writes, written);
                if round >= 2 {
                    times[path].push(elapsed);
                }
            }
        }
        assert_eq!(counts, [(1, len, 2, 2 * len), (2, 1536, 5, 3212)]);
        times.iter_mut().for_each(|t| t.sort_unstable());
        let median = |path: usize| (times[path][3] + times[path][4]) / 2;
        eprintln!(
            "4K opposite corners, 2 clients, one 7x5 repair: (reads, bytes, writes, bytes) {:?} -> {:?}, CPU median ns {} -> {}",
            counts[0],
            counts[1],
            median(0),
            median(1)
        );
    }

    #[test]
    #[ignore = "GPU-free capture cache pressure replay"]
    fn benchmark_capture_cache_pressure() {
        let first = key(3840, 2160);
        let mut keys = [first.clone(), first.clone(), first];
        keys[1].cursor = true;
        keys[2].origin.x = 1;
        let size = keys[0].size;
        let bytes = (area(full(size)) * 4) as usize;
        let mut last = [(0, 0); 2];
        for round in 0..4 {
            for path in [round % 2, 1 - round % 2] {
                let mut cache = CaptureCache::default();
                let mut targets = 0;
                let mut read_bytes = 0;
                for frame in 0..12 {
                    let k = &keys[frame % 3];
                    let mut scene = cache.take(k.clone(), 1.0.into());
                    let warm = frame >= 3;
                    if scene.stamp.revision == 0 {
                        targets += usize::from(warm);
                        scene.record_damage(Damage::new(size, [full(size)]));
                    }
                    scene
                        .cpu
                        .refresh(size, scene.last_use, |pixels, regions| {
                            assert_eq!(regions, [full(size)]);
                            *pixels = Arc::new(vec![0; bytes]);
                            if warm {
                                read_bytes += bytes;
                            }
                            Ok(())
                        })
                        .unwrap();
                    if path == 0 {
                        cache.scenes.push_back(scene);
                        while cache.scenes.len() > 1
                            && cache
                                .scenes
                                .iter()
                                .map(|s| bytes + s.cpu.pixels.len())
                                .sum::<usize>()
                                > 128 * 1024 * 1024
                        {
                            cache.scenes.pop_front();
                        }
                    } else {
                        cache.put(scene);
                    }
                }
                last[path] = (targets, read_bytes);
            }
        }
        assert_eq!(last, [(9, bytes * 9), (0, bytes * 9)]);
        eprintln!(
            "3 alternating 4K SHM keys, 9 steady-state requests: (target misses, CPU readback bytes) {:?} -> {:?}",
            last[0], last[1]
        );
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
