---
type: bug
date: 2026-12-14
tags: [black-screen, idr, h264, hevc, amf, ltpo, usb, aoa, adb]
---
# Màn đen: H.264 fallback không IDR, vòng lặp 60↔120 Hz

Nguồn: `docs/handoff/09-BAN-GIAO-GEMINI-MAN-DEN-H264-KHONG-IDR.md`. Kế hoạch: `.planning/2026-12-13-black-screen-hevc-idr-fix/`.

## Triệu chứng
- Android nhận gói nhưng `0 decoded frame`, màn đen; log host: AMF HEVC bị `BLOCKED`, rơi xuống OpenH264 `1278x800`, không thấy IDR.
- Màn hình LTPO nhảy 60↔120 Hz liên tục, codec bị tạo lại.
- USB AOA báo `đầu kia đã đóng` sau đúng 2 s; ADB reverse bị `WSAECONNREFUSED`.

## Nguyên nhân gốc và cách sửa
1. **AMF bị "đầu độc" vĩnh viễn** (`encode/mod.rs`, `amf.rs`): một lần init lỗi là chặn HEVC mãi. Nay `BLOCKED` tự hết hạn sau `ENCODER_BLOCK_TTL` (6 s), xóa khi đổi độ phân giải; chỉ chặn vĩnh viễn nếu thiếu `amfrt64.dll`. `engine.rs` bỏ latch `force_sw`, gọi `clear_transient_blocks()` khi capture reset.
2. **Thiếu CSD in-band và `is_key` sai** (`encode/*`): `is_key` nay suy ra chỉ từ NAL VCL (HEVC 16..=21, H.264 5), không bao giờ từ AUD/SEI/SPS. Mọi IDR đều kèm SPS/PPS(/VPS) Annex-B (`extradata_to_annexb`, `ensure_inband_csd`) cho AMF, MF, OpenH264. MF giữ cờ `want_idr` khi `MF_E_NOTACCEPTING`. Loại race submit / `rv-amf-drain`.
3. **Lệch `VideoConfig` với OpenH264 `1278x800`**: `VideoEncoder::encoded_size()`; `engine.rs` phát `VideoConfig` khớp kích thước thật (tăng `config_epoch`, `await_key`) trước IDR; `configured_target` tránh vòng rebuild.
4. **Vòng lặp LTPO 60↔120 Hz** (Android): `DisplayCaps.maxSupportedRefreshHz` lấy từ `supportedModes` (+`alternativeRefreshRates`), không dùng `display.refreshRate` thoáng qua; `DisplayListener` bỏ qua thay đổi LTPO (`hasSignificantDisplayChange`); `DisplayPinPolicy` không nhả pin trước khi có khung đầu tiên + 6 s grace + 4 s hold. Host: đổi FPS/bitrate gọi `encoder.update_rate()` tại chỗ, không dựng lại encoder; Android `dec.onVideoConfig` cập nhật tại chỗ.
5. **MTK C2**: `clampFpsToCapabilities` (vd 120 → 105 theo achievable), `KEY_OPERATING_RATE` chỉ set khi đổi, bỏ `PARAMETER_KEY_VIDEO_BITRATE` (chỉ dành cho encoder); CSD `csd-0/1` nạp trước khi recreate; `StallWatchdog` fast-stall (`in>=8 && out==0 @500ms` → RECREATE).
6. **Chặn theo epoch `VideoConfig` + cửa sổ replay** (`crates/session`, `crypto`, `transport`): khi đổi codec/kích thước ⇒ `await_key=true`, `FrameReassembler::reset_epoch()`, bỏ P-frame đến khi có IDR, `RequestIdr` retransmit (200 ms UDP / 700 ms USB); `StreamConfig` gửi lại trên UDP. `ReplayWindow` 64 → 4096 để IDR 2800x1752 và Wi-Fi đảo thứ tự không bị loại shard. FEC: giới hạn pending (64 khung / 32 MiB), IDR LAN thêm FEC floor 0.08.
7. **USB AOA/ADB reverse đóng sau 2 s** (`usb-link`, `engine/multi.rs`, Android `usb/*`): `adb::ensure_listener()` giữ `127.0.0.1:47810` luôn bind trước khi dò AOA; chọn interface `MI_00` (0xFF/0xFF), loại ADB 0xFF/0x42; slot AOA im lặng ≥2 s bị loại; `arbitrate_clients` bỏ qua slot chết/pause để client 120 Hz không bị kéo xuống. Android tuần tự hóa `nativeDisconnect`, lọc `nativeGeneration` để handle AOA không rò sang ADB.
8. **Zero-GPU-Impact**: màn tĩnh / chỉ cursor không tốn GPU (cache `Nv12Input` theo `frame_seq`); VideoProcessor tắt filter; không có client >3 s thì thả encoder/DXGI/loopback; GUI Win không repaint 30 FPS khi idle/ẩn.

## Kiểm chứng (2026-12-14)
- `cargo test --workspace`: pass (host-win 154, usb-link 17, win-ui 41, transport 42, session 34, android-core 20, crypto 11, proto 14, signal-relay 6+2).
- `cargo check --target x86_64-pc-windows-gnu --workspace --all-targets`: pass (0 warnings).
- Gradle `compileDebugKotlin testDebugUnitTest`: pass (thêm `AnnexBParserTest`, `StallDetectorTest`).
- Quét `.unwrap()`/`.expect()` code production trong diff: 0.

## Chưa kiểm trên thiết bị thật
Cần thử trên Tab S10+ / host AMD: IDR đầu tiên hiển thị, không nhảy 60↔120 Hz, USB AOA → ADB không đóng sau 2 s.
