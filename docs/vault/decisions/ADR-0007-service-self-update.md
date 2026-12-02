---
type: decision
id: ADR-0007
date: 2026-11-30
status: accepted
tags: [windows-service, security, self-update, sudovda, uac]
---
# ADR-0007: Dịch vụ `RemoteViewSvc` tự cài lại driver và tự cập nhật (không UAC mỗi lần)

## Bối cảnh
Chủ dự án muốn mỗi lần mở RemoteView driver màn hình ảo (SudoVDA) được cài lại để khớp thiết bị hiện tại, và dịch vụ màn hình khóa tự cập nhật như TeamViewer, mà không hiện UAC mỗi lần. Trước đó binPath của dịch vụ trỏ vào RemoteView.exe trong thư mục người dùng: người dùng thường ghi đè được file đó thì chạy mã SYSTEM (leo quyền).

## Quyết định
1. **Lần đầu cần UAC một lần** (`--install-all`): tạo dịch vụ cần quyền admin, kể cả TeamViewer cũng vậy khi cài. UAC chép exe vào `%ProgramFiles%\RemoteView\RemoteViewSvc.exe` (ACL mặc định: người dùng thường không ghi được) và trỏ binPath vào đó. Dịch vụ cũ trỏ vào thư mục người dùng bị phát hiện (`service_needs_repoint`) và chuyển một lần.
2. **Sau đó mọi việc quyền cao do dịch vụ (LocalSystem) làm**:
   - Khi GUI attach, nó gửi qua pipe dòng `{"op":"reinstall_driver","build":"<commit sha>"}` (dòng `op`, dịch vụ giữ lại, không chuyển cho worker). Dịch vụ dừng worker, giải nén driver **nhúng trong chính exe của nó** vào `%ProgramFiles%\RemoteView\sudovda` (không dùng file GUI/người dùng đưa; chọn Program Files thay vì ProgramData vì ACL mặc định đã chặn người dùng ghi, khỏi tự đặt ACL), gỡ monitor sót, `sudovda::install`, rồi để supervisor dựng lại worker; màn hình ảo tạo lại theo Hello của thiết bị.
   - **Tự cập nhật**: nếu `build` của GUI khác bản dịch vụ, dịch vụ tự tải `RemoteView.exe` từ release `latest-build` của GitHub, đối chiếu SHA-256 với release body/digest **và** `SHA256SUMS.txt`, yêu cầu release mới nhất đúng là bản GUI đã báo, kiểm tra MZ + kích thước, ghi `RemoteViewSvc.new.exe` rồi đổi tên thay file cũ, sau đó `exit(1)` để failure action của SCM khởi động lại bản mới.
   - Kiểm tra định kỳ mỗi 6 giờ (lần đầu sau 2 phút), chỉ áp dụng khi không có GUI đang attach; chấp nhận bản latest-build (không cần GUI).
3. GUI chỉ dùng UAC khi chưa có dịch vụ hoặc dịch vụ ở vị trí cũ, và khi dịch vụ bị lỗi (nút "Cập nhật dịch vụ").

## Biện pháp an toàn
- Dịch vụ không bao giờ chép/chạy file từ thư mục người dùng; nguồn duy nhất là driver nhúng trong exe của nó và bản tải qua HTTPS từ GitHub kèm SHA-256 (nhiều nguồn băm phải cùng khớp, bắt buộc có ít nhất một).
- Thư mục đích nằm trong Program Files; file tạm `.new` cũng ở đó.
- Op chỉ nhận qua pipe (SYSTEM/Admin/người dùng tương tác đang đăng nhập); không có tham số đường dẫn; một việc chạy tại một thời điểm.
- Bản `dev` (không có `RV_BUILD_SHA`) không tự cập nhật.

## Rủi ro còn lại
- Chưa kiểm chữ ký Authenticode của exe tải về (chỉ SHA-256 từ cùng nguồn GitHub); kẻ kiểm soát release có thể phát hành bản độc. Nên thêm ký số + ghim chứng chỉ.
- Cài lại SudoVDA mỗi lần mở app làm thiết bị hiển thị ảo khởi tạo lại (màn hình có thể chớp) và ngắt phiên đang stream.
- Người dùng tương tác nào cũng gửi được op (pipe `GRGW;;;IU`): tệ nhất là cài lại driver/cập nhật hợp lệ.
