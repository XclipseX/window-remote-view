---
tags: [bug, host-win, android, keyboard]
date: 2026-11-30
---
# Cắm bàn phím rời vào laptop nhưng bàn phím ảo vẫn bật trên tablet

- Log 20261130-184527: mọi tiến trình (GUI, rv-host, service worker) đều là commit `30de4c3` / `724ad48`, TRƯỚC commit `6c16727` (thêm op `0x14 ExternalKeyboard`). Không có dòng "input: bàn phím rời" nào -> nguyên nhân chính là **lệch phiên bản**: dịch vụ/host chưa chứa tính năng (cần cập nhật GUI + dịch vụ lên bản mới rồi kết nối lại).
- Phụ: phân loại tên quá hẹp và không có log tên thiết bị nên không thể chẩn đoán. Sửa `textfocus.rs`: liệt kê mọi thiết bị bàn phím (tên + `RIDI_DEVICEINFO` keys/subtype/mode), log một lần khi khởi động và khi tập thiết bị đổi (`input: bàn phím phát hiện N thiết bị: [...]`), nhận thêm `USB#VID_`, `{00001812` (HOGP), `HID#{0000`, bất kỳ `VID_`+`PID_`; loại thiết bị có `dwNumberOfKeysTotal` 1..29 (consumer-control/touchpad).
- Android: bong bóng bàn phím nổi + mặc định không tự bật khi focus ô nhập chữ ([[sessions/2026-11-30]]).
- TODO: xác nhận trên máy thật bằng log mới.
