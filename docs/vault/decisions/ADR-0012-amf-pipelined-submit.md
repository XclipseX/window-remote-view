---
type: decision
date: 2026-12-06
status: accepted
---
# ADR-0012: AMF submit pipeline (độ sâu 2)

Bối cảnh: encode đồng bộ (submit -> chờ output) giới hạn ~105-112 fps ở 2800x1752@120 dù VCN chỉ bận ~66% ([[bugs/2026-12-06-encode-sync-throttle-static-fps-bench-hints]]). Ràng buộc chủ: không đổi profile/preset/usage encoder, không giảm chất lượng/độ phân giải.

Quyết định:
- `AmfEncoder::encode_frame_units` chỉ submit (tối đa 2 khung đang bay); output lấy bằng `poll_outputs` (QueryOutput timeout 1 ms thay vì 4 ms ở chế độ này) từ vòng lặp `video_thread` (đầu mỗi vòng, bỏ qua khi khung kế đã đến hạn; `acquire` chỉ chờ <= 1 ms khi còn khung bay). Hàng đợi `PendingFrame{key, submitted}` ghép output theo thứ tự (không B-frame) để giữ cờ IDR đúng.
- `SubmitInput` trả `AMF_INPUT_FULL`: đọc một output (<= 10 ms) rồi submit lại một lần; vẫn đầy -> bỏ khung đầu vào (nhớ `want_idr` nếu là IDR). Đủ 2 khung bay trước khi submit -> chờ output (<= 25 ms; 100 ms ở khung đầu).
- Độ trễ thêm: output của khung N lấy ra sau tối đa ~1 ms (poll/acquire xen kẽ) + thời gian capture của khung N+1 nếu nó tới trước; không bao giờ cả một khung. Không giữ output chờ khung sau.
- Vòng ring NV12/BGRA tăng 4 -> 6 (2 khung bay + khung đang convert + khung lặp sàn FPS + dự phòng).
- Công tắc: env `RV_AMF_PIPELINE=0|off|false|no` (đọc lúc tạo encoder); benchmark A/B pha `gradient/D` (`amf_pipeline=off`). Log: `amf: submit mode = pipelined (depth 2 ...)` / `synchronous`; ghi vào báo cáo `amf.pipeline`.
- Số `Encode ms` trong bench giờ là submit -> output (có thể dài hơn ở chế độ pipeline vì khung xếp hàng); so FPS gửi/1% low thay vì encode ms.
- Giám sát: không có output sau 2 s khi còn khung bay -> lỗi -> dựng lại encoder (đường cũ của `video_thread`).
