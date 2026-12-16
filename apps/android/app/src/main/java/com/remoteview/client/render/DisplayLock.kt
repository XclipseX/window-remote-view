package com.remoteview.client.render

import android.app.Activity
import android.os.Build
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import android.view.WindowManager
import java.lang.ref.WeakReference
import kotlin.math.abs

/**
 * Chính sách bảo vệ khởi động / cấu hình lại và trễ chuyển đổi (hysteresis) thuần Kotlin/JVM cho [DisplayLock].
 *
 * Ngăn dao động bỏ ghim 120Hz -> 60Hz sau ~1s lúc mới khởi động (khi đang chờ keyframe đầu tiên),
 * vốn từng kích hoạt chuyển mode hiển thị của hệ điều hành và kéo vòng lặp thương lượng 60 <-> 120Hz.
 */
class DisplayPinPolicy(
    val startupGraceMs: Long = DisplayLock.DEFAULT_STARTUP_GRACE_MS,
    val minHoldMs: Long = DisplayLock.DEFAULT_MIN_HOLD_MS,
) {
    var isPinned: Boolean = false
        private set
    private var graceUntilMs: Long = 0L
    private var lastTransitionMs: Long = Long.MIN_VALUE / 2
    private var framesPresentedSincePin: Long = 0L

    val hasPresentedFrame: Boolean get() = framesPresentedSincePin > 0L

    fun isInGracePeriod(nowMs: Long): Boolean = nowMs < graceUntilMs

    fun onPinned(nowMs: Long) {
        isPinned = true
        graceUntilMs = maxOf(graceUntilMs, nowMs + startupGraceMs)
        lastTransitionMs = nowMs
        framesPresentedSincePin = 0L
    }

    /** Gia hạn vùng bảo vệ khi luồng mới khởi động hoặc thay đổi cấu hình (mime/size/fps). */
    fun onStreamConfigured(nowMs: Long) {
        graceUntilMs = maxOf(graceUntilMs, nowMs + startupGraceMs)
    }

    fun onFramePresented(@Suppress("UNUSED_PARAMETER") nowMs: Long) {
        framesPresentedSincePin++
    }

    /**
     * Chỉ cho phép bỏ ghim khi:
     * - [force] = true (đóng phiên/Activity), HOẶC
     * - Đã trình chiếu ít nhất 1 khung kể từ lần ghim này (không bao giờ bỏ ghim khi đang chờ IDR đầu tiên), VÀ
     * - Đã qua vùng bảo vệ khởi động/cấu hình lại ([startupGraceMs]), VÀ
     * - Đã giữ mode hiện tại ít nhất [minHoldMs] để tránh dao động chuyển mode OS.
     */
    fun canUnlock(nowMs: Long, force: Boolean = false): Boolean {
        if (force) return true
        if (!isPinned) return false
        if (framesPresentedSincePin <= 0L) return false
        if (nowMs < graceUntilMs) return false
        if ((nowMs - lastTransitionMs) < minHoldMs) return false
        return true
    }

    fun onUnlocked(nowMs: Long) {
        isPinned = false
        lastTransitionMs = nowMs
    }

    fun reset() {
        isPinned = false
        graceUntilMs = 0L
        lastTransitionMs = Long.MIN_VALUE / 2
        framesPresentedSincePin = 0L
    }
}

/**
 * Khóa tần số quét màn hình theo FPS nguồn và chọn mode refresh cao nhất ở độ phân giải gốc.
 *
 * - Sử dụng `Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS` (API 31+) để khớp nhịp luồng mà KHÔNG bao giờ
 *   ép chuyển đổi display mode gây gián đoạn HWC scanout hoặc ngắt quãng giải mã MediaCodec.
 * - Có vùng bảo vệ khởi động / cấu hình lại ([DEFAULT_STARTUP_GRACE_MS]) và hysteresis ([DEFAULT_MIN_HOLD_MS])
 *   để chấm dứt hiện tượng bỏ ghim sau ~1s lúc đang chờ IDR đầu tiên.
 */
