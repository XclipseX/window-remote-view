package com.remoteview.client.usb

import android.util.Log
import java.net.InetSocketAddress
import java.net.Socket

// UNBUILT: chưa biên dịch.

/**
 * Dự phòng: host chạy `adb reverse tcp:47810 tcp:47810`, điện thoại kết nối 127.0.0.1:47810.
 * Cùng khung u32 big-endian như AOA. Cần bật Gỡ lỗi USB.
 */
class AdbReverseLink(preconnected: Socket? = null) : FramedStreamLink("adb") {

    private val socketLock = Any()
    @Volatile private var socket: Socket? = preconnected?.also { configureSocket(it) }

    override fun start() {
        Thread({
            try {
                val s = synchronized(socketLock) {
                    if (isClosed) return@Thread
                    val existing = socket
                    if (existing != null) {
                        configureSocket(existing)
                        existing
                    } else {
                        Socket().also {
                            configureSocket(it)
                            socket = it
                        }
                    }
                }
                if (!s.isConnected) {
                    s.connect(InetSocketAddress(HOST, PORT), CONNECT_TIMEOUT_MS)
                }
                if (isClosed) {
                    closeResources()
                    return@Thread
                }
                runStreams(s.getInputStream(), s.getOutputStream())
            } catch (e: Exception) {
                if (!isClosed) {
                    Log.w(TAG, "kết nối ADB reverse lỗi: ${e.message}")
                    fail(e.message)
                } else {
                    closeResources()
                }
            }
        }, "rv-adb-open").also { it.isDaemon = true; it.start() }
    }

    override fun closeResources() {
        val toClose = synchronized(socketLock) {
            val s = socket
            socket = null
            s
        }
        try { toClose?.close() } catch (_: Exception) {}
    }

    companion object {
        private const val TAG = "RvAdb"
        const val HOST = "127.0.0.1"
        const val PORT = 47810
        private const val CONNECT_TIMEOUT_MS = 500
        private const val RCV_BUF_BYTES = 256 * 1024
        private const val SND_BUF_BYTES = 128 * 1024

        private fun configureSocket(s: Socket) {
            runCatching { s.tcpNoDelay = true }
            runCatching { s.keepAlive = true }
            runCatching { s.receiveBufferSize = RCV_BUF_BYTES }
            runCatching { s.sendBufferSize = SND_BUF_BYTES }
        }

        /**
         * Kết nối trực tiếp tới 127.0.0.1:47810 và giữ nguyên socket đó cho [AdbReverseLink].
         * Không mở rồi đóng socket thăm dò riêng vì `adb::connect` phía host chỉ `accept()` một lần
         * rồi đóng listener — socket thăm dò đóng sớm sẽ cướp mất lượt `accept()` của phiên thật.
         */
        fun tryConnect(timeoutMs: Int = CONNECT_TIMEOUT_MS): AdbReverseLink? {
            val s = Socket()
            return try {
                configureSocket(s)
                s.connect(InetSocketAddress(HOST, PORT), timeoutMs)
                AdbReverseLink(s)
            } catch (_: Exception) {
                runCatching { s.close() }
                null
            }
        }

        /** Thăm dò nhanh (chỉ giữ để tương thích; ưu tiên [tryConnect] để không cướp lượt accept của host). */
        fun probe(timeoutMs: Int = 300): Boolean = try {
            Socket().use {
                configureSocket(it)
                it.connect(InetSocketAddress(HOST, PORT), timeoutMs)
                true
            }
        } catch (_: Exception) {
            false
        }
    }
}
