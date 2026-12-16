package com.remoteview.client.session

import com.remoteview.client.perf.RvTrace
import android.app.Activity
import android.content.Context
import android.graphics.Bitmap
import android.hardware.display.DisplayManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.Process
import android.os.SystemClock
import android.view.Surface
import com.remoteview.client.LogShare
import com.remoteview.client.NativeBridge
import com.remoteview.client.NativeInputSink
import com.remoteview.client.RvLog
import com.remoteview.client.StreamSettings
import android.Manifest
import android.content.pm.PackageManager
import androidx.core.content.ContextCompat
import com.remoteview.client.audio.AudioPlayer
import com.remoteview.client.audio.AudioRouteClassifier
import com.remoteview.client.audio.AudioRouteMonitor
import com.remoteview.client.audio.MicCapture
import com.remoteview.client.audio.MicConfig
import com.remoteview.client.service.RemoteViewSessionService
import com.remoteview.client.bench.HostBench
import com.remoteview.client.decoder.DecoderPolicy
import com.remoteview.client.decoder.LowLatencyDecoder
import com.remoteview.client.decoder.MimeTypes
import com.remoteview.client.decoder.StallWatchdog
import com.remoteview.client.input.DirectTouchMapper
import com.remoteview.client.input.KbPanel
import com.remoteview.client.input.KeyboardBridge
import com.remoteview.client.input.KeyboardMode
import com.remoteview.client.input.RemoteInput
import com.remoteview.client.input.StickyModifiers
import com.remoteview.client.input.TextFocusState
import com.remoteview.client.input.PointerCaptureController
import com.remoteview.client.input.StylusMapper
import com.remoteview.client.input.TouchGestureMapper
import com.remoteview.client.input.TouchMode
import com.remoteview.client.perf.AdpfIdlePolicy
import com.remoteview.client.perf.AdpfSession
import com.remoteview.client.render.DisplayLock
import com.remoteview.client.render.FramePresenter
import com.remoteview.client.ui.RemoteSurfaceView
import com.remoteview.client.usb.AccessoryLink
import com.remoteview.client.usb.AdbReverseLink
import com.remoteview.client.usb.DatagramLink
import com.remoteview.client.usb.DeviceName
import com.remoteview.client.usb.DisplayCaps
import com.remoteview.client.usb.NativeDisplay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/** Trạng thái Virtual Microphone hiện tại trong phiên (UI/chẩn đoán có thể quan sát). */
data class MicUiState(
    val state: Int = MicCapture.STATE_OFF,
    val muted: Boolean = false,
    val isHeadset: Boolean = false,
    val aecMode: Int = MicCapture.AEC_MODE_SOFTWARE_AEC3,
    val lossPermille: Int = 0,
    val jitterMs: Int = 0,
    val message: String = "",
)

