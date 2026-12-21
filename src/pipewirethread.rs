use libwayshot::reexport::FailureReason;
use libwayshot::{
    WayshotConnection, WayshotTarget,
    reexport::{ExtForeignToplevelHandleV1, WlOutput},
};
use pipewire::spa::pod::Pod;
use pipewire::spa::sys as libspa_sys;
use pipewire::{
    spa::{
        self,
        param::video::{VideoFormat, VideoInfoRaw},
        pod::{self, serialize::PodSerializer},
    },
    stream::StreamState,
};
use memmap2::{Mmap, MmapMut, MmapOptions};
use std::collections::HashMap;
use std::ffi::c_void;
use std::os::fd::{IntoRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use std::{io, slice};
use wayland_client::WEnum;
use wayland_client::protocol::wl_shm::Format;

use tokio::sync::oneshot;

struct CachedFrame {
    width: u32,
    height: u32,
    /// Pixels stored either in RGBA (from thumbnail) or in a known wl_shm format (from live capture)
    format: Option<Format>,
    pixels: Arc<Vec<u8>>,
}

static LAST_FRAME_CACHE: LazyLock<Mutex<HashMap<String, CachedFrame>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn cache_rgba_frame(source_key: &str, width: u32, height: u32, rgba: Vec<u8>) {
    if source_key.is_empty()
        || rgba.len() != (width as usize).saturating_mul(height as usize).saturating_mul(4)
    {
        return;
    }
    if let Ok(mut cache) = LAST_FRAME_CACHE.lock() {
        if cache.len() >= 32 {
            cache.clear();
        }
        cache.insert(
            source_key.to_owned(),
            CachedFrame {
                width,
                height,
                format: None, // RGBA byte order [R, G, B, A]
                pixels: Arc::new(rgba),
            },
        );
    }
}

fn convert_cached_to_wl_shm(cached: &CachedFrame, target_fmt: Format) -> Option<Arc<Vec<u8>>> {
    if let Some(src_fmt) = cached.format {
        if src_fmt == target_fmt {
            return Some(Arc::clone(&cached.pixels));
        }
        return None;
    }
    // Source is RGBA [R, G, B, A]
    match target_fmt {
        Format::Abgr8888 | Format::Xbgr8888 => Some(Arc::clone(&cached.pixels)),
        Format::Argb8888 | Format::Xrgb8888 => {
            let mut out = (*cached.pixels).clone();
            for px in out.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
            Some(Arc::new(out))
        }
        _ => None,
    }
}

pub fn get_cached_rgba_frame(source_key: &str) -> Option<(u32, u32, Vec<u8>)> {
    let cache = LAST_FRAME_CACHE.lock().ok()?;
    let cached = cache.get(source_key)?;
    let mut out = (*cached.pixels).clone();
    match cached.format {
        None => {} // Already RGBA
        Some(Format::Abgr8888) => {}
        Some(Format::Xbgr8888) => {
            for px in out.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
        Some(Format::Argb8888) => {
            for px in out.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        Some(Format::Xrgb8888) => {
            for px in out.chunks_exact_mut(4) {
                px.swap(0, 2);
                px[3] = 255;
            }
        }
        _ => return None,
    }
    Some((cached.width, cached.height, out))
}

pub struct ScreencastThread {
    node_id: u32,
    stop_flag: Arc<AtomicBool>,
    thread_stop_tx: pipewire::channel::Sender<()>,
    stopped_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

#[derive(Debug, Clone)]
pub enum CastTarget {
    TopLevel(ExtForeignToplevelHandleV1),
    Screen(WlOutput),
}

impl CastTarget {
    fn wayshot_target(&self) -> WayshotTarget {
        match self {
            CastTarget::Screen(screen) => WayshotTarget::Screen(screen.clone()),
            CastTarget::TopLevel(toplevel) => WayshotTarget::Toplevel(toplevel.clone()),
        }
    }
}

impl From<&CastTarget> for WayshotTarget {
    fn from(value: &CastTarget) -> Self {
        match value {
            CastTarget::Screen(screen) => Self::Screen(screen.clone()),
            CastTarget::TopLevel(toplevel) => Self::Toplevel(toplevel.clone()),
        }
    }
}

impl ScreencastThread {
    pub async fn start_cast(
        overlay_cursor: bool,
        target: CastTarget,
        connection: WayshotConnection,
    ) -> anyhow::Result<Self> {
        Self::start_cast_with_key(overlay_cursor, target, String::new(), connection).await
    }

    pub async fn start_cast_with_key(
        overlay_cursor: bool,
        target: CastTarget,
        source_key: String,
        connection: WayshotConnection,
    ) -> anyhow::Result<Self> {
        let (tx, rx) = oneshot::channel();
        let (thread_stop_tx, thread_stop_rx) = pipewire::channel::channel::<()>();
        let (frame_ready_tx, frame_ready_rx) = pipewire::channel::channel::<()>();
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel::<()>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_pw = stop_flag.clone();
        // 0 means uncapped (event-driven at native compositor refresh rate up to 240 Hz).
        let frame_interval_ns = Arc::new(AtomicU64::new(16_666_667));
        let keepalive_interval_ns = frame_interval_ns.clone();

        std::thread::spawn(move || {
            match start_stream(
                connection,
                overlay_cursor,
                target,
                source_key,
                stop_flag_pw.clone(),
                frame_interval_ns,
                frame_ready_tx,
            ) {
                Ok((loop_, listener, stream, core, context, is_streaming, node_id_rx)) => {
                    let _ = tx.send(Ok(node_id_rx));
                    let weak_loop = loop_.downgrade();
                    let stop_stream = stream.clone();
                    let stop_streaming = is_streaming.clone();

                    let last_trigger =
                        std::rc::Rc::new(std::cell::Cell::new(Instant::now() - Duration::from_secs(1)));

                    // Event-driven trigger: whenever the Wayland capture worker grabs a new frame,
                    // push it to PipeWire immediately at native monitor FPS (100/120/144/240Hz+).
                    let ready_stream = stream.clone();
                    let ready_streaming = is_streaming.clone();
                    let ready_last = std::rc::Rc::clone(&last_trigger);
                    let _frame_receiver = frame_ready_rx.attach(loop_.loop_(), move |()| {
                        if ready_streaming.load(Ordering::Acquire) {
                            ready_last.set(Instant::now());
                            unsafe {
                                pipewire::sys::pw_stream_trigger_process(ready_stream.as_raw_ptr());
                            }
                        }
                    });

                    // Lightweight keepalive timer (30 Hz) ONLY fires when a window is static
                    // so WebRTC/Discord never times out on 0 FPS, while copying 0 bytes/s via seq check.
                    let tick_stream = stream.clone();
                    let tick_streaming = is_streaming.clone();
                    let tick_last = std::rc::Rc::clone(&last_trigger);
                    let timer = loop_.loop_().add_timer(move |_| {
                        if !tick_streaming.load(Ordering::Acquire) {
                            return;
                        }
                        let negotiated = keepalive_interval_ns.load(Ordering::Relaxed);
                        let min_keepalive = Duration::from_nanos(negotiated.max(33_333_333));
                        let now = Instant::now();
                        if now.duration_since(tick_last.get()) >= min_keepalive {
                            tick_last.set(now);
                            unsafe {
                                pipewire::sys::pw_stream_trigger_process(tick_stream.as_raw_ptr());
                            }
                        }
                    });
                    let keepalive_base = Duration::from_nanos(33_333_333);
                    let _ = timer.update_timer(Some(keepalive_base), Some(keepalive_base));

                    let _receiver = thread_stop_rx.attach(loop_.loop_(), move |()| {
                        stop_flag_pw.store(true, Ordering::Release);
                        stop_streaming.store(false, Ordering::Release);
                        let _ = stop_stream.set_active(false);
                        let _ = stop_stream.disconnect();
                        if let Some(lp) = weak_loop.upgrade() {
                            lp.quit();
                        }
                    });
                    loop_.run();
                    // Drop in strict reverse PipeWire dependency order so stream/buffers
                    // tear down cleanly before core/context/loop are freed.
                    let _ = timer.update_timer(None, None);
                    drop(timer);
                    drop(_frame_receiver);
                    drop(_receiver);
                    drop(listener);
                    drop(stream);
                    drop(core);
                    drop(context);
                    drop(loop_);
                }
                Err(err) => {
                    let _ = tx.send(Err(err));
                }
            };
            let _ = stopped_tx.send(());
        });

        let node_id = rx.await??.await??;
        Ok(Self {
            node_id,
            stop_flag,
            thread_stop_tx,
            stopped_rx: Mutex::new(Some(stopped_rx)),
        })
    }

    pub fn node_id(&self) -> u32 {
        self.node_id
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.thread_stop_tx.send(());
        if let Ok(mut guard) = self.stopped_rx.lock()
            && let Some(rx) = guard.take()
        {
            let _ = rx.recv_timeout(Duration::from_millis(500));
        }
    }
}

impl Drop for ScreencastThread {
    fn drop(&mut self) {
        self.stop();
    }
}

struct SharedFrame {
    width: u32,
    height: u32,
    pixels: Arc<Vec<u8>>,
    seq: u64,
    stopped: bool,
    pending_resize: Option<(u32, u32)>,
}

struct MemFdBuffer {
    mmap: MmapMut,
    byte_size: usize,
    last_seq: u64,
}

struct CaptureStarter {
    connection: WayshotConnection,
    target: CastTarget,
    overlay_cursor: bool,
    source_key: String,
    frame_ready_tx: pipewire::channel::Sender<()>,
}

struct StreamingData {
    chosen_format: Option<Format>,
    available_video_formats: Vec<VideoFormat>,
    size: libwayshot::Size,
    shared: Arc<Mutex<SharedFrame>>,
    stop_flag: Arc<AtomicBool>,
    frame_interval_ns: Arc<AtomicU64>,
    capture_starter: Option<CaptureStarter>,
    frames_sent: u64,
}

impl StreamingData {
    #[allow(clippy::too_many_arguments)]
    fn new(
        width: u32,
        height: u32,
        connection: WayshotConnection,
        overlay_cursor: bool,
        available_video_formats: Vec<VideoFormat>,
        target: CastTarget,
        source_key: String,
        stop_flag: Arc<AtomicBool>,
        frame_interval_ns: Arc<AtomicU64>,
        frame_ready_tx: pipewire::channel::Sender<()>,
    ) -> Self {
        let shared = Arc::new(Mutex::new(SharedFrame {
            width,
            height,
            pixels: Arc::new(Vec::new()),
            seq: 0,
            stopped: false,
            pending_resize: None,
        }));
        Self {
            chosen_format: None,
            available_video_formats,
            size: libwayshot::Size { width, height },
            shared,
            stop_flag,
            frame_interval_ns,
            capture_starter: Some(CaptureStarter {
                connection,
                target,
                overlay_cursor,
                source_key,
                frame_ready_tx,
            }),
            frames_sent: 0,
        }
    }

    fn ensure_capture_worker_started(&mut self, shm_format: Format) {
        let Some(starter) = self.capture_starter.take() else {
            return;
        };
        let shared = self.shared.clone();
        let stop_flag = self.stop_flag.clone();
        let init_width = self.size.width;
        let init_height = self.size.height;

        // Pre-seed SharedFrame from the thumbnail or previous session's last frame so
        // PipeWire delivers an immediate valid frame even if the window is currently
        // static or on another Sway workspace/tab.
        if !starter.source_key.is_empty()
            && let Ok(cache) = LAST_FRAME_CACHE.lock()
            && let Some(cached) = cache.get(&starter.source_key)
            && cached.width == init_width
            && cached.height == init_height
            && let Some(converted) = convert_cached_to_wl_shm(cached, shm_format)
            && let Ok(mut frame) = shared.lock()
        {
            frame.width = init_width;
            frame.height = init_height;
            frame.pixels = converted;
            frame.seq = 1;
            tracing::info!(
                "Pre-seeded initial frame from cache for {} ({}x{})",
                starter.source_key,
                init_width,
                init_height
            );
        }

        let frame_interval_ns = self.frame_interval_ns.clone();
        std::thread::spawn(move || {
            run_capture_worker(
                starter.connection,
                starter.target,
                starter.overlay_cursor,
                starter.source_key,
                shm_format,
                init_width,
                init_height,
                shared,
                stop_flag,
                frame_interval_ns,
                starter.frame_ready_tx,
            );
        });
    }

    fn process(&mut self, stream: &pipewire::stream::Stream) {
        let buffer = unsafe { stream.dequeue_raw_buffer() };
        if buffer.is_null() {
            return;
        }
        let user_data = unsafe { (*buffer).user_data };
        if user_data.is_null() {
            mark_buffer_corrupted(buffer);
            unsafe { stream.queue_raw_buffer(buffer) };
            return;
        }
        let mem_buf = unsafe { &mut *(user_data as *mut MemFdBuffer) };

        let mut resize_to: Option<(u32, u32)> = None;
        let mut target_stopped = false;
        let mut snapshot: Option<(u64, Arc<Vec<u8>>)> = None;

        // Grab only an Arc pointer under the lock, then release before any pwrite I/O.
        if let Ok(mut frame) = self.shared.lock() {
            if frame.stopped {
                target_stopped = true;
            } else if let Some(new_size) = frame.pending_resize.take() {
                resize_to = Some(new_size);
            } else if frame.seq > 0
                && frame.width == self.size.width
                && frame.height == self.size.height
                && frame.pixels.len() == mem_buf.byte_size
            {
                snapshot = Some((frame.seq, Arc::clone(&frame.pixels)));
            }
        }

        let mut valid_len: usize = 0;
        if let Some((seq, pixels)) = snapshot {
            if mem_buf.last_seq == seq {
                // This ring buffer already holds the exact frame; zero bytes copied.
                valid_len = mem_buf.byte_size;
            } else if pixels.len() == mem_buf.byte_size {
                // Pure userspace memcpy into mmap'd PipeWire MemFd (zero syscalls).
                mem_buf.mmap.copy_from_slice(&pixels);
                mem_buf.last_seq = seq;
                valid_len = mem_buf.byte_size;
            }
        }

        if target_stopped {
            tracing::info!("PipeWire stream stopping because capture target closed");
            mark_buffer_corrupted(buffer);
            let _ = stream.set_active(false);
        } else if let Some((new_w, new_h)) = resize_to {
            mark_buffer_corrupted(buffer);
            self.size = libwayshot::Size {
                width: new_w,
                height: new_h,
            };
            let fmt_bytes = format_pod(new_w, new_h, &self.available_video_formats);
            let buf_bytes = buffers(new_h, (new_w * 4) as i32, 1, 1 << libspa_sys::SPA_DATA_MemFd);
            let mut params = Vec::new();
            if let Some(p) = pod::Pod::from_bytes(&fmt_bytes) {
                params.push(p);
            }
            if let Some(p) = pod::Pod::from_bytes(&buf_bytes) {
                params.push(p);
            }
            if let Err(err) = stream.update_params(&mut params) {
                tracing::error!("Failed to update PipeWire params on resize: {err}");
            }
        } else if valid_len > 0 {
            set_buffer_valid(buffer, valid_len as u32, (self.size.width * 4) as i32);
            self.frames_sent += 1;
            if self.frames_sent == 1 {
                tracing::info!(
                    "First screencast frame delivered to PipeWire ({}x{})",
                    self.size.width,
                    self.size.height
                );
            }
        } else {
            // Waiting for first frame from Wayland capture worker; send empty buffer
            // without blocking PipeWire's main loop.
            mark_buffer_corrupted(buffer);
        }

        unsafe { stream.queue_raw_buffer(buffer) };
    }

    fn add_buffer(&mut self, buffer: *mut pipewire::sys::pw_buffer) {
        unsafe { (*buffer).user_data = std::ptr::null_mut() };
        let libwayshot::Size { width, height } = self.size;
        let buf = unsafe { &mut *(*buffer).buffer };
        if buf.datas.is_null() || buf.n_datas == 0 {
            return;
        }

        let datas = unsafe { slice::from_raw_parts_mut(buf.datas, buf.n_datas as usize) };
        for data in datas.iter_mut() {
            data.fd = -1;
            data.data = std::ptr::null_mut();
        }

        let byte_size = width.saturating_mul(height).saturating_mul(4);
        let fd = match rustix::fs::memfd_create(
            c"luminous-pw-buf",
            rustix::fs::MemfdFlags::CLOEXEC,
        ) {
            Ok(fd) => fd,
            Err(e) => {
                tracing::error!("memfd_create failed: {e}");
                return;
            }
        };
        if let Err(e) = rustix::fs::ftruncate(&fd, byte_size as u64) {
            tracing::error!("ftruncate failed: {e}");
            return;
        }
        // mmap the MemFd once so process() copies pixels directly in userspace with zero syscalls.
        let mmap = match unsafe { MmapOptions::new().len(byte_size as usize).map_mut(&fd) } {
            Ok(m) => m,
            Err(e) => {
                tracing::error!("mmap PipeWire memfd failed: {e}");
                return;
            }
        };

        let data = &mut datas[0];
        data.type_ = libspa_sys::SPA_DATA_MemFd;
        // PipeWire derives mmap prot flags from data.flags; 0 causes PROT_NONE -> SEGV_ACCERR in OBS.
        data.flags = libspa_sys::SPA_DATA_FLAG_READABLE | libspa_sys::SPA_DATA_FLAG_MAPPABLE;
        data.fd = fd.into_raw_fd().into();
        data.data = std::ptr::null_mut();
        data.maxsize = byte_size;
        data.mapoffset = 0;
        let chunk = unsafe { &mut *data.chunk };
        chunk.size = byte_size;
        chunk.offset = 0;
        chunk.stride = (4 * width) as i32;
        chunk.flags = 0;

        let mem_buf = Box::new(MemFdBuffer {
            mmap,
            byte_size: byte_size as usize,
            last_seq: 0,
        });
        unsafe { (*buffer).user_data = Box::into_raw(mem_buf) as *mut c_void };
    }

    fn remove_buffer(&self, buffer: *mut pipewire::sys::pw_buffer) {
        if buffer.is_null() {
            return;
        }
        let buf = unsafe { &mut *(*buffer).buffer };
        if !buf.datas.is_null() && buf.n_datas > 0 {
            let datas = unsafe { slice::from_raw_parts_mut(buf.datas, buf.n_datas as usize) };
            for data in datas {
                if data.fd >= 0 {
                    unsafe { rustix::io::close(data.fd as _) };
                    data.fd = -1;
                }
            }
        }
        let user_data = unsafe { (*buffer).user_data };
        if !user_data.is_null() {
            unsafe { (*buffer).user_data = std::ptr::null_mut() };
            let mem_buf: Box<MemFdBuffer> = unsafe { Box::from_raw(user_data as *mut _) };
            drop(mem_buf);
        }
    }

    fn param_changed(
        &mut self,
        stream: &pipewire::stream::Stream,
        id: u32,
        pod: Option<&Pod>,
    ) {
        if id != libspa_sys::SPA_PARAM_Format {
            return;
        }
        let Some(pod) = pod else {
            return;
        };

        let mut chosen_format_info = VideoInfoRaw::new();
        match chosen_format_info.parse(pod) {
            Ok(_) => {
                let spa_fmt = chosen_format_info.format();
                self.chosen_format = spa_format_to_wl_shm(spa_fmt);

                let rect = chosen_format_info.size();
                if rect.width > 0 && rect.height > 0 {
                    self.size = libwayshot::Size {
                        width: rect.width,
                        height: rect.height,
                    };
                }

                let fps = chosen_format_info.framerate();
                let (target_hz, interval_ns) = if fps.num > 0 && fps.denom > 0 {
                    let hz = (fps.num as f64 / fps.denom as f64).clamp(1.0, 240.0);
                    (hz, (1_000_000_000.0 / hz) as u64)
                } else {
                    // 0/1 means variable/uncapped: capture & push at native monitor refresh rate.
                    (0.0, 0)
                };
                self.frame_interval_ns
                    .store(interval_ns, Ordering::Relaxed);

                tracing::info!(
                    "PipeWire negotiated SHM format {:?} ({}x{} @ {})",
                    spa_fmt,
                    self.size.width,
                    self.size.height,
                    if target_hz > 0.0 {
                        format!("{target_hz:.0}fps")
                    } else {
                        "variable/native fps".to_string()
                    }
                );

                if let Some(wl_fmt) = self.chosen_format {
                    self.ensure_capture_worker_started(wl_fmt);
                }

                let buf_bytes = buffers(
                    self.size.height,
                    (self.size.width * 4) as i32,
                    1,
                    1 << libspa_sys::SPA_DATA_MemFd,
                );
                if let Some(buf_pod) = pod::Pod::from_bytes(&buf_bytes) {
                    if let Err(err) = stream.update_params(&mut [buf_pod]) {
                        tracing::error!("Failed to update PipeWire buffer params: {err}");
                    }
                }
            }
            Err(e) => tracing::error!("Could not parse format chosen by PipeWire server: {e}"),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_capture_worker(
    connection: WayshotConnection,
    target: CastTarget,
    overlay_cursor: bool,
    source_key: String,
    shm_format: Format,
    mut width: u32,
    mut height: u32,
    shared: Arc<Mutex<SharedFrame>>,
    stop_flag: Arc<AtomicBool>,
    frame_interval_ns: Arc<AtomicU64>,
    frame_ready_tx: pipewire::channel::Sender<()>,
) {
    let make_unit = |w: u32, h: u32| -> Option<(libwayshot::screencast::WayshotScreenCast, OwnedFd, Mmap, usize)> {
        let byte_size = w.saturating_mul(h).saturating_mul(4) as usize;
        let fd: OwnedFd = rustix::fs::memfd_create(
            c"luminous-cap-src",
            rustix::fs::MemfdFlags::CLOEXEC,
        )
        .ok()?;
        rustix::fs::ftruncate(&fd, byte_size as u64).ok()?;
        let cap_mmap = unsafe { MmapOptions::new().len(byte_size).map(&fd) }.ok()?;
        let cast = connection
            .create_screencast_with_shm(target.wayshot_target(), overlay_cursor, shm_format, &fd)
            .ok()?;
        Some((cast, fd, cap_mmap, byte_size))
    };

    let Some((mut cast, mut _cap_fd, mut cap_mmap, mut byte_size)) = make_unit(width, height) else {
        tracing::error!("Capture worker failed to initialize SHM screencast unit");
        if let Ok(mut f) = shared.lock() {
            f.stopped = true;
        }
        return;
    };

    // Pre-allocated 3-slot ring eliminates per-frame 8MB heap allocations and page faults.
    // Slot count 3 guarantees at least one uniquely owned slot even while PipeWire holds
    // one snapshot and SharedFrame holds the latest published frame.
    let mut ring: [Arc<Vec<u8>>; 3] = std::array::from_fn(|_| Arc::new(vec![0u8; byte_size]));
    let mut last_cache_update = Instant::now() - Duration::from_secs(1);

    tracing::info!(
        "Wayland capture worker started ({}x{}, format={:?})",
        width,
        height,
        shm_format
    );

    while !stop_flag.load(Ordering::Acquire) {
        let frame_start = Instant::now();
        match cast.screencast() {
            Ok(()) => {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let src = &cap_mmap[..byte_size];
                let mut published = None;
                for slot in &mut ring {
                    if let Some(dst) = Arc::get_mut(slot) {
                        dst.copy_from_slice(src);
                        published = Some(Arc::clone(slot));
                        break;
                    }
                }
                let frame_arc = published.unwrap_or_else(|| Arc::new(src.to_vec()));

                if let Ok(mut frame) = shared.lock() {
                    let was_unseeded = frame.seq <= 1;
                    frame.width = width;
                    frame.height = height;
                    frame.pixels = Arc::clone(&frame_arc);
                    frame.seq += 1;
                    if was_unseeded && frame.seq <= 2 {
                        let non_zero = frame_arc.iter().any(|&b| b != 0);
                        let sample: &[u8] = if frame_arc.len() >= 4 {
                            &frame_arc[..4]
                        } else {
                            &[]
                        };
                        tracing::info!(
                            "Wayland capture worker grabbed live frame ({}x{}, non_zero={}, first_px={:?})",
                            width,
                            height,
                            non_zero,
                            sample
                        );
                    }
                }
                // Wake PipeWire immediately so live frames are pushed with zero timer latency.
                let _ = frame_ready_tx.send(());

                // Refresh LAST_FRAME_CACHE at most every 500ms using a detached clone so it
                // never pins ring slots or contends on the global mutex at 100–240Hz.
                if !source_key.is_empty()
                    && last_cache_update.elapsed() >= Duration::from_millis(500)
                {
                    last_cache_update = Instant::now();
                    if let Ok(mut cache) = LAST_FRAME_CACHE.lock() {
                        cache.insert(
                            source_key.clone(),
                            CachedFrame {
                                width,
                                height,
                                format: Some(shm_format),
                                pixels: Arc::new((*frame_arc).clone()),
                            },
                        );
                    }
                }

                // Pace only if PipeWire negotiated a finite framerate cap (e.g. 30/60/120/240fps);
                // when 0 (variable/uncapped), run immediately at native compositor cadence.
                let min_interval = frame_interval_ns.load(Ordering::Relaxed);
                if min_interval > 0 {
                    let target_dur = Duration::from_nanos(min_interval);
                    if let Some(remaining) = target_dur.checked_sub(frame_start.elapsed()) {
                        std::thread::sleep(remaining);
                    }
                }
            }
            Err(libwayshot::Error::FramecopyFailedWithReason(WEnum::Value(
                FailureReason::BufferConstraints,
            ))) => {
                let sz = cast.current_size();
                if sz.width > 0 && sz.height > 0 {
                    width = sz.width as u32;
                    height = sz.height as u32;
                    if let Some((new_cast, new_fd, new_mmap, new_bytes)) = make_unit(width, height) {
                        cast = new_cast;
                        _cap_fd = new_fd;
                        cap_mmap = new_mmap;
                        byte_size = new_bytes;
                        ring = std::array::from_fn(|_| Arc::new(vec![0u8; byte_size]));
                        if let Ok(mut frame) = shared.lock() {
                            frame.pending_resize = Some((width, height));
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
            Err(libwayshot::Error::FramecopyFailedWithReason(WEnum::Value(
                FailureReason::Stopped,
            ))) => {
                tracing::info!("Wayland capture target stopped");
                if let Ok(mut frame) = shared.lock() {
                    frame.stopped = true;
                }
                break;
            }
            Err(e) => {
                tracing::debug!("Wayland capture worker transient error: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    // Flush the final live frame into LAST_FRAME_CACHE on teardown so picker thumbnails
    // and immediate re-shares always see the exact latest frame.
    if !source_key.is_empty()
        && let Ok(frame) = shared.lock()
        && frame.seq > 0
        && frame.pixels.len()
            == (frame.width as usize)
                .saturating_mul(frame.height as usize)
                .saturating_mul(4)
        && let Ok(mut cache) = LAST_FRAME_CACHE.lock()
    {
        cache.insert(
            source_key,
            CachedFrame {
                width: frame.width,
                height: frame.height,
                format: Some(shm_format),
                pixels: Arc::new((*frame.pixels).clone()),
            },
        );
    }

    tracing::info!("Wayland capture worker exited cleanly");
}

fn mark_buffer_corrupted(buffer: *mut pipewire::sys::pw_buffer) {
    let buf = unsafe { &mut *(*buffer).buffer };
    if buf.datas.is_null() || buf.n_datas == 0 {
        return;
    }
    let datas = unsafe { slice::from_raw_parts_mut(buf.datas, buf.n_datas as usize) };
    for data in datas {
        if !data.chunk.is_null() {
            let chunk = unsafe { &mut *data.chunk };
            chunk.size = 0;
            chunk.flags = libspa_sys::SPA_CHUNK_FLAG_CORRUPTED as i32;
        }
    }
}

fn set_buffer_valid(buffer: *mut pipewire::sys::pw_buffer, size: u32, stride: i32) {
    let buf = unsafe { &mut *(*buffer).buffer };
    if buf.datas.is_null() || buf.n_datas == 0 {
        return;
    }
    let datas = unsafe { slice::from_raw_parts_mut(buf.datas, buf.n_datas as usize) };
    if !datas[0].chunk.is_null() {
        let chunk = unsafe { &mut *datas[0].chunk };
        chunk.offset = 0;
        chunk.size = size;
        chunk.stride = stride;
        chunk.flags = 0;
    }
}

type PipewireStreamResult = (
    pipewire::main_loop::MainLoopRc,
    pipewire::stream::StreamListener<StreamingData>,
    pipewire::stream::StreamRc,
    pipewire::core::CoreRc,
    pipewire::context::ContextRc,
    Arc<AtomicBool>,
    oneshot::Receiver<anyhow::Result<u32>>,
);

fn start_stream(
    connection: WayshotConnection,
    overlay_cursor: bool,
    target: CastTarget,
    source_key: String,
    stop_flag: Arc<AtomicBool>,
    frame_interval_ns: Arc<AtomicU64>,
    frame_ready_tx: pipewire::channel::Sender<()>,
) -> anyhow::Result<PipewireStreamResult> {
    let loop_ = pipewire::main_loop::MainLoopRc::new(None)?;
    let context = pipewire::context::ContextRc::new(&loop_, None)?;
    let core = context.connect_rc(None)?;

    let name = "luminous-screencast";

    let stream = pipewire::stream::StreamRc::new(
        core.clone(),
        name,
        pipewire::properties::properties! {
            "media.class" => "Video/Source",
            "media.role" => "Screen",
            "node.name" => name,
            "node.driver" => "true",
        },
    )?;

    let (node_id_tx, node_id_rx) = oneshot::channel();
    let mut node_id_tx = Some(node_id_tx);
    let is_streaming = Arc::new(AtomicBool::new(false));
    let is_streaming_cb = is_streaming.clone();

    let frame_format_list = connection.get_available_frame_formats(&target.wayshot_target())?;
    if frame_format_list.is_empty() {
        return Err(anyhow::anyhow!("We need at least one format"));
    }
    let libwayshot::Size { width, height } = frame_format_list[0].size;
    let available_video_formats: Vec<VideoFormat> = frame_format_list
        .iter()
        .filter_map(|frame_format| wl_shm_format_to_spa(frame_format.format))
        .collect();

    if available_video_formats.is_empty() {
        return Err(anyhow::anyhow!(
            "No supported PipeWire video formats available"
        ));
    }

    let initial_fmt_bytes = format_pod(width, height, &available_video_formats);
    let initial_buf_bytes = buffers(
        height,
        (width * 4) as i32,
        1,
        1 << libspa_sys::SPA_DATA_MemFd,
    );

    let streaming_data = StreamingData::new(
        width,
        height,
        connection,
        overlay_cursor,
        available_video_formats,
        target,
        source_key,
        stop_flag,
        frame_interval_ns,
        frame_ready_tx,
    );

    let listener = stream
        .add_local_listener_with_user_data(streaming_data)
        .state_changed(move |stream, _, old, new| {
            tracing::info!("state-changed '{:?}' -> '{:?}'", old, new);
            match new {
                StreamState::Streaming => {
                    is_streaming_cb.store(true, Ordering::Release);
                    unsafe {
                        pipewire::sys::pw_stream_trigger_process(stream.as_raw_ptr());
                    }
                }
                StreamState::Paused => {
                    is_streaming_cb.store(false, Ordering::Release);
                    if let Some(node_id_tx) = node_id_tx.take() {
                        let _ = node_id_tx.send(Ok(stream.node_id()));
                    }
                }
                StreamState::Error(e) => {
                    is_streaming_cb.store(false, Ordering::Release);
                    tracing::error!("PipeWire stream error: {e}");
                    if let Some(node_id_tx) = node_id_tx.take() {
                        let _ = node_id_tx.send(Err(anyhow::anyhow!("PipeWire stream error: {e}")));
                    }
                }
                _ => {
                    is_streaming_cb.store(false, Ordering::Release);
                }
            }
        })
        .param_changed(|stream, streaming_data, id, pod| {
            streaming_data.param_changed(stream, id, pod);
        })
        .add_buffer(|_, data, buffer| {
            data.add_buffer(buffer);
        })
        .remove_buffer(|_, data, buffer| {
            data.remove_buffer(buffer);
        })
        .process(move |stream, streaming_data| {
            streaming_data.process(stream);
        })
        .register()?;

    let mut params = Vec::new();
    if let Some(fmt_pod) = pod::Pod::from_bytes(&initial_fmt_bytes) {
        params.push(fmt_pod);
    }
    if let Some(buf_pod) = pod::Pod::from_bytes(&initial_buf_bytes) {
        params.push(buf_pod);
    }

    let flags =
        pipewire::stream::StreamFlags::DRIVER | pipewire::stream::StreamFlags::ALLOC_BUFFERS;
    stream.connect(
        pipewire::spa::utils::Direction::Output,
        None,
        flags,
        &mut params,
    )?;
    Ok((loop_, listener, stream, core, context, is_streaming, node_id_rx))
}

fn value_to_bytes(value: pod::Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut cursor = io::Cursor::new(&mut bytes);
    PodSerializer::serialize(&mut cursor, &value).unwrap();
    bytes
}

fn buffers(height: u32, stride: i32, blocks: i32, data_type_mask: i32) -> Vec<u8> {
    value_to_bytes(pod::Value::Object(pod::Object {
        type_: libspa_sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: libspa_sys::SPA_PARAM_Buffers,
        properties: vec![
            pod::Property {
                key: libspa_sys::SPA_PARAM_BUFFERS_dataType,
                flags: pod::PropertyFlags::empty(),
                value: pod::Value::Choice(pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Flags {
                        default: data_type_mask,
                        flags: vec![],
                    },
                ))),
            },
            pod::Property {
                key: libspa_sys::SPA_PARAM_BUFFERS_size,
                flags: pod::PropertyFlags::empty(),
                value: pod::Value::Int(stride * height as i32),
            },
            pod::Property {
                key: libspa_sys::SPA_PARAM_BUFFERS_stride,
                flags: pod::PropertyFlags::empty(),
                value: pod::Value::Int(stride),
            },
            pod::Property {
                key: libspa_sys::SPA_PARAM_BUFFERS_align,
                flags: pod::PropertyFlags::empty(),
                value: pod::Value::Int(16),
            },
            pod::Property {
                key: libspa_sys::SPA_PARAM_BUFFERS_blocks,
                flags: pod::PropertyFlags::empty(),
                value: pod::Value::Int(blocks),
            },
            pod::Property {
                key: libspa_sys::SPA_PARAM_BUFFERS_buffers,
                flags: pod::PropertyFlags::empty(),
                value: pod::Value::Choice(pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: 4,
                        min: 2,
                        max: 8,
                    },
                ))),
            },
        ],
    }))
}

fn format_pod(width: u32, height: u32, available_video_formats: &[VideoFormat]) -> Vec<u8> {
    let mut obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle { width, height },
            spa::utils::Rectangle { width, height },
            spa::utils::Rectangle { width, height }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: 60, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 240, denom: 1 }
        ),
    );

    let format_choice =
        pod::Value::Choice(pod::ChoiceValue::Id(spa::utils::Choice::<spa::utils::Id>(
            spa::utils::ChoiceFlags::empty(),
            spa::utils::ChoiceEnum::<spa::utils::Id>::Enum {
                default: spa::utils::Id(available_video_formats[0].as_raw()),
                alternatives: available_video_formats
                    .iter()
                    .map(|f| spa::utils::Id(f.as_raw()))
                    .collect(),
            },
        )));

    obj.properties.push(pod::Property {
        key: spa::param::format::FormatProperties::VideoFormat.as_raw(),
        flags: pod::PropertyFlags::empty(),
        value: format_choice,
    });

    value_to_bytes(pod::Value::Object(obj))
}

// wl_shm::Format uses FourCC codes (except Argb8888=0, Xrgb8888=1)
fn spa_format_to_wl_shm(format: VideoFormat) -> Option<Format> {
    match format {
        VideoFormat::BGRA => Some(Format::Argb8888),
        VideoFormat::BGRx => Some(Format::Xrgb8888),
        VideoFormat::ABGR => Some(Format::Rgba8888),
        VideoFormat::xBGR => Some(Format::Rgbx8888),
        VideoFormat::RGBA => Some(Format::Abgr8888),
        VideoFormat::RGBx => Some(Format::Xbgr8888),
        VideoFormat::ARGB => Some(Format::Bgra8888),
        VideoFormat::xRGB => Some(Format::Bgrx8888),
        VideoFormat::xRGB_210LE => Some(Format::Xrgb2101010),
        VideoFormat::xBGR_210LE => Some(Format::Xbgr2101010),
        VideoFormat::RGBx_102LE => Some(Format::Rgbx1010102),
        VideoFormat::BGRx_102LE => Some(Format::Bgrx1010102),
        VideoFormat::ARGB_210LE => Some(Format::Argb2101010),
        VideoFormat::ABGR_210LE => Some(Format::Abgr2101010),
        VideoFormat::RGBA_102LE => Some(Format::Rgba1010102),
        VideoFormat::BGRA_102LE => Some(Format::Bgra1010102),
        _ => None,
    }
}

fn wl_shm_format_to_spa(format: Format) -> Option<VideoFormat> {
    match format {
        Format::Argb8888 => Some(VideoFormat::BGRA),
        Format::Xrgb8888 => Some(VideoFormat::BGRx),
        Format::Rgba8888 => Some(VideoFormat::ABGR),
        Format::Rgbx8888 => Some(VideoFormat::xBGR),
        Format::Abgr8888 => Some(VideoFormat::RGBA),
        Format::Xbgr8888 => Some(VideoFormat::RGBx),
        Format::Bgra8888 => Some(VideoFormat::ARGB),
        Format::Bgrx8888 => Some(VideoFormat::xRGB),
        Format::Xrgb2101010 => Some(VideoFormat::xRGB_210LE),
        Format::Xbgr2101010 => Some(VideoFormat::xBGR_210LE),
        Format::Rgbx1010102 => Some(VideoFormat::RGBx_102LE),
        Format::Bgrx1010102 => Some(VideoFormat::BGRx_102LE),
        Format::Argb2101010 => Some(VideoFormat::ARGB_210LE),
        Format::Abgr2101010 => Some(VideoFormat::ABGR_210LE),
        Format::Rgba1010102 => Some(VideoFormat::RGBA_102LE),
        Format::Bgra1010102 => Some(VideoFormat::BGRA_102LE),
        _ => None,
    }
}
