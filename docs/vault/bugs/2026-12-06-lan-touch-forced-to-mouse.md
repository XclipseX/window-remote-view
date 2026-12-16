---
type: bug
date: 2026-12-06
status: fixed-pending-ci-verify
---
# Qua LAN, cảm ứng luôn thành chuột (trackpad/mouse), không đổi được sang chạm trực tiếp

## Triệu chứng
Khi kết nối qua LAN/Wi-Fi (UDP 47800), chạm lên màn hình Tab S10+ luôn chỉ điều khiển con trỏ chuột (kiểu trackpad/mouse), không gửi cảm ứng đa điểm trực tiếp (`WM_POINTER` / `PT_TOUCH`) như khi cắm cáp USB. Đổi tùy chọn "Chế độ trackpad" trong cài đặt app không chuyển sang cảm ứng thật.

## Nguyên nhân gốc
- `apps/android/.../session/SessionController.kt:75`:
  `private val directTouch = if (usbDisplay && settings.touchMode == TouchMode.DIRECT) DirectTouchMapper(sink) else null`
- Khi kết nối qua LAN, `usbDisplay == false` nên `directTouch` luôn là `null`. Mọi thao tác chạm rơi sang `TouchGestureMapper`, vốn chỉ gửi `MouseAbs` + `MouseButton` ngay cả ở `TouchMode.DIRECT`.

## Sửa đổi
- Gỡ điều kiện `usbDisplay &&` trong `SessionController.kt:75`: tạo `DirectTouchMapper(sink)` cho cả USB và LAN whenever `settings.touchMode == TouchMode.DIRECT`; khi người dùng bật chế độ Trackpad (`TouchMode.TRACKPAD`), `directTouch` là `null` và chuyển về `TouchGestureMapper`.
- Kiểm tra ánh xạ tọa độ: `SessionScreen.kt:153` bọc `RemoteSurfaceView` trong `Box(Modifier.align(Alignment.Center).aspectRatio(aspect))` nên kích thước View luôn khớp đúng vùng nội dung video (không dính viền đen letterbox); Android `View.dispatchTouchEvent` tự áp phép biến đổi ngược `scaleX/scaleY/translationX/translationY` khi zoom/pan; phía host `input_win.rs` ánh xạ `0..65535` vào `display: Rect` vật lý với Per-Monitor DPI V2 (`awareness=2`).
- Giữ nguyên heartbeat giữ tay 16 ms (`HelperMsg::Heartbeat`), fallback chuột phải khi không có synthetic device, S Pen (`StylusMapper`) và đa điểm 10 ngón.

## Chủ kiểm tra
1. Kết nối qua LAN ở chế độ chạm trực tiếp: chạm đúng vị trí, kéo, cuộn 2 ngón, nhấn giữ ra menu chuột phải, đa điểm.
2. Bật tùy chọn "Chế độ trackpad" → chuyển sang điều khiển con trỏ chuột; tắt lại → trở về cảm ứng trực tiếp.
