# Prompt Gemini Deep Research: tối ưu CPU/GPU/băng thông RAM/điện năng/băng thông mạng/độ trễ cho RemoteView

Dán phần dưới vào Gemini Deep Research. Code: nhánh `claude/urgent-virtual-display` (commit 3520180). Số "đo" từ vault; số "tính" suy ra từ code.

---

## VAI TRÒ VÀ MỤC TIÊU

Bạn là kỹ sư hệ thống video thời gian thực (Windows graphics/AMD AMF/Android MediaCodec/mạng). Hãy nghiên cứu sâu, có dẫn nguồn, để tìm thêm cách GIẢM tài nguyên (CPU, GPU, băng thông bộ nhớ, điện năng/nhiệt, băng thông mạng, độ trễ) của dự án RemoteView (mô tả bên dưới) MÀ KHÔNG đổi profile/preset của bộ mã hóa và KHÔNG làm giảm chất lượng hình. Trả lời bằng tiếng Việt, dạng bảng ưu tiên, kèm bằng chứng và nguồn.

## RÀNG BUỘC CỨNG (chủ dự án cấm vi phạm)

1. Giữ nguyên AMF HEVC: Usage ULTRA_LOW_LATENCY, QualityPreset SPEED, Profile Main, không B-frame. Không đề xuất đổi sang BALANCED/QUALITY, không bật pre-analysis/VBAQ như một "giải pháp" (chỉ được nêu để so sánh và loại).
2. Không giảm chất lượng cảm nhận: không hạ độ phân giải, không hạ fps mục tiêu khi có chuyển động, không nâng QP trần, không 4:2:0 -> thấp hơn. Thay đổi phải "miễn phí" về hình hoặc tốt hơn.
3. Chỉ các tính năng AMF/Windows/Android có thật và dùng được trên Radeon 890M (VCN 4.0.5), Windows 11, Android 17. Nếu một API chỉ có ở GPU rời hoặc driver mới, nói rõ.

## PHẦN CỨNG VÀ HỆ ĐIỀU HÀNH

- Host: ASUS Vivobook S14 OLED, Ryzen AI 9 HX 370, iGPU Radeon 890M (RDNA 3.5, VCN 4.0.5), LPDDR5X dùng chung CPU/GPU, Windows 11. Panel laptop hỏng nên máy chạy dựa hoàn toàn vào màn hình ảo; vừa stream vừa chơi game trên chính iGPU này.
- Client chính: Galaxy Tab S10+ (Dimensity 9300+, màn 2800x1752 @120 Hz LTPO, Android 17, decoder `c2.mtk.hevc.decoder.lowlatency`). Client phụ: Galaxy S26+ (Exynos 2600, `c2.exynos.*`).

## PIPELINE HIỆN TẠI (đã xác minh trong code)

### Màn hình ảo và dịch vụ
- Driver IddCx SudoVDA (`Root\SudoMaker\SudoVDA`, IOCTL ADD/REMOVE/WATCHDOG) tạo monitor ảo đúng kích thước client (2800x1752@120, có snap về 2560x1600 trong một số cấu hình). Điều khiển qua `sudovda.rs`/`vdisplay.rs`.
- Dịch vụ SYSTEM `RemoteViewSvc` chạy từ Winlogon lúc boot, bám theo desktop (Winlogon/Default), nhờ đó xem và điều khiển được cả màn hình khóa; GUI/khay chỉ là lớp điều khiển, worker dùng chung cài đặt.

### Capture
- DXGI Desktop Duplication (`capture_win.rs`). Từ ADR-0010: VideoProcessor (D3D11 Video) đổi thẳng texture của duplication BGRA -> NV12 (BT.709 limited), vòng 4 texture NV12 căn 64x16; không còn `CopyResource` BGRA mỗi khung (đường BGRA 2 slot chỉ là dự phòng nếu `CreateVideoProcessorInputView/Blt` lỗi). Chỉ giữ NV12 7,4 MB làm `last_frame`.
- Bỏ `GetFrameDirtyRects` mỗi khung (chỉ đọc TotalMetadataBufferSize); present không đổi vùng nào thì bỏ qua (mỗi khung thứ 30 vẫn giao). Khi màn hình tĩnh, lặp `last_frame` theo sàn FPS (idle FPS floor, mặc định cấu hình được; 0 = keepalive 1 fps); khi có chuyển động chạy đủ fps mục tiêu. Con trỏ gửi riêng (không nướng vào video).
- `game_priority` mặc định bật: `IDXGIDevice::SetGPUThreadPriority(-3)` cho thiết bị capture/convert, EcoQoS cho luồng nền (devices/textfocus), `timeBeginPeriod(1)`, luồng video/session priority HIGHEST.
- Chi phí tính: BGRA 2800x1752 = 19,6 MB, NV12 = 7,4 MB; ở 120 fps VideoProcessor đọc ~2,35 GB/s, ghi NV12 ~0,9 GB/s, AMF đọc ~0,9 GB/s.

