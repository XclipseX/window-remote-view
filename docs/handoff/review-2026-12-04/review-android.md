# Review Android client (apps/android + crates/android-core) – branch claude/urgent-virtual-display

Phạm vi: đọc code tĩnh (không chạy trên máy thật). "verified" = đọc thẳng được từ code; "hypothesis" = suy luận từ hành vi Android/MediaCodec, cần đo (logcat, `dumpsys SurfaceFlinger`, Perfetto, power rail).
Đường dẫn Kotlin rút gọn: `K/` = `apps/android/app/src/main/java/com/remoteview/client/`. Rust: `crates/...`.
Ước lượng CPU/power là bậc độ lớn (±2x), không phải số đo.

---

## A. Findings (đánh số, theo nhóm)

### F1. Mất 1 gói UDP = hỏng cả chuỗi P cho tới IDR kế (≈10 s); không ai xin IDR, FEC không bao giờ bật trên LAN/Wi-Fi  [verified, ảnh hưởng LAN/Wi-Fi; USB reliable thì không]
- Evidence:
  - `crates/session/src/client.rs:~150` `sync_evicted()` chỉ ghi `record_frame_outcome(false)` – không gọi `request_idr`. Không nơi nào trong `crates/android-core` gọi `request_idr` khi evict (grep: chỉ `jni_bridge.rs:407` do Kotlin gọi).
  - Host bỏ qua loss: `crates/host-win/src/engine.rs:2114` `FeedbackStats { rtt_us, decode_us, .. }` (loss_permille bị vứt); `set_loss` chỉ được gọi với 0.0 (engine.rs:2203, multi.rs:452) -> `parity_count()` (`crates/transport/src/fec.rs:30`) trả 0 -> không FEC.
  - GOP = `fps*10` = 1200 khung (`crates/host-win/src/encode/amf.rs:63`), `GOPS_PER_IDR=0` (amf.rs:982) => IDR chỉ khi client xin.
  - Android: `LowLatencyDecoder` chỉ xin IDR ở các sự kiện đặc biệt (backlog/flush/start), không xin khi mất khung.
- Impact (smooth + sharp): 1 khung P ≈ 90 gói; với loss Wi-Fi 0.1–0.5% => 9–36% khung P mất mỗi giây; khung sau tham chiếu khung thiếu -> vỡ hình/nhòe lan tới IDR kế (đến 10 s) hoặc giật. Đây là nguyên nhân hay gặp nhất của "không mượt/không nét" trên Wi-Fi.
- Fix: (a) `ClientSession`: khi `evicted` tăng hoặc phát hiện nhảy `frame_id` -> `request_idr()` có rate-limit (~250 ms); (b) host đọc `loss_permille` trong FeedbackStats và `set_loss()` (EWMA) để bật parity khi >0.1%; (c) tuỳ chọn: Android bỏ khung P tới IDR (đặt `waitingForKey=true`) thay vì để decoder che giấu lỗi.
- Risk: IDR thêm có thể tạo burst (IDR ≈ 1.5x khung TB do `max_au_size_bits`); rate-limit + (b) giảm số lần xin. Effort: S (a), M (b).

### F2. Mất IDR sau khi drop-all/flush => đứng hình vĩnh viễn: videoHeal bị chặn bởi chính điều kiện "idle"  [verified]
- Evidence: `K/decoder/LowLatencyDecoder.kt:442-448` (backlog >= MAX_QUEUE=8 -> `frames.clear(); waitingForKey=true; onKeyFrameNeeded()` chỉ MỘT lần), `:457-461` (khi waitingForKey mọi khung P bị bỏ, `lastInputMs` không cập nhật). `K/session/SessionController.kt:241-243`:
  `if (dec != null && videoStarted && dec.framesOut.get() > 0L && dec.lastInputMs <= lastOut) return` -> khi đang waitingForKey thì `lastInputMs <= lastOut` luôn đúng => healTick return, không bao giờ xin lại IDR/flush; `StallWatchdog` cũng không chạy vì `inputFlowing=false` (StallWatchdog.kt:~54). Gói IDR (~800+ gói UDP, không FEC) chỉ cần mất 1 gói là cả IDR mất (F1).
- Impact: đứng hình tới khi người dùng tạo lại surface (đúng lỗi mô tả ở SessionController.kt:200-205 nhưng bản vá bị chặn trong đúng case này). Xác suất cao trên Wi-Fi sau 1 burst.
- Fix: expose `decoder.waitingForKey` + `waitingSinceMs`; trong `drainInputLocked` khi `waitingForKey` và đang nhận P-frame mà quá 250 ms chưa có IDR -> `listener.onKeyFrameNeeded()` lặp với backoff 250/500/1000 ms (rate-limit). Trong healTick loại trừ nhánh early-return khi `waitingForKey`.
- Risk: thấp. Effort: S.

