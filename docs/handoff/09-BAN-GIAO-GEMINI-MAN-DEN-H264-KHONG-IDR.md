# Bàn giao cho Gemini: màn đen, H.264 thay vì HEVC, stream đổi 60↔120 liên tục, không có IDR

> Repo `XclipseX/window-remote-view`, nhánh `claude/urgent-virtual-display`. Bối cảnh chung: `docs/handoff/06-...md`.
> **Làm trên HEAD mới nhất của nhánh**, không dùng zip cũ. Giao tiếp với chủ máy bằng tiếng Việt.

## File gốc đính kèm (trong repo)

- `docs/handoff/09-attachments/tab-log-20261211-2021.txt`: log Android của chủ máy. Dòng "decoder caps" dài, lặp lại được rút gọn; ngoài ra giữ nguyên.
- Ảnh chụp Tab trong `docs/handoff/09-attachments/`:
  - `734a5d21-image.jpg`, `dca0278c-image.jpg`: màn đen, chỉ có con trỏ chuột, bubble bàn phím và nút bút.
  - `347bcf40-image.jpg`: debug overlay qua ADB. `decoder c2.mtk.avc.decoder.lowlatency`, `frame nhận/giải mã 486/0`, `0.2 Mbps`, `lỗi cuối: đầu kia đã đóng`, "Đã kết nối, đang chờ hình…", "Đang nối lại…".
  - `8ac68385-image.jpg`: debug overlay. `c2.mtk.hevc.decoder.lowlatency`, `frame nhận/giải mã 2128/0`, `4.5 Mbps`, cùng trạng thái chờ hình. Lần này là HEVC nhưng **vẫn giải mã 0 khung**.
- **Chưa có log laptop.** Hãy xin chủ máy log trong `%ProgramData%\RemoteView\` và `%LOCALAPPDATA%\RemoteView\` trước khi kết luận.

## Triệu chứng

Qua cả USB (AOA rồi chuyển ADB reverse) lẫn LAN: Tab chỉ hiện màn đen và con trỏ. Bộ đếm cho thấy **nhận hàng nghìn khung nhưng giải mã 0**.

## Dữ kiện từ log Tab

1. **Codec bất thường:** host thông báo `h264 2800x1752@60 40926kbps`. Trước đây luôn là HEVC (AMF `amf-hevc-hw`).
   - Có lần (ảnh `8ac68385`) là HEVC nhưng vẫn 0 khung giải mã.
   - Khả năng: AMF HEVC lỗi nên host dự phòng sang encoder khác (MF H.264). Cần log host để xác nhận.
2. **Stream bị cấu hình lại liên tục:** `native state=10/11` đổi 60 → 120 → 60 fps trong khoảng 1–3 giây, và decoder bị tạo lại mỗi lần.
3. **Không có IDR:**
   - `chờ keyframe … xin IDR` lặp 5 lần;
   - `backlog 16 khung không có IDR -> bỏ hết` lặp khoảng mỗi 1,6 s trong hơn 50 s;
   - `framesSubmitted=45 in=0 out=0 dropped=41`.

   Host nhận yêu cầu IDR nhưng không phát ra khung IDR thật, hoặc có phát nhưng gắn cờ sai.
4. **Khung lạ 1278x800:** sau khi flush, decoder báo output `1278x800` trong khi cấu hình là 2800x1752. Có lúc host gửi khung ở độ phân giải khác, nhiều khả năng từ đường dự phòng encoder hoặc từ một encoder bị dựng lại.
5. **USB:** AOA mở được nhưng không nhận byte nào, nên app chuyển sang ADB reverse. Ở lần thứ hai, ADB liên tục bị "đầu kia đã đóng" trước khi bắt tay xong. Đây là mảng của 2 commit USB ngày 9/12 (`10ced7e`, `8e901cf`) và có thể là lỗi riêng.

## Lịch sử commit liên quan (nghi phạm)

- `baa2b26` (Gemini, 5 cải tiến) và `07085a2` (sửa toast). **Claude đã revert cả hai** ở `e49b0dc` và `0c5d439`, vì nghi đường gửi khung trực tiếp từ `rv-amf-drain` và thay đổi `ready_since`/đổi encoder khi đổi desktop gây ra mục 1–4.
  - Revert chưa được kiểm chứng trên máy thật.
  - Nếu sau revert vẫn lỗi thì nguyên nhân nằm chỗ khác.
- `10ced7e`, `8e901cf` (USB AOA/ADB fallback, ThermalGovernor.kt, LanNet, UpdateChecker): vẫn còn trong nhánh.
  - Lưu ý `ThermalGovernor.kt` đã bị xoá có chủ đích ở `91255bb`, nay được thêm lại. Kiểm tra xem nó có đang thay đổi fps/chất lượng gây ra mục 2 không.
- Bản ổn định gần nhất mà chủ máy xác nhận chạy được: `0386d05` (gộp USB/LAN), trước khi có `baa2b26`.

## Việc cần làm

1. Đọc log host và tìm các dòng:
   - `encoder` / `amf:` / `mf-` / `video:` / `resilience` để biết vì sao chọn H.264, và AMF có lỗi không;
   - `client Hello` / `max …@…` / `RcFps` / `settings:` / `idle` để biết vì sao stream đổi 60 ↔ 120 liên tục (sàn idle fps, `RcFpsAdapter`, ThermalGovernor phía Tab gửi giới hạn fps, hay rebuild encoder);
   - `RequestIdr` / `idr` / `key mismatch` để biết vì sao IDR không tới.
2. Sửa tận gốc:
   - đảm bảo AMF HEVC được dùng;
   - không rebuild hoặc đổi fps liên tục;
   - mọi yêu cầu IDR đều sinh khung IDR thật, cờ key lấy từ NAL;
   - khung đầu tiên sau mỗi lần cấu hình lại luôn là IDR.
3. USB: kiểm tra vì sao AOA không nhận byte nào và vì sao ADB reverse bị đóng trước bắt tay. Xem `crates/usb-link`, `engine.rs::open_usb_opts`, `engine/multi.rs`, và phía Android `AdbReverseLink.kt`, `SessionController.kt` (`aoaFallbackCheck`).
4. Nếu muốn đưa lại các cải tiến của `baa2b26`, làm **từng phần một** kèm bench để biết phần nào gây lỗi. Phần gửi khung trực tiếp từ luồng drain phải giữ thứ tự, `await_key` và việc ép IDR.
5. Kiểm tra trước khi giao:
   - `cargo test --workspace`;
   - `cargo check --target x86_64-pc-windows-gnu --workspace --all-targets`;
   - Kotlin phải biên dịch được. Lần trước CI lỗi `Unresolved reference 'ctx'` ở `SessionScreen.kt`.
6. Ghi `docs/vault/bugs/` kèm nguyên nhân gốc và cập nhật `docs/vault/sessions/`.

## Ràng buộc

- Không đổi profile/preset/usage AMF (SPEED, ULTRA_LOW_LATENCY). Không giảm chất lượng hoặc độ phân giải.
- Bảo mật LAN giữ đơn giản.
- Service SYSTEM tự cập nhật và tương thích ngược.
- Ưu tiên độ trễ thấp và ổn định.
