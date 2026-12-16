---
type: decision
id: ADR-0009
date: 2026-11-30
status: accepted
tags: [host-win, android, keyboard, uia, proto]
---
# ADR-0009: Tự bật bàn phím trên Android khi chạm ô nhập chữ trên Windows

## Bối cảnh
Điều khiển laptop bằng cảm ứng từ điện thoại/tablet, chạm vào ô nhập chữ Windows thì chưa có bàn phím nào tự hiện; người dùng phải bấm nút bàn phím thủ công.

## Quyết định
- **Host** (`crates/host-win/src/textfocus.rs`): luồng riêng, COM STA, `IUIAutomation::GetFocusedElement` poll 150 ms (Edit, Document có ValuePattern ghi được, ComboBox sửa được, `IsPassword`); nếu UIA lỗi (SYSTEM trên Winlogon) dùng caret `GetGUIThreadInfo` + `ClientToScreen`. Máy trạng thái `TextFocusTracker` (thuần, có unit test): chỉ gửi khi đổi, debounce tắt 250 ms, epsilon rect 400/65535, gửi lại khi client mới (`reset` lúc `ready=false`). Chạy ké kênh `CursorUpdate` (biến thể `TextFocus`) nên cả `run_session` lẫn `multi.rs` (fan-out) đều chuyển được mà không thêm kênh.
- **Giao thức**: op `0x12 TextInputFocus` (host->client), `0x13 ShowWindowsKeyboard` (client->host). Android nhận qua `STATE_TEXT_FOCUS` (không thêm callback JNI), gửi `nativeShowWindowsKeyboard`.
- **Android**: `KeyboardMode` {SYSTEM_PLUS_BAR (mặc định), CUSTOM, WINDOWS_OSK, OFF} + `autoKeyboard`. `SessionController.onTextFocus` -> `showKeyboard/hideKeyboard` (chỉ tự ẩn nếu do host tự bật). SYSTEM: IME + `SpecialKeysBar`; CUSTOM: `CustomKeyboard` Compose gửi scancode; WINDOWS_OSK: host mở TabTip. `StickyModifiers`: chạm = một lần, chạm đúp/nhấn giữ = khóa; phím giữ = down khi chạm, lặp, up khi nhả. Khung video tịnh tiến (graphicsLayer) để rect ô nhập nằm trên bàn phím.

## Phương án đã cân nhắc
- `AddFocusChangedEventHandler`: cần cài đặt COM callback bằng `#[implement]`, không thể kiểm chứng biên dịch lúc này; poll `GetFocusedElement` đơn giản, đủ nhanh (150 ms). Có thể đổi sau.
- Thêm callback JNI riêng: bỏ, dùng state code + chuỗi để giữ ABI Kotlin cũ.

## Rủi ro
- Chưa biên dịch/chạy thử (quy định chủ dự án): API `windows` 0.62 (UIA) và Compose chỉ kiểm bằng đọc nguồn.
- UIA trên Winlogon/UAC (secure desktop) có thể không trả lời; caret thường không có -> không tự bật ở ô mật khẩu khóa màn hình (vẫn bật tay được).
- TabTip/osk do host mở trên desktop của tiến trình host; nếu host chạy SYSTEM (dịch vụ) cửa sổ có thể không hiện trên phiên người dùng/màn hình được capture.
- Trình duyệt/Electron chỉ lộ UIA sau khi bật accessibility; một số ô tùy biến không báo Edit.
- Pan video dùng ime inset + chiều cao thanh phím; trên Android < 11 với adjustResize có thể bù hai lần.
