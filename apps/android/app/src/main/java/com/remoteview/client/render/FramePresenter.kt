package com.remoteview.client.render

import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Choreographer
import com.remoteview.client.decoder.FrameReleaser
import com.remoteview.client.perf.RvTrace
import java.util.concurrent.atomic.AtomicLong

// UNBUILT: chưa biên dịch.

/**
 * Trình chiếu "Latest-Frame Rendering":
 * - CHOREOGRAPHER: gom output của codec, mỗi vsync chỉ render khung MỚI NHẤT, các khung cũ
 *   trả về bằng releaseOutputBuffer(idx, false) (bỏ khung stale thay vì tích trễ).
 * - DIRECT: render ngay khi giải mã xong (releaseOutputBuffer(idx, System.nanoTime())), cắt trễ vsync.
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
    private val pending = ArrayList<Int>(4)
    private val pendingIds = ArrayList<Int>(4) // cookie Perfetto song song với pending
    private var scheduled = false
    @Volatile private var lastFrameMs: Long = 0L
    @Volatile private var idle = false
    @Volatile private var idleWatchArmed = false

    private val idleRunnable: Runnable = object : Runnable {
        override fun run() {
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

    /** Callback từ LowLatencyDecoder.onOutput. */
    fun onOutput(index: Int, ptsUs: Long) {
        val traceId = RvTrace.id(ptsUs)
        RvTrace.begin(RvTrace.PRESENT, traceId)
        if (mode == Mode.DIRECT) {
            val now = System.nanoTime()
            releaser.releaseAt(index, now)
            RvTrace.end(RvTrace.PRESENT, traceId)
            presented.incrementAndGet()
            stats.record(now)
            onPresented?.invoke(now)
            noteFrame()
            return
        }
        synchronized(lock) {
            pending.add(index)
            pendingIds.add(traceId)
            if (!scheduled) {
                scheduled = true
                main.post { Choreographer.getInstance().postFrameCallback(this) }
            }
        }
    }

    override fun doFrame(frameTimeNanos: Long) {
        val batch: IntArray
        val ids: IntArray
        synchronized(lock) {
            scheduled = false
            if (pending.isEmpty()) return
            batch = pending.toIntArray()
            pending.clear()
            ids = pendingIds.toIntArray()
            pendingIds.clear()
        }
        for (i in 0 until batch.size - 1) {
            releaser.release(batch[i], false)
            RvTrace.end(RvTrace.PRESENT, ids[i])
            droppedStale.incrementAndGet()
        }
        releaser.releaseAt(batch.last(), frameTimeNanos)
        RvTrace.end(RvTrace.PRESENT, ids[batch.size - 1])
        presented.incrementAndGet()
        // frameTimeNanos cùng gốc với System.nanoTime và khớp vsync -> phản ánh nhịp hiển thị thật.
        stats.record(frameTimeNanos)
        onPresented?.invoke(frameTimeNanos)
        noteFrame()
    }

    private fun noteFrame() {
        val cb = onIdleChanged ?: return
        lastFrameMs = SystemClock.elapsedRealtime()
        if (idle) {
            idle = false
            main.post { cb.invoke(false) }
        }
        if (!idleWatchArmed) {
            idleWatchArmed = true
            main.postDelayed(idleRunnable, IDLE_MS)
        }
    }

    /** Trả hết khung đang chờ (gọi trước flush/recreate/stop). */
    fun clear() {
        val batch: IntArray
        val ids: IntArray
        synchronized(lock) {
            batch = pending.toIntArray()
            pending.clear()
            ids = pendingIds.toIntArray()
            pendingIds.clear()
        }
        for (k in batch.indices) {
            releaser.release(batch[k], false)
            RvTrace.end(RvTrace.PRESENT, ids[k])
        }
    }

    fun stop() {
        clear()
        idleWatchArmed = false
        idle = false
        main.removeCallbacksAndMessages(null)
        // Choreographer.getInstance() cần Looper: nếu stop() bị gọi từ thread không phải main thì đẩy lên main.
        if (Looper.myLooper() == Looper.getMainLooper()) {
            Choreographer.getInstance().removeFrameCallback(this)
        } else {
            main.post { Choreographer.getInstance().removeFrameCallback(this) }
        }
    }

    companion object {
        const val IDLE_MS = 3000L
    }
}
