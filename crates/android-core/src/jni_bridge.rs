//! JNI entry points for `com.remoteview.client.NativeBridge`.
//!
//! Callbacks into Kotlin go through the cached `JavaVM` + a `GlobalRef` to the
//! `NativeBridge` class + cached static method IDs (resolved in `JNI_OnLoad`,
//! because `FindClass` from a Rust-created thread would use the wrong class
//! loader). The session worker thread attaches itself permanently.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};

use jni::objects::{
    GlobalRef, JByteArray, JClass, JObject, JShortArray, JStaticMethodID, JString, JValue,
};
use jni::signature::{Primitive, ReturnType};
use jni::sys::{jboolean, jclass, jfloat, jint, jlong, JNI_VERSION_1_6};
use jni::{JNIEnv, JavaVM};
use rv_proto::{ControlMessage, MicConfig, MicState, MicTelemetry, MIC_STATE_MSG_MAX_LEN};
use rv_session::DatagramIo;

use crate::glue::{kbps_to_quality, state, EventSink, HelloConfig, UiInput};
use crate::lan::{self, DiscoveryHandle, UdpRecvGuard, UdpStats};
use crate::worker::{self, Command, WorkerHandle};

const BRIDGE_CLASS: &str = "com/remoteview/client/NativeBridge";

struct JavaCache {
    vm: JavaVM,
    class: GlobalRef,
    on_video: JStaticMethodID,
    on_state: JStaticMethodID,
    on_send: JStaticMethodID,
    on_audio: JStaticMethodID,
    on_stats: JStaticMethodID,
    /// Optional: older `NativeBridge` builds may lack cursor or discovery callbacks.
    on_cursor_shape: Option<JStaticMethodID>,
    on_cursor_pos: Option<JStaticMethodID>,
    on_host_discovered: Option<JStaticMethodID>,
    on_mic_config: Option<JStaticMethodID>,
    on_mic_telemetry: Option<JStaticMethodID>,
}

static CACHE: OnceLock<JavaCache> = OnceLock::new();

#[no_mangle]
pub extern "system" fn JNI_OnLoad(vm: JavaVM, _reserved: *mut c_void) -> jint {
    #[cfg(target_os = "android")]
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("RvCore"),
    );
    match init_cache(vm) {
        Ok(c) => {
            let _ = CACHE.set(c);
            JNI_VERSION_1_6
        }
        Err(e) => {
            log::error!("JNI_OnLoad failed: {e}");
            jni::sys::JNI_ERR
        }
    }
}

fn init_cache(vm: JavaVM) -> jni::errors::Result<JavaCache> {
    let mut env = vm.get_env()?;
    let class = env.find_class(BRIDGE_CLASS)?;
    let global = env.new_global_ref(&class)?;
    let on_video = env.get_static_method_id(&class, "onVideoFrameDirectFromNative", "(Ljava/nio/ByteBuffer;JI)V")?;
    let on_state = env.get_static_method_id(&class, "onConnectionStateFromNative", "(ILjava/lang/String;)V")?;
    let on_send = env.get_static_method_id(&class, "onSendDatagramFromNative", "([B)V")?;
    let on_audio = env.get_static_method_id(&class, "onAudioFromNative", "([BJI)V")?;
    let on_stats = env.get_static_method_id(&class, "onStatsFromNative", "(FIF)V")?;
    let on_cursor_shape = optional_method(&mut env, &class, "onCursorShapeFromNative", "(IIII[B)V");
    let on_cursor_pos = optional_method(&mut env, &class, "onCursorPosFromNative", "(IIZ)V");
    let on_host_discovered =
        optional_method(&mut env, &class, "onHostDiscoveredFromNative", "(Ljava/lang/String;Ljava/lang/String;)V");
    let on_mic_config = optional_method(&mut env, &class, "onMicConfigFromNative", "(ZIZZZI)V");
    let on_mic_telemetry = optional_method(&mut env, &class, "onMicTelemetryFromNative", "(II)V");
    Ok(JavaCache {
        vm,
        class: global,
        on_video,
        on_state,
        on_send,
        on_audio,
        on_stats,
        on_cursor_shape,
        on_cursor_pos,
        on_host_discovered,
        on_mic_config,
        on_mic_telemetry,
    })
}

