package com.remoteview.client

import android.util.Log
import androidx.annotation.Keep
import com.remoteview.client.input.InputSink
import com.remoteview.client.input.MouseButtonId
import com.remoteview.client.input.RemoteInput
import java.nio.ByteBuffer

/**
 * Giao diện JNI tới lõi Rust (`librv_core.so`, crate `crates/android-core`): phiên Noise/E2EE, ghép gói video (FEC),
 * đóng gói input, và đường âm thanh 2 chiều (giải mã Opus chiều xuống cho AEC3 + nén Opus chiều lên cho Virtual Mic).
 * Mỗi hàm `external` khớp một symbol `Java_com_remoteview_client_NativeBridge_<tên>`.
 * CI build bằng cargo-ndk -> app/src/main/jniLibs/arm64-v8a/librv_core.so.
 * Hỗ trợ cả đường USB ([nativeConnectLink]) và đường LAN UDP ([nativeConnect]).
 * Frame video đi qua direct ByteBuffer bọc thẳng bộ nhớ Rust (không cấp phát ByteArray mỗi khung).
 */
@Keep
object NativeBridge {

    private const val TAG = "RvNative"

    /** Rust gọi ngược vào đây (từ thread của nó). */
    @Keep
    interface Callbacks {
        /**
         * Frame Annex-B đã ghép đủ. flags: bit0 = keyframe, bit1 = codec config.
         * [data] là direct ByteBuffer bọc bộ nhớ Rust: CHỈ hợp lệ trong lúc hàm này chạy, phải copy xong trước khi trả về
         * và không được giữ tham chiếu.
         */
        fun onVideoFrame(data: ByteBuffer, ptsUs: Long, flags: Int)
        fun onConnectionState(state: Int, message: String?)
        fun onHostDiscovered(name: String, address: String)
        fun onStats(rttMs: Float, bitrateKbps: Int, lossPercent: Float)

        /** Gói âm thanh từ host. codec: 0 = PCM s16le 48 kHz stereo, 1 = Opus. Mặc định bỏ qua. */
        fun onAudioPacket(data: ByteArray, ptsUs: Long, codec: Int) {}

        /** Hình con trỏ của host (RGBA 8888 không nhân alpha, w*h*4 byte); hotX/hotY là điểm nóng trong ảnh. */
        fun onCursorShape(w: Int, h: Int, hotX: Int, hotY: Int, rgba: ByteArray) {}

        /** Vị trí con trỏ host, x,y chuẩn hóa 0..65535 trên khung hình video. */
        fun onCursorPos(x: Int, y: Int, visible: Boolean) {}

        /** Cấu hình Virtual Microphone do Windows host gửi (`MIC_CONFIG 0x16`). */
        fun onMicConfig(
            enabled: Boolean,
            bitrateKbps: Int,
            lowDelay: Boolean,
            fec: Boolean,
            dtx: Boolean,
            aecMode: Int,
        ) {}

        /** Thống kê mất gói / jitter chiều lên của micro từ Windows host (`MIC_TELEMETRY 0x18`). */
        fun onMicTelemetry(lossPermille: Int, jitterMs: Int) {}
    }

    const val FLAG_KEYFRAME = 1
    const val FLAG_CONFIG = 2

    /** Mã state của [Callbacks.onConnectionState]. */
    const val STATE_CONNECTING = 0
    const val STATE_ESTABLISHED = 1
    const val STATE_CLOSED = 2
    const val STATE_FAILED = 3
    /** Host im lặng 5 s; lõi tự bắt tay lại, state 1 sẽ đến khi nối lại được. */
    const val STATE_DISCONNECTED = 4
    const val STATE_DISPLAY_CONFIG = 10
    /** message = "<codec> WxH@fps <kbps>kbps", codec: h264|hevc|av1. */
    const val STATE_STREAM_CONFIG = 11
    /** Host yêu cầu client gửi file log mới nhất lên máy tính. */
    const val STATE_LOG_REQUEST = 12
    /** Ô nhập chữ trên Windows nhận/mất focus; message = "<active> <x> <y> <w> <h> <password>" (0..65535). */
    const val STATE_TEXT_FOCUS = 13
    /** Laptop có bàn phím rời (USB/Bluetooth); message = "1" | "0". */
    const val STATE_EXTERNAL_KEYBOARD = 14
    /** Host điều khiển benchmark; message = "<action> <phase> <secs>" (1=start 2=phase 3=stop 4=cancel). */
    const val STATE_BENCH = 15

    @Volatile var callbacks: Callbacks? = null

    /** false nếu chưa có librv_core.so: UI vẫn chạy, mọi lệnh native thành no-op. */
    val available: Boolean = try {
        System.loadLibrary("rv_core")
        true
    } catch (e: UnsatisfiedLinkError) {
        Log.w(TAG, "librv_core.so chưa có: ${e.message}")
        false
    }

