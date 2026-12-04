# Báo cáo review: tối ưu CPU/GPU/băng thông và sửa Wi-Fi/LAN

Nhánh `claude/urgent-virtual-display` @ eb7c944. Dành cho chủ dự án, đọc TRƯỚC khi duyệt thay đổi code.

Lưu ý: đây là đọc code tĩnh (ba lượt review: host Windows, Wi-Fi/LAN + transport, client Android). CHƯA đo gì trên máy thật; mọi con số lợi ích là ước lượng bậc độ lớn (sai số có thể gấp đôi). "Đã xác minh" = đã đọc thẳng trong code; "giả thuyết" = suy luận từ hành vi AMF/Windows/Android, cần log hoặc phép đo.

## 1. Tóm tắt

Máy ASUS Vivobook S14 OLED phát màn hình cho Galaxy Tab S10+ (2800x1752@120) và S26+. USB về cơ bản ổn; Wi-Fi/LAN hiện không chạy và review đã tìm ra nguyên nhân cụ thể.

Năm kết luận chính:

1. Wi-Fi hỏng chủ yếu do lỗi code. Hai lỗi ĐÃ XÁC MINH: vòng nhận UDP của host thoát ngay khi gặp một lỗi `recv_from` (engine.rs ~532), và hàm kiểm tra tường lửa luôn trả "false" vì đọc sai mã hóa UTF-16 (service.rs ~1623). Thêm nghi vấn mạnh: beacon chỉ đi qua một card mạng; app Android không có timeout nên chỉ quay mãi.
2. Lỗ hổng bảo mật: ghép nối Wi-Fi không cần PIN và tường lửa mở cả mạng Public, nên ai cùng Wi-Fi cũng điều khiển được laptop. Cần xác nhận trên PC.
3. Muốn game FPS cao hơn: việc đáng làm nhất là bỏ bước sao chép nguyên khung BGRA mỗi frame (khoảng 4,7 GB/s RAM ở 120 fps, tranh với game vì iGPU dùng chung RAM), hạ ưu tiên GPU của stream, và bớt đánh thức CPU thừa.
4. Muốn hình nét hơn ở cùng bitrate: preset encoder SPEED sang BALANCED, nới giới hạn kích thước IDR đang quá chặt, và xác minh khai báo dải màu giữa host và Android.
5. Trên Wi-Fi, mất một gói UDP có thể làm hỏng hình tới 10 giây vì không ai xin IDR và FEC không bao giờ bật.

Cần chủ dự án quyết: cách xác nhận bảo mật Wi-Fi, có cho preset BALANCED không, thứ tự ưu tiên (mục 9).

## 2. Wi-Fi/LAN không chạy

### 2.1 Nguyên nhân, xếp theo mức độ

| # | Nguyên nhân | Chứng cứ | Trạng thái |
|---|---|---|---|
| 1 | Vòng nhận UDP của host chết khi gặp lỗi đầu tiên (WSAECONNRESET) | engine.rs ~529-533 `Err(_) => break`; không có `SIO_UDP_CONNRESET` | ĐÃ XÁC MINH |
| 2 | Kiểm tra tường lửa luôn "false", luật bị xóa rồi tạo lại mỗi 60 giây | service.rs ~1623 `from_utf8_lossy` trên REG_SZ UTF-16; watchdog service.rs:1854 | ĐÃ XÁC MINH |
| 3 | Beacon chỉ đi qua 1 card mạng, IP nguồn có thể sai card | discovery.rs:125-142; `iface.rs` host không dùng | Giả thuyết, khả năng cao |
| 4 | Không timeout/chẩn đoán, quay vô hạn | worker.rs:306-310 | Đã xác minh (code) |
| 5 | Lệch phiên bản host và APK về mã LAN OTP | engine.rs:1565-1572; GUI vẫn hiện PIN ngẫu nhiên (app.rs:1286-1311) | Giả thuyết |
| 6 | Cổng 47800 bận nhưng GUI không báo | multi.rs:660 chỉ ghi log | Đã xác minh |
| 7 | Quyền mạng nội bộ Android hỏi một lần, bỏ qua kết quả | MainActivity.kt:102-103, 117-121 | Code đã xác minh; tác động là giả thuyết |
| 8 | Socket Android không gắn vào mạng Wi-Fi | jni_bridge.rs:548-554 là hàm rỗng | Giả thuyết |