/// Resolves a callback that may be missing at runtime: logs and returns `None`
/// (clearing the pending `NoSuchMethodError`) instead of failing `JNI_OnLoad`.
fn optional_method(env: &mut JNIEnv, class: &JClass, name: &str, sig: &str) -> Option<JStaticMethodID> {
    match env.get_static_method_id(class, name, sig) {
        Ok(id) => Some(id),
        Err(e) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            log::warn!("NativeBridge.{name}{sig} not found ({e}); this callback is disabled");
            None
        }
    }
}

impl JavaCache {
    /// Attach (idempotent, permanent) and run `f` inside a local reference
    /// frame so a long-lived worker thread never leaks local refs.
    fn call<F>(&self, name: &'static str, f: F)
    where
        F: FnOnce(&mut JNIEnv, &JClass) -> jni::errors::Result<()>,
    {
        let Ok(mut env) = self.vm.attach_current_thread_permanently() else {
            return;
        };
        let cls = unsafe { JClass::from_raw(self.class.as_obj().as_raw() as jclass) };
        let r = env.with_local_frame(8, |env| f(env, &cls));
        if env.exception_check().unwrap_or(false) {
            log::warn!("Java exception in JNI callback `{name}` (cleared; see logcat)");
            let _ = env.exception_describe();
            let _ = env.exception_clear();
        }
        if let Err(e) = r {
            log::warn!("callback failed: {e}");
        }
    }

    fn void(
        env: &mut JNIEnv,
        cls: &JClass,
        id: JStaticMethodID,
        args: &[jni::sys::jvalue],
    ) -> jni::errors::Result<()> {
        unsafe { env.call_static_method_unchecked(cls, id, ReturnType::Primitive(Primitive::Void), args) }?;
        Ok(())
    }

    fn host_discovered(&self, name: &str, address: &str) {
        let Some(id) = self.on_host_discovered else { return };
        self.call("host_discovered", |env, cls| {
            let jname = env.new_string(name)?;
            let jaddr = env.new_string(address)?;
            JavaCache::void(
                env,
                cls,
                id,
                &[JValue::Object(&jname).as_jni(), JValue::Object(&jaddr).as_jni()],
            )
        });
    }
}

/// `DatagramIo` that hands outgoing datagrams to `NativeBridge.onSendDatagramFromNative`.
pub struct JniIo {
    cache: &'static JavaCache,
    session_id: i64,
    cancelled: Arc<AtomicBool>,
}

impl JniIo {
    fn is_active(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire)
            && ACTIVE_SESSION_ID.load(Ordering::Acquire) == self.session_id
    }
}

impl DatagramIo for JniIo {
    fn send(&mut self, buf: &[u8]) {
        if !self.is_active() {
            return;
        }
        let c = self.cache;
        c.call("send", |env, cls| {
            let arr = env.byte_array_from_slice(buf)?;
            JavaCache::void(env, cls, c.on_send, &[JValue::Object(&arr).as_jni()])
        });
    }
}

/// `EventSink` that calls the other `*FromNative` callbacks.
pub struct JniSink {
    cache: &'static JavaCache,
    session_id: i64,
    cancelled: Option<Arc<AtomicBool>>,
}

impl JniSink {
    fn stateless(cache: &'static JavaCache) -> Self {
        Self { cache, session_id: 0, cancelled: None }
    }

    fn for_session(cache: &'static JavaCache, session_id: i64, cancelled: Arc<AtomicBool>) -> Self {
        Self { cache, session_id, cancelled: Some(cancelled) }
    }

    fn is_active(&self) -> bool {
        match &self.cancelled {
            None => true,
            Some(c) => {
                !c.load(Ordering::Acquire)
                    && ACTIVE_SESSION_ID.load(Ordering::Acquire) == self.session_id
            }
        }
    }
}

