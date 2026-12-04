package com.remoteview.client.perf

import android.content.Context
import android.os.Build
import android.os.PerformanceHintManager
import android.util.Log
import java.io.Closeable

// UNBUILT: chưa biên dịch.

/**
 * ADPF PerformanceHintManager session (API 31+). Đăng ký các thread thực sự tốn CPU trên đường video:
 * `rv-udp-recv` + `rv-session` (Rust: giải mã AEAD, ghép FEC, JNI) và `rv-codec` (callback MediaCodec).
 * Chỉ nên [report] thời gian XỬ LÝ CPU thật của một khung (không phải độ trễ pipeline HW decode), và [close] khi
 * không còn khung (màn hình tĩnh) để PowerHAL không giữ boost. Không làm gì trên API < 31.
 */
class AdpfSession(context: Context, tids: IntArray, fps: Int) : Closeable {

    @Volatile private var session: PerformanceHintManager.Session? = null

    init {
        if (Build.VERSION.SDK_INT >= 31) {
            try {
                val mgr = context.getSystemService(PerformanceHintManager::class.java)
                session = mgr?.createHintSession(tids, targetNs(fps))
            } catch (e: Exception) {
                Log.w(TAG, "Không tạo được hint session: $e")
            }
        }
    }

    val isActive: Boolean get() = session != null

    /** Báo thời gian CPU thực tế xử lý một khung trên các thread đã đăng ký (nanosecond). */
    fun report(actualWorkNs: Long) {
        try { session?.reportActualWorkDuration(actualWorkNs) } catch (_: Exception) {}
    }

    fun updateTarget(fps: Int) {
        try { session?.updateTargetWorkDuration(targetNs(fps)) } catch (_: Exception) {}
    }

    override fun close() {
        try { session?.close() } catch (_: Exception) {}
        session = null
    }

    companion object {
        private const val TAG = "RvAdpf"

        /** Mục tiêu = ~50% chu kỳ khung (CPU chỉ nên bận một nửa chu kỳ), tối thiểu 3 ms, tối đa 12 ms. */
        fun targetNs(fps: Int): Long = (500_000_000L / fps.coerceAtLeast(1)).coerceIn(3_000_000L, 12_000_000L)
    }
}
