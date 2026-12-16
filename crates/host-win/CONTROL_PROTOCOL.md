# rv-host control protocol (for the Windows GUI)

The engine lives in the library (`rv_host_win::engine::run_cli(args)`). Release builds ship a
single `RemoteView.exe`; the GUI starts the engine by re-launching itself as
`RemoteView.exe --host-worker <args below>` (the `rv-host` bin remains for CLI/debug).
Either way it runs as a subprocess with `--json-status`:

```
rv-host [--both|--usb|--lan|--adb] [--otp N] [--width W --height H] [--fps F] [--quality 1-100]
        [--codec auto|hevc|h264] [--encoder auto|hw|sw] [--display mirror|extend] [--monitor NAME] [--json-status]
```

Defaults: link auto (USB if an Android device is attached, else LAN), fps 60, quality 80,
codec/encoder auto, random 6-digit OTP (`--otp` accepts 6-9 digits). `--width/--height`
must be given together (encoded size; never upscaled above the captured size).

With `--json-status`, **stdout carries only JSON lines** (one object per line, UTF-8).
Human logs go to stderr. Closing stdin makes the host exit.

### `--both` (USB + Wi-Fi at the same time, the GUI / service default)

`--both` (equivalently `--usb --lan` together, any order) serves the USB (AOA, adb fallback) link and
the LAN link (UDP 47800 + discovery beacon) concurrently. One capture+encode pipeline is fanned out to
at most two clients, one per transport; each has its own session (LAN gets FEC, USB none). Input from
either client is injected. Shared settings: lower requested `quality` wins, HEVC only if every client
decodes it, stream size follows the primary client (USB when present), fps = the slowest client's max.
Protocol differences (all additive):

* `status.link` / `peer` / `state` describe the most advanced client (streaming > connected >
  connecting > waiting; USB wins ties); `link` is `none` while nobody is connected; with two clients
  `peer` is `"A + B"`. `status` gains an optional `clients` array
  `[{"link":"usb|lan","state":"...","peer":"...|null","name":"...|null"}]` (absent in single modes).
  `status.otp` stays the LAN PIN (USB needs none).
* `devices` may contain an item `{"kind":"lan","name":"<DeviceInfo name>","serial":"ip:port",
  "connected":true,...}` for the connected Wi-Fi client (never a candidate: `driver_ok` is true).
* `connect` makes the USB opener probe immediately. `new_otp` restarts a not-yet-connected LAN session.
* A broken USB link only frees the USB slot (sticky re-probe: every 200 ms for 15 s, then whenever the
  device is present); the Wi-Fi client is not disturbed. A new client forces an IDR for everybody.
* The virtual display is only resized (`client_mode.txt` + worker restart) for the first client that
  connects; a Wi-Fi client alone does not resize it while a USB device is attached.

## stdout events

```json
{"event":"status","state":"starting|waiting|connecting|connected|streaming|error","link":"usb|lan|adb|none","peer":"<string or null>","otp":"123456","message":"<vi text>"}
{"event":"stats","fps":59.9,"bitrate_kbps":14000,"encode_ms":2.3,"rtt_ms":3.1,"decode_ms":2.45,"encoder":"amf-hevc-hw|amf-h264-hw|mf-hevc-hw|mf-h264-hw|openh264","width":2800,"height":1752,"fps_now":59.0,"fps_avg":58.0,"fps_low1":41.2,"frame_ms_mean":17.2,"frame_ms_std":3.5,"frame_ms_var":11.9}
{"event":"devices","items":[{"kind":"usb","name":"Galaxy Tab S10+ (SM-X826B)","serial":"1-5","vid":6353,"pid":11520,"accessory":true,"driver_ok":true,"connected":true}]}
{"event":"log","level":"info|warn|error","msg":"..."}
```

* `status` is emitted on every state change and again when the OTP changes.
* `status` also carries (additive, older GUIs ignore them): `lan_error` (string, only present while the
  UDP 47800 socket is broken, e.g. port busy), `lan_ips` (array of `"ip (adapter)"` the Wi-Fi beacon is
  sent on), `lan_pairing` (`"open"` = PIN-less code 000000, `"pin"` = `--otp`), `build` (git sha of the
  worker; the GUI compares it with its own to flag version skew).
  `state=error` with exit code 1 is also emitted on fatal startup failure (`otp` may be "").
  After a client disconnect the host goes back to `waiting` (it never exits by itself).