impl EventSink for JniSink {
    fn video(&mut self, data: &[u8], pts_us: i64, flags: i32) {
        if data.is_empty() || !self.is_active() {
            return;
        }
        let c = self.cache;
        c.call("video", |env, cls| {
            // Zero-copy: wrap the Rust frame in a (read-only by contract) direct ByteBuffer for the
            // duration of the callback. Kotlin copies straight into the MediaCodec input buffer (or a
            // pooled slot) before returning and never retains the buffer, so no ~100 KB-1 MB
            // `ByteArray` is allocated per frame (GC pressure / p99 jitter).
            #[allow(unused_unsafe)]
            let buf = unsafe { env.new_direct_byte_buffer(data.as_ptr() as *mut u8, data.len())? };
            JavaCache::void(
                env,
                cls,
                c.on_video,
                &[JValue::Object(&buf).as_jni(), JValue::Long(pts_us).as_jni(), JValue::Int(flags).as_jni()],
            )
        });
    }

    fn audio(&mut self, data: &[u8], pts_us: i64, codec: i32) {
        if !self.is_active() {
            return;
        }
        let c = self.cache;
        c.call("audio", |env, cls| {
            let arr = env.byte_array_from_slice(data)?;
            JavaCache::void(
                env,
                cls,
                c.on_audio,
                &[JValue::Object(&arr).as_jni(), JValue::Long(pts_us).as_jni(), JValue::Int(codec).as_jni()],
            )
        });
    }

    fn state(&mut self, st: i32, message: Option<&str>) {
        if !self.is_active() {
            return;
        }
        let c = self.cache;
        c.call("state", |env, cls| {
            let msg: JObject = match message {
                Some(m) => env.new_string(m)?.into(),
                None => JObject::null(),
            };
            JavaCache::void(env, cls, c.on_state, &[JValue::Int(st).as_jni(), JValue::Object(&msg).as_jni()])
        });
    }

    fn cursor_shape(&mut self, w: i32, h: i32, hot_x: i32, hot_y: i32, rgba: &[u8]) {
        if !self.is_active() {
            return;
        }
        let c = self.cache;
        let Some(id) = c.on_cursor_shape else { return };
        c.call("cursor_shape", |env, cls| {
            let arr = env.byte_array_from_slice(rgba)?;
            JavaCache::void(
                env,
                cls,
                id,
                &[
                    JValue::Int(w).as_jni(),
                    JValue::Int(h).as_jni(),
                    JValue::Int(hot_x).as_jni(),
                    JValue::Int(hot_y).as_jni(),
                    JValue::Object(&arr).as_jni(),
                ],
            )
        });
    }

    fn cursor_pos(&mut self, x: i32, y: i32, visible: bool) {
        if !self.is_active() {
            return;
        }
        let c = self.cache;
        let Some(id) = c.on_cursor_pos else { return };
        c.call("cursor_pos", |env, cls| {
            JavaCache::void(
                env,
                cls,
                id,
                &[JValue::Int(x).as_jni(), JValue::Int(y).as_jni(), JValue::Bool(visible as jboolean).as_jni()],
            )
        });
    }

    fn stats(&mut self, rtt_ms: f32, bitrate_kbps: i32, loss_percent: f32) {
        if !self.is_active() {
            return;
        }
        let c = self.cache;
        c.call("stats", |env, cls| {
            JavaCache::void(
                env,
                cls,
                c.on_stats,
                &[
                    JValue::Float(rtt_ms).as_jni(),
                    JValue::Int(bitrate_kbps).as_jni(),
                    JValue::Float(loss_percent).as_jni(),
                ],
            )
        });
    }

    fn mic_config(&mut self, cfg: &MicConfig) {
        if !self.is_active() {
            return;
        }
        let c = self.cache;
        let Some(id) = c.on_mic_config else { return };
        c.call("mic_config", |env, cls| {
            JavaCache::void(
                env,
                cls,
                id,
                &[
                    JValue::Bool(jboolean::from(cfg.enabled)).as_jni(),
                    JValue::Int(i32::from(cfg.bitrate_kbps)).as_jni(),
                    JValue::Bool(jboolean::from(cfg.low_delay)).as_jni(),
                    JValue::Bool(jboolean::from(cfg.fec)).as_jni(),
                    JValue::Bool(jboolean::from(cfg.dtx)).as_jni(),
                    JValue::Int(i32::from(cfg.aec_mode)).as_jni(),
                ],
            )
        });
    }

