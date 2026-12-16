# Bàn giao cho Gemini: hai lỗi hình ảnh CHƯA sửa được (xé hình + khối vuông đứng yên)

Ngày: 2026-12-06. Nhánh: `claude/urgent-virtual-display`, HEAD `c1fefbd`. Người viết: Claude (không chạy được trên phần cứng thật; mọi nhận định về code là đọc tĩnh, mọi số đo là từ file bench của chủ).

Bạn (Gemini) không có ngữ cảnh trước. Tài liệu này tự đủ: hệ thống, triệu chứng, những gì đã thử và KẾT QUẢ THẬT (không hiệu quả), các giả thuyết chưa kiểm chứng xếp hạng, kế hoạch chẩn đoán rẻ nhất trước, ràng buộc của chủ. Giao tiếp với chủ bằng tiếng Việt. Đường dẫn là tương đối từ gốc repo; số dòng đúng tại `c1fefbd` (có thể lệch vài dòng nếu code đổi).

---

## 0. Tóm tắt 10 dòng

1. RemoteView: biến laptop Windows thành màn hình ảo (SudoVDA) 2800x1752@120 Hz, truyền sang tablet/điện thoại Android qua USB (AOA) hoặc Wi-Fi UDP, mã hoá HEVC bằng AMD AMF.
2. Hai lỗi còn nguyên sau mọi bản sửa: (A) xé hình, đặc biệt khi chơi game, đôi khi cả khi dùng thường; (B) một vùng hình chữ nhật đứng yên không cập nhật trong khi phần còn lại vẫn chuyển động, một lúc sau mới hết.
3. Hai commit sửa trước (`757c779`, `c1fefbd`) dựa trên giả thuyết "GPU hazard trên ring texture" và "mất khung tham chiếu (reference loss)". Chủ xác nhận cả hai triệu chứng VẪN xảy ra. Vì vậy hai giả thuyết đó hoặc sai hoặc chỉ là một phần nhỏ.
4. Công cụ đo xé hình hiện có (`TearProbe`) chỉ nhìn được đoạn capture -> convert trên một mẫu thử tổng hợp. Nó mù với xé hình sinh ra ở nơi khác (nguồn game, encoder, mạng, decoder, màn hình).
5. Điều CHƯA ai làm, và rẻ nhất: tách đôi đường ống để biết lỗi nằm TRƯỚC hay SAU mạng. Cụ thể: ghi bitstream HEVC đã mã hoá ngay trên host (trước FEC/USB), giải mã bằng ffmpeg trên PC, xem lỗi có trong file đó không. Hiện repo CHƯA có tính năng này (phải thêm; xem mục 6).
6. Nếu lỗi có trong file ghi trên host: lỗi ở nguồn/capture/convert/encoder. Nếu file sạch: lỗi ở mạng/FEC/client/decoder/hiển thị Android.
7. Chủ cấm: đổi profile/preset/usage AMF (đang SPEED, không VBAQ), giảm chất lượng hoặc độ phân giải. Được phép ĐỀ XUẤT chỉnh bitrate / QP min-max.
8. Ưu tiên của chủ: độ trễ thấp, FPS cao. Đồng bộ GPU chờ (`RV_GPU_SYNC`) từng thử và bị tắt vì tốn ~3 ms/khung.
9. Mọi thứ phải build được qua GitHub Actions (release `latest-build`).
10. Trả lời chủ bằng tiếng Việt, ngắn, có số đo.

---

## 1. Hệ thống

### 1.1 Phần cứng
- Host: ASUS Vivobook S14 OLED, Ryzen AI 9 HX 370, GPU tích hợp Radeon 890M (VCN 4.x), Windows 11 (build 10.0.26200). Không có GPU rời; game và encoder dùng chung một GPU tích hợp, nên game nặng thật sự tranh tài nguyên với VideoProcessor/VCN.
- Màn hình ảo: driver SudoVDA (IddCx, lấy từ bản cài Apollo) tạo màn hình 2800x1752@120 Hz. Dịch vụ chạy `RemoteViewSvc` (LocalSystem, boot daemon) + worker trong phiên người dùng. Bản ghi quyết định: `docs/vault/decisions/ADR-0003-sudovda-virtual-display.md`, `ADR-0004-system-service-lock-screen.md`.
- Client 1: Samsung Galaxy Tab S10+ (SM-X826B, Dimensity 9300+, decoder `c2.mtk.hevc.decoder.lowlatency`, màn 1752x2800@120 Hz, LTPO hỗ trợ 30/60/120).
- Client 2: Samsung Galaxy S26+ (Exynos 2600, decoder `c2.exynos.hevc.*`).
- Truyền: USB AOA (bulk, SuperSpeed, `wMaxPacketSize` 1024) và Wi-Fi UDP (LAN, Wi-Fi 5/6, ~500 Mbps link). Chạy đồng thời được (ADR-0008).

### 1.2 Đường ống video đầy đủ

```
Game / Desktop  --DWM-->  màn hình ảo SudoVDA (2800x1752@120)
   |
   v  IDXGIOutputDuplication::AcquireNextFrame      capture_win.rs:491
DXGI Desktop Duplication (surface BGRA, TOÀN màn hình, DWM sở hữu)
   |  VideoProcessorBlt BGRA(full) -> NV12 BT.709 limited   amf.rs:811 (D3dNv12Ring::convert)
   |  ring 8 texture NV12 + lease; ReleaseFrame  capture_win.rs:567
   v
engine.rs video_thread (dòng 1102): last_frame/dirty, pacing 120 fps, floor idle 5-10 fps
   v
AMF HEVC (FFI tự viết amf_ffi.rs) usage ULTRA_LOW_LATENCY, preset SPEED, RC VBR, pipelined depth 2
   |  make_surface (amf.rs:1742) -> SubmitInput; collect_outputs (amf.rs:1925) -> Annex-B
   v
engine.rs: await_key / resolve_key / sync_channel(4) -> session (crates/session/src/host.rs:333 send_video_frame)
   |  prefix 4 byte độ dài -> FEC Reed-Solomon (crates/transport/src/fec.rs, shard <= 1150 B, block <= 64 shard)
   |  mã hoá Noise -> USB bulk (crates/usb-link) hoặc UDP
   v
Client Rust (crates/session/src/client.rs:418 on_video -> FrameReassembler) -> JNI (crates/android-core/src/jni_bridge.rs)
   v
Android decoder/LowLatencyDecoder.kt (MediaCodec async, queueInputBuffer, KEY_LOW_LATENCY + khóa vendor MTK/Exynos)
   v
render/FramePresenter.kt (Choreographer: mỗi vsync chỉ render khung MỚI NHẤT, hoặc DIRECT: releaseOutputBuffer(idx, nanoTime))
   v
SurfaceView (ui/RemoteSurfaceView.kt) -> SurfaceFlinger/HWC -> panel 120 Hz
```