    // --- Phiên (handle là con trỏ/ID do Rust cấp) ---
    external fun nativeConnect(target: String, configJson: String): Long
    external fun nativeDisconnect(handle: Long)
    /** Trả `"<bytesIn> <bytesOut> <dgramsIn> <dgramsOut>|<lastError>"` cho phiên LAN UDP (rỗng nếu không phải LAN). */
    external fun nativeGetLanStats(handle: Long): String
    /**
     * Bộ đếm sức khoẻ luồng video của lõi Rust: `"<frames> <keyframes> <gaps> <missing> <late> <corrupt> <evicted>
     * <idrSent> <idrResent>"` (rỗng nếu handle không hợp lệ / lõi cũ chưa có hàm này -> UnsatisfiedLinkError, luôn bọc runCatching).
     */
    external fun nativeGetVideoHealth(handle: Long): String
    /** Linux TID `[rv-session, rv-udp-recv]` của lõi Rust (0 = không có) để đăng ký ADPF. */
    external fun nativeGetThreadIds(): IntArray
    external fun nativePauseVideo(handle: Long, paused: Boolean)
    external fun nativeRequestKeyFrame(handle: Long)
    external fun nativeSetBitrate(handle: Long, kbps: Int)
    external fun nativeSetMaxFps(handle: Long, fps: Int)
    /** Báo thời gian giải mã MediaCodec thực tế (microsecond) để lõi gửi qua FeedbackStats. */
    external fun nativeReportDecodeUs(handle: Long, decodeUs: Int)
    /** Yêu cầu host đổi chất lượng/độ phân giải/FPS trong phiên (width/height = 0 giữ nguyên). */
    external fun nativeSetStreamQuality(handle: Long, quality: Int, width: Int, height: Int, fps: Int)

    // --- Virtual Microphone (Android Mic -> Windows 11) ---
    /** Đẩy 1 khung PCM 16-bit mono 48 kHz ([len] = 480 mẫu = 10 ms) sang lõi Rust (AEC3 + Opus + gửi). */
    external fun nativePushMicPcm(handle: Long, pcm16: ShortArray, len: Int)
    /** Báo tuyến tai nghe ([isHeadset] = true -> bypass software AEC3). */
    external fun nativeSetMicRoute(handle: Long, isHeadset: Boolean)
    /** Gửi gói `MIC_STATE (0x17)` báo trạng thái micro lên Windows host. */
    external fun nativeSendMicState(handle: Long, state: Int, inputKind: Int, message: String)

    // --- Liên kết datagram qua USB (AOA / ADB reverse): Kotlin chuyển byte, Rust lo giao thức ---
    /**
     * Tạo phiên chạy trên liên kết datagram do Kotlin cấp (thay vì tự mở socket).
     * [helloJson] chứa caps gửi trong Hello (độ phân giải gốc, tần số quét, cảm ứng, âm thanh...).
     * [helloJson] cũng mang `"otp"` (PIN ghép đôi với host). Trả 0 nếu lỗi (PIN sai định dạng...).
     * Gói gửi đi được Rust trả ngược qua [onSendDatagramFromNative].
     */
    external fun nativeConnectLink(helloJson: String): Long
    /** Đẩy một datagram nhận từ liên kết USB vào lõi Rust. */
    external fun nativePushDatagram(handle: Long, data: ByteArray)

    // --- Khám phá LAN (mDNS) ---
    external fun nativeStartDiscovery()
    external fun nativeStopDiscovery()

    // --- Mạng: Network.getNetworkHandle() để Rust bind socket vào đường di động/USB ---
    external fun nativeSetCellularNetwork(networkHandle: Long)

    // --- Input (Rust tự đóng gói + mã hóa) ---
    external fun nativeSendKey(handle: Long, scanCode: Int, extended: Boolean, down: Boolean)
    external fun nativeSendText(handle: Long, text: String)
    external fun nativeSendMouseAbs(handle: Long, nx: Float, ny: Float)
    external fun nativeSendMouseRel(handle: Long, dx: Int, dy: Int)
    external fun nativeSendMouseButton(handle: Long, button: Int, down: Boolean)
    external fun nativeSendWheel(handle: Long, horizontal: Int, vertical: Int)
    external fun nativeSendPen(
        handle: Long, nx: Float, ny: Float, pressure: Int, tiltX: Int, tiltY: Int,
        inRange: Boolean, inContact: Boolean, barrel: Boolean, eraser: Boolean,
    )
    external fun nativeSendSas(handle: Long)
    /** Yêu cầu host mở/đóng bàn phím cảm ứng Windows (TabTip/osk). */
    external fun nativeShowWindowsKeyboard(handle: Long, show: Boolean)
    /**
     * Cảm ứng đa điểm (không phải chuột). x,y tuyệt đối chuẩn hóa 0..65535; phase theo
     * [com.remoteview.client.input.TouchPhase] ordinal (DOWN, MOVE, UP, CANCEL); pressure 0..1024.
     */
    external fun nativeSendTouch(handle: Long, id: Int, x: Int, y: Int, phase: Int, pressure: Int)

    /** Gửi file log (UTF-8) lên máy tính qua phiên đang mở; [name] là tên file đề xuất. Trả true nếu đã gửi. */
    external fun nativeUploadLog(handle: Long, name: String, data: ByteArray): Boolean

