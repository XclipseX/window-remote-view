# 05 - Đánh giá kết quả Gemini Deep Research (tối ưu tài nguyên)

Nguồn: báo cáo Gemini (16 đề xuất OPT-01..16 + phân tích). Mọi khẳng định kỹ thuật đã đối chiếu với code nhánh `claude/urgent-virtual-display` và hiểu biết về API; báo cáo được coi là dữ liệu chưa tin cậy. Ràng buộc chủ dự án: không đổi profile/preset/usage encoder, không giảm chất lượng hình.

Phân loại: **(a)** đã có sẵn, **(b)** đáng làm ngay, **(c)** hợp lệ nhưng lớn/rủi ro, cần đo phần cứng, **(d)** sai/không áp dụng.

## Bảng phân loại

| Mã | Đề xuất (rút gọn) | Loại | Ghi chú / bằng chứng |
|---|---|---|---|
| OPT-01 | AMF HW EFC: nộp thẳng BGRA, bỏ VideoProcessor | c | Giảm băng thông RAM (~1,8 GB/s theo tính toán) là hợp lý nhưng đây chính là đường BGRA mà ADR-0010 và bug `amf-color-profile-constant` từng gây lệch màu/range. Cần đo màu (VUI + thang xám) và GPU engine. Tên cap `CAP_COLOR_CONVERSION` chưa xác minh với header đang dùng. |
| OPT-02a | Tắt `RATE_CONTROL_SKIP_FRAME_ENABLE` | a | Đã đặt `false` cho HEVC/H.264 tại `encode/amf.rs:1296` và `:1331`. Bổ sung: log đọc ngược giá trị thực (xem mục triển khai). |
| OPT-02b | Hạ `PROFILE_LEVEL` 6.2 -> 5.2 | c | Không có bằng chứng default là 6.2 (AMF thường tự tính level). Level 5.2 Main tier trần 60 Mbps, Sharp/peak 1,25x có thể vượt -> phải đổi sang High tier: rủi ro phá decoder. Đã thêm log đọc ngược level/tier để biết thực tế trước khi quyết. |
| OPT-02c | Siết VBV LAN còn 25-40 ms | c | Đổi hành vi rate control, có thể đẩy QP lên trần khi cảnh chuyển gắt -> chạm điều cấm "không giảm chất lượng". Cần A/B. |
| OPT-03a | Android WifiLock FULL_LOW_LATENCY | a | `net/LanLocks.kt:30` (API 29+, dự phòng HIGH_PERF). |
| OPT-03b | qWAVE gán DSCP AC_VI thay EF | c | Windows bỏ qua `IP_TOS` nếu không có chính sách (đúng), nhưng việc EF/AC_VO "bóp nghẽn" là suy diễn; AC_VO ưu tiên cao hơn AC_VI. Lợi ích chưa đo, cần dịch vụ QWAVE + AP tôn trọng WMM. |
| OPT-04a | Cặp khóa MediaTek `.value` | a | `LowLatencyDecoder.kt` tier `mtk-0` đã dùng toàn bộ hậu tố `.value`. Không gửi `ultra-low-latency` (đúng: code không có). |
| OPT-04b | Exynos HEVC không khai báo khóa low-latency nên bị lọc nhầm | b | Hợp lý: tier `exynos-0` lọc qua `supportedVendorParameters`. Đã ép riêng `vendor.rtc-ext-dec-low-latency.enable` ở tier 0; watchdog 5 s + thang bậc vẫn là đường lùi. |
| OPT-04c | `vendor.mtk-codec2.low-latency-mode/game-mode` | d | Tên khóa không xác minh được (chính báo cáo ghi "nếu được khai báo"). Không thêm. |
| OPT-05 | WinUSB async overlapped (nusb), queue depth 4-8, RAW_IO | c | Thay thư viện USB là refactor lớn; số "-1..-2,5 ms" là suy luận. Ghi chú: ghi đã gộp 32 KiB và có hàng đợi 1024 record. Bước kiểm tra nhỏ trong đề xuất (SuperSpeed + wMaxPacketSize) có giá trị -> làm (b2). |
| OPT-05b | Log tốc độ USB đàm phán + wMaxPacketSize | b | Đã làm (xem dưới). |
| OPT-06a | Payload UDP 1150 -> 1360-1380 B | c | Hằng `MAX_SHARD_PAYLOAD` nằm trong protocol (proto/media.rs:7, fec.rs:15, kiểm tra ở decode) -> lệch phiên bản host/client làm client cũ loại gói. Cần cờ thương lượng + PMTU. Lợi ích ~16% PPS, CPU nhỏ. |
| OPT-06b | USO (`UDP_SEND_MSG_SIZE` + `WSASendMsg`) | c | Số đo trích dẫn ở 200k pps; RemoteView chỉ ~5-11k pps, lợi ích thật nhỏ, rủi ro WSAEINVAL. Ưu tiên thấp. |
| OPT-07a | Đan xen shard giữa các khối FEC | a | `transport/src/fec.rs` `encode_frame` đã đan xen (shard 0 mọi khối, rồi shard 1...). |
| OPT-07b | "Sàn parity 5% khi LAN sạch" | d | Sai: `parity_count` trả 0 khi loss < 0,1% (fec.rs:30). Phần còn lại (FEC theo độ dài khung, NACK shard, phản hồi 100 ms) là thay đổi giao thức -> (c). |
| OPT-08 | Manual LTR thay IDR | c | Hợp lệ về API (MAX_LTR_FRAMES hiện đặt 0, amf.rs:1289), nhưng cần thay đổi giao thức phản hồi + đo DPB phía MTK/Exynos; Intra Refresh loại trừ. Lớn. |
| OPT-09 | snow `ring-accelerated` / AES-GCM | c | Lợi ích tuyệt đối ~1% một nhân; thêm phụ thuộc asm C (`ring`) cho Android/Windows-gnu mà không build được Kotlin/NDK ở đây; đổi cipher cần thương lượng giao thức. Không đáng rủi ro lúc này. |
| OPT-10 | ADPF WorkDuration thực, `setPreferPowerEfficiency`, headroom | a / c | `perf/AdpfSession.kt` đã `reportActualWorkDuration`, `updateTargetWorkDuration`, đóng khi tĩnh. `setPreferPowerEfficiency`/headroom: (c) cần đo công suất. |
| OPT-11 | D3D12 async compute CSC + AMF DX12 | c | Lớn; số Rubylight là của dự án khác, không phải 890M. Chỉ nếu OPT-01 thất bại. |
| OPT-12 | Dirty-rect partial Blt / ROI map | c | Phải giữ hợp dirty của 4 slot (đúng cảnh báo của báo cáo), vault đã bỏ dirty-rect vì chi phí/độ phức tạp; ROI không giảm tải VCN. Cần đo trước. |
| OPT-13a | `FRAME_RATE_COMPATIBILITY_FIXED_SOURCE` | a | `render/DisplayLock.kt:34-39`. |
| OPT-13b | ARR (`hasArrSupport`, boost on touch, bỏ ghim mode) | c | Cần thiết bị thật; mô tả "Tab S10+ chỉ Wi-Fi 6E, không LTPO" lấy từ bài đánh giá bên thứ ba, không đáng tin (Samsung công bố Wi-Fi 7 cho S10+). Không dựa vào. |
| OPT-14 | Trả `SetGPUThreadPriority` về 0, giữ HAGS tắt | d | Tự mâu thuẫn: bảo -3 làm capture bị đói nhưng cũng nói bỏ -3 làm game giảm FPS. Ý chủ dự án (nhường game) giữ nguyên. HAGS không điều khiển được từ ứng dụng (có thể thêm cảnh báo UI về sau). |
| OPT-15 | NDK AMediaCodec từ Rust | c | Lợi ích tự báo cáo nhỏ (0,5-1,5% CPU), refactor lớn, Kotlin không build được ở đây. |
| OPT-16 | IddCx direct capture (fork SudoVDA) | c | Cần ký driver, rủi ro cao; chỉ sau khi GPUView chứng minh có copy thừa. |
| Phụ | DuplicateOutput1 NV12; VPE xuất NV12; 4:4:4; B-frame; split-frame | d | Báo cáo tự loại; đồng ý. |
| Phụ | `releaseOutputBuffer(idx, ts)` hẹn giờ, chọn giữ `render=true` | a | Code có cả hai đường (`LowLatencyDecoder.kt:599/603`; FramePresenter DIRECT). Kết luận của báo cáo khớp lựa chọn hiện tại. |
| Phụ | RDP-style `queueDepth` trong feedback | c | Thêm trường vào FeedbackStats = đổi protocol. |

