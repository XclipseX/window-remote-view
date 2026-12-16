---
type: bug
date: 2026-12-06
tags: [video, idr, reference-corruption, amf, usb, android, intra-refresh, resilience]
---
# Khối hình chữ nhật ĐỨNG YÊN trong khi phần còn lại vẫn chạy (USB, HEVC AMF 2800x1752@120, GOP vô hạn)

Triệu chứng (chủ): dùng bình thường qua USB, thỉnh thoảng một vùng hình chữ nhật không cập nhật nữa, phần còn lại vẫn chuyển động, một lúc sau mới hết. Không phải xé hình cổ điển.
Chẩn đoán: mất / bỏ / sai thứ tự một khung P (hoặc một phần) -> các P sau tham chiếu vùng hỏng -> vùng đó không được mã hoá lại (P-skip) cho tới khi nội dung vùng đổi, có IDR, hoặc idle-repeat. Với GOP vô hạn + chỉ IDR theo yêu cầu thì KHÔNG có gì tự chữa.

## Nguyên nhân tìm thấy (file:line TRƯỚC khi sửa)
Host:
1. `engine.rs:1289-1291` - kênh video->session đầy (`sync_channel(4)`) => bỏ khung đã mã hoá và chỉ đặt `sh.idr`; các delta đã mã hoá/đang bay (pipeline depth 2) vẫn được gửi và tham chiếu khung đã bỏ => vỡ khối tới khi IDR tới. Sửa: `await_key` - bỏ (không gửi) mọi delta cho tới khi có khung key, ép lại IDR mỗi 400 ms nếu chưa thấy; khung key bị bỏ cũng kích hoạt.
2. `engine/multi.rs:539` (và `engine.rs:2729` chế độ đơn) - `send_video_frame` lỗi giữa chừng chỉ đặt `sh.idr`, client đó vẫn nhận delta kế tiếp. Sửa: `need_key = true` cho client đó (chế độ đơn: biến `need_key`).
3. `engine/multi.rs:404` - `RequestIdr` bị GỘP (coalesce 250 ms) bị NUỐT hẳn; client chỉ xin một lần mỗi lần mất => nếu mất khung xảy ra ngay sau một IDR vừa cấp thì không bao giờ được chữa. Sửa: yêu cầu bị gộp được HOÃN và cấp khi hết cửa sổ (`DEFERRED_IDR_AT_MS`); USB dùng cửa sổ 120 ms thay vì "luôn cấp".
4. `encode/amf.rs:1730-1733, 1757, 1821` + `engine.rs:1525` (`dirty = false` sau `encode_units`) - AMF từ chối khung (hàng đợi đầy/kẹt) nhưng engine coi như đã mã hoá; nếu màn hình ngừng đổi ngay sau đó thì thay đổi cuối không bao giờ được mã hoá (vùng cũ nằm yên cho tới lần đổi/keepalive kế). Sửa: `VideoEncoder::take_skipped()` -> engine giữ `dirty = true` và nộp lại ở nhịp kế.
5. `encode/amf.rs:1755` - cờ `key` của khung lấy từ YÊU CẦU, không từ bitstream: nếu driver bỏ qua `ForcePictureType` thì khung P bị gắn "key" (client xoá trạng thái chờ IDR trên khung không chữa được gì). Sửa: `annexb_is_key()` đọc NAL thật (HEVC 16..23, H.264 type 5); ép lại tối đa 3 lần liên tiếp.
6. Không có cơ chế tự chữa nào khi không có tín hiệu: GOP vô hạn, `HEVC_INTRA_REFRESH...` không dùng (hằng đã khai báo, bỏ từ commit trước vì `=0` trả `AMF_INVALID_ARG`). Sửa: intra refresh (xem dưới) + IDR định kỳ dự phòng.
Client (Rust, `crates/session/src/client.rs`):
7. `client.rs:130` - `maybe_request_idr` return ngay nếu `reliable` (USB) => phát hiện gap/evict chỉ để đếm, KHÔNG xin IDR trên USB. Sửa: bật cả USB (<= 4 yêu cầu/giây, lùi tới 1 s), tự xin lại sau 700 ms nếu chưa có key frame (`idr_outstanding`).
8. `client.rs:354-367` - khung hỏng (độ dài sai) `return` im lặng không xin IDR; khung hoàn tất MUỘN sau khung mới hơn (đảo thứ tự) vẫn được đưa vào decoder (P cũ sau P mới). Sửa: khung hỏng/muộn bị bỏ + xin IDR; khung key luôn được nhận và đặt lại bộ đếm id.
Client (Android `decoder/LowLatencyDecoder.kt`):
9. `feedLocked` (`getInputBuffer(idx) ?: return true`, dòng 578; catch `IllegalStateException`/`CodecException` dòng 605-609) - khung đã rút khỏi hàng đợi nhưng không tới codec, không đặt `waitingForKey`, không xin IDR => P sau tham chiếu ảnh decoder chưa thấy. `onError` transient (dòng 666) chỉ `return`. Sửa: `markLostLocked()` (chờ IDR + xin IDR + đếm `framesLost`).
Đã rà, an toàn (không đổi): `trimBacklogLocked` chỉ bỏ khung TRƯỚC IDR gần nhất hoặc bỏ hết + chờ IDR; `FramePresenter` chỉ bỏ khung SAU giải mã; `healTick`/`StallWatchdog` flush luôn kèm xin IDR; `submitFrame` khi `decoder == null` -> decoder mới khởi động ở `waitingForKey` + `keyFrame()`.
Không tìm thấy: USB link (`usb-link/link.rs`) không bỏ gói (hàng ghi chặn khi đầy); chỉ `UsbDatagramLink::send` nuốt lỗi gửi -> nay đếm vào `write_errors`.

