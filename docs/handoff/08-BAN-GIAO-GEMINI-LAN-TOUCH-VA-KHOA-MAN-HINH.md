# Bàn giao cho Gemini: 2 lỗi khi kết nối qua LAN (touch thành chuột, không gõ được ở màn hình đăng nhập Windows)

> Tài liệu tự đủ ngữ cảnh. Repo: `XclipseX/window-remote-view`, nhánh `claude/urgent-virtual-display`.
> Bối cảnh chung của dự án: `docs/handoff/06-BAN-GIAO-GEMINI-XE-HINH-KHOI-VUONG.md`. Ghi chú dự án nằm trong `docs/vault/`.
> Giao tiếp với chủ máy bằng **tiếng Việt**.

## 0. Hệ thống (tóm tắt)

- **Host:** Windows 11 (ASUS Vivobook S14, Ryzen AI 9 HX 370). Gồm hai phần:
  - Service `RemoteViewSvc` chạy quyền **LocalSystem**, có thể ghi hình và điều khiển cả màn hình khóa/Winlogon;
  - GUI egui (`apps/win-ui`).
- **Client:** Galaxy Tab S10+ (Android 17), app Kotlin/Compose (`apps/android`) dùng lõi Rust qua JNI (`crates/android-core`, `crates/session`).
- **Hai đường kết nối:**
  - **USB AOA**: client gửi Hello `mode=usb_display`, `create_virtual_display=true`. Host tạo màn hình ảo SudoVDA đúng độ phân giải của Tab.
  - **LAN/Wi-Fi (UDP 47800)**: client gửi Hello `mode=mirror`, `create_virtual_display=false`.
  - Xem `apps/android/app/src/main/java/com/remoteview/client/usb/DisplayCaps.kt:60-80`.
- **Đã xác nhận:** xuất hình qua LAN đã chạy tốt. Chỉ còn 2 lỗi dưới đây.

---

## Lỗi 1: Qua LAN, cảm ứng luôn thành "di chuột" (trackpad/mouse), không đổi được

**Triệu chứng:** khi kết nối qua LAN, chạm lên Tab chỉ điều khiển con trỏ chuột kiểu trackpad, không phải chạm trực tiếp như qua USB. Đổi cài đặt trong app cũng không có tác dụng.

**Nguyên nhân gần như chắc chắn (Claude đã đọc code):**
- `apps/android/app/src/main/java/com/remoteview/client/session/SessionController.kt:75`:

  ```kotlin
  private val directTouch = if (usbDisplay && settings.touchMode == TouchMode.DIRECT) DirectTouchMapper(sink) else null
  ```

- `DirectTouchMapper`, thứ gửi touch/pointer thật (host inject bằng `CreateSyntheticPointerDevice(PT_TOUCH)` trong `crates/host-win/src/input_win.rs:106`), **chỉ được tạo khi `usbDisplay == true`**. Qua LAN thì `usbDisplay=false`, nên mọi chạm đi qua `TouchGestureMapper` (`input/TouchGestureMapper.kt`). Kể cả ở `TouchMode.DIRECT`, mapper này chỉ `moveAbs` con trỏ chuột rồi click (`TouchGestureMapper.kt:120,142`).
- Cài đặt `settings_trackpad` (`ui/SettingsScreen.kt:229`) chỉ đổi giữa DIRECT và TRACKPAD trong `TouchGestureMapper`. Vì vậy với người dùng, đổi cài đặt cũng chỉ là đổi kiểu chuột.

**Việc cần làm:**
1. Cho phép `DirectTouchMapper` qua LAN.
   - Cách gọn nhất: bỏ điều kiện `usbDisplay`, chỉ giữ `settings.touchMode == TouchMode.DIRECT`.
   - Rà mọi chỗ khác dùng `usbDisplay` để quyết định hành vi input: `ui/SessionScreen.kt:83` (`val usb = controller.usbDisplay`), `MainActivity.kt`, `RemoteSurfaceView.kt`.
2. **Kiểm tra ánh xạ tọa độ ở chế độ mirror.** Qua USB, khung hình bằng đúng màn hình ảo nên tọa độ 0..1 khớp. Qua LAN (mirror), host chụp màn hình nào, và tọa độ touch normalized có được map đúng vào vùng màn hình đó không?
   - Xem phía host: `crates/host-win/src/input.rs`, `input_win.rs` (inject touch, `norm`/rect của màn hình được chụp) và `engine.rs`.
   - Cần đúng cả khi Tab zoom/pan (`applyZoom`) và khi có letterbox do tỉ lệ khác nhau.
   - Nếu chế độ mirror chụp màn hình chính có DPI scaling, kiểm tra DPI awareness: `session_state::set_dpi_aware`.