Đếm theo nhóm (gộp theo dòng chính): **(a) 8**, **(b) 2** (+1 ghi nhận chẩn đoán), **(c) 17**, **(d) 6**.

## Đã triển khai (nhỏ, an toàn, có log, không đổi hành vi encode)

1. **Log tốc độ USB** (`crates/usb-link/src/aoa.rs`, `crates/host-win/src/engine.rs`): dòng `USB: link speed=super|high... bulk_out_wMaxPacketSize=...`, cảnh báo nếu không phải SuperSpeed (cáp sạc USB 2.0 giới hạn ~280-330 Mbps). Chỉ đọc, không đổi đường truyền.
2. **Log đọc ngược AMF** (`encode/amf.rs`, `log_color_state`): dòng `amf: applied hevc rc_skip_frame=... profile_level=... tier=...`. Xác nhận skip-frame thực sự tắt và cho biết level driver chọn (186 = 6.2). Chỉ đọc; `?` nếu runtime không hiển thị property.
3. **Exynos: ép khóa `vendor.rtc-ext-dec-low-latency.enable`** (`LowLatencyDecoder.kt`, `Tier.forceKeys`) chỉ ở tier `exynos-0`. Mất công tắc: nếu codec treo, watchdog 5 s hạ bậc, các bậc sau lọc như cũ. Log hiển thị `...=1(forced)`. Kotlin chưa biên dịch được ở đây (đã đọc kỹ cú pháp).

