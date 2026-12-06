---
type: bug
date: 2026-12-06
---
# Benchmark 3e5650b: FPS 103-112 (< 120), static gửi 73 fps, gợi ý bench sai

Số đo: [[sessions/2026-12-06]] (USB, Tab S10+, 2800x1752@120 HEVC AMF). Bulk USB p95 4 ms, VCN ~66% bận -> phần cứng còn dư.

## 1. FPS gửi 103-112 thay vì 120
Nguyên nhân gốc: `AmfEncoder::encode_frame` submit rồi CHỜ output của chính khung đó (đồng bộ). Chu kỳ khung = capture/convert (~0,8 ms) + độ trễ submit->output (p50 ~8 ms, p95 ~11 ms) ~ 9-12 ms > 8,33 ms; khung muộn không được bù vì khung kế không thể submit trước khi khung trước xong. Không phải thiếu công suất VCN (66%).
Sửa: AMF pipeline độ sâu 2 (`RV_AMF_PIPELINE=0` để về đồng bộ). Xem [[decisions/ADR-0012-amf-pipelined-submit]].

## 2. Static gửi 73 fps (sàn idle = 10)
Không phải sàn: `floor_due` chỉ chạy khi `elapsed_since_encode >= 100 ms`. Khung gửi 73/s với delta 1,6 KB nghĩa là DXGI báo present có vùng đổi (metadata > 0) khoảng 73 lần/s: một thứ nhỏ trên màn hình được chia sẻ liên tục đổi (GUI RemoteView/thanh tiến trình trên màn hình chia sẻ, con trỏ nhấp nháy, đồng hồ). Chưa xác định được vật gây ra vì không có dữ liệu vùng đổi.
Chẩn đoán thêm (chỉ khi benchmark chạy): diện tích đổi TB, % khung < 0,1% màn hình, bbox vùng đổi, số cập nhật chỉ-con-trỏ / present-không-đổi bị bỏ mỗi giây; ghi `settings.idle_fps`; gợi ý `[STATIC]` cảnh báo khi fps tĩnh > 1,5x sàn. Không lọc khung nhỏ (sẽ làm hỏng gõ phím/con trỏ chữ).

## 3. Android khi tĩnh (decode 10,7 ms, 3,1 W, 120 Hz)
- 120 Hz: ngoài `preferredDisplayModeId`, `Surface.setFrameRate(120)` vẫn bỏ phiếu 120 Hz cho SurfaceFlinger => không hạ dù bỏ ghim mode. Nay bỏ phiếu (setFrameRate(0)) cùng lúc bỏ ghim.
- Ghim động chỉ xét rate < 45 fps trong 3 s; static 73 fps nên không bao giờ nhả. Nay: không có khung mới >= 500 ms -> bỏ ghim ngay; khung kế -> ghim lại ngay; sàn FPS khi tĩnh (khung lặp 10/s) -> rate < 45 trong 1 s; cụm 4 khung < 60 ms -> ghim lại ngay. Mọi chuyển đổi có log `display:`.
- Decode p50 10,7 ms / công suất 3,1 W ở pha static: nhiều khả năng do khung thưa (CPU/DVFS) và pha đầu tiên còn nhiễu sạc USB (dòng pin 732 mA so với 170-220 mA các pha sau) - đo lại sau khi host hết gửi 73 fps.

## 4. Gợi ý bench sai
- "Không đọc được bộ đếm GPU Engine": gợi ý chỉ tìm engine `VideoProcessing`; AMD gọi `Video Processor` / `Video Codec Engine`. Nay map alias (`gpu_mean`).
- Ngân sách encode 16,7 ms: `stream.fps` là chuỗi trong notes nên `num()` trả None -> mặc định 60. Nay `num_or_str`.
- Bảng Android ghi `#0.00..#5.00`: nay `static/A`, `scroll/A`, ... (theo phase host cùng chỉ số).
