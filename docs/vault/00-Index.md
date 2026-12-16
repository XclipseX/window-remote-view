---
type: index
updated: 2026-12-16
---
# Project Index (Map of Content)

> AI agents: read this note first, then the latest note in sessions/.

## Architecture

## Decisions
- [[decisions/ADR-0002-large-frames]] – protocol v2, FEC theo block
- [[decisions/ADR-0003-sudovda-virtual-display]] – RemoteView tự tạo màn hình ảo (SudoVDA), hết màn đen khi không có TeamViewer
- [[decisions/ADR-0004-system-service-lock-screen]] – dịch vụ SYSTEM `RemoteViewSvc` để xem/điều khiển màn hình khóa
- [[decisions/ADR-0005-native-amf-and-telemetry]] – AMD AMF DX11 gốc, OpenH264 đa slice, đo RTT/decode_ms, LAN UDP + discovery, SendSAS, tray/icon/SHA-256
- [[decisions/ADR-0006-always-on-boot-daemon]] – `RemoteViewSvc` tự chạy ngay từ Winlogon lúc boot, `%ProgramData%` dùng chung, bền bỉ chuyển desktop/sleep-wake, Android tự attach & reconnect tức thì
- [[decisions/ADR-0007-service-self-update]] – dịch vụ SYSTEM tự cài lại SudoVDA và tự cập nhật từ GitHub Release (SHA-256), chạy từ Program Files, UAC chỉ lần đầu
- [[decisions/ADR-0008-usb-and-wifi-simultaneous]] – `--both`: USB + Wi-Fi/LAN cùng lúc, một pipeline encode fan-out tới 2 client (mặc định của GUI và dịch vụ)
- [[decisions/ADR-0010-capture-nv12-direct-no-bgra-copy]] – capture đổi thẳng bề mặt DXGI sang NV12 (bỏ CopyResource BGRA), màu BT.709 limited nhất quán, game_priority
- [[decisions/ADR-0011-in-app-benchmark]] – trang Benchmark một nút: đo host + Android theo pha, A/B, báo cáo md/json, gợi ý quyết định OPT-xx
- [[decisions/ADR-0013-chip-limits-and-perfetto]] – Giới hạn chip độc lập (Android), mốc Perfetto `rv.*` + ProfilingManager, giới hạn encoder laptop
- [[decisions/ADR-0015-amf-dedicated-drain-thread]] – tách luồng `rv-amf-drain` lấy output AMF độc lập khỏi nhịp capture/submit, hết độ trễ hai đỉnh ở Balanced/Turbo
- [[decisions/ADR-0014-frozen-block-resilience-and-gpu-sync-default]] – tự chữa khối đứng hình (IDR theo gap cả USB, intra refresh AMF, IDR định kỳ dự phòng) + `RV_GPU_SYNC` mặc định tắt
- [[decisions/ADR-0009-auto-keyboard-text-focus]] – host phát hiện ô nhập chữ (UIA/caret) -> Android tự bật bàn phím (hệ thống+thanh phím / RemoteView / Windows OSK)

## Known bugs / gotchas
- [[bugs/2026-12-14-black-screen-h264-fallback-no-idr-60-120hz-loop]] – màn đen: AMF bị chặn vĩnh viễn, thiếu CSD/IDR in-band, vòng lặp LTPO 60↔120 Hz, USB AOA đóng sau 2 s; xem [[sessions/2026-12-14]]
- Tab S10+ Android 17 không bật được USB tethering
- [[bugs/2026-11-27-low-fps-timer-sw-decoder]] – tối ưu FPS 120 Hz (timer 1ms, tách vòng lặp session, AMF/MF speed, SudoVDA 120Hz, FramePresenter, xuất log GUI)
- [[bugs/2026-11-30-service-wedge-boot-disable-black-video-touch-flood]] – service supervisor treo, Dừng tắt boot, Android không IDR, touch flood

- [[bugs/2026-11-30-gui-service-version-skew-idle-fps]] – GUI mới + dịch vụ cũ từ chối `--idle-fps` -> vòng lặp restart; parser bỏ qua cờ lạ, GUI hiện lỗi thật, tự cập nhật dịch vụ
- [[bugs/2026-12-04-lan-wifi-recv-loop-firewall-beacon]] – Wi-Fi/LAN không chạy: recv loop chết vì WSAECONNRESET, firewall check UTF-16, beacon 1 card, không timeout/IDR/FEC/pacing
- [[bugs/2026-12-04-amf-color-profile-constant]] – hằng FULL_709 sai (4≠7) và lỗi màu bị nuốt
- [[bugs/2026-12-06-tearing-gpu-hazards]] – xé hình ngang khi chơi game: thiếu chờ GPU trước ReleaseFrame/AMF, ring ghi đè khi AMF còn đọc; sửa bằng `RV_GPU_SYNC` + lease slot; bench tear
- [[bugs/2026-12-06-lan-touch-forced-to-mouse]] – qua LAN cảm ứng bị khóa thành chuột vì `DirectTouchMapper` kiểm tra `usbDisplay`
- [[bugs/2026-12-06-winlogon-keyboard-access-denied-and-osk]] – không gõ được mật khẩu trên Winlogon (`SendInput 0/1` `os error 5`, thiếu helper `winsta0\winlogon`, `TabTip/OSK` trên secure desktop)
- [[bugs/2026-12-06-amf-bimodal-latency-power-modes]] – Balanced/Turbo encode nhanh hơn Silent (~5.2 ms) nhưng tụt 15–20 fps và hai đỉnh 16–20 ms do `QueryOutput` gắn nhịp capture; sửa bằng `rv-amf-drain` + pha A/B `gradient/G`
- [[bugs/2026-12-06-frozen-block-reference-corruption]] – khối hình đứng yên trong khi phần còn lại chạy: mất/bỏ khung P không ép IDR (host kênh đầy, client USB tắt phát hiện gap, Android bỏ khung im lặng); sửa + intra refresh + bộ đếm
- [[bugs/2026-11-30-keys-not-typing]] – không gõ được phím: key-up rơi => modifier dính, textfocus SetThreadDesktop 0xAA, log `input: key:`
- [[bugs/2026-11-30-external-keyboard-not-detected]] – bàn phím rời không nhận: lệch phiên bản (build cũ), log thiết bị + phân loại; bong bóng bàn phím