## Còn lại cần đo phần cứng (trước khi code)

- GPU engine của VideoProcessor (Task Manager: 3D / Video Processing / Copy) và băng thông RAM (AMD uProf) khi game chạy -> quyết OPT-01/11/12/16.
- Độ chính xác màu của EFC (VUI + thang xám 0-255) trước khi thử OPT-01.
- Dòng log `amf: applied ...` để biết level thực -> quyết OPT-02b.
- `USB: link speed=` -> nếu `high`, đổi cáp/cổng trước khi nghĩ đến nusb (OPT-05).
- Perfetto công suất Tab khi tĩnh (ARR, `setPreferPowerEfficiency`, `cpu.boost.mode`).
- Wireshark DSCP + A/B jitter trên LAN (OPT-03b), PMTU/payload (OPT-06).

## Người dùng nên kiểm tra / log cần xem

- Host log: `USB: link speed=`, `amf: applied hevc rc_skip_frame=false`.
- Android (RvLog) trên S26+: dòng `decoder caps ... applied keys` có `vendor.rtc-ext-dec-low-latency.enable=1(forced)`; theo dõi `decode_ms` và không có "stall/recreate".


## Đo bằng benchmark trong ứng dụng (2026-12-06)

GUI -> "Benchmark" -> "Bắt đầu đo" (~80 s, khi Android đang nhận hình). Báo cáo: `%LOCALAPPDATA%\RemoteView\bench\bench-<time>.md/json` (cũng nằm trong gói "Xuất log"). Bảng ánh xạ số đo -> quyết định:

| Mục | Số cần xem trong báo cáo |
|---|---|
| OPT-01 / 11 / 12 / 16 | GPU engine `VideoProcessing`/`3D`/`Copy` của RemoteView (mục "GPU engine - riêng") và so pha `gradient/A` với `gradient/B` (AMF BGRA); màu: kiểm bằng mắt thang xám khi chạy B |
| OPT-02a / 02b | `static`: `amf.rc_skip_frame`, `amf.profile_level`, `amf.tier` |
| OPT-03b | `static`: `lan.dscp`; Wi-Fi: RTT p95, mất gói, AIMD rate; Android: RSSI, link speed |
| OPT-05 | USB: tốc độ liên kết, wMaxPacketSize, thông lượng, độ trễ ghi bulk p50/p95/p99 |
| OPT-06 / 07 | LAN: gói/s, Mbps, mất gói, FEC floor, socket gửi lỗi / WouldBlock; IDR KB max |
| OPT-10 / 13b | Android: thermal status + headroom, công suất pin (static vs motion), Hz thực theo pha, ADPF |
| OPT-04 | Android: decoder + tier + khóa áp dụng, decode p50/p95/p99 |
| Chung | timer resolution hiệu lực (~1 ms?), encode p99 so với ngân sách khung, CPU/RAM/VRAM |
