# Touch giữ-lâu không hoạt động
- Triệu chứng: giữ ngón yên trên Galaxy Tab/phone -> Windows không hiện menu chuột phải / không kéo sau giữ.
- Root cause: ngón đứng yên => không có sự kiện nào tới host; contact synthetic không được làm tươi nên Windows không nhận diện hold.
- Sửa: heartbeat 16 ms re-inject UPDATE cho contact giữ (`RawInjector::heartbeat`, `HelperMsg::Heartbeat`); mouse-fallback có long-press => right click.
- Xem [[sessions/2026-12-04]].
