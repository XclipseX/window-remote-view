# Prompt cho Gemini: Triển khai Virtual Microphone (Android Mic → Windows 11, Giai đoạn 1 — MVP)

Bạn đang làm việc trên repo `XclipseX/window-remote-view`, nhánh `claude/urgent-virtual-display` (baseline commit `631e93f` trở lên). Đọc `AGENTS.md`, `docs/vault/00-Index.md` và `docs/vault/sessions/2026-12-14.md` trước khi sửa code.

## Mục tiêu & Nguyên tắc kiến trúc
Biến micro của **Samsung Galaxy Tab S10+ / Galaxy S26+** thành một **Virtual Microphone** thực thụ trên Windows 11 24H2/25H2 (bật Secure Boot + HVCI, không cần Test Signing), dùng được trong Discord, Meet, Zoom, OBS, voice chat game, trên cả **USB** và **Wi-Fi/LAN (`--both`)**, độ trễ thấp (<60 ms), không vọng âm khi loa tablet phát tiếng laptop và **không làm Samsung tụt chất lượng 4 loa AKG / loa stereo**.

Tuân thủ **4 nguyên tắc bắt buộc**:
1. **Không phá vỡ tương thích ngược `rv-proto` v2:** Giữ nguyên wire layout của `AudioPacket` (`seq_num: u16`, `capture_ts_us: u32`, `duration_ms: u8`, `channels_rate: u8`, `payload: Vec<u8>`) để client/host cũ không lỗi giải mã.
2. **Trừu tượng hóa backend Windows bằng trait `VirtualMicSink`:** Giai đoạn 1 dùng `WasapiCableSink` (bơm PCM vào **VB-CABLE** đã ký WHQL), thiết kế sẵn đường cắm cho Giai đoạn 2 (`RingBufferDriverSink` / ACX) mà không phải sửa lại Android hay giao thức.
3. **Không dùng `MODE_IN_COMMUNICATION` làm mặc định trên Samsung:** Giữ `MODE_NORMAL` + `USAGE_MEDIA` để bảo toàn loa stereo, chạy **Software AEC3 thuần Rust (`sonora`)** trong `crates/android-core` (với nút tùy chọn dự phòng Hardware AEC).
4. **0 `.unwrap()`/`.expect()` mới trong mã production Rust**, giữ sạch `cargo clippy --workspace --all-targets` (kể cả target `x86_64-pc-windows-gnu`), và đảm bảo Android CI (`cargo-ndk` + `gradle testDebugUnitTest assembleDebug`) build xanh 100%.

---

## Yêu cầu triển khai chi tiết (5 phần)

### Phần 1 — Mở rộng giao thức (`crates/proto`, `crates/session`)
1. **`crates/proto/src/media.rs`:**
   - Giữ nguyên struct `AudioPacket`. Định nghĩa hằng rõ ràng cho `channels_rate`: `0x21` = stereo 48 kHz (chiều xuống hiện tại), `0x11` = mono 48 kHz (chiều lên mic), và bit cờ trên byte `channels_rate` hoặc quy ước rõ: bit 7 (`0x80`) = `FLAG_DTX_SILENCE` (hoặc payload `<= 2` byte theo chuẩn Opus DTX), bit 6 (`0x40`) = `FLAG_HAS_FEC`.
2. **`crates/proto/src/control.rs`:**
   - Thêm các `op_code` mới sau `BENCH_COMMAND (0x15)`:
     - `MIC_CONFIG (0x16)` (Host → Client): `enabled: bool`, `bitrate_kbps: u16`, `low_delay: bool` (USB = `RESTRICTED_LOWDELAY`, Wi-Fi = `VOIP`), `fec: bool`, `dtx: bool`, `aec_mode: u8` (`0=SoftwareAec3`, `1=HardwareVoiceComm`, `2=Off`).
     - `MIC_STATE (0x17)` (Client → Host): `state: u8` (`0=Off`, `1=Active`, `2=Muted`, `3=PausedByOs`, `4=Error`), `input_kind: u8` (`0=SpeakerPhone`, `1=Headset`), `message: String` (giới hạn <= 128 byte).
     - `MIC_TELEMETRY (0x18)` (Host → Client): `loss_permille: u16`, `jitter_ms: u16` (gửi mỗi 1–2s trên Wi-Fi để Client chỉnh động `OPUS_SET_PACKET_LOSS_PERC`).
   - Bổ sung encode/decode + roundtrip unit tests trong `crates/proto/src/tests.rs`.
3. **`crates/session/src/{client.rs, host.rs}`:**
   - `ClientSession`: thêm `send_audio(...)` (chiều lên Client → Host), xử lý nhận `MicConfig` / `MicTelemetry` thành `ClientEvent`, và `send_mic_state(...)`.
   - `HostSession`: xử lý nhận `Packet::Audio` chiều lên thành `HostSessionEvent::MicAudio(AudioPacket)`, nhận `MicState` thành `HostSessionEvent::MicState`, và thêm `send_mic_config(...)` / `send_mic_telemetry(...)`.

