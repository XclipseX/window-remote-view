# Bàn giao cho Gemini: FPS tụt và giật ở chế độ nguồn Balanced/Turbo (độ trễ encode AMF bị hai đỉnh)

> Tài liệu tự đủ ngữ cảnh. Repo: `XclipseX/window-remote-view`, nhánh `claude/urgent-virtual-display`, build hiện tại `81a06f9`.
> Bối cảnh chung của dự án: xem `docs/handoff/06-BAN-GIAO-GEMINI-XE-HINH-KHOI-VUONG.md`. Bản sửa xé hình và khối vuông lần trước của bạn **đã hiệu quả**: chủ máy xác nhận hết xé hình, bench báo 0 khung xé.
> Giao tiếp với chủ máy bằng **tiếng Việt**.

## 1. Hệ thống (tóm tắt)

- **Host:** ASUS Vivobook S14 OLED, Ryzen AI 9 HX 370, iGPU Radeon 890M, Windows 11, màn hình ảo SudoVDA 2800x1752@120.
- **Chuỗi xử lý:** DXGI Desktop Duplication → VideoProcessorBlt sang NV12 → AMF HEVC (native FFI) → USB AOA hoặc UDP → Galaxy Tab S10+, giải mã bằng MediaCodec low-latency.
- **AMF:** preset SPEED, usage ULTRA_LOW_LATENCY, GOP vô hạn, IDR định kỳ 5 s (driver từ chối intra refresh). Chạy pipelined với depth 2 (`RV_AMF_PIPELINE_DEPTH`).

## 2. Triệu chứng (3 bench, cùng build 81a06f9, cùng Tab S10+ qua USB, chỉ đổi chế độ nguồn Windows/ASUS)

File bench (Markdown) do chủ máy đính kèm: `bench-20261206-161807.md` (Silent), `bench-20261206-162923.md` (Balanced), `bench-20261206-162537.md` (Turbo).

| | Silent | Balanced | Turbo |
|---|---|---|---|
| FPS gửi (scroll / gradient / game) | **120 / 120 / 115** | 105 / 104 / 106 | 100 / 100 / 99 |
| FPS 1% low | **72 / 72 / 50** | 47 / 49 / 49 | 40 / 47 / 42 |
| Khoảng gửi trễ > 12.5 ms | **0.3 / 0.5 / 7.5 %** | 15 / 17 / 15 % | 22 / 23 / 23 % |
| "Encode" submit→output p50 | 7.4–7.8 ms (game 10.6) | **5.2 ms** | **5.2 ms** |
| "Encode" submit→output p95 | **9.3–9.8 ms** (game 13.9) | 13.0 ms | 13.1–13.5 ms |
| Video Codec Engine bận | 63–72 % | 36–37 % | 36 % |
| Histogram khoảng gửi 16–20 ms | ~0 % | 10–12 % | 14–16 % |
| Nguyên nhân khung trễ (bench tự quy) | dwm_present_gap | amf_output_wait ~72 %, dwm_present_gap ~25 % | amf_output_wait ~68 %, dwm_present_gap ~28 % |
| dwm_present_gap p99 | ~9.8 ms | 19–25 ms | 19–25 ms |

**Điều nghịch lý:** ở Balanced/Turbo, encoder nhanh hơn rõ (p50 5.2 ms so với 7.5 ms) nhưng phân bố có **hai đỉnh**: khoảng 5 ms, hoặc khoảng 5 + 8.3 ms (thêm đúng một chu kỳ khung). Hệ quả là FPS tụt về 100–105 và 1% low rơi một nửa. Ở Silent, encode chậm hơn nhưng chỉ có một đỉnh, gửi đủ 120 fps.

Các số liệu khác đều sạch ở cả 3 chế độ:
- USB 0 lỗi, ghi bulk p95 4 ms.
- 0 khung rớt, 0 yêu cầu IDR.
- Decode Tab p50 8.4–9 ms. Present p95 của Tab tăng từ 14 lên 20 ms ở Balanced/Turbo, hệ quả của nhịp gửi không đều.
- Pha `gradient/C` (game_priority = off) ở Balanced cho 1% low 22, nên **phải giữ** game_priority.

## 3. Phân tích code: chỗ nghi ngờ chính