3. **Cân nhắc cho LAN dùng chế độ màn hình ảo giống USB.** Gửi `create_virtual_display=true` + `mode=usb_display`, hoặc thêm một mode mới cho LAN, để có cùng trải nghiệm. Nhớ là phiên `--both` (USB + Wi-Fi cùng lúc, `crates/host-win/src/engine/multi.rs`) dùng chung một pipeline. Hỏi ý chủ máy trước khi đổi mặc định.
4. Giữ nguyên các tính năng đã có:
   - nhấn giữ: heartbeat 16 ms, `HelperMsg::Heartbeat`;
   - mouse fallback khi không tạo được synthetic pointer device, nhấn giữ thì thành chuột phải;
   - bút (pen);
   - đa điểm.

**Kiểm thử chấp nhận:** qua LAN, chạm đúng vị trí, kéo, cuộn hai ngón, nhấn giữ ra menu chuột phải, chạm đa điểm. Đổi cài đặt "trackpad" thì chuyển sang kiểu chuột và đổi lại được.

---

## Lỗi 2: Ở màn hình đăng nhập Windows (qua LAN), không gõ được mật khẩu bằng bàn phím của app; treo khoảng 10 phút rồi quay về màn hình khóa

**Triệu chứng (chủ máy mô tả):**
1. Từ màn hình khóa (đồng hồ), nhấn **Enter** thì vào được khung nhập mật khẩu. Vậy inject phím vào desktop Winlogon **có hoạt động** với phím đơn lẻ (Enter).
2. Mở **bàn phím tích hợp** (bàn phím của app RemoteView trên Tab: bàn phím hệ thống Android qua `KeyboardBridge`, hoặc bàn phím custom/bubble) thì **không gõ được ký tự nào**.
3. Sau đó "cứ sao sao ấy": hình như **đơ khoảng 10 phút**, rồi quay về màn hình đồng hồ như bình thường.
4. Cắm bàn phím vật lý vào laptop thì gõ được và vào Windows bình thường. Lỗi chỉ nằm ở đường điều khiển từ xa.

**Các chỗ trong code liên quan:**
- **Gửi ký tự:** `apps/android/.../input/KeyboardBridge.kt`
  - Mặc định `emitText` gửi **Unicode** (`RemoteInput.Text`). Chỉ khi `rawTyping=true` mới đổi sang chuỗi scancode (`KeyboardBridge.kt:16,59-80`).
  - Host inject Unicode bằng `SendInput` + `KEYEVENTF_UNICODE` (`crates/host-win/src/input_win.rs:741-742`, xử lý `InputEvent::Text` ở `input_win.rs:857`).
  - **Giả thuyết A:** ô mật khẩu của LogonUI/CredUI trên desktop Winlogon **bỏ qua** `KEYEVENTF_UNICODE` (VK_PACKET) do chính sách secure desktop. Nó chỉ nhận phím scancode, nên Enter (scancode) chạy còn ký tự (Unicode) thì không.
  - Cách sửa đề xuất: khi input desktop là Winlogon/secure desktop, host tự chuyển `Text` thành chuỗi scancode/VK theo layout hiện tại (`VkKeyScanExW` + `MapVirtualKeyExW`, xử lý Shift/AltGr). Hoặc client tự bật `rawTyping` khi host báo đang ở desktop khóa.
  - Phát hiện desktop khóa: `crates/host-win/src/session_state.rs` (`is_locked_desktop_name`, `desktop_locked`, `follow_input_desktop`).
- **Mở bàn phím Windows từ host:** `ControlMessage::ShowWindowsKeyboard` gọi `crate::textfocus::set_windows_keyboard(show)` trong một thread mới.
  - Ở `crates/host-win/src/engine.rs:2655-2657` và `crates/host-win/src/engine/multi.rs:514`; hàm ở `crates/host-win/src/textfocus.rs:516-545`.
  - Hàm này **spawn `TabTip.exe` hoặc `osk.exe` từ process service chạy LocalSystem**, và đóng bằng `taskkill /IM osk.exe /F`.
  - **Giả thuyết B:** khi ở desktop Winlogon, spawn TabTip/OSK dưới SYSTEM từ service:
    - chạy trên sai desktop/window station, hoặc tạo một OSK SYSTEM trên secure desktop;
    - chiếm focus khỏi ô mật khẩu, hoặc treo (process không thoát, hoặc bị LogonUI chặn).

    Đây có thể là nguyên nhân "đơ khoảng 10 phút". Cũng cần xem `std::process::Command::spawn` trong service có kế thừa desktop của thread gọi không: thread mới **chưa** `SetThreadDesktop`.
  - Cách sửa đề xuất:
    - **Không** spawn TabTip/OSK khi đang ở desktop khóa.
    - Nếu thật sự cần bàn phím Windows ở Winlogon, dùng bàn phím trợ năng có sẵn của LogonUI (Ease of Access), hoặc chỉ dựa vào bàn phím phía Tab.
    - Thêm log khi bỏ qua.