### 1.3 Thông số encoder thực tế (đọc từ `crates/host-win/src/encode/amf.rs:1385-1455`, bench xác nhận)
- HEVC Main, Annex-B, `HevcUsage=ULTRA_LOW_LATENCY`, `LowLatencyMode=true`, `QualityPreset=SPEED`.
- Rate control: `PEAK_CONSTRAINED_VBR` nếu đường tin cậy (USB), `LATENCY_CONSTRAINED_VBR` nếu Wi-Fi. Bench ghi `amf.rc_method=2`.
- Bitrate mục tiêu ~38,9 Mbps (`stream.target_kbps=38947`) ở 2800x1752@120, tính từ thanh trượt chất lượng (`crates/session/src/slider.rs:38`). Peak = 1,25x target trên USB.
- `HevcMaxNumRefFrames = 1` (amf.rs:1439): chỉ MỘT khung tham chiếu. `MaxLTR=0`.
- GOP vô hạn (chỉ IDR theo yêu cầu), `HeaderInsertion=IDR_ALIGNED`.
- QP: `MIN_QP_I=14, MAX_QP_I=36, MIN_QP_P=14, MAX_QP_P=38` (amf.rs:1450-1453). Skip-frame tắt (`rc_skip_frame=0`), filler tắt, preanalysis tắt, VBAQ tắt.
- VBV = max(bps/4, 4 khung); MaxAU = 6x (USB) hoặc 4x (Wi-Fi) kích thước khung trung bình (`max_au_size_bits`, amf.rs:87).
- Pipelined: tối đa `depth=2` khung trong AMF (`RV_AMF_PIPELINE_DEPTH`), `QueryOutput` timeout 1 ms.
- Intra refresh (thêm ở `c1fefbd`): `HevcIntraRefreshNumCTBsPerSlot`, chu kỳ ~120 khung.
- `RcFpsAdapter` (engine.rs:1046): chỉnh LIVE thuộc tính frame-rate của rate control theo FPS thực nhận (game 60 fps trên stream 120). Đây là thuộc tính AMF ghi lúc đang chạy; chưa ai kiểm tra nó có gây hiệu ứng phụ (reset RC, chèn lại SPS, nhảy QP) trên driver thật không. Ngoài ra bitrate và MaxAU cũng bị chỉnh live (`amf.rs:1996-2070`) khi LAN congestion control (`lan_rate_pct`) hoặc chủ đổi thanh trượt.
- Đầu vào encoder: NV12 do capture convert sẵn (`amf.input_path=nv12`). `RV_AMF_INPUT=bgra` ép đường BGRA trực tiếp (AMF tự đổi màu).

### 1.4 Số đo tham khảo (bench 13:11 trên bản `757c779`, Tab S10+, USB)
- Encode submit->output p50 ~ vài ms, p99 10,2 ms (> 80% ngân sách 8,33 ms). Engine VCN bận 59% khi chuyển động.
- Quét/scroll: 1% low 65 fps so với TB 119 fps; khoảng gửi trễ chủ yếu do `amf_output_wait` (49-59%) và `dwm_present_gap`.
- Android decode p50 ~8 ms, p95 ~11 ms, p99 ~13 ms (decoder MTK tier `mtk-0`, `latency=1`). Present p50 ~8 ms.
- Mất gói/RTT client: 0%, ~2,7 ms (USB/Wi-Fi tốt). Khung "stale" bị presenter bỏ: 0.
- Màn hình "tĩnh" vẫn gửi 22 fps do DXGI báo vùng đổi ~49% liên tục (do cửa sổ GUI RemoteView/con trỏ). Chưa rõ có liên quan lỗi B không.
- File bench gốc (nếu chủ gửi lại): `bench-YYYYMMDD-HHMMSS.md/json` trong thư mục log; các file mẫu đã có trong phiên trước ở `/root/.claude/uploads/.../*bench*.md` (không nằm trong repo).

---

## 2. Triệu chứng (chủ xác nhận cả hai VẪN còn sau mọi bản sửa)

### A. Xé hình (tearing)
- Đặc biệt khi chơi game; cũng có lúc xuất hiện khi dùng thường (không chỉ game).
- Chưa có: video quay màn hình tablet, tên game, USB hay Wi-Fi khi xảy ra, xé ngang cố định ở một vị trí hay trôi, tần suất. Đây là dữ liệu cần xin chủ (mục 8).

### B. Khối vuông đứng yên
- Một vùng hình chữ nhật không cập nhật trong khi phần còn lại vẫn chuyển động bình thường; một lúc sau tự hết.
- Xảy ra cả qua USB (kênh không mất byte), nên "mất gói mạng" không phải lời giải đơn giản.
- Chưa biết: vùng đó lớn cỡ nào, có khớp ranh giới CTB 64x64 / slice không, "một lúc" là bao lâu (nếu ~1 s thì khớp chu kỳ intra refresh 120 khung hoặc IDR; nếu vài giây thì khớp thời gian đổi nội dung vùng đó).

---

## 3. Những gì ĐÃ thử và kết quả (đọc kỹ để khỏi lặp lại)

