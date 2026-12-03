# Prompt cho Gemini: Fix kết nối LAN, Preflight quyền ngay từ đầu & Watchdog kép (GUI + Display Server)

Bạn đang làm việc trên repo `XclipseX/window-remote-view`, nhánh `claude/urgent-virtual-display`. Hãy đọc `AGENTS.md`, `docs/vault/00-Index.md` và note mới nhất trong `docs/vault/sessions/` trước khi sửa code.

---

## Bối cảnh & Bằng chứng lỗi thực tế (`RemoteView-logs-20261203-192149.zip` + `20261203_192038.jpg`)

1. **LAN không bắt tay được (USB AOA chạy bình thường):**
   - Tablet Android thấy discovery beacon `RVD1` và gọi `connectLan(10.135.239.252:47800)` (`handle=11`, sau 44s sang `handle=12`).
   - Overlay hiển thị: `link: LAN (10.135.239.252:47800) mở=có | byte vào/ra: 0 / 0 | datagram vào/ra: 0 / 0 | bắt tay: đang bắt tay (established: chưa) | native: state=0 ""`.
   - Log host xác nhận `LAN: listening on 0.0.0.0:47800`, nhưng **không nhận được bất kỳ gói UDP LAN nào**.
   - **Nguyên nhân đã xác định trong code:**
     - Repo hiện **chưa hề cấu hình Windows Defender Firewall** cho UDP `47800` (hay `RemoteViewSvc.exe` / `RemoteView.exe`). Khi chạy qua hotspot/Wi-Fi (thường ở Public profile trên Windows 11), outbound beacon đi ra được nhưng inbound UDP `47800` bị tường lửa chặn đứng.
     - Trong `crates/host-win/src/engine.rs` hàm `open_lan`: đoạn `let _ = est_reader.load(Ordering::Relaxed);` bỏ qua trạng thái `established`. Chỉ cần có 1 gói UDP lạc hoặc `handle=11` cũ gửi trước rồi `handle=12` đổi ephemeral source port, `*guard = Some(from)` khóa cứng vĩnh viễn vào `active_peer` cũ và im lặng drop toàn bộ `msg1` từ peer mới.
     - Trong `crates/android-core/src/lan.rs` (`UdpLinkIo` / `spawn_udp_session`) + `SessionController.kt` (`connectLan`), traffic LAN đi qua Rust socket nên `SessionDebug` phía Kotlin vẫn báo `0 / 0`, làm khó chẩn đoán.
2. **Thiếu preflight quyền từ đầu & hay dừng worker vô cớ:**
   - Khi mở GUI lúc `19:04:12` và `19:15:11`, `apps/win-ui/src/app.rs` (~line 322) đặt `app.svc_reinstall_pending = true` vô điều kiện kể cả khi SudoVDA đã khỏe, khiến service chạy `reinstall_driver_job` và ngắt `--host-worker` đang xuất màn hình.
   - Quyền firewall / service / driver chưa được kiểm tra & xin hợp nhất 1 lần ngay lúc khởi chạy.
3. **Chưa có Watchdog kép:**
   - Log ghi nhận `worker pid 24132 exited (code=Some(255))` lúc `19:14:25`. Hiện `service.rs` mới chỉ chờ worker tự thoát (`worker.running()`), chưa phát hiện `--host-worker` bị treo/đứng capture và chưa có vòng lặp giám sát `RemoteView.exe` (GUI chính).
4. **Ghi chú phụ từ log `run11`:**
   - `crates/host-win/src/encode/amf.rs` log `optional SetProperty(HevcInColorProfile/HevcOutColorProfile) returned AMF_INVALID_ARG (4)` khi `HEVC_USAGE_ULTRA_LOW_LATENCY`.
   - Khi mở app trước lúc Android `Hello (2800x1752@120)`, màn hình ảo đang là `3200x2000` nên `in_size != out_size` khiến `AmfEncoder` rơi về `nv12` (`enc=5.4–8.4ms`) thay vì `bgra-direct`.

---

## Yêu cầu triển khai (4 phần)

