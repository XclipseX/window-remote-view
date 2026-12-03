# Prompt triển khai tối ưu RemoteView 120Hz (dựa trên Deep Research)

> Gửi toàn bộ nội dung trong khung bên dưới kèm file zip/nhánh `claude/urgent-virtual-display` sang Gemini để triển khai code.

```text
Bạn là kỹ sư hệ thống Windows (Rust + Win32/DX11/WASAPI + AMD AMF) và Android (Kotlin). Hãy triển khai các tối ưu hiệu năng đã được xác minh kỹ thuật cho dự án RemoteView trên nhánh `claude/urgent-virtual-display` (repo `/home/antigravity/XclipseX/window-remote-view`) để giảm tải iGPU Radeon 890M, cắt CPU wakeup nền và ổn định frame-pacing 120Hz khi chơi game 3D nặng (ví dụ Genshin Impact 2.8K) mà giữ nguyên chất lượng hình ảnh.

---

### 1. Cắt copy VRAM & bỏ `VideoProcessorBlt` trên iGPU AMD (`capture_win.rs`, `encode/amf.rs`, `encode/amf_ffi.rs`)

**Thực trạng hiện tại:**
- `crates/host-win/src/capture_win.rs`: `DesktopDuplicator::open` tạo `ID3D11Device` nhưng CHƯA bật `ID3D10Multithread::SetMultithreadProtected(TRUE)`. Ở `acquire_frame()`, mỗi frame `AcquireNextFrame` được `CopyResource` sang 2-slot `copy_ring`, rồi gọi `ReleaseFrame()`.
- `crates/host-win/src/encode/amf.rs`: `open_input_path()` luôn ưu tiên `InputPath::Nv12` (`ID3D11VideoProcessor::VideoProcessorBlt` từ BGRA sang NV12), chỉ dùng `InputPath::Bgra` làm fallback — và ngay cả `D3dBgraRing::copy_from` cũng `CopyResource` thêm 1 lần nữa! Tổng cộng tốn 2 lần copy/blit trên VRAM/GFX queue.
- `amf.rs`: `HevcRateControlMethod` đang đặt cứng `HEVC_RC_CBR`.

**Yêu cầu sửa:**
1. **`crates/host-win/Cargo.toml` & `crates/host-win/src/capture_win.rs`:**
   - Thêm feature `Win32_Graphics_Direct3D10` (hoặc interface `ID3D10Multithread` từ `Win32_Graphics_Direct3D11` / `Direct3D10`) và gọi `device.cast::<ID3D10Multithread>()?.SetMultithreadProtected(true)` ngay sau `D3D11CreateDevice` thành công (log warn nếu không cast được, không fail mở capture).

2. **`crates/host-win/src/encode/amf.rs` & `encode/amf_ffi.rs`:**
   - Khi **không cần scale** (`in_size == out_size` và 8-bit SDR — mặc định khi màn ảo khớp thiết bị) và codec là **HEVC**: ưu tiên dùng **Direct BGRA vào AMF** (`AMF_SURFACE_BGRA`) để khối VCN 4.0.5 tự chuyển BGRA -> NV12 nội bộ bên trong ASIC mà KHÔNG qua `VideoProcessorBlt` (không đụng GFX queue).
   - Loại bỏ lần `CopyResource` thừa trong `InputPath::Bgra`: `capture_win.rs` đã đưa ra `sample_tex` nằm trong 2-slot `copy_ring` đã tách khỏi `AcquireNextFrame` và đã `ReleaseFrame()` xong. Vì vậy ở đường `BgraDirect`, truyền thẳng `sample_tex` vào `context.create_surface_from_dx11_native(sample_tex.as_raw())` (chỉ giữ `D3dBgraRing` làm fallback nếu `create_surface_from_dx11_native` từ `copy_ring` lỗi). Nếu cần scale (`in_size != out_size`) hoặc AMF từ chối `AMF_SURFACE_BGRA`, fallback sạch về `InputPath::Nv12` (`VideoProcessorBlt`) như cũ.
   - Thiết lập tường minh dải màu khi dùng `AMF_SURFACE_BGRA` cho HEVC: kiểm tra/thêm hằng số `HEVC_NOMINAL_RANGE` (`HEVC_NOMINAL_RANGE_FULL = 1`), `HEVC_COLOR_PROFILE` / `AMF_VIDEO_ENCODER_HEVC_INPUT_COLOR_PROFILE` (BT.709 / Full Range) trong `amf_ffi.rs` và `amf.rs` để chữ/UI và vùng tối không bị nâng xám (washed out). (Giữ `HEVC_NOMINAL_RANGE_STUDIO` cho đường `AMF_SURFACE_NV12` như hiện tại.)
   - Đổi `HEVC_RATE_CONTROL_METHOD` khỏi `HEVC_RC_CBR`:
     + Thêm trường phân biệt kênh truyền hoặc flag tối ưu vào `EncoderConfig` (ví dụ `reliable_link: bool` hoặc `low_latency_vbr: bool`, cập nhật từ `engine.rs` / `multi.rs` hoặc chọn mặc định `HEVC_RC_PEAK_CONSTRAINED_VBR` khi chỉ USB, `HEVC_RC_LATENCY_CONSTRAINED_VBR` khi có Wi-Fi/LAN).
     + Giữ nguyên các cờ đã tối ưu: `HEVC_PRE_ANALYSIS_ENABLE = false`, `HEVC_RATE_CONTROL_PREANALYSIS_ENABLE = false`, `HevcRateControlSkipFrameEnable = false`, `HEVC_ENABLE_VBAQ = false`, `HEVC_MAX_NUM_REFRAMES = 1`, `HEVC_MAX_LTR_FRAMES = 0`, `HEVC_GOPS_PER_IDR = 0`, không B-frame.
     + Cấu hình `MaxQP` (ví dụ `HevcMaxQP_I` / `HevcMaxQP_P` ~ 36–40 nếu AMF chấp nhận via `set_opt`) và `MinQP` (> 0, ví dụ 12–16) ở mức hợp lý để chữ UI game 2.8K sắc nét nhưng không đốt băng thông khi cảnh tĩnh.

---

### 2. Triệt tiêu ~200 CPU wakeup/s ở `audio_thread` bằng WASAPI Event-Driven (`audio_win.rs`, `engine.rs`)

**Thực trạng hiện tại:**
- `crates/host-win/src/engine.rs` (`audio_thread`) chạy vòng lặp `std::thread::sleep(Duration::from_millis(5))` gọi `LoopbackCapture::poll(&mut pcm)` liên tục 200 lần/giây ngay cả khi hệ thống im lặng.

**Yêu cầu sửa (`crates/host-win/src/audio_win.rs`, `audio.rs`, `engine.rs`):**
1. Nâng cấp `LoopbackCapture` dùng **WASAPI Event-Driven**:
   - Thêm cờ `AUDCLNT_STREAMFLAGS_EVENTCALLBACK` vào `IAudioClient::Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 1_000_000, 0, &fmt, None)` (nếu driver thiết bị trả lỗi khi kết hợp `EVENTCALLBACK`, fallback về chế độ sleep 5ms cũ).
   - Tạo Win32 Event (`CreateEventW`) gắn bằng `client.SetEventHandle(h_audio_event)` trước `client.Start()`.
   - Cài đặt `IMMNotificationClient` (hoặc dùng `RegisterEndpointNotificationCallback` trên `IMMDeviceEnumerator`) để lắng nghe `OnDefaultDeviceChanged(eRender, eConsole, ...)` khi người dùng rút/cắm tai nghe hoặc đổi loa mặc định, kích hoạt một `h_device_change_event` để `LoopbackCapture` tự hủy và mở lại ngay trên thiết bị mới (nếu `audio_device` đang là `None`).
   - Thêm hàm `wait_ready(&self, timeout_ms: u32, stop: &AtomicBool) -> bool` dùng `WaitForMultipleObjects` trên `[h_audio_event, h_device_change_event]` (hoặc timeout ngắn 100ms / wake event khi stop, để `INFINITE` hoặc 500ms an toàn không kẹt stop và đạt ~0–2 wakeup/s khi im lặng hoàn toàn — Android `AudioPlayer.kt` vốn đã hỗ trợ DTX/khoảng lặng theo gap packet).
   - Xử lý sạch `AUDCLNT_E_DEVICE_INVALIDATED` / `AUDCLNT_E_RESOURCES_INVALIDATED` và đóng toàn bộ Win32 `HANDLE` + `UnregisterEndpointNotificationCallback` trong `Drop`.
2. Trong `engine.rs` (`audio_thread`): thay `std::thread::sleep(Duration::from_millis(5))` bằng `cap.wait_and_poll(&mut pcm, &sh.stop)` (giữ tương thích stub non-Windows trong `audio.rs` để `cargo test` trên Linux pass).

---

### 3. Sửa bẫy LTPO `setFrameRate` phía Android (`DisplayLock.kt`, `FramePresenter.kt`, `SessionController.kt`)

**Thực trạng hiện tại:**
- `apps/android/app/src/main/java/com/remoteview/client/render/DisplayLock.kt` đang dùng `Surface.CHANGE_FRAME_RATE_ALWAYS`, và `DisplayLock.setIdle()` liên tục đổi `setFrameRate(60f <-> 120f)` theo trạng thái idle của `FramePresenter`. Theo tài liệu Android 11–17 & thử nghiệm LTPO Samsung (Tab S10+, S26+), gọi lặp `setFrameRate()` hoặc dùng `CHANGE_FRAME_RATE_ALWAYS` kích hoạt chuyển chế độ hiển thị gây giật/rớt khung hình.

**Yêu cầu sửa:**
1. Trong `DisplayLock.kt`:
   - Đổi `CHANGE_FRAME_RATE_ALWAYS` sang `Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS` (API 31+).
   - Chỉ gọi `DisplayLock.applyFrameRate(surface, fps)` **một lần duy nhất** khi khởi tạo Surface hoặc khi cấu hình FPS nguồn thay đổi — KHÔNG gọi `setFrameRate()` lặp lại khi idle/active. Xóa hoặc vô hiệu hóa việc gọi `setFrameRate` trong callback `onIdleChanged` (nếu `FramePresenter` có callback `onIdleChanged` nối tới `DisplayLock.setIdle`, hãy kiểm tra và gỡ bỏ phần hạ `setFrameRate`, vẫn giữ `DisplayLock.lockHighestRefresh(activity)`).

---

### 4. Kiểm tra & bàn giao bắt buộc
1. Chạy `cargo test --workspace` và `cargo clippy --workspace --all-targets -- -D warnings` đảm bảo **0 lỗi, 0 warning**.
2. Kiểm tra build Android (`./gradlew testDebugUnitTest` hoặc `/tmp/gradle-8.14/bin/gradle -p apps/android testDebugUnitTest --no-daemon`).
3. Ghi lại chi tiết thay đổi & giả định vào `docs/vault/sessions/` và cập nhật `docs/vault/00-Index.md`.
4. Commit và push lên nhánh `claude/urgent-virtual-display`, xác nhận GitHub Actions CI **xanh 5/5** (`rust`, `wdi`, `android`, `windows-app`, `publish`) trước khi báo cáo kết quả.
```