object DisplayLock {
    private const val TAG = "RvDisplayLock"

    const val DEFAULT_STARTUP_GRACE_MS = 6_000L
    const val DEFAULT_MIN_HOLD_MS = 4_000L
    private const val FPS_EPSILON = 0.5f

    private var lastSurfaceRef: WeakReference<Surface>? = null
    private var lastAppliedFps: Float = -1f
    private val policy = DisplayPinPolicy()
    @Volatile private var awaitingFirstPresentedFrame: Boolean = true

    /** Trạng thái ghim hiện tại trong chính sách nội bộ. */
    val isPinned: Boolean get() = synchronized(this) { policy.isPinned }

    /** Báo cho DisplayLock biết luồng vừa khởi tạo / đổi cấu hình để gia hạn vùng bảo vệ khởi động. */
    @Synchronized
    fun notifyStreamConfigured() {
        policy.onStreamConfigured(SystemClock.elapsedRealtime())
    }

    /**
     * Báo đã trình chiếu ít nhất một khung hình thành công.
     * Đường nóng 120Hz chỉ đọc 1 biến volatile (0 khoá, 0 cấp phát) sau khung đầu tiên của mỗi đợt ghim.
     */
    fun notifyFramePresented() {
        if (!awaitingFirstPresentedFrame) return
        synchronized(this) {
            if (!awaitingFirstPresentedFrame) return
            awaitingFirstPresentedFrame = false
            policy.onFramePresented(SystemClock.elapsedRealtime())
        }
    }

    /** Kiểm tra hiện đã qua vùng bảo vệ khởi động và hysteresis để được bỏ ghim hay chưa. */
    @Synchronized
    fun canUnlockRefresh(): Boolean = policy.canUnlock(SystemClock.elapsedRealtime(), force = false)

    /** Đặt lại trạng thái nội bộ khi kết thúc phiên. */
    @Synchronized
    fun reset() {
        policy.reset()
        awaitingFirstPresentedFrame = true
        lastSurfaceRef = null
        lastAppliedFps = -1f
    }