Giải thích:

- Nguyên nhân 1 (đã xác minh): trên Windows, gửi gói tới tablet đã đóng socket (app vào nền, bị kill, thử lại với cổng nguồn mới) làm lần `recv_from` kế tiếp trả `WSAECONNRESET`. Code `break`: luồng nhận kết thúc, beacon bị hủy, socket dựng lại sau khoảng 1 giây. Mỗi lần kết nối lại có thể làm chết kênh LAN, khớp với "vẫn không chạy sau các bản sửa gần đây".
- Nguyên nhân 2 (đã xác minh): chuỗi UTF-16 đọc như UTF-8 nên không bao giờ khớp. Log luôn ghi `firewall_47800=false` (sai), và mỗi phút chạy `netsh delete rule` rồi `add rule`; giữa hai lệnh không có luật, nếu add lỗi thì mất hẳn.
- Nguyên nhân 3 (giả thuyết): Windows gửi broadcast qua một card có metric thấp nhất; laptop thường có thêm vEthernet (Hyper-V/WSL), VPN, Docker, nên beacon có thể không ra Wi-Fi hoặc tablet lấy IP card sai làm đích.
- Nguyên nhân 4: tường lửa chặn, AP isolation và thiếu quyền đều trông giống nhau trên tablet (vòng quay vô tận).

### 2.2 Vấn đề bảo mật

Đã xác minh: LAN dùng mã cố định "000000" (engine.rs:1565-1572); host không có danh sách thiết bị và không hỏi xác nhận; mọi client `Established` đều chèn được input, kể cả Ctrl+Alt+Del và màn hình khóa khi service chạy SYSTEM; tường lửa mở profile `any`, gồm Public. Ở quán cà phê hay trường học, ai quét UDP 47800 cũng điều khiển được laptop.

Đề xuất (trust on first use):

- Khóa thiết bị lạ kết nối lần đầu: GUI/khay hỏi "Cho phép <tên thiết bị> (IP)?". Khóa được chấp nhận lưu vào `%ProgramData%\RemoteView\trusted.json`; lần sau vào thẳng (vẫn một chạm).
- Luật tường lửa mặc định `private,domain`; Public chỉ bật khi người dùng chọn.

Công sức trung bình; nên làm trước khi dùng ngoài mạng nhà.

### 2.3 Kế hoạch sửa

P0 (làm trước, từng việc nhỏ, kiểm thử độc lập):

1. Tắt `SIO_UDP_CONNRESET` bằng `WSAIoctl` sau bind; `ConnectionReset` thì `continue`; thêm test (S).
2. Đọc registry đúng UTF-16, khớp `|Name=...|`, chỉ tạo lại khi thật sự thiếu, không xóa trước (S).
3. Android: sau khoảng 8 giây không có gói vào thì báo lỗi kèm lý do (tường lửa, khác mạng, AP isolation, thiếu quyền) (S).
4. Beacon theo từng card: bind theo IP card, gửi tới broadcast của subnet, đưa IP thật vào beacon, quét lại mỗi 5 giây, ưu tiên Wi-Fi/Ethernet hơn card ảo (M).
5. Log chế độ ghép nối và số build khi tạo slot LAN; thêm số build vào beacon để Android báo "host cũ" (S).
6. Đưa lỗi bind LAN lên GUI; GUI không tự bật worker con khi service đang khỏe (S-M).

P1: TOFU (mục 2.2); IDR theo mất khung (mục 5); banner quyền mạng nội bộ và gắn socket vào mạng Wi-Fi; pacing và nền FEC; gửi lại msg3 (mất msg3 hiện cho ra lỗi "sai PIN" giả); thay thẻ PIN/QR trong GUI bằng danh sách địa chỉ và trạng thái cổng/tường lửa.

### 2.4 Checklist chủ dự án tự kiểm tra

Trên laptop (PowerShell quản trị):

