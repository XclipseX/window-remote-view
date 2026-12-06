package com.remoteview.client.session

/** Ảnh chụp trạng thái phiên cho lớp phủ gỡ lỗi. */
data class DebugSnapshot(
    val linkType: String = "-",
    val linkOpen: Boolean = false,
    val aoaOpened: String = "-",
    val bytesIn: Long = 0,
    val bytesOut: Long = 0,
    val datagramsIn: Long = 0,
    val datagramsOut: Long = 0,
    val handshake: String = "-",
    val nativeState: Int = -1,
    val nativeMessage: String = "",
    val nativeHandle: Long = 0,
    val decoderName: String = "-",
    val framesSubmitted: Long = 0,
    val framesDecoded: Long = 0,
    val lastError: String = "",
    /** SystemClock.elapsedRealtime() lúc state ESTABLISHED lần đầu; 0 nếu chưa. */
    val establishedAtMs: Long = 0,
    val rttMs: Float = 0f,
    val decodeMs: Float = 0f,
    val bitrateKbps: Int = 0,
    val lossPercent: Float = 0f,
)

/** Số liệu cho bộ đo FPS trong phiên (cập nhật ~2 lần/giây). */
data class HudState(
    val stats: com.remoteview.client.render.FrameStatsSnapshot = com.remoteview.client.render.FrameStatsSnapshot(),
    val decoderName: String = "-",
    val width: Int = 0,
    val height: Int = 0,
    /** Số khung giải mã xong nhưng bị bỏ vì có khung mới hơn (chỉ chế độ Choreographer). */
    val dropped: Long = 0,
    val rttMs: Float = 0f,
    val decodeMs: Float = 0f,
    val bitrateKbps: Int = 0,
    val lossPercent: Float = 0f,
    /** Khung bị bỏ TRƯỚC khi giải mã (decoder chờ IDR / backlog / lỗi input) - khác [dropped] (bỏ sau giải mã). */
    val predecodeDropped: Long = 0,
    /** Khung mất không an toàn trong decoder (buộc chờ IDR). */
    val decoderLost: Long = 0,
    /** Số lần decoder xin IDR + số RequestIdr lõi Rust đã gửi (mất/lệch khung). */
    val keyRequests: Long = 0,
    val idrSent: Long = 0,
    /** Khoảng trống frame_id, khung trễ bị bỏ, khung lỗi/evicted (lõi Rust). */
    val gaps: Long = 0,
    val lateDropped: Long = 0,
    val corruptOrEvicted: Long = 0,
)