### F3. Không đặt color range/standard/transfer cho decoder, không log output format -> rủi ro tương phản sai (đen bị cắt/ trắng cháy hoặc xám)  [hypothesis, cần xác minh bằng log]
- Evidence: `LowLatencyDecoder.kt:568-587` (`buildFormat` không có `KEY_COLOR_RANGE/STANDARD/TRANSFER`); `:533-535` `onOutputFormatChanged` chỉ `Log.i`. Host: BGRA direct dùng `HEVC_NOMINAL_RANGE_FULL` + `AMF_COLOR_PROFILE_FULL_709` (amf.rs:996-1007), nhánh NV12 dùng STUDIO (amf.rs:1009), `mf.rs:866` 16_235. Tức là range phụ thuộc đường encode, client không biết, chỉ trông cậy VUI trong bitstream (AMF có ghi `video_full_range_flag` hay không chưa kiểm chứng; AMF `InColorProfile/OutColorProfile` có thể bị từ chối "best-effort", amf.rs:1000).
- Impact (sharpness/contrast): nếu VUI thiếu, SurfaceFlinger giả định limited BT.601/709 => nội dung full-range bị cắt đen/trắng (mất chi tiết vùng tối, viền chữ gắt hơn nhưng clipped); ngược lại limited bị xem là full => xám. Ảnh hưởng toàn bộ màn hình, rất dễ thấy.
- Fix: (1) log `format.getInteger("color-range"/"color-standard"/"color-transfer")` trong `onOutputFormatChanged` (S) để xác nhận; (2) thêm trường range vào `StreamConfig` (host báo `full|limited`) và set `KEY_COLOR_RANGE`, `KEY_COLOR_STANDARD=BT709`, `KEY_COLOR_TRANSFER=SDR_VIDEO` ở `buildFormat` (S-M). Host-side tốt nhất: ép VUI `video_full_range_flag=1, matrix=709` nhất quán mọi nhánh.
- Risk: thấp (key bị bỏ qua nếu decoder không hỗ trợ). Effort: S để log, M để signal.

### F4. ADPF đăng ký sai thread và báo "decode latency" như thể là CPU work => có thể giữ boost CPU vô ích (tốn pin)  [hypothesis, medium confidence]
- Evidence: `SessionController.kt:630-636` `AdpfSession(activity, intArrayOf(codecTid), fps)` chỉ gồm thread callback `rv-codec` (gần như idle: chỉ memcpy/bookkeeping). Việc nặng CPU thật là `rv-udp-recv` + `rv-session` (giải mã AEAD, ghép FEC, JNI, memcpy khung) – không nằm trong session. `:694-700` `adpf?.report(decodeUs*1000)` mỗi khung, với `decodeUs` = thời gian từ queueInput tới output (latency pipeline HW, không phải CPU time, `LowLatencyDecoder.kt:410-435`). Target 6.5 ms @120 (`perf/AdpfSession.kt` `targetNs`, dòng ~50). Nếu HW decode latency 7–12 ms (hoàn toàn bình thường ở 2800x1752) thì PowerHAL luôn thấy "vượt target" -> tăng uclamp/tần số cluster của thread rv-codec liên tục.
- Impact: thêm vài % năng lượng CPU + chạm nhiệt; mỗi khung 1 binder call oneway (120/s, ~20–50 µs mỗi cái). Còn thread thực sự cần boost (rv-session/udp) lại không được boost -> jitter khi máy nhả xung.
- Fix: session ADPF gồm tid của `rv-session` + `rv-udp-recv` (+codec); báo `actualWorkDuration` = thời gian xử lý datagram->submit thực (đo bằng nanoTime quanh JNI callback), không phải decode latency; target = 1/fps*0.6; hoặc bỏ ADPF cho codec và chỉ giữ cho 2 thread mạng. Cần JNI trả tid (gettid) từ Rust.
- Risk: thấp; đo bằng Perfetto cpu freq. Effort: M.

### F5. Luồng Rust `rv-session` thức dậy 500 lần/giây khi rảnh  [verified]
- Evidence: `crates/android-core/src/worker.rs:230` `rx.recv_timeout(Duration::from_millis(2))`; tick/stats chỉ cần mỗi 100 ms/1 s (`TICK=100ms`, worker.rs:43). Mọi lệnh/gói đều đánh thức qua channel, nên timeout 2 ms là thừa.
- Impact (power/CPU): ~500 wakeup/s x (~20–40 µs gồm `Instant::now()`, poll_event) ≈ 1–2% 1 lõi + chặn CPU vào idle sâu khi màn hình tĩnh (host chỉ gửi 1–few fps). Đây là nguồn wakeup lớn nhất của app khi desktop tĩnh.
- Fix: `recv_timeout(min(next_tick, next_stats, next_hs_retry) - now)` (≤100 ms). Giữ nguyên batch `try_recv`.
- Risk: rất thấp (log upload pacing dùng `LOG_CHUNKS_PER_PASS` mỗi lượt: khi `st.upload` không rỗng thì giữ timeout 2 ms). Effort: S.

