---
type: decision
id: ADR-0008
date: 2026-11-30
status: accepted
tags: [host-win, usb, lan, fan-out, multi-client]
---
# ADR-0008: Phát đồng thời USB và Wi-Fi/LAN (`--both`, fan-out)

## Bối cảnh
Chủ dự án muốn một bản host phục vụ cả cáp USB (AOA) lẫn Wi-Fi/LAN (UDP 47800 + beacon) cùng lúc, thay vì chọn một đường (Auto/Usb/Lan/Adb). Trước đây `run_session` chỉ giữ MỘT `HostSession` trên MỘT `Transport`.

## Quyết định (đã triển khai: fan-out thật, không phải "ai bắt tay trước giữ phiên")
Chế độ mới `Mode::Both` (`--both`, hoặc `--usb --lan` cùng lúc) là mặc định của GUI và dịch vụ. Code ở `crates/host-win/src/engine/multi.rs`; các chế độ đơn (`--usb/--lan/--adb`/auto) vẫn dùng `run_session` y như cũ (đường lùi an toàn).
- **Một pipeline** capture + encode + audio + cursor (không đổi). Luồng session chính giữ tối đa 2 `Client` (slot USB, slot LAN), mỗi client có `HostSession` riêng (khóa Noise, OTP riêng: token USB / PIN LAN, FEC: LAN có parity, USB `set_loss(0)`). Mỗi vòng lặp: đọc/ bắt tay/ input cho cả hai, rồi đọc `vrx/arx/curx` MỘT lần và gửi cho mọi client đã `Established` (không paused).
- **Slot LAN luôn tồn tại**: socket + beacon luôn mở; khi client Wi-Fi rời, tạo session mới (nhận PIN mới). **Slot USB** do `usb_opener_thread` điền (mở AOA chặn vài giây nên không được chạy trên luồng session). USB đứt chỉ giải phóng slot USB (re-probe 200 ms trong 15 s đầu rồi theo `usb_present`, vô hạn), client Wi-Fi không bị ảnh hưởng.
- **Client mới vào**: ép IDR; mỗi client bỏ khung delta cho tới khi gặp khung key đầu tiên (`need_key`).
- **Thiết lập chung** (`sync_shared`): `quality` = thấp nhất trong các client (bitrate thấp hơn); HEVC chỉ khi mọi client giải mã được; kích thước/độ phân giải theo client chính (USB ưu tiên, sau đó LAN); fps = min `max_fps`; `ready` = có ít nhất một client; `paused` = mọi client đều paused.
- **Input** từ bất kỳ client nào đều được inject vào cùng injector. Màn hình ảo (SudoVDA) chỉ dựng lại (`adopt_client_mode`, khởi động lại worker) cho client đầu tiên; client Wi-Fi một mình không đổi kích thước khi đang cắm thiết bị USB.
- **Giao thức điều khiển** chỉ thêm (additive): `status.clients[]`, thiết bị `kind:"lan"` trong `devices`, cờ `--both`; xem `CONTROL_PROTOCOL.md`.

## Phương án đã cân nhắc
- "Ai bắt tay xong trước giữ phiên, đường kia chờ": ít xâm lấn hơn nhưng vẫn cần hai `HostSession` chạy song song trong lúc bắt tay và OTP khác nhau cho USB/LAN, nên không đơn giản hơn nhiều; và người dùng vẫn không dùng được hai thiết bị cùng lúc. Bỏ.
- Gộp hai transport vào một `HostSession`: không được vì PSK ràng buộc OTP khác nhau.
- Viết lại `run_session` để mọi chế độ đi qua `multi.rs`: gọn hơn nhưng rủi ro hồi quy cho đường USB đã chạy tốt (chưa build/test được). Để dành cho lần dọn dẹp sau.

## Rủi ro
- Chưa biên dịch / chưa chạy thử (quy định chủ dự án): cần build thật trước khi phát hành.
- Một luồng session phục vụ cả hai: nếu ghi USB bị nghẽn, client Wi-Fi cũng khựng (và ngược lại ở mức nhỏ).
- Client thứ hai dùng cùng độ phân giải với client chính (thiết bị phụ tự letterbox); thiết bị phụ giải mã yếu có thể quá tải; khi cả hai cùng mở, `quality` thấp hơn áp cho cả hai.
- Touch của hai client trộn vào một injector (contact id có thể đè nhau nếu hai người cùng chạm).
- Client Wi-Fi đang stream, USB cắm vào với độ phân giải khác: không đổi màn hình ảo (tránh ngắt Wi-Fi), chỉ nhớ kích thước cho lần khởi động sau.
- Nhật ký `link-stats` của chế độ both chỉ ghi ở mức debug (file log).