### Phần 2 — Lõi Audio + AEC3 + Opus trong Rust (`crates/android-core`)
1. **Dependencies (`crates/android-core/Cargo.toml`):**
   - Thêm `opus = "0.4"` (đồng nhất với `crates/host-win`; chú ý tương thích `cargo-ndk` trên Android ARM64, hoặc `audiopus` nếu build sạch hơn — xác minh kỹ để CI Android `cargo-ndk` không lỗi thiếu CMake/NDK), `sonora` (BSD-3-Clause, WebRTC AEC3 + NS + AGC2 thuần Rust với ARM64 NEON), và `ringbuf`.
   - Lưu ý: nếu `sonora` hoặc `opus` gặp vấn đề biên dịch trên target Linux/Android trong sandbox, ghi rõ cách cấu hình feature/build script cho `cargo-ndk`.
2. **Thống nhất luồng audio để cấp Reference cho AEC3:**
   - Giải mã Opus chiều xuống ngay trong `crates/android-core` (ra PCM stereo 48 kHz 480 mẫu/khung):
     - Nạp thẳng khung stereo 480 mẫu vào `sonora` `analyze_render()` (kể cả lúc im lặng `0.0` để giữ đồng hồ AEC3, kèm `set_audio_buffer_delay(~20ms)`).
     - Đẩy PCM s16le (`codec = 0`, `AudioPlayer.kt` đã hỗ trợ sẵn!) lên Kotlin `onAudioFromNative` để phát qua `AudioTrack` (`USAGE_MEDIA`, bảo toàn 4 loa AKG / Dolby Atmos).
   - Thêm các hàm JNI trong `jni_bridge.rs` + `NativeBridge.kt`:
     - `nativePushMicPcm(handle: Long, pcm16: ShortArray, len: Int)` nhận khung 480 mẫu (10 ms @ 48 kHz mono) từ Kotlin `AudioRecord`, chạy qua `sonora` (AEC3 + NS + AGC2 + HPF; tự bypass AEC khi `headset == true` hoặc `aec_mode == Off`), nén bằng `libopus` (48 kHz mono 10 ms; Wi-Fi: `VOIP` 48 kbps VBR + `INBAND_FEC=1` + `PACKET_LOSS_PERC` động + `DTX=1`; USB: `RESTRICTED_LOWDELAY` 64 kbps + tắt FEC), rồi gửi qua `ClientSession::send_audio`.
     - `nativeSetMicRoute(handle: Long, isHeadset: Boolean)` để báo bypass AEC khi cắm tai nghe.

### Phần 3 — Ứng dụng Android (`apps/android`)
1. **Quyền & Android 14–17 Foreground Service (`AndroidManifest.xml`, `RemoteViewSessionService.kt`):**
   - Khai báo `RECORD_AUDIO`, `FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_MICROPHONE`, `FOREGROUND_SERVICE_MEDIA_PLAYBACK`, `POST_NOTIFICATIONS` (giữ nguyên `ACCESS_LOCAL_NETWORK` đã có).
   - Tạo `RemoteViewSessionService` với `android:foregroundServiceType="microphone|mediaPlayback"`; chỉ gọi `startForegroundService()` khi `MainActivity` đang hiển thị (đạt chuẩn While-In-Use của Android 17), kèm nút Mute/Tắt mic trên Notification.
2. **Thu âm độ trễ thấp & giám sát thiết bị (`MicCapture.kt`, `AudioRouteMonitor.kt`, `SessionController.kt`):**
   - Khi nhận `MicConfig(enabled=true)` từ Host (và người dùng đã cấp `RECORD_AUDIO`): mở `AudioRecord` 48 kHz mono `ENCODING_PCM_16BIT`, đọc từng block 480 mẫu (10 ms) trên thread ưu tiên cao (`THREAD_PRIORITY_URGENT_AUDIO`), chọn `AudioSource.UNPROCESSED` (nếu `AudioManager.PROPERTY_SUPPORT_AUDIO_SOURCE_UNPROCESSED == "true"`) hoặc `AudioSource.VOICE_RECOGNITION` khi ở `SoftwareAec3`, và chỉ chuyển sang `VOICE_COMMUNICATION` + `MODE_IN_COMMUNICATION` nếu người dùng chọn chế độ dự phòng `HardwareVoiceComm`.
   - `AudioRouteMonitor` dùng `AudioDeviceCallback` phát hiện cắm/rút tai nghe USB-C/Bluetooth để báo `nativeSetMicRoute()` (tự bypass AEC).
   - Bắt lỗi cướp mic từ OS (cuộc gọi đến / tắt quyền Privacy) để gửi `MicState::PausedByOs` và tự khôi phục.
   - Bổ sung hướng dẫn ngắn cho máy Samsung (`Build.MANUFACTURER == "samsung"`) đặt Pin = **Không hạn chế (Unrestricted)** trong phần Cài đặt / Mic để tránh One UI đóng băng luồng mic khi tắt màn hình.

