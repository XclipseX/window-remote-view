package com.remoteview.client.render

import android.app.Activity
import android.os.Build
import android.util.Log
import android.view.Surface
import android.view.WindowManager
import java.lang.ref.WeakReference

// UNBUILT: chưa biên dịch.

/**
 * Khóa tần số quét màn hình theo FPS nguồn và chọn mode refresh cao nhất ở độ phân giải gốc.
 * Nội dung host có FPS biến thiên (1..120, sàn FPS khi tĩnh) nên KHÔNG khai báo FIXED_SOURCE; ghim mode có thể bỏ
 * ([unlockRefresh]) khi nội dung chậm để LTPO hạ tần số.
 */
object DisplayLock {
    private const val TAG = "RvDisplayLock"

    private var lastSurfaceRef: WeakReference<Surface>? = null
    private var lastAppliedFps: Float = -1f

    /**
     * Gọi `Surface.setFrameRate(fps, FIXED_SOURCE, CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS)` (API 31+)
     * một lần duy nhất cho mỗi Surface hoặc khi FPS nguồn thực sự đổi — tránh lặp `setFrameRate`
     * hay dùng `CHANGE_FRAME_RATE_ALWAYS` gây chuyển mode LTPO làm giật/rớt khung hình.
     */
    @Synchronized
    fun applyFrameRate(surface: Surface, fps: Float) {
        if (!surface.isValid || fps <= 0f) return
        if (lastSurfaceRef?.get() === surface && lastAppliedFps == fps) return
        try {
            when {
                Build.VERSION.SDK_INT >= 31 -> surface.setFrameRate(
                    fps,
                    Surface.FRAME_RATE_COMPATIBILITY_DEFAULT,
                    Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS,
                )
                Build.VERSION.SDK_INT >= 30 -> surface.setFrameRate(
                    fps,
                    Surface.FRAME_RATE_COMPATIBILITY_DEFAULT,
                )
            }
            lastSurfaceRef = WeakReference(surface)
            lastAppliedFps = fps
        } catch (e: IllegalArgumentException) {
            Log.w(TAG, "setFrameRate($fps) bị từ chối: $e")
        }
    }

    /**
     * Bỏ phiếu tần số của Surface (setFrameRate(0) = "không ưu tiên") để SurfaceFlinger/LTPO hạ tần số khi tĩnh;
     * [applyFrameRate] sau đó khai báo lại FPS nguồn. Không làm gì ở API < 30.
     */
    @Synchronized
    fun releaseFrameRate(surface: Surface) {
        if (!surface.isValid || Build.VERSION.SDK_INT < 30) return
        try {
            if (Build.VERSION.SDK_INT >= 31) {
                surface.setFrameRate(0f, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT, Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS)
            } else {
                surface.setFrameRate(0f, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT)
            }
            lastAppliedFps = -1f
        } catch (e: IllegalArgumentException) {
            Log.w(TAG, "setFrameRate(0) bị từ chối: $e")
        }
    }

    /**
     * Chọn Display.Mode có refresh cao nhất ở cùng độ phân giải vật lý với mode hiện tại
     * và đặt WindowManager.LayoutParams.preferredDisplayModeId.
     * @return refresh rate đã chọn, hoặc null nếu không áp dụng được (API < 23).
     */
    fun lockHighestRefresh(activity: Activity): Float? {
        if (Build.VERSION.SDK_INT < 23) return null
        @Suppress("DEPRECATION")
        val display = if (Build.VERSION.SDK_INT >= 30) {
            runCatching { activity.display }.getOrNull()
        } else {
            activity.windowManager.defaultDisplay
        } ?: return null

        val cur = display.mode
        val best = display.supportedModes
            .filter { it.physicalWidth == cur.physicalWidth && it.physicalHeight == cur.physicalHeight }
            .maxByOrNull { it.refreshRate } ?: return null

        val lp: WindowManager.LayoutParams = activity.window.attributes
        if (lp.preferredDisplayModeId != best.modeId) {
            lp.preferredDisplayModeId = best.modeId
            activity.window.attributes = lp
        }
        Log.i(TAG, "preferredDisplayModeId=${best.modeId} (${best.refreshRate} Hz), hiện tại ${cur.modeId} (${cur.refreshRate} Hz)")
        return best.refreshRate
    }

    /** Bỏ ghim mode (preferredDisplayModeId = 0) để hệ thống/LTPO tự hạ tần số khi nội dung chậm. */
    fun unlockRefresh(activity: Activity) {
        if (Build.VERSION.SDK_INT < 23) return
        val lp = activity.window.attributes
        if (lp.preferredDisplayModeId != 0) {
            lp.preferredDisplayModeId = 0
            activity.window.attributes = lp
        }
    }

    /** Mô tả ngắn mode/refresh hiện tại (log để so sánh LTPO có hạ khi tĩnh hay không). */
    fun describe(activity: Activity): String {
        @Suppress("DEPRECATION")
        val d = if (Build.VERSION.SDK_INT >= 30) runCatching { activity.display }.getOrNull()
        else activity.windowManager.defaultDisplay
        d ?: return "display=?"
        return "mode=${d.mode.modeId} ${d.mode.refreshRate}Hz refreshRate=${d.refreshRate} pref=${activity.window.attributes.preferredDisplayModeId}"
    }
}
