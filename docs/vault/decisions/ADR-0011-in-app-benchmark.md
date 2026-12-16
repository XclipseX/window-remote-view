---
type: decision
status: accepted
date: 2026-12-06
---
# ADR-0011 - Benchmark trong ứng dụng, do host điều khiển

## Bối cảnh
Các mục (c) của [[../../handoff/05-DANH-GIA-DEEP-RESEARCH]] (OPT-01, 02b, 03b, 05, 06, 07, 10, 13b ...) cần số đo phần cứng thật, trước đây phải dùng Task Manager/uProf/Wireshark/Perfetto thủ công.

## Quyết định
- GUI là "nhạc trưởng": gửi `bench start/phase/stop/cancel`, mở cửa sổ mẫu chuyển động, hiển thị kết quả. Worker (có thể chạy dưới SYSTEM qua dịch vụ) ghi số liệu vì chỉ nó thấy capture/encode/link.
- Android được host ra lệnh bằng op mới `BenchCommand` (0x15); kết quả đi ngược bằng đường `LogChunk` có sẵn (tên `bench-android.json`) nên không thêm kiểu gói mới ở chiều client -> host. Client cũ bỏ qua gói lạ, báo cáo ghi `android: null`.
- A/B chỉ là biến tĩnh trong tiến trình worker (đường AMF NV12/BGRA, game_priority), không đặt biến môi trường, không ghi cấu hình; dựng lại capture + encoder khi đổi và khi trả về mặc định (kể cả huỷ / thoát worker).
- Hook trong pipeline chỉ tốn một lần đọc atomic khi không đo. Capture/convert ms là thời gian CPU nộp lệnh; thời gian GPU lấy từ bộ đếm PDH `GPU Engine` (lọc theo pid, Task-Manager style: tổng các tiến trình trên cùng engine, lấy engine bận nhất theo loại).
- Quy tắc gợi ý (`bench::hints`) nằm trong mã, có test, trỏ thẳng về mã OPT; ngưỡng chỉ là gợi ý, quyết định cuối vẫn là của chủ dự án.

## Hệ quả
Báo cáo `bench-*.md/json` nằm trong `%LOCALAPPDATA%\RemoteView\bench` và trong gói "Xuất log". Thêm phụ thuộc feature `Win32_System_Performance/ProcessStatus/LibraryLoader` cho crate `windows` (không thêm crate mới).