Lưu ý quan trọng về đo lường: `EncodedUnit.done = Instant::now()` được gán **lúc engine lấy output ra**, không phải lúc VCN xong. Vì vậy chỉ số "encode p95 13 ms" thực chất là *độ trễ thu output*. Đỉnh thứ hai (+8.3 ms) rất có thể là output đã sẵn sàng nhưng nằm chờ tới lượt thu ở khung sau.

### Đường thu output hiện tại (pipelined)

1. **Poll trước khi acquire:** `crates/host-win/src/engine.rs:1261-1275`.
   - Chỉ poll (`poll_units(Duration::ZERO)`) khi khung kế tiếp **chưa tới hạn**: `frame_due = dirty && last_encode.elapsed() + min(min_interval/4, 2 ms) >= min_interval`.
   - Khi khung tới hạn thì bỏ poll, và comment ghi "the post-submit loop picks them up instead".
2. **Acquire DXGI:** `engine.rs:1390-1394`. Có khung đang trong encoder thì `wait_ms.min(1)`, tức acquire chờ tối đa 1 ms rồi vòng lại.
3. **Submit:** `crates/host-win/src/encode/amf.rs:1835-1897` (`encode_frame_units`).
   - Chỉ thu output **bắt buộc** khi `pending.len() >= depth` (back-pressure, chờ tối đa 25 ms).
   - Với depth 2, sau submit chỉ còn 1 khung đang chờ thì **không thu gì cả**.
4. **Thu output:** `amf.rs:1903-1960` (`poll_outputs`/`collect_outputs`) và `amf.rs:1689-1717` (`drain_one_output_wait`).
   - Có `max_wait = 0` thì gặp `AMF_REPEAT` một lần là thoát luôn.
   - Ở pipelined, `HevcQueryTimeout` = `PIPELINE_QUERY_TIMEOUT_MS = 1` (`amf.rs:328-330`, đặt ở `amf.rs:1467`), nên một lần `QueryOutput` có thể chặn tới 1 ms bên trong driver.

### Giả thuyết A (code, khả năng cao)

Không có thời điểm nào chủ động thu output **ngay khi VCN xong**. Việc thu output bị gắn vào nhịp vòng lặp capture:
- poll chỉ chạy khi chưa tới hạn khung;
- sau submit không thu nếu chưa đầy depth.

Nếu VCN xong frame N đúng lúc vòng lặp đang ở cửa sổ "frame_due → bỏ poll → acquire → submit N+1", output N nằm chờ tới vòng sau hoặc tới lần back-pressure. Kết quả là đúng +1 chu kỳ khung.

Encode nhanh (5 ms ở Balanced/Turbo) làm thời điểm xong rơi vào cửa sổ mù này thường xuyên hơn. Encode ~7.5 ms (Silent) thì hay được thu ngay sau submit kế tiếp. Điều này giải thích vì sao **encoder nhanh hơn lại cho kết quả tệ hơn**.

### Giả thuyết B (phần cứng, phụ)

Ở xung cao, VCN xong sớm và rảnh khoảng 60 % thời gian, nên power-gating/DPM hạ xung giữa các khung, kèm độ trễ đánh thức. Việc `dwm_present_gap` p99 cũng tăng (19–25 ms) gợi ý một phần do quản lý nguồn của iGPU, ảnh hưởng cả DWM trên màn hình ảo. Phần này app khó can thiệp. Trước hết hãy sửa giả thuyết A rồi đo lại để tách bạch.

## 4. Việc cần làm

1. **Xác nhận giả thuyết A bằng số liệu.**
   - Thêm thời điểm "output sẵn sàng" chính xác hơn, ví dụ một luồng thu riêng ghi `Instant` ngay khi `QueryOutput` trả `AMF_OK`.
   - So với thời điểm engine thực sự nhận/gửi khung đó.
   - Nếu chênh lệch có hai đỉnh (0 hoặc ~8 ms) thì giả thuyết A đúng.
