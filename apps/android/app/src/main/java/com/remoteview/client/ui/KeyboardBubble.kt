package com.remoteview.client.ui

import android.content.Context
import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.State
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlin.math.roundToInt

// UNBUILT: chưa biên dịch.

private const val PREFS = "kb_bubble"

private fun loadPos(ctx: Context): Pair<Float, Float> = runCatching {
    val p = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
    p.getFloat("fx", 0.94f) to p.getFloat("fy", 0.80f)
}.getOrDefault(0.94f to 0.80f)

private fun savePos(ctx: Context, fx: Float, fy: Float) {
    runCatching { ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().putFloat("fx", fx).putFloat("fy", fy).apply() }
}

/**
 * Bong bóng bàn phím nổi: nhỏ, bán trong suốt, kéo được, nhớ vị trí (tỉ lệ so với màn hình).
 * Chạm = mở/thu gọn bàn phím. Chỉ chiếm đúng vùng của nó nên không chặn chạm chỗ khác.
 * [pulse] (ô nhập chữ đang focus trên host) làm bong bóng nhấp nháy/sáng lên để người dùng chạm vào.
 */
@Composable
fun KeyboardBubble(
    expanded: Boolean,
    pulse: Boolean,
    rootW: Int,
    rootH: Int,
    onToggle: () -> Unit,
) {
    val ctx = LocalContext.current
    val sizeDp = 48.dp
    val sizePx = with(LocalDensity.current) { sizeDp.toPx() }
    val initPos = remember { loadPos(ctx) }
    var fx by remember { mutableFloatStateOf(initPos.first) }
    var fy by remember { mutableFloatStateOf(initPos.second) }
    if (rootW <= 0 || rootH <= 0) return

    val maxX = (rootW - sizePx).coerceAtLeast(0f)
    val maxY = (rootH - sizePx).coerceAtLeast(0f)
    val x = (fx * rootW).coerceIn(0f, maxX)
    val y = (fy * rootH).coerceIn(0f, maxY)

    val hot = pulse && !expanded
    // Transition vô hạn CHỈ tồn tại khi đang nhấp nháy (hot); ẩn/không hot thì không đánh thức main thread mỗi vsync.
    // Giá trị được đọc trong graphicsLayer {} (pha vẽ) nên mỗi khung không gây recomposition/relayout.
    val pulseK: State<Float>? = if (hot) {
        rememberInfiniteTransition(label = "kbPulse")
            .animateFloat(0f, 1f, infiniteRepeatable(tween(650), RepeatMode.Reverse), label = "k")
    } else null
    val restAlpha = if (expanded) 0.6f else 0.45f
    val fill = if (hot) Color(0xFFFFB74D) else Color(0xFF263238)

    Box(
        Modifier
            .offset { IntOffset(x.roundToInt(), y.roundToInt()) }
            .size(sizeDp)
            .graphicsLayer {
                val k = pulseK?.value
                if (k != null) {
                    val sc = 1f + 0.18f * k
                    scaleX = sc
                    scaleY = sc
                    alpha = 0.75f + 0.25f * k
                } else {
                    scaleX = 1f
                    scaleY = 1f
                    alpha = restAlpha
                }
            }
            .background(fill, CircleShape)
            .border(1.dp, Color(0x66FFFFFF), CircleShape)
            .pointerInput(rootW, rootH) {
                detectTapGestures(onTap = { onToggle() })
            }
            .pointerInput(rootW, rootH) {
                detectDragGestures(
                    onDragEnd = { savePos(ctx, fx, fy) },
                    onDragCancel = { savePos(ctx, fx, fy) },
                ) { change, drag ->
                    change.consume()
                    fx = ((fx * rootW + drag.x).coerceIn(0f, maxX)) / rootW
                    fy = ((fy * rootH + drag.y).coerceIn(0f, maxY)) / rootH
                }
            },
        contentAlignment = Alignment.Center,
    ) {
        Text(if (expanded) "▾" else "⌨", color = Color.White, fontSize = 22.sp)
    }
}