- [[bugs/2026-12-09-usb-aoa-2d01-driver-ok-false-positive-and-adb-fallback]] – USB AOA `18D1:2D01` (bật Gỡ lỗi USB) báo `Input/Output Error`/`Access denied`, GUI tưởng `driver_ok=true`, dự phòng ADB reverse lệch kênh

## Recent sessions
- [[sessions/2026-12-16]] (triển khai Virtual Microphone GĐ1 MVP: `rv-proto` v2 mic opcodes/flags, `sonora` AEC3 + `MODE_NORMAL`, Android FGS + `MicCapture`/`AudioRouteMonitor`, Windows `VirtualMicSink`/`WasapiCableSink` + `device_guard` + Jitter/Drift/Failover, UI `Micro Android` trong `win-ui`)
- [[../handoff/11-PROMPT-GEMINI-VIRTUAL-MIC-MVP]] – prompt triển khai GĐ1 Virtual Microphone Android → Windows 11 (VB-CABLE + `sonora` AEC3 + `libopus` + `device_guard`, dựa trên [[../handoff/10-PROMPT-DEEP-RESEARCH-ANDROID-MIC]])
- [[sessions/2026-12-14]] (sửa màn đen 0 khung giải mã: bỏ chặn vĩnh viễn AMF HEVC, chèn CSD Annex-B in-band vào mọi IDR + quét NAL `is_key`, cắt vòng lặp LTPO 60↔120 Hz & cập nhật rate tại chỗ, epoch gating + ReplayWindow 4096, cố định ADB reverse listener + AOA `MI_00`, tối ưu Zero-GPU-Impact)
- [[sessions/2026-12-09]] (sửa lỗi USB AOA `18D1:2D01` thiếu WinUSB `MI_00` + tự dự phòng ADB reverse trên Android)
- [[sessions/2026-12-06]] (giới hạn chip + Perfetto + giới hạn encoder; boot GUI/khay + worker boot cùng cài đặt; đánh giá Deep Research; benchmark trong ứng dụng; dịch vụ cũ tự cập nhật; bench #2: nguyên nhân 1% low, AMF depth, LTPO; xé hình: sync GPU + lease + bench tear)
- [[sessions/2026-12-04]] (review tối ưu: Android CPU/GC/ADPF/LTPO/decoder, Wi-Fi/LAN, host perf)
- [[sessions/2026-12-03]] (AMF Direct BGRA + WASAPI + LTPO; fix LAN/Firewall/Watchdog kép; cải tiến idle_fps -> FPS sàn tối thiểu)
- [[sessions/2026-12-01]] (Always-On SCM non-crash restart, dừng worker trước exit, SHA256SUMS GUI, 4 lỗi High Android)
- [[sessions/2026-11-30]] (service treo, Dừng tắt boot daemon, Android tự phục hồi hình, touch flood)
- Bàn giao Gemini: [[../handoff/01-BAO-CAO-BAN-GIAO]]
- [[sessions/2026-11-27]] (màn ảo SudoVDA, dịch vụ SYSTEM, AMD AMF gốc, OpenH264 đa slice, RTT/decode HUD, LAN UDP, tối ưu FPS 120Hz)
- [[sessions/2026-11-26]] (USB auto-pair, single exe)
- [[../handoff/05-DANH-GIA-DEEP-RESEARCH]] – triage Gemini Deep Research tối ưu tài nguyên
- [[sessions/2026-12-06]] — boot: khay luôn có, cài đặt worker boot = GUI ([[bugs/2026-12-06-boot-no-tray-and-boot-worker-settings-drift]])
- [[bugs/2026-12-06-service-not-self-updating-bench-unknown-cmd]] — dịch vụ bản cũ không tự cập nhật (unknown cmd bench)
- [[bugs/2026-12-06-encode-sync-throttle-static-fps-bench-hints]] — encode đồng bộ giới hạn FPS, static 73 fps, gợi ý bench sai; [[decisions/ADR-0012-amf-pipelined-submit]]
- [[sessions/2026-12-06]] — xác minh+áp dụng fix Gemini (view cache, no-op skip, MTK timeout, QP, `dump_bitstream.txt`/`RV_DUMP_BITSTREAM`)
