# Review host video pipeline (RemoteView, branch claude/urgent-virtual-display @ eb7c944)

Read-only review (Linux, cannot run Windows/AMF). "Verified" = seen in code; "Hypothesis" = depends on AMF/driver behaviour not provable here, needs a 5-minute measurement on the laptop (Task Manager GPU engines "Video Encode"/"3D"/"Compute", `amf: hevc-sps=` log, encode_ms in stats).

Baseline numbers (computed from code):
- Default preset "Auto" = 120 fps, quality 85 -> `slider_to_bitrate(85, 2800x1752, 120, Hevc)` ~ 47 Mbps (0.068 bit/pixel). "Sharp" = 60 fps, q100 ~ 56 Mbps. Slider 80 would be ~39 Mbps. Bitrate is not too low for desktop; it is low-ish for high-motion games.
- One 2800x1752 BGRA frame = 19.6 MB. At 120 fps: CopyResource = 2.35 GB/s read + 2.35 GB/s write, then AMF/VP convert reads another 2.35 GB/s. On an iGPU with shared LPDDR5X this competes directly with the game (bandwidth-bound).

---------------------------------------------------------------------------------------------------

## TOP 10 (ordered by benefit/effort)

### 1. Remove the full-frame BGRA `CopyResource` (and the BgraDirect "free conversion" assumption): convert dup surface -> NV12 in one pass
- Evidence: `capture_win.rs:420` `self.ctx.CopyResource(&copy, &tex);` every acquired frame (19.6 MB R+W). Then `amf.rs:1093` wraps that BGRA texture (`InputPath::BgraDirect`) and AMF converts BGRA->NV12 internally. VCN only ingests YUV, so AMF must run its own colour-convert shader on the GFX/compute queue: the session note claim "convert inside the ASIC, zero VideoProcessorBlt" is very likely not true (it just moves the same compute work into AMF and hides it).
- Impact: GPU 3D/compute + memory bandwidth, ~4.7 GB/s of the copy alone at 120 fps (+2.35 GB/s convert read). Probably the single biggest controllable GPU cost left. Estimated saving: 40-50% of host-attributable GPU bandwidth; no quality change.
- Confidence: copy = verified; "AMF BGRA is not free" = hypothesis (high likelihood; verify with Task Manager Compute/3D engine of RemoteView/amfrt64 in BgraDirect vs Nv12 mode, `--encoder` log shows `bgra-direct`).
- Fix: after `AcquireNextFrame`, run the existing `D3dNv12Ring::convert` (VideoProcessorBlt) with the DXGI surface as input view (BT.709 limited out, already coded), then `ReleaseFrame()`, and keep only the 7.4 MB NV12 texture as `last_frame` for the floor-fps repeats. Needs the NV12 ring to be owned by capture (or capture returns the dup texture + a "convert now" callback executed before release). Fall back to current copy path if `CreateVideoProcessorInputView` fails on the dup texture (driver dependent; Sunshine copies for that reason). Side benefit: removes uncertainty of items 3 (explicit matrix/range via VP, STUDIO nominal range in AMF, which Android already treats as default).
- Risk: medium (driver rejects dup texture as VP input; ring lifetime vs async encode). Effort: M.

### 2. HEVC quality preset SPEED -> BALANCED (and VBAQ on) for the encoder that already fits in the frame budget
- Evidence: `amf.rs:948` `HEVC_QUALITY_PRESET_SPEED`; `amf.rs:989` `HEVC_ENABLE_VBAQ ... false`; `amf.rs:979` `HEVC_MAX_NUM_REFRAMES = 1`.
- Impact: quality at same bitrate (est. 5-12% BD-rate, noticeably cleaner text edges / less blocking in flat UI areas), VCN is a separate engine so game FPS is unaffected (some extra memory read). Cost: +1-2 ms encode latency.
- Confidence: hypothesis (VCN 4 preset behaviour); the property constants exist (`HEVC_QUALITY_PRESET_BALANCED = 5`).
- Fix: make preset a setting (`speed|balanced|quality`), default BALANCED when fps <= 90 or measured `encode_ms` < ~5 ms, QUALITY for the "Sharp" 60 fps preset; add VBAQ=true as an A/B toggle; try MAX_NUM_REFRAMES 2. Auto-fallback to SPEED if `encode_ms` > 0.7 * frame interval over 2 s (stats already exist).
- Risk: low-medium (latency). Effort: S.