### Phần 4 — Host Windows: Jitter Buffer, Drift Compensator, `VirtualMicSink` & `device_guard` (`crates/host-win`)
Tạo thư mục/module gọn dưới `crates/host-win/src/mic/` (hoặc `audio_mic.rs` + submodule):
1. **`virtual_mic_sink.rs`:**
   - Định nghĩa trait `VirtualMicSink` (`write_pcm(&mut self, samples: &[f32]) -> Result<()>`).
   - Triển khai `WasapiCableSink`: tự tìm Playback Endpoint của **VB-CABLE** (`CABLE Input` / Hardware ID `VBAUDIOVACWDM`), mở **WASAPI Shared Mode Event-Driven** 48 kHz (`IAudioClient3::InitializeSharedAudioStream` ở period nhỏ nhất, nâng ưu tiên luồng bằng `AvSetMmThreadCharacteristicsW("Pro Audio")`).
   - Đọc cấu hình/Registry của VB-CABLE để phát hiện nếu đang ở mặc định `7168` mẫu (~149 ms) và báo trạng thái cảnh báo lên GUI kèm hướng dẫn/nút hạ xuống `1024–1536` mẫu.
2. **`device_guard.rs` (3 lớp bảo vệ bắt buộc):**
   - Lưu `Default Playback Device` hiện tại trước khi cài VB-CABLE; lắng nghe `IMMNotificationClient::OnDefaultDeviceChanged` và nếu default playback bị chuyển sang `CABLE Input` thì tự động khôi phục về loa thật qua `IPolicyConfig::SetDefaultEndpoint`.
   - **Hard-Blacklist `CABLE Input`** (và mọi endpoint VB-Cable) trong `LoopbackCapture` (`crates/host-win/src/audio_win.rs`) để WASAPI Loopback chiều xuống tuyệt đối không bao giờ thu ngược tiếng mic tạo vòng hú.
3. **`mic_receiver.rs` & `drift_compensator.rs`:**
   - Giải mã `AudioPacket` chiều lên qua `opus::Decoder` (48 kHz mono): **Adaptive Jitter Buffer** vòng 32 slot (mục tiêu 5–10 ms trên USB, 12–15 ms trên Wi-Fi), ưu tiên: gói N → **In-band FEC** từ gói N+1 (`decode_fec = true`) → **Opus PLC** → xuất im lặng 0.0 khi `DTX` (tận dụng khoảng lặng DTX co giãn buffer không tạo tiếng click).
   - **Bù trôi đồng hồ (Clock Drift):** Bộ lọc thông thấp mức đệm (`τ ≈ 20s`) + vòng điều khiển PI siêu chậm kẹp tỉ lệ `0.9995..=1.0005` (±500 ppm) kết hợp micro-resampling nhẹ (`rubato::Async::new_poly` Cubic hoặc bộ nội suy Cubic 4 điểm zero-allocation).
   - **Single Active Mic Source (`--both`):** Trong `engine.rs` / `engine/multi.rs`, chỉ gửi `MicConfig(enabled=true)` cho 1 thiết bị active tại một thời điểm (`Auto: USB > LAN`, `USB`, `LAN`, `Off`), tự failover với 1 khung crossfade 10 ms về 0 khi thiết bị đang dùng mất kết nối.

### Phần 5 — Giao diện Windows (`apps/win-ui`) & Tài liệu Vault
1. Trong `apps/win-ui/src/{config.rs, control.rs, app.rs}` + `CONTROL_PROTOCOL.md`:
   - Thêm lệnh control `set_mic` (`mode`: `off|auto|usb|lan`, `muted`: `bool`, `aec`: `software|hardware|off`).
   - Thêm khu vực **Micro Android (Virtual Microphone)** trên UI: trạng thái cài đặt VB-CABLE (nút mở trang/cài 1 chạm kèm ghi công Donationware `vb-cable.com`), cảnh báo đỏ nếu VB-CABLE đang ở `7168` mẫu, bộ chọn nguồn (`Tự động (USB > Wi-Fi)` / `USB` / `Wi-Fi` / `Tắt`), nút Mute nhanh, thanh mức âm (VU meter), chọn chế độ AEC (`AEC3 phần mềm (khuyên dùng)` / `Hardware AEC (họp)` / `Tắt`), và hiển thị `MicState` / độ trễ / mất gói.
2. Cập nhật `docs/vault/sessions/2026-12-16.md` và `docs/vault/00-Index.md` (ghi rõ thay đổi, giả định, và đường nâng cấp Giai đoạn 2 sang ACX driver).

---

## Kiểm tra & Bàn giao
1. Viết unit tests cho: `rv-proto` (`MicConfig`/`MicState`/`MicTelemetry` + `AudioPacket` mono/flags), Adaptive Jitter Buffer + FEC/PLC + DTX, PI Drift Compensator, và Single Active Mic Source failover.
2. Kiểm tra tĩnh & chạy (nếu môi trường có toolchain): `cargo test --workspace`, `cargo clippy --workspace --all-targets`, `cargo check --target x86_64-pc-windows-gnu -p rv-host-win -p rv-win-ui`, `./gradlew testDebugUnitTest`.
3. Xuất bản vá (`.patch` + `.zip`) kèm báo cáo tóm tắt (~500 từ) nêu rõ mọi giả định hoặc lưu ý build `cargo-ndk` cho Android CI.