    fn mic_telemetry(&mut self, telem: &MicTelemetry) {
        if !self.is_active() {
            return;
        }
        let c = self.cache;
        let Some(id) = c.on_mic_telemetry else { return };
        c.call("mic_telemetry", |env, cls| {
            JavaCache::void(
                env,
                cls,
                id,
                &[
                    JValue::Int(i32::from(telem.loss_permille)).as_jni(),
                    JValue::Int(i32::from(telem.jitter_ms)).as_jni(),
                ],
            )
        });
    }
}

// --- session registry: Kotlin holds an opaque id, never a raw pointer ---

struct SessionThreads {
    worker: WorkerHandle,
    udp_recv: Option<UdpRecvGuard>,
}

struct SessionEntry {
    tx: Sender<Command>,
    decode_us: Arc<std::sync::atomic::AtomicU32>,
    health: Arc<rv_session::VideoHealth>,
    rx_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    udp_stats: Option<Arc<UdpStats>>,
    cancelled: Arc<AtomicBool>,
    threads: Mutex<Option<SessionThreads>>,
}

static SESSIONS: Mutex<Option<HashMap<i64, Arc<SessionEntry>>>> = Mutex::new(None);
static NEXT_ID: AtomicI64 = AtomicI64::new(1);
static ACTIVE_SESSION_ID: AtomicI64 = AtomicI64::new(0);
static DISCOVERY: Mutex<Option<DiscoveryHandle>> = Mutex::new(None);

fn alloc_session_token() -> (i64, Arc<AtomicBool>, i64) {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let prev = ACTIVE_SESSION_ID.swap(id, Ordering::AcqRel);
    (id, Arc::new(AtomicBool::new(false)), prev)
}

fn register_session(
    id: i64,
    cancelled: Arc<AtomicBool>,
    worker: WorkerHandle,
    udp_recv: Option<UdpRecvGuard>,
) -> jlong {
    let entry = SessionEntry {
        tx: worker.sender(),
        decode_us: worker.decode_us_handle(),
        health: worker.health_handle(),
        rx_pool: worker.rx_pool(),
        udp_stats: udp_recv.as_ref().map(|g| Arc::clone(g.stats())),
        cancelled,
        threads: Mutex::new(Some(SessionThreads { worker, udp_recv })),
    };
    if let Ok(mut g) = SESSIONS.lock() {
        g.get_or_insert_with(HashMap::new).insert(id, Arc::new(entry));
        return id;
    }
    0
}

fn lookup(handle: jlong) -> Option<Arc<SessionEntry>> {
    SESSIONS.lock().ok()?.as_ref()?.get(&handle).cloned()
}

fn send_cmd(handle: jlong, c: Command) {
    if let Some(s) = lookup(handle) {
        let _ = s.tx.send(c);
    }
}

fn send_input(handle: jlong, i: UiInput) {
    send_cmd(handle, Command::Input(i));
}

// --- Session ---