* `stats` every 1 s while `streaming`; `rtt_ms` and `decode_ms` are `null` until the client
  reports them in `FeedbackStats`. `encoder` is one of `amf-hevc-hw`, `amf-h264-hw`,
  `mf-hevc-hw`, `mf-h264-hw`, or `openh264`.
  Frame-time fields (added later; clients must default them to 0 when absent) are computed over the
  frames actually SENT to the client (after encode) in a rolling window of the last 10 s / 1200
  frames (`frame_stats.rs`): `fps_now` = frames sent in the last second, `fps_avg` = 1000 / mean
  frame time, `fps_low1` = 1000 / mean of the worst 1 % frame times (at least one sample),
  `frame_ms_mean` / `frame_ms_std` (population σ) in ms and `frame_ms_var` in ms². All 0 until two
  frames were sent. `fps` keeps its old meaning (encoder-side rate of the last window).
* `devices` is emitted whenever the list changes (polled every 2 s). `kind` is `usb`
  (AOA candidate; `serial` = `bus-address`) or `adb` (`serial` = adb serial).
* `peer`: `ip:port` on LAN, otherwise the first 6 bytes (hex) of the client's key; replaced by the
  client's friendly name as soon as it sends `DeviceInfo` (hello JSON `device_name`).
* `devices` item fields: `name` = friendly name when known (DeviceInfo, else USB product string,
  else `Vendor vvvv:pppp`), `vid`/`pid`, `accessory` (18D1:2D00/2D01), `driver_ok` (libusb can open
  it; `false` on Windows = WinUSB missing, the GUI then runs the automatic installer), `connected`
  (this device is the live link).
* USB pairing needs no PIN: the host sends a random 8-digit token (new on every host start) as the
  AOA serial and uses it as the session OTP. `status.otp` is always the LAN/adb PIN; the GUI shows
  it only for LAN/adb.
* Every 2 s while a link is open the host logs `link-stats link=… stage=… in=Ndg/NB out=Ndg/NB
  usb_raw_in=… usb_raw_out=… write_errors=… pipe_err=… last_session_err=…` as a `log` event
  (stage: idle (no datagram yet) / handshake / established / streaming).

## stdin commands (one JSON object per line)

```json
{"cmd":"set_quality","quality":80}
{"cmd":"set_fps","fps":60}
{"cmd":"set_idle_fps","fps":10}
{"cmd":"set_resolution","width":1920,"height":1080}
{"cmd":"request_idr"}
{"cmd":"request_log"}
{"cmd":"new_otp"}
{"cmd":"reset_display"}
{"cmd":"connect","serial":"1-5"}
{"cmd":"bench","action":"start"}
{"cmd":"bench","action":"phase","name":"gradient","variant":"B","amf_input":"bgra","game_priority":false}
{"cmd":"set_mic","mode":"off|auto|usb|lan","muted":false,"aec":"software|hardware|off"}
{"cmd":"bench","action":"stop"}
{"cmd":"stop"}
```

Host args added 2026-12-04: `--game-priority on|off` (default `on`) lowers the GPU scheduling
priority of the capture/convert D3D11 device (`IDXGIDevice::SetGPUThreadPriority(-3)`) so a game on
the same GPU wins; the process opts out of timer-resolution throttling
(`PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION`) so `timeBeginPeriod(1)` is honoured on Windows 11.
Video: every encoder path produces BT.709 limited-range 4:2:0 and (HEVC) the SPS VUI says so
(`video_full_range_flag=0`, primaries/transfer/matrix = 1); the `StreamConfig` message is unchanged.
Env `RV_AMF_INPUT=bgra` forces the old AMF BGRA-direct input (default is NV12 converted in capture).

`set_idle_fps` (0 = off, else 1..=240; host arg `--idle-fps N`, default 10) sets the minimum
floor FPS allowed when the screen is static (never drops below `N` FPS by repeating the last
frame when `N > 0`, clamped to `fps`; `0` keeps 1 FPS keepalive). Active content always runs up
to the target `fps`, and changing it never rebuilds the encoder. Transitions are logged at debug
level (log file only).
`connect` clears the USB retry backoff so the link is attempted immediately (device card button).
Invalid lines produce a `log` warn event and are otherwise ignored. `set_quality` changes the
bitrate live (no re-init when the encoder supports it); `set_fps` / `set_resolution` rebuild
the encoder (the client is told through `StreamConfig`). `set_resolution` with `width: 0, height: 0`
resets to native / client-matched capture resolution ("theo thiết bị nhận"). `request_log` sends
`ControlMessage::RequestLog` to the connected Android client so it uploads its diagnostic log.
`reset_display` (sent by the GUI once on every launch) deletes the stale `%ProgramData%\RemoteView\client_mode.txt` and arms a one-shot flag: at the next client `Hello` the worker rewrites the file with that client's size and restarts once, so SudoVDA drops and recreates the monitor at the size/refresh of the device plugged in now (even if the remembered size already matches). No effect when an explicit `--width/--height` is set.
`new_otp` re-emits `status` with the new OTP; if a client is already connected it applies to the
next connection. `stop` shuts down (process exits within 2 s at most).

