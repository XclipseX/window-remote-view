# GUI "Không đáp ứng" sau khi bấm cập nhật
- Triệu chứng: thanh tải 14.3/14.3 MB, trạng thái "Đang truyền", cửa sổ treo.
- Nguyên nhân gốc: khi nhận `UpdateMsg::Downloaded`, luồng UI chạy đồng bộ `self.host = None` (Drop `HostProcess` join supervisor: chờ grace ~2 s, đóng pipe service tới 1 s, kill child), rồi `replace_self` (rename/copy exe 14 MB, có thể bị antivirus quét) và `relaunch`.
- Sửa: toàn bộ chuyển sang `update::spawn_install` (luồng nền, timeout dừng host 3 s, thoát tiến trình bằng `process::exit` kể cả khi UI treo), UI chỉ hiện trạng thái `Installing` và repaint định kỳ.
- Liên quan: [[sessions/2026-11-30]]
