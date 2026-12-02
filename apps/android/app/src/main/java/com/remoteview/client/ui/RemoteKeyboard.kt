package com.remoteview.client.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.waitForUpOrCancellation
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import android.view.KeyEvent
import com.remoteview.client.input.KeyboardBridge
import com.remoteview.client.input.Mod
import com.remoteview.client.input.ModLevel
import com.remoteview.client.input.ScanCode
import com.remoteview.client.input.ScanCodeMap
import com.remoteview.client.input.StickyModifiers
import kotlinx.coroutines.withTimeoutOrNull

// UNBUILT: chưa biên dịch.

private val KbBg = Color(0xF01C1B1F)
private val KeyBg = Color(0xFF3A3A40)
private val KeyActive = Color(0xFF5B8DEF)
private val KeyLocked = Color(0xFFE0A030)
private const val REPEAT_DELAY_MS = 400L
private const val REPEAT_INTERVAL_MS = 40L

private fun sc(keyCode: Int): ScanCode = ScanCodeMap.fromAndroidKeyCode(keyCode)!!

/**
 * Phím thường: gửi key-down khi chạm, key-up khi nhả; giữ lâu thì lặp ([repeat]) như phím vật lý.
 * Dùng cho tổ hợp phím và game.
 */
@Composable
private fun KbKey(
    label: String,
    modifier: Modifier,
    repeat: Boolean = false,
    onDown: () -> Unit,
    onUp: () -> Unit,
) {
    val down by rememberUpdatedState(onDown)
    val up by rememberUpdatedState(onUp)
    var pressed by remember { mutableStateOf(false) }
    DisposableEffect(Unit) {
        onDispose {
            if (pressed) {
                pressed = false
                up()
            }
        }
    }
    Box(
        modifier = modifier
            .padding(2.dp)
            .height(44.dp)
            .clip(RoundedCornerShape(6.dp))
            .background(if (pressed) KeyActive else KeyBg)
            .pointerInput(repeat) {
                awaitEachGesture {
                    awaitFirstDown(requireUnconsumed = false)
                    pressed = true
                    down()
                    if (repeat) {
                        var released = false
                        withTimeoutOrNull(REPEAT_DELAY_MS) { waitForUpOrCancellation(); released = true }
                        while (!released) {
                            down() // lặp key-down như auto-repeat của bàn phím
                            withTimeoutOrNull(REPEAT_INTERVAL_MS) { waitForUpOrCancellation(); released = true }
                        }
                    } else {
                        waitForUpOrCancellation()
                    }
                    pressed = false
                    up()
                }
            },
        contentAlignment = Alignment.Center,
    ) {
        Text(label, color = Color.White, fontSize = 14.sp, fontWeight = FontWeight.Medium, maxLines = 1)
    }
}

/** Phím bổ trợ dính: chạm = một lần, chạm đúp / nhấn giữ = khóa, chạm lại = nhả. */
@Composable
private fun ModKey(label: String, m: Mod, mods: StickyModifiers, modifier: Modifier) {
    val st by mods.state.collectAsState()
    val bg = when (st[m]) {
        ModLevel.ONESHOT -> KeyActive
        ModLevel.LOCKED -> KeyLocked
        else -> KeyBg
    }
    val shown = if (st[m] == ModLevel.LOCKED) "$label 🔒" else label
    Box(
        modifier = modifier
            .padding(2.dp)
            .height(44.dp)
            .clip(RoundedCornerShape(6.dp))
            .background(bg)
            .pointerInput(m) {
                detectTapGestures(onTap = { mods.tap(m) }, onLongPress = { mods.lock(m) })
            },
        contentAlignment = Alignment.Center,
    ) {
        Text(shown, color = Color.White, fontSize = 13.sp, fontWeight = FontWeight.Bold, maxLines = 1)
    }
}

private class KeyDef(val label: String, val sc: ScanCode, val shift: Boolean = false)

