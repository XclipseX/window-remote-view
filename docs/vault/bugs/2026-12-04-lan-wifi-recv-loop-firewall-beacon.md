---
type: bug
date: 2026-12-04
---
# Wi-Fi/LAN không chạy / hình vỡ khi mất gói (host + Android)

## Nguyên nhân gốc (đã xác minh bằng đọc code, chưa chạy trên máy thật)
1. `engine.rs open_lan`: `recv_from` lỗi -> `break`. Windows trả `WSAECONNRESET` (10054) ở lần nhận kế tiếp sau khi gửi tới cổng đã đóng (tablet đóng socket / app ra nền / retry cổng nguồn mới) -> thread nhận chết, beacon `abort`, slot LAN dựng lại sau 1 s: mỗi lần kết nối lại làm rớt kênh. Sửa: `SIO_UDP_CONNRESET=FALSE` + không bao giờ thoát vòng lặp vì lỗi.
2. `service.rs firewall_rule_active`: giá trị registry REG_SZ (UTF-16LE) đọc bằng `from_utf8_lossy` -> không bao giờ khớp -> `firewall_47800=false` và `netsh delete/add` mỗi 60 s. Sửa: giải mã UTF-16, khớp trường `|Name=..|`, hỏi `netsh show rule` trước khi coi là thiếu.
3. Beacon chỉ đi 1 card (broadcast/multicast theo metric thấp nhất) và Android lấy IP nguồn gói làm đích. Sửa: beacon theo card + IP list trong beacon + Android chọn IP cùng subnet.
4. Không timeout/chẩn đoán trên Android (vòng quay vô tận). Sửa: FAILED sau 10 s với lý do.
5. Mất 1 gói UDP = hỏng chuỗi P tới IDR kế (GOP vô hạn), không ai xin IDR, FEC bật sau >= 1 s, burst IDR không pacing, `healTick` bị chặn khi `waitingForKey`. Sửa: xin IDR theo mất khung có backoff, FEC sàn, pacer, AIMD, healTick xin lại IDR.

## Log cần tìm (host `%ProgramData%\RemoteView\logs`, service/worker)
- `LAN: SIO_UDP_CONNRESET disabled` (mỗi lần mở socket LAN), `LAN: socket buffers send=... recv=...`.
- `LAN: listening on 0.0.0.0:47800 ..., pairing mode: open (PIN-less, code 000000), host build <sha12>`; `both: LAN pairing mode = ...`.
- `LAN beacon: adapter <tên> <ip>/<prefix> -> <broadcast>` cho từng card (phải có card Wi-Fi); `LAN beacon: no usable IPv4 adapter`.
- `LAN: recv_from error ignored (...)` (chỉ cảnh báo, không còn `link lost (lan): udp receiver stopped`).
- `LAN: rx handshake msg1 from <ip:port>` khi tablet gửi; `both: client lan đã kết nối`.
- `LAN rate control: bitrate X% -> Y% (loss .. permille, rtt ..)`, `LAN feedback: loss ...` (khi có mất gói).
- Không còn `firewall: added rule ...` lặp mỗi phút; `preflight ... firewall_47800=true`.
- Lỗi bind 47800: GUI thẻ "Kết nối Wi-Fi / LAN" đỏ + `LAN: ... thử lại sau 5 s`.
Android (Nhật ký trong app): `quyền mạng (...)`, `LAN: gắn tiến trình vào mạng ...` / `mạng ... đã là mạng mặc định`, `lan discovery: host ... -> ip:47800 (beacon from ..., host ips [...], build ..., open_pairing=true)`, `chờ keyframe ...ms (lần xin lại #n) -> xin IDR`, `loss: sent RequestIdr #n`, `kết nối LAN ... thất bại: Không nhận phản hồi từ laptop sau 10 s ...`.

Liên quan: [[sessions/2026-12-04]], [[decisions/ADR-0008-usb-and-wifi-simultaneous]]
