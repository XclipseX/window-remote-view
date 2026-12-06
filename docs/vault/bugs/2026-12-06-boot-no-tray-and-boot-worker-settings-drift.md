# Sau khi khởi động: không có biểu tượng khay + worker boot chạy khác GUI (gõ không mượt)

## Triệu chứng
1. Bật máy, máy bảng kết nối được (worker của dịch vụ chạy) nhưng KHÔNG có biểu tượng RemoteView ở khay.
2. Kết nối ngay sau boot: gõ phím không mượt; chỉ sau khi mở GUI, bấm Dừng rồi Bắt đầu mới mượt.

## Nguyên nhân gốc
Lỗi 1 (không có GUI/khay):
- `util.rs set_autostart`: khóa HKCU Run chỉ được ghi khi người dùng tự bật; `config.rs` mặc định `autostart: false` -> sau boot không ai mở GUI.
- `service.rs gui_watchdog_loop` chỉ relaunch khi đã có `gui_exe_path.txt` (chỉ ghi khi GUI đã chạy 1 lần) và khi không có marker `gui_user_quit`; marker này sống qua reboot (chỉ GUI xoá) -> một lần "Thoát hoàn toàn" là boot nào sau đó cũng không có GUI.
- `tray.rs run_tray_thread`: `Shell_NotifyIconW(NIM_ADD)` thất bại khi Explorer chưa sẵn sàng lúc đăng nhập -> `TrayHandle::spawn` trả `None` -> không bao giờ có icon (không thử lại, không bắt `TaskbarCreated`).
- `find_gui_pids_in_session` chỉ khớp `RemoteView.exe`.

Lỗi 2 (cài đặt lệch):
- `config.rs Config::save` ghi `%ProgramData%\RemoteView\service_config.json` từ tài khoản người dùng thường, nhưng thư mục/tệp do SYSTEM tạo -> ghi thất bại im lặng (`let _ =`). Tệp chỉ được cập nhật bởi dịch vụ (`save_boot_config`) khi GUI `attach` với args KHÁC.
- Mọi thay đổi trực tiếp (`set_quality/fps/idle_fps/resolution/audio` qua HostCmd) chỉ đổi worker đang chạy, KHÔNG được lưu vào service_config.json -> boot kế tiếp worker chạy bằng giá trị cũ (fps/idle_fps/quality...). Bấm Dừng/Bắt đầu = worker mới với args hiện tại của GUI -> mượt.
- `service.rs` nhánh `Attach`: bất kỳ chênh lệch args nào (kể cả chỉ fps/quality) -> khởi động lại worker (không "seamless", cắt luồng); `default_boot_args` thiếu `--audio-volume 100` nên luôn lệch args với GUI mặc định.
- `load_from` âm thầm rơi về `default_boot_args` khi tệp lỗi/args không hợp lệ, không log nguồn.

## Sửa
- GUI: Run key bắt buộc bật + ghi lại đường dẫn exe hiện tại mỗi lần chạy (`app.rs`, `config.rs autostart=true`); mục Cài đặt chỉ hiển thị "luôn bật".
- Dịch vụ: xoá marker `gui_user_quit` khi dịch vụ khởi động; fallback chạy `RemoteViewSvc.exe` (cùng binary) khi chưa có `gui_exe_path.txt`; nhận cả tên `RemoteViewSvc.exe` khi dò GUI.
- Tray: không bỏ cuộc khi NIM_ADD lỗi, thử lại mỗi 2 s + thêm lại khi `TaskbarCreated`.
- Nguồn cấu hình duy nhất = `service_config.json` do DỊCH VỤ ghi: mọi lệnh set_* từ GUI được gập vào args và lưu (`service_proto::apply_live_command`); `attach` chỉ khác cài đặt "live" -> đẩy `set_*` vào worker đang chạy, không restart (`live_update_commands`); GUI cũng gửi đủ set_* ngay sau khi attach.
- `default_boot_args` == `Config::default().host_args()` (test `default_boot_args_equal_gui_defaults`).
- Log: dịch vụ ghi `settings: fps=.. idle_fps=.. quality=.. source=service_config.json|default_boot_args|gui-attach|gui-live-command` mỗi lần spawn worker; engine ghi `settings: ... source=worker-args`.

Liên quan: [[decisions/ADR-0006-always-on-service]], [[decisions/ADR-0007-service-self-update]], [[sessions/2026-12-06]]
