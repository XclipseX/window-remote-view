# Không gõ được phím từ Tab/phone sang laptop (2026-11-30)

Log: RemoteView-logs-20261130-183321 (GUI 724ad48, worker dịch vụ SYSTEM, link=usb, Galaxy Tab S10+, phiên 18:31:34).

## Quan sát từ log
- Chế độ: dịch vụ SYSTEM (worker session 3, desktop=Default), USB, `engine.rs` đơn client (không phải `--both`; GUI báo "dịch vụ là bản cũ", chạy bỏ cờ).
- Đường nhận phím trong host (`engine.rs` + `multi.rs`) đều đẩy `InputEvent::Key/Text` vào `inj.inject`: không thiếu route.
- Ngay khi kết nối: `input: touch: InjectSyntheticPointerInput failed (Access is denied)` rồi `input: windows api: SendInput injected 0/1|0/2` lặp lại, xen kẽ "hoạt động trở lại" => `SendInput` bị từ chối (luồng input lệch desktop), chỉ thành công ngay sau `force_poll`. Cơ chế re-attach giới hạn 2 s cho MỌI sự kiện nên key-down/key-up bị rơi trong 2 s; key-up rơi => Ctrl/Alt/Win/Shift dính trên host, mọi chữ gõ sau đó thành phím tắt ("không gõ được").
- Từ 18:31:34 `desktop: SetThreadDesktop(Default) failed: 0x800700AA` (ERROR_BUSY) mỗi ~300 ms: luồng `textfocus` (commit 395562e) khởi tạo COM STA (tạo cửa sổ ẩn) rồi mới gọi `SetThreadDesktop` => không bao giờ attach được; gate cảnh báo dùng chung nên spam. Không chặn phím trực tiếp nhưng làm nhiễu log và UIA đọc nhầm desktop.
- Không có dòng log nào cho phím (không có "input: key"), nên không phân biệt được "phím không tới" với "tới nhưng inject lỗi".

## Sửa
- `input_win.rs`: theo dõi phím đang giữ (`held_keys`); `release_all` nhả hết (kể cả khi đổi desktop/ngắt kết nối/pause) => không còn modifier dính. Log giới hạn 2 s: `input: key: scancode 0x.. down|up: <lỗi> (os: ...)` và `input: key: text (N chars): ...`.
- `engine.rs`/`engine/multi.rs`: với Key/Text re-attach desktop sau lỗi cách nhau 250 ms (touch vẫn 2 s) và thử lại ngay.
- `textfocus.rs`: attach desktop TRƯỚC khi CoInitializeEx, bỏ follower sau COM (hết spam 0x800700AA).
- Chưa xác nhận được trên máy thật; nếu vẫn lỗi, xem dòng `input: key:` trong log mới (lỗi OS cụ thể) và nghi ngờ phía Android (IME/focus của SurfaceView sau 395562e: SpecialKeysBar/CustomKeyboard, imePadding).
