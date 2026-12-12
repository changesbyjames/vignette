//! Small macOS browser updates. Never retain CEF's IOSurface after a paint callback.
use std::ptr;

use cef::sys::cef_color_type_t;
use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};

pub(super) struct Previous {
    pub texture: wgpu::Texture,
    pub counter: u64,
}

impl Previous {
    /// Fall back to the normal full Metal copy unless this is a small, contiguous update.
    ///
    /// # Safety
    /// The caller must be inside the accelerated paint callback that owns `info`.
    pub unsafe fn update(
        &self,
        info: &cef::AcceleratedPaintInfo,
        dirty: Option<&[cef::Rect]>,
        queue: &wgpu::Queue,
    ) -> bool {
        let Some([rect]) = dirty else { return false };
        let extra = &info.extra;
        let format = match *info.format.as_ref() {
            cef_color_type_t::CEF_COLOR_TYPE_BGRA_8888 => wgpu::TextureFormat::Bgra8Unorm,
            cef_color_type_t::CEF_COLOR_TYPE_RGBA_8888 => wgpu::TextureFormat::Rgba8Unorm,
            _ => return false,
        };
        let (w, h) = (extra.coded_size.width, extra.coded_size.height);
        if extra.has_capture_counter == 0
            || self.counter.checked_add(1) != Some(extra.capture_counter)
            || self.texture.format() != format
            || !self.texture.usage().contains(wgpu::TextureUsages::COPY_DST)
            || (w, h) != (self.texture.width() as i32, self.texture.height() as i32)
            || rect.width <= 0
            || rect.height <= 0
            || rect.x < 0
            || rect.y < 0
            || rect.x > w - rect.width
            || rect.y > h - rect.height
            || i64::from(rect.width) * i64::from(rect.height) > i64::from(w) * i64::from(h) / 4
        {
            return false;
        }
        // SAFETY: CEF supplies the IOSurface for this paint, valid until the callback returns.
        let Some(surface) = (unsafe { info.shared_texture_io_surface.cast::<IOSurfaceRef>().as_ref() }) else {
            return false;
        };
        let stride = surface.bytes_per_row();
        let Some(len) = stride.checked_mul(h as usize) else { return false };
        if surface.plane_count() != 0
            || surface.bytes_per_element() != 4
            || surface.width() != w as usize
            || surface.height() != h as usize
            || stride < 4 * w as usize
            || stride > u32::MAX as usize
            || len > surface.alloc_size()
            || len > isize::MAX as usize
        {
            return false;
        }
        // SAFETY: the optional seed pointer may be null. Lock for CPU reads and always unlock.
        if unsafe { surface.lock(IOSurfaceLockOptions::ReadOnly, ptr::null_mut()) } != 0 {
            return false;
        }
        let lock = ReadLock(surface);
        let start = rect.y as usize * stride + rect.x as usize * 4;
        let size = (rect.height as usize - 1) * stride + rect.width as usize * 4;
        // SAFETY: bounds, stride and allocation were checked above. The read lock covers
        // the synchronous copy into wgpu's staging memory. Only our owned texture is drawn.
        let data = unsafe { std::slice::from_raw_parts(surface.base_address().cast::<u8>().as_ptr().add(start), size) };
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                origin: wgpu::Origin3d { x: rect.x as u32, y: rect.y as u32, z: 0 },
                ..self.texture.as_image_copy()
            },
            data,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride as u32), rows_per_image: None },
            wgpu::Extent3d { width: rect.width as u32, height: rect.height as u32, depth_or_array_layers: 1 },
        );
        drop(lock);
        // Submit the staged copy even if the compositor is currently idle.
        queue.submit([]);
        true
    }
}

struct ReadLock<'a>(&'a IOSurfaceRef);

impl Drop for ReadLock<'_> {
    fn drop(&mut self) {
        // SAFETY: matches the successful read lock above, with no seed requested.
        unsafe { self.0.unlock(IOSurfaceLockOptions::ReadOnly, ptr::null_mut()) };
    }
}