/** Nối decoder + presenter + watchdog + ADPF + input + Virtual Mic với nhau cho một phiên. */
class SessionController(
    private val activity: Activity,
    private val settings: StreamSettings,
    /** Chế độ "Màn hình phụ (USB)": toàn màn hình, cảm ứng trực tiếp 1:1, host tạo màn hình ảo khớp. */
    val usbDisplay: Boolean = false,
    /** OTP tự động (accessory.serial); null = dùng PIN đã lưu trong cài đặt. */
    private val otp: String? = null,
) {
    private val mainHandler = Handler(Looper.getMainLooper())
    private val nativeHandleAtomic = AtomicLong(0L)
    val nativeHandle: Long get() = nativeHandleAtomic.get()
    private val linkStateLock = Any()
    private val nativeGeneration = AtomicLong(0L)
    private val disconnectLock = Any()
    private var pendingDisconnectThread: Thread? = null
    @Volatile var rttMs: Float = 0f
    @Volatile var bitrateKbps: Int = 0
    @Volatile var lossPercent: Float = 0f

    private val sink = NativeInputSink { nativeHandle }
    /** Modifier dính (Ctrl/Alt/Shift/Win) dùng chung cho thanh phím đặc biệt và bàn phím RemoteView. */
    val mods = StickyModifiers { sc, down -> sink.send(RemoteInput.Key(sc.code, sc.extended, down)) }
    val keyboard = KeyboardBridge(sink).also { it.rawTyping = settings.rawTyping; it.mods = mods }
    private val stylus = StylusMapper(sink)
    private val touch = TouchGestureMapper(
        activity, sink, settings.touchMode,
        onLocalMove = { dx, dy -> onLocalCursorDelta(dx, dy) },
    ) { s, fx, fy -> view?.applyZoom(s, fx, fy) }
    private val directTouch = if (settings.touchMode == TouchMode.DIRECT) DirectTouchMapper(sink) else null
    private val baseFps: Int = DisplayCaps.resolveTargetFps(settings.fps, DisplayCaps.nativeDisplay(activity).refreshHz)
    @Volatile private var activeOtpOverride: String? = null
    val helloJson: String get() = DisplayCaps.helloJson(activity, settings, usbDisplay, activeOtpOverride ?: otp, deviceName)
    private val deviceName: String = DeviceName.friendly(activity)

    // Theo dõi DisplayListener nhưng BỎ QUA hoàn toàn mọi sự kiện LTPO đổi refreshRate nhất thời (120Hz <-> 60Hz)
    // khi độ phân giải vật lý và tần số tối đa phần cứng không đổi -> cắt đứt vòng lặp thương lượng 60 <-> 120 Hz.
    private val displayManager = activity.getSystemService(Context.DISPLAY_SERVICE) as? DisplayManager
    @Volatile private var lastObservedDisplay: NativeDisplay = DisplayCaps.nativeDisplay(activity)
    private val displayListener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(displayId: Int) = Unit
        override fun onDisplayRemoved(displayId: Int) = Unit
        override fun onDisplayChanged(displayId: Int) {
            if (released) return
            val curId = if (Build.VERSION.SDK_INT >= 30) {
                runCatching { activity.display?.displayId }.getOrNull()
            } else {
                @Suppress("DEPRECATION")
                runCatching { activity.windowManager.defaultDisplay?.displayId }.getOrNull()
            }
            if (curId != null && displayId != curId) return
            val next = DisplayCaps.nativeDisplay(activity)
            if (!DisplayCaps.hasSignificantDisplayChange(lastObservedDisplay, next)) return
            val prev = lastObservedDisplay
            lastObservedDisplay = next
            RvLog.i(
                "display: đổi thông số phần cứng ${prev.width}x${prev.height}@${prev.refreshHz} -> " +
                    "${next.width}x${next.height}@${next.refreshHz}",
            )
            if (surface != null && refreshPinned) {
                DisplayLock.lockHighestRefresh(activity)
            }
        }
    }

    init {
        runCatching { displayManager?.registerDisplayListener(displayListener, mainHandler) }
    }

    private var audio: AudioPlayer? = null
    @Volatile private var link: DatagramLink? = null
    @Volatile private var lanTarget: String? = null
    /** Liên kết USB đóng (rút cáp...): MainActivity kết thúc phiên. Gọi từ thread nền. */
    var onLinkClosed: ((String?) -> Unit)? = null
    /** Lõi Rust báo phiên lỗi (sai PIN, host không trả lời...). Gọi từ thread nền. */
    var onNativeFailed: ((String?) -> Unit)? = null
    /** Phiên đã bắt tay xong (STATE_ESTABLISHED). Gọi từ main thread. */
    var onEstablished: (() -> Unit)? = null
    /** Gọi trên main thread khi AOA mở nhưng không nhận được byte nào và phát hiện ADB reverse đang chờ trên host. */
    var onAoaSilentFallback: ((AdbReverseLink) -> Unit)? = null
    /** Kiểm tra MainActivity có đang ở trạng thái resumed hay không (tuân thủ While-In-Use Android 14–17). */
    var isActivityResumed: () -> Boolean = { false }
    /** Yêu cầu MainActivity mở hộp thoại xin quyền RECORD_AUDIO (+ POST_NOTIFICATIONS trên Android 13+). */
    var onRequestMicPermission: (() -> Unit)? = null

    private val _micState = MutableStateFlow(MicUiState())
    val micState: StateFlow<MicUiState> = _micState
    private var micCapture: MicCapture? = null
    private var audioRouteMonitor: AudioRouteMonitor? = null
    @Volatile private var lastMicConfig: MicConfig? = null
    @Volatile private var micMuted = false
    @Volatile private var micUserStopped = false
    @Volatile private var micPermissionRequested = false
    private val micServiceListener = object : RemoteViewSessionService.ActionListener {
        override fun onToggleMuteFromNotification() {
            mainHandler.post { toggleMuteMic() }
        }
        override fun onStopMicFromNotification() {
            mainHandler.post { stopMicFromUser() }
        }
    }

    @Volatile private var established = false
    /** true khi đã bắt tay xong (có handle + state ESTABLISHED): dùng cho nút "Gửi log lên máy tính". */
    val isConnected: Boolean get() = nativeHandle != 0L && established

    fun onNativeStats(rttMs: Float, bitrateKbps: Int, lossPercent: Float) {
        this.rttMs = rttMs
        this.bitrateKbps = bitrateKbps
        this.lossPercent = lossPercent
    }

    /** Kích thước khung hình luồng (WxH) để UI đặt SurfaceView đúng tỉ lệ; ban đầu = kích thước màn hình. */
    private val _streamSize = MutableStateFlow(decodeSize())
    val streamSize: StateFlow<Pair<Int, Int>> = _streamSize

    private val _cursor = MutableStateFlow(CursorState())
    /** Con trỏ chuột của host (hình + vị trí 0..65535 trên khung hình) để vẽ lớp phủ. */
    val cursor: StateFlow<CursorState> = _cursor

    fun onCursorShape(w: Int, h: Int, hotX: Int, hotY: Int, rgba: ByteArray) {
        if (w <= 0 || h <= 0 || w > 512 || h > 512 || rgba.size < w * h * 4) return
        try {
            val px = IntArray(w * h)
            for (i in px.indices) {
                val o = i * 4
                // Host gửi RGBA alpha thẳng; Bitmap ARGB_8888 của Android là premultiplied -> nhân sẵn để không viền trắng.
                val a = rgba[o + 3].toInt() and 0xFF
                val r = ((rgba[o].toInt() and 0xFF) * a + 127) / 255
                val g = ((rgba[o + 1].toInt() and 0xFF) * a + 127) / 255
                val b = ((rgba[o + 2].toInt() and 0xFF) * a + 127) / 255
                px[i] = (a shl 24) or (r shl 16) or (g shl 8) or b
            }
            val bmp = Bitmap.createBitmap(px, w, h, Bitmap.Config.ARGB_8888)
            _cursor.value = _cursor.value.copy(bitmap = bmp, hotX = hotX, hotY = hotY)
        } catch (t: Throwable) {
            RvLog.w("onCursorShape lỗi", t)
        }
    }

    fun onCursorPos(x: Int, y: Int, visible: Boolean) {
        _cursor.value = _cursor.value.copy(x = x.coerceIn(0, 65535), y = y.coerceIn(0, 65535), visible = visible)
    }

    /** Chế độ trackpad: dịch con trỏ cục bộ ngay (dx,dy là pixel của khung hình host) để không có độ trễ cảm nhận. */
    private fun onLocalCursorDelta(dx: Int, dy: Int) {
        val (w, h) = _streamSize.value
        if (w <= 0 || h <= 0) return
        val c = _cursor.value
        _cursor.value = c.copy(
            x = (c.x + dx * 65535f / w).toInt().coerceIn(0, 65535),
            y = (c.y + dy * 65535f / h).toInt().coerceIn(0, 65535),
            visible = true,
        )
    }

    private val _hud = MutableStateFlow(HudState())
    /** Số liệu FPS cho lớp phủ; chỉ được cập nhật khi [setHudEnabled](true). */
    val hud: StateFlow<HudState> = _hud
    @Volatile private var hudEnabled = false
    private val hudTick = object : Runnable {
        override fun run() {
            if (released || !hudEnabled) return
            val pres = presenter
            val (w, h) = _streamSize.value
            val dec = decoder
            val vh = videoHealth()
            _hud.value = HudState(
                stats = pres?.stats?.snapshot(System.nanoTime()) ?: com.remoteview.client.render.FrameStatsSnapshot(),
                decoderName = decoder?.info?.codecName ?: "-",
                width = w,
                height = h,
                dropped = pres?.droppedStale?.get() ?: 0L,
                rttMs = rttMs,
                decodeMs = decoder?.avgDecodeMs ?: 0f,
                bitrateKbps = bitrateKbps,
                lossPercent = lossPercent,
                predecodeDropped = dec?.framesDropped?.get() ?: 0L,
                decoderLost = dec?.framesLost?.get() ?: 0L,
                keyRequests = dec?.keyRequests?.get() ?: 0L,
                idrSent = vh.getOrElse(7) { 0L },
                gaps = vh.getOrElse(2) { 0L },
                lateDropped = vh.getOrElse(4) { 0L },
                corruptOrEvicted = vh.getOrElse(5) { 0L } + vh.getOrElse(6) { 0L },
            )
            mainHandler.postDelayed(this, HUD_INTERVAL_MS)
        }
    }

    /**
     * Bộ đếm sức khoẻ video của lõi Rust: [frames, keyframes, gaps, missing, late, corrupt, evicted, idrSent, idrResent]
     * (danh sách rỗng nếu lõi cũ chưa có hàm / chưa có phiên).
     */
    fun videoHealth(): List<Long> {
        val h = nativeHandle
        if (!NativeBridge.available || h == 0L) return emptyList()
        val raw = runCatching { NativeBridge.nativeGetVideoHealth(h) }.getOrNull().orEmpty()
        return raw.trim().split(' ').mapNotNull { it.toLongOrNull() }
    }

    /** Bật/tắt bộ đo FPS. Gọi từ main thread. */
    fun setHudEnabled(on: Boolean) {
        if (hudEnabled == on) return
        hudEnabled = on
        mainHandler.removeCallbacks(hudTick)
        if (on && !released) mainHandler.post(hudTick)
    }

    private val _streaming = MutableStateFlow(false)
    /** true khi decoder hiện tại đã xuất ít nhất một khung (UI dùng để ngừng tick gỡ lỗi / ẩn bảng chờ hình). */
    val streaming: StateFlow<Boolean> = _streaming

    private val _reconnecting = MutableStateFlow(false)
    /** true khi host im lặng (state 4) cho đến khi khung hình mới sau kết nối lại được giải mã: UI hiện lớp phủ "đang kết nối lại". */
    val reconnecting: StateFlow<Boolean> = _reconnecting
    /** Chặn các khung cũ còn sót trong pipeline MediaCodec tắt nhãn "đang kết nối lại" trước khi khung mới sau reconnect tới. */
    @Volatile private var reconnectFrameBarrier = false

    /** Cấu hình luồng do host báo (state 11). */
    private data class StreamConfig(
        val mime: String,
        val width: Int,
        val height: Int,
        val fps: Int,
        val bitrateKbps: Int = 0,
        val colorRange: Int? = null,
    )
    @Volatile private var streamConfig: StreamConfig? = null
    private val videoLock = Any()
    private var aoaFallbackChecks = 0
    private val aoaProbeInFlight = AtomicBoolean(false)
    private val aoaFallbackCheck: Runnable = object : Runnable {
        override fun run() {
            val cur = link as? AccessoryLink ?: return
            if (released || established || cur.bytesIn > 0L) return
            if (!aoaProbeInFlight.compareAndSet(false, true)) return
            val attempt = ++aoaFallbackChecks
            Thread({
                val adbLink = try {
                    AdbReverseLink.tryConnect(timeoutMs = 500)
                } finally {
                    aoaProbeInFlight.set(false)
                }
                mainHandler.post {
                    if (released || established || link !== cur || cur.bytesIn > 0L) {
                        adbLink?.close()
                        return@post
                    }
                    if (adbLink != null) {
                        RvLog.w("AOA: không nhận phản hồi (0 byte, lần kiểm tra #$attempt) nhưng phát hiện ADB reverse -> chuyển sang ADB reverse")
                        val cb = onAoaSilentFallback
                        if (cb != null) cb.invoke(adbLink) else adbLink.close()
                    } else if (attempt < AOA_FALLBACK_MAX_CHECKS) {
                        mainHandler.postDelayed(this, AOA_FALLBACK_RETRY_MS)
                    }
                }
            }, "rv-aoa-adb-probe").also { it.isDaemon = true; it.start() }
        }
    }
    @Volatile private var released = false
    /** true khi decoder hiện tại đã start() thành công (để StreamConfig cùng cấu hình vẫn dựng lại nếu lần trước hỏng). */
    @Volatile private var videoStarted = false
    /** Dự phòng cho host cũ không gửi StreamConfig: sau ESTABLISHED chờ tối đa [CONFIG_WAIT_MS] rồi dựng decoder mặc định. */
    private val configFallback = Runnable {
        val sf = surface
        if (!released && sf != null && streamConfig == null && !videoStarted) {
            RvLog.w("không có StreamConfig sau ${CONFIG_WAIT_MS}ms -> dựng decoder mặc định (host cũ)")
            startVideo(sf)
        }
    }

    // --- Tự phục hồi hình (không cần người dùng mở recents / tạo lại surface) ---
    // Lỗi gốc: host không còn IDR định kỳ (GOPS_PER_IDR=0) nên decoder vừa dựng/flush chỉ chờ đúng MỘT IDR
    // do yêu cầu một lần (nativeRequestKeyFrame). Nếu IDR đó mất / bị flush nuốt, decoder ở trạng thái
    // waitingForKey: mọi khung P bị bỏ ở LowLatencyDecoder.drainInputLocked, lastInputMs không cập nhật nên
    // StallWatchdog (chỉ chạy khi "input đang chảy") không bao giờ kích hoạt -> màn đen vô hạn. Tạo lại
    // surface (recents) chạy startVideo() -> yêu cầu IDR mới nên hình hiện lại.
    @Volatile private var healAttempts = 0
    private var healLastAttemptMs = 0L
    /** Mốc bắt đầu chờ hình: ESTABLISHED / startVideo / surface sẵn sàng (SystemClock.elapsedRealtime). */
    @Volatile private var healRefMs = 0L
    private val videoHeal = object : Runnable {
        override fun run() {
            if (released) return
            try {
                healTick()
                val now = SystemClock.elapsedRealtime()
                adpfIdleCheck(now)
                displayPinCheck(now)
            } catch (t: Throwable) {
                RvLog.w("videoHeal lỗi", t)
            }
            if (!released && surface != null) {
                mainHandler.postDelayed(this, if (decoder?.isWaitingForKey == true) KEY_WAIT_POLL_MS else HEAL_POLL_MS)
            }
        }
    }

    // Đang chờ keyframe: xin lại IDR với backoff 250/500/1000 ms (không bao giờ return sớm như nhánh "idle" bên dưới).
    private var keyWaitSinceMs = 0L
    private var keyWaitLastReqMs = 0L
    private var keyWaitReqs = 0

    private fun armVideoHeal() {
        healRefMs = SystemClock.elapsedRealtime()
        mainHandler.removeCallbacks(videoHeal)
        if (!released && surface != null) mainHandler.postDelayed(videoHeal, HEAL_POLL_MS)
        mainHandler.removeCallbacks(pinWatch)
        if (!released && surface != null && DYNAMIC_REFRESH_PIN) mainHandler.postDelayed(pinWatch, PIN_WATCH_MS)
    }

    /** Main thread. Backoff 2s, 4s, 8s, 16s, 16s...; mỗi lần đều ghi log. */
    private fun healTick() {
        val sf = surface ?: return
        if (!established || _reconnecting.value) return
        val now = SystemClock.elapsedRealtime()
        val dec = decoder
        val lastOut = if (videoStarted) dec?.lastOutputMs ?: 0L else 0L
        if (healAttempts > 0 && lastOut > healLastAttemptMs) {
            RvLog.i("tự phục hồi hình: đã có khung giải mã trở lại sau $healAttempts lần thử")
            healAttempts = 0
        }
        if (dec != null && videoStarted && dec.isWaitingForKey) {
            if (keyWaitSinceMs == 0L) { keyWaitSinceMs = now; keyWaitLastReqMs = now; keyWaitReqs = 0 }
            val gap = minOf(KEY_WAIT_BACKOFF_MIN_MS shl minOf(keyWaitReqs, 2), KEY_WAIT_BACKOFF_MAX_MS)
            if (now - keyWaitLastReqMs >= gap) {
                keyWaitLastReqMs = now
                keyWaitReqs++
                val h = nativeHandle
                RvLog.w("chờ keyframe ${now - keyWaitSinceMs}ms (lần xin lại #$keyWaitReqs) -> xin IDR")
                if (NativeBridge.available && h != 0L) NativeBridge.nativeRequestKeyFrame(h)
            }
            // Chờ quá lâu mà vẫn không có IDR: rơi xuống nhánh tự phục hồi bên dưới (dựng lại decoder).
            if (now - keyWaitSinceMs < HEAL_FIRST_MS * 2) return
        } else {
            keyWaitSinceMs = 0L
        }
        // Khi host đang gửi ít frame (--idle-fps) hoặc video đang pause (không có input mới chờ giải mã),
        // không tự flush/dựng lại decoder.
        if (dec != null && videoStarted && dec.framesOut.get() > 0L && dec.lastInputMs <= lastOut && dec?.isWaitingForKey != true) {
            return
        }
        val ref = maxOf(lastOut, healRefMs, healLastAttemptMs)
        val need = if (healAttempts == 0) HEAL_FIRST_MS else minOf(HEAL_FIRST_MS shl minOf(healAttempts, 3), HEAL_MAX_MS)
        val stalled = now - ref
        if (stalled < need) return
        healAttempts++
        healLastAttemptMs = now
        val n = healAttempts
        val info = "decoder=${dec?.info?.codecName ?: "chưa dựng"} started=$videoStarted " +
            "cfg=${streamConfig?.let { "${it.width}x${it.height}@${it.fps}" } ?: "chưa có"} " +
            "framesSubmitted=${dbgFramesSubmitted.get()} in=${dec?.framesIn?.get() ?: 0} out=${dec?.framesOut?.get() ?: 0} " +
            "dropped=${dec?.framesDropped?.get() ?: 0}"
        if (dec == null || !videoStarted || n >= 2) {
            RvLog.w("tự phục hồi hình #$n: ${stalled}ms không có khung giải mã ($info) -> dựng lại decoder + presenter trên surface hiện tại")
            startVideo(sf)
        } else {
            RvLog.w("tự phục hồi hình #$n: ${stalled}ms không có khung giải mã ($info) -> flush decoder + xin IDR")
            presenter?.clear()
            dec.flush()
            val h = nativeHandle
            if (NativeBridge.available && h != 0L) NativeBridge.nativeRequestKeyFrame(h)
        }
    }

    private var view: RemoteSurfaceView? = null
    private var capture: PointerCaptureController? = null
    @Volatile private var decoder: LowLatencyDecoder? = null
    private var presenter: FramePresenter? = null
    private var watchdog: StallWatchdog? = null
    @Volatile private var adpf: AdpfSession? = null
    @Volatile private var adpfLastFrameMs = 0L
    @Volatile private var adpfHasSeenFrame = false
    private val adpfPolicyLock = Any()
    private val adpfIdlePolicy = AdpfIdlePolicy()
    private val adpfReopenPending = AtomicBoolean(false)

    /** Benchmark do host điều khiển (STATE_BENCH): ghi decode/present/nhiệt/pin/Wi-Fi theo pha rồi gửi JSON lên host. */
    private val bench = HostBench(activity, object : HostBench.Env {
        override val nativeHandle: Long get() = this@SessionController.nativeHandle
        override fun decoderInfo() = decoder?.info
        override fun adpfActive() = adpf?.isActive == true
        override fun rttMs() = this@SessionController.rttMs
        override fun lossPercent() = this@SessionController.lossPercent
        override fun presentedCount() = presenter?.presented?.get() ?: 0L
        override fun droppedCount() = presenter?.droppedStale?.get() ?: 0L
        override fun predecodeDroppedCount() = decoder?.framesDropped?.get() ?: 0L
        override fun decoderLostCount() = decoder?.framesLost?.get() ?: 0L
        override fun keyRequestCount() = decoder?.keyRequests?.get() ?: 0L
        override fun videoHealth() = this@SessionController.videoHealth()
    })
    private var surface: Surface? = null
    @Volatile private var effectiveFps = baseFps
    @Volatile private var currentQuality = settings.qualityPercent
    @Volatile private var lastLogUploadReqMs = 0L
    @Volatile private var lastDropNoHandleMs = 0L

    val liveQuality: Int get() = currentQuality
    val liveFps: Int get() = effectiveFps

    // --- Số liệu gỡ lỗi ---
    @Volatile private var dbgState = -1
    @Volatile private var dbgMessage = ""
    @Volatile private var dbgLastError = ""
    @Volatile private var dbgEstablishedAt = 0L
    @Volatile private var dbgHandshake = "chưa mở liên kết"
    private val dbgFramesSubmitted = AtomicLong()

    fun debugSnapshot(): DebugSnapshot {
        val l = link
        val aoa = l as? AccessoryLink
        val lan = lanTarget
        val h = nativeHandle
        var bi = l?.bytesIn ?: 0L
        var bo = l?.bytesOut ?: 0L
        var di = l?.datagramsIn ?: 0L
        var do_ = l?.datagramsOut ?: 0L
        var err = dbgLastError
        if (l == null && lan != null && NativeBridge.available && h != 0L) {
            val raw = runCatching { NativeBridge.nativeGetLanStats(h) }.getOrNull().orEmpty()
            val bar = raw.indexOf('|')
            if (bar > 0) {
                val nums = raw.substring(0, bar).split(' ')
                if (nums.size >= 4) {
                    bi = nums[0].toLongOrNull() ?: bi
                    bo = nums[1].toLongOrNull() ?: bo
                    di = nums[2].toLongOrNull() ?: di
                    do_ = nums[3].toLongOrNull() ?: do_
                }
                val sockErr = raw.substring(bar + 1)
                if (sockErr.isNotEmpty() && err.isEmpty()) {
                    err = sockErr
                }
            }
        }
        return DebugSnapshot(
            linkType = l?.name ?: lan?.let { "LAN ($it)" } ?: "-",
            linkOpen = l?.isOpen == true || (lan != null && h != 0L),
            aoaOpened = if (aoa == null) "-" else if (aoa.fdOpened) "có" else if (aoa.permissionGranted) "đang mở" else "chờ quyền",
            bytesIn = bi,
            bytesOut = bo,
            datagramsIn = di,
            datagramsOut = do_,
            handshake = dbgHandshake,
            nativeState = dbgState,
            nativeMessage = dbgMessage,
            nativeHandle = h,
            decoderName = decoder?.info?.codecName ?: "-",
            framesSubmitted = dbgFramesSubmitted.get(),
            framesDecoded = decoder?.framesOut?.get() ?: 0,
            lastError = err,
            establishedAtMs = dbgEstablishedAt,
            rttMs = rttMs,
            decodeMs = decoder?.avgDecodeMs ?: 0f,
            bitrateKbps = bitrateKbps,
            lossPercent = lossPercent,
        )
    }

    fun recordError(msg: String) { dbgLastError = msg; RvLog.e("phiên: $msg") }

    fun onAudio(data: ByteArray, codec: Int) { audio?.submit(data, codec) }

    fun bindView(v: RemoteSurfaceView) {
        view = v
        v.bind(touch, stylus, keyboard, directTouch)
        capture = PointerCaptureController(v, sink) { dx, dy -> onLocalCursorDelta(dx, dy) }.also { it.enable() }
    }

    /** Đóng một handle native tuần tự trên thread nền (không chặn UI thread, không rò rỉ handle). */
    private fun disconnectHandleAsync(h: Long) {
        if (h == 0L || !NativeBridge.available) return
        synchronized(disconnectLock) {
            val prev = pendingDisconnectThread
            val t = Thread({
                if (prev != null && prev !== Thread.currentThread()) {
                    try { prev.join(NATIVE_DISCONNECT_WAIT_MS) } catch (_: InterruptedException) {}
                }
                try {
                    NativeBridge.nativeDisconnect(h)
                } catch (t: Throwable) {
                    RvLog.w("nativeDisconnect($h) lỗi", t)
                }
            }, "rv-native-disconnect").also { it.isDaemon = true }
            pendingDisconnectThread = t
            t.start()
        }
    }

    /** Chờ phiên native cũ đóng hẳn (trên thread nền mở link) để không rò gói/STATE_CLOSED sang link mới. */
    private fun awaitPendingDisconnect() {
        val t = synchronized(disconnectLock) { pendingDisconnectThread } ?: return
        if (t !== Thread.currentThread()) {
            try { t.join(NATIVE_DISCONNECT_WAIT_MS) } catch (_: InterruptedException) {}
        }
    }

    /**
     * Gắn liên kết USB (AOA / ADB reverse): datagram vào -> Rust, Rust ra -> liên kết.
     * Khi liên kết mở, chờ handle cũ đóng hẳn rồi tạo phiên native với caps trong Hello.
     */
    fun attachLink(l: DatagramLink, otpOverride: String? = null) {
        if (released) {
            l.close()
            return
        }
        mainHandler.removeCallbacks(aoaFallbackCheck)
        aoaFallbackChecks = 0
        val prevLink: DatagramLink?
        val prevHandle: Long
        val expectedGen: Long
        synchronized(linkStateLock) {
            if (released) {
                l.close()
                return
            }
            prevLink = link
            if (prevLink != null && prevLink !== l) {
                prevHandle = nativeHandleAtomic.getAndSet(0L)
                nativeGeneration.incrementAndGet()
            } else {
                prevHandle = 0L
            }
            activeOtpOverride = otpOverride
            link = l
            expectedGen = nativeGeneration.get()
        }
        if (prevLink != null && prevLink !== l) {
            NativeBridge.clearDatagramSender(prevLink)
            prevLink.listener = null
            prevLink.close()
        }
        if (prevHandle != 0L) {
            disconnectHandleAsync(prevHandle)
        }
        RvLog.i("attachLink: ${l.name}, native=${NativeBridge.available}, otp=${if ((otpOverride ?: otp) != null) "tự động" else "PIN lưu"}")
        l.listener = object : DatagramLink.Listener {
            override fun onOpen() {
                // Chờ handle cũ dừng hẳn TRƯỚC khi gắn datagramSender mới và tạo handle mới ->
                // tuyệt đối không để gói bắt tay cũ của AOA (handle=1) lọt sang socket ADB (handle=2).
                awaitPendingDisconnect()
                val stillActive = synchronized(linkStateLock) {
                    !released && link === l && l.isOpen && nativeGeneration.get() == expectedGen
                }
                if (!stillActive) {
                    RvLog.i("liên kết ${l.name} mở sau khi đã bị thay thế/đóng -> bỏ qua")
                    return
                }
                RvLog.i("liên kết ${l.name} đã mở -> tạo phiên native")
                if (!NativeBridge.available) {
                    recordError("librv_core.so chưa nạp, không thể bắt tay")
                    dbgHandshake = "không có lõi native"
                    return
                }
                // Gắn datagramSender theo từng liên kết (owner = l) ngay trước nativeConnectLink.
                NativeBridge.setDatagramSender(l) { bytes ->
                    if (released || !NativeBridge.isDatagramSenderOwner(l)) return@setDatagramSender
                    val ok = l.send(bytes)
                    if (!ok) RvLog.w("datagramSender(${l.name}): liên kết từ chối ${bytes.size}B")
                }
                val h = try {
                    NativeBridge.nativeConnectLink(helloJson)
                } catch (t: Throwable) {
                    NativeBridge.clearDatagramSender(l)
                    if (released || link !== l) return
                    recordError("nativeConnectLink ném lỗi: ${t.javaClass.simpleName}: ${t.message}")
                    dbgHandshake = "lỗi native"
                    onNativeFailed?.invoke(t.message)
                    return
                }
                var replacedHandle = 0L
                val commitOk = synchronized(linkStateLock) {
                    if (released || link !== l || !l.isOpen || nativeGeneration.get() != expectedGen) {
                        false
                    } else {
                        replacedHandle = nativeHandleAtomic.getAndSet(h)
                        true
                    }
                }
                if (replacedHandle != 0L) {
                    disconnectHandleAsync(replacedHandle)
                }
                if (!commitOk) {
                    NativeBridge.clearDatagramSender(l)
                    RvLog.w("nativeConnectLink trả handle=$h sau khi liên kết ${l.name} đã bị thay thế/đóng -> hủy trên nền")
                    disconnectHandleAsync(h)
                    return
                }
                RvLog.i("nativeConnectLink -> handle=$h")
                if (h == 0L) {
                    NativeBridge.clearDatagramSender(l)
                    recordError("nativeConnectLink trả 0 (hello/OTP không hợp lệ?)")
                    dbgHandshake = "native từ chối tạo phiên"
                    onNativeFailed?.invoke("lõi từ chối tạo phiên (OTP?)")
                } else {
                    dbgHandshake = "đã tạo phiên, chờ host trả lời Hello"
                    if (l is AccessoryLink) {
                        mainHandler.removeCallbacks(aoaFallbackCheck)
                        mainHandler.postDelayed(aoaFallbackCheck, AOA_FALLBACK_INITIAL_MS)
                    }
                }
            }
            override fun onDatagram(data: ByteArray) {
                if (released || link !== l) return
                val h = nativeHandle
                if (NativeBridge.available && h != 0L) {
                    try { NativeBridge.nativePushDatagram(h, data) } catch (t: Throwable) {
                        recordError("nativePushDatagram: ${t.message}")
                    }
                } else {
                    val now = SystemClock.elapsedRealtime()
                    if (now - lastDropNoHandleMs >= 2000L) {
                        lastDropNoHandleMs = now
                        RvLog.w("datagram ${data.size}B tới khi chưa có phiên native (handle=$h) -> bỏ")
                    }
                }
            }
            override fun onClosed(reason: String?) {
                // Liên kết cũ (đã bị onLinkLost thay thế) đóng muộn: không phải sự kiện của phiên hiện tại.
                if (released || link !== l) return
                NativeBridge.clearDatagramSender(l)
                RvLog.w("liên kết ${l.name} đóng: ${reason ?: "-"}")
                if (reason != null) dbgLastError = reason
                dbgHandshake = "liên kết đã đóng"
                onLinkClosed?.invoke(reason)
            }
        }
        l.start()
    }

    /**
     * Mất liên kết USB (đổi vai trò sạc USB-C làm thiết bị liệt kê lại, rút/cắm...): GIỮ decoder, surface,
     * khung hình cuối; chỉ bỏ liên kết + phiên native cũ và bật lớp phủ "Đang nối lại…". Sau đó
     * MainActivity gọi [attachLink] với liên kết mới; ESTABLISHED sẽ flush decoder và xin IDR (đã có sẵn).
     * Gọi từ main thread.
     */
    fun onLinkLost(reason: String?) {
        if (released) return
        RvLog.w("usb: mất liên kết (${reason ?: "-"}) -> giữ phiên, chờ nối lại")
        mainHandler.removeCallbacks(aoaFallbackCheck)
        aoaFallbackChecks = 0
        val old: DatagramLink?
        val oldHandle: Long
        synchronized(linkStateLock) {
            old = link
            link = null
            nativeGeneration.incrementAndGet()
            oldHandle = nativeHandleAtomic.getAndSet(0L)
        }
        established = false
        dbgHandshake = "mất liên kết USB, đang nối lại"
        reconnectFrameBarrier = true
        _reconnecting.value = true
        old?.let {
            NativeBridge.clearDatagramSender(it)
            it.listener = null
            it.close()
        }
        NativeBridge.clearDatagramSender(this)
        disconnectHandleAsync(oldHandle)
    }

    /**
     * Kết nối qua mạng LAN (UDP trực tiếp tới [target]) bằng lõi Rust.
     * Dùng [otp] đã truyền vào constructor (gửi trong [helloJson]).
     */
    fun connectLan(target: String) {
        if (released) return
        lanTarget = target
        RvLog.i("connectLan: target=$target, native=${NativeBridge.available}, otp=${if (otp != null) "đã nhập" else "PIN lưu"}")
        if (!NativeBridge.available) {
            val msg = "librv_core.so chưa nạp, không thể kết nối LAN"
            recordError(msg)
            dbgHandshake = "không có lõi native"
            onNativeFailed?.invoke(msg)
            return
        }
        dbgHandshake = "đang kết nối LAN ($target)"
        // Socket UDP phải đi qua Wi-Fi dù mạng mặc định đang là dữ liệu di động (Wi-Fi không có Internet).
        RvLog.i("LAN: ${com.remoteview.client.net.LanNet.bindForLan(activity, target.substringBeforeLast(':', target).trim('[', ']'))}")
        com.remoteview.client.net.LanNet.logPermissions(activity, "connectLan")
        val expectedGen = synchronized(linkStateLock) { nativeGeneration.incrementAndGet() }
        val h = try {
            NativeBridge.nativeConnect(target, helloJson)
        } catch (t: Throwable) {
            if (released) return
            recordError("nativeConnect ném lỗi: ${t.javaClass.simpleName}: ${t.message}")
            dbgHandshake = "lỗi native"
            onNativeFailed?.invoke(t.message ?: "lỗi nativeConnect")
            return
        }
        var replaced = 0L
        val commitOk = synchronized(linkStateLock) {
            if (released || nativeGeneration.get() != expectedGen) {
                false
            } else {
                replaced = nativeHandleAtomic.getAndSet(h)
                true
            }
        }
        if (replaced != 0L) disconnectHandleAsync(replaced)
        if (!commitOk) {
            disconnectHandleAsync(h)
            return
        }
        RvLog.i("nativeConnect($target) -> handle=$h")
        if (h == 0L) {
            recordError("nativeConnect trả 0 (địa chỉ hoặc PIN không hợp lệ?)")
            dbgHandshake = "native từ chối tạo phiên LAN"
            onNativeFailed?.invoke("không thể kết nối tới $target")
        } else {
            dbgHandshake = "đã gửi Hello tới $target"
        }
    }

    /** Gắn số liệu socket UDP (gói vào/ra, lỗi cuối) và gợi ý quyền vào thông báo lỗi LAN để biết lỗi nằm ở đâu. */
    private fun withLanDiagnostics(message: String?): String? {
        if (lanTarget == null) return message
        val h = nativeHandle
        val raw = if (NativeBridge.available && h != 0L) runCatching { NativeBridge.nativeGetLanStats(h) }.getOrNull().orEmpty() else ""
        val bar = raw.indexOf('|')
        val nums = if (bar > 0) raw.substring(0, bar).split(' ') else emptyList()
        val sockErr = if (bar >= 0) raw.substring(bar + 1) else ""
        val sb = StringBuilder(message ?: "kết nối thất bại")
        if (nums.size >= 4) sb.append(" [gói ra=${nums[3]}, gói vào=${nums[2]}${if (sockErr.isNotEmpty()) ", lỗi socket: $sockErr" else ""}]")
        com.remoteview.client.net.LanNet.permissionHint(activity)?.let { sb.append(' ').append(it) }
        return sb.toString()
    }

    /** Yêu cầu host đổi chất lượng (1..100) và FPS trực tiếp trong phiên đang chạy (fps <= 0 giữ nguyên). */
    fun applyStreamQuality(quality: Int, fps: Int) {
        val h = nativeHandle
        val q = quality.coerceIn(1, 100)
        val f = if (fps > 0) fps.coerceIn(15, 240) else 0
        currentQuality = q
        if (f > 0) {
            val maxHz = DisplayCaps.nativeDisplay(activity).refreshHz
            val nextFps = DisplayCaps.resolveTargetFps(f, maxHz)
            val fpsChanged = nextFps != effectiveFps
            effectiveFps = nextFps
            if (fpsChanged) {
                surface?.let { DisplayLock.applyFrameRate(it, effectiveFps.toFloat()) }
            }
            adpf?.updateTarget(effectiveFps)
        }
        if (NativeBridge.available && h != 0L) {
            NativeBridge.nativeSetStreamQuality(h, q, 0, 0, f)
        }
    }

    // ---------------------------------------------------------------- bàn phím tự bật

    private val _textFocus = MutableStateFlow(TextFocusState())
    /** Ô nhập chữ đang focus trên host (để cuộn khung hình khỏi bị bàn phím che). */
    val textFocus: StateFlow<TextFocusState> = _textFocus

    private val _kbPanel = MutableStateFlow(KbPanel.NONE)
    /** Panel bàn phím trong app đang hiện (SYSTEM = IME hệ thống + thanh phím đặc biệt). */
    val kbPanel: StateFlow<KbPanel> = _kbPanel

    /** true nếu bàn phím hiện hiện tại do host tự bật (chỉ khi đó mới tự ẩn). */
    private var kbAutoShown = false
    private val _oskOpen = MutableStateFlow(false)
    /** Windows OSK (chế độ WINDOWS_OSK) đang mở trên laptop. */
    val oskOpen: StateFlow<Boolean> = _oskOpen
    private var oskShown: Boolean
        get() = _oskOpen.value
        set(v) { _oskOpen.value = v }

    private fun kbModeForShow(): KeyboardMode =
        if (settings.keyboardMode == KeyboardMode.OFF) KeyboardMode.SYSTEM_PLUS_BAR else settings.keyboardMode

    /** Host báo ô nhập chữ đổi focus (main thread). Mật khẩu: vẫn bật bàn phím (Winlogon/UAC). */
    private fun onTextFocus(f: TextFocusState) {
        _textFocus.value = f
        if (f.active) {
            if (settings.autoKeyboard && settings.keyboardMode != KeyboardMode.OFF && !keyboardShown() &&
                !(settings.noAutoKbWithExternal && externalKeyboardPresent())
            ) {
                showKeyboard(settings.keyboardMode, auto = true)
            }
        } else if (kbAutoShown) {
            hideKeyboard()
        }
    }

    private val hostExternalKb = java.util.concurrent.atomic.AtomicBoolean(false)
    private val hardKb = com.remoteview.client.input.HardKeyboardWatcher(activity) { now ->
        RvLog.i("bàn phím vật lý trên thiết bị: ${if (now) "đã gắn" else "đã rút"}")
    }.also { it.start(); RvLog.i("bàn phím vật lý trên thiết bị: ${if (it.present) "có" else "không"}") }

    /** Có bàn phím rời (trên Android hoặc trên laptop): không tự bật bàn phím ảo (vẫn bật tay bằng nút). */
    private fun externalKeyboardPresent(): Boolean = hardKb.present || hostExternalKb.get()

    private fun onHostExternalKeyboard(present: Boolean) {
        if (hostExternalKb.getAndSet(present) != present) {
            RvLog.i("laptop báo bàn phím rời: ${if (present) "có" else "không"}")
        }
    }

    private fun keyboardShown(): Boolean = _kbPanel.value != KbPanel.NONE || oskShown

    fun showKeyboard(mode: KeyboardMode, auto: Boolean) {
        kbAutoShown = auto
        when (mode) {
            KeyboardMode.CUSTOM -> {
                view?.hideSoftKeyboard()
                _kbPanel.value = KbPanel.CUSTOM
            }
            KeyboardMode.WINDOWS_OSK -> {
                val h = nativeHandle
                if (NativeBridge.available && h != 0L) NativeBridge.nativeShowWindowsKeyboard(h, true)
                oskShown = true
            }
            else -> {
                _kbPanel.value = KbPanel.SYSTEM
                view?.showSoftKeyboard()
            }
        }
    }

    fun hideKeyboard() {
        kbAutoShown = false
        if (_kbPanel.value == KbPanel.SYSTEM) view?.hideSoftKeyboard()
        _kbPanel.value = KbPanel.NONE
        if (oskShown) {
            oskShown = false
            val h = nativeHandle
            if (NativeBridge.available && h != 0L) NativeBridge.nativeShowWindowsKeyboard(h, false)
        }
        mods.releaseAll()
    }

    /** Nút bàn phím thủ công trong lớp phủ phiên. */
    fun toggleSoftKeyboard() {
        if (keyboardShown()) hideKeyboard() else showKeyboard(kbModeForShow(), auto = false)
    }

    fun onWindowFocusChanged(hasFocus: Boolean) = capture?.onWindowFocusChanged(hasFocus)

    // --- Khoá tần số quét động (LTPO) ---
    // preferredDisplayModeId ghim cứng 120 Hz có thể chặn LTPO hạ tần số khi nội dung chậm/tĩnh. Chỉ ghim khi tốc độ
    // khung giải mã thật sự cao; bỏ ghim khi thấp kéo dài (host có sàn FPS khi tĩnh). Mọi chuyển đổi đều ghi log.
    @Volatile private var refreshPinned = false
    private var pinOutSeen = 0L
    private var pinSampleMs = 0L
    private var pinLastChangeMs = 0L
    private var pinLowSinceMs = 0L

    private fun displayPinCheck(now: Long) {
        if (!DYNAMIC_REFRESH_PIN || surface == null || !videoStarted) return
        val dec = decoder ?: return
        val out = dec.framesOut.get()
        // Không bao giờ hạ/bỏ ghim trước khi khung hình đầu tiên thực sự được giải mã.
        if (out <= 0L) return
        if (pinSampleMs == 0L || out < pinOutSeen) { pinSampleMs = now; pinOutSeen = out; return }
        val dt = now - pinSampleMs
        if (dt < 400) return
        val rate = (out - pinOutSeen) * 1000f / dt
        pinSampleMs = now
        pinOutSeen = out
        if (rate < PIN_LOW_FPS) {
            if (pinLowSinceMs == 0L) pinLowSinceMs = now
        } else {
            pinLowSinceMs = 0L
        }
        if (now - pinLastChangeMs < PIN_MIN_HOLD_MS) return
        if (refreshPinned && pinLowSinceMs != 0L && now - pinLowSinceMs >= PIN_IDLE_MS && DisplayLock.canUnlockRefresh()) {
            unpinRefresh(now, "rate=${"%.1f".format(rate)} fps < $PIN_LOW_FPS trong ${now - pinLowSinceMs}ms", byGap = false)
        } else if (!refreshPinned && rate >= PIN_HIGH_FPS) {
            pinRefresh(now, "rate=${"%.1f".format(rate)} fps")
        }
    }

    /** Main thread. Bỏ ghim mode (LTPO tự hạ tần số). Tôn trọng vùng bảo vệ khởi động & hysteresis của [DisplayLock]. */
    private fun unpinRefresh(now: Long, why: String, byGap: Boolean) {
        if (!refreshPinned || released) return
        if (!DisplayLock.unlockRefresh(activity)) return
        surface?.let { DisplayLock.releaseFrameRate(it) }
        refreshPinned = false
        pinUnlockedByGap = byGap
        pinLastChangeMs = now
        RvLog.i("display: BỎ ghim mode ($why) -> ${DisplayLock.describe(activity)}")
        mainHandler.postDelayed({ if (!released) RvLog.i("display: sau 1s ${DisplayLock.describe(activity)}") }, 1000)
    }

    /** Main thread. Ghim lại mode refresh cao nhất. */
    private fun pinRefresh(now: Long, why: String) {
        pinRepinPosted.set(false)
        if (refreshPinned || released || surface == null) return
        DisplayLock.lockHighestRefresh(activity)
        surface?.let { DisplayLock.applyFrameRate(it, effectiveFps.toFloat()) }
        refreshPinned = true
        pinUnlockedByGap = false
        pinLastChangeMs = now
        pinLowSinceMs = 0L
        RvLog.i("display: GHIM lại mode ($why) -> ${DisplayLock.describe(activity)}")
    }

    // Tĩnh thật: không khung mới nào >= PIN_GAP_MS (sau khi đã hết vùng bảo vệ khởi động / hysteresis của DisplayLock)
    // -> bỏ ghim mode; ghim lại ngay khung kế tiếp hoặc cụm khung dày.
    @Volatile private var lastFrameOutMs = 0L
    @Volatile private var pinUnlockedByGap = false
    private val pinRepinPosted = AtomicBoolean(false)
    private val pinRing = LongArray(4)          // chỉ thread callback codec đụng vào
    private var pinRingIdx = 0

    private val pinWatch = object : Runnable {
        override fun run() {
            if (released || surface == null) return
            try {
                val now = SystemClock.elapsedRealtime()
                val last = lastFrameOutMs
                if (DYNAMIC_REFRESH_PIN && refreshPinned && videoStarted && last != 0L &&
                    now - last >= PIN_GAP_MS && DisplayLock.canUnlockRefresh()
                ) {
                    unpinRefresh(now, "không có khung mới ${now - last}ms >= ${PIN_GAP_MS}ms", byGap = true)
                }
            } catch (t: Throwable) {
                RvLog.w("pinWatch lỗi", t)
            }
            mainHandler.postDelayed(this, PIN_WATCH_MS)
        }
    }

    /** Thread callback codec, mỗi khung giải mã xong: ghim lại tức thì sau lúc tĩnh / khi có cụm khung dày. */
    private fun onFrameForPin() {
        if (!DYNAMIC_REFRESH_PIN) return
        val now = SystemClock.elapsedRealtime()
        lastFrameOutMs = now
        pinRing[pinRingIdx] = now
        pinRingIdx = (pinRingIdx + 1) and 3
        if (refreshPinned) return
        val oldest = pinRing[pinRingIdx]
        val burst = oldest != 0L && now - oldest <= PIN_BURST_MS
        if ((pinUnlockedByGap || burst) && pinRepinPosted.compareAndSet(false, true)) {
            val why = if (pinUnlockedByGap) "khung mới sau lúc tĩnh" else "cụm 4 khung trong ${now - oldest}ms"
            mainHandler.post { pinRefresh(SystemClock.elapsedRealtime(), why) }
        }
    }

    /**
     * (Tạo lại) phiên ADPF cho các luồng đường video: rv-codec (MediaCodec callback) + rv-session và rv-udp-recv (Rust).
     * Tái dùng phiên hiện có nếu tập TID không đổi (tránh đóng/mở HintSession liên tục).
     */
    private fun refreshAdpf() {
        if (released || surface == null) return
        val tids = LinkedHashSet<Int>()
        decoder?.codecThreadTid?.takeIf { it > 0 }?.let { tids.add(it) }
        if (NativeBridge.available && nativeHandle != 0L) {
            runCatching { NativeBridge.nativeGetThreadIds() }.getOrNull()?.forEach { if (it > 0) tids.add(it) }
        }
        if (tids.isEmpty()) tids.add(Process.myTid())
        val tidArray = tids.toIntArray()
        val existing = adpf
        if (existing != null && existing.isActive && existing.matchesThreads(tidArray)) {
            existing.updateTarget(effectiveFps)
            return
        }
        adpf = null
        existing?.close()
        adpf = AdpfSession(activity, tidArray, effectiveFps)
        adpfLastFrameMs = SystemClock.elapsedRealtime()
        synchronized(adpfPolicyLock) { adpfIdlePolicy.reset() }
        RvLog.i("adpf: đăng ký tids=$tids active=${adpf?.isActive} targetMs=${AdpfSession.targetNs(effectiveFps) / 1_000_000f}")
    }

    /** Main thread, mỗi nhịp heal: chỉ đóng ADPF sau 15 s tĩnh hoàn toàn (không bao giờ thrash mỗi 2 s). */
    private fun adpfIdleCheck(now: Long) {
        val a = adpf ?: return
        if (!adpfIdlePolicy.shouldClose(now, adpfLastFrameMs, a.isActive, adpfHasSeenFrame)) return
        a.close()
        adpf = null
        synchronized(adpfPolicyLock) { adpfIdlePolicy.onClosed(now) }
        RvLog.i("adpf: đóng (không có khung ${now - adpfLastFrameMs}ms)")
    }

    fun onSurfaceReady(s: Surface) {
        surface = s
        DisplayLock.lockHighestRefresh(activity)
        refreshPinned = true
        pinUnlockedByGap = false
        lastFrameOutMs = 0L
        pinSampleMs = 0L
        pinLowSinceMs = 0L
        pinOutSeen = 0L
        DisplayLock.applyFrameRate(s, effectiveFps.toFloat())
        DisplayLock.notifyStreamConfigured()

        // Chỉ dựng decoder khi đã biết cấu hình luồng; chưa có thì chờ STATE_STREAM_CONFIG (hoặc dự phòng).
        if (streamConfig != null) startVideo(s) else armConfigFallback()
        healAttempts = 0
        armVideoHeal()
        if (adpf == null) refreshAdpf()

        if (settings.audioEnabled && audio == null) audio = AudioPlayer().also { it.start() }
    }

    private fun armConfigFallback() {
        mainHandler.removeCallbacks(configFallback)
        if (established && surface != null && streamConfig == null) {
            mainHandler.postDelayed(configFallback, CONFIG_WAIT_MS)
        }
    }

    /** Dựng decoder + presenter + watchdog theo [streamConfig] (nếu có) hoặc kích thước màn hình. */
    private fun startVideo(s: Surface) {
      synchronized(videoLock) {
        stopVideo()
        DisplayLock.notifyStreamConfigured()
        pinSampleMs = 0L
        pinLowSinceMs = 0L
        pinOutSeen = 0L
        val cfg = streamConfig
        val (dw, dh) = decodeSize()
        val w = cfg?.width ?: dw
        val h = cfg?.height ?: dh
        val fps = cfg?.fps ?: effectiveFps
        val keyFrame = {
            val handle = nativeHandle
            if (NativeBridge.available && handle != 0L) NativeBridge.nativeRequestKeyFrame(handle)
        }
        val dec = LowLatencyDecoder(
            w, h, fps,
            DecoderPolicy(settings.codec, settings.allowAv1, settings.hardwareDecode, forcedMime = cfg?.mime),
            object : LowLatencyDecoder.Listener {
                override fun onKeyFrameNeeded() = keyFrame()
                override fun onFatal(reason: String) {
                    RvLog.e("decoder fatal: $reason")
                    dbgLastError = reason
                }
            },
            colorRange = cfg?.colorRange,
        )
        // Không hạ tần số quét nhân tạo khi tĩnh — để SurfaceFlinger và LTPO/PSR phần cứng tự tối ưu.
        val pres = FramePresenter(
            dec,
            if (settings.directPresent) FramePresenter.Mode.DIRECT else FramePresenter.Mode.CHOREOGRAPHER,
            onIdleChanged = null,
        )
        pres.onPresented = { ts -> bench.onPresented(ts) }
        dec.onBeforeReset = { pres.clear() }
        dec.onOutputSizeChanged = { outW, outH ->
            if (outW > 0 && outH > 0) {
                _streamSize.value = outW to outH
            }
        }
        _streaming.value = false
        dec.onOutput = { index, ptsUs ->
            if (!_streaming.value) _streaming.value = true
            onFrameForPin()
            if (established && _reconnecting.value && !reconnectFrameBarrier) {
                _reconnecting.value = false
            }
            pres.onOutput(index, ptsUs)
        }
        dec.onDecodeTiming = { decodeUs ->
            bench.onDecode(decodeUs)
            val handle = nativeHandle
            if (NativeBridge.available && handle != 0L) {
                NativeBridge.nativeReportDecodeUs(handle, decodeUs)
            }
        }
        decoder = dec
        presenter = pres
        val started = dec.start(s)
        videoStarted = started
        RvLog.i(
            "decoder start=$started name=${dec.info?.codecName} tier=${dec.info?.tierLabel ?: "-"} " +
                "hwPref=${settings.hardwareDecode} direct=${settings.directPresent} ${w}x$h@$fps tid=${dec.codecThreadTid}",
        )
        healRefMs = SystemClock.elapsedRealtime()
        if (!started) dbgLastError = "decoder không khởi động được"
        if (started) {
            // Đăng ký các luồng thực sự tốn CPU (rv-session, rv-udp-recv, rv-codec) vào ADPF.
            refreshAdpf()
            // Frame tới trước khi decoder sẵn sàng đã bị bỏ: xin keyframe để không bị đen.
            keyFrame()
            watchdog = StallWatchdog(object : StallWatchdog.Host {
                override val lastInputMs get() = dec.lastInputMs
                override val lastOutputMs get() = dec.lastOutputMs
                override val codecFramesIn get() = dec.codecFramesIn
                override val codecFramesOut get() = dec.codecFramesOut
                override val hasPendingOutput get() = dec.hasPendingOutput
                override fun flushDecoder() { pres.clear(); dec.flush() }
                override fun recreateDecoder() { pres.clear(); dec.recreate(escalate = true) }
                override fun requestKeyFrame() = keyFrame()
            }).also { it.start() }
        }
      }
    }

    private fun stopVideo() {
      synchronized(videoLock) {
        videoStarted = false
        _streaming.value = false
        watchdog?.stop(); watchdog = null
        presenter?.stop(); presenter = null
        decoder?.stop(); decoder = null
      }
    }

    private fun parseStreamConfig(msg: String?): StreamConfig? {
        if (msg == null) return null
        val m = Regex("""^\s*(\w+)\s+(\d+)x(\d+)@(\d+)""").find(msg) ?: return null
        val mime = when (m.groupValues[1].lowercase()) {
            "h264" -> MimeTypes.AVC
            "hevc" -> MimeTypes.HEVC
            "av1" -> MimeTypes.AV1
            else -> return null
        }
        val w = m.groupValues[2].toIntOrNull() ?: return null
        val h = m.groupValues[3].toIntOrNull() ?: return null
        val fps = m.groupValues[4].toIntOrNull() ?: return null
        if (w <= 0 || h <= 0 || fps <= 0) return null
        val kbps = Regex("""\b(\d+)\s*kbps\b""", RegexOption.IGNORE_CASE).find(msg)?.groupValues?.get(1)?.toIntOrNull() ?: 0
        // Tuỳ chọn (host mới): "... range=full|limited". Host cũ không gửi -> null (decoder theo VUI trong bitstream).
        val range = Regex("""\brange=(full|limited)\b""").find(msg)?.groupValues?.get(1)?.let {
            if (it == "full") android.media.MediaFormat.COLOR_RANGE_FULL else android.media.MediaFormat.COLOR_RANGE_LIMITED
        }
        return StreamConfig(mime, w, h, fps, bitrateKbps = kbps, colorRange = range)
    }

    /**
     * Callback từ thread "rv-session" của Rust (không có Looper): mọi thứ đụng decoder/presenter/UI
     * phải chạy trên main thread (Choreographer cần Looper), nên chuyển sang main và lọc theo thế hệ handle
     * để `STATE_CLOSED` muộn từ handle cũ (vd AOA) không bao giờ làm hỏng trạng thái của handle mới (ADB).
     */
    fun onNativeState(state: Int, message: String?) {
        val gen = nativeGeneration.get()
        if (Looper.myLooper() == Looper.getMainLooper()) {
            if (!released && gen == nativeGeneration.get()) handleNativeState(state, message)
        } else {
            mainHandler.post {
                if (!released && gen == nativeGeneration.get()) handleNativeState(state, message)
            }
        }
    }

    private fun handleNativeState(state: Int, message: String?) {
        RvLog.i("native state=$state msg=${message ?: ""}")
        dbgState = state
        dbgMessage = message ?: ""
        when (state) {
            NativeBridge.STATE_CONNECTING -> dbgHandshake = "đang bắt tay"
            NativeBridge.STATE_CLOSED -> { established = false; dbgHandshake = "đã đóng" }
            NativeBridge.STATE_FAILED -> { established = false; dbgHandshake = "thất bại"; dbgLastError = message ?: "native FAILED" }
            NativeBridge.STATE_DISCONNECTED -> { established = false; dbgHandshake = "host im lặng" }
            NativeBridge.STATE_ESTABLISHED -> {
                if (_reconnecting.value) {
                    // Nối lại: giữ lớp phủ "đang kết nối lại" qua ESTABLISHED tới khi khung hình mới giải mã xong.
                    reconnectFrameBarrier = true
                    presenter?.clear()
                    decoder?.flush()
                }
                established = true
                healRefMs = SystemClock.elapsedRealtime()
                dbgHandshake = "đã bắt tay"
                if (dbgEstablishedAt == 0L) dbgEstablishedAt = SystemClock.elapsedRealtime()
            }
        }
        when (state) {
            NativeBridge.STATE_FAILED -> onNativeFailed?.invoke(withLanDiagnostics(message))
            NativeBridge.STATE_DISCONNECTED -> {
                link?.clearWriteQueue()
                reconnectFrameBarrier = true
                _reconnecting.value = true
            }
            NativeBridge.STATE_ESTABLISHED -> {
                mainHandler.removeCallbacks(aoaFallbackCheck)
                val h = nativeHandle
                if (NativeBridge.available && h != 0L) NativeBridge.nativeRequestKeyFrame(h)
                armConfigFallback()
                if (surface != null && videoStarted) refreshAdpf() // TID luồng Rust đã có sau nativeConnect
                audioRouteMonitor?.let { mon ->
                    if (NativeBridge.available && h != 0L) {
                        runCatching { NativeBridge.nativeSetMicRoute(h, mon.isHeadset) }
                    }
                }
                onEstablished?.invoke()
            }
            NativeBridge.STATE_DISPLAY_CONFIG -> {
                // Chỉ dùng làm tỉ lệ tạm khi chưa có StreamConfig.
                if (streamConfig == null) {
                    val m = Regex("""(\d+)\s*x\s*(\d+)""").find(message ?: "")
                    val w = m?.groupValues?.get(1)?.toIntOrNull() ?: 0
                    val h = m?.groupValues?.get(2)?.toIntOrNull() ?: 0
                    if (w > 0 && h > 0) _streamSize.value = w to h
                }
            }
            NativeBridge.STATE_STREAM_CONFIG -> {
                val cfg = parseStreamConfig(message) ?: return
                val old = streamConfig
                streamConfig = cfg
                _streamSize.value = cfg.width to cfg.height
                val s = surface ?: return
                mainHandler.removeCallbacks(configFallback)
                val dec = decoder
                val bitrateBps = cfg.bitrateKbps.coerceAtMost(Int.MAX_VALUE / 1000) * 1000
                // Cùng MIME, kích thước và colorRange (chỉ đổi FPS / bitrate): cập nhật tại chỗ KHÔNG dựng lại MediaCodec!
                if (videoStarted && dec != null && dec.onVideoConfig(cfg.mime, cfg.width, cfg.height, cfg.fps, bitrateBps, cfg.colorRange)) {
                    if (old?.fps != cfg.fps) {
                        DisplayLock.applyFrameRate(s, cfg.fps.toFloat())
                        adpf?.updateTarget(cfg.fps)
                    }
                    return
                }
                DisplayLock.notifyStreamConfigured()
                startVideo(s)
            }
            NativeBridge.STATE_EXTERNAL_KEYBOARD -> onHostExternalKeyboard(message?.trim() == "1")
            NativeBridge.STATE_BENCH -> bench.onCommand(message)
            NativeBridge.STATE_TEXT_FOCUS -> TextFocusState.parse(message)?.let { onTextFocus(it) }
            NativeBridge.STATE_LOG_REQUEST -> {
                val h = nativeHandle
                val now = SystemClock.elapsedRealtime()
                if (h != 0L && NativeBridge.available && now - lastLogUploadReqMs >= LOG_UPLOAD_MIN_INTERVAL_MS) {
                    lastLogUploadReqMs = now
                    Thread({
                        val ok = LogShare.upload(h)
                        if (ok) {
                            RvLog.i("host yêu cầu log -> đã gửi lên máy tính")
                        } else {
                            RvLog.w("host yêu cầu log -> gửi thất bại")
                        }
                    }, "rv-log-host-req").also { it.isDaemon = true; it.start() }
                }
            }
        }
    }

    /**
     * Gọi từ thread `rv-session` của Rust. [data] là direct ByteBuffer bọc thẳng bộ nhớ Rust, CHỈ hợp lệ trong hàm này
     * (decoder copy ngay vào input buffer của MediaCodec).
     */
    fun submitFrame(data: ByteBuffer, ptsUs: Long, flags: Int) {
        dbgFramesSubmitted.incrementAndGet()
        val dec = decoder ?: return
        if (established && reconnectFrameBarrier) {
            reconnectFrameBarrier = false
        }
        val t0 = System.nanoTime()
        val traceId = RvTrace.id(ptsUs)
        RvTrace.begin(RvTrace.JNI_SUBMIT, traceId)
        dec.submit(
            data, ptsUs,
            isKeyFrame = (flags and NativeBridge.FLAG_KEYFRAME) != 0,
            isCodecConfig = (flags and NativeBridge.FLAG_CONFIG) != 0,
        )
        RvTrace.end(RvTrace.JNI_SUBMIT, traceId)
        // ADPF: báo thời gian CPU thật xử lý một khung (copy vào codec + queue), không phải độ trễ pipeline giải mã.
        val a = adpf
        val nowMs = SystemClock.elapsedRealtime()
        adpfLastFrameMs = nowMs
        if (!adpfHasSeenFrame) adpfHasSeenFrame = true
        if (a != null) {
            a.report(System.nanoTime() - t0)
        } else if (videoStarted && !released) {
            val shouldReopen = synchronized(adpfPolicyLock) { adpfIdlePolicy.onFrameWhileClosed(nowMs) }
            if (shouldReopen && adpfReopenPending.compareAndSet(false, true)) {
                // Đã đóng vì tĩnh lâu và xuất hiện cụm khung chuyển động trở lại -> mở lại trên main thread.
                mainHandler.post {
                    adpfReopenPending.set(false)
                    if (!released && adpf == null && videoStarted) refreshAdpf()
                }
            }
        }
    }

    // ---------------------------------------------------------------- Virtual Microphone

    /** Callback từ thread `rv-session` của Rust khi host gửi `MIC_CONFIG (0x16)`. */
    fun onMicConfig(
        enabled: Boolean,
        bitrateKbps: Int,
        lowDelay: Boolean,
        fec: Boolean,
        dtx: Boolean,
        aecMode: Int,
    ) {
        val gen = nativeGeneration.get()
        val cfg = MicConfig(
            enabled = enabled,
            bitrateKbps = bitrateKbps,
            lowDelay = lowDelay,
            fec = fec,
            dtx = dtx,
            aecMode = aecMode,
        )
        if (Looper.myLooper() == Looper.getMainLooper()) {
            if (!released && gen == nativeGeneration.get()) handleMicConfig(cfg)
        } else {
            mainHandler.post {
                if (!released && gen == nativeGeneration.get()) handleMicConfig(cfg)
            }
        }
    }

    /** Callback từ thread `rv-session` của Rust khi host gửi `MIC_TELEMETRY (0x18)`. */
    fun onMicTelemetry(lossPermille: Int, jitterMs: Int) {
        if (released) return
        _micState.value = _micState.value.copy(
            lossPermille = lossPermille,
            jitterMs = jitterMs,
        )
    }

    /** Kết quả xin quyền `RECORD_AUDIO` từ [com.remoteview.client.MainActivity]. */
    fun onMicPermissionResult(audioGranted: Boolean) {
        if (released) return
        if (audioGranted) {
            val cfg = lastMicConfig
            if (cfg != null && cfg.enabled && !micUserStopped) {
                handleMicConfig(cfg)
            }
        } else {
            RvLog.w("mic: người dùng từ chối quyền RECORD_AUDIO")
            val msg = "Chưa cấp quyền ghi âm (RECORD_AUDIO) trên Android"
            _micState.value = _micState.value.copy(state = MicCapture.STATE_ERROR, message = msg)
            sendMicStateToNative(MicCapture.STATE_ERROR, msg)
        }
    }

    /** Gọi từ `MainActivity.onResume()`: kích hoạt Foreground Service nếu mic đang chờ While-In-Use. */
    fun onActivityResumed() {
        if (released) return
        val cap = micCapture
        if (cap != null && cap.isRunning && !RemoteViewSessionService.isRunning) {
            RemoteViewSessionService.startOrUpdate(
                context = activity,
                isActivityResumed = true,
                muted = micMuted,
                pausedByOs = _micState.value.state == MicCapture.STATE_PAUSED_BY_OS,
                isHeadset = audioRouteMonitor?.isHeadset == true,
            )
        }
    }

    /** Tắt/bật tiếng micro nhanh (từ thông báo hoặc UI). */
    fun toggleMuteMic() {
        if (released) return
        micMuted = !micMuted
        micCapture?.setMuted(micMuted)
        _micState.value = _micState.value.copy(muted = micMuted)
        if (RemoteViewSessionService.isRunning) {
            RemoteViewSessionService.startOrUpdate(
                context = activity,
                isActivityResumed = isActivityResumed(),
                muted = micMuted,
                pausedByOs = _micState.value.state == MicCapture.STATE_PAUSED_BY_OS,
                isHeadset = audioRouteMonitor?.isHeadset == true,
            )
        }
    }

    /** Người dùng bấm "Tắt mic" trên thông báo: dừng thu âm và báo `MicState::Off` lên host. */
    fun stopMicFromUser() {
        if (released) return
        micUserStopped = true
        stopMicInternal(reason = "Đã tắt mic từ thông báo Android")
    }

    private fun handleMicConfig(cfg: MicConfig) {
        RvLog.i(
            "mic: nhận MicConfig enabled=${cfg.enabled} bitrate=${cfg.bitrateKbps}kbps " +
                "lowDelay=${cfg.lowDelay} fec=${cfg.fec} dtx=${cfg.dtx} aecMode=${cfg.aecMode}",
        )
        lastMicConfig = cfg
        _micState.value = _micState.value.copy(aecMode = cfg.aecMode)
        if (!cfg.enabled) {
            micUserStopped = false
            stopMicInternal(reason = "")
            return
        }
        micUserStopped = false
        val hasAudioPerm = ContextCompat.checkSelfPermission(activity, Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED
        if (!hasAudioPerm) {
            if (!micPermissionRequested) {
                micPermissionRequested = true
                RvLog.i("mic: chưa có quyền RECORD_AUDIO -> yêu cầu người dùng cấp quyền")
                onRequestMicPermission?.invoke()
            } else {
                val msg = "Chưa cấp quyền ghi âm (RECORD_AUDIO) trên Android"
                _micState.value = _micState.value.copy(state = MicCapture.STATE_ERROR, message = msg)
                sendMicStateToNative(MicCapture.STATE_ERROR, msg)
            }
            return
        }

        val monitor = audioRouteMonitor ?: AudioRouteMonitor(activity) { isHeadset ->
            mainHandler.post {
                if (released) return@post
                _micState.value = _micState.value.copy(isHeadset = isHeadset)
                val h = nativeHandle
                if (NativeBridge.available && h != 0L) {
                    runCatching { NativeBridge.nativeSetMicRoute(h, isHeadset) }
                }
                if (RemoteViewSessionService.isRunning) {
                    RemoteViewSessionService.startOrUpdate(
                        context = activity,
                        isActivityResumed = isActivityResumed(),
                        muted = micMuted,
                        pausedByOs = _micState.value.state == MicCapture.STATE_PAUSED_BY_OS,
                        isHeadset = isHeadset,
                    )
                }
                val cur = _micState.value
                if (cur.state != MicCapture.STATE_OFF) {
                    sendMicStateToNative(cur.state, cur.message)
                }
            }
        }.also {
            audioRouteMonitor = it
            it.start()
        }

        val isHeadset = monitor.isHeadset
        _micState.value = _micState.value.copy(isHeadset = isHeadset)
        val h = nativeHandle
        if (NativeBridge.available && h != 0L) {
            runCatching { NativeBridge.nativeSetMicRoute(h, isHeadset) }
        }

        RemoteViewSessionService.actionListener = micServiceListener
        RemoteViewSessionService.startOrUpdate(
            context = activity,
            isActivityResumed = isActivityResumed(),
            muted = micMuted,
            pausedByOs = false,
            isHeadset = isHeadset,
        )

        val existing = micCapture
        if (existing == null) {
            val cap = MicCapture(
                context = activity,
                onPcmFrame = { pcm, len ->
                    val handle = nativeHandle
                    if (!released && NativeBridge.available && handle != 0L) {
                        runCatching { NativeBridge.nativePushMicPcm(handle, pcm, len) }
                    }
                },
                onStateChanged = { state, msg ->
                    mainHandler.post {
                        if (!released) onMicCaptureStateChanged(state, msg)
                    }
                },
            )
            micCapture = cap
            if (!cap.start(cfg.aecMode, micMuted)) {
                micCapture = null
                RemoteViewSessionService.stop(activity)
            }
        } else {
            if (!existing.isRunning) {
                existing.start(cfg.aecMode, micMuted)
            } else {
                existing.updateAecMode(cfg.aecMode)
            }
        }
    }

    private fun onMicCaptureStateChanged(state: Int, message: String) {
        val pausedByOs = state == MicCapture.STATE_PAUSED_BY_OS
        val muted = state == MicCapture.STATE_MUTED || micMuted
        _micState.value = _micState.value.copy(
            state = state,
            muted = muted,
            message = message,
        )
        sendMicStateToNative(state, message)
        if (state == MicCapture.STATE_OFF || state == MicCapture.STATE_ERROR) {
            RemoteViewSessionService.stop(activity)
        } else if (RemoteViewSessionService.isRunning || isActivityResumed()) {
            RemoteViewSessionService.startOrUpdate(
                context = activity,
                isActivityResumed = isActivityResumed(),
                muted = muted,
                pausedByOs = pausedByOs,
                isHeadset = audioRouteMonitor?.isHeadset == true,
            )
        }
    }

    private fun sendMicStateToNative(state: Int, message: String) {
        val h = nativeHandle
        if (!NativeBridge.available || h == 0L) return
        val inputKind = AudioRouteClassifier.inputKindForRoute(audioRouteMonitor?.isHeadset == true)
        runCatching { NativeBridge.nativeSendMicState(h, state, inputKind, message) }
            .onFailure { RvLog.w("mic: nativeSendMicState lỗi", it) }
    }

    private fun stopMicInternal(reason: String) {
        val hadMic = micCapture != null || audioRouteMonitor != null || RemoteViewSessionService.isRunning
        micCapture?.stop(reason)
        micCapture = null
        audioRouteMonitor?.stop()
        audioRouteMonitor = null
        if (RemoteViewSessionService.actionListener === micServiceListener) {
            RemoteViewSessionService.actionListener = null
        }
        RemoteViewSessionService.stop(activity)
        _micState.value = _micState.value.copy(state = MicCapture.STATE_OFF, message = reason)
        if (hadMic) {
            sendMicStateToNative(MicCapture.STATE_OFF, reason)
        }
    }

    /** Activity ra nền (onStop): dừng âm thanh (surface bị hủy -> video cũng dừng); Virtual Mic chạy tiếp qua FGS nếu đang bật. */
    fun onAppBackground() {
        audio?.stop(); audio = null
    }

    /** Activity trở lại (onStart): mở lại âm thanh nếu đã có surface; nếu chưa thì onSurfaceReady sẽ mở. */
    fun onAppForeground() {
        if (!released && surface != null && settings.audioEnabled && audio == null) {
            audio = AudioPlayer().also { it.start() }
        }
    }

    fun onSurfaceDestroyed() {
        mainHandler.removeCallbacks(configFallback)
        mainHandler.removeCallbacks(videoHeal)
        mainHandler.removeCallbacks(pinWatch)
        stopVideo()
        adpf?.close(); adpf = null
        adpfHasSeenFrame = false
        synchronized(adpfPolicyLock) { adpfIdlePolicy.reset() }
        val sf = surface
        surface = null
        refreshPinned = false
        sf?.let { DisplayLock.releaseFrameRate(it, force = true) }
        DisplayLock.unlockRefresh(activity, force = true)
        DisplayLock.reset()
    }

    fun release() {
        released = true
        established = false
        runCatching { displayManager?.unregisterDisplayListener(displayListener) }
        bench.shutdown()
        mods.releaseAll()
        hardKb.stop()
        mainHandler.removeCallbacksAndMessages(null)
        stopMicInternal(reason = "")
        onSurfaceDestroyed()
        audio?.stop(); audio = null
        val oldLink: DatagramLink?
        val oldHandle: Long
        synchronized(linkStateLock) {
            oldLink = link
            link = null
            nativeGeneration.incrementAndGet()
            oldHandle = nativeHandleAtomic.getAndSet(0L)
        }
        oldLink?.let {
            NativeBridge.clearDatagramSender(it)
            it.listener = null
            it.close()
        }
        NativeBridge.clearDatagramSender(this)
        disconnectHandleAsync(oldHandle)
        capture?.disable(); capture = null
        view = null
    }

    /** Kích thước giải mã khởi tạo = màn hình gốc x tỉ lệ (số chẵn). */
    private fun decodeSize(): Pair<Int, Int> {
        val nd = DisplayCaps.nativeDisplay(activity)
        val k = settings.resolutionPercent.coerceIn(25, 100) / 100f
        fun even(v: Float) = ((v.toInt() / 2) * 2).coerceAtLeast(2)
        return even(nd.width * k) to even(nd.height * k)
    }

    @Suppress("unused")
    private fun ctx(): Context = activity

    private companion object {
        const val CONFIG_WAIT_MS = 1500L
        const val HEAL_POLL_MS = 500L
        const val KEY_WAIT_POLL_MS = 250L
        const val KEY_WAIT_BACKOFF_MIN_MS = 250L
        const val KEY_WAIT_BACKOFF_MAX_MS = 1000L
        const val HEAL_FIRST_MS = 2000L
        const val HEAL_MAX_MS = 16000L
        const val HUD_INTERVAL_MS = 500L
        /** false = luôn ghim 120 Hz như trước (dùng để A/B đo LTPO). */
        const val DYNAMIC_REFRESH_PIN = true
        const val PIN_LOW_FPS = 45f
        const val PIN_HIGH_FPS = 70f
        const val PIN_IDLE_MS = 2_500L
        const val PIN_MIN_HOLD_MS = DisplayLock.DEFAULT_MIN_HOLD_MS
        /** Không khung mới >= ngần này (sau vùng bảo vệ khởi động) -> tĩnh thật: bỏ ghim mode. */
        const val PIN_GAP_MS = 2_000L
        const val PIN_WATCH_MS = 200L
        /** >= 4 khung trong khoảng này (~> 50 fps) -> ghim lại tức thì. */
        const val PIN_BURST_MS = 60L
        const val LOG_UPLOAD_MIN_INTERVAL_MS = 3000L
        const val AOA_FALLBACK_INITIAL_MS = 3500L
        const val AOA_FALLBACK_RETRY_MS = 4000L
        const val AOA_FALLBACK_MAX_CHECKS = 3
        const val NATIVE_DISCONNECT_WAIT_MS = 1500L
    }
}