/// Connect to a host over LAN UDP (`target` = `"ip:port"`, bare `"ip"` defaulting
/// to port `47800`, or `"[ipv6]:port"`). `config_json` must parse via [`HelloConfig`]
/// and include a valid OTP.
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeConnect<'l>(
    mut env: JNIEnv<'l>,
    _this: JObject<'l>,
    target: JString<'l>,
    config_json: JString<'l>,
) -> jlong {
    let Some(cache) = CACHE.get() else {
        return 0;
    };
    let target_str: String = match env.get_string(&target) {
        Ok(s) => s.into(),
        Err(e) => {
            let msg = format!("invalid target string: {e}");
            log::warn!("nativeConnect: {msg}");
            JniSink::stateless(cache).state(state::FAILED, Some(&msg));
            return 0;
        }
    };
    let json: String = match env.get_string(&config_json) {
        Ok(s) => s.into(),
        Err(e) => {
            let msg = format!("invalid config json: {e}");
            log::warn!("nativeConnect: {msg}");
            JniSink::stateless(cache).state(state::FAILED, Some(&msg));
            return 0;
        }
    };
    let (id, cancelled, prev_active) = alloc_session_token();
    let result = HelloConfig::parse(&json)
        .and_then(|cfg| lan::spawn_udp_session(&target_str, cfg, JniSink::for_session(cache, id, Arc::clone(&cancelled))));
    match result {
        Ok((worker, udp_recv)) => register_session(id, cancelled, worker, Some(udp_recv)),
        Err(e) => {
            let _ = ACTIVE_SESSION_ID.compare_exchange(id, prev_active, Ordering::AcqRel, Ordering::Acquire);
            log::warn!("nativeConnect: {e}");
            JniSink::stateless(cache).state(state::FAILED, Some(&e));
            0
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeConnectLink<'l>(
    mut env: JNIEnv<'l>,
    _this: JObject<'l>,
    hello_json: JString<'l>,
) -> jlong {
    let Some(cache) = CACHE.get() else {
        return 0;
    };
    let json: String = match env.get_string(&hello_json) {
        Ok(s) => s.into(),
        Err(_) => return 0,
    };
    let (id, cancelled, prev_active) = alloc_session_token();
    let io = JniIo { cache, session_id: id, cancelled: Arc::clone(&cancelled) };
    let sink = JniSink::for_session(cache, id, Arc::clone(&cancelled));
    let result = HelloConfig::parse(&json).and_then(|cfg| worker::spawn_reliable(io, sink, cfg));
    match result {
        Ok(worker) => register_session(id, cancelled, worker, None),
        Err(e) => {
            let _ = ACTIVE_SESSION_ID.compare_exchange(id, prev_active, Ordering::AcqRel, Ordering::Acquire);
            log::warn!("nativeConnectLink: {e}");
            JniSink::stateless(cache).state(state::FAILED, Some(&e));
            0
        }
    }
}

/// Returns `"<bytesIn> <bytesOut> <dgramsIn> <dgramsOut>|<lastError>"` for a LAN UDP session,
/// or an empty string if `handle` is not an active LAN session.
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeGetLanStats<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
) -> jni::sys::jstring {
    let text = lookup(handle)
        .and_then(|e| e.udp_stats.as_ref().map(|s| s.format_wire()))
        .unwrap_or_default();
    env.new_string(&text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// Video-stream health counters of a session: `"<frames> <keyframes> <gaps> <missing> <late> <corrupt> <evicted>
/// <idr_sent> <idr_resent>"` (empty if `handle` is unknown). For the HUD / benchmark.
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeGetVideoHealth<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
) -> jni::sys::jstring {
    let text = lookup(handle).map(|e| e.health.format_wire()).unwrap_or_default();
    env.new_string(&text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// `[rv-session TID, rv-udp-recv TID]` (0 = absent) for ADPF registration on the Kotlin side.
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeGetThreadIds<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
) -> jni::sys::jintArray {
    let ids = crate::glue::thread_ids();
    match env.new_int_array(ids.len() as i32) {
        Ok(arr) => {
            let _ = env.set_int_array_region(&arr, 0, &ids);
            arr.into_raw()
        }
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeDisconnect<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
) {
    let entry = SESSIONS.lock().ok().and_then(|mut g| g.as_mut()?.remove(&handle));
    if let Some(entry) = entry {
        entry.cancelled.store(true, Ordering::Release);
        let _ = entry.tx.send(Command::Shutdown);
        // Take ownership of the thread join handles here so only nativeDisconnect ever
        // blocks joining worker/UDP-recv threads (never in-flight datagram/input callers).
        let threads = entry.threads.lock().ok().and_then(|mut g| g.take());
        if let Some(mut th) = threads {
            if let Some(ref g) = th.udp_recv {
                g.stop();
            }
            th.worker.shutdown();
            drop(th);
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativePauseVideo<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    paused: jboolean,
) {
    send_cmd(handle, Command::Control(ControlMessage::PauseVideo(paused != 0)));
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeRequestKeyFrame<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
) {
    send_cmd(handle, Command::Control(ControlMessage::RequestIdr));
}

/// Asks the host to show/hide the Windows touch keyboard (`ShowWindowsKeyboard`).
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeShowWindowsKeyboard<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    show: jboolean,
) {
    send_cmd(handle, Command::Control(ControlMessage::ShowWindowsKeyboard { show: show != 0 }));
}

/// Uploads a log file to the host (`LogChunk` control messages, saved there as
/// `android-<name>.log`). Returns false when the session handle is unknown.
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeUploadLog<'l>(
    mut env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    name: JString<'l>,
    data: JByteArray<'l>,
) -> jboolean {
    let Some(s) = lookup(handle) else { return 0 };
    let name: String = match env.get_string(&name) {
        Ok(s) => s.into(),
        Err(_) => return 0,
    };
    let Ok(bytes) = env.convert_byte_array(&data) else { return 0 };
    jboolean::from(s.tx.send(Command::UploadLog { name, data: bytes }).is_ok())
}

/// Maps target bitrate in kbps (clamped `>= 500`) to a quality slider level (`1..=100`)
/// and forwards `ControlMessage::QualitySliderUpdate` to the host.
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSetBitrate<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    kbps: jint,
) {
    let quality = kbps_to_quality(kbps);
    send_cmd(handle, Command::SetStreamQuality { quality, width: 0, height: 0, fps: 0 });
}

/// Directly sends `ControlMessage::QualitySliderUpdate` (`quality` clamped `1..=100`,
/// `width`/`height`/`fps` `0` = keep current).
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSetStreamQuality<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    quality: jint,
    width: jint,
    height: jint,
    fps: jint,
) {
    send_cmd(
        handle,
        Command::SetStreamQuality {
            quality: quality.clamp(1, 100) as u8,
            width: width.clamp(0, i32::from(u16::MAX)) as u16,
            height: height.clamp(0, i32::from(u16::MAX)) as u16,
            fps: fps.clamp(0, i32::from(u16::MAX)) as u16,
        },
    );
}

/// Sends `ControlMessage::QualitySliderUpdate` updating FPS (`1..=240`) while
/// preserving the worker's current quality level.
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSetMaxFps<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    fps: jint,
) {
    send_cmd(handle, Command::SetMaxFps(fps.clamp(1, 240) as u16));
}

/// Records the latest MediaCodec decode duration in microseconds for `FeedbackStats`.
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeReportDecodeUs<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    decode_us: jint,
) {
    if let Some(s) = lookup(handle) {
        s.decode_us.store(decode_us.max(0) as u32, Ordering::Relaxed);
    }
}

