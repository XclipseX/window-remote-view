---
type: bug
date: 2026-12-06
status: fixed-pending-ci-verify
---
# Không gõ được mật khẩu trên màn hình đăng nhập Windows (Winlogon) qua LAN

## Triệu chứng & Bằng chứng log (`RemoteView-logs-20261206-231638.zip`)
Khi khóa máy (`Default -> Winlogon`) và kết nối qua LAN, bấm phím/gõ mật khẩu từ bàn phím trên Tab S10+ không nhập được ký tự nào vào ô mật khẩu của `LogonUI`, và sau một lúc (hết thời gian chờ không có input hợp lệ của Windows) màn hình tự trượt về đồng hồ khóa; chỉ khi cắm bàn phím vật lý vào laptop mới gõ được.

Log thực tế (`remoteview-20261206-230937.log`, commit `6f8ef2cad19b`, Win 11 26200) ghi rõ:
- `desktop: Default -> Winlogon (monitor)`
- `input: key: scancode 0x02 down: windows api: SendInput injected 0/1 (os: Access is denied. (os error 5))` (và tương tự với `0x06`, `0x25`, `0x0e`, `0x04`, `0x1c`, tổng cộng gần 300 cảnh báo lặp lại cho tới khi mở khóa quay về `Default`).

## Nguyên nhân gốc
1. **Thiếu tiến trình phụ trên `winsta0\winlogon` (`crates/host-win/src/input_win.rs`):** `--host-worker` chạy dưới `LocalSystem` khởi tạo với `lpDesktop = winsta0\default` và `TokenUIAccess = 1`. Trên Windows 11 24H2/25H2 (build 26200), `SendInput` từ `--host-worker` bị từ chối với `os error 5 (Access is denied)` trên cả `Default` lẫn `Winlogon`. Code cũ chỉ có nhánh fallback `--input-helper` cho `Default` (`on_default == true`), còn trên `Winlogon` thì bỏ mặc nên mọi phím đều bị chặn.
2. **Tạo synthetic pointer device trước khi kiểm tra desktop (`input_win.rs:1322`):** `RawInjector::new` gọi `CreateSyntheticPointerDevice` ngay cả khi đang ở `Winlogon` rồi mới hủy, dễ làm ghim thread vào desktop.
3. **`Text` gửi Unicode (`KEYEVENTF_UNICODE`) trên secure desktop:** `LogonUI` có thể bỏ qua `VK_PACKET`; `inject_text` chưa hỗ trợ đủ tổ hợp Shift/Ctrl/Alt (AltGr) và chưa log rõ khi chuyển `text->scancode` trên `Winlogon`.
4. **Spawn `TabTip.exe` / `osk.exe` dưới `LocalSystem` trên secure desktop (`crates/host-win/src/textfocus.rs:516`):** `set_windows_keyboard` không kiểm tra `desktop_locked()`, có thể mở/tắt OSK sai desktop hoặc chiếm focus của `LogonUI`.

## Sửa đổi
- **`crates/host-win/src/input_win.rs`:**
  - Thêm `InputHelperClient::spawn_winlogon(display)` khởi chạy `--input-helper` trực tiếp trên `winsta0\winlogon` với token `LocalSystem` cùng phiên console (`TokenSessionId = session`, `TokenUIAccess = 0`), tự kích hoạt ngay khi `SendInput` bị `Access is denied` trên `Winlogon` (không làm rớt video, tự dọn sạch bằng `KILL_ON_JOB_CLOSE` khi chuyển về `Default`).
  - Truyền `create_pointer = on_default` vào `RawInjector::new` để không bao giờ gọi `CreateSyntheticPointerDevice` trên `Winlogon`; `run_input_helper()` cũng tự nhận diện `desktop_locked()` để giữ tương thích ngược 100% không cần cờ CLI mới.
  - Bật log chuyển desktop cho luồng `rv-input` (`DesktopFollower::new("input", ..., true)`).
  - Nâng cấp `inject_text` hỗ trợ chuyển sang `KEYEVENTF_SCANCODE` kèm Shift/Ctrl/AltGr và ghi log `input: desktop=Winlogon, text->scancode N chars` (không ghi nội dung mật khẩu).
- **`crates/host-win/src/textfocus.rs`:** Chặn `set_windows_keyboard` khi `session_state::desktop_locked() == true` và ghi log `keyboard: skip TabTip/OSK on secure desktop`.

## Chủ kiểm tra
1. Khóa máy (`Win+L`) khi kết nối qua LAN (và USB) → nhấn Enter từ Tab → gõ mật khẩu bằng bàn phím Android (Samsung Keyboard + bàn phím custom, thử cả `rawTyping` bật/tắt) → Enter → mở khóa vào Windows.
2. Xác nhận log có `input: winlogon helper active` / `text->scancode` (nếu gõ dạng Text) và `keyboard: skip TabTip/OSK on secure desktop` (nếu thử bật bàn phím Windows ở màn hình khóa), không treo và sau khi vào Windows gõ phím + cảm ứng hoạt động bình thường.
