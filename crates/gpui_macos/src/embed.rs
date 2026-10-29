use cocoa::base::{NO, YES, id};
use gpui::{DevicePixels, Size};
use gpui_apple::embed_surfaces::{IOSurfaceRef, SurfaceReleaser, SurfaceSink};
use gpui_util::ResultExt;
use objc::{msg_send, sel, sel_impl};
use parking_lot::Mutex;
use std::{
    ffi::{CString, c_char},
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

static SOCKET_PATH: LazyLock<Option<PathBuf>> =
    LazyLock::new(|| std::env::var_os("ZED_EMBED_SOCKET").map(PathBuf::from));
static MACH_SERVICE: LazyLock<Option<CString>> = LazyLock::new(|| {
    std::env::var("ZED_EMBED_MACH_SERVICE")
        .ok()
        .and_then(|name| CString::new(name).ok())
});
static NEXT_WINDOW: AtomicU32 = AtomicU32::new(1);
static CHANNELS: Mutex<Vec<std::sync::Weak<EmbedChannel>>> = Mutex::new(Vec::new());
static LAST_CURSOR: Mutex<String> = Mutex::new(String::new());

pub(crate) fn is_enabled() -> bool {
    SOCKET_PATH.is_some()
}

pub(crate) fn send_cursor(style: &str) {
    let mut last = LAST_CURSOR.lock();
    if *last == style {
        return;
    }
    *last = style.to_string();
    drop(last);
    let channels = CHANNELS
        .lock()
        .iter()
        .filter_map(|channel| channel.upgrade())
        .collect::<Vec<_>>();
    for channel in channels {
        channel.send(&format!(
            "{{\"type\":\"cursor\",\"window\":{},\"style\":\"{style}\"}}",
            channel.window
        ));
    }
}

pub(crate) struct EmbedHost {
    channel: Arc<EmbedChannel>,
    active: AtomicBool,
}

impl EmbedHost {
    pub(crate) fn new() -> Option<Self> {
        let path = SOCKET_PATH.as_ref()?;
        let stream = UnixStream::connect(path)
            .map_err(|error| log::error!("embed: cannot connect to {}: {error}", path.display()))
            .ok();
        let service = MACH_SERVICE
            .as_ref()
            .and_then(|name| unsafe { look_up(name) });
        if service.is_none() {
            log::error!("embed: cannot look up the host Mach service");
        }
        let channel = Arc::new(EmbedChannel {
            window: NEXT_WINDOW.fetch_add(1, Ordering::Relaxed),
            stream: Mutex::new(stream),
            service,
            releaser: Mutex::new(None),
        });
        CHANNELS.lock().push(Arc::downgrade(&channel));
        log::info!(
            "embed: window {} of process {} connected={} mach={}",
            channel.window,
            std::process::id(),
            channel.stream.lock().is_some(),
            channel.service.is_some()
        );
        Some(Self {
            channel,
            active: AtomicBool::new(false),
        })
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub(crate) fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }

    pub(crate) fn start_reader(&self, handle: impl Fn(serde_json::Value) + Send + Sync + 'static) {
        let Some(reader) = self
            .channel
            .stream
            .lock()
            .as_ref()
            .and_then(|stream| stream.try_clone().ok())
        else {
            return;
        };
        let channel = Arc::downgrade(&self.channel);
        std::thread::Builder::new()
            .name("EmbedReader".into())
            .spawn(move || {
                for line in BufReader::new(reader).lines() {
                    let Ok(line) = line else { break };
                    let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                        log::warn!("embed: cannot parse a host message: {line}");
                        continue;
                    };
                    if message["type"] == "released" {
                        if let Some(channel) = channel.upgrade()
                            && channel.release(&message)
                        {
                            handle(serde_json::json!({ "type": "redraw" }));
                        }
                        continue;
                    }
                    handle(message);
                }
                log::info!("embed: the host closed the socket; exiting");
                std::process::exit(0);
            })
            .log_err();
    }

    pub(crate) fn sink(&self) -> Arc<dyn SurfaceSink> {
        self.channel.clone()
    }

    pub(crate) unsafe fn hide_window(&self, native_window: id) {
        unsafe {
            let () = msg_send![native_window, setAlphaValue: 0.0f64];
            let () = msg_send![native_window, setIgnoresMouseEvents: YES];
            let () = msg_send![native_window, setHasShadow: NO];
            let behavior: u64 = (1 << 0) | (1 << 3) | (1 << 6) | (1 << 9);
            let () = msg_send![native_window, setCollectionBehavior: behavior];
            let () = msg_send![native_window, setExcludedFromWindowsMenu: YES];
        }
    }

    pub(crate) fn send_rect(&self, id: u64, rect: Option<[f64; 4]>) {
        let window = self.channel.window;
        self.channel.send(&match rect {
            Some([x, y, width, height]) => format!(
                "{{\"type\":\"rect\",\"window\":{window},\"id\":{id},\"x\":{x},\"y\":{y},\"width\":{width},\"height\":{height}}}"
            ),
            None => format!("{{\"type\":\"rect\",\"window\":{window},\"id\":{id}}}"),
        });
    }

    pub(crate) fn announce(&self, width: f64, height: f64, scale: f64) {
        self.channel.send(&format!(
            "{{\"type\":\"window\",\"window\":{},\"width\":{width},\"height\":{height},\"scale\":{scale}}}",
            self.channel.window
        ));
    }
}