    private val senderLock = Any()
    private var senderOwner: Any? = null
    @Volatile private var activeDatagramSender: ((ByteArray) -> Unit)? = null

    /** Rust yêu cầu gửi một datagram ra liên kết USB; gắn kèm [owner] để phiên cũ không ghi đè hoặc xóa link phiên mới. */
    fun setDatagramSender(owner: Any, sender: (ByteArray) -> Unit) {
        synchronized(senderLock) {
            senderOwner = owner
            activeDatagramSender = sender
        }
    }

    /** Gỡ datagramSender chỉ khi [owner] vẫn là chủ sở hữu hiện tại. */
    fun clearDatagramSender(owner: Any) {
        synchronized(senderLock) {
            if (senderOwner === owner) {
                senderOwner = null
                activeDatagramSender = null
            }
        }
    }

    /** Kiểm tra [owner] có đang sở hữu datagramSender hay không. */
    fun isDatagramSenderOwner(owner: Any): Boolean = synchronized(senderLock) { senderOwner === owner }

    // --- Hàm Rust gọi ngược (qua JNI) để đẩy dữ liệu lên Kotlin ---
    @JvmStatic @Keep
    fun onVideoFrameDirectFromNative(data: ByteBuffer, ptsUs: Long, flags: Int) {
        callbacks?.onVideoFrame(data, ptsUs, flags)
    }

    @JvmStatic @Keep
    fun onConnectionStateFromNative(state: Int, message: String?) {
        callbacks?.onConnectionState(state, message)
    }

    @JvmStatic @Keep
    fun onHostDiscoveredFromNative(name: String, address: String) {
        callbacks?.onHostDiscovered(name, address)
    }

    @JvmStatic @Keep
    fun onSendDatagramFromNative(data: ByteArray) {
        activeDatagramSender?.invoke(data)
    }

    @JvmStatic @Keep
    fun onAudioFromNative(data: ByteArray, ptsUs: Long, codec: Int) {
        callbacks?.onAudioPacket(data, ptsUs, codec)
    }

    @JvmStatic @Keep
    fun onCursorShapeFromNative(w: Int, h: Int, hotX: Int, hotY: Int, rgba: ByteArray) {
        callbacks?.onCursorShape(w, h, hotX, hotY, rgba)
    }

    @JvmStatic @Keep
    fun onCursorPosFromNative(x: Int, y: Int, visible: Boolean) {
        callbacks?.onCursorPos(x, y, visible)
    }

    @JvmStatic @Keep
    fun onStatsFromNative(rttMs: Float, bitrateKbps: Int, lossPercent: Float) {
        callbacks?.onStats(rttMs, bitrateKbps, lossPercent)
    }

    @JvmStatic @Keep
    fun onMicConfigFromNative(
        enabled: Boolean,
        bitrateKbps: Int,
        lowDelay: Boolean,
        fec: Boolean,
        dtx: Boolean,
        aecMode: Int,
    ) {
        callbacks?.onMicConfig(enabled, bitrateKbps, lowDelay, fec, dtx, aecMode)
    }

    @JvmStatic @Keep
    fun onMicTelemetryFromNative(lossPermille: Int, jitterMs: Int) {
        callbacks?.onMicTelemetry(lossPermille, jitterMs)
    }
}

/** Đẩy [RemoteInput] sang Rust; no-op khi chưa có thư viện native hoặc chưa có phiên. */
class NativeInputSink(private val handleProvider: () -> Long) : InputSink {
    override fun send(event: RemoteInput) {
        val h = handleProvider()
        if (!NativeBridge.available || h == 0L) return
        when (event) {
            is RemoteInput.MouseMoveAbs -> NativeBridge.nativeSendMouseAbs(h, event.nx, event.ny)
            is RemoteInput.MouseMoveRel -> NativeBridge.nativeSendMouseRel(h, event.dx, event.dy)
            is RemoteInput.MouseButton -> NativeBridge.nativeSendMouseButton(h, event.button.ordinal, event.down)
            is RemoteInput.MouseWheel -> NativeBridge.nativeSendWheel(h, event.horizontal, event.vertical)
            is RemoteInput.Key -> NativeBridge.nativeSendKey(h, event.scanCode, event.extended, event.down)
            is RemoteInput.Text -> NativeBridge.nativeSendText(h, event.text)
            is RemoteInput.Pen -> NativeBridge.nativeSendPen(
                h, event.nx, event.ny, event.pressure, event.tiltX, event.tiltY,
                event.inRange, event.inContact, event.barrelButton, event.eraser,
            )
            is RemoteInput.Touch -> NativeBridge.nativeSendTouch(
                h, event.id, event.x, event.y, event.phase.ordinal, event.pressure,
            )
            RemoteInput.SecureAttention -> NativeBridge.nativeSendSas(h)
        }
    }

    @Suppress("unused")
    private val buttonOrder = MouseButtonId.values() // thứ tự ordinal = LEFT, RIGHT, MIDDLE, X1, X2 (hợp đồng với Rust)
}