### 3.1 Commit `757c779`: "tearing - GPU completion sync before ReleaseFrame/AMF submit, lease-tracked texture rings, bench tear phase"
Giả thuyết lúc đó (xem `docs/vault/bugs/2026-12-06-tearing-gpu-hazards.md`): (1) `convert` chỉ `Flush()` không chờ, nên DWM có thể ghi lại surface duplication trong khi VideoProcessor còn đọc, và VCN đọc NV12 chưa ghi xong; (2) ring NV12 6 slot và BGRA 2 slot bị ghi đè khi AMF (pipelined) còn đọc.
Đã làm:
- `crates/host-win/src/gpu_sync.rs`: `GpuEvent::settle()` (ID3D11Query EVENT + Flush + chờ tối đa 20 ms), `SlotSet`/`Lease` đếm tham chiếu theo slot; slot chỉ được ghi lại khi không còn ai giữ; hết slot chờ <= 4 ms rồi mới ghi đè slot cũ nhất (đếm `slot_overruns`).
- `RING_LEN` 8 (amf.rs:325) và `COPY_RING` 8 (capture_win.rs:20), `PendingFrame._lease` (amf.rs:1755).
- Bench pha `tear/A` và `tear/B` với `TearProbe` (gpu_sync.rs): cửa sổ mẫu thử tô MỘT màu phẳng đổi theo repaint, đọc ngược NV12 ở 12 điểm (trên/giữa/dưới x 4 cột), coi là "xé" nếu không đồng màu.
Kết quả đo (bench 13:11, file `20d7fa02-bench-20261206-131107.md`):
- `tear/A` (đồng bộ GPU BẬT): 2/1199 khung "xé" (ví dụ Y/U/V trên|giữa|dưới = 158/68/177 | 105/109/143 | 52/150/110). `tear/B` (đồng bộ TẮT): 0/1074.
- Tức là đồng bộ BẬT thậm chí cho nhiều khung "xé" hơn khung tắt (nhiễu thống kê hoặc mẫu thử lỗi; không kết luận được).
- Chi phí đồng bộ: capture+convert ~0,8 ms -> ~3,8 ms; 3D riêng 0,5% -> 4,3%; scroll 1% low 71 -> 36 fps; khung trễ 0,4% -> 3,4%.
Kết luận: sync không sửa được triệu chứng chủ thấy; chủ vẫn xé. Quyết định ở `c1fefbd`: `RV_GPU_SYNC` mặc định TẮT (`RV_GPU_SYNC=1` bật). Lease slot vẫn bật.
Cảnh báo giới hạn của công cụ: `TearProbe` chỉ chạy trên mẫu thử tổng hợp tô một màu, đọc lại NV12 ngay sau convert. Nó không thể thấy: xé có sẵn trong nguồn (game), xé do VCN đọc sớm, xé ở mạng, lỗi decoder, xé do SurfaceFlinger/HWC. Kết quả 0 khung xé KHÔNG chứng minh đường ống không xé.

### 3.2 Commit `c1fefbd`: "self-heal frozen blocks (ref-chain loss)..."
Giả thuyết (xem `docs/vault/bugs/2026-12-06-frozen-block-reference-corruption.md`, `ADR-0014`): GOP vô hạn + chỉ IDR theo yêu cầu, nên một khung P bị mất/bỏ/sai thứ tự để lại vùng hỏng mãi cho đến IDR kế. Đã làm:
- Host `engine.rs`: `await_key` (bỏ mọi delta sau khung bị rớt cho tới khi có key, ép lại IDR mỗi 400 ms); khung key bị bỏ cũng kích hoạt; `send_video_frame` lỗi -> `need_key` cho client đó (`engine/multi.rs`); yêu cầu IDR bị gộp (250 ms) nay được HOÃN và cấp sau (không nuốt); USB cửa sổ 120 ms; `VideoEncoder::take_skipped()` -> engine giữ `dirty=true` và nộp lại khung bị AMF từ chối (engine.rs:1578); cờ key lấy từ NAL thực (`resolve_key`, amf.rs:1900) thay vì từ yêu cầu.
- Client `client.rs`: phát hiện gap/khung muộn/khung hỏng và xin IDR cả trên USB (trước đây USB bị bỏ qua), tự xin lại sau 700 ms nếu chưa có key.
- Android `LowLatencyDecoder.kt`: `markLostLocked()` khi khung không tới được codec (dòng ~598-640, 692).
- Intra refresh liên tục (`HevcIntraRefreshNumCTBsPerSlot`, chu kỳ 120 khung ~0,93 s) hoặc IDR định kỳ 5 s (`RV_PERIODIC_IDR_SECS`) làm lưới an toàn; bộ đếm `health.rs` + HUD.
Kết quả: CHỦ XÁC NHẬN khối vuông VẪN xảy ra. Điều này loại bỏ (hoặc làm rất yếu) giả thuyết "mất khung rồi không có gì chữa". Nếu lỗi B do P-chain hỏng thì intra refresh chu kỳ ~1 s đáng lẽ phải khiến vùng hết trong <= ~1 s; chủ nói "một lúc sau mới hết" (chưa định lượng). Kết quả bench thật cho `gradient/F` (intra refresh tắt) và log `resilience:` chưa có trong tay tôi. Cũng chưa ai xác nhận intra refresh THỰC SỰ active trên driver của chủ (log phải có `amf: intra refresh ACTIVE` và `resilience: self-healing mechanism = intra-refresh`). Hãy xin log này TRƯỚC (mục 8).

### 3.3 Những thứ đã rà và coi là sạch (nhưng đọc tĩnh, chưa chứng minh bằng thực nghiệm)
- `usb-link/link.rs` không bỏ gói (ghi bulk chặn khi đầy).
- `FramePresenter` chỉ bỏ khung SAU giải mã (`releaseOutputBuffer(idx,false)`), không phá chuỗi tham chiếu.
- `trimBacklogLocked` chỉ bỏ khung TRƯỚC IDR gần nhất, hoặc bỏ hết rồi chờ IDR.
- `FrameReassembler` (fec.rs:227) bỏ khung không nhất quán và ghi nhớ 512 id đã xong.