### 3. Colour signalling is unverified (matrix/range) - silent `let _ =` and no range on Android
- Evidence: `amf.rs:1000-1008` `let _ = encoder.set_property(HEVC_INPUT_COLOR_PROFILE ...FULL_709)` (result discarded; comment admits AMF may return INVALID_ARG); `amf_ffi.rs:464-465` `AMF_COLOR_PROFILE_709 = 1`, `FULL_709 = 4` (please compare against `AMF_VIDEO_CONVERTER_COLOR_PROFILE_ENUM` in AMF `ColorSpace.h`, I believe the ordering may differ); no transfer/primaries set; Android grep: no `KEY_COLOR_RANGE`/`KEY_COLOR_STANDARD` anywhere in `apps/android` (LowLatencyDecoder.buildFormat only sets frame rate/priority/low-latency). MF/OpenH264 paths emit BT.709 limited with no VUI.
- Impact: quality - if AMF omits full-range VUI or uses BT.601 in the converter the tablet shows crushed blacks/clipped whites (too contrasty) or slight hue shift; text looks "harder/blurrier". Pure image-quality bug candidate, zero cost to fix.
- Confidence: hypothesis (AMF behaviour), but the missing logging is verified.
- Fix: (a) log the return code of both colour-profile SetProperty calls and read them back with GetProperty; also set `HevcOutColorTransferChar=BT709(1)` and `HevcOutColorPrimaries=BT709(1)` so VUI colour_description_present_flag=1; (b) parse VUI from the already logged `hevc-sps=` hex (video_full_range_flag, matrix_coeffs) and warn on mismatch; (c) Android `buildFormat`: set `KEY_COLOR_RANGE=COLOR_RANGE_FULL/LIMITED` and `KEY_COLOR_STANDARD=BT709` from the host StreamConfig as defaults; (d) or adopt item 1 (explicit VP matrix + studio range, then no ambiguity).
- Risk: low. Effort: S.

### 4. `MaxAUSize = 1.5x average frame` + MaxQP caps make IDRs/scrolls blurry
- Evidence: `amf.rs:71-74` `max_au_size_bits` = per_frame*3/2 (at 47 Mbps/120 fps = ~73 KB); applied `amf.rs:971` and in `set_bitrate_live` (`amf.rs:1189`). Simultaneously `amf.rs:991-994` MaxQP_I=36, MaxQP_P=38. A 2800x1752 IDR at QP<=36 is typically 150-400 KB, so either the AU cap is violated (burst) or the IDR is quantised far coarser than needed; the same applies to window drags / page scrolls / scene cuts (1.5x average frame is very tight for VBR).
- Impact: quality (soft/blocky IDR after every resync, text "pop-in"), IDR retransmit loops on Wi-Fi. Bandwidth neutral.
- Confidence: verified numbers; AMF resolution of the QP-vs-AU conflict = hypothesis.
- Fix: MaxAU = max(6x per-frame, 400 kbit) for USB (`reliable_link`), ~4x for LAN; keep VBV (already 250 ms). Optionally raise MaxQP_I to 40 only after measuring.
- Risk: low (USB ring, measure peak). Effort: S.

### 5. GPU scheduling priority and EcoQoS never set (nothing yields to the game)
- Evidence: `grep` finds no `SetGPUThreadPriority`, `D3DKMTSetProcessSchedulingPriorityClass`, `SetPriorityClass`, `PROCESS_POWER_THROTTLING`, `ThreadPowerThrottling`, MMCSS anywhere in the repo. Only `engine.rs:357-362` sets video + session threads to ABOVE_NORMAL.
- Impact: game FPS/1% lows when the iGPU is saturated: the capture copy/convert queue competes at normal priority. Lowering it makes the stream yield first (stream may lag under extreme GPU load, game stays smooth).
- Confidence: hypothesis (effect size game-dependent); API availability verified (standard).
- Fix: on the capture device `IDXGIDevice::SetGPUThreadPriority(-3..-5)` (range -7..7; make it a GUI setting "Ưu tiên game"); optionally `D3DKMTSetProcessSchedulingPriorityClass(BELOW_NORMAL)` for the worker; mark non-realtime threads (cursor, textfocus, devices, session_monitor, sudovda-ping) with `SetThreadInformation(ThreadPowerThrottling)` (EcoQoS -> Zen5c efficiency cores on HX 370, less interference with game threads/boost clocks).
- Risk: medium (latency under GPU saturation) -> keep as setting, default mild. Effort: S.