### Mã hóa (AMF HEVC gốc qua FFI, `encode/amf.rs`, nạp `amfrt64.dll`, DX11)
- Usage ULTRA_LOW_LATENCY (LowLatencyMode=true), QualityPreset SPEED, Profile Main, không B-frame, `MAX_NUM_REFRAMES=1`, GOP = fps*10 (kẹp 60..1200) với `GOPS_PER_IDR=0`: không IDR định kỳ, IDR khi client xin (PLI) qua `FORCE_PICTURE_TYPE`; header chèn theo IDR; filler data tắt; pre-analysis và VBAQ tắt.
- Rate control: USB (`reliable_link`) = PEAK_CONSTRAINED_VBR với peak = 1,25x target; LAN = LATENCY_CONSTRAINED_VBR; không chấp nhận thì lùi về CBR. VBV = max(bitrate/4, 4 khung, 512 kbit) (~250 ms). `MaxAUSize` = bitrate/fps x 6 (USB) hoặc x 4 (LAN), kẹp 400 kbit..100 Mbit. QP: MinQP I/P = 14, MaxQP_I = 36, MaxQP_P = 38. `FRAME_RATE` của rate control đổi động theo fps đo được (bội 5, tối thiểu 30) không cần init lại. Đổi bitrate trực tiếp (target/peak/VBV/MaxAU) không tạo lại encoder.
- Công thức bitrate: B = 0,8 x (45/0,8)^(s^0,9) x (W*H/1920x1080)^0,75 x (fps/60)^0,55 x k_codec (HEVC 0,65), s=(quality-1)/99, quality mặc định 80 (GUI có Auto/Sharp). Khoảng 47 Mbps cho 2800x1752@120 q85, ~56 Mbps Sharp 60 fps (tính). LAN có AIMD hạ xuống tối thiểu 30% mục tiêu.
- Màu: BT.709 limited ở mọi đường, primaries/transfer/matrix = BT.709, VUI đọc lại từ SPS để kiểm. Dự phòng: AMF H.264 -> Media Foundation HEVC/H.264 phần cứng (D3D rồi SysMem, `mf.rs`) -> OpenH264 đa slice nhiều luồng (`openh264_mt.rs`). Chuỗi ưu tiên: AmfHevc, AmfH264, MfHevcHw, MfH264Hw, OpenH264. Không có encoder AV1 trên host.

### Truyền tải (protocol v2)
- Gói ngoài + lớp trong; mã hóa Noise (`snow`): `Noise_XX_25519_ChaChaPoly_BLAKE2s`, biến thể XXpsk3 và IK; USB dùng serial AOA làm OTP; LAN dùng mã ghép nối. Dữ liệu sau bắt tay dùng ChaCha20-Poly1305 cho mỗi datagram.
- Video: header 20 byte (frame_id, capture_ts_us, codec_flags, block_idx/count, shard_idx, data_k, parity_m, len), shard tối đa 1150 byte payload (tránh phân mảnh IP), khung chia thành khối FEC Reed-Solomon (`reed-solomon-simd`) tối đa 64 shard dữ liệu/khối, tối đa 255 khối/khung. Audio Opus LowDelay 10 ms (WASAPI loopback, 48 kHz stereo).
- USB AOA (`usb-link`): host dùng libusb/WinUSB (`rusb`) mở accessory VID 18D1 PID 2D00/2D01, bulk IN/OUT, framing `u32 BE length | payload` (record tối đa 64 KiB), luồng ghi gộp các record đến ~32 KiB mỗi lần ghi (khớp ring DMA f_accessory 2x16 KiB), hàng đợi ghi 1024 record, bộ đệm đọc 64 KiB. Tab S10+ không bật được USB tethering nên AOA là đường chính.
- LAN UDP cổng 47800: beacon discovery mỗi 5 s theo từng card mạng; socket tắt SIO_UDP_CONNRESET; SO_SNDBUF/SO_RCVBUF được tăng (client Android RCVBUF 4 MiB); DSCP EF (TOS 0xB8, nhiều máy Windows bỏ qua nếu thiếu chính sách QoS). Hàng đợi pacing riêng (`lanpace.rs`): token bucket với tốc độ 4x bitrate kẹp 160..600 Mbps, tối đa ~4096 gói video xếp hàng (vứt gói cũ), control/audio không bị trễ. AIMD (`RateCtl`): hạ xuống 80% khi mất >=1,5% khung hoặc RTT > max(3x min, min+40 ms), cách nhau >=1,5 s; tăng +5% sau 4 phản hồi sạch và >=4 s; sàn 30%. FEC: sàn 2% mất giả định từ đầu (bỏ sau 10 phản hồi sạch), tỉ lệ parity = loss*2+5% (kẹp 5..50%); client xin IDR khi mất khung/nhảy frame_id; host có lưới an toàn IDR cho LAN.
- `--both`: USB và LAN cùng lúc, MỘT pipeline capture+encode, fan-out tới 2 client (ADR-0008).