### F6. Mỗi khung video: quét byte-by-byte toàn bộ khung để tìm keyframe, trên thread nhận mạng  [verified]
- Evidence: `SessionController.kt:845` `val key = (flags and FLAG_KEYFRAME) != 0 || AnnexB.containsKeyFrame(data, mime)` -> với mọi P-frame (flag=0) chạy vòng `while (i+3<n)` qua toàn bộ ~100 KB (`LowLatencyDecoder.kt:661-684`). Rust đã đặt FLAG_KEYFRAME đúng (`glue.rs:~316`), `FLAG_CONFIG` không bao giờ đặt (AMF chèn header ở IDR).
- Impact: 12 MB/s quét ≈ 0.1–0.2 ms/khung trên chính thread `rv-session` (cộng thẳng vào latency khung kế) ≈ 1–2% 1 lõi.
- Fix: tin cờ từ Rust; chỉ fallback scan 256 byte đầu (VPS/SPS/PPS + slice IDR nằm trong đó) hoặc bỏ hẳn.
- Risk: thấp. Effort: S.

### F7. Mỗi khung: 1 `ByteArray` lớn cấp phát ở JNI + thêm ~5 lần copy trong Rust -> GC pressure, jitter p99  [verified code; tác động GC = hypothesis]
- Evidence: Rust: `lan.rs:206` `buf[..n].to_vec()` mỗi datagram; `channel.rs:50` giải mã ra `Vec`; `fec.rs:263-270` ghép `out.extend_from_slice`; `client.rs:295` `buf[4..4+len].to_vec()` (copy cả khung lần nữa, thay `truncate/drain`); `jni_bridge.rs:168-179` `byte_array_from_slice(data)` (≈100 KB, 1 MB ở IDR); Kotlin: `LowLatencyDecoder.kt:473` `buf.put(f.data)` (copy cuối). Chuỗi ≈ 6 copy/khung; `NativeBridge.kt:~15` chính mã nguồn có TODO "đổi sang direct ByteBuffer".
- Impact: ~12 MB/s rác "large object" (>12 KB) trong Java heap => GC đồng thời mỗi 1–3 s (vài ms CPU trên lõi lớn) + nguy cơ GC-alloc block gây 1 khung trễ (p99). CPU memcpy thuần ≈ 70 MB/s (<1% lõi) – không đáng lo; GC/alloc mới đáng.
- Fix: (1) dễ: bỏ `to_vec` ở client.rs:295 (truncate trong chỗ); `to_vec` ở lan.rs:206 -> pool/`Vec::with_capacity` tái dùng hoặc `recvmmsg`; (2) tốt: pool 4–6 `ByteBuffer.allocateDirect(2MB)`; Rust `GetDirectBufferAddress` + `copy_nonoverlapping`, Kotlin `submit(slot, len)`, trả slot sau `queueInputBuffer`; (3) tối đa: gọi `AMediaCodec_*` từ Rust (bỏ JVM khỏi đường video; L).
- Risk: (2) cần quản lý vòng đời slot; Effort: S cho (1), M cho (2), L cho (3).

### F8. Thread mạng Rust không có ưu tiên/affinity; ADPF không phủ  [verified: không có `setpriority` trong crates; hypothesis về tác động]
- Evidence: `grep setpriority|nice|sched_` trong `crates/android-core|session|transport` = rỗng; `lan.rs:195` `rv-udp-recv`, `worker.rs:123` `rv-session` chạy mặc định. So sánh: Kotlin `DatagramLink.readLoop` đặt URGENT_DISPLAY (DatagramLink.kt:125) – đường USB có, đường LAN (Rust) không.
- Impact: dưới tải/nhiệt, scheduler có thể đặt 2 thread này lên lõi nhỏ -> jitter nhận gói, hết buffer UDP 4 MB (`lan.rs:31`) hiếm nhưng khi xảy ra mất cả khung (F1).
- Fix: `libc::setpriority(PRIO_PROCESS, gettid(), -8)` (hoặc `-4`) ở đầu 2 thread; đăng ký vào ADPF (F4).
- Risk: thấp. Effort: S.

