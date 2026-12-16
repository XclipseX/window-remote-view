---
type: bug
date: 2026-12-06
---
# Dịch vụ giữ bản cũ sau khi GUI cập nhật -> `unknown cmd bench`

Triệu chứng: bấm "Bắt đầu đo" -> log `stdin: unknown cmd \`bench\`` (2 lần); worker do RemoteViewSvc (Program Files) chạy là bản cũ.

Nguyên nhân gốc:
- GUI chỉ gửi op `reinstall_driver` (mang build sha, kéo theo `update_job`) khi driver không khỏe hoặc khi service từ chối cờ lạ. Driver khỏe + service cũ chấp nhận cờ => KHÔNG ai yêu cầu cập nhật.
- Bộ kiểm tra định kỳ của service (`maintenance_loop`) chỉ chạy khi KHÔNG có GUI attach (idle) => GUI luôn mở thì không bao giờ chạy.
- `service_update` trả `UpToDate` (chỉ log file, GUI không thấy) khi release latest-build không mới hơn service dù GUI khác service (GUI mới hơn release) -> im lặng, không có đường lùi.
- Không có chỉ báo build lệch ở GUI ngoài một dòng nhỏ ở trang Home.

Sửa:
- GUI so `status.build` của host với `BUILD_SHA` mỗi frame (`update::host_build_mismatch`); lệch (hoặc worker đang báo mà không có `build`) => banner "Host build: xxxxxxx (khác GUI)" trên mọi trang + tiến độ.
- Chuỗi tự chữa (`App::svc_sync_step`): t=0 op mới `update_service` (chỉ cập nhật, không cài driver); t=20 s chưa có phản hồi `update dịch vụ:` => op cũ `reinstall_driver`; t=60 s vẫn lệch => UAC một lần cài lại dịch vụ từ exe của GUI (`--install-all`, `place_service_exe`).
- Service báo về GUI mọi kết quả `update dịch vụ: ...` (bắt đầu, đã mới nhất, bỏ qua + lý do, thất bại); `service_update` nói rõ khi release không mới hơn service nhưng GUI khác (-> GUI cài lại).
- Benchmark: chờ `started` 3 s (hoặc nhận `unknown cmd \`bench\``) => thông báo "Dịch vụ đang chạy bản cũ — đang tự cập nhật…", kích hoạt chuỗi trên, tự chạy lại đúng một lần khi host báo build khớp và đang nhận hình (tối đa 4 phút, có nút Huỷ chờ).
