---
type: bug
date: 2026-12-04
---
# AMF: hằng số màu FULL_709 sai (4 thay vì 7) và lỗi SetProperty bị nuốt

- Triệu chứng nghi ngờ: ảnh hơi "gắt" / đen bị cắt trên Android; không có log nào.
- Nguyên nhân gốc: `amf_ffi.rs` `AMF_COLOR_PROFILE_FULL_709 = 4`; theo `components/ColorSpace.h` (`AMF_VIDEO_CONVERTER_COLOR_PROFILE_ENUM`): 601=0, 709=1, 2020=2, JPEG/FULL_601=3, FULL_709=7, FULL_2020=8. 4 không hợp lệ nên AMF trả INVALID_ARG và đoạn code cũ dùng `let _ =` nên không ai biết. VUI cũng không đặt primaries/transfer/matrix.
- Sửa: hằng số đúng; mọi đường (BGRA/NV12/H.264/HEVC) khai báo BT.709 limited tường minh + VUI BT.709; `set_opt` log lỗi; log đọc ngược sau Init; log VUI thật trong SPS và cảnh báo lệch.
- Cách kiểm trên máy: log `amf: color ...` và `amf: hevc VUI: video_full_range=0 (limited), primaries=1 transfer=1 matrix=1 (matches ...)`.