private fun send(kb: KeyboardBridge, mods: StickyModifiers, k: KeyDef, down: Boolean) {
    val needShift = k.shift && !mods.shiftActive()
    if (down) {
        if (needShift) kb.sink.send(com.remoteview.client.input.RemoteInput.Key(ScanCodeMap.L_SHIFT.code, false, true))
        kb.sink.send(com.remoteview.client.input.RemoteInput.Key(k.sc.code, k.sc.extended, true))
    } else {
        kb.sink.send(com.remoteview.client.input.RemoteInput.Key(k.sc.code, k.sc.extended, false))
        if (needShift) kb.sink.send(com.remoteview.client.input.RemoteInput.Key(ScanCodeMap.L_SHIFT.code, false, false))
        mods.onKeySent()
    }
}

@Composable
private fun RowScope.Key(
    k: KeyDef,
    kb: KeyboardBridge,
    mods: StickyModifiers,
    weight: Float = 1f,
    repeat: Boolean = false,
    label: String = k.label,
) {
    KbKey(label, Modifier.weight(weight), repeat, { send(kb, mods, k, true) }, { send(kb, mods, k, false) })
}

@Composable
private fun fixedKey(k: KeyDef, kb: KeyboardBridge, mods: StickyModifiers, width: Dp, repeat: Boolean = false) {
    KbKey(k.label, Modifier.width(width), repeat, { send(kb, mods, k, true) }, { send(kb, mods, k, false) })
}

private val SPECIAL_KEYS: List<KeyDef> = listOf(
    KeyDef("Esc", ScanCodeMap.ESC),
    KeyDef("Tab", ScanCodeMap.TAB),
)
private val NAV_KEYS: List<KeyDef> = listOf(
    KeyDef("←", sc(KeyEvent.KEYCODE_DPAD_LEFT)),
    KeyDef("↑", sc(KeyEvent.KEYCODE_DPAD_UP)),
    KeyDef("↓", sc(KeyEvent.KEYCODE_DPAD_DOWN)),
    KeyDef("→", sc(KeyEvent.KEYCODE_DPAD_RIGHT)),
    KeyDef("Del", ScanCodeMap.DELETE),
    KeyDef("Home", sc(KeyEvent.KEYCODE_MOVE_HOME)),
    KeyDef("End", sc(KeyEvent.KEYCODE_MOVE_END)),
    KeyDef("PgUp", sc(KeyEvent.KEYCODE_PAGE_UP)),
    KeyDef("PgDn", sc(KeyEvent.KEYCODE_PAGE_DOWN)),
)
private val F_KEYS: List<KeyDef> = (0 until 12).map { KeyDef("F${it + 1}", sc(KeyEvent.KEYCODE_F1 + it)) }

