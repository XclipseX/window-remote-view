# Review LAN / Wi-Fi + Transport (RemoteView) - read-only

Branch `claude/urgent-virtual-display` @ eb7c944. Reviewer: code reading only (no Windows/Android device, no build). "Verified" = confirmed by reading the code; "Hypothesis" = needs a log or a device test.

Paths are relative to /home/user/window-remote-view. Line numbers come from `grep -n` on this checkout.

---------------------------------------------------------------------
## 0. LAN flow as coded (end to end)

1. Host (service worker `RemoteViewSvc.exe --host-worker --both ...`, args from `default_boot_args()` in `crates/host-win/src/service_proto.rs:249`). `run_both` (`engine/multi.rs`) creates the LAN slot: `open_lan(ctx.args.bind = 0.0.0.0:47800)` (`engine.rs:475`). It binds ONE UDP socket and starts a beacon task. Failure of `open_lan` only gives `warn!("LAN: {e}; USB vẫn hoạt động, thử lại sau 5 s")` (`multi.rs:660`) and the GUI shows nothing.
2. Beacon (`crates/transport/src/discovery.rs:125-142`): a socket bound to `0.0.0.0:0` sends `RVD1|host_id|port|name` every 1 s to `255.255.255.255:47800` and `239.255.77.77:47800`. There is no per-interface enumeration, no subnet-directed broadcast and no IPv6.
3. Android: `MainActivity.onStart` -> `nativeStartDiscovery` -> `DiscoveryHandle` binds `0.0.0.0:47800` (SO_REUSEADDR/REUSEPORT), joins the multicast group, and lists `from.ip():announce.port` (`lan.rs`). `LanLocks` holds a MulticastLock.
4. Tap on a host -> `connectTo(target, usbDisplay=false, otp=LAN_OPEN_OTP="000000")` (`MainActivity.kt:466`) -> `SessionController.connectLan` -> `nativeConnect` -> `spawn_udp_session`. A new socket is bound to `0.0.0.0:0` and `connect()`ed to the host, so the kernel only accepts datagrams whose source is exactly host IP:port.
5. Handshake: Noise XXpsk3 with the PSK derived from "000000" and the fixed salt `USB_HOST_ID`. msg1 is retried every 2 s (`worker.rs:37`). The host receive thread (`engine.rs:520-580`) uses `decide_lan_peer` to set `SharedPeer` from the msg1 source. `HostSession` replies to that peer. After msg3 -> `Established` -> `send_stream_config`, IDR, `need_key`; video is fanned out per client (`multi.rs` fan-out loop).
6. Trust: PIN-less. `Ctx::otp_for("lan")` returns "000000" unless `--otp` was given (`engine.rs:1565-1572`).

---------------------------------------------------------------------
## 1. Findings (numbered, by severity)

### F1 [HIGH, verified] The Windows UDP receive loop dies on the first ICMP port-unreachable (WSAECONNRESET 10054)
Evidence: `crates/host-win/src/engine.rs:529-533`

    r = sock.recv_from(&mut buf) => match r { Ok(v) => v, Err(_) => break, },

There is no `SIO_UDP_CONNRESET` handling anywhere: `grep -ri "CONNRESET|SIO_UDP"` returns nothing.
- On Windows, `send_to()` to a peer whose socket is closed makes the NEXT `recv_from` on the same socket return `WSAECONNRESET`. Examples: the tablet's socket handle=11 closed after a retry, the app went to the background, or the app was killed while the host kept sending video/keepalive.
- The `break` ends the thread, which also `beacon_task.abort()`s. `tx` is dropped, so `Transport::try_recv` returns "udp receiver stopped" (`engine.rs:389`). The client is marked `lost`, `ctx.lan = None`, and the socket is re-bound 1 s later (`multi.rs:~690`).
- Effect: every tablet reconnect, retry with a new source port, or app switch kills the LAN slot, the beacon and any handshake in progress for >= 1 s. During that window the tablet gets ICMP refused and a 2 s retry. This matches "still does not work after the latest fixes" and "handle=11 -> handle=12".
Fix: after bind, call `WSAIoctl(sock, SIO_UDP_CONNRESET, FALSE)` (windows crate `WSAIoctl`, `SIO_UDP_CONNRESET=0x9800000C`, via `AsRawSocket`). In the loop, treat `ErrorKind::ConnectionReset` as `continue` rather than `break`. Add a unit test that sends to a closed port and then receives. Effort: S.

