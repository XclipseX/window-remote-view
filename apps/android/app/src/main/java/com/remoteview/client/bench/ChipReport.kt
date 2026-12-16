package com.remoteview.client.bench

import android.content.Context
import android.content.Intent
import android.os.Build
import androidx.core.content.FileProvider
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

// UNBUILT: chưa biên dịch.

/** Báo cáo "Giới hạn chip": Markdown + JSON, lưu file và chia sẻ. */
object ChipReport {
    private fun f(v: Float, d: Int = 1) = if (v.isNaN()) "n/a" else String.format(Locale.US, "%.${d}f", v)

    fun deviceSlug(): String =
        (Build.MODEL ?: "android").lowercase(Locale.US).replace(Regex("[^a-z0-9]+"), "-").trim('-').ifEmpty { "android" }

    fun uploadName() = "bench-chip-${deviceSlug()}.md"

    fun markdown(combos: List<ChipCombo>, note: String): String {
        val sb = StringBuilder()
        sb.appendLine("# Giới hạn chip - ${Build.MANUFACTURER} ${Build.MODEL}")
        sb.appendLine()
        sb.appendLine("- Android ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT})" +
            if (Build.VERSION.SDK_INT >= 31) ", SoC ${Build.SOC_MANUFACTURER} ${Build.SOC_MODEL}" else "")
        sb.appendLine("- Thời điểm: ${SimpleDateFormat("yyyy-MM-dd HH:mm:ss", Locale.US).format(Date())}")
        sb.appendLine("- Kết thúc: $note")
        sb.appendLine("- Clip: HW encoder, mẫu chuyển động mạnh, IDR mỗi 2 s, ${ChipClips.SECONDS} s @ ${ChipClips.FPS} fps, bitrate cao")
        sb.appendLine("- Realtime: giải mã giữ nhịp rồi render ra SurfaceView; 'giữ nhịp' = fps ra >= 95% mục tiêu, tick lỡ <= 2%, khung trễ (>2 chu kỳ) <= 5%")
        sb.appendLine()
        sb.appendLine("## Tổng hợp")
        sb.appendLine()
        sb.appendLine("| Codec | Độ phân giải | Decoder | Khóa tier | Throughput fps | p50/p95/p99 ms (tput) | Max realtime fps giữ nhịp |")
        sb.appendLine("|---|---|---|---|---|---|---|")
        for (c in combos) {
            if (c.skip != null && c.phases.isEmpty()) {
                sb.appendLine("| ${c.codec.label} | ${c.w}x${c.h} | ${c.decoder} | - | bỏ qua | ${c.skip} | - |")
                continue
            }
            val t = c.tput
            sb.appendLine(
                "| ${c.codec.label} | ${c.w}x${c.h} | ${c.decoder} | ${if (c.keys) c.tier else "không (bare)"} | " +
                    "${t?.let { f(it.fps) } ?: "n/a"} | ${t?.let { "${f(it.p50Ms, 2)}/${f(it.p95Ms, 2)}/${f(it.p99Ms, 2)}" } ?: "n/a"} | " +
                    "${if (c.maxSustain == 0) "không đạt mức nào" else c.maxSustain.toString()}${if (c.skip != null) " (dừng: ${c.skip})" else ""} |",
            )
        }
        sb.appendLine()
        sb.appendLine("## Chi tiết từng pha")
        for (c in combos) {
            if (c.phases.isEmpty() && c.skip == null) continue
            sb.appendLine()
            sb.appendLine("### ${c.codec.label} ${c.w}x${c.h} - ${c.decoder} - ${if (c.keys) "khóa tier ${c.tier}" else "bare"}")
            if (c.caps.isNotEmpty()) sb.appendLine("Khả năng khai báo: ${c.caps}")
            if (c.skip != null) sb.appendLine("Ghi chú: ${c.skip}")
            sb.appendLine()
            sb.appendLine("| Pha | fps ra | p50 | p95 | p99 | max | trễ | tick lỡ | giữ nhịp | nhiệt | headroom | mA | CPU MHz | ghi chú |")
            sb.appendLine("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|")
            for (p in c.phases) {
                sb.appendLine(
                    "| ${if (p.rate == 0) "throughput" else "rt ${p.rate}"} | ${f(p.fps)} | ${f(p.p50Ms, 2)} | ${f(p.p95Ms, 2)} | ${f(p.p99Ms, 2)} | ${f(p.maxMs, 2)} | " +
                        "${p.late} | ${p.missed}/${p.ticks} | ${p.keepsUp?.let { if (it) "CÓ" else "KHÔNG" } ?: "-"} | " +
                        "${StressRunner.thermalName(p.thermal)} | ${f(p.headroom, 2)} | ${f(p.currentMa, 0)} | ${p.cpuMhz} | ${p.note} |",
                )
            }
        }
        return sb.toString()
    }