### F9. `preferredDisplayModeId` ghim 120 Hz -> có thể vô hiệu hoá LTPO hạ tần số khi tĩnh  [hypothesis, cần đo]
- Evidence: `K/render/DisplayLock.kt:52-71` `lp.preferredDisplayModeId = best.modeId` (mode refresh cao nhất cùng độ phân giải), gọi mỗi `onSurfaceReady` (SessionController.kt:640); song song `Surface.setFrameRate(fps, FIXED_SOURCE, ONLY_IF_SEAMLESS)` (DisplayLock.kt:30-34). `FIXED_SOURCE` khai báo nội dung cố định đúng 120 fps trong khi host nay chạy nội dung thay đổi 1..120 fps (idle floor, session 12-03 mục 6).
- Impact (power): `preferredDisplayModeId` thường khoá "app request range" = đúng mode đó trong DisplayModeDirector => màn hình Samsung LTPO không xuống 10–60 Hz khi desktop tĩnh, dù không còn khung mới. Trên Tab S10+ panel 120 Hz chiếm vài trăm mW – 1 W+ khi sáng, cộng SurfaceFlinger/HWC wake 120×/s. (Mức độ phụ thuộc One UI: nếu chế độ "Adaptive 120" đã hoạt động thì app không cần ghim; nếu "Standard 60" thì cần ghim để đạt 120.)
- Fix: A/B đo bằng `adb shell dumpsys SurfaceFlinger | grep -i "refresh\|frame rate"` + `dumpsys display` trong 30 s tĩnh: (1) chỉ ghim khi cần (hiện tại refresh < 100 Hz), (2) dùng `FRAME_RATE_COMPATIBILITY_DEFAULT` (hoặc `FRAME_RATE_CATEGORY_HIGH` trên API 35+) thay FIXED_SOURCE, (3) bỏ ghim và dựa vào setFrameRate + `preferredMinDisplayRefreshRate`.
- Risk: trung bình (có thể khiến 120 Hz không đạt trên "Standard" mode) – đo trước. Effort: S để đo/M để chỉnh.

### F10. Chính sách backlog = "drop-all + chờ IDR" quá thô; MAX_QUEUE=8 khung  [verified code; mức tác động hypothesis]
- Evidence: `LowLatencyDecoder.kt:442-448`, `:592` `MAX_QUEUE = 8`. Không có IDR định kỳ (F1) => mỗi lần drop-all = đứng hình ≥ RTT + thời gian truyền IDR (IDR ≈ 1.5x TB, `amf.rs:67` `max_au_size_bits`) ≈ 50–200 ms, và gặp F2 nếu IDR mất.
- Hợp lý: decoder HW 4–6 ms/khung thì burst 8 khung (66 ms @120) tự tiêu hoá trong ~40 ms; drop-all chỉ cần khi decoder thực sự tắc (HAL treo).
- Fix: chỉ drop khi `frames.size >= 8 && now - oldestEnqueue > 60 ms` hoặc dùng `capture_ts_us` để phát hiện trễ; ưu tiên xả nhanh (decoder xử lý liên tiếp) trước khi quyết định drop; nếu drop thì kèm xin IDR có retry (F2).
- Risk: thấp–trung. Effort: S.

### F11. Presenter DIRECT: không có đệm làm mượt (phase-lock vsync); CHOREOGRAPHER dùng timestamp vsync hiện tại  [hypothesis]
- Evidence: `render/FramePresenter.kt:60-67` DIRECT `releaseAt(index, System.nanoTime())`; `:90` CHOREOGRAPHER `releaseAt(batch.last(), frameTimeNanos)` (thời điểm vsync *hiện tại*, đã qua -> thực chất "ASAP"). Mặc định `directPresent=true` (AppSettings.kt:21).
- Ý nghĩa: DIRECT = độ trễ thấp nhất, mượt phụ thuộc nhịp khung host (nếu host 120 fps đều và tần số quét 120 Hz thì pha cố định; lệch pha/jitter mạng -> thỉnh thoảng 2 khung/1 vsync, 0 khung/1 vsync = judder, HUD "1% low" phản ánh). Không sai, nhưng cho phép chọn chế độ "mượt" nếu thấy judder: đệm 1 khung và đặt `releaseOutputBuffer(idx, frameTimeNanos + vsyncPeriod)`.
- Fix (tuỳ chọn): thêm chế độ "Smooth" (đệm 1) + so sánh `FrameStats` 1% low giữa các chế độ; hiển thị decode->present latency để người dùng chọn. Effort: M. Risk: +1 khung latency (~8 ms).