### 3.4 Kết luận trung thực
Hai giả thuyết gốc đều chưa chứng minh được bằng quan sát thực (chưa có máy AMD để tái hiện lúc viết code) và hai bản sửa không dập được triệu chứng. Đừng tiếp tục đào sâu GPU sync hay IDR/gap-detect trước khi tách đôi đường ống (mục 6, bước 1-2).

---

## 4. Giả thuyết CHƯA kiểm chứng, xếp hạng (khả năng x độ rẻ để kiểm)

Mỗi giả thuyết: mô tả, vì sao đáng ngờ, cách kiểm, vị trí code.

### H1. Xé hình có sẵn trong nguồn (game present không vsync / independent flip / MPO / fullscreen exclusive trên màn hình ảo)
- Vì sao: DXGI Desktop Duplication chỉ thấy cái DWM compose. Game ở chế độ independent flip / fullscreen-exclusive / Multi-Plane Overlay có thể bỏ qua DWM compose; khi đó duplication lấy ảnh không nhất quán hoặc các lần present không vsync đã xé ngay trong surface. Với IddCx (màn hình ảo) không có scan-out thật, hành vi present/flip model khác màn hình vật lý. Bench đã có số `source.presents_faster_than_refresh_pct` (DWM present cách nhau < 60% chu kỳ) nhưng chưa ai xem nó theo từng game.
- Kiểm: (a) Chạy cùng game với VSync BẬT rồi TẮT, windowed / borderless / fullscreen; chỉ xé khi VSync tắt hoặc exclusive thì là nguồn. (b) PresentMon trên host ghi `PresentMode` (Hardware Independent Flip / Composed Flip / Hardware Composed...) và `AllowsTearing`: `PresentMon.exe -process_name <game>.exe -output_file pm.csv`. (c) Quay màn hình ảo ngay trên host bằng công cụ khác (OBS Display Capture / Windows Game Bar / `ffmpeg -f gfxcapture`) rồi xem lại từng khung; nếu có xé thì nguồn xé, không phải RemoteView. (d) Tắt MPO bằng registry `OverlayTestMode=5` (HKLM\SOFTWARE\Microsoft\Windows\Dwm) để so sánh.
- Code: capture_win.rs:491 (`acquire`), :461 (`bench_present_cadence`, `crate::bench::on_present`).
- Kỳ vọng: nếu đúng thì giải pháp nằm ngoài encoder (ép game vào windowed/borderless để DWM compose, bật VSync, giới hạn fps = 120, hoặc đổi cách capture sang Windows.Graphics.Capture).

### H2. Capture: thời điểm Acquire/Release, và đường "bỏ khung vì không có metadata"
- Vì sao: `acquire` (capture_win.rs:491-640) có đường "NO-OP skip": nếu `TotalMetadataBufferSize == 0` và đã từng thấy metadata > 0 (`meta_seen`) thì khung bị bỏ (chỉ 1 trong 30 khung được giao, `noop_run`, dòng ~522-532). Driver màn hình ảo IddCx thường báo dirty/move rect thiếu hoặc bằng 0. Nếu một thay đổi pixel thật bị coi là no-op rồi màn hình dừng đổi, khung cuối KHÔNG được chuyển đổi/ mã hoá (idle-repeat chỉ mã hoá lại `last_frame` cũ chứ không lấy lại surface mới). Đó là cơ chế "vùng đứng yên" phía host, cùng loại triệu chứng B (nhưng vùng đứng yên thường chỉ khi phần còn lại cũng đứng; chủ nói phần còn lại vẫn chuyển động, nên đây chỉ giải thích được một phần, trừ khi chỉ vùng nhỏ thay đổi theo kiểu metadata=0).
- Dirty/move rects: code KHÔNG dùng danh sách rect để cập nhật từng phần; nó VideoProcessorBlt toàn bộ surface mỗi lần (xác nhận: không có đường copy từng dirty rect vào texture bền). Vì vậy "missed move rect" kiểu Sunshine/OBS không áp dụng trực tiếp. Chỉ có 2 chỗ liên quan: bỏ khung no-op ở trên, và `AccumulatedFrames == 0` bị coi là chỉ con trỏ (dòng ~513, trừ lần đầu).
- Đọc surface sau `ReleaseFrame`: không thấy (convert xong và `settle()`/Flush rồi mới `ReleaseFrame`, dòng 561-567). Nhưng khi sync TẮT thì VideoProcessorBlt có thể CHƯA chạy xong khi surface trả lại DWM. D3D11 runtime theo dõi hazard trong cùng device, còn surface duplication được DWM (device khác) ghi: không có bảo đảm chéo device. Đây là nghi vấn gốc của `757c779` mà bench KHÔNG xác nhận cũng không bác bỏ trên khung thật (mẫu thử là một màu phẳng, rất dễ lọt).
- Kiểm: bật log/đếm số khung bị bỏ vì no-op (`bench::on_capture_skip(false)`); thử tắt đường no-op (đổi điều kiện `noop_run` để luôn giao khung) rồi xem khối vuông có giảm không; so ảnh `read_bgra` dump từ duplication surface (capture_win.rs:222) với NV12 sau convert.
- Code: capture_win.rs:513-535 (no-op), :561-567 (release), amf.rs:811-865 (convert).

