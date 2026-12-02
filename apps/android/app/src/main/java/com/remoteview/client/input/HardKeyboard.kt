package com.remoteview.client.input

import android.content.Context
import android.content.res.Configuration
import android.hardware.input.InputManager
import android.view.InputDevice

/**
 * Phát hiện bàn phím vật lý (Book Cover Keyboard, Bluetooth/USB-C) gắn vào thiết bị Android để không
 * tự bật bàn phím ảo. Cập nhật qua [InputManager.InputDeviceListener] khi cắm/rút.
 */
class HardKeyboardWatcher(private val context: Context, private val onChange: (Boolean) -> Unit) :
    InputManager.InputDeviceListener {

    private val im = context.getSystemService(Context.INPUT_SERVICE) as? InputManager
    @Volatile var present: Boolean = false
        private set

    fun start() {
        present = detect(context)
        im?.registerInputDeviceListener(this, null)
    }

    fun stop() {
        im?.unregisterInputDeviceListener(this)
    }

    /** Gọi từ onConfigurationChanged nếu Activity tự xử lý (keyboard/hardKeyboardHidden). */
    fun refresh() = update()

    private fun update() {
        val now = detect(context)
        if (now != present) {
            present = now
            onChange(now)
        }
    }

    override fun onInputDeviceAdded(deviceId: Int) = update()
    override fun onInputDeviceRemoved(deviceId: Int) = update()
    override fun onInputDeviceChanged(deviceId: Int) = update()

    companion object {
        fun detect(context: Context): Boolean {
            val cfg = context.resources.configuration
            if (cfg.keyboard == Configuration.KEYBOARD_QWERTY &&
                cfg.hardKeyboardHidden == Configuration.HARDKEYBOARDHIDDEN_NO
            ) return true
            return InputDevice.getDeviceIds().any { id ->
                val d = InputDevice.getDevice(id) ?: return@any false
                !d.isVirtual && d.isEnabled &&
                    (d.sources and InputDevice.SOURCE_KEYBOARD) == InputDevice.SOURCE_KEYBOARD &&
                    d.keyboardType == InputDevice.KEYBOARD_TYPE_ALPHABETIC
            }
        }
    }
}
