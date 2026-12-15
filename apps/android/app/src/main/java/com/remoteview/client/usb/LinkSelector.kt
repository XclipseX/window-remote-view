package com.remoteview.client.usb

import android.content.Context
import android.hardware.usb.UsbAccessory
import com.remoteview.client.net.UsbTetherDetector

// UNBUILT: chưa biên dịch.

/** Đường kết nối được chọn. */
sealed interface Route {
    /** Liên kết datagram qua USB (AOA hoặc ADB reverse); dữ liệu đi qua NativeBridge. */
    data class Usb(val link: DatagramLink) : Route
    /** USB tethering / LAN: [target] = địa chỉ host (do lõi Rust tìm trong subnet tether). */
    data class Tether(val localAddress: String) : Route
    /** Còn lại: ID/địa chỉ do người dùng nhập, đi qua server/LAN. */
    data object Server : Route
}

/**
 * Thứ tự ưu tiên: USB accessory (đã cắm) -> ADB reverse -> USB tether/LAN -> server.
 * [select] có thể thăm dò socket nên phải gọi ở thread nền.
 */
object LinkSelector {
    private val QUICK_FAIL_DELAYS_MS = longArrayOf(300L, 500L, 800L, 1200L, 1500L)

    /**
     * Tính độ trễ nối lại USB/ADB thuần Kotlin/JVM:
     * - Lần rớt đầu (0 lỗi liên tiếp ở 0 byte): 300 ms để nối lại ngay khi cáp rung nhẹ.
     * - Khi socket ADB/AOA liên tiếp đóng ngay ở 0 byte ("đầu kia đã đóng"): tăng dần 500 -> 800 -> 1200 -> 1500 ms
     *   để tránh dội socket bán mở liên tục làm nghẽn `adb::connect` phía host.
     */
    fun relinkBackoffMs(consecutiveQuickFailures: Int, attempt: Int, preferAdb: Boolean): Long {
        val failIdx = consecutiveQuickFailures.coerceIn(0, QUICK_FAIL_DELAYS_MS.lastIndex)
        val base = QUICK_FAIL_DELAYS_MS[failIdx]
        if (attempt <= 0) return base
        val pollFloor = if (preferAdb) 500L else 400L
        return maxOf(base, pollFloor)
    }

    fun select(
        context: Context,
        tether: UsbTetherDetector = UsbTetherDetector(),
        preferredAccessory: UsbAccessory? = null,
    ): Route {
        val acc = preferredAccessory ?: AccessoryLink.findAccessory(context)
        if (acc != null) return Route.Usb(AccessoryLink(context, acc))
        AdbReverseLink.tryConnect()?.let { return Route.Usb(it) }
        tether.detect()?.let { return Route.Tether(it.localAddress) }
        return Route.Server
    }
}
