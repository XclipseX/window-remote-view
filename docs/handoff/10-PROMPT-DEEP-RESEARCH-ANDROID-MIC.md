# Prompt Deep Research: Bổ sung Virtual Microphone (Android Mic → Windows 11) cho RemoteView

## 1. Bối cảnh dự án & mục tiêu
Tôi đang phát triển **RemoteView** (`XclipseX/window-remote-view`), ứng dụng hiển thị màn hình phụ 120Hz độ trễ cực thấp giữa **Windows 11 Host** (Rust: `crates/host-win`, GUI `apps/win-ui`, chạy nền qua Windows Service `RemoteViewSvc` quyền `LocalSystem`) và **Android 16/17 Client** (Kotlin + Rust JNI `crates/android-core`, thiết bị đích: **Samsung Galaxy Tab S10+** và **Galaxy S26+**).

Kiến trúc hiện tại đã ổn định:
- **Giao thức & vận chuyển:** `rv-proto` v2 (`Video=0x01`, `Audio=0x02`, `Input=0x03`, `Control=0x04`) mã hóa Noise XXpsk3 + AEAD (`rv-crypto`, `rv-session`), hỗ trợ đồng thời **USB (AOA / ADB reverse)** và **Wi-Fi/LAN UDP 47800** (`--both`, tối đa 2 client).
- **Âm thanh chiều xuống (Host → Android):** Host thu âm hệ thống bằng WASAPI Loopback (48 kHz stereo f32, event-driven), nén `opus` LowDelay 10 ms (128 kbps) gửi trong `AudioPacket`, Android giải mã phát ra loa.
- **Triển khai driver Windows:** Phân phối 1 file `RemoteView.exe` duy nhất, nhúng sẵn driver phụ trợ (SudoVDA virtual display, `wdi-simple` WinUSB), tự cài 1 lần qua UAC rồi vận hành tự động dưới `RemoteViewSvc`.

**Mục tiêu:** Biến micro trên **Galaxy Tab S10+ / Galaxy S26+** thành một **Microphone thật (Virtual Audio Capture Endpoint)** trên Windows 11 laptop, để Discord, Google Meet, Zoom, OBS, game voice chat nhận diện như micro hệ thống (*"RemoteView Microphone"*), chạy mượt trên cả **USB** và **Wi-Fi/LAN**, độ trễ đầu-cuối thấp (<40–60 ms), không vọng âm khi loa tablet phát tiếng laptop, và **không bắt người dùng tắt Secure Boot / bật Test Signing** trên Windows 11 24H2/25H2 (HVCI bật mặc định).

Hãy Deep Research chuyên sâu và trả lời 6 nhóm câu hỏi dưới đây kèm dẫn chứng chính thức (Microsoft WDK/WASAPI, Android NDK/Oboe, dự án mã nguồn mở thực tế).

---

## 2. Các câu hỏi cần nghiên cứu sâu

### Phần A — Virtual Microphone trên Windows 11 (24H2/25H2, Secure Boot + HVCI)
1. **User-Mode vs Kernel-Mode:** Trên Windows 11 hiện đại, có API user-mode chính thức nào (UMDF 2, WASAPI, APO, Media Foundation) tạo được Recording Endpoint ảo độc lập mà không cần driver kernel-mode (`.sys` WDM/AVStream/PortCls/WaveRT) không? Xác minh rõ giới hạn từng cơ chế.
2. **Driver đã ký WHQL/Attestation (không cần Test Signing):**
   - Khảo sát các giải pháp thực tế: Microsoft WDK `SimpleAudioSample`/`SysVAD`, các driver audio ảo mã nguồn mở có sẵn chữ ký WHQL, `VB-Cable`, `Virtual Audio Cable`, `Steam Streaming Microphone`, `WO Mic`, `DroidCam`, `Iriun`, `SteelSeries Sonar`, `Scream`.
   - Phân tích **giấy phép phân phối (License)**: giải pháp nào cho phép nhúng trực tiếp vào `RemoteView.exe` (như SudoVDA), giải pháp nào cấm redistribute nhưng có thể tích hợp dạng phát hiện/cài 1 chạm rồi bơm PCM qua WASAPI Render?
   - Nếu tự build driver tối giản từ `SysVAD` (1 cặp virtual mic), chi phí và quy trình thực tế để ký **EV Code Signing + Microsoft Hardware Dev Center Attestation Signing** hiện nay ra sao? Có lựa chọn trung gian nào tối ưu hơn không?
