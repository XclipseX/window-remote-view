package com.remoteview.client.render

import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Choreographer
import com.remoteview.client.decoder.FrameReleaser
import com.remoteview.client.perf.RvTrace
import java.util.concurrent.atomic.AtomicLong

/**
 * Trình chiếu "Latest-Frame Rendering" không cấp phát bộ nhớ (0-alloc @ 120Hz) cho đường quét HWC trực tiếp:
 * - CHOREOGRAPHER: giữ duy nhất 1 khung MỚI NHẤT trong mailbox nguyên thuỷ (không ArrayList/IntArray/boxing);
 *   nếu khung mới hơn tới trước vsync, trả ngay khung cũ bằng `releaseOutputBuffer(idx, false)` để không bao giờ
 *   cạn pool output buffer của MediaCodec.
 * - DIRECT: render ngay khi giải mã xong (`releaseOutputBuffer(idx, System.nanoTime())`), bàn giao thẳng
 *   GraphicBuffer phần cứng tới HWC overlay plane, cắt trễ vsync.
 *
 * Tạo trên main thread. [onOutput] gọi từ thread callback của codec.
 */
class FramePresenter(
    private val releaser: FrameReleaser,
    @Volatile var mode: Mode = Mode.CHOREOGRAPHER,
    /** Gọi trên main thread khi hình đứng yên > [IDLE_MS] (true) hoặc có khung mới trở lại (false). */
    private val onIdleChanged: ((idle: Boolean) -> Unit)? = null,
) : Choreographer.FrameCallback {

    enum class Mode { CHOREOGRAPHER, DIRECT }

    val presented = AtomicLong()
    val droppedStale = AtomicLong()

    /** Số liệu FPS/1% low/variance của các khung thực sự được trả ra surface. */
    val stats = FrameStats()

    /** Benchmark: gọi cùng lúc với [stats].record (thời điểm ns cùng gốc System.nanoTime). */
    @Volatile var onPresented: ((Long) -> Unit)? = null

    private val main = Handler(Looper.getMainLooper())
    private val lock = Any()
    // Mailbox 1 khe nguyên thuỷ: 0 boxing, 0 cấp phát mảng, giữ tối đa 1 output buffer chờ vsync.
    private var latestIndex = -1
    private var latestTraceId = 0
    private var scheduled = false
    @Volatile private var stopped = false
    @Volatile private var lastFrameMs: Long = 0L
    @Volatile private var idle = false
    @Volatile private var idleWatchArmed = false

    // Cấp phát sẵn Runnable tái dùng để 0 cấp phát closure trên đường nóng 120Hz.
    private val scheduleChoreographer = Runnable {
        if (!stopped) Choreographer.getInstance().postFrameCallback(this@FramePresenter)
    }
    private val removeChoreographer = Runnable {
        Choreographer.getInstance().removeFrameCallback(this@FramePresenter)
    }
    private val notifyActiveRunnable = Runnable {
        if (!stopped) onIdleChanged?.invoke(false)
    }

    private val idleRunnable: Runnable = object : Runnable {
        override fun run() {
            if (stopped) return
            val cb = onIdleChanged ?: return
            val elapsed = SystemClock.elapsedRealtime() - lastFrameMs
            if (elapsed >= IDLE_MS) {
                idleWatchArmed = false
                if (!idle) {
                    idle = true
                    cb.invoke(true)
                }
            } else {
                main.postDelayed(this, (IDLE_MS - elapsed).coerceAtLeast(100L))
            }
        }
    }

    /** Callback từ LowLatencyDecoder.onOutput (0 cấp phát). */
    fun onOutput(index: Int, ptsUs: Long) {
        if (stopped) {
            releaser.release(index, false)
            return
        }
        val traceId = RvTrace.id(ptsUs)
        RvTrace.begin(RvTrace.PRESENT, traceId)
        if (mode == Mode.DIRECT) {
            val now = System.nanoTime()
            releaser.releaseAt(index, now)
            RvTrace.end(RvTrace.PRESENT, traceId)
            recordPresented(now)
            return
        }
        var droppedIdx = -1
        var droppedTrace = 0
        var shouldSchedule = false
        synchronized(lock) {
            if (stopped) {
                droppedIdx = index
                droppedTrace = traceId
            } else {
                if (latestIndex >= 0) {
                    droppedIdx = latestIndex
                    droppedTrace = latestTraceId
                }
                latestIndex = index
                latestTraceId = traceId
                if (!scheduled) {
                    scheduled = true
                    shouldSchedule = true
                }
            }
        }
        if (droppedIdx >= 0) {
            releaser.release(droppedIdx, false)
            RvTrace.end(RvTrace.PRESENT, droppedTrace)
            if (!stopped) droppedStale.incrementAndGet()
        }
        if (shouldSchedule) {
            main.post(scheduleChoreographer)
        }
    }

    override fun doFrame(frameTimeNanos: Long) {
        val idx: Int
        val traceId: Int
        synchronized(lock) {
            scheduled = false
            idx = latestIndex
            traceId = latestTraceId
            latestIndex = -1
        }
        if (idx < 0) return
        if (stopped) {
            releaser.release(idx, false)
            RvTrace.end(RvTrace.PRESENT, traceId)
            return
        }
        releaser.releaseAt(idx, frameTimeNanos)
        RvTrace.end(RvTrace.PRESENT, traceId)
        // frameTimeNanos cùng gốc với System.nanoTime và khớp vsync -> phản ánh nhịp hiển thị thật.
        recordPresented(frameTimeNanos)
    }

    private fun recordPresented(tsNs: Long) {
        presented.incrementAndGet()
        stats.record(tsNs)
        onPresented?.invoke(tsNs)
        DisplayLock.notifyFramePresented()
        noteFrame()
    }

    private fun noteFrame() {
        val cb = onIdleChanged ?: return
        lastFrameMs = SystemClock.elapsedRealtime()
        if (idle) {
            idle = false
            if (Looper.myLooper() == Looper.getMainLooper()) {
                cb.invoke(false)
            } else {
                main.post(notifyActiveRunnable)
            }
        }
        if (!idleWatchArmed) {
            idleWatchArmed = true
            main.postDelayed(idleRunnable, IDLE_MS)
        }
    }

    /** Trả hết khung đang chờ (gọi trước flush/recreate/stop). */
    fun clear() {
        val idx: Int
        val traceId: Int
        synchronized(lock) {
            idx = latestIndex
            traceId = latestTraceId
            latestIndex = -1
        }
        if (idx >= 0) {
            releaser.release(idx, false)
            RvTrace.end(RvTrace.PRESENT, traceId)
        }
    }

    fun stop() {
        stopped = true
        synchronized(lock) { scheduled = false }
        clear()
        idleWatchArmed = false
        idle = false
        main.removeCallbacksAndMessages(null)
        // Choreographer.getInstance() cần Looper: nếu stop() bị gọi từ thread không phải main thì đẩy lên main.
        if (Looper.myLooper() == Looper.getMainLooper()) {
            Choreographer.getInstance().removeFrameCallback(this)
        } else {
            main.post(removeChoreographer)
        }
    }

    companion object {
        const val IDLE_MS = 3000L
    }
}
