package com.remoteview.client.perf

import android.content.Context
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock

/**
 * Máy trạng thái điều tiết nhiệt thuần Kotlin/JVM (chống dao động FPS/bitrate):
 * - Bỏ qua mọi mẫu `NaN` / âm / không hữu hạn.
 * - Chỉ hạ bậc (`FULL -> REDUCED_BITRATE -> DROP_TO_60`) sau [escalateSamples] mẫu nóng liên tiếp
 *   (tránh phản ứng với nhiễu nhất thời của `getThermalHeadroom`).
 * - Chỉ nhả lại (`DROP_TO_60 -> REDUCED_BITRATE -> FULL`) khi headroom giảm dưới ngưỡng trừ [hysteresis]
 *   VÀ đã giữ trạng thái hiện tại ít nhất [recoverHoldMs] để tuyệt đối không gây vòng lặp 60 <-> 120 Hz.
 */
class ThermalPolicy(
    private val tReduce: Float = ThermalGovernor.T_REDUCE,
    private val tDrop: Float = ThermalGovernor.T_DROP,
    private val hysteresis: Float = ThermalGovernor.HYST,
    private val escalateSamples: Int = ThermalGovernor.ESCALATE_SAMPLES,
    private val recoverHoldMs: Long = ThermalGovernor.RECOVER_HOLD_MS,
) {
    var level: ThermalGovernor.Level = ThermalGovernor.Level.FULL
        private set
    private var lastTransitionMs: Long = Long.MIN_VALUE / 2
    private var hotReduceStreak: Int = 0
    private var hotDropStreak: Int = 0

    fun reset() {
        level = ThermalGovernor.Level.FULL
        lastTransitionMs = Long.MIN_VALUE / 2
        hotReduceStreak = 0
        hotDropStreak = 0
    }

    fun evaluate(headroom: Float, nowMs: Long): ThermalGovernor.Level {
        if (!headroom.isFinite() || headroom < 0f) return level

        if (headroom >= tDrop) {
            hotDropStreak++
            hotReduceStreak++
        } else if (headroom >= tReduce) {
            hotDropStreak = 0
            hotReduceStreak++
        } else {
            hotDropStreak = 0
            hotReduceStreak = 0
        }

        val canRecover = (nowMs - lastTransitionMs) >= recoverHoldMs
        val target = when (level) {
            ThermalGovernor.Level.FULL -> when {
                hotDropStreak >= escalateSamples -> ThermalGovernor.Level.DROP_TO_60
                hotReduceStreak >= escalateSamples -> ThermalGovernor.Level.REDUCED_BITRATE
                else -> ThermalGovernor.Level.FULL
            }
            ThermalGovernor.Level.REDUCED_BITRATE -> when {
                hotDropStreak >= escalateSamples -> ThermalGovernor.Level.DROP_TO_60
                canRecover && headroom < tReduce - hysteresis -> ThermalGovernor.Level.FULL
                else -> ThermalGovernor.Level.REDUCED_BITRATE
            }
            ThermalGovernor.Level.DROP_TO_60 -> when {
                canRecover && headroom < tReduce - hysteresis -> ThermalGovernor.Level.FULL
                canRecover && headroom < tDrop - hysteresis -> ThermalGovernor.Level.REDUCED_BITRATE
                else -> ThermalGovernor.Level.DROP_TO_60
            }
        }
        if (target != level) {
            level = target
            lastTransitionMs = nowMs
            hotDropStreak = 0
            hotReduceStreak = 0
        }
        return level
    }
}

/**
 * Theo dõi thermal headroom: < 0.75 full; 0.75–0.9 bitrate 70%; >= 0.9 hạ về 60 fps.
 * Dùng [ThermalPolicy] với debounce liên tiếp, hysteresis 0.08 và thời gian giữ tối thiểu 30 s
 * khi phục hồi để không bao giờ dao động FPS/chất lượng.
 */
class ThermalGovernor(context: Context, private val listener: Listener) {

    interface Listener {
        /** scale = 1.0 (bình thường) hoặc 0.7. */
        fun onBitrateScale(scale: Float)
        /** maxFps = 60 khi quá nóng, null = bỏ giới hạn. */
        fun onFpsCap(maxFps: Int?)
    }

    enum class Level { FULL, REDUCED_BITRATE, DROP_TO_60 }

    private val policy = ThermalPolicy()
    val level: Level get() = policy.level

    private val pm = context.getSystemService(Context.POWER_SERVICE) as PowerManager
    private val handler = Handler(Looper.getMainLooper())
    private var running = false

    private val poll = object : Runnable {
        override fun run() {
            if (!running) return
            evaluateAt(readHeadroom(), SystemClock.elapsedRealtime())
            handler.postDelayed(this, POLL_MS)
        }
    }

    fun start() {
        if (running) return
        running = true
        handler.post(poll)
    }

    fun stop() {
        running = false
        handler.removeCallbacks(poll)
    }

    /** Headroom 0..1+ (1.0 = bắt đầu throttle nặng). Dự báo 10 s; rơi về thermal status nếu không có. */
    private fun readHeadroom(): Float {
        if (Build.VERSION.SDK_INT >= 30) {
            val h = pm.getThermalHeadroom(FORECAST_S)
            if (h.isFinite() && h >= 0f) return h
        }
        if (Build.VERSION.SDK_INT >= 29) {
            return when (pm.currentThermalStatus) {
                PowerManager.THERMAL_STATUS_NONE, PowerManager.THERMAL_STATUS_LIGHT -> 0.5f
                PowerManager.THERMAL_STATUS_MODERATE -> 0.8f
                else -> 0.95f // SEVERE trở lên
            }
        }
        return 0f
    }

    internal fun evaluate(headroom: Float) {
        evaluateAt(headroom, SystemClock.elapsedRealtime())
    }

    internal fun evaluateAt(headroom: Float, nowMs: Long) {
        val prev = policy.level
        val target = policy.evaluate(headroom, nowMs)
        if (target == prev) return
        when (target) {
            Level.FULL -> { listener.onFpsCap(null); listener.onBitrateScale(1.0f) }
            Level.REDUCED_BITRATE -> { listener.onFpsCap(null); listener.onBitrateScale(0.7f) }
            Level.DROP_TO_60 -> { listener.onBitrateScale(0.7f); listener.onFpsCap(60) }
        }
    }

    companion object {
        const val T_REDUCE = 0.75f
        const val T_DROP = 0.90f
        const val HYST = 0.08f
        const val ESCALATE_SAMPLES = 2
        const val RECOVER_HOLD_MS = 30_000L
        private const val FORECAST_S = 10
        private const val POLL_MS = 3_000L
    }
}
