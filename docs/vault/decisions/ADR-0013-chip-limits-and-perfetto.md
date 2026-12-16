---
type: adr
status: accepted
date: 2026-12-06
---
# ADR-0013: Giới hạn chip độc lập + Perfetto trong app + giới hạn encoder laptop

## Bối cảnh
Cần biết giới hạn giải mã/hiển thị thật của Tab S10+ (Dimensity 9300+, MTK VDEC, API 37) và S26+ (Exynos 2600 MFC, API 36), và có timing mức Perfetto trong app. Benchmark cũ (`HostBench`, `StressRunner`) cần laptop hoặc chỉ đo một cấu hình.

## Quyết định
- **Android `bench/ChipScreen.kt` (vào từ trang Kiểm tra giới hạn)**: không cần laptop.
  - Clip: `ChipClips` vẽ mẫu chuyển động mạnh bằng EGL/GLES2 vào `createInputSurface()` của encoder HW (HEVC, H.264, AV1 nếu có), 3 s @60 fps, IDR mỗi 2 s, bitrate ~0,25 bpp/pixel/khung (kẹp theo encoder, tối đa 300 Mbps), cache trong `filesDir/chipclips`. Kích thước không hỗ trợ (`isSizeSupported`) thì bỏ qua.
  - Đo (`ChipTest.kt`): mỗi decoder HW (cả `.lowlatency` và thường) x (có/không khóa tier của app) x clip: throughput không render (ImageReader) -> fps tối đa + độ trễ queue->output p50/p95/p99; realtime 60/90/120/144/165/240 fps ra SurfaceView -> fps ra, tick lỡ, khung trễ (>2 chu kỳ), "giữ nhịp" = fps>=95% đích, lỡ<=2%, trễ<=5%. Mức cao hơn mức đã trượt (hoặc >1,25x throughput) tự bỏ qua. Ghi nhiệt (status+headroom), tần số từng nhân CPU (sysfs, "n/a" nếu bị chặn), dòng pin; dừng sớm khi nhiệt >= SEVERE.
  - Khả năng khai báo ghi kèm: `areSizeAndRateSupported`, `getAchievableFrameRatesFor`, performance points (API 29+).
  - Báo cáo `.md` + `.json` trong `getExternalFilesDir/bench-chip`, nút chia sẻ (FileProvider `cache/share`), tự gửi `bench-chip-<device>.md` qua `nativeUploadLog` nếu đang có phiên, hoặc nút gửi lại sau.
- **Perfetto**: `perf/RvTrace.kt` (async section theo cookie = pts) tại `rv.jni_submit` (SessionController.submitFrame), `rv.queue_input`, `rv.decode` (queueInputBuffer -> onOutputBufferAvailable), `rv.present` (output -> releaseOutputBuffer render, gồm chờ Choreographer), `rv.release`, counter `rv.datagram_bytes` (đường USB/ADB Kotlin; datagram Wi-Fi/LAN nhận ở Rust nên không thấy). Khi không ghi trace chỉ tốn một lần `Trace.isEnabled()` (API 29+, dưới đó no-op). `<profileable android:shell="true"/>` để `adb shell perfetto` thấy mốc của bản release.
  - `perf/PerfettoCapture.kt`: `ProfilingManager.requestProfiling(PROFILING_TYPE_SYSTEM_TRACE, ...)` (API 35+), kết quả chép sang `cache/share` để chia sẻ; không khả dụng/giới hạn tần suất -> hiện mã lỗi + lệnh adb. Nút ở màn Chip và ở HUD phiên stream.
- **Host `encode_limits.rs` + GUI trang Benchmark**: AMF mã hóa texture BGRA tổng hợp (4 khung nhiễu luân phiên), cùng `AmfEncoder` của stream (không đổi preset/profile/độ sâu pipeline), HEVC/H.264 x 6 độ phân giải: throughput + p50/p95 (submit->output) và mức 60..240 fps giữ nhịp. AV1 chỉ thăm dò tạo component `AMFVideoEncoder_AV1` (đường stream chưa có AV1).

## Hệ quả / hạn chế
- Kotlin chưa biên dịch được trong môi trường này (CI Android sẽ biên dịch); đã dùng API công khai và bọc SDK_INT.
- Hằng khóa `KEY_DURATION_MS` / `KEY_BUFFER_SIZE_KB` của ProfilingManager viết literal (tránh lỗi biên dịch nếu tên hằng khác); nếu hệ thống bỏ qua, trace dùng thời lượng mặc định.
- Realtime ra SurfaceView cỡ cố định (180 dp) nên chi phí scale của compositor không bằng toàn màn hình: số "giữ nhịp" là cận trên của đường decode, không phải kết luận về hiển thị 144/165/240 Hz (màn hình bị giới hạn bởi refresh thực: xem dòng refreshHz).
- Phần Windows (encode_limits) chỉ mới `cargo check` cho windows-gnu, chưa chạy trên máy có AMD.
