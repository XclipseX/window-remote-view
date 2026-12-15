package com.remoteview.client.usb

import android.app.Activity
import android.os.Build
import android.util.DisplayMetrics
import com.remoteview.client.StreamSettings
import com.remoteview.client.decoder.CodecPreference
import com.remoteview.client.decoder.CodecSelector
import com.remoteview.client.decoder.MimeTypes
import org.json.JSONArray
import org.json.JSONObject
import kotlin.math.roundToInt

// UNBUILT: chưa biên dịch.

/** Độ phân giải gốc + tần số quét cao nhất ở độ phân giải đó (ví dụ 2800x1752@120). */
data class NativeDisplay(val width: Int, val height: Int, val refreshHz: Int)

/** Mô tả thuần Kotlin/JVM cho một `Display.Mode` để kiểm thử độc lập với Android SDK. */
data class DisplayModeSpec(
    val modeId: Int,
    val physicalWidth: Int,
    val physicalHeight: Int,
    val refreshRate: Float,
    val alternativeRefreshRates: FloatArray = FloatArray(0),
) {
    override fun equals(other: Any?): Boolean {
        if (this === other) return true
        if (other !is DisplayModeSpec) return false
        return modeId == other.modeId &&
            physicalWidth == other.physicalWidth &&
            physicalHeight == other.physicalHeight &&
            refreshRate == other.refreshRate &&
            alternativeRefreshRates.contentEquals(other.alternativeRefreshRates)
    }

    override fun hashCode(): Int {
        var r = modeId
        r = 31 * r + physicalWidth
        r = 31 * r + physicalHeight
        r = 31 * r + refreshRate.hashCode()
        r = 31 * r + alternativeRefreshRates.contentHashCode()
        return r
    }
}

object DisplayCaps {

    /**
     * Luôn tính tần số quét tối đa từ `display.supportedModes` (ưu tiên cùng kích thước vật lý với mode hiện tại,
     * kể cả `alternativeRefreshRates` của LTPO trên API 31+), TUYỆT ĐỐI không dùng `display.refreshRate` nhất thời
     * khi danh sách `supportedModes` khả dụng — tránh vòng lặp thương lượng `60 <-> 120 Hz` lúc LTPO hạ tần số.
     */
    fun maxSupportedRefreshHz(
        current: DisplayModeSpec?,
        supported: List<DisplayModeSpec>,
        fallbackRefreshRate: Float = 60f,
    ): Int {
        val matching = if (current != null) {
            supported.filter {
                it.physicalWidth == current.physicalWidth && it.physicalHeight == current.physicalHeight
            }
        } else {
            emptyList()
        }
        val pool = if (matching.isNotEmpty()) matching else supported
        var best = 0f
        for (m in pool) {
            if (m.refreshRate.isFinite() && m.refreshRate > best) best = m.refreshRate
            for (alt in m.alternativeRefreshRates) {
                if (alt.isFinite() && alt > best) best = alt
            }
        }
        if (best >= 1f) return best.roundToInt()
        val fb = if (fallbackRefreshRate.isFinite() && fallbackRefreshRate >= 1f) fallbackRefreshRate else 60f
        return fb.roundToInt()
    }

    /** Tính FPS mục tiêu của luồng: chỉ bị giới hạn bởi cài đặt người dùng và tần số quét tối đa phần cứng. */
    fun resolveTargetFps(settingsFps: Int, maxSupportedHz: Int): Int {
        val req = settingsFps.coerceAtLeast(1)
        return if (maxSupportedHz > 0) minOf(req, maxSupportedHz) else req
    }

    /**
     * Trả `false` nếu độ phân giải vật lý và tần số quét tối đa được hỗ trợ KHÔNG đổi
     * (ví dụ khi LTPO chuyển nhất thời `120 Hz <-> 60 Hz` trong `onDisplayChanged`).
     */
    fun hasSignificantDisplayChange(prev: NativeDisplay?, next: NativeDisplay): Boolean {
        if (prev == null) return true
        return prev.width != next.width || prev.height != next.height || prev.refreshHz != next.refreshHz
    }

