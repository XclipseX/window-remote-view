package com.remoteview.client.input

/** Bàn phím hiện khi chạm ô nhập chữ trên Windows. */
enum class KeyboardMode {
    /** Bàn phím hệ thống Android (Samsung Keyboard...) + thanh phím đặc biệt phía trên. */
    SYSTEM_PLUS_BAR,
    /** Bàn phím RemoteView tự vẽ (QWERTY, F1-F12, mũi tên, modifier dính). */
    CUSTOM,
    /** Nhờ host mở bàn phím cảm ứng của Windows (TabTip/osk). */
    WINDOWS_OSK,
    /** Không tự bật (vẫn bật tay bằng nút Bàn phím). */
    OFF,
}

/** Trạng thái ô nhập chữ trên host (hình chữ nhật chuẩn hóa 0..65535 trên khung hình). */
data class TextFocusState(
    val active: Boolean = false,
    val x: Int = 0,
    val y: Int = 0,
    val w: Int = 0,
    val h: Int = 0,
    val password: Boolean = false,
) {
    companion object {
        /** Phân tích message của STATE_TEXT_FOCUS: "<active> <x> <y> <w> <h> <password>". */
        fun parse(message: String?): TextFocusState? {
            val p = message?.trim()?.split(' ')?.mapNotNull { it.toIntOrNull() } ?: return null
            if (p.size < 6) return null
            return TextFocusState(p[0] != 0, p[1], p[2], p[3], p[4], p[5] != 0)
        }
    }
}

/** Panel bàn phím trong app đang hiện. */
enum class KbPanel { NONE, SYSTEM, CUSTOM }
