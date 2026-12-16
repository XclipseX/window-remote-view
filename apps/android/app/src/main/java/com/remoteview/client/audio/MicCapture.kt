package com.remoteview.client.audio

import android.Manifest
import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.AudioRecordingConfiguration
import android.media.MediaRecorder
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.Process
import androidx.core.content.ContextCompat
import com.remoteview.client.RvLog
import java.util.concurrent.atomic.AtomicBoolean

/** Cấu hình micro do Windows host gửi qua gói `MIC_CONFIG (0x16)`. */
data class MicConfig(
    val enabled: Boolean = false,
    val bitrateKbps: Int = 48,
    val lowDelay: Boolean = false,
    val fec: Boolean = true,
    val dtx: Boolean = true,
    val aecMode: Int = MicCapture.AEC_MODE_SOFTWARE_AEC3,
)

/** Kết quả chọn nguồn thu và chế độ AudioManager. */
data class MicAudioSourceChoice(
    val audioSource: Int,
    /** Chỉ true khi người dùng chủ động chọn dự phòng HardwareVoiceComm (aecMode == 1). */
    val useVoiceCommMode: Boolean,
)

/**
 * Quy tắc chọn AudioSource thuần Kotlin (dễ kiểm thử unit test trên JVM).
 *
 * Nguyên tắc bảo toàn 4 loa AKG / stereo trên Samsung:
 * - Mặc định (`SoftwareAec3 = 0` hoặc `Off = 2`): giữ `AudioManager.MODE_NORMAL`,
 *   chọn `UNPROCESSED` nếu máy hỗ trợ (`PROPERTY_SUPPORT_AUDIO_SOURCE_UNPROCESSED == "true"`),
 *   ngược lại dùng `VOICE_RECOGNITION`.
 * - Chỉ chuyển sang `VOICE_COMMUNICATION` + `MODE_IN_COMMUNICATION` khi người dùng chọn rõ
 *   chế độ dự phòng `HardwareVoiceComm (1)`.
 */
object MicAudioPolicy {
    fun selectSource(aecMode: Int, supportsUnprocessed: Boolean): MicAudioSourceChoice {
        return if (aecMode == MicCapture.AEC_MODE_HARDWARE_VOICE_COMM) {
            MicAudioSourceChoice(
                audioSource = MediaRecorder.AudioSource.VOICE_COMMUNICATION,
                useVoiceCommMode = true,
            )
        } else {
            val source = if (supportsUnprocessed) {
                MediaRecorder.AudioSource.UNPROCESSED
            } else {
                MediaRecorder.AudioSource.VOICE_RECOGNITION
            }
            MicAudioSourceChoice(
                audioSource = source,
                useVoiceCommMode = false,
            )
        }
    }
}

/** Kết quả chuyển trạng thái từ [MicStateMachine]. */
data class MicStateTransition(
    val changed: Boolean,
    val state: Int,
    val message: String,
)

/**
 * Máy trạng thái thuần Kotlin cho vòng đời micro (Off / Active / Muted / PausedByOs / Error).
 * Đồng bộ bằng `synchronized(this)` để an toàn giữa thread thu âm, AudioRecordingCallback và UI.
 */
class MicStateMachine {
    private var enabled = false
    private var muted = false
    private var pausedByOs = false
    private var state = MicCapture.STATE_OFF
    private var message = ""

    @Synchronized
    fun currentState(): Int = state

    @Synchronized
    fun currentMessage(): String = message

    @Synchronized
    fun isMuted(): Boolean = muted

    @Synchronized
    fun isPausedByOs(): Boolean = pausedByOs

    @Synchronized
    fun onStart(initialMuted: Boolean = muted): MicStateTransition {
        enabled = true
        muted = initialMuted
        pausedByOs = false
        val target = if (muted) MicCapture.STATE_MUTED else MicCapture.STATE_ACTIVE
        return apply(target, "")
    }

    @Synchronized
    fun onStop(reason: String = ""): MicStateTransition {
        enabled = false
        pausedByOs = false
        return apply(MicCapture.STATE_OFF, reason)
    }

