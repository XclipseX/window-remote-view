package com.remoteview.client.audio

import android.content.Context
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Handler
import android.os.Looper
import com.remoteview.client.RvLog
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Phân loại tuyến âm thanh thuần Kotlin (dễ kiểm thử unit test trên JVM).
 * Khi người dùng cắm tai nghe (dây / USB-C / Bluetooth / BLE), loa ngoài không phát tiếng nên
 * có thể bypass Software AEC3 để tăng độ trong và giảm độ trễ.
 */
object AudioRouteClassifier {
    // Hằng số từ AudioDeviceInfo (API 31+ dùng hằng số trực tiếp để tránh lỗi biên dịch/runtime trên API thấp).
    private const val TYPE_BLE_HEADSET_COMPAT = 26

    fun isHeadsetDeviceType(deviceType: Int): Boolean = when (deviceType) {
        AudioDeviceInfo.TYPE_WIRED_HEADSET,
        AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
        AudioDeviceInfo.TYPE_BLUETOOTH_SCO,
        AudioDeviceInfo.TYPE_BLUETOOTH_A2DP,
        AudioDeviceInfo.TYPE_USB_HEADSET,
        AudioDeviceInfo.TYPE_USB_DEVICE,
        AudioDeviceInfo.TYPE_HEARING_AID,
        TYPE_BLE_HEADSET_COMPAT,
        -> true
        else -> false
    }

    fun hasHeadset(deviceTypes: Iterable<Int>): Boolean = deviceTypes.any { isHeadsetDeviceType(it) }

    fun inputKindForRoute(isHeadset: Boolean): Int =
        if (isHeadset) MicCapture.INPUT_HEADSET else MicCapture.INPUT_SPEAKER_PHONE
}

/**
 * Theo dõi cắm/rút tai nghe USB-C, dây 3.5mm và Bluetooth bằng [AudioDeviceCallback] (API 23+).
 * Báo [onRouteChanged] mỗi khi trạng thái `isHeadset` thay đổi để lõi Rust tự động bypass AEC3.
 */
class AudioRouteMonitor(
    context: Context,
    private val onRouteChanged: (isHeadset: Boolean) -> Unit,
) {
    private val audioManager = context.applicationContext.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
    private val mainHandler = Handler(Looper.getMainLooper())
    private val started = AtomicBoolean(false)
    @Volatile private var headsetActive = false

    val isHeadset: Boolean get() = headsetActive
    val inputKind: Int get() = AudioRouteClassifier.inputKindForRoute(headsetActive)

    private val callback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>?) {
            refresh(notifyIfUnchanged = false)
        }

        override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>?) {
            refresh(notifyIfUnchanged = false)
        }
    }

    fun start(): Boolean {
        if (!started.compareAndSet(false, true)) return headsetActive
        refresh(notifyIfUnchanged = true)
        runCatching {
            audioManager?.registerAudioDeviceCallback(callback, mainHandler)
        }.onFailure {
            RvLog.w("mic-route: không đăng ký được AudioDeviceCallback", it)
        }
        return headsetActive
    }

    fun stop() {
        if (!started.compareAndSet(true, false)) return
        runCatching {
            audioManager?.unregisterAudioDeviceCallback(callback)
        }.onFailure {
            RvLog.w("mic-route: lỗi hủy AudioDeviceCallback", it)
        }
    }

    private fun refresh(notifyIfUnchanged: Boolean) {
        val devices = runCatching {
            audioManager?.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
        }.getOrNull()
        val nowHeadset = devices != null && AudioRouteClassifier.hasHeadset(devices.map { it.type })
        val changed = nowHeadset != headsetActive
        headsetActive = nowHeadset
        if (changed || notifyIfUnchanged) {
            RvLog.i("mic-route: isHeadset=$nowHeadset")
            onRouteChanged(nowHeadset)
        }
    }
}