### H3. Encoder AMF: rate control, QP, skip-coding
- Vì sao: SPEED preset + ULTRA_LOW_LATENCY + VBR với VBV nhỏ (>= 4 khung, ~0,33 Mbit/khung ở 39 Mbps/120 fps) và `MAX_QP_P=38`. Trong cảnh động, RC có thể bị thiếu bit; encoder chọn mã hoá nhiều CU dạng skip hoặc quantiser thô, để lại vùng "không cập nhật" nhìn như đứng yên, rồi chỉ sửa khi có đủ bit hoặc đến chu kỳ intra refresh. Triệu chứng "một lúc sau mới hết" khớp kiểu "RC phục hồi dần". MaxAU còn giới hạn kích thước từng khung (4x-6x trung bình) nên khung cần nhiều bit bị cắt/ép.
- Chỉnh live (`RcFpsAdapter`, bitrate, MaxAU) có thể làm RC reset hoặc nhảy QP; chưa đo.
- Kiểm: bench/log `qp` trung bình từng khung (AMF có property đọc ngược `HevcOutputFrameQP`? chưa có trong code; thêm đọc `AMF_VIDEO_ENCODER_HEVC_STATISTIC_*` hoặc phân tích slice_qp_delta từ bitstream). Thử CHỈ cho phép đề xuất: tăng bitrate mục tiêu (thanh trượt) hoặc nới `MAX_QP_P` / `MaxAU` và xem khối vuông có giảm. Ghi lại kích thước từng khung P trong lúc khối vuông xảy ra (đã có `crate::bench::on_encode`).
- Ràng buộc: KHÔNG đổi profile/preset/usage; chỉ bitrate/QP bounds mới được đề xuất.
- Code: amf.rs:1385-1455 (thuộc tính), :87 (`max_au_size_bits`), :1996-2070 (đổi live), engine.rs:1046 (`RcFpsAdapter`).

### H4. AMF pipelined depth 2 và vòng đời surface input
- Vì sao: mỗi khung `create_surface_from_dx11_native(ring_tex)` bọc lại texture ring rồi `SubmitInput`; wrapper bị `drop` ngay, AMF giữ ref riêng (amf.rs:1860-1866). Texture ring được bảo vệ chỉ bằng `Lease` trong `PendingFrame` cho tới khi output được đọc ra. Nếu VCN còn đọc input sau khi output được báo (không nên) hoặc nếu `slot_overruns` > 0 (hết slot chờ 4 ms rồi ghi đè), có thể ghi đè. Cũng cần xác nhận AMF không đọc input một cách bất đồng bộ sau `SubmitInput` ở DX11 interop nếu app chưa Flush: `convert` có Flush nhưng không có fence chéo queue graphics -> VCN.
- Kiểm: chạy `RV_AMF_PIPELINE=0` (đồng bộ) và `RV_AMF_PIPELINE_DEPTH=1` rồi xem xé/khối vuông có đổi không; đọc `gpu_sync.slot_overruns` trong bench; thử `RV_GPU_SYNC=1` lại nhưng chỉ cho game thực (không phải mẫu thử).
- Code: amf.rs:1742-1818 (`make_surface`), :1822-1895 (`encode_frame_units`), :1925 (`collect_outputs`), gpu_sync.rs.

### H5. Client Android: decoder, vendor key, hiển thị
- Vì sao: MTK `c2.mtk.hevc.decoder.lowlatency` bị cấu hình mạnh tay (`LowLatencyDecoder.kt:~805-860`: `vendor.mtk.vdec.cpu.boost.mode`, `vendor.mtk.vdec.buffer.fetch.timeout.ms=2`, `vendor.mtk.vdec.bq.guard.interval.time=2`, tắt VPP, `vendor.low-latency.enable`, `KEY_PRIORITY=0`, `KEY_LATENCY=1`). Chế độ low-latency của nhiều decoder bắt đầu xuất khung trước khi giải mã xong toàn bộ slice (ví dụ xuất sớm theo hàng CTU) hoặc bỏ che lỗi (error concealment) theo cách riêng; hậu quả nhìn như xé ngang hoặc vùng không cập nhật. Exynos có khóa `vendor.rtc-ext-dec-low-latency.enable` và `output-queue-depth=2`.
- `FramePresenter` mặc định CHOREOGRAPHER: `releaseOutputBuffer(idx, frameTimeNanos)` cho khung mới nhất, các khung cũ release(false). Với SurfaceView + MediaCodec thường an toàn, nhưng nên kiểm: chế độ DIRECT (`releaseAt(now)`), render timestamp dùng `frameTimeNanos` (quá khứ gần), 120 Hz LTPO pin mode (DisplayLock.kt), HWC có thể dùng overlay riêng. Khối vuông bất thường nếu decoder drop slice rồi tham chiếu (error concealment copy từ khung trước).
- Kiểm: thử tắt từng khóa vendor / dùng tier `plain`; thử decoder phần mềm hoặc `c2.android.hevc.decoder` (chậm nhưng loại trừ HW decoder); ghi bitstream nhận ở Android (mục 6) rồi giải mã lại bằng ffmpeg trên PC: nếu ffmpeg cho ảnh sạch trong khi tablet lỗi thì lỗi ở decoder/hiển thị Android. Thử Galaxy S26+ (Exynos): nếu chỉ một máy lỗi thì chắc chắn là client.
- Code: decoder/LowLatencyDecoder.kt:598 (`feedLocked`), :692 (`onError`), :522 (`trimBacklogLocked`), render/FramePresenter.kt:65-110, ui/RemoteSurfaceView.kt.

### H6. Vận chuyển: FEC, tái lắp ghép, ranh giới batch USB
- Vì sao: ít khả năng nhất vì USB tin cậy và bench báo mất gói 0%, nhưng nên loại trừ bằng bằng chứng. Các chỗ cần xem: `FrameReassembler::push` (fec.rs:227) lọc theo `blocks/frame_len/shard_len` của shard đầu; `frame_len = u32::MAX` ở client nên `truncate(p.frame_len)` không cắt, độ dài thật lấy từ prefix 4 byte (client.rs:~443). Shard zero-padded ghép các block; nếu một block khôi phục sai (reed_solomon_simd) hoặc có shard trùng index khác nội dung, khung vẫn "hoàn tất" nhưng sai dữ liệu. Noise AEAD sẽ chặn bit-flip nhưng không chặn lỗi logic ghép.
- Kiểm: thêm CRC32 cả khung ở host (trước FEC) và kiểm ở client; log bất kỳ khung nào CRC lệch. Nếu 0 lỗi thì loại trừ hẳn.
- Code: host.rs:333, fec.rs:122-300, client.rs:418-480, usb-link/link.rs.

