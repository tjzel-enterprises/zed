use core_foundation::{
    base::{CFRelease, CFType, TCFType},
    dictionary::CFDictionary,
    number::CFNumber,
    string::{CFString, CFStringRef},
};
use foreign_types::{ForeignType, ForeignTypeRef};
use gpui::{DevicePixels, Size};
use parking_lot::{Condvar, Mutex};
use std::{
    ffi::{CStr, c_void},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub type IOSurfaceRef = *mut c_void;

pub trait SurfaceSink: Send + Sync {
    fn surfaces_created(
        &self,
        generation: u32,
        surfaces: &[IOSurfaceRef],
        size: Size<DevicePixels>,
        releaser: Arc<SurfaceReleaser>,
    );
    fn frame_ready(&self, generation: u32, index: usize);
}

pub struct SurfaceReleaser {
    generation: u32,
    available: Vec<AtomicBool>,
    skipped: AtomicBool,
    lock: Mutex<()>,
    released: Condvar,
}

impl SurfaceReleaser {
    fn new(generation: u32, count: usize) -> Self {
        Self {
            generation,
            available: (0..count).map(|_| AtomicBool::new(true)).collect(),
            skipped: AtomicBool::new(false),
            lock: Mutex::new(()),
            released: Condvar::new(),
        }
    }

    pub fn release(&self, generation: u32, index: usize) {
        if generation != self.generation {
            return;
        }
        if let Some(flag) = self.available.get(index) {
            let _guard = self.lock.lock();
            flag.store(true, Ordering::Release);
            self.released.notify_all();
        }
    }

    pub fn take_skipped(&self) -> bool {
        self.skipped.swap(false, Ordering::AcqRel)
    }

    fn take(&self, start: usize) -> Option<usize> {
        let count = self.available.len();
        (0..count)
            .map(|offset| (start + offset) % count)
            .find(|index| {
                self.available[*index]
                    .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            })
    }

    fn wait_and_take(&self, start: usize, timeout: Duration) -> Option<usize> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.lock.lock();
        loop {
            if let Some(index) = self.take(start) {
                return Some(index);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            self.released.wait_for(&mut guard, deadline - now);
        }
    }
}

const POOL_SIZE: usize = 3;
const PIXEL_FORMAT_BGRA: i64 = 0x42475241;
const RELEASE_TIMEOUT: Duration = Duration::from_millis(250);

pub(crate) struct SurfacePool {
    sink: Arc<dyn SurfaceSink>,
    slots: Vec<Slot>,
    releaser: Arc<SurfaceReleaser>,
    size: Size<DevicePixels>,
    generation: u32,
    next: usize,
}

struct Slot {
    surface: IOSurfaceRef,
    texture: metal::Texture,
    command_buffer: Option<metal::CommandBuffer>,
}

unsafe impl Send for Slot {}

impl Drop for Slot {
    fn drop(&mut self) {
        unsafe { CFRelease(self.surface as _) };
    }
}

pub(crate) struct AcquiredSlot {
    pub texture: metal::Texture,
    pub index: usize,
    pub generation: u32,
    pub releaser: Arc<SurfaceReleaser>,
    pub sink: Arc<dyn SurfaceSink>,
}

impl SurfacePool {
    pub fn new(sink: Arc<dyn SurfaceSink>) -> Self {
        Self {
            sink,
            slots: Vec::new(),
            releaser: Arc::new(SurfaceReleaser::new(0, 0)),
            size: Size::default(),
            generation: 0,
            next: 0,
        }
    }

    pub fn acquire(
        &mut self,
        device: &metal::DeviceRef,
        size: Size<DevicePixels>,
    ) -> Option<AcquiredSlot> {
        if size.width.0 <= 0 || size.height.0 <= 0 {
            return None;
        }
        if self.slots.is_empty() || self.size != size {
            self.recreate(device, size)?;
        }
        let index = self
            .releaser
            .take(self.next)
            .or_else(|| self.releaser.wait_and_take(self.next, RELEASE_TIMEOUT));
        let Some(index) = index else {
            self.releaser.skipped.store(true, Ordering::Release);
            log::warn!("embed: no surface was released by the host; skipping a frame");
            return None;
        };
        self.next = (index + 1) % self.slots.len();
        if let Some(command_buffer) = self.slots[index].command_buffer.take() {
            command_buffer.wait_until_completed();
        }
        Some(AcquiredSlot {
            texture: self.slots[index].texture.clone(),
            index,
            generation: self.generation,
            releaser: self.releaser.clone(),
            sink: self.sink.clone(),
        })
    }

    pub fn submitted(&mut self, index: usize, command_buffer: metal::CommandBuffer) {
        if let Some(slot) = self.slots.get_mut(index) {
            slot.command_buffer = Some(command_buffer);
        }
    }

    fn recreate(&mut self, device: &metal::DeviceRef, size: Size<DevicePixels>) -> Option<()> {
        for slot in &mut self.slots {
            if let Some(command_buffer) = slot.command_buffer.take() {
                command_buffer.wait_until_completed();
            }
        }
        self.slots.clear();
        self.next = 0;
        for _ in 0..POOL_SIZE {
            self.slots.push(new_slot(device, size)?);
        }
        self.size = size;
        self.generation += 1;
        self.releaser = Arc::new(SurfaceReleaser::new(self.generation, POOL_SIZE));
        let surfaces = self
            .slots
            .iter()
            .map(|slot| slot.surface)
            .collect::<Vec<_>>();
        self.sink
            .surfaces_created(self.generation, &surfaces, size, self.releaser.clone());
        Some(())
    }
}

fn new_slot(device: &metal::DeviceRef, size: Size<DevicePixels>) -> Option<Slot> {
    let surface = unsafe { create_surface(size) };
    if surface.is_null() {
        log::error!("embed: IOSurfaceCreate failed for {size:?}");
        return None;
    }
    let descriptor = metal::TextureDescriptor::new();
    descriptor.set_width(size.width.0 as u64);
    descriptor.set_height(size.height.0 as u64);
    descriptor.set_pixel_format(metal::MTLPixelFormat::BGRA8Unorm);
    descriptor.set_storage_mode(metal::MTLStorageMode::Shared);
    descriptor.set_usage(metal::MTLTextureUsage::RenderTarget | metal::MTLTextureUsage::ShaderRead);
    let texture = unsafe { new_texture_with_surface(device, &descriptor, surface) };
    let Some(texture) = texture else {
        log::error!("embed: newTextureWithDescriptor:iosurface:plane: failed");
        unsafe { CFRelease(surface as _) };
        return None;
    };
    Some(Slot {
        surface,
        texture,
        command_buffer: None,
    })
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    static kIOSurfaceWidth: CFStringRef;
    static kIOSurfaceHeight: CFStringRef;
    static kIOSurfaceBytesPerElement: CFStringRef;
    static kIOSurfacePixelFormat: CFStringRef;
    fn IOSurfaceCreate(properties: *const c_void) -> IOSurfaceRef;
}

unsafe extern "C" {
    fn objc_msgSend();
    fn sel_registerName(name: *const std::ffi::c_char) -> *const c_void;
}

unsafe fn create_surface(size: Size<DevicePixels>) -> IOSurfaceRef {
    let key = |key: CFStringRef| unsafe { CFString::wrap_under_get_rule(key) };
    let number = |value: i64| CFNumber::from(value).as_CFType();
    let pairs: [(CFString, CFType); 4] = unsafe {
        [
            (key(kIOSurfaceWidth), number(size.width.0 as i64)),
            (key(kIOSurfaceHeight), number(size.height.0 as i64)),
            (key(kIOSurfaceBytesPerElement), number(4)),
            (key(kIOSurfacePixelFormat), number(PIXEL_FORMAT_BGRA)),
        ]
    };
    let properties = CFDictionary::from_CFType_pairs(&pairs);
    unsafe { IOSurfaceCreate(properties.as_concrete_TypeRef() as *const c_void) }
}

unsafe fn new_texture_with_surface(
    device: &metal::DeviceRef,
    descriptor: &metal::TextureDescriptorRef,
    surface: IOSurfaceRef,
) -> Option<metal::Texture> {
    type NewTexture = unsafe extern "C" fn(
        *mut c_void,
        *const c_void,
        *mut c_void,
        IOSurfaceRef,
        usize,
    ) -> *mut c_void;
    const SELECTOR: &CStr = c"newTextureWithDescriptor:iosurface:plane:";
    unsafe {
        let send: NewTexture = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let texture = send(
            device.as_ptr() as *mut c_void,
            sel_registerName(SELECTOR.as_ptr()),
            descriptor.as_ptr() as *mut c_void,
            surface,
            0,
        );
        (!texture.is_null()).then(|| metal::Texture::from_ptr(texture as *mut _))
    }
}