## Tự chữa (an toàn mạng lưới)
- Client: mọi gián đoạn `frame_id`, khung muộn/hỏng/evict, khung rớt trong decoder => xin IDR ngay (<= 4/s USB, <= 2/s Wi-Fi, host gộp + hoãn).
- Host: intra refresh liên tục trong AMF (`HevcIntraRefreshNumCTBsPerSlot`; H.264 `IntraRefreshMBsNumberPerSlot`, thử tên phụ `IntraRefreshNumMBsPerSlot`). Mặc định chu kỳ 120 khung (2800x1752 HEVC: 1232 CTB/64x64 => 11 CTB/khung ≈ 112 khung ≈ 0,93 s @120 fps). Chỉnh: `RV_INTRA_REFRESH_FRAMES=<8..1200>`, `0|off` tắt. Là cài đặt chịu lỗi, KHÔNG đổi profile/preset/usage/rate control. Ghi lại giá trị đọc ngược; nếu driver từ chối thì không làm hỏng encoder (log cảnh báo), và nếu `init` fail thì dựng lại không intra refresh.
- Dự phòng khi không có intra refresh: IDR định kỳ mỗi `RV_PERIODIC_IDR_SECS` (mặc định 5 s, `0|off` tắt) CHỈ khi bitrate >= 20 Mbps; dưới ngưỡng thì chỉ còn RequestIdr/gap.
- Log: `resilience: self-healing mechanism = intra-refresh (full cycle N frames) | periodic IDR every N s | none`; `amf: intra refresh ACTIVE ...`.
- Bộ đếm: host `health.rs` (IDR nhận/cấp/gộp/hoãn, khung mã hoá bị rớt, delta bỏ khi chờ IDR, lỗi gửi, IDR định kỳ, cờ key sai, encoder từ chối khung) -> bench `phases[].resilience`, bảng "Host theo phase", hint `RESIL`; client Rust `VideoHealth` (frames/keyframes/gaps/missing/late/corrupt/evicted/idr_sent/idr_resent) qua JNI `nativeGetVideoHealth`, log `video-health` (<= 1/s khi có biến động); Android HUD dòng "pre-dec bỏ X (mất Y) · IDR xin A+B · gap · trễ · lỗi" và `bench-android.json` (`predecode_dropped`, `decoder_lost`, `decoder_key_requests`, `video_health`).
- Bench A/B: pha `gradient/F` (intra refresh tắt) so với `gradient/A` -> hint RESIL ghi chênh bitrate. (Kết quả thật: chờ chủ chạy bench; chưa đo được ở đây.)

## Chủ cần theo dõi
- Log host: `resilience: self-healing mechanism = ...` (mong đợi `intra-refresh`); nếu thấy `intra refresh unavailable` => driver không hỗ trợ, đang dùng IDR 5 s (gửi log để chọn giá trị khác, vd `RV_INTRA_REFRESH_FRAMES=240`).
- Log host `video: encoded frame dropped` (kênh đầy): nếu lặp lại => đường gửi USB/Wi-Fi không theo kịp bitrate (xem bench `Ghi bulk ms p99`).
- Log client `video-health`: `gaps/late/evicted` tăng = có khung mất; `idr_sent` > 0 kèm hết đứng hình = cơ chế hoạt động.
- Bench: bảng "Tự phục hồi (cơ chế)", "IDR yêu cầu/cấp", "Khung mã hoá bị rớt"; chạy pha F để biết giá bitrate của intra refresh.
- Rủi ro đã biết: Kotlin chưa build được ở đây (đọc kỹ); thay tên property AMF H.264 chưa kiểm chứng trên driver thật (fail an toàn).


## Bổ sung: phân tích Gemini, đã xác minh (sau c1fefbd)
Ngoài chuỗi tham chiếu bị mất, hai nguyên nhân host-side được xác minh trong code: (a) no-op skip bỏ 29/30 khung có `TotalMetadataBufferSize==0` dù `AccumulatedFrames>0` (vùng đứng yên trên IddCx/SudoVDA) -> đã gỡ; (b) view VideoProcessor cache trên surface duplication sống qua `ReleaseFrame()` -> `convert_ephemeral`. Công cụ bisect: `dump_bitstream.txt`/`RV_DUMP_BITSTREAM` (xem [[sessions/2026-12-06]]): phát file .h265 bằng `ffplay`; sạch => lỗi ở truyền/giải mã (Android), có khối đứng => lỗi ở capture/encoder. Credit: Google Gemini (phân tích), kiểm chứng + port: Claude.
