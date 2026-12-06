package com.remoteview.client.input

import android.view.MotionEvent
import android.view.View
import kotlin.math.roundToInt

// UNBUILT: chưa biên dịch.

/**
 * Chế độ cảm ứng trực tiếp (USB và LAN khi TouchMode.DIRECT): cảm ứng 1:1, tuyệt đối chuẩn hóa 0..65535,
 * tối đa 10 điểm chạm gửi dưới dạng sự kiện touch (không phải chuột). Không có cử chỉ chuột/zoom cục bộ.
 * Bút S Pen và chuột vẫn do StylusMapper / PointerCaptureController xử lý (trả false ở đây).
 */
class DirectTouchMapper(private val sink: InputSink) {

    // Giới hạn tốc độ MOVE (~125 Hz, "chỉ giữ mẫu mới nhất"): màn S26+ lấy mẫu 240 Hz và
    // requestUnbufferedDispatch giao từng mẫu; trước đây mỗi mẫu x mỗi ngón là một gói riêng
    // (10 ngón x 240 Hz = 2400 gói/s) -> host bơm hàng nghìn WM_POINTER/s làm máy đơ.
    private val pendX = IntArray(MAX_POINTS)
    private val pendY = IntArray(MAX_POINTS)
    private val pendP = IntArray(MAX_POINTS)
    private val pendActive = BooleanArray(MAX_POINTS)
    private var pendingMove = false
    private var lastMoveSentMs = 0L
    private var flushView: View? = null
    private val flushRunnable = Runnable { flushPending() }

    private fun flushPending() {
        if (!pendingMove) return
        pendingMove = false
        lastMoveSentMs = android.os.SystemClock.uptimeMillis()
        for (id in 0 until MAX_POINTS) {
            if (!pendActive[id]) continue
            sink.send(RemoteInput.Touch(id = id, x = pendX[id], y = pendY[id], phase = TouchPhase.MOVE, pressure = pendP[id]))
        }
    }

    private fun dropPending() {
        pendingMove = false
        flushView?.removeCallbacks(flushRunnable)
        java.util.Arrays.fill(pendActive, false)
    }

    private fun capture(ev: MotionEvent, w: Int, h: Int) {
        java.util.Arrays.fill(pendActive, false)
        for (i in 0 until ev.pointerCount) {
            val id = ev.getPointerId(i)
            if (id < 0 || id >= MAX_POINTS) continue
            val t = ev.getToolType(i)
            if (t == MotionEvent.TOOL_TYPE_STYLUS || t == MotionEvent.TOOL_TYPE_ERASER) continue
            pendX[id] = ((ev.getX(i) / w).coerceIn(0f, 1f) * NORM_MAX).roundToInt()
            pendY[id] = ((ev.getY(i) / h).coerceIn(0f, 1f) * NORM_MAX).roundToInt()
            pendP[id] = (ev.getPressure(i).coerceIn(0f, 1f) * 1024f).roundToInt()
            pendActive[id] = true
        }
        pendingMove = true
    }

    /** @return true nếu sự kiện là cảm ứng ngón tay và đã xử lý. */
    fun onTouchEvent(view: View, ev: MotionEvent): Boolean {
        val tool = ev.getToolType(0)
        if (tool == MotionEvent.TOOL_TYPE_STYLUS || tool == MotionEvent.TOOL_TYPE_ERASER ||
            tool == MotionEvent.TOOL_TYPE_MOUSE
        ) return false
        val w = view.width
        val h = view.height
        if (w <= 0 || h <= 0) return true

        when (ev.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                flushView = view
                dropPending()
                view.requestUnbufferedDispatch(ev)
                emit(ev, ev.actionIndex, TouchPhase.DOWN, w, h)
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                view.removeCallbacks(flushRunnable)
                flushPending()
                emit(ev, ev.actionIndex, TouchPhase.DOWN, w, h)
            }
            MotionEvent.ACTION_MOVE -> {
                flushView = view
                capture(ev, w, h)
                val now = android.os.SystemClock.uptimeMillis()
                val wait = MOVE_MIN_INTERVAL_MS - (now - lastMoveSentMs)
                if (wait <= 0L) {
                    view.removeCallbacks(flushRunnable)
                    flushPending()
                } else {
                    // Mẫu mới nhất sẽ được gửi khi hết khoảng nghỉ (không mất vị trí cuối khi ngón dừng lại).
                    view.removeCallbacks(flushRunnable)
                    view.postDelayed(flushRunnable, wait)
                }
            }
            MotionEvent.ACTION_POINTER_UP, MotionEvent.ACTION_UP -> {
                view.removeCallbacks(flushRunnable)
                flushPending()
                emit(ev, ev.actionIndex, TouchPhase.UP, w, h)
            }
            MotionEvent.ACTION_CANCEL -> {
                dropPending()
                for (i in 0 until ev.pointerCount) emit(ev, i, TouchPhase.CANCEL, w, h)
            }
        }
        return true
    }

    private fun emit(ev: MotionEvent, index: Int, phase: TouchPhase, w: Int, h: Int) {
        if (index < 0 || index >= ev.pointerCount) return
        val id = ev.getPointerId(index)
        if (id >= MAX_POINTS) return
        val t = ev.getToolType(index)
        if (t == MotionEvent.TOOL_TYPE_STYLUS || t == MotionEvent.TOOL_TYPE_ERASER) return
        val nx = (ev.getX(index) / w).coerceIn(0f, 1f)
        val ny = (ev.getY(index) / h).coerceIn(0f, 1f)
        val pressure = if (phase == TouchPhase.UP || phase == TouchPhase.CANCEL) 0
        else (ev.getPressure(index).coerceIn(0f, 1f) * 1024f).roundToInt()
        sink.send(
            RemoteInput.Touch(
                id = id,
                x = (nx * NORM_MAX).roundToInt(),
                y = (ny * NORM_MAX).roundToInt(),
                phase = phase,
                pressure = pressure,
            ),
        )
    }

    companion object {
        const val MAX_POINTS = 10
        /** ~125 Hz: đủ mượt cho cảm ứng 1:1, nhẹ gấp đôi so với 240 Hz thô. */
        const val MOVE_MIN_INTERVAL_MS = 8L
        const val NORM_MAX = 65535
    }
}