/** Thanh phím đặc biệt mảnh đặt trên bàn phím hệ thống: Esc, Tab, Ctrl, Alt, Shift, Win, mũi tên, Del, Home/End, F1-F12. */
@Composable
fun SpecialKeysBar(keyboard: KeyboardBridge, mods: StickyModifiers, modifier: Modifier = Modifier) {
    Row(
        modifier = modifier
            .fillMaxWidth()
            .background(KbBg)
            .horizontalScroll(rememberScrollState())
            .padding(horizontal = 4.dp, vertical = 2.dp),
        horizontalArrangement = Arrangement.spacedBy(0.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        val w = 52.dp
        SPECIAL_KEYS.forEach { fixedKey(it, keyboard, mods, w) }
        ModKey("Ctrl", Mod.CTRL, mods, Modifier.width(w + 6.dp))
        ModKey("Alt", Mod.ALT, mods, Modifier.width(w + 6.dp))
        ModKey("Shift", Mod.SHIFT, mods, Modifier.width(w + 14.dp))
        ModKey("Win", Mod.WIN, mods, Modifier.width(w + 6.dp))
        NAV_KEYS.forEach { fixedKey(it, keyboard, mods, w, repeat = true) }
        F_KEYS.forEach { fixedKey(it, keyboard, mods, w) }
    }
}

private val ROW_NUM = listOf(
    KeyEvent.KEYCODE_GRAVE to "`", KeyEvent.KEYCODE_1 to "1", KeyEvent.KEYCODE_2 to "2", KeyEvent.KEYCODE_3 to "3",
    KeyEvent.KEYCODE_4 to "4", KeyEvent.KEYCODE_5 to "5", KeyEvent.KEYCODE_6 to "6", KeyEvent.KEYCODE_7 to "7",
    KeyEvent.KEYCODE_8 to "8", KeyEvent.KEYCODE_9 to "9", KeyEvent.KEYCODE_0 to "0", KeyEvent.KEYCODE_MINUS to "-",
    KeyEvent.KEYCODE_EQUALS to "=",
)
private val SYM_SHIFTED = listOf("~", "!", "@", "#", "$", "%", "^", "&", "*", "(", ")", "_", "+")
private val ROW_Q = "QWERTYUIOP".map { KeyEvent.KEYCODE_A + (it - 'A') to it.toString() } +
    listOf(KeyEvent.KEYCODE_LEFT_BRACKET to "[", KeyEvent.KEYCODE_RIGHT_BRACKET to "]", KeyEvent.KEYCODE_BACKSLASH to "\\")
private val ROW_A = "ASDFGHJKL".map { KeyEvent.KEYCODE_A + (it - 'A') to it.toString() } +
    listOf(KeyEvent.KEYCODE_SEMICOLON to ";", KeyEvent.KEYCODE_APOSTROPHE to "'")
private val ROW_Z = "ZXCVBNM".map { KeyEvent.KEYCODE_A + (it - 'A') to it.toString() } +
    listOf(KeyEvent.KEYCODE_COMMA to ",", KeyEvent.KEYCODE_PERIOD to ".", KeyEvent.KEYCODE_SLASH to "/")
/** Lớp ?123: ký tự cần Shift trên phím gốc (label, keyCode, cần Shift). */
private val SYM_ROW_Q = listOf(
    Triple("{", KeyEvent.KEYCODE_LEFT_BRACKET, true), Triple("}", KeyEvent.KEYCODE_RIGHT_BRACKET, true),
    Triple("|", KeyEvent.KEYCODE_BACKSLASH, true), Triple(":", KeyEvent.KEYCODE_SEMICOLON, true),
    Triple("\"", KeyEvent.KEYCODE_APOSTROPHE, true), Triple("<", KeyEvent.KEYCODE_COMMA, true),
    Triple(">", KeyEvent.KEYCODE_PERIOD, true), Triple("?", KeyEvent.KEYCODE_SLASH, true),
)

/**
 * Bàn phím RemoteView đầy đủ: hàng F1-F12, hàng số, QWERTY, modifier dính, lớp ký tự đặc biệt (?123),
 * mũi tên, Home/End/PgUp/PgDn. Gửi phím bằng scancode qua cùng đường input với phím vật lý.
 */
@Composable
fun CustomKeyboard(keyboard: KeyboardBridge, mods: StickyModifiers, modifier: Modifier = Modifier) {
    var symbols by remember { mutableStateOf(false) }
    val st by mods.state.collectAsState()
    val shifted = st[Mod.SHIFT] != ModLevel.OFF
    fun letter(code: Int, label: String): Pair<KeyDef, String> {
        val shown = if (label.length == 1 && label[0].isLetter() && !shifted) label.lowercase() else label
        return KeyDef(label, sc(code)) to shown
    }
    Column(modifier.fillMaxWidth().background(KbBg).padding(horizontal = 4.dp, vertical = 4.dp)) {
        // F1..F12 + Esc (cuộn ngang)
        Row(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState())) {
            fixedKey(SPECIAL_KEYS[0], keyboard, mods, 52.dp)
            F_KEYS.forEach { fixedKey(it, keyboard, mods, 52.dp) }
            fixedKey(NAV_KEYS[4], keyboard, mods, 52.dp, repeat = true) // Del
            fixedKey(NAV_KEYS[5], keyboard, mods, 56.dp) // Home
            fixedKey(NAV_KEYS[6], keyboard, mods, 56.dp) // End
            fixedKey(NAV_KEYS[7], keyboard, mods, 56.dp, repeat = true) // PgUp
            fixedKey(NAV_KEYS[8], keyboard, mods, 56.dp, repeat = true) // PgDn
        }
        Row(Modifier.fillMaxWidth()) {
            ROW_NUM.forEachIndexed { i, (code, l) ->
                val shiftedLabel = SYM_SHIFTED[i]
                Key(KeyDef(l, sc(code)), keyboard, mods, label = if (shifted) shiftedLabel else l)
            }
            Key(KeyDef("⌫", ScanCodeMap.BACKSPACE), keyboard, mods, weight = 1.6f, repeat = true)
        }
        if (!symbols) {
            Row(Modifier.fillMaxWidth()) {
                Key(KeyDef("Tab", ScanCodeMap.TAB), keyboard, mods, weight = 1.4f)
                ROW_Q.forEach { (c, l) -> val (k, s) = letter(c, l); Key(k, keyboard, mods, label = s) }
            }
            Row(Modifier.fillMaxWidth()) {
                ModKey("Ctrl", Mod.CTRL, mods, Modifier.weight(1.5f))
                ROW_A.forEach { (c, l) -> val (k, s) = letter(c, l); Key(k, keyboard, mods, label = s) }
                Key(KeyDef("Enter", ScanCodeMap.ENTER), keyboard, mods, weight = 1.9f)
            }
            Row(Modifier.fillMaxWidth()) {
                ModKey("Shift", Mod.SHIFT, mods, Modifier.weight(2f))
                ROW_Z.forEach { (c, l) -> val (k, s) = letter(c, l); Key(k, keyboard, mods, label = s) }
                ModKey("Shift", Mod.SHIFT, mods, Modifier.weight(2f))
            }
        } else {
            Row(Modifier.fillMaxWidth()) {
                SYM_ROW_Q.forEach { (l, c, sh) -> Key(KeyDef(l, sc(c), shift = sh), keyboard, mods) }
            }
            Row(Modifier.fillMaxWidth()) {
                Key(KeyDef("Home", sc(KeyEvent.KEYCODE_MOVE_HOME)), keyboard, mods)
                Key(KeyDef("End", sc(KeyEvent.KEYCODE_MOVE_END)), keyboard, mods)
                Key(KeyDef("PgUp", sc(KeyEvent.KEYCODE_PAGE_UP)), keyboard, mods, repeat = true)
                Key(KeyDef("PgDn", sc(KeyEvent.KEYCODE_PAGE_DOWN)), keyboard, mods, repeat = true)
                Key(KeyDef("Ins", sc(KeyEvent.KEYCODE_INSERT)), keyboard, mods)
                Key(KeyDef("PrtSc", ScanCodeMap.PRTSC), keyboard, mods)
                Key(KeyDef("Esc", ScanCodeMap.ESC), keyboard, mods)
            }
        }
        Row(Modifier.fillMaxWidth()) {
            ModKey("Win", Mod.WIN, mods, Modifier.weight(1.2f))
            ModKey("Alt", Mod.ALT, mods, Modifier.weight(1.2f))
            KbKey(if (symbols) "ABC" else "?123", Modifier.weight(1.4f), false, { symbols = !symbols }, {})
            Key(KeyDef("Space", ScanCodeMap.fromAndroidKeyCode(KeyEvent.KEYCODE_SPACE)!!), keyboard, mods, weight = 4f, repeat = true)
            Key(NAV_KEYS[0], keyboard, mods, repeat = true)
            Key(NAV_KEYS[1], keyboard, mods, repeat = true)
            Key(NAV_KEYS[2], keyboard, mods, repeat = true)
            Key(NAV_KEYS[3], keyboard, mods, repeat = true)
        }
    }
}