### H7. Thứ tự và giới hạn khác đáng nhắc
- Khung HEVC 2800x1752: 1752 không chia hết 16/64; AMF dùng surface căn 64x16 và crop (`nv12_aligned`, amf.rs:296; `set_crop`). Sai crop/conformance window có thể làm hàng cuối lệch nhưng không giải thích khối vuông.
- Pacing: engine dùng khung `last_frame` lặp (idle floor 5-10 fps) và `dirty` để quyết định mã hoá; khung đã lấy nhưng chưa mã hoá có thể bị thay bằng khung mới hơn (hành vi chủ ý, "latest wins").

---

## 5. Cái gì đã có để đo, biến môi trường, log

### 5.1 Biến môi trường `RV_*` (quét code bằng grep; chỉ những cái này tồn tại)
| Biến | Ý nghĩa | Mặc định |
|---|---|---|
| `RV_GPU_SYNC` | `1/on/true/yes` bật chờ GPU xong (ID3D11Query EVENT) sau convert/copy, trước ReleaseFrame/AMF submit. Tốn ~3 ms/khung. | TẮT |
| `RV_AMF_PIPELINE` | `0` tắt pipelined submit (đồng bộ). | bật |
| `RV_AMF_PIPELINE_DEPTH` | 1..4 số khung tối đa trong AMF. | 2 |
| `RV_AMF_INPUT` | `bgra` ép đường BGRA trực tiếp (AMF tự đổi màu); mặc định NV12 capture-convert. | nv12 |
| `RV_INTRA_REFRESH_FRAMES` | 8..1200 chu kỳ intra refresh (khung); `0/off` tắt. | 120 |
| `RV_PERIODIC_IDR_SECS` | chu kỳ IDR định kỳ dự phòng (giây), chỉ khi KHÔNG có intra refresh và bitrate >= 20 Mbps; `0/off` tắt. | 5 |
| `RV_BUILD_SHA`, `RV_GIT_SHA`, `RV_VERSION_CODE` | thông tin build (CI đặt). | - |

Ghi chú: biến môi trường phải có trong tiến trình worker/dịch vụ. Dịch vụ chạy LocalSystem, nên đặt bằng `setx /M` rồi khởi động lại dịch vụ, hoặc dùng công tắc A/B của bench (`crate::bench::*_override`, chỉ tồn tại trong phiên bench).

### 5.2 Bench trong app (ADR-0011/0012/0013)
- Chạy từ trang "Benchmark" của GUI Windows (`rv-win-ui`) và Android; ra `bench-<ngày>-<giờ>.md/.json` (+ `bench-android.json`). Các pha: `static`, `scroll`, `gradient` (A/F), `tear` (A/B), có A/B bật/tắt `gpu_sync`, `amf_depth`, `amf_input`, intra refresh. Báo cáo có: `phases[].tear`, `gpu_sync{waits,wait_ms_mean,timeouts,slot_waits,slot_overruns}`, `source{presents_faster_than_refresh_pct...}`, `phases[].resilience` (IDR nhận/cấp/gộp/hoãn, khung mã hoá bị rớt, delta bỏ khi chờ IDR, lỗi gửi, IDR định kỳ, cờ key sai, encoder từ chối khung), Android `predecode_dropped`, `decoder_lost`, `decoder_key_requests`, `video_health`.
- Code bench: `crates/host-win/src/bench.rs` (2453 dòng), `bench_sys.rs`.