## Benchmark (in-app, 2026-12-06)

One-click scripted run (~60-90 s) driven by the GUI "Benchmark" page while a client streams.
Everything is additive: older GUIs never send `bench`, older hosts answer `log` warn `unknown cmd`
(the GUI then cancels after 6 s). Nothing is written to saved settings.

**stdin** `{"cmd":"bench","action":...}`:
* `start` - begin recording (also tells the Android client; emits `bench started`).
* `phase` - close the current phase and open a new one: `name` (<= 40 chars), `variant` (`A` = baseline
  with the user's settings, `B`/`C` = A/B variants compared with the `A` phase of the same `name`),
  optional `amf_input` (`nv12`|`bgra`) and `game_priority` (bool). Any override makes the worker rebuild the
  capture + encoder once (new D3D device, IDR) and the next `phase` without overrides rebuilds it back.
  Overrides are process-local statics (never env, never saved) reverted on `stop` / `cancel` / worker exit.
* `stop` - close the last phase, ask Android for its results, write the report. `cancel` - discard everything
  and restore the user's settings.

**stdout** `{"event":"bench","state":...}`: `started` (`id`, `rect` = captured desktop `[l,t,r,b]`, used by
the GUI to place the test-pattern window), `phase` (`index`,`name`,`variant`), `finalizing`, `cancelled`,
`error` (`message`) and `done` (`id`, `md_path`, `json_path`, `report` = the full JSON report below).

**Report** (`bench-<yyyymmdd-hhmmss>.json` + `.md` in `%LOCALAPPDATA%\RemoteView\bench\`, written by the
worker and again by the GUI; the newest 3 are added to the "Xuất log" zip under `bench/`):
`host` (build, OS, CPUs, `timer_resolution_in_effect` from `NtQueryTimerResolution`), `static` (read-back
facts: `amf.profile_level|tier|rc_skip_frame|rc_method|input_path|range`, `usb.link_speed`,
`usb.bulk_out_wMaxPacketSize`, `lan.dscp`, `lan.socket_buffers`, `stream.*`), `phases[]`, `android`, `hints[]`.
Per phase: `capture` (path `VideoProcessor NV12`|`BGRA copy`, `capture_ms` = CPU time after AcquireNextFrame
incl. copy/release, `convert_ms` = CPU time to submit the BGRA->NV12 VideoProcessor blit; GPU time is in the
engine counters), `encode` (`encode_ms` p50/p95/p99, `bitrate_kbps`, `frame_kb`, `delta_kb`, IDR count and size),
`send` (fps sent/avg/1% low, frame ms mean/std/variance, queue drops, send failures), `system` (process /
system CPU %, RAM, process working set, DXGI `QueryVideoMemoryInfo` per adapter, PDH
`\GPU Engine(*)\Utilization Percentage` per engine type for RemoteView's own pid and for the whole machine),
`links.usb|lan` (RTT, client decode ms, loss, AIMD rate, FEC floor, packets/s, Mbps; USB: link speed,
wMaxPacketSize, throughput, bulk-write latency p50/p95/p99 from a histogram, write errors; LAN socket
`send_errors` / `send_would_block`), `notes` (AMF read-back at the end of the phase).
`hints[]` = `{level: ok|info|warn, item: "OPT-xx", text}` (rules in `bench::hints`, unit-tested).

**Wire (host -> client)** `0x15 BenchCommand` (4 bytes): `action u8` (1 start, 2 phase, 3 stop, 4 cancel),
`phase u8` (index), `secs u16` (informational). Clients that predate it fail to decode the op and ignore the
datagram (the report then has `android: null`). Android surfaces it as `STATE_BENCH (15)` with message
`"<action> <phase> <secs>"`; on stop it uploads `bench-android.json` through the existing `LogChunk` path (the
host consumes that file name instead of saving it as a log). Android JSON: `device`, `decoder` (name, tier,
applied keys), `adpf`, `display` (mode, supported Hz), `wifi` (link/rx/tx Mbps, RSSI, standard, frequency)
and `phases[]` with `decode_ms`, `present_ms` (p50/p95/p99), `presented`, `dropped`, `display_hz`, `thermal`
(status, headroom), `battery` (mA, mW, voltage, charging), `app_cpu_pct`, `rtt_ms`, `loss_pct`.

## Service maintenance op (in-band on the attached pipe)

After `attach`, the GUI may send `{"op":"reinstall_driver","build":"<commit sha>"}` (a line with `op`,
not `cmd`). The service consumes it (never forwarded to the worker): stops the worker, extracts the
SudoVDA files embedded in its own exe to `%ProgramFiles%\RemoteView\sudovda`, removes leftover
monitors, reinstalls the driver as SYSTEM (no UAC) and respawns the worker; then, if `build` differs
from the service's build, it self-updates from the GitHub `latest-build` release (SHA-256 checked
against the release body and `SHA256SUMS.txt`) and restarts through the SCM. Progress is reported as
`log` events. The service also checks for updates every 6 h. See ADR-0007.

## Service pipe (lock screen support)

Only a LocalSystem process in the user's console session can capture and control the Winlogon
desktop (lock screen, sign-in, UAC). `RemoteView.exe --service` is a Windows service
(`RemoteViewSvc`, display name "RemoteView Service", auto start, LocalSystem) that starts the very
same engine as SYSTEM and relays the stdin/stdout JSON lines above over a named pipe. The GUI uses
it when the pipe answers and falls back to a plain child process otherwise (same JSON either way,
`HostCmd` / `HostEvent` unchanged).

* Pipe: `\\.\pipe\RemoteViewSvc`, byte mode, one instance (one client at a time; others get
  `ERROR_PIPE_BUSY`), remote clients rejected. ACL (SDDL) `D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)`:
  SYSTEM and Administrators full control, interactive users read/write.
* **First line from the client** (UTF-8, `\n`-terminated, <= 16 KiB, within 10 s):
  `{"op":"spawn","args":["--usb","--fps","60","--json-status"]}`. `args` are the engine arguments
  from the top of this document, *without* `--host-worker`.
* The service **validates** `args` against an allow-list (`rv_host_win::service_proto`): only
  `--both --usb --adb --lan --json-status` and `--display --mode --fps --width --height --quality --codec
  --encoder --bitrate-mbps --otp --monitor <value>` with well-formed values (`--monitor` must be a
  GDI name such as `\\.\DISPLAY1`); anything else (`--host-path`, `--bind`, paths, `--list`,
  `--scan-all`, ...) is refused, and the engine's own parser must accept it as well. `--json-status`
  is added when missing. On refusal / launch failure the service sends one
  `{"event":"status","state":"error",...,"message":"service: ..."}` line and closes the pipe.
* The service then launches **its own exe** with `--host-worker <args>`: a primary token duplicated
  from the service's own SYSTEM token, `TokenSessionId` set to `WTSGetActiveConsoleSessionId()`,
  `CreateProcessAsUserW`, desktop `winsta0\default`, `CREATE_NO_WINDOW`, stdin/stdout (and stderr)
  on anonymous pipes. The environment is the logged-on user's when there is one (same
  `%APPDATA%` / `%LOCALAPPDATA%`), SYSTEM's on the sign-in screen.
* After that the pipe is transparent: worker stdout lines -> client, client lines -> worker stdin.
  stderr lines arrive as non-JSON lines (the GUI shows them as log lines).
* Client disconnects: the service writes `{"cmd":"stop"}` to the worker, waits 3 s, then
  terminates it. Worker exits: the service closes the pipe (the GUI's supervisor restarts it with
  backoff, like a crashed child). Service stop (`sc stop RemoteViewSvc`): same as a disconnect.
* As SYSTEM the worker attaches its capture, cursor, input and monitor threads to the *input
  desktop* (`OpenInputDesktop` + `SetThreadDesktop`) and logs `desktop: Default -> Winlogon`; the
  "locked" gate (`LOCKED_MESSAGE`, input dropped while locked) is disabled in that mode.

Install / uninstall (elevated, one UAC prompt from the GUI):
`RemoteView.exe --install-all <dir|->` installs SudoVDA from `<dir>` (`-` = skip) and creates or
updates the service (`"<this exe>" --service`) and starts it; `RemoteView.exe --uninstall-service`
stops and deletes it.

## Bàn phím tự bật (wire control ops, `crates/proto/src/control.rs`)
Không phải JSON stdout: hai thông điệp điều khiển trên đường truyền host <-> Android (big-endian).
- `0x12 TextInputFocus` (host -> client, 10 byte): `active u8`, `x u16`, `y u16`, `w u16`, `h u16`, `password u8`. Hình chữ nhật chuẩn hóa 0..=65535 trên màn hình được capture (ô nhập, hoặc caret khi UIA không dùng được). Host chỉ gửi khi đổi (tắt có debounce 250 ms; dịch rect < 400 đơn vị bị bỏ qua; gửi lại khi có client mới).
- `0x14 ExternalKeyboard` (host -> client, 1 byte): `present u8`. Laptop có bàn phím rời (USB `HID#VID_` / Bluetooth `BTHENUM`/`{00001124`; bỏ qua ACPI/i8042/I2C và thiết bị ảo `Root#`/RDP/TeamViewer; `GetRawInputDeviceList` poll 3 s, gửi lại mỗi lần poll, log khi đổi). Android nhận qua `STATE_EXTERNAL_KEYBOARD (14)` message `"1"`/`"0"` và không tự bật bàn phím ảo khi cờ bật (hoặc khi Android có bàn phím vật lý), nếu công tắc "Không tự bật khi có bàn phím rời" bật (mặc định).
- `0x13 ShowWindowsKeyboard` (client -> host, 1 byte): `show u8`. Host mở TabTip.exe (dự phòng osk.exe) hoặc đóng.
Android nhận `TextInputFocus` qua `NativeBridge.STATE_TEXT_FOCUS (13)` với message `"<active> <x> <y> <w> <h> <password>"`.


## Wi-Fi/LAN discovery beacon (UDP 47800, `rv_transport::discovery`)
`RVD1 | host_id(16) | port(2 BE) | name_len(1) | name` followed by an OPTIONAL extension (receivers that
predate it ignore trailing bytes, senders that predate it omit it):
`0xE1 | flags(1) | build(4 BE, first 32 bits of the git sha) | n_ips(1) | ipv4(4) * n_ips`.
`flags` bit0 = open (PIN-less) pairing. The host sends one beacon per tick on EVERY up IPv4 adapter
(virtual Hyper-V/WSL/VPN adapters skipped when a real one exists) from a socket bound to that adapter, to
its subnet-directed broadcast, 255.255.255.255 and 239.255.77.77, listing all host IPs; the client uses
the beacon source IP when it is on one of its own subnets, else the advertised IP that is.

## Loss recovery (Wi-Fi), no wire change
* Client sends `RequestIdr` when frames are evicted / a frame-id gap appears (>= 500 ms apart, backoff
  to 2 s); the host coalesces requests closer than 250 ms into one key frame.
* Client sends an extra `FeedbackStats` (>= 250 ms apart) as soon as `loss_permille` rises.
* Host: FEC parity floor 2 % for Wi-Fi (dropped after 10 clean feedbacks), AIMD encoder bitrate scale
  30..100 % of the user's quality (only while Wi-Fi is the only streaming client), LAN datagrams paced
  (video token bucket 4x bitrate in 160..600 Mbps, control/audio/handshake unpaced) by `rv-lan-pacer`.
* Client re-sends the handshake msg3 up to 3x (300 ms apart) until the host answers; the host ignores
  duplicates silently.

## Virtual Microphone (Android Mic -> Windows, Phase 1 MVP)

**stdin** `{"cmd":"set_mic","mode":"off|auto|usb|lan","muted":false,"aec":"software|hardware|off"}`:
* All fields after `cmd` are optional (omitted fields keep their current value).
* `mode`: `off` (disabled), `auto` (Single Active Mic Source: prefers USB over LAN in `--both`, automatic failover with 10 ms linear crossfade to `0.0`), `usb`, or `lan`.
* `muted`: boolean mute toggle (immediately zeroes host output and sends `MicConfig(enabled=false)`).
* `aec`: `software` (Rust AEC3 in `android-core`, default), `hardware` (`VOICE_COMMUNICATION` fallback), or `off`.

**stdout** `status.mic` (additive object included on every `status` event):
```json
"mic": {
  "mode": "auto",
  "active_source": "usb",
  "muted": false,
  "aec_mode": "software",
  "client_state": "active",
  "input_kind": "speaker_phone",
  "message": "",
  "vu_level": 0.0,
  "jitter_ms": 0,
  "loss_permille": 0,
  "vbcable_installed": false,
  "vbcable_max_latency_samples": 0,
  "vbcable_latency_warning": false
}
```
* `vbcable_latency_warning` is `true` whenever VB-CABLE is installed and its `MaxLatency` registry value is `>= 4096` samples (including the factory default `7168` samples ≈ 149 ms); the GUI warns the user and guides lowering it to `1024–1536` samples.