### F12. Compose: CursorOverlay recompose theo từng cập nhật con trỏ (≤120/s) + Canvas vẽ lại cả lớp UI  [verified code; impact hypothesis nhỏ-vừa]
- Evidence: `ui/SessionScreen.kt:402` `val c by controller.cursor.collectAsState()` đọc ngay trong composition của `CursorOverlay` -> mỗi `_cursor.value = copy(...)` (`SessionController.kt:129-131`, host throttle 8.3 ms `cursor.rs:~161`) = 1 recomposition + `Path()`/alloc nếu không có bitmap (`:430`). Chạy trên main thread cùng input.
- Impact: ≤120 recomposition/s khi chuột di chuyển (≈ 0.1–0.3 ms mỗi lần), mỗi lần buộc HWUI render lại lớp cửa sổ full-screen (GPU nhỏ nhưng phải wake RenderThread + SF compose lớp ARGB đè lên video) – chỉ khi chuột chạy nên power thấp; nhưng làm trễ cursor 1 vsync UI thêm.
- Fix: truyền `State<CursorState>` (hoặc lambda) và đọc `c` bên trong `Canvas {}`/`drawWithContent` (chỉ invalidation phase draw, không recomposition); hoặc đưa cursor thành View nhẹ (`ImageView` + `translationX/Y` = RenderNode property, không recompose). Cache `Path`. 
- Risk: thấp. Effort: S.

### F13. KeyboardBubble: `rememberInfiniteTransition` luôn chạy dù không "hot" -> đánh thức main thread mỗi vsync  [verified code; impact hypothesis]
- Evidence: `ui/KeyboardBubble.kt:76-77` `rememberInfiniteTransition` + `animateFloat(... infiniteRepeatable ...)` được tạo vô điều kiện; `k` chỉ đọc khi `hot` (dòng 78-79) nhưng frame loop của InfiniteTransition vẫn `withFrameNanos` mỗi vsync suốt phiên (có kể cả khi bubble ẩn dưới bàn phím). Khi `hot` (host báo ô nhập chữ): `Modifier.scale(scale).alpha(alpha)` (84-87) truyền giá trị -> recomposition + re-layout mỗi khung (120/s) thay vì `graphicsLayer {}`.
- Impact: main thread ~120 wakeup/s cả phiên (~1–3% lõi + giữ CPU khỏi idle sâu); khi hot thêm 120 recomposition/s + GPU redraw UI layer.
- Fix: tách `PulsingBubble` chỉ tạo transition khi `hot`; dùng `Modifier.graphicsLayer { scaleX = ...; alpha = ... }` đọc state trong lambda.
- Risk: rất thấp. Effort: S.

### F14. SessionScreen tick 500 ms luôn chạy + `debugSnapshot()` gọi JNI vô điều kiện; HUD bật mặc định  [verified]
- Evidence: `SessionScreen.kt:212-214` `LaunchedEffect { while(true){ tick++; delay(500) } }` và `remember(controller, tick){ controller.debugSnapshot() }` tính cả khi `overlayVisible=false` (debugSnapshot gọi `nativeGetLanStats` -> alloc String, SessionController.kt:301). `AppSettings.kt:38` `showFpsHud = true` => `hudTick` 500 ms (SessionController.kt:149-167) mỗi lần sort ~1200 double + 12 String.format.
- Impact: ~4–6 wakeup/s tổng (tick+hud+videoHeal 500 ms + StallWatchdog 250 ms + RvLog flush 1 s) – nhỏ nhưng cộng dồn; recompose toàn SessionScreen 2 Hz.
- Fix: chỉ chạy tick khi `overlayVisible`; gộp videoHeal + StallWatchdog vào 1 timer 500 ms; HUD mặc định tắt (hoặc 1 s).
- Risk: rất thấp. Effort: S.

### F15. Không có phản ứng nhiệt: `ThermalGovernor` là code chết  [verified]
- Evidence: `perf/ThermalGovernor.kt` không được tham chiếu ở đâu (grep toàn app). Commit 556ad23 chủ ý bỏ throttle nhân tạo (đúng vì ngưỡng headroom 0.75/0.9 quá nhạy).
- Impact: 120 fps decode + 120 Hz panel + 100 Mbps Wi-Fi trong nhiều giờ trên Tab S10+ -> OS tự hạ xung đột ngột (rớt khung nặng) thay vì ta hạ có kiểm soát.
- Fix: bật lại chỉ ở `THERMAL_STATUS_SEVERE+` (không dùng headroom dự báo), hành động nhẹ: hạ bitrate 20–30% qua `nativeSetStreamQuality` trước, KHÔNG hạ fps trừ khi CRITICAL. Effort: S. Risk: thấp nếu ngưỡng cao.

### F16. Decoder format: thiếu `KEY_LATENCY`; MAX_INPUT_SIZE 4 MB; tier MTK dùng khoá vendor chưa kiểm chứng  [hypothesis, nhỏ]
- Evidence: `LowLatencyDecoder.kt:568-587`, `:620-632`. Có `KEY_LOW_LATENCY=1`, `KEY_PRIORITY=0`, `KEY_OPERATING_RATE=fps` (MTK) – tốt. Thiếu `MediaFormat.KEY_LATENCY` (API 30, hint số khung tối đa trong pipeline = 1; Moonlight đặt). `KEY_MAX_INPUT_SIZE=4MB` × (4–8 input buffer) = 16–32 MB bộ đệm cho 1 decoder – dư (IDR ≤ ~1.5x TB ≈ 200 KB; đặt 2 MB là đủ) – chỉ tốn RAM/ lúc cấp phát.
- Impact: 0–1 khung latency; RAM.
- Fix: thêm `KEY_LATENCY=1` vào tier chuẩn (thử/loại bỏ nếu `configure` ném lỗi: ladder đã xử lý); giảm max input = 2 MB; log `getAchievableFrameRatesFor(w,h)` để biết HW có thật sự chịu 2800x1752@120.
- Effort: S, Risk: thấp.