- **Phát hiện ô nhập liệu và tự bật bàn phím:** `crates/host-win/src/textfocus.rs`, dùng `GetGUIThreadInfo` để lấy caret. Kiểm tra hành vi trên desktop Winlogon: thread phải ở đúng desktop, có thể spam sự kiện hoặc lỗi. Kiểm tra cả cờ `password`.
- **Desktop switching trong input thread:** `input_win.rs:1319` (tạo synthetic pointer device sau khi theo desktop) và `release_all` khi đổi desktop (`input_win.rs:169-177`).
  - Kiểm tra: sau khi chuyển Default → Winlogon, thread inject phím có `SetThreadDesktop` sang Winlogon không, và có quay lại đúng khi về Default không.
  - Kiểm tra có vòng lặp retry/timeout nào gây "đơ 10 phút" không. 10 phút cũng gần với thời gian LogonUI tự quay về màn hình khóa khi không có input hợp lệ.
- **Hình ảnh trong lúc "đơ":** cần biết là hình trên Tab bị đứng (capture/encode dừng, ví dụ DXGI duplication bị mất khi chuyển desktop), hay hình vẫn chạy nhưng không nhận input.
  - Xem log `desktop:` / `capture:` / `input:` trong `%ProgramData%\RemoteView\` (log service) và `%LOCALAPPDATA%\RemoteView\`.
  - Xem cả log Android (app có nút "Gửi log lên máy tính").

**Việc cần làm:**
1. Đọc log của một lần tái hiện (xin chủ máy, mục 3 bên dưới) để tách: (a) không nhận ký tự Unicode; (b) spawn OSK/TabTip gây treo; (c) capture/input bị kẹt khi đổi desktop.
2. Sửa theo nguyên nhân. Có thể kết hợp:
   - ở secure desktop thì đổi Unicode sang scancode;
   - không spawn TabTip/OSK ở secure desktop;
   - đảm bảo thread inject theo đúng desktop;
   - thêm timeout/watchdog để không bao giờ treo nhiều phút.
3. Thêm log rõ ràng:
   - `input: desktop=Winlogon, text→scancode N chars`;
   - `keyboard: skip TabTip on secure desktop`.

**Kiểm thử chấp nhận (qua cả LAN và USB):**
- khóa máy (Win+L) → nhấn Enter từ Tab → gõ mật khẩu bằng bàn phím Android → Enter → vào Windows;
- làm lại với bàn phím custom và với `rawTyping` bật/tắt;
- không lần nào treo quá vài giây;
- sau khi vào Windows, gõ phím và cảm ứng vẫn bình thường.

---

## 3. Dữ liệu chủ máy nên cung cấp kèm

- Log service và GUI sau một lần tái hiện lỗi 2: thư mục `%ProgramData%\RemoteView\` và `%LOCALAPPDATA%\RemoteView\`.
- Log Android (nút "Gửi log lên máy tính" trong app).
- Đã dùng bàn phím nào: Samsung Keyboard (hệ thống) hay bàn phím custom/bubble. `rawTyping` bật hay tắt.
- Lúc "đơ": hình trên Tab đứng im hay vẫn cập nhật (ví dụ con trỏ nhấp nháy).

## 4. Ràng buộc (bắt buộc)

- Không đổi profile/preset AMF và chất lượng video, vì không liên quan tới 2 lỗi này.
- Bảo mật Wi-Fi giữ đơn giản như hiện tại (không PIN, không hộp xác nhận). Ứng dụng chỉ một người dùng.
- Service SYSTEM tự cập nhật. Thay đổi phía service phải tương thích ngược với GUI cũ: parse tham số khoan dung, op mới phải có fallback.
- Kiểm tra trước khi giao: `cargo test --workspace` và `cargo check --target x86_64-pc-windows-gnu --workspace --all-targets`. Kotlin được build trên CI (GitHub Actions ra `RemoteView.exe` và APK ở release `latest-build`).
- Cập nhật `docs/vault/` theo đúng quy ước:
  - `bugs/` cho từng lỗi kèm nguyên nhân gốc;
  - `sessions/<ngày>.md`;
  - ADR mới nếu đổi cách LAN tạo màn hình (tiếp theo ADR-0015).
- **Hãy dựng bản sửa trên đúng nhánh mới nhất** `claude/urgent-virtual-display` (sau commit có tài liệu này), không phải bản zip cũ.
