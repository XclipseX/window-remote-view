package com.remoteview.client.bench

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.ContextWrapper
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager
import android.widget.Toast
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import com.remoteview.client.NativeBridge
import com.remoteview.client.RvLog
import com.remoteview.client.perf.PerfettoCapture
import java.io.File
import java.util.concurrent.atomic.AtomicReference

// UNBUILT: chưa biên dịch.

private fun Context.activity(): Activity? {
    var c: Context? = this
    while (c is ContextWrapper) { if (c is Activity) return c; c = c.baseContext }
    return null
}

private val ALL_RES = listOf(1280 to 720, 1920 to 1080, 2340 to 1080, 2560 to 1600, 2800 to 1752, 3840 to 2160)
private val ALL_RATES = listOf(60, 90, 120, 144, 165, 240)

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ChipScreen(onBack: () -> Unit, sessionHandle: () -> Long = { 0L }) {
    val ctx = LocalContext.current
    var codecs by remember { mutableStateOf(setOf(BenchCodec.HEVC, BenchCodec.H264, BenchCodec.AV1)) }
    var res by remember { mutableStateOf(ALL_RES.toSet()) }
    var rates by remember { mutableStateOf(ALL_RATES.toSet()) }
    var bothVariants by remember { mutableStateOf(true) }
    var bothKeys by remember { mutableStateOf(true) }

    var running by remember { mutableStateOf(false) }
    var status by remember { mutableStateOf("") }
    var combos by remember { mutableStateOf(emptyList<ChipCombo>()) }
    var md by remember { mutableStateOf<String?>(null) }
    var savedMd by remember { mutableStateOf<File?>(null) }
    var savedJson by remember { mutableStateOf<File?>(null) }
    val runner = remember { arrayOfNulls<ChipRunner>(1) }
    val surfaceRef = remember { AtomicReference<android.view.Surface?>(null) }

    var traceMsg by remember { mutableStateOf("") }
    var traceFile by remember { mutableStateOf<File?>(null) }
    var tracing by remember { mutableStateOf(false) }

    DisposableEffect(Unit) { onDispose { runner[0]?.stop() } }
    DisposableEffect(running) {
        if (running) ctx.activity()?.window?.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        onDispose { ctx.activity()?.window?.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON) }
    }

    fun start() {
        val cfg = ChipConfig(
            codecs = BenchCodec.values().filter { it in codecs },
            resolutions = ALL_RES.filter { it in res },
            rates = ALL_RATES.filter { it in rates },
            bothVariants = bothVariants, bothKeys = bothKeys,
        )
        combos = emptyList(); md = null; savedMd = null; savedJson = null; running = true; status = "Bắt đầu..."
        val r = ChipRunner(ctx.applicationContext, cfg, { surfaceRef.get() }, object : ChipRunner.Listener {
            private val main = android.os.Handler(android.os.Looper.getMainLooper())
            override fun onStatus(msg: String) { main.post { status = msg } }
            override fun onCombo(combos0: List<ChipCombo>) { main.post { combos = combos0 } }
            override fun onFinished(combos0: List<ChipCombo>, note: String) {
                main.post {
                    combos = combos0; running = false; status = note
                    val text = ChipReport.markdown(combos0, note)
                    md = text
                    val js = ChipReport.json(combos0, note)
                    val f = ChipReport.save(ctx, text, js)
                    savedMd = f
                    savedJson = f?.let { File(it.parentFile, it.name.removeSuffix(".md") + ".json") }
                    // Tự gửi lên laptop nếu đang có phiên.
                    val h = sessionHandle()
                    if (h != 0L && NativeBridge.available) uploadAsync(h, text)
                }
            }
        })
        runner[0] = r
        r.start()
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text("Giới hạn chip") },
                navigationIcon = { TextButton(onClick = onBack) { Text("Quay lại") } },
            )
        },
    ) { inner ->
        Column(
            Modifier.fillMaxSize().padding(inner).padding(horizontal = 16.dp).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Text(
                "Không cần laptop. App tự tạo clip thử bằng bộ mã hóa phần cứng (mẫu chuyển động mạnh), rồi đo từng decoder phần cứng: " +
                    "throughput tối đa (không render) và realtime ở 60/90/120/144/165/240 fps ra SurfaceView. " +
                    "Rút sạc, tắt Wi-Fi/ứng dụng nền, để máy nguội trước khi chạy. Tự dừng nếu nhiệt ≥ SEVERE.",
                style = MaterialTheme.typography.bodySmall,
            )
            Text("Codec", style = MaterialTheme.typography.labelMedium)
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                for (c in BenchCodec.values()) {
                    FilterChip(selected = c in codecs, enabled = !running, onClick = { codecs = if (c in codecs) codecs - c else codecs + c }, label = { Text(c.label) })
                }
            }
            Text("Độ phân giải", style = MaterialTheme.typography.labelMedium)
            for (row in ALL_RES.chunked(3)) {
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    for (r in row) {
                        FilterChip(selected = r in res, enabled = !running, onClick = { res = if (r in res) res - r else res + r }, label = { Text("${r.first}x${r.second}") })
                    }
                }
            }
            Text("Nhịp realtime (fps)", style = MaterialTheme.typography.labelMedium)
            for (row in ALL_RATES.chunked(3)) {
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    for (r in row) {
                        FilterChip(selected = r in rates, enabled = !running, onClick = { rates = if (r in rates) rates - r else rates + r }, label = { Text("$r") })
                    }
                }
            }
            Row(verticalAlignment = androidx.compose.ui.Alignment.CenterVertically) {
                Text("Thử cả decoder .lowlatency và thường", Modifier.weight(1f))
                Switch(checked = bothVariants, onCheckedChange = { bothVariants = it }, enabled = !running)
            }
            Row(verticalAlignment = androidx.compose.ui.Alignment.CenterVertically) {
                Text("Thử cả có/không khóa tier của app (mtk-0/exynos-0)", Modifier.weight(1f))
                Switch(checked = bothKeys, onCheckedChange = { bothKeys = it }, enabled = !running)
            }
            val est = codecs.size * res.size * (1 + (if (bothVariants) 1 else 0)) * (1 + (if (bothKeys) 1 else 0)) * (3 + rates.size * 3) / 60
            Text("Ước tính tối đa ~$est phút (bỏ bớt mức để rút ngắn; mức cao hơn mức đã trượt tự bỏ qua).", style = MaterialTheme.typography.bodySmall)

            if (!running) {
                Button(
                    onClick = { start() },
                    enabled = codecs.isNotEmpty() && res.isNotEmpty() && rates.isNotEmpty(),
                    modifier = Modifier.fillMaxWidth(),
                ) { Text("Bắt đầu đo giới hạn chip") }
                OutlinedButton(onClick = {
                    ChipClips.clearCache(ctx)
                    Toast.makeText(ctx, "Đã xóa cache clip", Toast.LENGTH_SHORT).show()
                }, modifier = Modifier.fillMaxWidth()) { Text("Xóa cache clip thử") }
            } else {
                Button(onClick = { runner[0]?.stop() }, modifier = Modifier.fillMaxWidth()) { Text("Dừng") }
            }
            if (status.isNotEmpty()) Text(status, style = MaterialTheme.typography.bodySmall)

            // Surface cho pha realtime (giải mã ra màn hình thật). Chiều cao vừa phải; compositor tự co giãn.
            AndroidView(
                factory = { c ->
                    SurfaceView(c).also { sv ->
                        sv.holder.addCallback(object : SurfaceHolder.Callback {
                            override fun surfaceCreated(holder: SurfaceHolder) { surfaceRef.set(holder.surface) }
                            override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) { surfaceRef.set(holder.surface) }
                            override fun surfaceDestroyed(holder: SurfaceHolder) { surfaceRef.set(null) }
                        })
                    }
                },
                modifier = Modifier.fillMaxWidth().height(180.dp),
            )

            // Bảng kết quả trực tiếp.
            for (c in combos) {
                val t = c.tput
                val line = if (c.phases.isEmpty() && c.skip != null) {
                    "${c.codec.label} ${c.w}x${c.h} ${c.decoder}: bỏ qua (${c.skip})"
                } else {
                    "${c.codec.label} ${c.w}x${c.h} ${c.decoder} [${if (c.keys) c.tier else "bare"}]\n" +
                        "  throughput ${t?.let { String.format("%.0f", it.fps) } ?: "..."} fps  " +
                        "p50/p99 ${t?.let { String.format("%.1f/%.1f", it.p50Ms, it.p99Ms) } ?: "-"} ms  " +
                        "giữ nhịp tối đa: ${if (c.maxSustain == 0) "-" else c.maxSustain}${c.skip?.let { "  (dừng: $it)" } ?: ""}"
                }
                Text(line, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
            }

            md?.let { text ->
                Text("Đã lưu: ${savedMd?.absolutePath ?: "(không lưu được)"}", style = MaterialTheme.typography.bodySmall)
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(onClick = {
                        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                        cm.setPrimaryClip(ClipData.newPlainText("chip", text))
                        Toast.makeText(ctx, "Đã chép", Toast.LENGTH_SHORT).show()
                    }) { Text("Chép") }
                    OutlinedButton(onClick = {
                        savedMd?.let { ChipReport.shareFile(ctx, it, "text/markdown", "Giới hạn chip") }
                    }, enabled = savedMd != null) { Text("Chia sẻ .md") }
                    OutlinedButton(onClick = {
                        savedJson?.let { ChipReport.shareFile(ctx, it, "application/json", "Giới hạn chip (JSON)") }
                    }, enabled = savedJson != null) { Text("Chia sẻ .json") }
                }
            }
            if (!running) {
                OutlinedButton(onClick = {
                    val h = sessionHandle()
                    val f = ChipReport.latestSaved(ctx)
                    if (h == 0L || !NativeBridge.available) {
                        Toast.makeText(ctx, "Cần kết nối phiên tới laptop trước (rồi bấm lại).", Toast.LENGTH_LONG).show()
                    } else if (f == null) {
                        Toast.makeText(ctx, "Chưa có kết quả đã lưu.", Toast.LENGTH_SHORT).show()
                    } else {
                        uploadAsync(h, f.readText())
                        Toast.makeText(ctx, "Đang gửi ${ChipReport.uploadName()} lên laptop", Toast.LENGTH_SHORT).show()
                    }
                }, modifier = Modifier.fillMaxWidth()) { Text("Gửi kết quả mới nhất lên laptop (${ChipReport.uploadName()})") }
            }

            // ----- Perfetto -----
            Text("Perfetto trong app", style = MaterialTheme.typography.titleSmall)
            Text(
                "Các mốc rv.jni_submit / rv.queue_input / rv.decode / rv.present / rv.release dùng chung cookie theo khung. " +
                    "Bấm ghi rồi chạy bài đo (hoặc stream) trong 10 giây.",
                style = MaterialTheme.typography.bodySmall,
            )
            Button(
                onClick = {
                    tracing = true; traceFile = null; traceMsg = "Đang ghi 10 s..."
                    PerfettoCapture.start(ctx, 10_000) { o ->
                        tracing = false; traceFile = o.file; traceMsg = o.message
                    }
                },
                enabled = !tracing,
                modifier = Modifier.fillMaxWidth(),
            ) { Text("Ghi Perfetto trace 10 s") }
            if (!PerfettoCapture.available()) Text(PerfettoCapture.adbInstructions(ctx), style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
            if (traceMsg.isNotEmpty()) Text(traceMsg, style = MaterialTheme.typography.bodySmall)
            traceFile?.let { tf ->
                OutlinedButton(onClick = { ChipReport.shareFile(ctx, tf, "application/octet-stream", "Perfetto trace") }) { Text("Chia sẻ .perfetto-trace") }
                Text("Mở tại https://ui.perfetto.dev -> Open trace file.", style = MaterialTheme.typography.bodySmall)
            }
            Box(Modifier.padding(bottom = 24.dp))
        }
    }
}

private fun uploadAsync(handle: Long, text: String) {
    Thread({
        try {
            val ok = NativeBridge.nativeUploadLog(handle, ChipReport.uploadName(), text.toByteArray(Charsets.UTF_8))
            RvLog.i("chip: upload ${ChipReport.uploadName()} -> $ok")
        } catch (t: Throwable) {
            RvLog.w("chip: upload lỗi", t)
        }
    }, "rv-chip-upload").also { it.isDaemon = true; it.start() }
}