### F17. startVideo()/tạo decoder chạy trên main thread kèm `Thread.sleep(80)`  [verified, chỉ khi khởi động/heal]
- Evidence: `SessionController.kt:660-704` (gọi từ `handleNativeState` trên main, từ `healTick` main); `LowLatencyDecoder.kt:260` sleep 80 ms; `createByCodecName+configure+start` thường 50–300 ms.
- Impact: UI/touch đứng 0.1–0.4 s mỗi lần dựng/heal/đổi cấu hình, không ảnh hưởng steady-state.
- Fix: dựng trên thread `rv-codec`/executor rồi post kết quả. Effort: M, Risk: trung (race với surface destroyed) – ưu tiên thấp.

### F18. Touch throttle bằng `postDelayed` thêm tới 8 ms latency; stylus/chuột không giới hạn tốc độ  [verified; nhỏ]
- Evidence: `input/DirectTouchMapper.kt:81-94` (MOVE 125 Hz, `removeCallbacks+postDelayed` mỗi sự kiện 240 Hz = alloc Message); `StylusMapper.kt:~28` gửi mọi historical sample (+current) không throttle -> JNI+AEAD+sendto mỗi mẫu (240–360/s); `RemoteSurfaceView.kt:201-219` mouse hover mỗi sự kiện; `PointerCaptureController` MouseMoveRel không gộp.
- Impact: nhỏ (một vài % lõi khi đang chạm/vẽ). Latency touch +0–8 ms do timer.
- Fix: gửi ngay nếu `ev.eventTime - lastSent >= 8` (không timer), chỉ dùng 1 timer cho "mẫu cuối"; gộp MouseMoveRel theo vsync; gộp stylus theo ~4 ms. Effort: S/M.

### F19. Audio: OK về latency; vài chi phí nhỏ  [verified]
- Evidence: `audio/AudioPlayer.kt:24-25` target 30 ms / max 40 ms; `:65-75` AudioTrack LOW_LATENCY buffer ≥ 20 ms; Opus qua `MediaCodec` đồng bộ polling (`:154-166`, 20 ms poll + `dequeueInputBuffer(5000)`), `ByteArray` mỗi gói PCM (`:172`).
- Impact: ~100 gói/s x (dequeue+AudioTrack.write) ≈ 1% lõi; độ trễ audio ≈ 30 (prime) + ~20 (track) + decode ≈ 55–65 ms; không đồng bộ A/V với video (video ~15–30 ms) => tai nghe chậm hơn hình ~30 ms – chấp nhận được cho desktop.
- Fix (tuỳ chọn): prime 20 ms/max 30 ms, đẩy decode Opus sang libopus (Rust, `opus` crate) để bỏ MediaCodec + ByteArray; Oboe (đã TODO). Effort: M, Risk: trung.

### F20. Rust: tối ưu vặt trên đường nhận  [verified code]
- Evidence: `fec.rs:228-229` mỗi gói gọi `evict_expired` (retain trên HashMap) + `self.done.contains()` quét tuyến tính VecDeque tới 512 phần tử; mỗi gói ~4–5 cấp phát (`to_vec`, plain Vec, `HashMap<u16,Vec<u8>>`, out). `Cargo.toml` profile release chỉ `lto="thin"`, `strip` – thiếu `codegen-units=1`, `panic="abort"`, `opt-level=3` mặc định ok; CI build không đặt `target-cpu`/`RUSTFLAGS` (`.github/workflows/ci.yml:211`).
- Impact: ~10k gói/s ⇒ 50k malloc/s + 5M so sánh/s ≈ 1–3% lõi. ChaCha20-Poly1305 (snow) ~12 MB/s: <1%.
- Fix: `done` -> `HashSet`/ring theo frame_id; `evict_expired` chỉ khi `tick`; fast-path "khung đủ k shard không mất" ghép thẳng vào 1 `Vec` có capacity; `codegen-units=1` + `panic="abort"` cho cdylib. Effort: S, Risk: thấp.

