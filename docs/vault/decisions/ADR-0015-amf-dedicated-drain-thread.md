---
type: decision
id: ADR-0015
date: 2026-12-06
status: accepted
---
# ADR-0015: Tách luồng lấy output AMF (`rv-amf-drain`) khỏi nhịp capture/submit

## Bối cảnh
Benchmark ngày 2026-12-06 trên build `81a06f9` (ASUS Vivobook S14 OLED, Ryzen AI 9 HX 370 / Radeon 890M, Win 11 26200, SudoVDA 2800×1752@120 Hz, Tab S10+ USB SuperSpeed) cho thấy nghịch lý:
- Chế độ **Silent**: encode p50 = `7.4–7.8 ms` (VCN bận `63–72%`) → đạt `120/120/115 fps`, 1% low `72/72/50`, trễ >12.5 ms chỉ `0.3–0.5%`, bucket `16–20 ms` ≈ `0%`.
- Chế độ **Balanced** & **Turbo**: VCN nhanh hơn (`p50 = 5.15–5.32 ms`, bận `36–37%`), nhưng FPS gửi tụt còn `105/104/106` và `100/100/99`, 1% low tụt còn `40–49`, trễ >12.5 ms vọt lên `15–23%`, xuất hiện đỉnh thứ 2 ở `16–20 ms` (`10.5–16.1%`), nguyên nhân `amf_output_wait ~68–72%`.

Nguyên nhân: `QueryOutput` bị buộc vào nhịp `video_thread` (`engine.rs:1324-1340` bỏ qua `poll_units` khi `frame_due == true`, còn `amf.rs:encode_frame_units` chỉ drain khi `pending.len() >= depth`). Khi VCN chạy nhanh ở Balanced/Turbo (`~5 ms`), khung xong đúng cửa sổ mù và bị trì hoãn sang chu kỳ khung kế tiếp (`+8.3 ms`).

## Quyết định
1. **Thêm luồng drain riêng `rv-amf-drain` (`crates/host-win/src/encode/amf.rs`):**
   - Chạy mặc định khi AMF ở chế độ pipeline (`RV_AMF_DRAIN=0|off|old` quay về polling cũ; pha bench `gradient/G` ép tắt để so sánh A/B).
   - Khi `pending` rỗng, luồng ngủ trên `Condvar` (0% CPU lúc tĩnh / Silent).
   - Khi có khung đang mã hoá, luồng gọi `AMFComponent::QueryOutput` với `HevcQueryTimeout = 4 ms` (driver tự block trong nhân, không busy-spin). Ngay khi `QueryOutput` trả `AMF_OK`, luồng đóng dấu `vcn_done = Instant::now()`, sao chép bitstream, nhả ngay `gpu_sync::Lease` và đẩy sang `mpsc` channel.
   - Thứ tự khai báo trường trong `AmfEncoder` đặt `drain: Option<DrainWorker>` **trước** `encoder: AmfComponentHandle` để `Drop` luôn dừng + `join()` luồng drain trước khi gọi `AMFComponent::Terminate` + `Release`.
2. **Tách `poll_units` trên `video_thread` (`engine.rs`):**
   - Khi `e.has_async_drain()` bật, `poll_units(Duration::ZERO)` chỉ là `rx.try_recv()` (không bao giờ chặn `SubmitInput`), nên được gọi vô điều kiện kể cả khi `frame_due == true`, và thời gian ngủ pacing khi còn `in_flight > 0` được giới hạn `<= 1 ms`.
   - Tách rõ 2 mốc thời gian trong benchmark: `encode_ms` (`submitted -> vcn_done`) và `vcn_to_engine_ms` (`vcn_done -> engine_recv`), kèm chỉ số `bimodal_gt_1_5x_p50_pct`.
3. **Không đổi chất lượng / preset AMF:** Giữ nguyên HEVC Main, `SPEED`, `ULTRA_LOW_LATENCY`, tắt VBAQ/preanalysis, `game_priority=on`, `depth=2`, 2800×1752.

## Hệ quả
- **Tích cực:** Khung VCN xong ở Balanced/Turbo được lấy ra ngay lập tức mà không chờ chu kỳ khung sau; không làm rớt `SubmitInput`, không tăng CPU lúc tĩnh.
- **Rủi ro & kiểm soát:** Giữ cờ `RV_AMF_DRAIN=0` và pha A/B `gradient/G` để đối chiếu trực tiếp trên cùng một lần đo benchmark.