### 6. Win11 timer resolution may silently be ignored for the worker (frame pacing + CPU)
- Evidence: `engine.rs:330` `timeBeginPeriod(1)` only. On Windows 11 (22H2+) the request is not honoured for processes that own no visible foreground window unless `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION` is set; the worker runs under the SYSTEM service/background. Code comment at `engine.rs:318-320` itself says 15.6 ms quantisation caps FPS at ~60.
- Impact: latency/FPS (sleep(2ms), recv_timeout(1ms), AMF poll `sleep(500us)` degrade to ~15 ms), possibly the real cause when "120 fps sometimes caps ~64". Alternative: also use `CreateWaitableTimerExW(HIGH_RESOLUTION)` for the 2 ms pacing sleeps (no global timer raise; lower power than a permanent 1 ms tick).
- Confidence: hypothesis (OS behaviour), cheap to verify via `powercfg /energy` or `clockres` while streaming.
- Fix: call `SetProcessInformation(ProcessPowerThrottling, {Version=1, ControlMask=IGNORE_TIMER_RESOLUTION, StateMask=0})` right after `timeBeginPeriod`; also disable EXECUTION_SPEED throttling for video/session threads.
- Risk: low. Effort: S.

### 7. `devices_thread` spawns `adb devices` and enumerates USB every 2 s, even while streaming
- Evidence: `engine.rs:1446` `for s in adb_serials()` in `list_devices_with` runs on every poll (`engine.rs:1491-1497` loop 40x50 ms) -> `std::process::Command("adb devices")` (starts adb server if missing) + `aoa::list_candidates_opts` each time, regardless of mode (`--both` default) or an open USB link.
- Impact: CPU (process creation ~10-40 ms every 2 s + adb daemon), wakeups, unwanted `adb.exe` process alive next to a game. Est. 0.5-2% of one core average, spiky.
- Confidence: verified.
- Fix: call `adb_serials()` only when `mode == Adb`; skip the whole poll while `usb_link_open`; prefer `CM_Register_Notification`/`RegisterDeviceNotification` (WM_DEVICECHANGE) with a 10-15 s safety poll.
- Risk: low. Effort: S.

### 8. UIA `GetFocusedElement` every 150 ms (text focus detector) - runs during games
- Evidence: `textfocus.rs:15` `POLL_INTERVAL = 150ms`, `textfocus.rs:454` `uia.GetFocusedElement()`; thread runs whenever a client is `ready` (`textfocus.rs:174`).
- Impact: CPU wakeups 6.7/s + cross-process UIA marshalling; UIA clients flip Chromium/Electron/CEF (browsers, Discord, Steam, launchers) into accessibility mode, which can cost 5-15% CPU in those apps (hypothesis).
- Confidence: polling verified; Chromium side effect = hypothesis (widely reported for UIA clients).
- Fix: first `SHQueryUserNotificationState`/foreground-window-covers-monitor check -> skip UIA while a D3D fullscreen/busy game is foreground; interval 300-500 ms; try `GetGUIThreadInfo` caret first and only call UIA when it is empty and foreground class is a known text host; use UIA FocusChanged event handler instead of polling if acceptable.
- Risk: low (keyboard popup latency +). Effort: S.

### 9. Frame budget is static: rate control assumes full `fps` even when content runs slower; no fps adaptation
- Evidence: `amf.rs:972` `HEVC_FRAME_RATE = fps` (e.g. 120); PTS synthesised from `frame_no` (`amf.rs:1096`); `engine.rs:965-1010` pacing never feeds the actual content rate back. When a game presents 60 fps on a 120 target, each frame gets `target/120` bits => stream uses ~half the allowed bitrate and every frame is quantised more coarsely than necessary; at the 10 fps floor the same.
- Impact: quality (up to ~2x bits/frame available for free at 60 fps content) and, if capped to the content rate, GPU/CPU work (encode+convert at the real rate - already implicit via acquire).
- Confidence: verified (code), AMF honouring dynamic FrameRate = hypothesis.
- Fix: every ~500 ms measure delivered fps (frame_stats already) and set `HevcFrameRate` (+ re-scale VBV/MaxAU) to `clamp(measured,30..fps)` with hysteresis; same hook can switch preset (item 2) up to QUALITY when content < 60 fps.
- Risk: medium (rate-control transient). Effort: M.