### Phần 1 — Sửa triệt để kết nối LAN UDP `47800`
1. **Mở Windows Defender Firewall tự động & idempotent:**
   - Trong `apps/win-ui/src/service.rs`, viết helper `ensure_firewall_rules()` (gọi từ `install_service()`, `install_all_main()`, và lúc `RemoteViewSvc` khởi động dưới quyền `SYSTEM`):
     - Tạo/cập nhật rule inbound + outbound UDP port `47800` (và rule theo program `%ProgramFiles%\RemoteView\RemoteViewSvc.exe` + đường dẫn GUI hiện tại nếu cần) cho `profile=any` (`Domain,Private,Public`), `action=allow`.
     - Kiểm tra rule đã tồn tại chưa trước khi thêm để tránh tạo rule trùng mỗi lần khởi động service; ghi log rõ kết quả (`info`/`warn`). Không để UAC bật lặp đi lặp lại sau lần cài đầu.
2. **Sửa logic khóa peer trong `crates/host-win/src/engine.rs` (`open_lan`):**
   - Nhớ framing handshake của `rv-session` (`crates/session/src/lib.rs`): `[0xA5, step, session_id u32 BE, ...]`, với `step == 1` là `msg1`.
   - Khi `est_reader.load(Ordering::Relaxed) == true`: chỉ cho phép `active_peer` hiện tại (`*guard == Some(from)`).
   - Khi `est_reader.load(Ordering::Relaxed) == false`:
     - Nếu packet đến là `msg1` hợp lệ (`buf.len() >= 6 && buf[0] == 0xA5 && buf[1] == 1`): cho phép cập nhật `*guard = Some(from)` (để lần retry/connectLan mới với ephemeral port mới luôn thay thế được attempt cũ bị dead/đóng socket).
     - Nếu chưa có `active_peer` và packet không phải `msg1`: không khóa vĩnh viễn `SharedPeer` vào gói rác.
   - Thêm log có rate-limit (ví dụ tối đa 1 lần / 5s) khi nhận gói LAN đầu tiên (`LAN: rx first packet from ...`) hoặc drop packet sai peer khi `!established`, để log chứng minh ngay socket có nhận traffic hay không.
3. **Báo số liệu & lỗi UDP thật trên overlay Android:**
   - Trong `crates/android-core/src/lan.rs` (`UdpLinkIo` / `spawn_udp_session`) + JNI/Kotlin (`SessionController.kt`), phơi bày bộ đếm gói/byte vào-ra thực tế hoặc trạng thái socket (`EPERM`/`ECONNREFUSED`/timeout) lên `SessionDebug` để overlay không còn hiện `0 / 0` giả khi Rust vẫn đang gửi `msg1`.

### Phần 2 — Service & App kiểm tra quyền (Preflight) ngay từ đầu, không ngắt worker vô cớ
1. **Preflight tổng hợp trước khi vận hành:**
   - Tạo hàm kiểm tra trạng thái hệ thống (dùng được ở cả GUI và `service.rs`):
     - Service `RemoteViewSvc` đã cài ở `%ProgramFiles%\RemoteView\RemoteViewSvc.exe` và đang `RUNNING`.
     - Firewall rule UDP `47800` (`profile=any`) đang bật.
     - `SudoVDA` (`vdd_health_check()`) và WinUSB/AOA sẵn sàng.
     - `SoftwareSASGeneration = 1` + token service có `SeTcbPrivilege` / `TokenUIAccess = 1`.
   - Nếu chạy ở chế độ cài đặt/cấu hình ban đầu hoặc thiếu quyền/rule/driver mà GUI chưa có service: gom hết vào **tối đa 1 lần xin UAC** (`--install-all` hoặc nâng cấp service) để thiết lập xong hết trước khi streaming. Một khi `RemoteViewSvc` đã chạy dưới `SYSTEM`, mọi bù đắp sau (firewall, SAS, driver) tự service âm thầm xử lý không hỏi UAC.
2. **Sửa lỗi tự cài lại SudoVDA mỗi lần mở GUI (`apps/win-ui/src/app.rs`):**
   - Chỉ đặt `app.svc_reinstall_pending = true` khi `app.vdd_needs_install` là `true` (hoặc người dùng bấm nút cài lại thủ công). Tuyệt đối không dừng `--host-worker` để cài lại SudoVDA khi `vdd_health_check()` đã báo OK.