    fun json(combos: List<ChipCombo>, note: String): String {
        val root = JSONObject()
        root.put("device", "${Build.MANUFACTURER} ${Build.MODEL}")
        root.put("api", Build.VERSION.SDK_INT)
        if (Build.VERSION.SDK_INT >= 31) root.put("soc", "${Build.SOC_MANUFACTURER} ${Build.SOC_MODEL}")
        root.put("note", note)
        val arr = JSONArray()
        for (c in combos) {
            val o = JSONObject()
            o.put("codec", c.codec.label).put("w", c.w).put("h", c.h).put("decoder", c.decoder)
                .put("keys", c.keys).put("tier", c.tier).put("caps", c.caps).put("skip", c.skip ?: JSONObject.NULL)
                .put("max_sustain_fps", c.maxSustain)
            val ph = JSONArray()
            for (p in c.phases) {
                val j = JSONObject()
                j.put("rate", p.rate).put("fps", num(p.fps)).put("p50_ms", num(p.p50Ms)).put("p95_ms", num(p.p95Ms))
                    .put("p99_ms", num(p.p99Ms)).put("max_ms", num(p.maxMs)).put("late", p.late).put("missed", p.missed)
                    .put("ticks", p.ticks).put("frames", p.frames).put("keeps_up", p.keepsUp ?: JSONObject.NULL)
                    .put("thermal", p.thermal).put("headroom", num(p.headroom)).put("cpu_mhz", p.cpuMhz)
                    .put("current_ma", num(p.currentMa)).put("note", p.note)
                ph.put(j)
            }
            o.put("phases", ph)
            arr.put(o)
        }
        root.put("results", arr)
        return root.toString(2)
    }

    private fun num(v: Float): Any = if (v.isNaN()) JSONObject.NULL else v.toDouble()

    /** Lưu .md + .json vào getExternalFilesDir/bench-chip; trả file .md. */
    fun save(ctx: Context, md: String, js: String): File? = runCatching {
        val base = ctx.getExternalFilesDir(null) ?: ctx.filesDir
        val dir = File(base, "bench-chip").also { it.mkdirs() }
        val stamp = SimpleDateFormat("yyyyMMdd_HHmmss", Locale.US).format(Date())
        File(dir, "chip_${deviceSlug()}_$stamp.json").writeText(js)
        File(dir, "chip_${deviceSlug()}_$stamp.md").also { it.writeText(md) }
    }.getOrNull()

    /** Bản .md mới nhất đã lưu (để gửi lên laptop sau khi mở phiên). */
    fun latestSaved(ctx: Context): File? {
        val base = ctx.getExternalFilesDir(null) ?: ctx.filesDir
        return File(base, "bench-chip").listFiles { x -> x.name.endsWith(".md") }?.maxByOrNull { it.lastModified() }
    }

    /** Chia sẻ một file qua FileProvider (sao chép vào cache/share trước). */
    fun shareFile(ctx: Context, src: File, mimeType: String, subject: String) {
        val dir = File(ctx.cacheDir, "share").also { it.mkdirs() }
        val dst = File(dir, src.name)
        src.copyTo(dst, overwrite = true)
        val uri = FileProvider.getUriForFile(ctx, "${ctx.packageName}.logs", dst)
        val send = Intent(Intent.ACTION_SEND).apply {
            type = mimeType
            putExtra(Intent.EXTRA_STREAM, uri)
            putExtra(Intent.EXTRA_SUBJECT, subject)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        ctx.startActivity(Intent.createChooser(send, null).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    }
}