2. **Sửa: tách thu output khỏi nhịp capture.** Ưu tiên theo thứ tự:
   - **Luồng drain riêng:** lặp `QueryOutput` (có `HevcQueryTimeout` thì driver tự chặn, không cần spin) và đẩy `EncodedUnit` thẳng vào đường gửi (kênh `VideoOut` của engine).
     - Kiểm tra AMF component có cho Submit/QueryOutput trên hai luồng khác nhau hay không. Tài liệu AMF nói được, nhưng wrapper FFI hiện giữ component trong `AmfEncoder` không `Sync`. Cần đồng bộ hợp lý.
     - Hàng `pending` (key flag, lease slot ring, `submitted`) phải được chia sẻ đúng thứ tự.
   - **Cách tối thiểu nếu luồng riêng quá rủi ro:** khi có khung đang trong encoder thì không bỏ poll lúc `frame_due`. Thay vào đó xen kẽ `QueryOutput` ngắn với `AcquireNextFrame(0)` cho tới khi có output **hoặc** có khung DXGI mới. Ngoài ra thu output ngay sau submit nếu còn khung pending.
   - Phải giữ nguyên các cơ chế đang có:
     - thứ tự khung, `resolve_key` (key flag lấy từ NAL thật);
     - `await_key`/`need_key` sau khi rớt khung;
     - nộp lại khung bị từ chối (`take_skipped`);
     - bộ đếm `crate::health`;
     - dump bitstream (`crates/host-win/src/dump.rs`, ghi trong `video_thread`);
     - fan-out `--both` (`crates/host-win/src/engine/multi.rs`);
     - lease slot ring (`crates/host-win/src/gpu_sync.rs`, `RING_LEN = 8`).
   - Thêm công tắc `RV_AMF_DRAIN` (mặc định là cách mới, `0|off` là cách cũ) và một pha A/B trong bench, ví dụ `gradient/G` với `amf_drain=old`, kèm checkbox trong GUI (`apps/win-ui/src/bench.rs`). Có thể theo mẫu các pha A/B hiện có ở `crates/host-win/src/bench.rs`.
3. **Bench ghi thêm:**
   - Chế độ nguồn Windows (`PowerGetEffectiveOverlayScheme` / `PowerGetActiveScheme`; map GUID ra Best power efficiency/Balanced/Best performance, kèm GUID gốc) và trạng thái cắm sạc/pin. Ghi vào đầu báo cáo và mục "Cấu hình thực tế".
   - Mỗi pha thêm tỉ lệ khung có submit→output > 1.5× p50, và độ trễ "VCN xong → engine nhận".
4. **Sửa gợi ý `[RESIL]` trong bench:**
   - Hiện nó so `gradient/F` (tắt tự lành) với `gradient/A`, nhưng pha A luôn cao hơn ~20 % bitrate do thứ tự pha. Các pha B/C/E vẫn bật IDR định kỳ mà bitrate ngang F.
   - Cần so với trung bình các pha gradient không phải A.
5. Cập nhật `docs/vault/sessions/2026-12-06.md` và thêm `docs/vault/bugs/` (lỗi độ trễ encode hai đỉnh theo chế độ nguồn).
   - Nếu đổi kiến trúc (thêm luồng drain) thì thêm ADR tiếp theo trong `docs/vault/decisions/` (hiện tới ADR-0014).

## 5. Ràng buộc của chủ máy (bắt buộc)

- **Không đổi** profile/preset/usage AMF (giữ SPEED, ULTRA_LOW_LATENCY, không VBAQ/preanalysis). Không giảm chất lượng hoặc độ phân giải.
- Ưu tiên độ trễ thấp và FPS cao. Giữ `game_priority` bật. Giữ AMF pipeline depth 2: bench cho thấy depth 3 và chế độ đồng bộ đều tệ hơn.
- Không dùng busy-spin tốn CPU, vì chủ máy chạy cả ở Silent.
- CI: GitHub Actions build `RemoteView.exe` và APK lên release `latest-build`. Kiểm tra cục bộ bằng:
  - `cargo test --workspace`
  - `cargo check --target x86_64-pc-windows-gnu --workspace --all-targets`

## 6. Tiêu chí thành công (chủ máy sẽ chạy bench)

- Ở **Balanced** và **Turbo**: FPS gửi ≥ 118 trong scroll/gradient, 1% low ≥ 65, khoảng gửi trễ < 2 %, histogram 16–20 ms gần 0.
- Ở **Silent**: không tệ hơn hiện tại (120 fps, 1% low ~72).
- Pha A/B `amf_drain=old` tái hiện được hai đỉnh, để chứng minh nguyên nhân.