### F21. Thiếu Baseline Profile  [verified]
- Evidence: không có `androidx.profileinstaller`/baseline-prof trong `apps/android` (grep rỗng). Release dùng R8 (`build.gradle.kts:59`).
- Impact: JIT warm-up đường hot (submit/Compose) – vài giây đầu phiên chạy interpreter/JIT -> CPU cao + hiccup sau mỗi lần cài; không ảnh hưởng steady-state.
- Fix: thêm Baseline Profile (module macrobenchmark) + `profileinstaller`. Effort: M, Risk: thấp.

### F22. Điểm nhỏ khác  [verified]
- `LanLocks.kt`: WifiLock FULL_LOW_LATENCY + PARTIAL_WAKE_LOCK `rv:session` (MainActivity.kt:647) giữ cả khi chỉ ở nền; khi màn hình sáng + FLAG_KEEP_SCREEN_ON thì wake lock thừa (chỉ cần để giữ phiên khi ra nền – OK nhưng nên nhả khi `onStop` quá N phút).
- `onSurfaceReady` gọi `window.attributes = lp` (DisplayLock.kt:68) mỗi lần -> relayout; nên chỉ gọi khi đổi.
- `helloJson` là getter (SessionController.kt:78) -> liệt kê `MediaCodecList` 2–4 lần mỗi lần đọc (chỉ lúc connect).

---

## B. Câu hỏi cụ thể trong yêu cầu – kết luận ngắn

- **MediaCodec async vs sync**: async (callback trên HandlerThread URGENT_DISPLAY) – đúng. `KEY_LOW_LATENCY=1`, `KEY_PRIORITY=0`, `KEY_OPERATING_RATE=fps` (MTK; không đặt trên Exynos – đúng) + khoá vendor lọc bằng `supportedVendorParameters`; ladder fallback tốt. Thiếu `KEY_LATENCY` (F16).
- **Surface output**: SurfaceView (không TextureView) => HWC overlay, không copy GPU. Đúng.
- **Presenter**: mặc định DIRECT (`releaseOutputBuffer(idx, nanoTime)`), không Choreographer. Không có extra copy. (F11 về độ mượt.)
- **Tỉ lệ/pixel mapping**: stream = `display_width/height` của chính Android (`DisplayCaps.helloJson`: `nd.width*k`, k=100%, chẵn) => 2800x1752 = native; Box `aspectRatio(2800/1752)` fill root -> khớp 1:1 (không scale, không letterbox) nếu root = 2800x1752 (bars ẩn, cutout SHORT_EDGES: `SessionScreen.kt:85-110`). Nếu `resolutionPercent<100` hoặc xoay màn hình sau khi connect hoặc host đổi kích thước: SurfaceFlinger scale bilinear (HWC), `VIDEO_SCALING_MODE_SCALE_TO_FIT` không ảnh hưởng. Không có bộ lọc sắc nét hậu kỳ nào (đúng ý). => Độ nét bị giới hạn bởi bitrate/QP host + chroma 4:2:0 + range (F3), không phải do client scale.
- **Zoom/pan**: `scaleX/scaleY/translation` trên SurfaceView (`RemoteSurfaceView.kt:109-120`) => đổi transform của layer SF, không recomposition; overlay con trỏ dùng `graphicsLayer` riêng. Khi zoom=1 không tốn gì. (Zoom >1: HWC scale bilinear, có thể rơi về GPU compose ở 3–4x – chấp nhận.)
- **StateFlow HUD/cursor**: HUD OK (500 ms, chỉ khi bật); cursor xem F12.
- **JNI/GC**: F7. **Rust datagram**: F5, F7, F8, F20; không có busy loop (recv_timeout 100 ms ở UDP, 2 ms ở worker -> F5).
- **Audio**: F19. **Wake lock/power**: F5, F9, F13, F14, F22. **Thermal**: F15.
- **Decoder chọn**: AUTO = HEVC -> H.264 (AV1 tắt mặc định, `AppSettings.kt:19`; MTK+AV1 bị loại ở fps>=90, `LowLatencyDecoder.kt:104-105`). Hợp lý: 2800x1752@120 = 590 Mpx/s > 4K60 (498 Mpx/s) – vượt định mức AV1 HW của Dimensity 9300 nên chọn HEVC đúng; Exynos 2600 có AV1 HW nhưng không đáng đổi (không giúp sắc nét ở bitrate LAN). Không dùng Main10/HDR (host chỉ Main 8-bit SDR: amf.rs:974) – nhất quán; Main10 chỉ giúp giảm banding gradient, không tăng độ nét chữ.
- **Màu/HDR**: không HDR; range chưa xác minh (F3). Không đặt `colorMode` (mặc định sRGB/native) – OK.
- **StallWatchdog / videoHeal**: chi phí thấp (250/500 ms) nhưng logic có lỗ hổng F2.

---

## C. TOP 10 ưu tiên (gộp theo tác động / effort)

