---
date: 2026-11-30
tags: [bug, windows-service, boot, android, decoder, touch, input]
status: fixed-pending-hardware-test
---

# 4 lỗi sau log 2026-11-30 (service treo, boot không chạy, mất hình Android, touch làm máy đơ)

Log: `RemoteView-logs-20261130-091210.zip` (GUI `9ea7df5f3bdf` = host worker `9ea7df5f3bdf`; log Android trong zip chỉ là 27/11 – 28/11, KHÔNG có log S26+ và không có log sau 29/11).

## 1. GUI kẹt "Đang khởi động / Đang chạy tiến trình host..."
- Bằng chứng: service log `2026-11-30 08:45:25.502 stopping worker pid 49712 (system resumed from sleep)` → `08:45:28.503 worker pid 49712 did not stop in time: terminating` → **không bao giờ có** `worker pid .. exited` / `spawn worker`. Sau đó mọi lần GUI nối (`08:47:43`, `09:07:42`, `09:09:39`, `09:10:43`, `09:11:02`...) chỉ ghi `GUI configuring daemon worker` (không phải `attached seamlessly`), không có `stopping/spawn worker`. GUI log `09:07:41 host: service pipe busy/unusable (All pipe instances are busy)`.
- Nguyên nhân: vòng giám sát worker trong `RemoteViewSvc` (`supervise_worker`) kẹt vô hạn ở bước dọn worker vừa bị `TerminateProcess` (`reader.join()` không giới hạn – chờ EOF của stdout; hoặc stop-write bị chặn trên pipe đầy). `worker_running` vẫn `true` nên GUI chỉ đặt `restart_requested` mà không ai xử lý; GUI không có timeout chờ sự kiện đầu tiên → kẹt `Starting`.
- Không phải do binPath lệch (commit GUI = commit worker). Chưa xác định chắc điều gì giữ đầu ghi stdout (nghi: tiến trình con kế thừa handle), nên đã làm mọi điểm chờ đều có giới hạn.
- Sửa: `apps/win-ui/src/service.rs` (teardown có giới hạn, ghi stop ở thread riêng, generation guard, `catch_unwind` quanh supervisor, join supervisor ≤ 8 s khi dừng, `exe_change_watcher` tự thoát để SCM restart khi exe trên đĩa đổi); `apps/win-ui/src/host.rs` (12 s không nhận sự kiện nào → ngắt pipe, chạy tiến trình con, phát `UiMsg::ServiceUnresponsive`); `apps/win-ui/src/app.rs` (tự sửa dịch vụ 1 lần/lần chạy bằng một UAC, khởi động lại host sau khi sửa; tự cập nhật dịch vụ khi binPath lệch / vừa cập nhật app).

## 2. Bật máy cắm cáp không lên màn hình khóa
- Nguyên nhân chắc chắn trong code: bấm **Dừng** → GUI gửi `{"cmd":"stop"}` → service gọi `save_boot_config(false, ..)` → `service_config.json` `enabled=false` được ghi bền; lần boot sau daemon không spawn worker. Log cho thấy chủ máy bấm Dừng nhiều lần (`09:07:38`, `09:09:31`, `09:09:53`, `09:11:06`, `09:11:33`, `09:11:44`, `09:12:05` – lần cuối là `explicit stop`). Ngoài ra mỗi lần GUI chọn `--lan` thì args LAN bị ghi làm cấu hình boot.
- Nguyên nhân phụ: service treo như mục 1 sau resume (daemon chết mà không ai khởi động lại worker).
- Bằng chứng khi chuyển Winlogon hoạt động: `22:25:04 worker ... desktop=Winlogon`, `22:25:05.326 AOA open`, `22:25:05.358 status: connected` (S26+), sau đó phiên console đổi 1→2 (`event=6,2,4,1`) nên worker bị dựng lại; ở session 2: `Không thấy màn hình nào qua DXGI`, `vdisplay: lần thử 1/10 thất bại (SudoVDA đã thêm màn hình nhưng Windows chưa bật nó sau 10 giây)`; sau đó log trống đến 08:45 (máy ngủ). Không có log của một lần boot lạnh thật trong gói này.
- Sửa: `service.rs` – Dừng không còn ghi `enabled=false`; args chỉ-LAN không ghi đè args boot USB.