### Android (Rust JNI + Kotlin)
- Lõi Rust (`rv-android-core`): worker hướng sự kiện (đã bỏ polling 2 ms), nhận UDP/USB, giải mã gói, chuyển khung qua direct ByteBuffer (không copy), gửi FeedbackStats mỗi 1 s (RTT, mất gói, kbps, decode_us).
- `LowLatencyDecoder`: MediaCodec HEVC, `KEY_LOW_LATENCY=1`, `KEY_PRIORITY=0`, `KEY_LATENCY=1` (bậc đầu), color standard BT.709/transfer SDR/range khai báo; thang bậc theo hãng: MediaTek (`vendor.mtk.vdec.cpu.boost.mode=1`, `buffer.fetch.timeout.ms=2`, `bq.guard.interval.time=2`, tắt toàn bộ `vendor.mtk.ext.vdec.vpp.*`, `vendor.low-latency.enable`), Exynos (`vendor.rtc-ext-dec-low-latency.enable`, `output-queue-depth=2`, `sec-dec-output.delay=0`, KHÔNG đặt OPERATING_RATE), Qualcomm có bộ khóa riêng; khóa vendor lọc bằng `getSupportedVendorParameters`; codec ở thread `rv-codec` URGENT_DISPLAY.
- Trình chiếu: SurfaceView, MediaCodec render thẳng vào Surface (directPresent), Choreographer chỉ ở chế độ phụ; `Surface.setFrameRate(fps, DEFAULT, CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS)` gọi một lần; ghim `preferredDisplayModeId` 120 Hz có điều kiện, bỏ ghim khi rảnh để LTPO hạ tần số. ADPF `PerformanceHintManager` đăng ký các luồng thật (`rv-codec`, `rv-session`, `rv-udp-recv`), đóng khi không có khung >1,5 s. Âm thanh: Opus (MediaCodec) -> AudioTrack LOW_LATENCY.
- Input: cảm ứng/bút theo sự kiện, heartbeat giữ-chạm 16 ms phía host (MIN_MOVE_INTERVAL 3 ms), phát hiện ô nhập chữ (UIA) để tự bật bàn phím; SendSAS.

### Số đo thực tế đã có
- USB, `2560x1600@120`: AMF HEVC `enc` median 0,6 ms (đỉnh 3,7-3,8 ms), 119-120 fps bền vững, peak 120,7 fps; `decode` median ~8,8 ms (4,9-17,1 ms); `RTT` median 3,4 ms (2,4-3,1 ms ở lần khác); `low1` 48-56 fps; 0 warn/error. Đo trước ADR-0010; CHƯA đo băng thông RAM, mức GPU engine (3D/Video Processing/Copy/Video Encode), công suất Tab, hay hiệu năng game cùng lúc.

## CÂU HỎI NGHIÊN CỨU (trả lời từng câu, có nguồn)

