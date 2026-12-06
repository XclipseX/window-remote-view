package com.remoteview.client.perf

import android.content.Context
import android.os.Build
import androidx.annotation.RequiresApi
import android.os.Bundle
import android.os.CancellationSignal
import android.os.ProfilingManager
import android.os.ProfilingResult
import android.os.Handler
import android.os.Looper
import com.remoteview.client.RvLog
import java.io.File
import java.util.concurrent.Executor
import java.util.function.Consumer

// UNBUILT: chưa biên dịch.

/**
 * Ghi system trace (Perfetto) qua ProfilingManager (API 35+, android.os.ProfilingManager).
 * Kết quả (.perfetto-trace) được hệ thống ghi vào thư mục của app; ta chép sang cache/share để chia sẻ.
 * Không khả dụng / bị giới hạn tần suất -> [Outcome.message] chứa lý do + lệnh adb thay thế.
 */
object PerfettoCapture {
    class Outcome(val ok: Boolean, val file: File?, val message: String)

    @Volatile private var signal: CancellationSignal? = null

    fun available(): Boolean = Build.VERSION.SDK_INT >= 35

    fun adbInstructions(ctx: Context): String =
        "Cách thủ công qua adb (máy tính):\n" +
            "  adb shell perfetto -o /data/misc/perfetto-traces/rv.pftrace -t 10s -a ${ctx.packageName} " +
            "sched freq idle am wm gfx view binder_driver hal video input power\n" +
            "  adb pull /data/misc/perfetto-traces/rv.pftrace\n" +
            "Mở file tại https://ui.perfetto.dev (Open trace file), tìm các slice 'rv.*' (jni_submit, queue_input, decode, present, release) " +
            "trong track của tiến trình ${ctx.packageName}."

    /** Bắt đầu ghi [durationMs]; [onDone] được gọi trên main thread. */
    fun start(ctx: Context, durationMs: Int, onDone: (Outcome) -> Unit) {
        val app = ctx.applicationContext
        val main = Handler(Looper.getMainLooper())
        val done: (Outcome) -> Unit = { o -> main.post { onDone(o) } }
        if (Build.VERSION.SDK_INT < 35) {
            done(Outcome(false, null, "ProfilingManager cần Android 15 (API 35) trở lên; máy này API ${Build.VERSION.SDK_INT}.\n${adbInstructions(app)}"))
            return
        }
        request35(app, durationMs, done)
    }

    @RequiresApi(35)
    private fun request35(app: Context, durationMs: Int, done: (Outcome) -> Unit) {
        try {
            val pm = app.getSystemService(ProfilingManager::class.java)
            if (pm == null) {
                done(Outcome(false, null, "Không lấy được ProfilingManager.\n${adbInstructions(app)}"))
                return
            }
            val params = Bundle().apply {
                putInt("KEY_DURATION_MS", durationMs)       // ProfilingManager.KEY_DURATION_MS
                putInt("KEY_BUFFER_SIZE_KB", 64 * 1024)     // ProfilingManager.KEY_BUFFER_SIZE_KB
            }
            val cs = CancellationSignal()
            signal = cs
            val exec = Executor { r -> Thread(r, "rv-perfetto-cb").also { it.isDaemon = true }.start() }
            val cb = Consumer<ProfilingResult> { res ->
                signal = null
                val code = res.errorCode
                val path = res.resultFilePath
                RvLog.i("perfetto: errorCode=$code msg=${res.errorMessage} path=$path")
                if (code == 0 && path != null) {
                    val out = runCatching {
                        val dir = File(app.cacheDir, "share").also { it.mkdirs() }
                        val dst = File(dir, "rv-" + ChipStamp.now() + ".perfetto-trace")
                        File(path).copyTo(dst, overwrite = true)
                        dst
                    }.getOrNull()
                    if (out != null) done(Outcome(true, out, "Đã lưu trace: ${out.name} (${out.length() / 1024} KiB)"))
                    else done(Outcome(true, null, "Trace nằm ở $path nhưng app không sao chép được (thử adb pull)."))
                } else {
                    done(Outcome(false, null,
                        "Ghi trace thất bại (mã lỗi $code: ${res.errorMessage ?: "không rõ"}). " +
                            "Có thể bị giới hạn tần suất của hệ thống/ứng dụng hoặc đang có phiên profiling khác: thử lại sau vài phút.\n${adbInstructions(app)}"))
                }
            }
            // PROFILING_TYPE_SYSTEM_TRACE: ghi trace hệ thống (Perfetto) trong khoảng thời gian yêu cầu.
            pm.requestProfiling(ProfilingManager.PROFILING_TYPE_SYSTEM_TRACE, params, "rv-trace", cs, exec, cb)
        } catch (t: Throwable) {
            RvLog.w("perfetto: requestProfiling lỗi", t)
            done(Outcome(false, null, "Không gọi được ProfilingManager (${t.javaClass.simpleName}: ${t.message}).\n${adbInstructions(app)}"))
        }
    }

    fun cancel() { runCatching { signal?.cancel() }; signal = null }
}

internal object ChipStamp {
    fun now(): String = java.text.SimpleDateFormat("yyyyMMdd-HHmmss", java.util.Locale.US).format(java.util.Date())
}