| # | Finding | Mục tiêu | Effort |
|---|---------|----------|--------|
| 1 | F1 – xin IDR khi mất khung + bật FEC theo loss (Wi-Fi) | mượt + nét | S–M |
| 2 | F2 – sửa healTick/waitingForKey (xin lại IDR có backoff) | chống đứng hình | S |
| 3 | F3 – xác minh/ép color range/standard (log trước) | độ nét/tương phản | S–M |
| 4 | F5 – worker recv_timeout 2 ms -> theo tick | power/CPU idle | S |
| 5 | F4 + F8 – ADPF đúng thread, báo CPU-work thật; ưu tiên thread Rust | power + jitter | M |
| 6 | F6 – bỏ quét Annex-B mỗi khung | CPU + latency | S |
| 7 | F7 – bỏ to_vec thừa, tiến tới direct ByteBuffer pool | GC/jitter p99 | S → M |
| 8 | F9 – đo/sửa `preferredDisplayModeId` + FIXED_SOURCE vs LTPO | power màn hình | S–M |
| 9 | F13 + F12 + F14 – Compose: bubble transition, cursor đọc ở draw phase, tick | wakeup/CPU | S |
| 10 | F10 + F16 – chính sách backlog mềm hơn, `KEY_LATENCY`, giới hạn input | latency/stutter | S |

(F15 thermal mềm, F11 chế độ "Smooth", F21 baseline profile là mục "nên làm sau".)

---

## D. Những thứ đã tốt (giữ nguyên)

- SurfaceView + MediaCodec trực tiếp ra Surface; không TextureView, không GPU copy, không shader.
- Async codec với HandlerThread URGENT_DISPLAY; `KEY_LOW_LATENCY`, `KEY_PRIORITY=0`, operating-rate chỉ khi an toàn (không Exynos); ladder tier tạo `MediaFormat` mới mỗi bậc; lọc vendor key theo `supportedVendorParameters`; retry HW 80 ms trước khi rơi CPU; cảnh báo khi rơi sang SW decoder.
- Tắt VPP (MEMC/scaler/quality tuner) của MTK -> không có bộ lọc làm mờ/trễ.
- `Surface.setFrameRate` chỉ 1 lần/surface+fps với `ONLY_IF_SEAMLESS` (tránh đổi mode gây giật); `FramePresenter` DIRECT mặc định; HUD đo FPS/1% low đúng nguồn (thời điểm present).
- Backlog giới hạn (không để latency tích luỹ); `waitingForKey` tránh đẩy P-frame vào decoder khi chưa có IDR (chỉ cần thêm retry – F2).
- Input: `requestUnbufferedDispatch`, throttle MOVE 125 Hz tránh bão WM_POINTER; stylus phát lại historical.
- Jitter buffer audio drop-oldest; AudioTrack LOW_LATENCY; thread URGENT_AUDIO.
- JNI: cache method ID trong `JNI_OnLoad`, local frame cho thread dài hạn, attach vĩnh viễn; counters UDP lock-free.
- HEVC được chọn đúng (AV1 tắt vì vượt định mức 4K60); `StreamConfig` do host quyết định codec -> decoder dùng `forcedMime`.
- Zoom/pan dùng transform của View (không recomposition), pivot cố định (0,0).

---

## E. Ghi chú liên quan host (ngoài phạm vi client nhưng quyết định độ nét)
- `max_au_size_bits` = 1.5x khung TB (`amf.rs:67-71`) ⇒ IDR (đầu phiên + mỗi lần xin IDR) bị ép nhỏ ~150 KB @100 Mbps/120 fps → IDR mờ rồi "tinh chỉnh dần" bằng P-frame; kết hợp F1/F2 (nhiều IDR) làm hình nhấp nháy độ nét. Cân nhắc cho IDR cap riêng (4–6x TB).
- MaxQP_I 36 / MaxQP_P 38 (amf.rs:~1000): cho 4:2:0 text, QP ≥ 30 đã thấy viền chữ mềm; nếu băng thông dư (LAN 100+ Mbps) hạ MaxQP_P ≤ 32 giúp nét hơn.
- Android client không thể cải thiện chroma 4:2:0 (không có HW decode 4:4:4 trên Android).

## F. Cách xác minh nhanh (đề xuất, không sửa repo)
1. `adb logcat -s RvDecoder RvCore`: kiểm tra "Output format" có `color-range/standard/transfer` (F3), tier áp dụng, "Dec ms" HUD (so với 6.5 ms ADPF target – F4).
2. Perfetto: tracks `cpu_freq`, wakeups của `rv-session`, `rv-codec`, main (F5, F13).
3. `adb shell dumpsys SurfaceFlinger --frame-rate`/`dumpsys display` khi desktop tĩnh 30 s (F9).
4. Thử Wi-Fi có loss giả lập (`tc netem loss 0.3%`) để tái hiện F1/F2.