### A. Capture/convert và zero-copy trên host
1. VideoProcessor đọc trực tiếp texture duplication có thật sự là đường rẻ nhất? So sánh với: (a) để AMF nhận BGRA và tự đổi (`AMF_VIDEO_ENCODER_HEVC_INPUT...` / AMFVideoConverter), (b) compute shader tự viết BGRA->NV12 dùng chung quyền GPU, (c) `IDXGIOutput5::DuplicateOutput1` với định dạng NV12 trực tiếp nếu có. Engine nào trên 890M chạy bước này (3D, compute, hay khối VPE/"Video Processing")? Hệ quả với tranh chấp băng thông LPDDR5X.
2. Đưa surface sang AMF không copy: `AMFContext::CreateSurfaceFromDX11Native` / surface chia sẻ `D3D11_RESOURCE_MISC_SHARED_NTHANDLE`, keyed mutex, so sánh với vòng 4 texture hiện tại. Có cách nào để VideoProcessor ghi thẳng vào surface do AMF cấp (tránh một lần copy nội bộ)?
3. Mã hóa theo vùng thay đổi: dùng dirty rects/move rects của DXGI để (i) bỏ chuyển đổi các vùng không đổi (partial VideoProcessor Blt với source/dest rect), (ii) ánh xạ sang ROI/QP map của AMF (`AMF_VIDEO_ENCODER_HEVC_ROI_...`, PA-less) để vùng tĩnh dùng QP cao hơn hoặc skip block, mà KHÔNG đổi preset. AMF HEVC trên VCN 4.0.5 có hỗ trợ ROI map, skip frame (`AMF_VIDEO_ENCODER_HEVC_SKIP_FRAME`?), hoặc "static-region" hint chưa?
5. Phía driver IddCx: SudoVDA có thể cấp trực tiếp swapchain/frame cho tiến trình của mình (IddCxSwapChainReleaseAndAcquireBuffer, IDD "direct capture"), bỏ Desktop Duplication và/hoặc bớt một lần DWM compose? Chi phí so với DXGI DD; Sunshine/Apollo, Parsec VDD làm gì; ảnh hưởng tới Winlogon/UAC desktop; IddCx mới (Windows 11 24H2/25H2) có gì.
6. GPU scheduling với game: tác dụng thực của `SetGPUThreadPriority`, HAGS (hardware-accelerated GPU scheduling) trên iGPU AMD, mức ưu tiên hàng đợi VCN so với 3D; có cách nào cô lập để encode không làm giật game (và ngược lại)?

### B. Tính năng AMF trong cùng preset
8. Trong cùng preset SPEED, các tùy chọn nào của AMF HEVC có sẵn và an toàn: Intra Refresh (thay IDR khi mất gói), Long-Term Reference (LTR) để phục hồi không cần IDR, `AMF_VIDEO_ENCODER_HEVC_SLICES_PER_FRAME`/tile (giảm độ trễ), `MaxNumRefFrames`, `LowLatencyInternal`, `CAP_` truy vấn khả năng của VCN 4.0.5. Ước lượng lợi ích từng mục; mục đòi đổi preset thì loại.

### C. Truyền tải
11. USB AOA: giới hạn thực tế của bulk endpoint (USB 2.0 480 Mbps vs USB 3.x SuperSpeed trên Tab S10+, kích thước gói 512/1024, f_accessory.c, `RX_REQ_MAX`, `BULK_BUFFER_SIZE`), WinUSB overlapped I/O nhiều transfer đang bay (queue depth), kích thước transfer tối ưu, bỏ framing 4 byte hay dùng ZLP, độ trễ lịch trình microframe; so sánh ADB reverse/TCP, RNDIS, scrcpy.
12. Wi-Fi 6/6E/7 cho UDP thời gian thực: kích thước gói tối ưu (1150 byte payload hiện tại vs ~1400, A-MPDU/A-MSDU), pacing/token bucket, WMM AC_VI/AC_VO và DSCP trên Windows (QoS policy bắt buộc, `qWAVE`, `SO_PRIORITY`/`IP_TOS` có hiệu lực không), power-save của radio Tab (`WifiManager.WifiLock` WIFI_MODE_FULL_LOW_LATENCY, Android 10+), băng 5/6 GHz, MLO của Wi-Fi 7, độ trễ lịch trình AP, GSO/USO (UDP segmentation offload) trên Windows 11 để giảm CPU gửi (WSASendMsg + UDP_SEND_MSG_SIZE).
13. FEC: tham số Reed-Solomon hợp lý cho mô hình mất gói của Wi-Fi (burst), khối nhỏ vs lớn, FEC theo khung vs liên khung (streaming codes, RaptorQ), kết hợp NACK/ARQ có giới hạn thời gian, nên bật parity chọn lọc chỉ cho IDR; phản hồi mất gói theo shard.
14. Mã hóa: chi phí ChaCha20-Poly1305 mỗi datagram trên Ryzen AI 9 (SIMD) và trên Android (Dimensity: ARMv9 NEON/SVE2; có AES-GCM phần cứng nhanh hơn không), tổng CPU ở 50-100 Mbps; AES-GCM phần cứng, `ring`/`aws-lc-rs`; trên USB có thể bỏ mã hóa video sau xác thực không, rủi ro?

