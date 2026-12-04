---
type: decision
status: accepted
date: 2026-12-04
---
# ADR-0010: Capture chuyển thẳng bề mặt DXGI sang NV12, bỏ CopyResource BGRA

## Bối cảnh
Mỗi khung 2800x1752 BGRA nặng 19,6 MB. Ở 120 fps, `CopyResource` bề mặt Desktop Duplication đọc+ghi 4,7 GB/s, AMF lại đọc thêm 2,35 GB/s để tự đổi BGRA->NV12. iGPU dùng chung LPDDR5X với game nên đây là băng thông tranh trực tiếp ("AMF nhận BGRA không tốn" nhiều khả năng sai: nó chạy shader đổi màu trên GFX/compute).

## Quyết định
- `capture_win.rs`: khi encoder yêu cầu (`VideoEncoder::nv12_capture_size`), `DesktopDuplicator::acquire` tạo input view VideoProcessor ngay trên texture của DXGI, `VideoProcessorBlt` BGRA->NV12 (BT.709 limited, vòng 4 texture NV12 đã căn 64x16) rồi `ReleaseFrame`. Chỉ giữ NV12 7,4 MB làm `last_frame` (lặp khung sàn fps).
- Tự lùi về đường cũ (CopyResource BGRA 2 slot) nếu `CreateVideoProcessorInputView`/`Blt` lỗi trên texture DXGI (log `capture: VideoProcessor cannot read the duplication surface`); mỗi lần mở lại duplication thử lại.
- `amf.rs`: đường vào mặc định là NV12 (`Nv12Input`), nhận khung đã đổi sẵn (`CapturedFrame::nv12_size`) hoặc tự đổi bằng VP nếu khung là BGRA. BgraDirect/BgraRing chỉ còn là phương án dự phòng (hoặc ép bằng env `RV_AMF_INPUT=bgra`).
- Khung NV12 chỉ AMF dùng được: MF/OpenH264 cần BGRA. Khi phải dựng lại encoder khác kích thước/loại, `engine.rs` gọi `Capturer::reopen()` để DXGI giao lại cả màn hình dạng BGRA (khung đầu sau khi mở lại luôn được giao).
- Thêm: bỏ `GetFrameDirtyRects` mỗi khung (chỉ dùng TotalMetadataBufferSize), bỏ qua present không đổi vùng nào (chỉ khi output đã từng báo metadata; mỗi khung thứ 30 vẫn giao), không acquire khi khung chờ đã sẵn cho slot kế (không chuyển đổi thừa).

## Màu
Mọi đường đều ra BT.709 **limited** và VUI ghi đúng điều đó (nominal range STUDIO, primaries/transfer/matrix = BT.709). Bug tìm thấy: `AMF_COLOR_PROFILE_FULL_709` trong `amf_ffi.rs` là 4, giá trị thật trong `ColorSpace.h` là 7 -> AMF từ chối (kết quả bị `let _ =` nuốt). Đã sửa, mọi `SetProperty` màu đều log lỗi, và log một dòng đọc ngược (`amf: color ...`) + parse VUI từ SPS (`amf: hevc VUI ...`, cảnh báo nếu lệch).

## Không đổi (quyết định của chủ)
Profile / preset (SPEED) / usage / VBAQ / pre-analysis giữ nguyên; chất lượng chỉ cải thiện bằng sửa đúng code (MaxAUSize 6x USB / 4x LAN thay vì 1,5x, FrameRate của rate control theo fps thật).

## Hệ quả / rủi ro
- Driver có thể từ chối VP input trên texture DXGI -> tự lùi, hiệu quả băng thông mất nhưng vẫn chạy.
- Đổi màu BGRA->NV12 chuyển từ AMF sang VideoProcessor (engine khác): đo Task Manager (3D / Video Processing / Compute) để so.
- `game_priority` (mặc định bật, `--game-priority off` để tắt): `IDXGIDevice::SetGPUThreadPriority(-3)` trên thiết bị capture/convert; EcoQoS cho luồng devices/textfocus; luồng video/session đặt tường minh không throttle.