    @Synchronized
    fun onSetMuted(isMuted: Boolean): MicStateTransition {
        muted = isMuted
        if (!enabled) {
            return MicStateTransition(changed = false, state = state, message = message)
        }
        if (pausedByOs) {
            // Đang bị OS tạm giữ micro: giữ nguyên PausedByOs, sẽ áp trạng thái mute khi khôi phục.
            return MicStateTransition(changed = false, state = state, message = message)
        }
        val target = if (muted) MicCapture.STATE_MUTED else MicCapture.STATE_ACTIVE
        return apply(target, "")
    }

    @Synchronized
    fun onOsPaused(reason: String): MicStateTransition {
        if (!enabled) {
            return MicStateTransition(changed = false, state = state, message = message)
        }
        pausedByOs = true
        return apply(MicCapture.STATE_PAUSED_BY_OS, reason)
    }

    @Synchronized
    fun onOsResumed(): MicStateTransition {
        if (!enabled) {
            pausedByOs = false
            return MicStateTransition(changed = false, state = state, message = message)
        }
        if (!pausedByOs && (state == MicCapture.STATE_ACTIVE || state == MicCapture.STATE_MUTED)) {
            return MicStateTransition(changed = false, state = state, message = message)
        }
        pausedByOs = false
        val target = if (muted) MicCapture.STATE_MUTED else MicCapture.STATE_ACTIVE
        return apply(target, "")
    }

    @Synchronized
    fun onError(reason: String): MicStateTransition {
        enabled = false
        pausedByOs = false
        return apply(MicCapture.STATE_ERROR, reason)
    }

    private fun apply(nextState: Int, nextMsg: String): MicStateTransition {
        val changed = (nextState != state) || (nextMsg != message)
        state = nextState
        message = nextMsg
        return MicStateTransition(changed = changed, state = state, message = message)
    }
}

/**
 * Thu âm độ trễ thấp 48 kHz mono PCM 16-bit theo từng khối 480 mẫu (10 ms) trên thread ưu tiên cao
 * (`THREAD_PRIORITY_URGENT_AUDIO`).
 *
 * - Bảo toàn `AudioManager.MODE_NORMAL` khi dùng Software AEC3 / Off (tránh Samsung hạ 4 loa AKG).
 * - Chỉ bật `MODE_IN_COMMUNICATION` khi người dùng chọn `HardwareVoiceComm (1)`, và luôn trả về
 *   `MODE_NORMAL` khi dừng.
 * - Phát hiện bị OS cướp mic / tắt quyền Privacy (`AudioRecordingCallback.isClientSilenced` trên API 29+
 *   hoặc lỗi đọc `ERROR_DEAD_OBJECT`/`ERROR_INVALID_OPERATION`), báo `MicState::PausedByOs (3)` và tự khôi phục.
 */