### Phần 3 — Vòng lặp Watchdog kép liên tục cho App chính (`RemoteView.exe`) & Display Server (`--host-worker`)
Xây dựng cơ chế giám sát liên tục trong `apps/win-ui/src/service.rs` (tôn trọng `STOP`, `install_hold`, `desired_enabled`, và trạng thái self-update):
1. **Watchdog Display Server (`--host-worker`) trong `supervise_worker()`:**
   - Theo dõi `last_worker_activity: Instant` mỗi khi đọc được dòng JSON (`status`/`stats`/heartbeat) từ stdout worker.
   - Bổ sung heartbeat định kỳ (ví dụ mỗi 3–5 giây) phát từ `crates/host-win/src/engine.rs` / `multi.rs` (hoặc stdout keepalive nhẹ) để kể cả lúc màn hình đứng yên 0 FPS, service vẫn biết worker còn sống.
   - Nếu quá ngưỡng timeout (ví dụ 15 giây không có heartbeat/stdout trong khi worker vẫn running, hoặc worker thoát lỗi như `code=255`): ghi log `error/warn` rõ nguyên nhân, cưỡng bức kill cả cây tiến trình qua `ChildJob` / `TerminateProcess`, đợi giải phóng cổng/pipe rồi spawn `--host-worker` mới ngay lập tức (backoff 1s → max 5s).
2. **Watchdog App chính (`RemoteView.exe`) trong session console đang đăng nhập:**
   - Thêm 1 thread `gui_watchdog_loop(daemon)` trong `service.rs`: kiểm tra định kỳ (ví dụ mỗi 3–5 giây):
     - Chỉ kích hoạt khi có user console session hợp lệ (`WTSGetActiveConsoleSessionId` != `0`, `!= 0xFFFF_FFFF` và `WTSQueryUserToken(session)` thành công — tức là đã đăng nhập Desktop, tránh bật GUI ngoài màn hình khóa Winlogon), không trong `UPDATE_JOB`, và chưa có tín hiệu tắt chủ động.
     - Kiểm tra xem `RemoteView.exe` đã chạy trong `session` đó chưa và có bị treo (`IsHungAppWindow` trên main window của PID đó hoặc không phản hồi pipe) hay vừa crash/bị đóng.
     - **Nếu GUI bị treo (hung):** `TerminateProcess` dứt điểm tiến trình treo rồi khởi chạy lại.
     - **Nếu GUI chưa chạy (crash / bị end task):** dùng `WTSQueryUserToken(session)` + `CreateEnvironmentBlock` + `CreateProcessAsUserW` (desktop `winsta0\default`) khởi chạy `RemoteView.exe --minimized` (chế độ khay hệ thống).
     - **Quan trọng:** Nếu GUI đã sống bình thường và đang thu nhỏ vào tray (`acquire_gui_single_instance`), **không** kill và **không** gọi focus/hiện cửa sổ làm phiền người dùng. Đồng thời chỉ restart nếu người dùng không bấm "Thoát hoàn toàn" (hoặc quy định rõ cờ/tray UX nhất quán trong `app.rs` / `main.rs`).

### Phần 4 — Dọn cảnh báo nhỏ từ log `run11`
- Kiểm tra `crates/host-win/src/encode/amf.rs` (`configure_component`) tại sao `HEVC_INPUT_COLOR_PROFILE` / `HEVC_OUTPUT_COLOR_PROFILE` trả `AMF_INVALID_ARG (4)` dưới `ULTRA_LOW_LATENCY` (chỉ đặt nếu runtime/usage hỗ trợ hoặc downgrade log xuống `debug` sau khi kiểm tra tài liệu AMF/code).
- Kiểm tra nhanh tại sao virtual display khởi tạo ở `3200x2000` rồi client gửi `Hello (2800x1752@120)` lại để `in_size != out_size` (`nv12`) thay vì resize virtual display khớp `2800x1752` để giữ `bgra-direct`. Chỉ sửa nếu an toàn và không gây giật/flicker khi reconnect.

---

## Kiểm tra & Hoàn tất
1. Cập nhật unit tests cho logic `open_lan` (`msg1` peer update khi `!established` vs giữ nguyên peer khi `established`), watchdog state transition, và preflight check.
2. Chạy (nếu toolchain có trên máy, hoặc báo rõ nếu cross-compile/Windows CI đảm nhiệm):
   - `cargo test --workspace`
   - `cargo clippy --workspace --all-targets`
   - Kiểm tra Kotlin/Android (`./gradlew testDebugUnitTest` nếu chạm Android).
3. Cập nhật `docs/vault/sessions/` và `docs/vault/00-Index.md` (ghi rõ thay đổi, giả định, nguyên nhân gốc), rồi commit & push lên nhánh `claude/urgent-virtual-display` và chờ GitHub Actions CI xanh 5/5.