### D. Android
15. Độ trễ giải mã/trình chiếu: Dimensity 9300+ decoder `c2.mtk.hevc.decoder.lowlatency` 7-10 ms có thể xuống thấp hơn không (tiêu chí `KEY_LOW_LATENCY` thật sự làm gì trên MTK, số lượng DPB, `vendor.mtk.vdec.*` khác, `KEY_OUTPUT_REORDER_DEPTH`/`vendor.*output-delay`)? Exynos 2600 tương tự. Có thể khóa tối ưu bằng `MediaCodec.setParameters` hoặc `AMEDIAFORMAT_KEY_*` NDK (`AMediaCodec`) trực tiếp từ Rust để bỏ vòng JNI?
16. Hiển thị: `SurfaceControl.Transaction.setFrameRate`/`setFrameTimeline`, `ASurfaceTransaction_setDesiredPresentTime`, `AChoreographer_postVsyncCallback`, `Surface.setFrameRate` kèm `setFrameRateCategory` (API 35/36), `FRAME_RATE_COMPATIBILITY_FIXED_SOURCE` đối với video, cơ chế "VRR/ARR" của Android 16/17; cách tránh ép 120 Hz khi nội dung tĩnh mà không tăng độ trễ khi có chuyển động (LTPO 1-120 Hz); presentation mode (MediaCodec `releaseOutputBuffer(index, timestampNs)` với thời điểm vsync) để giảm 1 khung độ trễ.
17. Điện năng/nhiệt: ADPF (`PerformanceHintManager`, `CpuHeadroom`/`GpuHeadroom` API 36, `reportActualWorkDuration`, hints `setPreferPowerEfficiency`), `Thermal API` (`getThermalHeadroom`), lõi nào chạy luồng nhận UDP/giải mã (affinity, EAS), `WifiLock`, `PowerManager` low-latency; mức tiêu thụ điển hình khi stream 120 Hz trên Tab S10+.

### E. So sánh với các dự án khác
20. Sunshine/Apollo + Moonlight, Parsec, Steam Remote Play/Link, spacedesk, Duet Display, scrcpy, Microsoft RDP (AVC444), AMD Radeon Link: với mỗi cái, nêu cụ thể điều họ làm tốt hơn RemoteView về capture zero-copy, mã hóa theo vùng, ARQ/FEC, pacing, giải mã client, trình chiếu, điện năng (2024-2026). Đặc biệt: Sunshine trên AMD AMF (tùy chọn `amd_*`, đường capture WGC/DDX, `ddapi`), Moonlight-Android/Qt (hàng đợi giải mã, `vendor.*`), scrcpy (v3 `--video-codec-options`, `KEY_LOW_LATENCY`, `KEY_MAX_B_FRAMES`), Parsec "BUD".

## YÊU CẦU ĐỊNH DẠNG KẾT QUẢ

1. Tóm tắt điều hành 8-12 dòng: 5 việc nên làm trước.
2. Bảng ưu tiên (mỗi dòng một đề xuất), cột: Mã | Đề xuất | Tầng (host/mạng/Android) | Tiết kiệm kỳ vọng (CPU %, GPU engine, GB/s RAM, mW, Mbps, ms; ghi rõ khoảng và độ tin cậy) | Bằng chứng/nguồn (URL, tài liệu AMD AMF, tài liệu Microsoft/Android, mã nguồn, bài báo; phân biệt "đo", "tài liệu", "suy luận") | Phác thảo triển khai (API cụ thể, hàm, cờ, tên property AMF) | Rủi ro/điều kiện (driver, thiết bị, hồi quy chất lượng) | Công sức (S/M/L).
3. Mục riêng "Loại bỏ vì vi phạm ràng buộc" (đề xuất hay gặp nhưng cần đổi preset/giảm chất lượng) và "Không khả thi trên 890M/MTK/Exynos".
4. Mục "Phép đo cần làm trên máy thật" với công cụ cụ thể (Task Manager GPU engines, GPUView/WPA, PresentMon, AMD uProf, Perfetto, `dumpsys SurfaceFlinger`, power rail) để kiểm chứng từng đề xuất trước khi code.
5. Nêu rõ điều KHÔNG chắc chắn, đừng bịa tên property AMF: nếu không tìm thấy trong header AMF (`VideoEncoderHEVC.h`) hay tài liệu chính thức, hãy ghi "chưa xác minh".