class MicCapture(
    context: Context,
    private val onPcmFrame: (ShortArray, Int) -> Unit,
    private val onStateChanged: (state: Int, message: String) -> Unit,
) {
    companion object {
        const val SAMPLE_RATE = 48_000
        const val FRAME_SAMPLES = 480 // 10 ms @ 48 kHz mono

        const val AEC_MODE_SOFTWARE_AEC3 = 0
        const val AEC_MODE_HARDWARE_VOICE_COMM = 1
        const val AEC_MODE_OFF = 2

        const val STATE_OFF = 0
        const val STATE_ACTIVE = 1
        const val STATE_MUTED = 2
        const val STATE_PAUSED_BY_OS = 3
        const val STATE_ERROR = 4

        const val INPUT_SPEAKER_PHONE = 0
        const val INPUT_HEADSET = 1

        private const val RECOVER_MIN_DELAY_MS = 400L
        private const val RECOVER_MAX_DELAY_MS = 2000L
    }

    private val appContext = context.applicationContext
    private val audioManager = appContext.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
    private val mainHandler = Handler(Looper.getMainLooper())
    private val stateMachine = MicStateMachine()

    private val running = AtomicBoolean(false)
    private val mutedFlag = AtomicBoolean(false)
    private val osSilencedFlag = AtomicBoolean(false)

    @Volatile private var currentAecMode = AEC_MODE_SOFTWARE_AEC3
    @Volatile private var activeAudioSessionId = AudioManager.AUDIO_SESSION_ID_GENERATE
    @Volatile private var modifiedAudioMode = false

    private val lifecycleLock = Any()
    private var captureThread: Thread? = null
    private var activeRecord: AudioRecord? = null
    private var recordingCallback: AudioManager.AudioRecordingCallback? = null

    val isRunning: Boolean get() = running.get()
    val isMuted: Boolean get() = mutedFlag.get()

    /** Khởi động thu âm theo [aecMode] và trạng thái [muted]. Trả false nếu thiếu quyền hoặc lỗi khởi tạo. */
    fun start(aecMode: Int, muted: Boolean): Boolean {
        synchronized(lifecycleLock) {
            if (ContextCompat.checkSelfPermission(appContext, Manifest.permission.RECORD_AUDIO) !=
                PackageManager.PERMISSION_GRANTED
            ) {
                emitTransition(stateMachine.onError("Chưa cấp quyền ghi âm (RECORD_AUDIO)"))
                return false
            }
            if (running.get()) {
                setMuted(muted)
                if (currentAecMode != aecMode) {
                    RvLog.i("mic: đổi aecMode $currentAecMode -> $aecMode, khởi động lại AudioRecord")
                    stopInternal(emitOff = false)
                } else {
                    return true
                }
            }
            currentAecMode = aecMode
            mutedFlag.set(muted)
            osSilencedFlag.set(false)

            val choice = resolveSourceChoice(aecMode)
            applyAudioModeForChoice(choice)

            val record = createAudioRecord(choice.audioSource)
            if (record == null) {
                restoreAudioModeIfNeeded()
                emitTransition(stateMachine.onError("Không khởi tạo được AudioRecord 48 kHz"))
                return false
            }

            activeRecord = record
            activeAudioSessionId = record.audioSessionId
            running.set(true)
            registerRecordingCallbackIfSupported()
            emitTransition(stateMachine.onStart(initialMuted = muted))

            RvLog.i(
                "mic: bắt đầu thu 48kHz mono (source=${choice.audioSource}, " +
                    "voiceCommMode=${choice.useVoiceCommMode}, aecMode=$aecMode, muted=$muted)",
            )
            val th = Thread({ captureLoop(record, choice.audioSource) }, "rv-mic-capture").also {
                it.isDaemon = true
                it.start()
            }
            captureThread = th
            return true
        }
    }

    /** Cập nhật chế độ AEC khi host đổi cấu hình trong phiên. */
    fun updateAecMode(aecMode: Int) {
        if (!running.get() || currentAecMode == aecMode) return
        val wasMuted = mutedFlag.get()
        start(aecMode, wasMuted)
    }

    /** Tắt/bật tiếng nhanh (không đóng AudioRecord để bật lại tức thì không khựng). */
    fun setMuted(muted: Boolean) {
        mutedFlag.set(muted)
        emitTransition(stateMachine.onSetMuted(muted))
    }

    /** Dừng thu âm, giải phóng AudioRecord và khôi phục `MODE_NORMAL` nếu từng bật `MODE_IN_COMMUNICATION`. */
    fun stop(reason: String = "") {
        synchronized(lifecycleLock) {
            stopInternal(emitOff = true, reason = reason)
        }
    }

    private fun stopInternal(emitOff: Boolean, reason: String = "") {
        val wasRunning = running.getAndSet(false)
        unregisterRecordingCallback()
        val rec = activeRecord
        activeRecord = null
        activeAudioSessionId = AudioManager.AUDIO_SESSION_ID_GENERATE
        // Đánh thức thread đang chặn trong AudioRecord.read()
        rec?.let { runCatching { it.stop() } }
        val th = captureThread
        captureThread = null
        if (th != null && th !== Thread.currentThread()) {
            th.interrupt()
            try { th.join(400) } catch (_: InterruptedException) {}
        }
        rec?.let { runCatching { it.release() } }
        osSilencedFlag.set(false)
        restoreAudioModeIfNeeded()
        if (emitOff) {
            emitTransition(stateMachine.onStop(reason))
        }
        if (wasRunning) {
            RvLog.i("mic: đã dừng thu${if (reason.isNotEmpty()) " ($reason)" else ""}")
        }
    }

    private fun resolveSourceChoice(aecMode: Int): MicAudioSourceChoice {
        val supportsUnprocessed = audioManager?.getProperty(
            AudioManager.PROPERTY_SUPPORT_AUDIO_SOURCE_UNPROCESSED,
        ).equals("true", ignoreCase = true)
        return MicAudioPolicy.selectSource(aecMode, supportsUnprocessed)
    }

    private fun applyAudioModeForChoice(choice: MicAudioSourceChoice) {
        val am = audioManager ?: return
        if (choice.useVoiceCommMode) {
            runCatching {
                am.mode = AudioManager.MODE_IN_COMMUNICATION
                modifiedAudioMode = true
            }.onFailure {
                RvLog.w("mic: không chuyển được sang MODE_IN_COMMUNICATION", it)
            }
        } else if (modifiedAudioMode) {
            restoreAudioModeIfNeeded()
        }
    }

    private fun restoreAudioModeIfNeeded() {
        if (!modifiedAudioMode) return
        modifiedAudioMode = false
        runCatching {
            audioManager?.mode = AudioManager.MODE_NORMAL
            RvLog.i("mic: đã khôi phục AudioManager.MODE_NORMAL")
        }.onFailure {
            RvLog.w("mic: lỗi khôi phục MODE_NORMAL", it)
        }
    }

    @SuppressLint("MissingPermission")
    private fun createAudioRecord(audioSource: Int): AudioRecord? {
        return try {
            val minBuf = AudioRecord.getMinBufferSize(
                SAMPLE_RATE,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT,
            )
            if (minBuf <= 0) {
                RvLog.w("mic: getMinBufferSize trả $minBuf")
                return null
            }
            val frameBytes = FRAME_SAMPLES * 2
            val bufBytes = maxOf(minBuf, frameBytes * 4)
            val format = AudioFormat.Builder()
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .setSampleRate(SAMPLE_RATE)
                .setChannelMask(AudioFormat.CHANNEL_IN_MONO)
                .build()
            val rec = AudioRecord.Builder()
                .setAudioSource(audioSource)
                .setAudioFormat(format)
                .setBufferSizeInBytes(bufBytes)
                .build()
            if (rec.state != AudioRecord.STATE_INITIALIZED) {
                RvLog.w("mic: AudioRecord chưa khởi tạo (state=${rec.state})")
                rec.release()
                null
            } else {
                rec
            }
        } catch (t: Throwable) {
            RvLog.w("mic: tạo AudioRecord lỗi", t)
            null
        }
    }

    private fun registerRecordingCallbackIfSupported() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return
        val am = audioManager ?: return
        unregisterRecordingCallback()
        val cb = object : AudioManager.AudioRecordingCallback() {
            override fun onRecordingConfigChanged(configs: List<AudioRecordingConfiguration>) {
                if (!running.get()) return
                val sessionId = activeAudioSessionId
                val mine = configs.firstOrNull { it.clientAudioSessionId == sessionId } ?: return
                val silenced = mine.isClientSilenced
                val prev = osSilencedFlag.getAndSet(silenced)
                if (silenced && !prev) {
                    RvLog.w("mic: hệ điều hành đang tắt tiếng/cướp quyền micro (isClientSilenced=true)")
                    emitTransition(stateMachine.onOsPaused("Micro bị hệ điều hành tạm dừng (cuộc gọi hoặc quyền riêng tư)"))
                } else if (!silenced && prev) {
                    RvLog.i("mic: hệ điều hành đã trả lại quyền micro (isClientSilenced=false)")
                    emitTransition(stateMachine.onOsResumed())
                }
            }
        }
        recordingCallback = cb
        runCatching { am.registerAudioRecordingCallback(cb, mainHandler) }
            .onFailure { RvLog.w("mic: không đăng ký được AudioRecordingCallback", it) }
    }

    private fun unregisterRecordingCallback() {
        val cb = recordingCallback ?: return
        recordingCallback = null
        runCatching { audioManager?.unregisterAudioRecordingCallback(cb) }
    }

    private fun captureLoop(initialRecord: AudioRecord, audioSource: Int) {
        try {
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
        } catch (_: Throwable) {}

        var record: AudioRecord? = initialRecord
        val frameBuf = ShortArray(FRAME_SAMPLES)
        var backoffMs = RECOVER_MIN_DELAY_MS

        try {
            record?.startRecording()
        } catch (t: Throwable) {
            RvLog.w("mic: startRecording lỗi", t)
            emitTransition(stateMachine.onOsPaused("Không thể bắt đầu thu âm, đang thử lại"))
            record?.let { runCatching { it.release() } }
            record = null
            activeRecord = null
        }

        while (running.get()) {
            val cur = record
            if (cur == null) {
                try {
                    Thread.sleep(backoffMs)
                } catch (_: InterruptedException) {
                    break
                }
                if (!running.get()) break
                backoffMs = (backoffMs * 2).coerceAtMost(RECOVER_MAX_DELAY_MS)
                val recreated = createAudioRecord(audioSource)
                if (recreated != null) {
                    try {
                        recreated.startRecording()
                        synchronized(lifecycleLock) {
                            if (!running.get()) {
                                runCatching { recreated.stop(); recreated.release() }
                                return
                            }
                            activeRecord = recreated
                            activeAudioSessionId = recreated.audioSessionId
                        }
                        record = recreated
                        backoffMs = RECOVER_MIN_DELAY_MS
                        osSilencedFlag.set(false)
                        RvLog.i("mic: đã tự khôi phục AudioRecord")
                        emitTransition(stateMachine.onOsResumed())
                    } catch (t: Throwable) {
                        RvLog.w("mic: khởi động lại AudioRecord lỗi", t)
                        runCatching { recreated.release() }
                    }
                }
                continue
            }

            var filled = 0
            var readFailed = false
            while (filled < FRAME_SAMPLES && running.get()) {
                val n = try {
                    cur.read(frameBuf, filled, FRAME_SAMPLES - filled, AudioRecord.READ_BLOCKING)
                } catch (t: Throwable) {
                    RvLog.w("mic: AudioRecord.read ném lỗi", t)
                    AudioRecord.ERROR_INVALID_OPERATION
                }
                if (n > 0) {
                    filled += n
                } else {
                    if (!running.get()) break
                    val errName = when (n) {
                        AudioRecord.ERROR_DEAD_OBJECT -> "ERROR_DEAD_OBJECT"
                        AudioRecord.ERROR_INVALID_OPERATION -> "ERROR_INVALID_OPERATION"
                        AudioRecord.ERROR_BAD_VALUE -> "ERROR_BAD_VALUE"
                        else -> "code=$n"
                    }
                    RvLog.w("mic: đọc AudioRecord lỗi ($errName) -> báo PausedByOs và tự khôi phục")
                    emitTransition(stateMachine.onOsPaused("Micro bị gián đoạn ($errName), đang tự khôi phục"))
                    runCatching { cur.stop() }
                    runCatching { cur.release() }
                    synchronized(lifecycleLock) {
                        if (activeRecord === cur) {
                            activeRecord = null
                            activeAudioSessionId = AudioManager.AUDIO_SESSION_ID_GENERATE
                        }
                    }
                    record = null
                    readFailed = true
                    break
                }
            }

            if (readFailed || !running.get()) continue
            if (filled == FRAME_SAMPLES && !mutedFlag.get() && !osSilencedFlag.get()) {
                onPcmFrame(frameBuf, FRAME_SAMPLES)
            }
        }
    }

    private fun emitTransition(t: MicStateTransition) {
        if (t.changed) {
            onStateChanged(t.state, t.message)
        }
    }
}