### 5.3 Log
- Windows GUI/worker: `%LOCALAPPDATA%\RemoteView\logs\remoteview-<ngày-giờ>.log` (logfile.rs:94). Dịch vụ SYSTEM: `%ProgramData%\RemoteView\` (cấu hình `service_config.json`, `vdd_installed.txt`, log dịch vụ; `control.rs:265`). Lưu ý: dịch vụ chạy LocalSystem nên `%LOCALAPPDATA%` của nó khác của người dùng; hãy tìm cả hai.
- Dòng log quan trọng ở host: `capture: path = VideoProcessor BGRA->NV12 straight from the duplication surface ...`; `capture: GPU sync ... = off|on`; `amf: hevc VUI: ...`; `amf: intra refresh ACTIVE` / `intra refresh unavailable`; `resilience: self-healing mechanism = ...`; `video: encoded frame dropped (channel to the session loop full); forcing a key frame`; `video: key frame produced after a dropped frame`; `amf: optional SetProperty(...) returned ...` (thuộc tính bị driver từ chối); `gpu-sync: GPU did not finish ...`.
- Android: logcat tag `RemoteView` (RvLog, vòng đệm 5000 dòng, xem được ở màn hình "Nhật ký" và ghi tệp), tag `LowLatencyDecoder` (Log.i/w/e). Dòng đáng chú ý: `decoder caps: ... vendor=[...]`, `decoder: mất khung (...) -> chờ IDR`, `decoder: backlog ...`, `video-health ...` (gaps/late/evicted/idr_sent, <= 1/s khi có biến động), `Output format: ...`. HUD Android có dòng "pre-dec bỏ X (mất Y) · IDR xin A+B · gap · trễ · lỗi".
- Perfetto: mốc `rv.*` (RvTrace: DECODE, PRESENT, RELEASE).

---

## 6. Kế hoạch chẩn đoán đề xuất (rẻ nhất trước)

Nguyên tắc: tách đôi đường ống trước khi sửa bất cứ thứ gì. Mỗi bước trả lời "lỗi nằm ở phía nào".

### Bước 0 (không cần code, 10 phút): xin dữ liệu chủ (mục 8) và kiểm log
- Xác nhận `intra refresh ACTIVE`, `capture: GPU sync = off`, `amf.pipeline = pipelined`, có/không `optional SetProperty(...) returned` cho các khóa quan trọng.
- Xem `video-health` (client) và `resilience` (host) trong lúc có khối vuông: nếu mọi bộ đếm = 0 (không gap, không IDR, không drop) thì lỗi KHÔNG phải mất khung -> bỏ hẳn nhánh reference loss.

### Bước 1 (không cần code): PresentMon + quay màn hình trên host (kiểm H1)
- `PresentMon.exe -process_name <game>.exe -output_file pm.csv`; xem cột `PresentMode`, `AllowsTearing`, `FrameTime`.
- Quay chính màn hình ảo bằng OBS/Game Bar (không qua RemoteView), phát lại từng khung. Có xé hoặc khối đứng yên trong file đó = lỗi ở nguồn (DWM/game/SudoVDA), RemoteView vô can.
- So sánh: cùng game, windowed/borderless vs fullscreen; VSync on vs off; FPS cap = 120.

### Bước 2 (cần thêm code nhỏ, giá trị cao nhất): ghi bitstream tại host, giải mã bằng ffmpeg
Hiện KHÔNG có sẵn. Đề xuất thêm một công tắc (hotkey hoặc env `RV_DUMP_BITSTREAM=<đường dẫn>`) trong `engine.rs` ngay chỗ đã có `VideoOut` (khoảng dòng 1300-1320, sau `resolve_key`/`await_key`, trước `tx.try_send(out)`), ghi mỗi `u.data` (Annex-B) nối vào file `.h265`, kèm file phụ `frames.csv` (frame_id, key, size, ts_us). Cùng lúc ghi (tuỳ chọn) khung BGRA gốc bằng `read_bgra` (capture_win.rs:222) hoặc `bench::on_dirty`.
- Giải mã trên PC: `ffmpeg -i dump.h265 -f image2 -vsync 0 out/%05d.png` hoặc `ffplay -f hevc dump.h265`. Dùng `ffprobe -show_frames` để thấy loại khung/slice QP.
- Diễn giải: (a) file đã có xé/khối đứng yên: lỗi nằm TRƯỚC mạng (nguồn, capture, convert, AMF). (b) file sạch: lỗi nằm SAU (FEC/lắp ghép/decoder Android/hiển thị).
- Làm tương tự phía Android: ghi `data` ngay trong `LowLatencyDecoder.submitFrame` (trước `queueInputBuffer`) ra file trong thư mục app, kéo về bằng `adb pull`, và so sánh băm SHA-256 từng khung với file host (sau khi bỏ prefix). Nếu băm khác: lỗi vận chuyển; nếu giống nhưng tablet lỗi: lỗi decoder/hiển thị.

### Bước 3: loại trừ từng khối (mỗi lần đổi MỘT thứ, chủ chơi cùng cảnh)
1. `RV_AMF_PIPELINE=0` (hoặc depth 1): xé/khối có đổi không (H4).
2. `RV_AMF_INPUT=bgra`: bỏ VideoProcessor của RemoteView, để AMF tự đổi màu (H2/H4).
3. `RV_GPU_SYNC=1` đo lại trên game thật (không phải mẫu thử).
4. `RV_INTRA_REFRESH_FRAMES=0` rồi `=30`: xem thời gian "một lúc sau mới hết" có đổi theo chu kỳ không; nếu khớp chu kỳ thì khối vuông là mất tham chiếu thật.
5. Tăng bitrate mục tiêu / nới `MAX_QP_P` / `MaxAU` thử (H3).
6. Android: thử tier decoder `plain`, thử decoder phần mềm, thử chế độ DIRECT, thử máy S26+ (H5).
7. Chuyển USB <-> Wi-Fi: lỗi cùng xảy ra ở cả hai thì không phải transport.

### Bước 4: bổ sung công cụ đo đúng chỗ (nếu cần tiếp)
- CRC32 cả khung host->client (H6).
- Ghi QP trung bình/khung và kích thước khung P quanh thời điểm xảy ra khối (H3).
- Đếm khung bị bỏ ở no-op capture (H2) và thêm log khi `noop_run` kích hoạt.
- Bản dump khung BGRA nguồn trước convert (capture_win.rs) để so với NV12 và ảnh decode.

---

## 7. Ràng buộc của chủ (BẮT BUỘC giữ)

- KHÔNG đổi profile/preset/usage của AMF: giữ HEVC Main, `QualityPreset=SPEED`, `Usage=ULTRA_LOW_LATENCY`, không bật VBAQ/preanalysis/B-frame. KHÔNG giảm chất lượng, KHÔNG giảm độ phân giải (2800x1752 giữ nguyên). Được phép ĐỀ XUẤT chỉnh bitrate, QP min/max, MaxAU, VBV (hãy nêu rõ vì sao và đo).
- Ưu tiên độ trễ thấp và FPS cao (120). Không thêm chờ có độ trễ cố định (bài học `RV_GPU_SYNC`: +3 ms/khung, 1% low scroll rơi 71 -> 36).
- Bảo mật Wi-Fi giữ đơn giản (OTP + Noise, không phức tạp hoá thêm).
- Dịch vụ phải tự cập nhật (ADR-0007, `update_service`); đừng phá cơ chế này khi đổi giao thức dịch vụ.
- Giao tiếp với chủ bằng tiếng Việt. Ghi bug/ADR vào `docs/vault/` theo quy trình dự án (xem `CLAUDE.md`): bug có nguyên nhân gốc trong `docs/vault/bugs/`, quyết định không hiển nhiên trong `docs/vault/decisions/ADR-xxxx-*.md`, cập nhật `docs/vault/sessions/<ngày>.md` và `00-Index.md`, rồi commit + push (không để gì quan trọng chỉ nằm trong container).

### Build / CI
- GitHub Actions `.github/workflows/ci.yml`: chạy `cargo test --workspace`, `cargo clippy --workspace --all-targets`, build `RemoteView.exe` (`cargo build --release -p rv-win-ui [--features ...]`, runner Windows; lấy SudoVDA từ bản phát hành Apollo), build APK (`cargo ndk -t arm64-v8a -o apps/android/app/src/main/jniLibs build --release -p rv-android-core` rồi `gradle testDebugUnitTest assembleDebug`, Gradle 8.14). Kết quả đẩy lên release prerelease `latest-build` (xoá asset cũ rồi `softprops/action-gh-release@v2`). Chủ cập nhật bằng cách tải từ đó (dịch vụ tự cập nhật).
- Build cục bộ Windows: `cargo build --release -p rv-win-ui` (cần MSVC toolchain). Test logic thuần: `cargo test --workspace` chạy được trên Linux cho phần platform-independent; phần AMF/D3D11/DXGI chỉ có trên Windows (`#[cfg(windows)]`).
- Build cục bộ Android: cần NDK + `cargo install cargo-ndk`; chạy lệnh `cargo ndk` ở trên rồi `cd apps/android && gradle assembleDebug` (hoặc `./gradlew`). Mã Kotlin KHÔNG build được trong môi trường Claude (ghi chú rủi ro ở bug `2026-12-06-frozen-block-...`): đọc kỹ trước khi đẩy, dựa CI để biên dịch.
- Lưu ý: Claude không chạy được thực nghiệm trên phần cứng AMD/Android; bạn cũng vậy nếu chỉ có repo. Mọi kết luận phải do chủ chạy và gửi lại log/bench/video.

