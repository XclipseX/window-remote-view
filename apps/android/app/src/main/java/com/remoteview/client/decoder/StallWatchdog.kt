package com.remoteview.client.decoder

import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.util.Log
import com.remoteview.client.RvLog

private const val TAG = "RvWatchdog"

/**
 * Decoder Stall Watchdog:
 * - Phát hiện treo nhanh ngay lúc khởi động (`codecFramesIn >= 8 && codecFramesOut == 0` sau ~500ms) ->
 *   recreate + leo bậc ladder (kèm `csd-0`/`csd-1`) + xin IDR ngay thay vì giữ màn đen.
 * - Phát hiện treo giữa luồng kể cả khi `MediaCodec` đã đầy hết input buffer (không còn `onInputBufferAvailable`
 *   nên `lastInputMs` ngừng tăng nhưng `hasPendingOutput == true`): sau [FLUSH_AFTER_MS] -> flush + xin IDR;
 *   sau [RECREATE_AFTER_MS] vẫn không có output -> recreate (leo bậc) + xin IDR.
 * - Tuyệt đối KHÔNG kích hoạt giả trên màn hình tĩnh (khi mọi khung đã nạp đều đã có output).
 */
class StallWatchdog(private val host: Host) {

    interface Host {
        val lastInputMs: Long
        val lastOutputMs: Long
        /** Số khung đã nạp vào phiên MediaCodec hiện tại (tuỳ chọn; mặc định 0 để giữ tương thích). */
        val codecFramesIn: Long get() = 0L
        /** Số khung phiên MediaCodec hiện tại đã xuất (tuỳ chọn; mặc định 0 để giữ tương thích). */
        val codecFramesOut: Long get() = 0L
        /** True nếu codec còn khung đầu vào chưa ra output (ngay cả khi input buffer đã đầy). */
        val hasPendingOutput: Boolean get() = lastInputMs > 0L && lastInputMs > lastOutputMs
        fun flushDecoder()
        fun recreateDecoder()
        fun requestKeyFrame()
    }

    enum class Action { NONE, FLUSH, RECREATE }

    /**
     * Máy trạng thái phát hiện stall thuần Kotlin/JVM (không phụ thuộc Android SDK, dễ unit-test).
     */
    class Detector(
        private val inputFlowingMs: Long = INPUT_FLOWING_MS,
        private val fastStallMinFrames: Long = FAST_STALL_MIN_FRAMES,
        private val fastStallAfterMs: Long = FAST_STALL_AFTER_MS,
        private val flushAfterMs: Long = FLUSH_AFTER_MS,
        private val recreateAfterMs: Long = RECREATE_AFTER_MS,
    ) {
        private var stage = 0 // 0 bình thường, 1 đã flush
        private var referenceMs = 0L
        private var pendingSinceMs = 0L

        fun reset(nowMs: Long) {
            stage = 0
            referenceMs = nowMs
            pendingSinceMs = 0L
        }

        fun evaluate(
            nowMs: Long,
            lastInputMs: Long,
            lastOutputMs: Long,
            codecFramesIn: Long = 0L,
            codecFramesOut: Long = 0L,
            hasPendingOutput: Boolean = lastInputMs > 0L && lastInputMs > lastOutputMs,
        ): Action {
            if (referenceMs == 0L) referenceMs = nowMs
            if (lastOutputMs > referenceMs && stage != 0) {
                // Có output trở lại sau flush.
                stage = 0
            }
            val inputFlowing = lastInputMs > 0L && (nowMs - lastInputMs) < inputFlowingMs
            val stuckWithWork = hasPendingOutput || (codecFramesIn > 0L && codecFramesOut == 0L)
            if (!inputFlowing && !stuckWithWork) {
                // Màn hình tĩnh thật sự (không có khung nào chờ giải mã): đặt lại mốc.
                stage = 0
                referenceMs = nowMs
                pendingSinceMs = 0L
                return Action.NONE
            }
            val anchor = maxOf(lastOutputMs, referenceMs)
            if (pendingSinceMs == 0L || pendingSinceMs < anchor) {
                pendingSinceMs = if (lastInputMs in (anchor + 1)..nowMs) lastInputMs else nowMs
            }
            val noOutputMs = (nowMs - maxOf(anchor, pendingSinceMs)).coerceAtLeast(0L)

            // Leo bậc nhanh khi khởi động: nạp >= 8 khung nhưng 0 output trong >= 500ms -> recreate + leo bậc ngay.
            if (codecFramesOut == 0L && codecFramesIn >= fastStallMinFrames && noOutputMs >= fastStallAfterMs) {
                stage = 0
                referenceMs = nowMs
                pendingSinceMs = 0L
                return Action.RECREATE
            }

            return when {
                stage == 0 && noOutputMs >= flushAfterMs -> {
                    stage = 1
                    referenceMs = nowMs
                    pendingSinceMs = nowMs
                    Action.FLUSH
                }
                stage == 1 && (nowMs - referenceMs) >= (recreateAfterMs - flushAfterMs) -> {
                    stage = 0
                    referenceMs = nowMs
                    pendingSinceMs = 0L
                    Action.RECREATE
                }
                else -> Action.NONE
            }
        }
    }

    private var thread: HandlerThread? = null
    private var handler: Handler? = null
    private val detector = Detector()

    private val tick = object : Runnable {
        override fun run() {
            check()
            handler?.postDelayed(this, POLL_MS)
        }
    }

    fun start() {
        if (thread != null) return
        thread = HandlerThread("rv-watchdog").also { it.start() }
        handler = Handler(thread!!.looper)
        detector.reset(SystemClock.elapsedRealtime())
        handler?.postDelayed(tick, POLL_MS)
    }

    fun stop() {
        handler?.removeCallbacksAndMessages(null)
        thread?.quitSafely()
        thread = null
        handler = null
    }

    private fun check() {
        val now = SystemClock.elapsedRealtime()
        val action = detector.evaluate(
            nowMs = now,
            lastInputMs = host.lastInputMs,
            lastOutputMs = host.lastOutputMs,
            codecFramesIn = host.codecFramesIn,
            codecFramesOut = host.codecFramesOut,
            hasPendingOutput = host.hasPendingOutput,
        )
        when (action) {
            Action.NONE -> Unit
            Action.FLUSH -> {
                Log.w(TAG, "Không có output (in=${host.codecFramesIn}, out=${host.codecFramesOut}) -> flush + IDR")
                RvLog.w("watchdog: không có output (in=${host.codecFramesIn} out=${host.codecFramesOut}) -> flush + xin IDR")
                // Flush TRƯỚC khi xin IDR để IDR mới tới không bị flush nuốt mất.
                host.flushDecoder()
                host.requestKeyFrame()
            }
            Action.RECREATE -> {
                Log.w(TAG, "Treo codec (in=${host.codecFramesIn}, out=${host.codecFramesOut}) -> recreate + leo bậc + IDR")
                RvLog.w("watchdog: treo codec (in=${host.codecFramesIn} out=${host.codecFramesOut}) -> dựng lại + leo bậc + xin IDR")
                host.recreateDecoder()
                host.requestKeyFrame()
            }
        }
    }

    companion object {
        const val POLL_MS = 150L
        const val INPUT_FLOWING_MS = 500L
        const val FAST_STALL_MIN_FRAMES = 8L
        const val FAST_STALL_AFTER_MS = 500L
        const val FLUSH_AFTER_MS = 800L
        const val RECREATE_AFTER_MS = 2_500L
    }
}