### 10. No bitrate/fps adaptation from RTT / loss on Wi-Fi; dropped frame always forces an IDR
- Evidence: `engine.rs:2114` and `multi.rs:409` `FeedbackStats { rtt_us, decode_us, .. }` ignore `loss_permille`; `bitrate_for` only follows the slider; `reliable_link` only picks RC mode (`amf.rs:944-947`). `engine.rs:1106` `if tx.try_send(out).is_err() { sh.idr.store(true) }` (queue depth 4, `engine.rs:2455`): any momentary stall converts into a large IDR which then causes the next stall (IDR cascade). `max AU` cap (item 4) worsens it.
- Impact: bandwidth + latency spikes on LAN (USB unaffected), quality collapses in congestion instead of degrading smoothly.
- Confidence: verified (code), field impact on Wi-Fi = hypothesis.
- Fix: AIMD controller on `set_bitrate_live` using loss/RTT/decode_ms (hook exists, `engine.rs:1042`); on queue full drop the *oldest queued delta before encoding* (skip encode) and use LTR/ref-invalidation (`HevcMaxOfLTRFrames`, `HevcIntraRefreshNumCTBsPerSlot` constant already defined, unused: `amf_ffi.rs:451`) instead of IDR.
- Risk: medium. Effort: M-L.

---------------------------------------------------------------------------------------------------

## OTHER FINDINGS (lower priority)