1. `Get-Process RemoteViewSvc,RemoteView | Select Id,Path,StartTime`: service và GUI phải cùng bản mới nhất.
2. `Get-NetUDPEndpoint -LocalPort 47800`: đúng một tiến trình, `0.0.0.0`. Hai dòng hoặc không dòng nào là cổng bận.
3. `Get-NetFirewallRule -DisplayName "RemoteView*"`, và kiểm tra luật Block (`Get-NetFirewallRule -Action Block | ? DisplayName -match "RemoteView"`): luật Block do lỡ bấm "Deny" thắng luật Allow.
4. `Get-NetFirewallProfile | Select Name,AllowInboundRules`: nếu False thì mọi luật Allow bị vô hiệu.
5. `Get-NetIPConfiguration`: ghi IP Wi-Fi, xem có card ảo/VPN hoặc hai card cùng subnet với tablet.

Trên tablet: cùng SSID, tắt dữ liệu di động và VPN, cấp quyền "Thiết bị lân cận" và "Mạng nội bộ"; màn Chẩn đoán trong app phải thấy số host phản hồi beacon từ 1 trở lên. Danh sách trống nhưng gõ tay `IP:47800` chạy là lỗi beacon; cả hai không chạy là tường lửa, AP isolation hoặc quyền.

Dòng log cần tìm (`%ProgramData%\RemoteView\logs`):

- `LAN: listening on 0.0.0.0:47800`: socket tốt. Thay bằng `thử lại sau 5 s` là cổng bận.
- `LAN: rx handshake msg1 from <ip:port>`: gói đầu đã tới host. Tablet gửi mà thiếu dòng này là tường lửa, AP isolation hoặc sai IP.
- `link lost (lan): udp receiver stopped`: chính là lỗi nguyên nhân 1; sau khi sửa phải biến mất.
- `firewall: added rule` lặp mỗi phút, hoặc `firewall_47800=false` khi luật có thật: nguyên nhân 2.
- `both: client lan đã kết nối` rồi `Hello`/`DeviceInfo`: bắt tay thành công.

Trên Android: datagram ra lớn hơn 0 mà vào bằng 0 là gói đi nhưng không về; `state=0` kẹt là nguyên nhân 4.

## 3. Giảm tải laptop để chơi game FPS cao hơn

Một khung BGRA 2800x1752 nặng 19,6 MB. Ở 120 fps, riêng bước sao chép đọc 2,35 GB/s và ghi 2,35 GB/s, AMF đọc thêm 2,35 GB/s để đổi màu. iGPU dùng chung LPDDR5X nên đây là băng thông tranh trực tiếp với game.

| Hạng mục | Lợi ích ước tính | Chắc chắn | Công sức | Rủi ro |
|---|---|---|---|---|
| H1. Bỏ `CopyResource` toàn khung (capture_win.rs:420); đổi surface duplication sang NV12 bằng VideoProcessor, chỉ giữ NV12 7,4 MB | Giảm 40-50% băng thông do host gây ra | Phép sao chép: đã xác minh; "AMF nhận BGRA không tốn" nhiều khả năng sai: giả thuyết | M | Trung bình: driver có thể từ chối; giữ đường cũ làm dự phòng |
| H2. Ưu tiên GPU thấp (`SetGPUThreadPriority` -3..-5) và EcoQoS cho luồng không realtime; chưa có gì như vậy trong repo | Tăng FPS thấp 1% khi iGPU bão hòa | Giả thuyết | S | Trung bình: stream có thể trễ khi GPU quá tải; làm thành cài đặt |
| H3. Win11 có thể bỏ qua `timeBeginPeriod(1)` của tiến trình nền (engine.rs:330); thêm `IGNORE_TIMER_RESOLUTION` | Ổn định nhịp khung; có thể giải thích "120 fps đôi khi dừng ở ~64" | Giả thuyết, kiểm bằng `clockres` | S | Thấp |
| H4. `adb devices` và dò USB mỗi 2 giây kể cả khi đang stream (engine.rs:1446, 1491-1497) | 0,5-2% một lõi, kèm `adb.exe` chạy cạnh game | Đã xác minh | S | Thấp |
| H5. Dò UIA focus mỗi 150 ms, cả khi chơi game (textfocus.rs:15, 454) | Bớt đánh thức; UIA có thể kéo Chrome/Electron/Discord vào chế độ accessibility, tốn CPU | Việc dò: đã xác minh; tác dụng phụ: giả thuyết | S | Thấp |

## 4. Hình nét hơn ở cùng bitrate

