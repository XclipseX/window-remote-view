---
type: bug
date: 2026-12-09
status: fixed
---
# USB AOA `18D1:2D01` (bật Gỡ lỗi USB) báo `read: Input/Output Error` / `Access denied`, GUI báo `driver_ok=true`, dự phòng ADB reverse không bắt tay

## Triệu chứng
- Trên cùng bản build (`07085a25d778`), ngày 08/12 khi tắt Gỡ lỗi USB (`18D1:2D00`) USB AOA chạy bình thường; sang ngày 09/12 khi bật Gỡ lỗi USB trên Galaxy Tab S10+ (`adb R52Y106D7TR` xuất hiện, thiết bị đổi sang `18D1:2D01` composite AOA + ADB):
  - Phía Android: `USB_ACCESSORY_ATTACHED` mở `fd=142` thành công, gửi 5 gói bắt tay (54 B) nhưng nhận 0 byte phản hồi (`ENODEV` sau đó).
  - Phía Windows (`remoteview-20261209-111709.log`): vừa mở `18D1:2D01 iface=0 ep_in=0x81 ep_out=0x01`, sau ~18 ms luồng đọc chết ngay với `read: Input/Output Error`, lặp lại 7–11 lần liên tiếp mỗi ~100 ms; ~1.5 s sau khi `adb` chiếm thiết bị thì chuyển sang `USB: AOA failed: usb: Access denied (insufficient permissions)` kéo dài.
  - Host chuyển sang `USB: trying adb reverse tcp:47810` và chặn 30 s, nhưng Android vẫn đứng trên `AccessoryLink` (vì accessory còn gắn) nên hai bên nói trên hai kênh khác nhau.
  - Wi-Fi/LAN vẫn hoạt động bình thường.

## Nguyên nhân gốc
1. **Báo giả `driver_ok=true` cho `18D1:2D01`**: `list_candidates_opts()` chỉ thử `d.open()` và `classify_open_error(Access)` trả `Some(true)`. Với thiết bị composite `18D1:2D01` (`MI_00` = AOA, `MI_01` = ADB), `MI_01` đã có driver WinUSB/ADB còn `MI_00` chưa gắn WinUSB. Trước khi `adb.exe` mở `MI_01`, `libusb` mở được qua `MI_01` nhưng `read_bulk(0x81)` lỗi `LIBUSB_ERROR_IO` tức thì; khi `adb.exe` chiếm `MI_01` thì `d.open()` lỗi `Access`. Vì `driver_ok` vẫn là `true`, `apps/win-ui::auto_driver()` không bao giờ gọi `wdi-simple --vid 0x18D1 --pid 0x2D01 --iid 0`.
2. **Vòng mở lại 100 ms vô ích**: `multi.rs` xem lỗi `read: Input/Output Error` 0 byte ngay sau khi mở giống như đổi vai trò sạc (`usb_lost_ms`), tạo vòng lặp mở/chết 11 lần trong 1.2 s.
3. **Dự phòng `adb reverse` lệch kênh giữa host và Android**: host đợi TCP 47810 trong 30 s, còn Android không tự chuyển từ `AccessoryLink` im lặng (0 byte) sang `AdbReverseLink` (và `otp_for("adb")` dùng `"000000"` khi mở, khác với `acc.serial` 8 chữ số).

## Bản sửa
- **`crates/usb-link/src/lib.rs`**: thêm `LinkError::is_driver_or_access_error()` (`Access | NotSupported`) + unit test.
- **`crates/host-win/src/engine.rs`**:
  - Thêm `usb_aoa_driver_broken: AtomicBool` và `usb_aoa_access_fails: AtomicU32` vào `Shared`.
  - Khi `open_usb_opts` gặp `Access`/`NotSupported` 2 lần liên tiếp lúc `!usb_link_open`, bật `usb_aoa_driver_broken` và ép `dev_refresh`.
  - Trong `list_devices`, nếu `usb_aoa_driver_broken` bật và không đang mở link, đổi `driver_ok = false` cho thiết bị `accessory` để GUI tự cài WinUSB cho `MI_00` (`--iid 0`); tự xóa cờ khi rút cáp, kết nối thành công hoặc bấm "Kết nối".
  - Giảm timeout `adb::connect` từ 30 s xuống 10 s để không treo luồng thử lại AOA sau khi cài driver.