// --- Datagram link ---

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativePushDatagram<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    data: JByteArray<'l>,
) {
    let Some(s) = lookup(handle) else { return };
    let Ok(raw_len) = env.get_array_length(&data) else { return };
    if raw_len <= 0 {
        return;
    }
    let len = raw_len as usize;
    let mut buf = crate::worker::take_pooled_buf(&s.rx_pool, len);
    // SAFETY: `i8` and `u8` have identical size (1) and alignment (1); `buf` has length `len`.
    let dst = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut i8, len) };
    if env.get_byte_array_region(&data, 0, dst).is_ok() {
        let _ = s.tx.send(Command::Datagram(buf));
    }
}

// --- Discovery / network ---

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeStartDiscovery<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
) {
    let Some(cache) = CACHE.get() else {
        return;
    };
    let Ok(mut guard) = DISCOVERY.lock() else {
        return;
    };
    if guard.is_some() {
        return;
    }
    match DiscoveryHandle::start(move |name, addr| cache.host_discovered(name, addr)) {
        Ok(h) => *guard = Some(h),
        Err(e) => log::warn!("nativeStartDiscovery failed: {e}"),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeStopDiscovery<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
) {
    let handle = DISCOVERY.lock().ok().and_then(|mut g| g.take());
    if let Some(mut h) = handle {
        h.stop();
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSetCellularNetwork<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    _network_handle: jlong,
) {
}

// --- Input ---

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSendKey<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    scan_code: jint,
    extended: jboolean,
    down: jboolean,
) {
    send_input(handle, UiInput::Key { scan_code, extended: extended != 0, down: down != 0 });
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSendText<'l>(
    mut env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    text: JString<'l>,
) {
    if let Ok(s) = env.get_string(&text) {
        send_input(handle, UiInput::Text(s.into()));
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSendMouseAbs<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    nx: jfloat,
    ny: jfloat,
) {
    send_input(handle, UiInput::MouseAbs { nx, ny });
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSendMouseRel<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    dx: jint,
    dy: jint,
) {
    send_input(handle, UiInput::MouseRel { dx, dy });
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSendMouseButton<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    button: jint,
    down: jboolean,
) {
    send_input(handle, UiInput::MouseButton { button, down: down != 0 });
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSendWheel<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    horizontal: jint,
    vertical: jint,
) {
    send_input(handle, UiInput::Wheel { horizontal, vertical });
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSendPen<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    nx: jfloat,
    ny: jfloat,
    pressure: jint,
    tilt_x: jint,
    tilt_y: jint,
    in_range: jboolean,
    in_contact: jboolean,
    barrel: jboolean,
    eraser: jboolean,
) {
    send_input(
        handle,
        UiInput::Pen {
            nx,
            ny,
            pressure,
            tilt_x,
            tilt_y,
            in_range: in_range != 0,
            in_contact: in_contact != 0,
            barrel: barrel != 0,
            eraser: eraser != 0,
        },
    );
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSendSas<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
) {
    send_input(handle, UiInput::Sas);
}

#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSendTouch<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    id: jint,
    x: jint,
    y: jint,
    phase: jint,
    pressure: jint,
) {
    send_input(handle, UiInput::Touch { id, x, y, phase, pressure });
}

// --- Virtual Microphone (uplink Android -> Windows) ---

/// Pushes `len` samples of 48 kHz mono s16le microphone PCM into the Rust
/// `AudioDspPipeline` (AEC3/NS/AGC2/HPF + Opus encoder -> `ClientSession::send_audio`).
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativePushMicPcm<'l>(
    env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    pcm16: JShortArray<'l>,
    len: jint,
) {
    let Some(s) = lookup(handle) else { return };
    if len <= 0 {
        return;
    }
    let Ok(arr_len) = env.get_array_length(&pcm16) else { return };
    if arr_len <= 0 {
        return;
    }
    let copy_len = (len as usize).min(arr_len as usize);
    if copy_len == 0 {
        return;
    }
    let mut buf = vec![0i16; copy_len];
    if env.get_short_array_region(&pcm16, 0, &mut buf).is_ok() {
        let _ = s.tx.send(Command::PushMicPcm(buf));
    }
}

/// Updates the active audio output route so software AEC3 is automatically
/// bypassed whenever a headset (USB-C / Bluetooth / wired) is connected.
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSetMicRoute<'l>(
    _env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    is_headset: jboolean,
) {
    send_cmd(handle, Command::SetMicRoute { is_headset: is_headset != 0 });
}

/// Sends the client's current microphone capture state (`MicState`) to the host.
#[no_mangle]
pub extern "system" fn Java_com_remoteview_client_NativeBridge_nativeSendMicState<'l>(
    mut env: JNIEnv<'l>,
    _this: JObject<'l>,
    handle: jlong,
    state: jint,
    input_kind: jint,
    message: JString<'l>,
) {
    let raw_msg: String = if message.is_null() {
        String::new()
    } else {
        env.get_string(&message).map(Into::into).unwrap_or_default()
    };
    let mut end = raw_msg.len().min(MIC_STATE_MSG_MAX_LEN);
    while !raw_msg.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let mic_state = MicState {
        state: state.clamp(0, i32::from(u8::MAX)) as u8,
        input_kind: input_kind.clamp(0, i32::from(u8::MAX)) as u8,
        message: raw_msg[..end].to_string(),
    };
    send_cmd(handle, Command::SendMicState(mic_state));
}
