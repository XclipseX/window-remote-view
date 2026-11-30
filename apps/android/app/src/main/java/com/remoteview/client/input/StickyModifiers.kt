package com.remoteview.client.input

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow

/** Phím bổ trợ của bàn phím RemoteView. */
enum class Mod(val sc: ScanCode) {
    CTRL(ScanCodeMap.L_CTRL),
    ALT(ScanCodeMap.L_ALT),
    SHIFT(ScanCodeMap.L_SHIFT),
    WIN(ScanCodeMap.WIN),
}

/** TẮT / MỘT LẦN (áp cho phím kế tiếp) / KHÓA (giữ tới khi chạm lại). */
enum class ModLevel { OFF, ONESHOT, LOCKED }

/**
 * Máy trạng thái modifier "dính":
 *  - chạm 1 lần = ONESHOT (gửi key-down ngay, nhả sau phím thường kế tiếp [onKeySent]);
 *  - chạm lần 2 trong [DOUBLE_TAP_MS] hoặc nhấn giữ ([lock]) = LOCKED (giữ tới khi chạm lại);
 *  - chạm khi đang ONESHOT (quá hạn) hoặc LOCKED = nhả.
 * [send] nhận (phím, down). Không phụ thuộc Android để unit-test trực tiếp.
 */
class StickyModifiers(
    private val clock: () -> Long = { System.nanoTime() / 1_000_000 },
    private val send: (ScanCode, Boolean) -> Unit,
) {
    private val levels = HashMap<Mod, ModLevel>().also { m -> Mod.values().forEach { m[it] = ModLevel.OFF } }
    private val lastTapMs = HashMap<Mod, Long>()

    private val _state = MutableStateFlow(snapshot())
    val state: StateFlow<Map<Mod, ModLevel>> = _state

    private fun snapshot(): Map<Mod, ModLevel> = HashMap(levels)

    @Synchronized fun level(m: Mod): ModLevel = levels.getValue(m)

    /** true nếu Ctrl/Alt/Win đang giữ (Shift một mình chỉ đổi hoa/thường, không phải phím tắt). */
    @Synchronized fun chordActive(): Boolean =
        levels.getValue(Mod.CTRL) != ModLevel.OFF || levels.getValue(Mod.ALT) != ModLevel.OFF ||
            levels.getValue(Mod.WIN) != ModLevel.OFF

    @Synchronized fun shiftActive(): Boolean = levels.getValue(Mod.SHIFT) != ModLevel.OFF

    @Synchronized fun tap(m: Mod) {
        val now = clock()
        when (levels.getValue(m)) {
            ModLevel.OFF -> { set(m, ModLevel.ONESHOT); send(m.sc, true); lastTapMs[m] = now }
            ModLevel.ONESHOT ->
                if (now - (lastTapMs[m] ?: 0L) <= DOUBLE_TAP_MS) set(m, ModLevel.LOCKED) else release(m)
            ModLevel.LOCKED -> release(m)
        }
        _state.value = snapshot()
    }

    /** Nhấn giữ: khóa (gửi key-down nếu chưa giữ). */
    @Synchronized fun lock(m: Mod) {
        if (levels.getValue(m) == ModLevel.OFF) send(m.sc, true)
        set(m, ModLevel.LOCKED)
        _state.value = snapshot()
    }

    /** Gọi sau mỗi phím thường đã gửi: nhả mọi modifier ONESHOT. */
    @Synchronized fun onKeySent() {
        var changed = false
        for (m in Mod.values()) if (levels.getValue(m) == ModLevel.ONESHOT) { release(m); changed = true }
        if (changed) _state.value = snapshot()
    }

    @Synchronized fun releaseAll() {
        for (m in Mod.values()) if (levels.getValue(m) != ModLevel.OFF) release(m)
        _state.value = snapshot()
    }

    private fun set(m: Mod, l: ModLevel) { levels[m] = l }

    private fun release(m: Mod) {
        if (levels.getValue(m) != ModLevel.OFF) send(m.sc, false)
        levels[m] = ModLevel.OFF
    }

    companion object {
        const val DOUBLE_TAP_MS = 400L
    }
}