- **`crates/host-win/src/engine/multi.rs`**: đếm chuỗi lỗi `read: Input/Output Error` 0 byte ngay sau khi mở AOA; từ lần thứ 3 dừng `usb_lost_ms` (giãn nhịp về 2 s) và bật `usb_aoa_driver_broken` để kích hoạt cài WinUSB `MI_00`.
- **`apps/android/.../SessionController.kt` & `MainActivity.kt`**:
  - Thêm bộ giám sát AOA im lặng (`aoaFallbackCheck`, 3.5 s đầu + tối đa 3 lần cách nhau 4 s): nếu `AccessoryLink` mở mà `bytesIn == 0` và `AdbReverseLink.probe()` thấy host đang lắng nghe trên `127.0.0.1:47810`, tự chuyển phiên sang `AdbReverseLink` với `otpOverride` hợp lệ (`settings.usbOtp` hoặc `"000000"`).
  - Trong `beginUsbRelink`, cho phép dự phòng `AdbReverseLink` sau 1 s nếu không thấy accessory.

## Đợt 2 (sau bản dựng `10ced7ee75ef`, log `RemoteView-logs-20261209-123054.zip`)

### Triệu chứng thực tế
- Trên host Windows (`remoteview-20261209-122844.log`): thiết bị cắm ở chế độ composite `Samsung 04e8:6864` (kèm `adb R52Y106D7TR`). Host gọi AOA gặp `Access denied` rồi chuyển ngay sang `USB: trying adb reverse tcp:47810` (chờ 10 giây mỗi chu kỳ).
- Trên Galaxy Tab S10+ (`android-sm-x826b-20261209-123050.log`, `0.1.125` commit `10ced7e`): `UsbManager.accessoryList` vẫn giữ một `UsbAccessory` treo (`RemoteView/RemoteViewHost`). `openAccessory` trả `OK`, nhưng chỉ sau **2–3 ms** thread ghi chết ngay với `write failed: ENODEV (No such device)`.
- Vì liên kết AOA chết sau 2 ms:
  1. Bộ đếm dự phòng AOA im lặng 3,5 giây không bao giờ kịp kích hoạt.
  2. `MainActivity.beginUsbRelink()` chạy mỗi 300 ms, thấy `acc != null` nên luôn chọn lại `AccessoryLink` (lặp 44 lần trong 15 giây) và không bao giờ chạm tới nhánh `AdbReverseLink`.
- Đồng thời phát hiện thêm **2 lỗi ẩn ở đường ADB reverse**:
  1. `AdbReverseLink.probe()` mở socket tới `127.0.0.1:47810` rồi đóng ngay lập tức — khiến `adb::listen_and_accept()` phía Windows `accept()` đúng socket thăm dò đã đóng và tắt `TcpListener`, làm phiên `AdbReverseLink` thật mở sau đó vài mili-giây bị từ chối/EOF.
  2. `MainActivity` truyền `settings.usbOtp` cũ (nếu từng nhập) thay vì `"000000"`, trong khi host ở chế độ mặc định PIN-less (`ctx.otp_for("adb") == "000000"`).

### Cách sửa đợt 2
1. **`AdbReverseLink.kt`**: thêm `AdbReverseLink(preconnected: Socket?)` và `AdbReverseLink.tryConnect(timeoutMs)` giữ nguyên socket vừa kết nối cho phiên thật, loại bỏ hoàn toàn lỗi cướp `accept()` từ `probe()`. Cập nhật `LinkSelector.kt`, `SessionController.kt`, `MainActivity.kt` dùng `tryConnect()`.
2. **`MainActivity.kt`**: khi `AccessoryLink` chết ngay ở 0 byte với `ENODEV` (hoặc 2 lần liên tiếp), bật cờ `aoaBroken = true` để `beginUsbRelink()` ưu tiên thử `AdbReverseLink.tryConnect()` **trước** `AccessoryLink` (chỉ thử lại AOA thưa mỗi ~2 giây), và mặc định dùng `LAN_OPEN_OTP` (`"000000"`) cho ADB reverse (chỉ dùng `explicitOtp` khi người dùng vừa nhập PIN từ hộp thoại `pinPrompt`).
3. **`crates/usb-link/src/adb.rs`**: trong `adb::connect()`, `TcpListener::bind(127.0.0.1:47810)` **trước** khi chạy `adb reverse` để cổng luôn sẵn sàng ngay thời điểm tunnel được mở.