    @Suppress("DEPRECATION")
    fun nativeDisplay(activity: Activity): NativeDisplay {
        val d = if (Build.VERSION.SDK_INT >= 30) {
            runCatching { activity.display }.getOrNull() ?: activity.windowManager.defaultDisplay
        } else {
            activity.windowManager.defaultDisplay
        }
        val dm = DisplayMetrics()
        d.getRealMetrics(dm)
        val hz = if (Build.VERSION.SDK_INT >= 23) {
            fun toSpec(m: android.view.Display.Mode): DisplayModeSpec {
                val alts = if (Build.VERSION.SDK_INT >= 31) m.alternativeRefreshRates else FloatArray(0)
                return DisplayModeSpec(m.modeId, m.physicalWidth, m.physicalHeight, m.refreshRate, alts)
            }
            val curSpec = runCatching { toSpec(d.mode) }.getOrNull()
            val supSpecs = runCatching { d.supportedModes.map(::toSpec) }.getOrDefault(emptyList())
            maxSupportedRefreshHz(curSpec, supSpecs, fallbackRefreshRate = d.refreshRate)
        } else {
            (if (d.refreshRate.isFinite() && d.refreshRate >= 1f) d.refreshRate else 60f).roundToInt()
        }
        return NativeDisplay(dm.widthPixels, dm.heightPixels, hz)
    }

    /**
     * Danh sách codec quảng bá cho host theo thứ tự ưu tiên ("hevc"/"h264"/"av1").
     * HEVC chỉ khi có decoder phần cứng; AV1 chỉ khi cài đặt cho phép (hoặc người dùng chọn AV1) và có decoder phần cứng.
     * h264 luôn có mặt (mọi máy giải được) trừ khi bị lọc bởi lựa chọn codec... nó luôn là phương án cuối.
     */
    fun advertisedCodecs(settings: StreamSettings): List<String> {
        val hevc = CodecSelector.hasHardwareDecoder(MimeTypes.HEVC)
        // MediaTek (c2.mtk.*) giải AV1 chậm (~18-25 ms/khung): chỉ quảng bá khi người dùng CHỌN RÕ codec AV1.
        val explicitAv1 = settings.codec == CodecPreference.AV1
        val av1 = (settings.allowAv1 || explicitAv1) &&
            CodecSelector.hasHardwareDecoder(MimeTypes.AV1, excludeMtk = !explicitAv1)
        val out = ArrayList<String>()
        when (settings.codec) {
            CodecPreference.H264 -> {}
            CodecPreference.HEVC -> if (hevc) out += "hevc"
            CodecPreference.AV1 -> { if (av1) out += "av1"; if (hevc) out += "hevc" }
            CodecPreference.AUTO -> { if (av1) out += "av1"; if (hevc) out += "hevc" }
        }
        out += "h264"
        return out
    }

    /**
     * JSON caps cho Hello. Ở chế độ [usbDisplay], host dùng display_width/height/refresh để tạo
     * màn hình ảo khớp (IDD) thay vì chụp màn hình có sẵn.
     * Lõi Rust đọc display_width/height/refresh_hz (-> ControlMessage::Hello) và "otp" (PIN ghép đôi với host).
     */
    fun helloJson(
        activity: Activity,
        settings: StreamSettings,
        usbDisplay: Boolean,
        otp: String? = null,
        deviceName: String = DeviceName.friendly(activity),
    ): String {
        val nd = nativeDisplay(activity)
        val k = settings.resolutionPercent.coerceIn(25, 100) / 100f
        val targetFps = resolveTargetFps(settings.fps, nd.refreshHz)
        fun even(v: Float) = ((v.toInt() / 2) * 2).coerceAtLeast(2)
        return JSONObject().apply {
            put("mode", "usb_display") // USB và LAN giống hệt nhau: host dùng setting --display của GUI
            put("display_width", even(nd.width * k))
            put("display_height", even(nd.height * k))
            put("display_refresh_hz", targetFps)
            put("create_virtual_display", true)
            put("touch", JSONObject().put("max_points", 10).put("absolute_max", 65535))
            put("otp", otp ?: settings.usbOtp)
            put("device_name", deviceName)
            put("pen", true)
            put("codecs", JSONArray().also { a -> advertisedCodecs(settings).forEach { a.put(it) } })
            put("audio", JSONObject().apply {
                put("enabled", settings.audioEnabled)
                put("sample_rate", 48000)
                put("channels", 2)
                put("codecs", JSONArray().put("opus").put("pcm_s16le"))
            })
        }.toString()
    }
}