11. Encode is fully synchronous per frame (verified): `amf.rs:1138-1156` submit, then block up to 25 ms in `drain_one_output_wait` (yield, then `sleep(500us)` loop). Capture, convert and encode of the next frame cannot overlap; this is why SPEED preset was chosen. A 1-deep pipeline (submit N, collect N-1) would let BALANCED/QUALITY presets (item 2) fit 8.3 ms at the cost of +1 frame (8 ms) latency. Effort M. Also the poll `sleep(500us)` is ~1 ms granularity at best.
12. `GetFrameDirtyRects` is called every frame but the count is never consumed (`capture_win.rs:394`, `dirty_rects` only read in tests/capture.rs). Either remove the call (small CPU/driver call per frame) or use it: (a) skip encode when AccumulatedFrames>0 but zero dirty+move rects (identical present, common with games' redundant presents), (b) partial `CopySubresourceRegion` with a persistent texture for desktop work (Move rects ignored today). For games (full-frame dirty) only (a) helps. Effort S (remove/skip) / M (partial copy).
13. AV1: not viable now. Host has no AV1 encoder (EncoderKind = AmfHevc/AmfH264/Mf*/OpenH264, `encode/mod.rs:22-28`; `create_encoder` has no AV1 pass) although the client advertises it. VCN 4.0.5 does support AV1 encode (AMF `AMFVideoEncoder_AV1`; 8/10-bit, 4:2:0 only, AV1 screen-content tools like palette/IntraBC could shave ~25-30% on desktop text), but the owner's own note in `DisplayCaps.kt:44` says MediaTek decode is 18-25 ms/frame -> cannot sustain 120 fps (8.3 ms) on the Tab S10+ (Dimensity 9300+). Re-evaluate only for a 60 fps "Sharp/LAN" mode after measuring decode_us. Effort L.
14. Chroma 4:2:0 text sharpness: VCN HEVC/AV1 encode has no 4:4:4 (hardware limit), so sharpness must come from QP: MinQP 14 is fine; with item 2/4 the static refinement improves. Scaling: if configured resolution != DXGI size, the VP uses `D3D11_VIDEO_USAGE_OPTIMAL_SPEED` (`amf.rs:425`, bilinear-class) and OpenH264/MF fallbacks use `scale_bgra_nearest` (`mf.rs:685`) -> soft/aliased text. Keep encode size == capture size (auto-resolution restart already does this for the Tab S10+ native mode); use `OPTIMAL_QUALITY` for the unavoidable downscale case. 10-bit (Main10): no benefit for 8-bit SDR desktop, +decode cost; do not enable.
15. Hot path allocations (verified, low impact): AMF `copy_bytes().to_vec()` (`amf.rs:349-360`), `framed` Vec (`session/src/host.rs:329`), FEC `shards`, `seal` Vec per shard, `create_surface_from_dx11_native` per frame (`amf.rs:1093`; cacheable per ring texture, only 2-4 distinct textures). ~5 memcpy of ~50 KB per frame = ~30 MB/s, negligible vs. the GPU items; fix only if profiling shows allocator pressure. Shard payload 1150 B (`proto/media.rs:7`) => ~4% header/AEAD overhead per datagram; on USB (stream) larger shards would cut it, on LAN UDP one `send_to` syscall per datagram (`session/src/udp.rs:53`, ~5k/s) - `sendmmsg`-style batching not available on Windows, use `WSASendMsg` + GSO (USO) if CPU matters.
16. Wakeup sources while streaming: `cursor_thread` `sleep(4 ms)` = 250 wakeups/s even when the cursor is still (`engine.rs:1362`; 8 ms is enough for a 120 Hz client, or `GetCursorInfo` change-driven with 16 ms idle backoff); session loop `recv_timeout(1 ms)` = up to 1000 wakeups/s for the first 50 ms after activity (`engine.rs:2265`), then 250/s; `session_monitor_thread` 250 ms; sudovda ping 1 s (fine). Combine into one waitable-timer/event loop for ~3x fewer wakeups. Est. <1% CPU but reduces power/E-core wake noise.
17. `HevcMaxNumRefFrames=1`, `HevcMaxOfLTRFrames=0` (`amf.rs:979-980`): fine for latency, but removes loss-recovery options (see item 10).
18. MF path (fallback): CBR, QualityVsSpeed=0 (`mf.rs:458-460`), BT.709 limited, system-memory CPU readback+`bgra_to_nv12` (`mf.rs:672-689`) = CPU heavy; OpenH264 `thread::scope` spawns up to 3 threads per frame in `bgra_to_i420` (`encode/mod.rs:396-417`) - use a persistent pool. Only matters on non-AMD fallback.
19. Audio: WASAPI event-driven already (good); thread is not registered with MMCSS ("Audio"/"Pro Audio") -> can glitch when a game saturates CPU; not a CPU saver.
20. Logging in the hot path: none found per-frame (floor-fps log only on change `engine.rs:951-958`; WarnGate used for capture errors). Good.

---------------------------------------------------------------------------------------------------

## ALREADY WELL DONE
- Cursor not baked into video; separate cursor channel with shape de-dup (`cursor.rs`), AccumulatedFrames==0 -> no copy/encode (`capture_win.rs:376`).
- Static screen: floor-fps repeat re-encodes the same retained texture, no extra copy; 1 fps keepalive when floor=0; ABOVE_NORMAL video thread; `acquire(0)` while dirty, `acquire(<=8 ms)` blocking in kernel when idle (no spin).
- 2-slot copy ring + `ReleaseFrame` immediately; NV12 textures aligned 64x16 + SetCrop; `ID3D10Multithread` on the shared device.
- AMF: ULTRA_LOW_LATENCY usage set first, no B-frames, no pre-analysis, GOP 10 s with no periodic IDR (`GOPS_PER_IDR=0`), VBV 250 ms, PC-VBR vs LC-VBR by link, MinQP 14 avoids wasting bits, live bitrate change without rebuild, fallback chain AMF BGRA-direct -> BGRA ring -> NV12 VP -> MF -> OpenH264, HW supervisor with 1 s silence detection.
- BT.709 limited via VP on the NV12 path is configured correctly (`amf.rs:399-400` bitfield = BT.709 + 16-235).
- Reliable USB link: FEC parity off (`set_loss(0.0)`), writer coalescing in `usb-link`.
- WASAPI event-driven + default-device change notification; timeBeginPeriod guard; DPI awareness; log dedup gates.
- OpenH264 fallback: SCREEN_CONTENT_REAL_TIME, multi-slice threading, frame skip, MinQP 12.