### F2 [HIGH, hypothesis -> likely on a multi-adapter laptop] The beacon is sent on only ONE interface (and the source IP may be the wrong adapter)
Evidence: `discovery.rs:125-142` sends to `Ipv4Addr::BROADCAST` and the multicast group from a socket bound to `UNSPECIFIED`. `crates/transport/src/iface.rs` (interface enumeration) is NOT used by the host (`grep "iface::"` returns nothing).
- On Windows, a limited broadcast (255.255.255.255) and multicast leave through the single adapter with the lowest metric. A Win11 laptop usually also has vEthernet (Hyper-V / WSL / Default Switch), a VPN, TeamViewer/Tailscale or Docker adapters, and Ethernet. The beacon may therefore never reach the Wi-Fi the tablets are on.
- Worse, the tablet takes `from.ip()` (the beacon's source IP) as the target. If the beacon leaves through another adapter, the tablet lists a wrong or unreachable address (e.g. 172.x or 192.168.56.x).
- If Wi-Fi and Ethernet are on the same subnet (docked laptop), host replies (msg2/video) can use a different source IP than the one the tablet `connect()`ed to, and the Android kernel drops them (connected UDP filters by source). Hypothesis F2b, which would look like "host sees msg1, tablet never gets msg2".
Fix: enumerate IPv4 adapters (`GetAdaptersAddresses`, or the `if-addrs` crate) that are Up, not loopback, not 169.254. For each, bind a beacon socket to that adapter IP and send to its subnet-directed broadcast `ip | !mask` plus 255.255.255.255, and set `IP_MULTICAST_IF`. Put the real address in the beacon (add an optional TLV after the name, e.g. the adapter IPv4) so the tablet does not depend on `from.ip()`. Re-enumerate every 5 s (adapters change). Prefer Wi-Fi/Ethernet over virtual adapters (`iface.rs` classification exists). Optionally bind the data socket per interface or use `IP_PKTINFO` so replies keep the source IP the client talked to. Effort: M.

### F3 [HIGH, verified] The firewall check always returns "false": the REG_SZ value is read as UTF-8, so the rules are deleted and re-added every 60 s
Evidence: `apps/win-ui/src/service.rs:1623`

    let s = String::from_utf8_lossy(&item.1.bytes);
    if s.contains(&needle_name) && s.contains("Active=TRUE") && s.contains("Action=Allow") ...

Values under `...\FirewallPolicy\FirewallRules` are REG_SZ (UTF-16LE). `from_utf8_lossy` produces "N\0a\0m\0e\0=..." so `contains("Name=...")` never matches. Then `saw_any_entry` is true -> `return false` (it never falls back to netsh).
Consequences:
- `firewall_rules_present()` is always false. `preflight_check().summary()` always logs `firewall_47800=false`. The preflight data shown to the owner is wrong.
- `gui_watchdog_loop` (`service.rs:1854`) calls `ensure_firewall_rules()` every 60 s. That runs `netsh delete rule` + `add rule` for "RemoteView UDP 47800 In/Out" and "RemoteView Service UDP" (3 netsh processes per minute). Between delete and add there is a short window with no rule. If an add fails, the rule is deleted for good.
- Rule creation itself looks right (name/dir/protocol=UDP/localport=47800/profile=any/enable=yes) and runs in the SYSTEM service at start (`service.rs:587`) and at install (`:2071`). The port rule is not tied to a program, so the exe path (Program Files svc vs user exe) does not matter for LAN; the "RemoteView Service UDP" program rule is only an extra.
Fix: decode the value as UTF-16 (`RegValue.vtype==REG_SZ` -> `u16::from_le_bytes` pairs) or use `winreg`'s typed `get_value::<String,_>(name)`. Match `|Name=<name>|` including the `|` delimiters. Do not return false when the registry read gives no match: also run `netsh advfirewall firewall show rule name=...` or the COM `INetFwPolicy2`. In the watchdog, re-create a rule only when it is truly missing, never delete first. Add a unit test with a UTF-16 sample string. Effort: S.

### F4 [HIGH for the user experience, verified] LAN connect has no timeout or diagnosis: the spinner runs forever when nothing arrives
Evidence: `crates/android-core/src/worker.rs:306-310` retries msg1 every 2 s forever. `FAILED` is only emitted after the handshake, 4 s of silence (`POST_HANDSHAKE_SILENCE`). `grep TIMEOUT SessionController.kt` shows nothing relevant. A firewall block, AP isolation, a wrong IP or a missing local-network permission therefore all look like the same endless "connecting" (as in the run11 overlay `0/0`, state=0).
Fix: in the worker, if `dgrams_in == 0` after ~8 s emit `FAILED` with a message like "Máy tính không phản hồi UDP 47800: tường lửa / khác mạng / Wi-Fi chặn thiết bị (AP isolation) / chưa cấp quyền mạng nội bộ". If `dgrams_in > 0` but not established after ~8 s, say "bắt tay thất bại: có thể khác phiên bản host (OTP)". Pass the counters and the last socket error into the message. Effort: S.

### F5 [HIGH, hypothesis] Version skew host vs Android on the LAN OTP (a7dce17)
Evidence: Android always sends "000000" for LAN (`MainActivity.kt:57,409,466`). The host uses "000000" only if its code is >= a7dce17 (`engine.rs:1565-1572`). A service worker that has not self-updated (ADR-0007; the GUI/service version-skew bug already happened on 2026-11-30) still uses the random GUI PIN for LAN -> msg3 fails (`Handshake`/AuthFailed), the client shows "no data from host after handshake: wrong PIN?" after 4 s. The host logs `session (lan): ...` (rate-limited by `WarnGate`).
Also: GUI `pin_card` (`app.rs:1286-1311`) still shows a random PIN + QR with that PIN, and the hint text says "nhập mã PIN" (`app.rs:1189-1191`, `:1272`). The owner can believe the PIN is needed and type it on an old APK -> mismatch -> `AttemptLimiter` lock (3 free failures then 30 s, doubling, max 1 h, keyed by IP:port so a new source port bypasses it, `limiter.rs`).
Fix: (a) log one explicit line at LAN slot creation: `LAN pairing mode: open(000000) | pin | host build=<git sha>`. (b) Put a protocol/build number into the beacon (extra TLV) so Android shows "host cũ, cần cập nhật" when it differs. (c) Show the build/version of the service worker in the GUI status. (d) Make the GUI consistent (see F6). Effort: S-M.

### F6 [HIGH security, verified] PIN-less LAN pairing = any device on the same Wi-Fi can take over the PC
Evidence: `engine.rs:1565-1572` ("000000"), `HostSession::new` ignores who the client is (`client_static` is only used as a label, `multi.rs:~236`), no allow-list, no confirmation on the PC, input injection is enabled for every `Established` client (`multi.rs` `HostSessionEvent::Input`) including SAS (Ctrl+Alt+Del) and the lock screen when the service runs as SYSTEM. Anyone on a café/hotel/university Wi-Fi who sees the beacon or scans UDP 47800 can connect and control the machine (the host also has the firewall opened for profile=any, i.e. including Public).
"1-tap" is a legitimate UX goal; trust is not established at all.
Fix (S-M): trust-on-first-use with an approval on the PC. First connection from an unknown `client_static` -> host sets state `Pairing` and the GUI/tray shows "Cho phép <tên thiết bị> (IP)?" (Allow / Deny, `ControlMessage::DeviceInfo` name). Allowed static keys are stored (`%ProgramData%\RemoteView\trusted.json`); known keys connect instantly (still 1 tap). Alternative: the "000000" window is open only for N seconds after a button press in the GUI/tray ("Cho phép thiết bị mới"). Make the firewall rule profile `private,domain` by default, and enable Public only if the user opts in. Effort: M.

### F7 [MEDIUM, verified] A failing LAN bind (port 47800 busy, e.g. 10048) is invisible
Evidence: `multi.rs:660` only logs. `open_lan` runs `UdpIo::bind(...)` and the Err is sent via `ready_tx` (`engine.rs:481-483`), but the GUI status stays "Đang chờ thiết bị". The beacon does not start either, so the tablet never lists the host and the manual IP gets no answer. Typical causes: a second worker (GUI child fallback `RemoteView.exe --host-worker` while the service worker is alive), an orphan from the previous session, or another program on UDP 47800.
Fix: put `lan_error` into `status.clients[]`/`status.warnings` (additive JSON), and show a red chip in the GUI "Wi-Fi: cổng 47800 đang bị chiếm bởi PID x" (`GetExtendedUdpTable` to find the owner). When the service is healthy, the GUI must not start its own child worker (check the `ServiceUnresponsive` fallback). Effort: S-M.

### F8 [MEDIUM, verified] Android: local-network / nearby-devices permission is requested only once, the result is ignored, and not at all when launched by a USB cable
Evidence: `MainActivity.kt:102-103` (result `/* bỏ qua */`), `:117-121` (`if (!launchedByUsb) requestNetworkPermissions()`), `:709-725`. On Android 16/17 (S10+ / S26+ per ADR notes) a denied `ACCESS_LOCAL_NETWORK` blocks outbound connects to LAN hosts and inbound beacons silently (the exact enforcement depends on targetSdk, which is 36 here: **hypothesis**, verify on the device). If the dialog was dismissed once, Android will not show it again (it becomes "denied") and there is no UI to explain it. The manifest comment itself says the permission name/behavior is "CHƯA XÁC MINH" (`AndroidManifest.xml`).
Fix: log `checkSelfPermission` for both permissions at app start and when `connectTo` is called (`RvLog.i("perm local_network=...")`); on deny show a banner with a button to open the app's permission settings; re-request on `onResume` before the first LAN connect; do not skip it just because the launch came from USB (ask on first LAN use). Effort: S.

### F9 [MEDIUM, hypothesis] The Android socket is not bound to the Wi-Fi `Network`
Evidence: `bind_connected_udp` (`lan.rs`) opens a plain socket; `nativeSetCellularNetwork` is an empty stub (`jni_bridge.rs:548-554`); `grep bindProcessToNetwork|bindSocket` on the app returns nothing. Samsung "Auto switch to mobile data" / a Wi-Fi without internet (hotspot, offline router, captive portal) leaves cellular as the default network, and traffic to 192.168.x/10.x may be routed through the default network (it fails) or Wi-Fi is unvalidated and apps get no route. Both Tab S10+/S26+ can have a SIM.
Fix: find the `Network` with `TRANSPORT_WIFI` (or ETHERNET / USB tether) via `ConnectivityManager`, `network.bindSocket()` the DatagramSocket via a fd-passing JNI, or simply `bindProcessToNetwork(wifi)` while a LAN session runs (reset on stop). Add the chosen interface to the overlay. Effort: M.

### F10 [MEDIUM, verified] Video burst without pacing; the pacer exists but is unused
Evidence: `UdpIo::send` (`crates/session/src/udp.rs:53-58`) does a non-blocking `send_to`, drops on error (`let _ =`). `HostSession::send_video_frame` (`host.rs:~260-300`) sends all shards in a tight loop (an IDR at 2800x1752 can be 300-600 KB = 250-500 packets in < 1 ms). `rv_transport::pacer::Pacer` (token bucket, control-before-video) is not referenced anywhere in host or client (`grep -rn pacer` finds only lib.rs). Wi-Fi APs and the Android NIC buffer drop such bursts -> frame loss exactly at keyframes, which then triggers F11.
Fix: a per-client send queue drained by a timer thread at ~1.3x the stream bitrate (video) with control/audio priority (use the existing `Pacer`), `SO_SNDBUF` 1-2 MB, `IP_TOS`/DSCP 0x2E (EF) or AC_VI on the socket (Wi-Fi WMM). Pace IDRs over ~half a frame interval. Effort: M.

### F11 [HIGH for picture quality on Wi-Fi, verified] No loss recovery: infinite GOP + the client never asks for an IDR when frames are lost
Evidence: the encoder runs with `GopsPerIdr=0` and no periodic IDR (`amf.rs:983`, `SessionController.kt:200-206` says so). Recovery IDRs are requested only by: `STATE_ESTABLISHED` (`SessionController.kt:794`), surface re-creation, and `StallWatchdog`/`healTick` when the decoder produces NO output. A lost P-frame still produces output (with broken references), so nothing triggers. `ClientSession` counts evictions (`evicted_frames`, `loss_permille`) only for `FeedbackStats`; nothing converts it to `RequestIdr`. On LAN with 1% loss the picture degrades permanently until an unrelated event forces an IDR.
Fix: (client) in `worker.rs`, when `evicted_frames` grows or a frame_id gap is seen, send `RequestIdr`, rate-limited (e.g. >= 500 ms between requests, exponential up to 2 s). (host) a safety net on the LAN client only: if no IDR was sent for 2-4 s while any LAN client is streaming -> force an IDR (cheap at LAN speed; skip for USB-only because it is reliable). Better, in the longer term: intra-refresh (AMF `IntraRefreshNumMBsPerSlot` / slice-based) or LTR to avoid IDR bursts. Effort: S (request) / M (intra refresh).

### F12 [MEDIUM, verified] FEC reacts too late and too little on LAN
Evidence: `fec.rs:19,33-40`: parity is 0 while `loss < 0.1%`; `ratio = clamp(2*loss + 0.05, 0.05, 0.5)`. `loss` comes from the client's `FeedbackStats` once per second, measured as FRAME loss (`frame_outcomes`), not shard loss, and capped by the 100-frame window. At 120 fps one second of video is 120 frames; at 1% frame loss (=1 frame) the first parity appears 1+ s after the damage and with only 7%. Wi-Fi loss comes in bursts of several packets per ms; `k <= 64` shards per block interleaved is good, but 5-7% parity per block of 40 shards is 2-3 shards and is overwhelmed by a 5-packet burst.
Fix: start LAN/Wi-Fi sessions with a floor of ~5-8% parity from the first frame (`loss` initial 0.02) and only drop to 0 after 10 s of clean feedback; compute the client's shard-level loss (count missing indices vs received) and send it in `FeedbackStats`; use parity for P-frames sized in absolute shards (min 1-2 per frame >= 8 shards) because a P-frame loss is catastrophic (F11). Effort: M.

### F13 [MEDIUM, verified] Reply-path / ICMP / socket details on the host
- `UdpIo::bind` has no `SO_SNDBUF`/`SO_RCVBUF` tuning (`udp.rs:26-37`; the Android side sets 4 MB, `lan.rs:UDP_RCVBUF_BYTES`). The host receive queue holds 512 datagrams (`engine.rs: sync_channel(512)`); Input/Feedback is small, OK.
- `tx.try_send(...)` drops silently when the 512-slot queue is full (same place): input and handshake packets are indistinguishable from video-feedback bursts; acceptable.
- IPv6 is unsupported on the host (`0.0.0.0` only, beacon IPv4 only) while the Android parser accepts IPv6 (`parse_target`). On an IPv6-only or dual-stack-with-preference network nothing breaks (IPv4 still exists), but document it.

### F14 [MEDIUM, verified] "Client is Established on the tablet before the host has confirmed" - msg3 loss gives a false "wrong PIN" error
Evidence: `client.rs:handle_handshake` sets `Established` right after sending msg3 (UDP, no ack). If msg3 is lost or rate-limited (`HANDSHAKE_MIN_INTERVAL` 500 ms applies to msg1 only), the tablet waits 4 s and reports "no data from host after handshake: wrong PIN?" (`worker.rs:311-314`) even though the PIN was right. The client then calls `connectTo` again -> new socket -> new msg1; fine, but confusing.
Fix: resend msg3 up to 3 times (host already ignores duplicates: `pending` is `take()`n, so a duplicate msg3 gives "unexpected msg3", which is harmless) until the first authenticated packet arrives; and reword the error: "chưa nhận dữ liệu (mất gói bắt tay / sai mã)". Effort: S.

### F15 [LOW, verified] GUI/UX gaps for LAN
- `app.rs:1286-1311`: the PIN card and QR still show for Both/Lan, with the random OTP that LAN no longer uses. The Android QR scanner is not implemented (`strings.xml: home_qr_todo "Quét QR: chưa triển khai"`, `HomeScreen.kt:140`). `local_ip()` (`util.rs:23`) is evaluated once at GUI start, uses the default-route adapter (may be VPN/virtual), and the GUI does not display the IP anywhere except inside the QR.
- Device list has the LAN entry (`kind:"lan"`) only after the client connects (`lan_peer_name`), so there is no "host is advertising on X, Y, Z" diagnostic.
Fix: replace the PIN card in `Both`/`Lan` with: the list of active LAN addresses (all adapters, name + IP), "Wi-Fi: đang lắng nghe 47800 [OK/lỗi]", firewall status (after F3), pairing mode (F6) and the pending-approval dialog. Remove/redo the QR when pairing exists. Effort: M.

### F16 [LOW, verified] Slot lifecycle: `HostSession::new` (Argon2id 19 MiB x2) runs on the session thread every time a LAN client leaves
`multi.rs:90-95` -> `derive_psk` (`psk.rs:18`) ~20-60 ms on a desktop CPU; it also runs on every GUI "Tạo mã mới" (otp_changed -> `lan = None`). It stalls the USB client's video loop for that time. With PIN-less pairing the PSK is constant: cache the derived `Psk` per OTP in `Ctx`. Effort: S.

### F17 [LOW, verified] Beacon runs even when no tablet is listening; no IP info for hosts behind multiple adapters
Same root as F2. Also the beacon carries no "pairing mode"/version/protocol flags (F5).

---------------------------------------------------------------------
## 2. Items checked and found OK (so they are not re-investigated)
- Bind address/port: `0.0.0.0:47800` in both single modes and `--both` (`engine.rs:136,1745`, `multi.rs:652`). The data port equals `DISCOVERY_PORT`; the receiver ignores beacons by MAGIC before peer logic (`engine.rs:540-545`), so the host's own broadcast does not lock the peer.
- `decide_lan_peer` (`engine.rs:447-473`) is logically right: while `!established`, a valid msg1 replaces the peer (new ephemeral source port), non-msg1 never locks an empty slot, and while established only the active peer is accepted. `Transport::lan()` and `Client::new` reset `established`/`peer` and drain stale datagrams. Unit test exists (`engine.rs:~2685`).
- SharedPeer race guard: no deadlock found. Residual race: a msg1 that arrives between the slot recreation and the `peer=None` reset is lost; the client retries after 2 s.
- AttemptLimiter: with the public "000000" no failures occur normally; the limiter keys on IP:port so it neither locks nor protects a retrying client (see F5/F6).
- Keepalive/timeouts: host idle 5 s, client idle 5 s, keepalive 1 s, ping 1 s. Reasonable for LAN; 5 s may disconnect on a Wi-Fi roam or Android doze. USB 2.5 s.
- Firewall rule parameters and elevation: created by the SYSTEM service (`netsh`) with `profile=any`; the UDP rule has no program binding, so the GUI-fallback child exe is also covered.
- MTU/fragmentation: shard payload max 1150 B (`fec.rs:15`) + video header 20 + outer 12 + AAD digest 16 + AEAD tag 16 = ~1214 B datagram < 1472 (no IP fragmentation on a 1500 MTU Wi-Fi/Ethernet; fine over typical VPN/hotspot MTUs too). Control packets can be larger (`engine.rs: 65536 buf` comment: cursor shape, Android log chunks): CursorShape RGBA can exceed 1472 B -> IP fragmentation on Wi-Fi (loss of one fragment loses the packet); minor, they are retried by state resend only on IDR/reset.
- Video in `--both`: fan-out to every established LAN client (`multi.rs` fan-out loop; `need_key` gating, `paused` handling). Stats are counted per `IoStats` and sent to the GUI via `stats_json` (lead client's RTT/decode only).

---------------------------------------------------------------------
## 3. Task 2: bandwidth / latency efficiency of the transport

T1 [MEDIUM] Per-packet overhead is ~5.6% plus 28 B IP/UDP: payload 1150, VIDEO_HEADER 20 (`proto/media.rs:10`), OUTER_HEADER 12, AEAD tag 16, AAD digest 16 INSIDE the ciphertext (`crypto/session.rs:7-8,43-46`; it re-hashes the 12-byte AAD with SHA-256 per packet and per open, then compares). Using the Noise `write_message` AAD directly would save 16 B/packet (1.3%) and 1 SHA-256 per packet. Larger payload on LAN: 1150 -> ~1380 (still < 1472) saves ~16% of packets (CPU, interrupts, AP airtime). USB (reliable): shard size could be 16-32 KB (`MAX_RECORD` 64 KB, `framing.rs:6`), cutting packet count 15-25x and AEAD/SHA calls. `MAX_SHARD_PAYLOAD` is a single constant; make it a per-link parameter of `encode_frame`. The receiver already derives the shard length from the data. Effort: M.

T2 [MEDIUM] FEC (see F12): ratio fixed to loss*2+5%, no adaptation to actual shard loss/burst, no floor at start, reaction >= 1 s. USB correctly uses `set_loss(0.0)` (`multi.rs:~460`). FEC encode runs per client even when both would use identical shards: with USB loss 0 it is a cheap split, so the dup cost is only encryption (see T6).

T3 [HIGH] No pacing (F10) and no congestion control: the encoder bitrate is set by the slider/`bitrate_override_bps`; nothing lowers it when `recv_kbps`/loss/RTT degrade, and `FeedbackStats.recv_kbps` is received but unused for rate control (`multi.rs` just stores rtt/decode). 2800x1752@120 q85 => ~46 Mbps (HEVC) to ~71 Mbps (H.264) from `slider_to_bitrate`, on shared Wi-Fi that can exceed the usable rate in a busy channel. Add a simple AIMD/GCC on `loss`, RTT slope and `recv_kbps`, drop the target by 20-30% on sustained loss (and signal it with `VideoEvent::Bitrate`, the plumbing exists), and let it recover slowly. Effort: M-L.

T4 [HIGH] Retransmit / IDR policy (F11): infinite GOP + no loss-driven IDR; every `RequestIdr`/new client/`need_key` sets one shared `idr` flag, so an IDR requested by the LAN tablet is ALSO sent to the USB client (`multi.rs:348-352`, and `send_video` only filters `need_key`). Cost: a ~5-10x larger frame to a client that did not ask. Mitigation: after an IDR is produced, send it only to clients that asked (track `want_idr` per client and `key` per frame). Also add intra-refresh to avoid large IDR bursts at 120 fps. NACK-based shard retransmit for P-frames (the host keeps the last ~20 ms of encrypted shards; the client asks for missing indices when a block cannot be recovered) would remove most IDR requests; effort L, only after F10/F11/F12.

T5 [LOW] Keepalive/ping rates: keepalive only when nothing else was sent for 1 s, `Ping` 1 per second, `FeedbackStats` 1 per second, input event per packet (no batching of touch events: 1 UDP per MOVE; at 240 Hz touch that is 240 packets/s; coalesce into <= 8 ms bundles on the client). Radio wake-ups (Wi-Fi power save) matter more than bytes: keep the `WifiLock FULL_LOW_LATENCY` (already there).

T6 [MEDIUM] Duplicate sends in `--both`: one capture/encode, but per client: FEC split + seal (`seal` allocates 3 Vecs per packet: `channel.rs:seal`: `out`, `inner`, plus `crypto::seal` `buf` and `out`) and encodes `framed` (copy of the whole frame, `host.rs:~268`) once per client. At 120 fps x 50 Mbps that is ~5k packets/s per client, ~4 allocations each. Not the bottleneck, but easy to remove: build `framed` once per frame and share `Arc<[u8]>`, reuse the `Vec` buffers, and seal in place (`encrypt_in_place_detached`). Quality = min(client qualities) throttles USB when the tablet asks for less (ADR-0008 known limitation).

T7 [LOW] USB batching is fine: `WRITE_BATCH` 32 KB coalescing, writer thread, queue of 1024 records (`usb-link/link.rs:14-22,168-214`). With larger USB shards (T1) the `WRITE_QUEUE` of 1024 records would hold far more data; re-check the bound in bytes, not records.

---------------------------------------------------------------------
## 4. Prioritized LAN fix plan

P0 (do first; each is small and independently testable):
1. F1: `SIO_UDP_CONNRESET` + `ConnectionReset => continue` (engine.rs `open_lan`). 
2. F3: fix the registry UTF-16 parse + never delete-then-add unless missing (service.rs). Add log "firewall: ok (in/out/prog)" once per start, not per minute.
3. F4: Android connect timeout/diagnostic message (worker.rs + SessionController) with counters from `nativeGetLanStats`.
4. F2: multi-adapter beacon (per-interface subnet-directed broadcast + advertised IP in the beacon) and log each interface used: `LAN beacon: adapter <name> <ip>/<mask> -> <bcast>`.
5. F5: log pairing mode and build at LAN slot creation; add build/proto number to the beacon; Android shows host build.
6. F7: surface "LAN bind failed" in the GUI status + log the owner PID.

P1:
7. F6: TOFU approval / pairing window (security) - ship before wider use.
8. F11: loss-driven `RequestIdr` from the client + 3 s LAN safety IDR on the host.
9. F8/F9: permission logging + banner, bind to the Wi-Fi `Network`.
10. F10 + F12: pacing and FEC floor/shard-level loss.
11. F14, F15, F16.

P2: T1 (per-link shard size, AAD digest removal), T3 (bitrate adaptation), T4 (per-client IDR, intra refresh), T6 (allocation cuts).

---------------------------------------------------------------------
## 5. Test checklist for the owner

### A. Before testing: on the Windows laptop (PowerShell as Administrator)
1. Which build runs: `Get-Process RemoteViewSvc,RemoteView | Select Id,Path,StartTime`. The service and the GUI should both be the latest (compare file version / SHA). Version skew = F5.
2. Listening socket: `Get-NetUDPEndpoint -LocalPort 47800 | Select LocalAddress,OwningProcess` then `Get-Process -Id <pid>`. Expected: exactly one process (RemoteViewSvc.exe worker or RemoteView.exe `--host-worker`), `0.0.0.0`. Two entries or none = F7.
3. Firewall rules: `Get-NetFirewallRule -DisplayName "RemoteView*" | Format-Table DisplayName,Enabled,Direction,Action,Profile` and `Get-NetFirewallPortFilter -AssociatedNetFirewallRule (Get-NetFirewallRule -DisplayName "RemoteView UDP 47800 In")`. Expect Enabled=True, Allow, Any profile, UDP 47800. Also look for BLOCK rules for RemoteView/RemoteViewSvc: `Get-NetFirewallRule -Action Block | ? DisplayName -match "RemoteView"` (a "Deny" clicked in an earlier Windows prompt creates block rules that beat allow rules).
4. Profile + settings: `Get-NetConnectionProfile` (Public/Private) and `Get-NetFirewallProfile | Select Name,Enabled,DefaultInboundAction,AllowInboundRules` (if AllowInboundRules is False for the active profile "Block all incoming" is on and overrides the allow rule).
5. Adapters: `Get-NetIPConfiguration` / `route print -4`. Note the Wi-Fi IP the tablet should see and whether vEthernet/VPN/TeamViewer adapters exist (F2). Check that Wi-Fi and Ethernet are not both on the tablet's subnet (F2b).
6. Open log: `%ProgramData%\RemoteView\logs` (and the GUI "Xuất log"). Search for the lines in section C.

### B. Network facts on the tablet
7. Same SSID/subnet as the laptop, no "AP isolation / Client isolation" (hotspots and guest Wi-Fi), mobile data OFF for the test, VPN OFF, Samsung "Auto switch to mobile data" OFF, "Intelligent Wi-Fi" OFF.
8. Settings > Apps > RemoteView > Permissions: "Nearby devices" and (Android 16+) "Local network" must be Allowed (F8).
9. In-app Diagnostics screen: "Số host phản hồi beacon (UDP 47800)" should be >= 1 (host discovered). If 0: beacon path problem (F2/F3/firewall/AP isolation).
10. If the list is empty, type the laptop Wi-Fi IPv4 manually (`ip:47800`). If manual works and the list does not: discovery (F2). If neither works: firewall/AP isolation/permission/binding (F3, F8, F9).

### C. Log lines to look for
Host (`rv-host` / service log):
- `LAN: listening on 0.0.0.0:47800 (discovery beacon on UDP 47800)` - socket OK. Absent + `LAN: ... thử lại sau 5 s` = bind failure (F7).
- `LAN: rx handshake msg1 from <ip:port> (NNB, active_peer updated)` - first Android packet reached the host. Absent while the tablet sends = firewall/AP isolation/wrong IP. Repeated with changing ports = tablet retries (normal until established).
- `LAN: dropped packet from ... reason=DropWrongPeer/DropUnestablishedNonMsg1` - peer filtering (informational).
- `session (lan): <error>` or `peer locked out after wrong OTP` - OTP mismatch/version skew (F5).
- `both: client lan đã kết nối (<ip>)` then `client lan Hello: ...` and `client lan DeviceInfo` - handshake + control OK.
- `link lost (lan): udp receiver stopped` - F1 (WSAECONNRESET) in the wild. Expected to disappear after the fix.
- `LAN discovery beacon stopped` - beacon died.
- `firewall: added rule ...` appearing every minute (service log) = F3 (it should appear once after install). `preflight: ... firewall_47800=false` while the rule exists = F3.
- `handshake rate limited (lan)` repeatedly - more than 1 msg1/500 ms (Android retry storm; shouldn't happen at 2 s).
Android (Nhật ký in-app / overlay):
- `connectLan: target=<ip:47800>` then `nativeConnect(...) -> handle=N` (handle=0 = invalid address).
- Overlay `byte vào/ra` and `datagram vào/ra`: out > 0 and in = 0 => packets leave but nothing returns (firewall/isolation/wrong host IP/permission/binding). Both 0 => socket never sent (permission/binding/`udp send:` error in `native`).
- `native: state=0` stuck at CONNECTING = F4 (no timeout).
- `no data from host after handshake: wrong PIN?` = msg3 lost or OTP/version mismatch (F5/F14).

### D. Functional tests after the fixes
1. Cold start: service running, no GUI. Tablet on Wi-Fi: host appears within 3 s; tap -> video in < 3 s.
2. Disconnect/reconnect 10x (kill app, background, tap again): no `udp receiver stopped`, the host stays listed, no >2 s gaps (F1).
3. Laptop with a Hyper-V/WSL adapter and a VPN enabled: tablet still lists the host with the Wi-Fi IP (F2).
4. Two tablets (S10+, S26+) + USB: LAN slot accepts one; second tablet gets a clear "host bận" message; USB unaffected.
5. Wrong network (tablet on mobile data / other subnet): app shows the F4 diagnosis within ~8 s.
6. Firewall: `netsh advfirewall firewall delete rule name="RemoteView UDP 47800 In"`; within 60 s the service log shows exactly one `added rule`, and none afterwards (F3). Disable the Public-profile allow and confirm the failure message.
7. Packet loss: use `clumsy` on the laptop (drop 1-3% UDP 47800) or a congested channel. Picture must heal within < 1 s (F11/F12), no permanent smearing.
8. Burst loss at keyframe: press `Win+D`, switch windows quickly; check `loss` % in the overlay and absence of freezes (F10).
9. Security: from a third device on the same Wi-Fi run the Android app (or a Rust client) with "000000" - after F6 it must be refused/queued for approval on the PC.
10. Sleep/wake and lock screen: lock Windows (Win+L); tablet still connected; unlock; no stuck keys; LAN keeps working (service worker).