Bitrate hiện tại (tính từ code): Auto 120 fps chất lượng 85 khoảng 47 Mbps; Sharp 60 fps khoảng 56 Mbps. Đủ cho desktop, hơi thấp cho game chuyển động mạnh.

| Hạng mục | Lợi ích | Chắc chắn | Công sức | Rủi ro |
|---|---|---|---|---|
| N1. Preset HEVC SPEED sang BALANCED (amf.rs:948), bật VBAQ (amf.rs:989), thử `MAX_NUM_REFRAMES` 2 | Ước tính 5-12% bitrate tương đương; chữ sạch hơn; thêm 1-2 ms encode, VCN là engine riêng nên FPS game không đổi | Giả thuyết | S | Thấp-trung; tự lùi về SPEED khi `encode_ms` vượt 0,7 chu kỳ khung trong 2 giây |
| N2. `MaxAUSize` hiện chỉ 1,5 lần khung trung bình (khoảng 73 KB, amf.rs:71-74, 971, 1189) trong khi `MaxQP_I=36`, `MaxQP_P=38` | IDR và cảnh kéo/cuộn bớt mờ; hết kiểu "mờ rồi tinh chỉnh dần" | Số liệu: đã xác minh; cách AMF giải mâu thuẫn QP/AU: giả thuyết | S | Thấp. Đề xuất USB tối thiểu 6 lần, LAN khoảng 4 lần; cân nhắc hạ MaxQP_P xuống 32 khi băng thông dư |
| N3. Khai báo màu: host đặt `FULL_709` cho đường BGRA nhưng bỏ qua kết quả bằng `let _ =` (amf.rs:1000-1008), đường NV12 dùng STUDIO, MF dùng 16-235; Android không đặt `KEY_COLOR_RANGE/STANDARD/TRANSFER` (LowLatencyDecoder.kt:568-587) | Nếu sai: đen bị cắt, trắng cháy hoặc xám; sửa gần như miễn phí | Thiếu log: đã xác minh; hành vi VUI: giả thuyết | S (log), M (báo range qua StreamConfig) | Thấp |
| N5. `HEVC_FRAME_RATE` cố định theo fps cấu hình (amf.rs:972): game thật chạy 60 fps trên cấu hình 120 thì mỗi khung chỉ có nửa lượng bit được phép | Tới gần 2 lần bit/khung miễn phí | Code: đã xác minh; AMF đổi động: giả thuyết | M | Trung bình |

Về 4:2:0: VCN không encode 4:4:4 và Android không giải mã 4:4:4, nên độ nét chữ chỉ cải thiện qua QP, không qua chroma. Không bật Main10 (nội dung SDR 8-bit không được lợi).

AV1: hiện KHÔNG khả thi. Host chưa có encoder AV1 (encode/mod.rs:22-28) dù client quảng bá; ghi chú trong code (`DisplayCaps.kt:44`) cho biết giải mã AV1 trên Dimensity mất 18-25 ms/khung, không giữ nổi 120 fps (8,3 ms). Chỉ xét lại cho chế độ 60 fps sau khi đo `decode_us`.

## 5. Băng thông và ổn định khi mất gói (Wi-Fi)

Đã xác minh: host chạy GOP 1200 khung (10 giây), `GOPS_PER_IDR=0` (amf.rs:63, 982), nên IDR chỉ xuất hiện khi client xin. Client bỏ khung chỉ ghi thống kê (`sync_evicted`, client.rs ~150), không xin IDR. Host vứt `loss_permille` (engine.rs:2114) và chỉ gọi `set_loss(0.0)`, nên FEC (fec.rs:30) không bao giờ bật trên LAN. Một khung P khoảng 90 gói; mất gói Wi-Fi 0,1-0,5% làm hỏng 9-36% khung P mỗi giây, hình vỡ cho tới IDR kế.

Lỗ hổng thứ hai (đã xác minh): khi hàng đợi decoder đầy, decoder xóa hết và chỉ xin IDR một lần (LowLatencyDecoder.kt:442-448); nếu IDR mất một gói, `healTick` bị chặn bởi điều kiện "idle" (SessionController.kt:241-243) và hình đứng tới khi tạo lại surface.