3. **Bơm PCM từ `rv-host-win` (Rust) & tránh vòng lặp âm thanh:**
   - So sánh giao tiếp **IOCTL / Shared Ring Buffer** (custom/OSS driver) với **WASAPI Render vào đầu vào Virtual Cable** (user-mode thuần bằng crate `windows` sẵn có).
   - Nếu dùng Virtual Cable (có cả Playback và Recording endpoint), làm sao cấu hình tự động để Windows **không chuyển Default Playback Device** sang Virtual Cable (tránh mất tiếng loa thật và tránh WASAPI Loopback của RemoteView thu ngược tiếng mic)?

### Phần B — Thu âm độ trễ thấp & Khử vọng âm (AEC) trên Samsung Tab S10+ / S26+ (Android 16/17)
4. **API thu âm & bài toán AEC trên Samsung One UI:**
   - So sánh `AudioRecord` (Kotlin) vs **Oboe / AAudio** (NDK/Rust JNI) trên Android 16/17 về độ trễ, jitter và khả năng bật Hardware AEC/NS/AGC với `VOICE_COMMUNICATION`.
   - Khi tablet vừa phát âm thanh laptop ra loa ngoài vừa thu mic: cần cấu hình `AudioAttributes` (`USAGE_MEDIA` hay `USAGE_VOICE_COMMUNICATION`), `audioSessionId` và `AudioManager.MODE_IN_COMMUNICATION` thế nào để **khử sạch vọng âm** mà **không làm Samsung ép loa ngoài xuống chế độ thoại mono chất lượng thấp** hoặc nhảy sang loa trong (earpiece)?
   - Nếu `MODE_IN_COMMUNICATION` làm giảm chất lượng loa game/nhạc trên Samsung, đánh giá phương án **Software AEC** (`webrtc-audio-processing` / `speexdsp` trong Rust `crates/android-core`) lấy trực tiếp PCM chiều xuống làm reference signal: độ trễ, CPU/pin và chất lượng khử vọng so với Hardware AEC.
5. **Quyền & chạy nền Android 14–17:**
   - Thiết kế quyền `RECORD_AUDIO`, `FOREGROUND_SERVICE_MICROPHONE` và Foreground Service khi tắt màn hình / chuyển ứng dụng, tránh bị Samsung One UI đóng băng luồng mic.

### Phần C — Codec, Giao thức, Clock Drift & Multi-client
6. **Pipeline truyền mic đầu-cuối (Android → Host):**
   - **Codec Opus:** Đề xuất cấu hình tối ưu cho mic (48 kHz mono vs stereo, khung 10 ms vs 20 ms, `VOIP` vs `RESTRICTED_LOWDELAY`, 32–64 kbps, In-band FEC + DTX). Nên nén ở Rust (`libopus` qua `cargo-ndk`) hay Android `MediaCodec` (`audio/opus`)?
   - **Giao thức `rv-proto`:** Nên tái sử dụng `PacketType::Audio (0x02)` theo chiều ngược (Client → Host) với cờ `channels_rate` cho mono 48 kHz, hay thêm `PacketType` / `ControlMessage` riêng (`MicConfig`/`MicMute`)?
   - **Clock Drift & Jitter Buffer:** Đồng hồ 48 kHz của Android và Windows lệch vài chục ppm sẽ gây tràn/cạn buffer sau vài phút. Đề xuất adaptive jitter buffer + micro-resampling (hoặc WSOLA/sample slip) nhẹ nhất trong Rust, kết hợp Opus PLC khi mất gói trên Wi-Fi.
   - **Multi-client (`--both`):** Khi cả Tab S10+ (USB) và S26+ (LAN) cùng kết nối, nên chọn 1 nguồn mic active hay trộn âm (mixer) để tránh echo kép và dễ thao tác trên GUI Windows?

---

## 3. Yêu cầu đầu ra
Trả lời bằng **tiếng Việt**, gồm:
1. Bảng so sánh các phương án Virtual Mic trên Windows 11 (khả thi không cần Test Signing, bản quyền, độ trễ, UX cài đặt).
2. Phân tích bẫy âm thanh đặc thù trên **Samsung Galaxy (Tab S10+ / S26+)** giữa loa stereo chất lượng cao và mic có AEC.
3. Kiến trúc đề xuất theo 2 giai đoạn (**MVP chạy nhanh** vs **bản hoàn chỉnh nhúng sẵn**), chỉ rõ crate/module cần bổ sung trong `window-remote-view`.
