---
type: bug
date: 2026-12-06
status: fixed-pending-hw-verify
related:
  - "[[decisions/ADR-0015-amf-dedicated-drain-thread]]"
---
# Độ trễ AMF hai đỉnh (bimodal) & tụt FPS ở Balanced/Turbo trên Windows 11 26200

## Triệu chứng (build `81a06f9`, Radeon 890M, SudoVDA 2800×1752@120 Hz)
| Chế độ nguồn | FPS gửi (scroll/grad/game) | 1% low | Trễ >12.5 ms | Encode p50 / p95 (ms) | Bucket 16–20 ms |
|---|---:|---:|---:|---:|---:|
| Silent | `120 / 120 / 115` | `72 / 72 / 50` | `0.3 / 0.5 / 7.5%` | `7.5 / 9.5` | `~0%` |
| Balanced | `105 / 104 / 106` | `47 / 49 / 49` | `14.7 / 16.7 / 14.6%` | `5.2 / 13.0` | `10.5–11.8%` |
| Turbo | `100 / 100 / 99` | `40 / 47 / 42` | `21.7 / 22.6 / 23.0%` | `5.2 / 13.3` | `13.8–16.1%` |

VCN ở Balanced/Turbo nhanh hơn (`~5.2 ms` vs `~7.5 ms`), nhưng nhịp gửi lại tụt 15–20 fps và xuất hiện đỉnh thứ 2 ở `16–20 ms` với thủ phạm `amf_output_wait ~68–72%`.

## Nguyên nhân gốc
`QueryOutput` được gọi trên `video_thread` và bị khóa chéo với nhịp `capture/submit`:
1. `engine.rs` bỏ qua `poll_units(Duration::ZERO)` khi `frame_due == true`.
2. `encode/amf.rs` (`encode_frame_units`) không gọi `collect_outputs` trừ khi `pending.len() >= depth` (2).
Khi VCN chạy nhanh ở Balanced/Turbo (~5 ms), khung kết thúc ngay trước/trong cửa sổ `frame_due` và phải chờ thêm 1 chu kỳ khung (~8.3 ms) mới được thu gom → tạo phân bố hai đỉnh `~5 ms` và `~13.3 ms`.

## Sửa đổi
- Triển khai luồng drain riêng `rv-amf-drain` trong `crates/host-win/src/encode/amf.rs` (xem [[decisions/ADR-0015-amf-dedicated-drain-thread]]): đóng dấu `vcn_done` ngay khi `QueryOutput` trả `AMF_OK`, nhả `Lease` tức thì, giao qua `mpsc` về `video_thread`.
- `engine.rs`: gọi `poll_units(Duration::ZERO)` vô điều kiện khi `has_async_drain()` bật; giới hạn ngủ pacing `<= 1 ms` khi `in_flight > 0`; ghi riêng `vcn_to_engine_ms`.
- `bench_sys.rs` & `bench.rs` & `apps/win-ui`: ghi chế độ nguồn Windows (`PowerGetEffectiveOverlayScheme` / `PowerGetActiveScheme` + `GetSystemPowerStatus`), thêm `bimodal_gt_1_5x_p50_pct`, `vcn_to_engine_ms`, pha A/B `gradient/G` (`amf_drain=old`), và sửa gợi ý `[RESIL]` so sánh `gradient/F` với trung bình các pha `gradient` không phải `A` (`B/C/E/G`).

## Chủ kiểm tra trên máy thật
1. Chạy benchmark đủ 3 chế độ **Silent**, **Balanced**, **Turbo** (bật pha `gradient/G`).
2. Xác nhận Balanced & Turbo: FPS gửi >= 118 (scroll/gradient), 1% low >= 65, trễ >12.5 ms < 2%, bucket `16–20 ms` ~0%, `bimodal_gt_1_5x_p50_pct` thấp, `vcn_to_engine_ms` p95 <= 1.5 ms.
3. Xác nhận Silent không hồi quy (`120 fps`, 1% low ~72).
4. Xác nhận pha `gradient/G` (`amf_drain=old`) tái hiện độ trễ hai đỉnh ở Balanced/Turbo, chứng minh fix hiệu lực.
