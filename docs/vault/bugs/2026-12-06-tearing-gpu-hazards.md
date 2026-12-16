---
type: bug
date: 2026-12-06
tags: [tearing, capture, amf, gpu-sync, bench]
---
# Xé hình ngang khi chơi game (2800x1752@120 HEVC AMF)

Triệu chứng: khi chơi game, hình thỉnh thoảng xé ngang (nửa khung thời điểm này, nửa thời điểm khác); desktop/cuộn thì bình thường.
Phân tích tĩnh (chưa có máy AMD để tái hiện): chưa chứng minh được 100% nguyên nhân, nhưng tìm được 3 lỗ hổng thật trong đường GPU của chính RemoteView, đều chỉ lộ ra khi GPU bận (game) và encoder pipelined.

## Nguyên nhân (file:line trước khi sửa -> nơi sửa)
1. **Không có đồng bộ hoàn tất GPU**: `D3dNv12Ring::convert` chỉ `ctx.Flush()` (submit, KHÔNG chờ) rồi `capture_win.rs` gọi `ReleaseFrame()` và giao texture NV12 cho AMF. Dưới tải game (GPU priority -3 của thiết bị capture => VideoProcessorBlt bị xếp sau game) VideoProcessorBlt còn chạy khi (a) DWM nhận lại bề mặt duplication và ghi khung kế, (b) VCN/AMF bắt đầu đọc NV12 chưa ghi xong => khung lai hai thời điểm. Sửa: `gpu_sync::GpuEvent::settle()` = `ID3D11Query(EVENT)` + Flush + chờ có hạn 20 ms, gọi ngay sau Blt (`encode/amf.rs:848`, đường BGRA copy `amf.rs:899`, `capture_win.rs:628`) và TRƯỚC `ReleaseFrame`.
2. **Texture ring bị ghi đè khi AMF còn đọc**: vòng NV12 của capture chỉ 6 slot round-robin, không biết slot nào AMF (depth 2..4) / `last_frame` của engine còn giữ; đường BGRA copy chỉ **2 slot** (`copies: [_; 2]`) trong khi AMF pipelined depth 2 đọc trực tiếp texture đó (BgraDirect) -> VideoProcessor/CopyResource ghi đè giữa lúc VCN đọc. Sửa: `gpu_sync::SlotSet` + `Lease` (đếm tham chiếu theo slot): slot chỉ được ghi lại khi không còn khung/`PendingFrame`/`last_frame` nào giữ lease; hết slot thì chờ <= 4 ms, quá hạn mới ghi đè slot cũ nhất (đếm `slot_overruns`, không để màn hình tĩnh bị treo). Vòng 8 slot (`amf.rs:311`, `capture_win.rs:20`), `PendingFrame._lease` (`amf.rs:1755`), chế độ đồng bộ giữ 3 lease gần nhất (`amf.rs:1804`).
3. Ghi nhận (không phải lỗi): đường fallback BGRA ring của encoder (`D3dBgraRing`) cũng đã theo lease + chờ.

## Công tắc
- CẬP NHẬT (cuối ngày): `RV_GPU_SYNC` nay mặc định TẮT (`RV_GPU_SYNC=1|on|true|yes` bật) vì bench 13:11: capture+convert ~0,8 -> ~3,8 ms, 3D riêng 0,5% -> 4,3%, scroll 1% low 71 -> 36, khung trễ 0,4% -> 3,4%, còn bài kiểm xé thấy 0 khung xé khi tắt; xem [[decisions/ADR-0014-frozen-block-resilience-and-gpu-sync-default]]. Lease slot luôn bật (không tốn gì).
- (ghi chú cũ) `RV_GPU_SYNC=0|off|false|no` từng tắt chờ GPU khi mặc định còn BẬT.
- Không đổi profile/preset/usage/bitrate của encoder; chất lượng pixel không đổi. Chi phí: luồng video chờ thêm đúng thời gian GPU làm VideoProcessor (thường < 1 ms khi rảnh; bench báo `gpu_sync.wait_ms_mean`).

## Nguồn xé (không kiểm soát được)
Game present với tearing (VSync tắt / DXGI_PRESENT_ALLOW_TEARING / independent flip). DWM duplication snapshot cả bề mặt nên thường KHÔNG tái tạo vệt xé của màn hình thật, nhưng game không giới hạn FPS vẫn gây nhịp lệch. Bench đo `source.presents_faster_than_refresh_pct` (DWM present cách nhau < 60% chu kỳ làm tươi); >= 20% thì gợi ý bật VSync trong game / giới hạn FPS bằng tần số màn hình ảo (120 Hz).

## Phía client (đã rà, không đổi)
- Android: `FramePresenter`/`LowLatencyDecoder` dùng `releaseOutputBuffer(idx, ns)` lên SurfaceView (SurfaceFlinger ghép nguyên tử theo vsync) -> không tự gây xé.
- Mất khung/ref: host đã đặt IDR khi bỏ delta (`engine.rs` ~1291), khi loss/timeout; `onError` recoverable -> `flush()`, không recoverable -> recreate. Khung hỏng do mất ref trông giống xé nhưng sẽ hết sau IDR kế.

## Bench "Kiểm tra xé hình" (mặc định bật, +20 s)
Pha `tear/A` (đồng bộ theo cài đặt) và `tear/B` (`gpu_sync=false`): cửa sổ mẫu thử tô MỘT màu phẳng đổi mỗi repaint (6 màu) + dải đếm khung trên/dưới; capture đọc ngược NV12 (staging) sau convert, lấy 12 điểm (3 hàng trên/giữa/dưới x 4 cột) và coi khung là "xé" nếu không đồng màu (`gpu_sync::is_torn`). Báo cáo: `phases[].tear {checked,torn,torn_pct,distinct_colors,examples}`, `gpu_sync {waits,wait_ms_mean,timeouts,slot_waits,slot_overruns}`, `source {...}`, hint `TEAR`. Chỉ phát hiện xé do capture/convert (trước encoder); xé do VCN đọc sớm không thấy được ở đây (xem log/hình thật).
Hạn chế: nếu >90% khung bị coi "xé" thì mẫu thử không phủ kín màn hình (DPI/vị trí cửa sổ) chứ không phải xé thật (hint tự nói).

## Chủ kiểm tra
1. Chạy Benchmark (mặc định đã có pha tear): `tear/A` phải 0 khung xé; `tear/B` (tắt sync) cho biết sync có tác dụng không.
2. Chơi game có VSync BẬT rồi TẮT: còn xé khi VSync bật => lỗi nằm ở encoder/VCN/client; chỉ xé khi VSync tắt => nguồn.
3. Thử `RV_GPU_SYNC=0` để so (nếu hết xé và không đổi gì thì không phải nguyên nhân chính); `RV_AMF_PIPELINE=0` để loại trừ pipelining.
4. Log mở đầu: `capture: GPU sync before ReleaseFrame/AMF submit = on`.


## Bổ sung: DXGI duplication contract (Gemini, đã xác minh)
Mọi tham chiếu COM tới texture duplication (kể cả view) phải được thả TRƯỚC `ReleaseFrame()`. `D3dNv12Ring::convert` cũ cache view nên vi phạm; capture_win nay dùng `convert_ephemeral` + `drop(tex)` trước `ReleaseFrame()`. Chưa kiểm chứng trên phần cứng AMD: chạy bench pha tear sau bản build kế tiếp. Chi tiết: [[sessions/2026-12-06]].
