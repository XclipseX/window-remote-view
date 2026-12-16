package com.remoteview.client.perf

import android.os.Build
import android.os.Trace

// UNBUILT: chưa biên dịch.

/**
 * Mốc Perfetto trong app (android.os.Trace, API 29+). Khi không ghi trace, mỗi lệnh chỉ tốn một cú
 * kiểm tra [Trace.isEnabled] (đọc cờ nguyên tử) -> không cấp phát, không khóa.
 *
 * Mỗi khung dùng cùng một cookie [frameId] (từ ptsUs) cho mọi mốc -> trong ui.perfetto.dev tìm theo tên
 * "rv.*" ở track async của tiến trình. Chuỗi mốc của một khung:
 *   rv.jni_submit  : Rust ghép khung xong -> JNI submitFrame -> decoder.submit (copy + queue)
 *   rv.queue_input : queueInputBuffer
 *   rv.decode      : từ queueInputBuffer đến onOutputBufferAvailable
 *   rv.present     : từ output sẵn sàng đến releaseOutputBuffer(render) (chờ vsync/Choreographer)
 *   rv.release     : thời gian lệnh releaseOutputBuffer
 * Datagram nhận ở Rust (Wi-Fi/LAN) không thấy được từ Kotlin; đường USB/ADB (Kotlin) ghi counter rv.datagram_bytes.
 */
object RvTrace {
    const val JNI_SUBMIT = "rv.jni_submit"
    const val QUEUE_INPUT = "rv.queue_input"
    const val DECODE = "rv.decode"
    const val PRESENT = "rv.present"
    const val RELEASE = "rv.release"

    /** Cookie của khung từ presentation timestamp (µs). */
    @JvmStatic
    fun id(ptsUs: Long): Int = (ptsUs and 0x3fffffffL).toInt()

    @JvmStatic
    fun on(): Boolean = Build.VERSION.SDK_INT >= 29 && Trace.isEnabled()

    @JvmStatic
    fun begin(name: String, id: Int) {
        if (Build.VERSION.SDK_INT >= 29 && Trace.isEnabled()) Trace.beginAsyncSection(name, id)
    }

    @JvmStatic
    fun end(name: String, id: Int) {
        if (Build.VERSION.SDK_INT >= 29 && Trace.isEnabled()) Trace.endAsyncSection(name, id)
    }

    @JvmStatic
    fun counter(name: String, value: Long) {
        if (Build.VERSION.SDK_INT >= 29 && Trace.isEnabled()) Trace.setCounter(name, value)
    }
}