| Hạng mục | Nội dung | Công sức | Rủi ro |
|---|---|---|---|
| B1. Sửa healTick | Khi đang chờ keyframe thì xin lại IDR với backoff 250/500/1000 ms | S | Thấp |
| B2. IDR theo mất khung | Client xin IDR khi `evicted` tăng hoặc `frame_id` nhảy, có giới hạn tần suất; host thêm lưới an toàn cho riêng client LAN: 2-4 giây không có IDR thì ép một lần | S | Thấp-trung (IDR tạo burst) |
| B3. FEC thích ứng | Host đọc `loss_permille` vào `set_loss`; nền khoảng 5-8% parity từ đầu trên LAN; client đo mất gói theo shard thay vì theo khung. Hiện tỷ lệ là loss*2+5% và phản ứng sau hơn 1 giây (fec.rs:19, 33-40) | M | Thấp |
| B4. Pacing | `Pacer` đã viết nhưng không được dùng. Host đẩy cả IDR (250-500 gói) trong dưới 1 ms (host.rs ~260-300) nên AP/NIC bỏ gói đúng ở IDR. Thêm hàng đợi theo khoảng 1,3 lần bitrate, `SO_SNDBUF` 1-2 MB, DSCP EF | M | Trung bình |
| B5. Thích ứng bitrate | Hook `set_bitrate_live` đã có (engine.rs:1042) nhưng `loss`/RTT/`recv_kbps` bị bỏ (engine.rs:2114, multi.rs:409). Làm AIMD: giảm 20-30% khi mất gói kéo dài, hồi chậm. Hiện hàng đợi gửi đầy sẽ ép IDR (engine.rs:1106), gây "thác IDR" | M-L | Trung bình |
| B9. Intra-refresh, LTR, NACK | Giải pháp dài hạn thay IDR (hằng số đã khai báo nhưng chưa dùng: amf_ffi.rs:451) | L | Trung bình |

## 6. Phía Tab/điện thoại

| Hạng mục | Chi tiết | Tác động | Công sức |
|---|---|---|---|
| A1. Worker Rust thức dậy 500 lần/giây khi rảnh (`recv_timeout(2 ms)`, worker.rs:230) | Đã xác minh | Khoảng 1-2% một lõi, chặn idle sâu khi desktop tĩnh | S |
| A2. ADPF đăng ký sai luồng: chỉ có `rv-codec` gần như rảnh, không có `rv-udp-recv`/`rv-session`; báo "decode latency" như thời gian CPU (SessionController.kt:630-636, 694-700) | Giả thuyết, tin cậy trung bình | Tốn pin, nóng; luồng cần boost không được boost | M |
| A3. Quét byte toàn khung tìm keyframe trên mọi khung P (SessionController.kt:845) | Đã xác minh | 0,1-0,2 ms mỗi khung, khoảng 1-2% một lõi | S |
| A6. `preferredDisplayModeId` ghim 120 Hz và `FIXED_SOURCE` (DisplayLock.kt:30-34, 52-71) | Giả thuyết, cần đo | Có thể vô hiệu hóa LTPO khi desktop tĩnh, tốn vài trăm mW tới trên 1 W | S (đo), M (sửa) |
| A7. Compose: bubble bàn phím luôn chạy transition (KeyboardBubble.kt:76-77), con trỏ gây recomposition tới 120 lần/giây (SessionScreen.kt:402), tick 500 ms luôn chạy, HUD mặc định bật | Đã xác minh | Khoảng 1-3% một lõi, giữ CPU khỏi idle sâu | S |
| A8. `ThermalGovernor` là code chết; không có phản ứng nhiệt | Đã xác minh | Chạy nhiều giờ thì hệ điều hành hạ xung đột ngột. Nên bật lại chỉ ở SEVERE trở lên, hạ bitrate 20-30% trước | S |

## 7. Những gì đã làm tốt

- Con trỏ không nướng vào video; không có khung mới thì không sao chép, không encode; màn hình tĩnh gần như không tốn thêm.
- AMF theo hướng độ trễ thấp (ULTRA_LOW_LATENCY, không B-frame, VBV 250 ms, đổi bitrate trực tiếp, chuỗi dự phòng nhiều tầng).
- Android: SurfaceView + MediaCodec trực tiếp, không shader; tắt VPP của MediaTek; chọn HEVC đúng thay vì AV1.
- Ánh xạ 1:1: stream bằng đúng 2800x1752 của tablet, không scale. Độ nét bị giới hạn bởi bitrate/QP, 4:2:0 và dải màu, không phải do client.

