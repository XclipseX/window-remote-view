package com.remoteview.client.perf

import android.content.Context
import android.os.Build
import android.os.PerformanceHintManager
import android.util.Log
import java.io.Closeable

/**
 * Chính sách đóng/mở lại ADPF thuần Kotlin/JVM để tránh đóng/tạo lại `HintSession` mỗi ~2 giây
 * trên màn hình desktop tĩnh hoặc tốc độ khung nền thấp:
 * - Chỉ đóng sau [idleCloseMs] (mặc định 15 s) hoàn toàn không có khung nào (và đã nhận ít nhất 1 khung).
 * - Sau khi đóng, chỉ mở lại khi hết thời gian chờ [reopenCooldownMs] VÀ xuất hiện cụm chuyển động
 *   thực sự ([reopenBurstFrames] khung trong [reopenBurstWindowMs]), bỏ qua 1 khung keepalive lẻ.
 */
class AdpfIdlePolicy(
    val idleCloseMs: Long = DEFAULT_IDLE_CLOSE_MS,
    val reopenCooldownMs: Long = DEFAULT_REOPEN_COOLDOWN_MS,
    val reopenBurstFrames: Int = DEFAULT_REOPEN_BURST_FRAMES,
    val reopenBurstWindowMs: Long = DEFAULT_REOPEN_BURST_WINDOW_MS,
) {
    private val burstRing = LongArray(reopenBurstFrames.coerceAtLeast(1))
    private var burstCount = 0
    private var burstIdx = 0
    private var closedAtMs = Long.MIN_VALUE / 2

    fun shouldClose(nowMs: Long, lastFrameMs: Long, isOpen: Boolean, hasReceivedFrame: Boolean): Boolean {
        if (!isOpen || !hasReceivedFrame || lastFrameMs <= 0L) return false
        return (nowMs - lastFrameMs) >= idleCloseMs
    }

    fun onClosed(nowMs: Long) {
        closedAtMs = nowMs
        burstCount = 0
        burstIdx = 0
        burstRing.fill(0L)
    }

    /**
     * Ghi nhận 1 khung tới khi ADPF đang đóng (0 cấp phát).
     * Trả `true` chỉ khi đã qua [reopenCooldownMs] và có đủ [reopenBurstFrames] khung trong [reopenBurstWindowMs].
     */
    fun onFrameWhileClosed(nowMs: Long): Boolean {
        if ((nowMs - closedAtMs) < reopenCooldownMs) return false
        val cap = burstRing.size
        burstRing[burstIdx] = nowMs
        burstIdx = (burstIdx + 1) % cap
        if (burstCount < cap) {
            burstCount++
            if (burstCount < cap) return false
        }
        val oldest = burstRing[burstIdx]
        return oldest > 0L && (nowMs - oldest) <= reopenBurstWindowMs
    }

    fun reset() {
        closedAtMs = Long.MIN_VALUE / 2
        burstCount = 0
        burstIdx = 0
        burstRing.fill(0L)
    }

    companion object {
        const val DEFAULT_IDLE_CLOSE_MS = 15_000L
        const val DEFAULT_REOPEN_COOLDOWN_MS = 10_000L
        const val DEFAULT_REOPEN_BURST_FRAMES = 4
        const val DEFAULT_REOPEN_BURST_WINDOW_MS = 500L
    }
}

/**
 * ADPF PerformanceHintManager session (API 31+). Đăng ký các thread thực sự tốn CPU trên đường video:
 * `rv-udp-recv` + `rv-session` (Rust: giải mã AEAD, ghép FEC, JNI) và `rv-codec` (callback MediaCodec).
 * Chỉ [report] thời gian XỬ LÝ CPU thật dương của một khung, giữ nguyên phiên khi danh sách TID và FPS
 * không đổi để tránh tạo/đóng `HintSession` liên tục. Không làm gì trên API < 31.
 */
class AdpfSession(context: Context, tids: IntArray, fps: Int) : Closeable {

    @Volatile private var session: PerformanceHintManager.Session? = null
    @Volatile private var lastTargetNs: Long = targetNs(fps)
    private val registeredTids: IntArray = tids.filter { it > 0 }.distinct().sorted().toIntArray()

    init {
        if (Build.VERSION.SDK_INT >= 31 && registeredTids.isNotEmpty()) {
            try {
                val mgr = context.getSystemService(PerformanceHintManager::class.java)
                session = mgr?.createHintSession(registeredTids, lastTargetNs)
            } catch (e: Exception) {
                Log.w(TAG, "Không tạo được hint session: $e")
            }
        }
    }

    val isActive: Boolean get() = session != null

    /** True nếu tập TID hiện đang đăng ký khớp hoàn toàn với [tids] (không cần đóng và tạo lại HintSession). */
    fun matchesThreads(tids: IntArray): Boolean {
        val norm = tids.filter { it > 0 }.distinct().sorted().toIntArray()
        return registeredTids.contentEquals(norm)
    }

    /** Báo thời gian CPU thực tế xử lý một khung trên các thread đã đăng ký (nanosecond). */
    fun report(actualWorkNs: Long) {
        if (actualWorkNs <= 0L) return
        val s = session ?: return
        try { s.reportActualWorkDuration(actualWorkNs) } catch (_: Exception) {}
    }

    fun updateTarget(fps: Int) {
        val next = targetNs(fps)
        if (next == lastTargetNs) return
        val s = session ?: return
        try {
            s.updateTargetWorkDuration(next)
            lastTargetNs = next
        } catch (_: Exception) {}
    }

    override fun close() {
        val s = session
        session = null
        try { s?.close() } catch (_: Exception) {}
    }

    companion object {
        private const val TAG = "RvAdpf"

        /** Mục tiêu = ~50% chu kỳ khung (CPU chỉ nên bận một nửa chu kỳ), tối thiểu 3 ms, tối đa 12 ms. */
        fun targetNs(fps: Int): Long = (500_000_000L / fps.coerceAtLeast(1)).coerceIn(3_000_000L, 12_000_000L)
    }
}