struct EmbedChannel {
    window: u32,
    stream: Mutex<Option<UnixStream>>,
    service: Option<u32>,
    releaser: Mutex<Option<Arc<SurfaceReleaser>>>,
}

impl EmbedChannel {
    fn release(&self, message: &serde_json::Value) -> bool {
        let (Some(generation), Some(index)) =
            (message["generation"].as_u64(), message["index"].as_u64())
        else {
            return false;
        };
        let Some(releaser) = self.releaser.lock().clone() else {
            return false;
        };
        releaser.release(generation as u32, index as usize);
        releaser.take_skipped()
    }

    fn send(&self, line: &str) {
        let mut stream = self.stream.lock();
        if let Some(writer) = stream.as_mut()
            && let Err(error) = writer.write_all(format!("{line}\n").as_bytes())
        {
            log::error!("embed: cannot write to the host socket: {error}");
            *stream = None;
        }
    }
}

impl SurfaceSink for EmbedChannel {
    fn surfaces_created(
        &self,
        generation: u32,
        surfaces: &[IOSurfaceRef],
        size: Size<DevicePixels>,
        releaser: Arc<SurfaceReleaser>,
    ) {
        *self.releaser.lock() = Some(releaser);
        let Some(service) = self.service else {
            return;
        };
        let ports = surfaces
            .iter()
            .take(MAX_SURFACES)
            .map(|surface| unsafe { IOSurfaceCreateMachPort(*surface) })
            .collect::<Vec<_>>();
        let body = SurfacesBody {
            window: self.window,
            generation,
            width: size.width.0 as u32,
            height: size.height.0 as u32,
            count: ports.len() as u32,
        };
        let result = unsafe { send_surfaces(service, body, &ports) };
        if result != 0 {
            log::error!("embed: cannot send the surfaces to the host: mach error {result:#x}");
        }
    }

    fn frame_ready(&self, generation: u32, index: usize) {
        self.send(&format!(
            "{{\"type\":\"frame\",\"window\":{},\"generation\":{generation},\"index\":{index}}}",
            self.window
        ));
    }
}

const MAX_SURFACES: usize = 3;
const MACH_MSG_TYPE_MOVE_SEND: u8 = 17;
const MACH_MSG_TYPE_COPY_SEND: u32 = 19;
const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const MACH_MSG_PORT_DESCRIPTOR: u8 = 0;
const MACH_SEND_MSG: i32 = 0x1;
const MACH_SEND_TIMEOUT: i32 = 0x10;
const SEND_TIMEOUT_MS: u32 = 1000;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct MachHeader {
    bits: u32,
    size: u32,
    remote_port: u32,
    local_port: u32,
    voucher_port: u32,
    id: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct PortDescriptor {
    name: u32,
    pad1: u32,
    pad2: u16,
    disposition: u8,
    kind: u8,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SurfacesBody {
    window: u32,
    generation: u32,
    width: u32,
    height: u32,
    count: u32,
}

#[repr(C)]
#[derive(Default)]
struct SurfacesMessage {
    header: MachHeader,
    descriptor_count: u32,
    ports: [PortDescriptor; MAX_SURFACES],
    body: SurfacesBody,
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceCreateMachPort(surface: IOSurfaceRef) -> u32;
}

unsafe extern "C" {
    static bootstrap_port: u32;
    fn bootstrap_look_up(bootstrap: u32, name: *const c_char, port: *mut u32) -> i32;
    fn mach_msg(
        message: *mut MachHeader,
        option: i32,
        send_size: u32,
        receive_size: u32,
        receive_name: u32,
        timeout: u32,
        notify: u32,
    ) -> i32;
}

unsafe fn look_up(name: &CString) -> Option<u32> {
    let mut port = 0;
    let result = unsafe { bootstrap_look_up(bootstrap_port, name.as_ptr(), &mut port) };
    (result == 0).then_some(port)
}

unsafe fn send_surfaces(service: u32, body: SurfacesBody, ports: &[u32]) -> i32 {
    let mut message = SurfacesMessage {
        header: MachHeader {
            bits: MACH_MSG_TYPE_COPY_SEND | MACH_MSGH_BITS_COMPLEX,
            size: std::mem::size_of::<SurfacesMessage>() as u32,
            remote_port: service,
            ..Default::default()
        },
        descriptor_count: MAX_SURFACES as u32,
        body,
        ..Default::default()
    };
    for (descriptor, port) in message.ports.iter_mut().zip(ports) {
        *descriptor = PortDescriptor {
            name: *port,
            disposition: MACH_MSG_TYPE_MOVE_SEND,
            kind: MACH_MSG_PORT_DESCRIPTOR,
            ..Default::default()
        };
    }
    unsafe {
        mach_msg(
            &mut message.header,
            MACH_SEND_MSG | MACH_SEND_TIMEOUT,
            message.header.size,
            0,
            0,
            SEND_TIMEOUT_MS,
            0,
        )
    }
}