## 8. Kế hoạch đề xuất theo đợt

### Đo trên máy thật trước (15-30 phút)

1. Task Manager > GPU: engine "3D", "Compute", "Video Encode", "Copy" khi stream và chơi game, so với khi không stream (H1).
2. Log host: `amf: hevc-sps=` (đọc `video_full_range_flag`, `matrix_coeffs`), `encode_ms`, chế độ `bgra-direct`.
3. `clockres` khi đang stream: timer thật là 1 hay 15,6 ms (H3).
4. Android: `adb logcat -s RvDecoder RvCore` ("Output format", `Dec ms`); `dumpsys SurfaceFlinger` khi desktop tĩnh 30 giây (A6).
5. Mô phỏng mất gói 0,3-3% (`clumsy`, `tc netem`) để tái hiện B1/B2; ghi FPS và 1% low của game có và không có stream.

### Đợt 1: nhanh, ít rủi ro

| Việc | Lợi ích | Rủi ro |
|---|---|---|
| P0-1 đến P0-6 (mục 2.3) | Wi-Fi chạy, có chẩn đoán rõ | Thấp |
| B1 + B2 (healTick, IDR theo mất khung) | Hết vỡ/đứng hình kéo dài trên Wi-Fi | Thấp-trung |
| A1, A3, A7 | Bớt đánh thức, CPU, jitter trên Tab | Rất thấp |
| H3, H4, H5 | Bớt CPU nền khi chơi game | Thấp |
| N2 (nới MaxAUSize) và log màu (N3) | IDR nét hơn, biết chắc dải màu | Thấp |

### Đợt 2: cần đo và cân nhắc

| Việc | Lợi ích | Rủi ro |
|---|---|---|
| TOFU/xác nhận trên PC, tường lửa chỉ Private | Đóng lỗ hổng điều khiển từ xa | Trung bình (đổi trải nghiệm ghép nối) |
| B3 + B4 (FEC thích ứng, pacing) | Mượt trên Wi-Fi đông | Trung bình |
| N1 (BALANCED + VBAQ), N3 đầy đủ | Hình sạch hơn cùng bitrate | Thấp-trung |
| H2 (ưu tiên GPU thấp) | FPS thấp 1% tốt hơn | Trung bình |
| A2, A6, A8 (ADPF, LTPO, nhiệt); gắn socket vào mạng Wi-Fi | Pin/nhiệt Tab, hết lỗi Samsung chuyển mạng | Thấp-trung; A6 cần đo trước |

### Đợt 3: lớn, chỉ làm khi đo cho thấy cần

H1 (bỏ sao chép BGRA; hạng mục giảm tải lớn nhất cho game, rủi ro trung bình), encode gối đầu 1 khung, N5 (fps động), B5 và B9 (thích ứng bitrate, intra-refresh/LTR/NACK), AV1 chế độ 60 fps (sau khi đo `decode_us`).

## 9. Câu hỏi cần chủ dự án quyết định

1. Bảo mật Wi-Fi: (A) xác nhận trên PC lần đầu (TOFU, khuyến nghị), (B) PIN mỗi lần, hay (C) giữ "000000" nhưng chỉ mở cửa sổ ghép nối ngắn sau khi bấm nút trên PC? Tường lửa mặc định chỉ Private/Domain được không?
2. Có cho phép preset BALANCED + VBAQ (thêm 1-2 ms trễ encode) làm mặc định cho chế độ từ 90 fps trở xuống, QUALITY cho "Sharp" 60 fps, kèm tự lùi về SPEED nếu `encode_ms` quá cao không?
3. Thứ tự ưu tiên giữa (a) Wi-Fi chạy ổn, (b) game FPS cao hơn, (c) hình nét hơn. Đề xuất a, rồi b, rồi c.
4. Chế độ "Ưu tiên game" (hạ ưu tiên GPU của stream) có bật mặc định không?
5. Có đồng ý đo trước (mục 8) rồi mới làm Đợt 2 và 3, kể cả H1 không?
6. Tắt HUD FPS mặc định trên Tab: đồng ý không?