## 3. Android không hiện hình, không tự hồi phục (phải mở recents)
- Bằng chứng (`android-sm-x826b-20261127-215944.log`): `21:53:54.929 native state=4` → `state=1` → `state=10/11 hevc 2560x1600@120` và **không có dòng `decoder start`** sau đó (cùng `android-...-000443.log`: `00:03:44 state=4`, `00:03:52 state=1`, `10`, `11`, không `decoder start`). Cấu hình giống lần trước nên `STATE_STREAM_CONFIG` giữ decoder cũ (`same`), chỉ `flush()`.
- Cơ chế: host không còn IDR định kỳ (`HEVC_GOPS_PER_IDR=0`, Đợt 1) ⇒ hình chỉ hiện khi có đúng một IDR do yêu cầu. Decoder sau start/flush ở `waitingForKey=true` và `drainInputLocked` bỏ mọi P-frame; `lastInputMs` không cập nhật nên `StallWatchdog` (chỉ chạy khi "input đang chảy" < 500 ms) không bao giờ kích hoạt; yêu cầu IDR chỉ gửi một lần (`nativeRequestKeyFrame`, Err bị nuốt nếu kênh chưa sẵn/ IDR bị flush nuốt). Tạo lại surface ⇒ `startVideo()` ⇒ dựng decoder mới + yêu cầu IDR mới ⇒ hình hiện.
- Sửa: `SessionController.kt` – `videoHeal` (poll 500 ms): established, có surface, không có khung giải mã > 2 s ⇒ lần 1 xin IDR + flush, từ lần 2 dựng lại decoder+presenter trên surface hiện tại; backoff 2/4/8/16 s (trần 16 s), log mỗi lần, reset khi có khung.
- Chưa kiểm chứng: điểm mất IDR chính xác (không có log lúc lỗi).

## 4. Touch S26+ làm laptop đơ, app crash
- Không có dòng log input nào trong gói (log worker lúc có GUI nằm ở GUI log, không có cảnh báo input); kết luận dựa trên code.
- Nguyên nhân: Android `DirectTouchMapper` gọi `requestUnbufferedDispatch` (240 Hz trên S26+) và với MỖI mẫu `ACTION_MOVE` gửi MỘT gói cho MỖI ngón; host `inject_touch` lại gửi kèm TẤT CẢ các ngón còn lại (carried) trong mỗi gói ⇒ N ngón × N gói × 240 Hz `InjectSyntheticPointerInput` (vd 5 ngón = 6000 cập nhật/s) + `POINTER_FEEDBACK_DEFAULT` (vẽ hiệu ứng chạm) ⇒ hàng nghìn `WM_POINTER*`/s tới mọi app, CPU thấp vì nghẽn khóa win32k/hàng đợi message. Thêm: MOVE/UP cho contact chưa DOWN sau một lần inject lỗi gây lỗi lặp lại mỗi sự kiện; `on_desktop_changed` tạo lại device mỗi sự kiện lỗi; không nhả contact khi client rời/ app nền.
- Sửa: Android giới hạn MOVE ~125 Hz "mẫu mới nhất" + gửi nốt mẫu cuối (trailing flush); host `input_win.rs` – trần 3 ms/contact, bỏ MOVE/UP cho contact lạ, DOWN trùng thành UPDATE, 3 lỗi liên tiếp ⇒ hủy device + backoff 5 s, `POINTER_FEEDBACK_NONE`, `release_all()` khi Disconnected/PauseVideo/đổi desktop/Drop; `engine.rs` – giới hạn force re-attach 1 lần/2 s.