    /**
     * Gọi `Surface.setFrameRate(fps, FRAME_RATE_COMPATIBILITY_DEFAULT, CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS)` (API 31+)
     * một lần duy nhất cho mỗi Surface hoặc khi FPS nguồn thực sự đổi — tránh lặp IPC tới SurfaceFlinger
     * và không bao giờ dùng `CHANGE_FRAME_RATE_ALWAYS` gây chuyển mode không mượt làm giật/treo giải mã.
     */
    @Synchronized
    fun applyFrameRate(surface: Surface, fps: Float) {
        if (!surface.isValid || !fps.isFinite() || fps <= 0f) return
        if (lastSurfaceRef?.get() === surface && abs(lastAppliedFps - fps) < FPS_EPSILON) return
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
            policy.onStreamConfigured(SystemClock.elapsedRealtime())
        } catch (e: Exception) {
            Log.w(TAG, "setFrameRate($fps) bị từ chối: $e")
        }
    }

    /**
     * Bỏ phiếu tần số của Surface (`setFrameRate(0)`) để SurfaceFlinger/LTPO hạ tần số khi tĩnh.
     * Bị chặn tự động trong vùng bảo vệ khởi động/cấu hình lại hoặc khi chưa đủ thời gian giữ mode
     * trừ khi [force] = true.
     */
    @JvmOverloads
    @Synchronized
    fun releaseFrameRate(surface: Surface, force: Boolean = false) {
        if (!surface.isValid || Build.VERSION.SDK_INT < 30) return
        val now = SystemClock.elapsedRealtime()
        if (!force && (policy.isInGracePeriod(now) || (policy.isPinned && !policy.canUnlock(now, force = false)))) {
            return
        }
        if (lastSurfaceRef?.get() === surface && lastAppliedFps == 0f) return
        try {
            if (Build.VERSION.SDK_INT >= 31) {
                surface.setFrameRate(0f, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT, Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS)
            } else {
                surface.setFrameRate(0f, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT)
            }
            lastSurfaceRef = WeakReference(surface)
            lastAppliedFps = 0f
        } catch (e: Exception) {
            Log.w(TAG, "setFrameRate(0) bị từ chối: $e")
        }
    }

    /**
     * Chọn Display.Mode có refresh cao nhất ở cùng độ phân giải vật lý với mode hiện tại
     * và đặt WindowManager.LayoutParams.preferredDisplayModeId.
     * @return refresh rate đã chọn, hoặc null nếu không áp dụng được (API < 23).
     */
    @Synchronized
    fun lockHighestRefresh(activity: Activity): Float? {
        if (Build.VERSION.SDK_INT < 23) return null
        @Suppress("DEPRECATION")
        val display = if (Build.VERSION.SDK_INT >= 30) {
            runCatching { activity.display }.getOrNull() ?: activity.windowManager.defaultDisplay
        } else {
            activity.windowManager.defaultDisplay
        } ?: return null

        val cur = display.mode
        val modes = display.supportedModes
        val best = modes
            .filter { it.physicalWidth == cur.physicalWidth && it.physicalHeight == cur.physicalHeight }
            .ifEmpty { modes.toList() }
            .maxByOrNull { it.refreshRate } ?: return null

        val lp: WindowManager.LayoutParams = activity.window.attributes
        if (lp.preferredDisplayModeId != best.modeId) {
            lp.preferredDisplayModeId = best.modeId
            activity.window.attributes = lp
        }
        policy.onPinned(SystemClock.elapsedRealtime())
        awaitingFirstPresentedFrame = true
        Log.i(TAG, "preferredDisplayModeId=${best.modeId} (${best.refreshRate} Hz), hiện tại ${cur.modeId} (${cur.refreshRate} Hz)")
        return best.refreshRate
    }

    /**
     * Bỏ ghim mode (`preferredDisplayModeId = 0`) để hệ thống/LTPO tự hạ tần số khi nội dung chậm.
     * Sẽ bỏ qua (trả `false`) nếu đang chờ khung đầu tiên, đang trong vùng bảo vệ khởi động
     * ([DEFAULT_STARTUP_GRACE_MS]) hoặc chưa đủ hysteresis ([DEFAULT_MIN_HOLD_MS]), trừ khi [force] = true.
     */
    @JvmOverloads
    @Synchronized
    fun unlockRefresh(activity: Activity, force: Boolean = false): Boolean {
        if (Build.VERSION.SDK_INT < 23) return false
        val now = SystemClock.elapsedRealtime()
        if (!policy.canUnlock(now, force)) {
            Log.d(TAG, "Bỏ qua unlockRefresh (đang chờ khung đầu / vùng bảo vệ / hysteresis)")
            return false
        }
        val lp = activity.window.attributes
        if (lp.preferredDisplayModeId != 0) {
            lp.preferredDisplayModeId = 0
            activity.window.attributes = lp
        }
        policy.onUnlocked(now)
        return true
    }

    /** Mô tả ngắn mode/refresh hiện tại (log để so sánh LTPO có hạ khi tĩnh hay không). */
    fun describe(activity: Activity): String {
        @Suppress("DEPRECATION")
        val d = if (Build.VERSION.SDK_INT >= 30) {
            runCatching { activity.display }.getOrNull() ?: activity.windowManager.defaultDisplay
        } else {
            activity.windowManager.defaultDisplay
        } ?: return "display=?"
        return "mode=${d.mode.modeId} ${d.mode.refreshRate}Hz refreshRate=${d.refreshRate} pref=${activity.window.attributes.preferredDisplayModeId}"
    }
}