---

## 8. Câu hỏi cho chủ và dữ liệu cần xin (gửi trước khi đoán tiếp)

1. Video quay màn hình tablet (điện thoại quay Tab ở 120/240 fps nếu được) lúc có xé và lúc có khối đứng yên; ghi mốc thời gian.
2. Xé xảy ra ở game nào, chế độ hiển thị nào (fullscreen / borderless / windowed), VSync bật hay tắt, FPS giới hạn bao nhiêu? Có xảy ra ở Windows desktop thường (kéo cửa sổ, trình duyệt cuộn, phát video) không, và khi đó là cảnh gì?
3. Xé trôi hay đứng một vị trí? Ngang (hàng) hay dọc? Cùng vị trí với khối vuông không?
4. Khối vuông: kích thước tương đối (bao nhiêu % màn hình), vị trí (góc/giữa), có lặp lại đúng chỗ không, kéo dài bao lâu (<1 s, vài giây, hơn 10 s), có hết khi bạn chạm/di chuột vào vùng đó không, có hết khi nội dung vùng đó đổi không?
5. Kết nối lúc xảy ra: USB hay Wi-Fi? Có xảy ra ở cả hai không? Máy nào: Tab S10+ hay S26+, hay cả hai?
6. Log host mới nhất (`%LOCALAPPDATA%\RemoteView\logs\*.log` của phiên lỗi, và `%ProgramData%\RemoteView\`), trong đó tìm: `intra refresh ACTIVE`, `resilience:`, `encoded frame dropped`, `GPU sync`, các dòng `optional SetProperty`.
7. Log Android (màn hình "Nhật ký" hoặc `adb logcat -s RemoteView LowLatencyDecoder`), đặc biệt `video-health`, `mất khung`, `backlog`, `decoder caps`.
8. File bench mới nhất `.md` và `.json` (kể cả `bench-android.json`), chạy khi đang có hiện tượng nếu được. Lần chạy gần nhất đã có là 13:11 trên `757c779`; HEAD hiện tại là `c1fefbd` (sync tắt, intra refresh bật) nên cần bench MỚI, đặc biệt pha `gradient/A` so với `gradient/F`.
9. Phiên bản đang chạy trên cả host và Android khớp HEAD `c1fefbd`? (Dịch vụ cũ có thể chưa tự cập nhật; kiểm `RV_BUILD_SHA` trong log/bench "build `...`".)
10. Chủ có cho phép thêm tính năng ghi bitstream (mục 6 bước 2) vào bản build thử không, và cho chạy PresentMon trên host?
11. Có thể tạm thử: windowed-borderless cho game, VSync bật, FPS cap 120, tắt Xbox Game Bar/Overlay (MPO) để so không?

---

## 9. Danh sách file/dòng cần mở đầu tiên

| Việc | File:dòng |
|---|---|
| Vòng capture, bỏ khung no-op, ReleaseFrame | `crates/host-win/src/capture_win.rs:491-640` |
| Convert BGRA->NV12 (VideoProcessor, ring, lease) | `crates/host-win/src/encode/amf.rs:663-870` |
| Thuộc tính AMF HEVC | `crates/host-win/src/encode/amf.rs:1385-1455` |
| Submit / pipeline / output | `crates/host-win/src/encode/amf.rs:1742-1960` |
| Đổi bitrate/MaxAU/fps live | `crates/host-win/src/encode/amf.rs:1996-2070`, `crates/host-win/src/engine.rs:1046` |
| Vòng video, `dirty`, await_key, gửi khung | `crates/host-win/src/engine.rs:1102-1620` |
| Hàng đợi video -> session, IDR coalesce | `crates/host-win/src/engine/multi.rs` (~404, ~539) |
| Gửi khung (FEC + seal) | `crates/session/src/host.rs:333` |
| FEC / lắp ghép | `crates/transport/src/fec.rs:122-300` |
| Nhận khung phía client | `crates/session/src/client.rs:198, 418-480` |
| Decoder Android | `apps/android/app/src/main/java/com/remoteview/client/decoder/LowLatencyDecoder.kt` (598, 692, 805-860) |
| Trình chiếu | `apps/android/app/src/main/java/com/remoteview/client/render/FramePresenter.kt:65-110` |
| GPU sync / TearProbe | `crates/host-win/src/gpu_sync.rs` |
| Bộ đếm sức khoẻ | `crates/host-win/src/health.rs`, `crates/session` `VideoHealth` |
| Ghi chép lịch sử | `docs/vault/bugs/2026-12-06-tearing-gpu-hazards.md`, `...-frozen-block-reference-corruption.md`, `decisions/ADR-0012..0014`, `docs/handoff/03..05` |

Lời khuyên cuối: đừng thêm cơ chế "chữa" nào nữa cho đến khi bước 1 và 2 cho biết lỗi nằm ở phía nào của mạng. Hai bản sửa trước đều đúng về lý thuyết nhưng không có bằng chứng thực nghiệm và không giải quyết được triệu chứng.
