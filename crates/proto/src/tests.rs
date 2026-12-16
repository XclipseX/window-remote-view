use super::*;

fn rt<T, E, D>(v: &T, enc: E, dec: D)
where
    T: PartialEq + core::fmt::Debug,
    E: Fn(&T, &mut Vec<u8>) -> Result<()>,
    D: Fn(&[u8]) -> Result<(T, usize)>,
{
    let mut buf = vec![0xAA]; // pre-existing content must be preserved
    enc(v, &mut buf).unwrap();
    let body = &buf[1..];
    let (got, n) = dec(body).unwrap();
    assert_eq!(&got, v);
    assert_eq!(n, body.len());
    // every strict prefix must fail cleanly
    for cut in 0..body.len() {
        assert!(dec(&body[..cut]).is_err(), "prefix {cut} decoded");
    }
    // trailing bytes are not consumed
    let mut extra = body.to_vec();
    extra.extend_from_slice(&[1, 2, 3]);
    assert_eq!(dec(&extra).unwrap().1, body.len());
}

#[test]
fn outer_roundtrip_and_layout() {
    let h = OuterHeader {
        flags: 0x5,
        session_id: 0xDEADBEEF,
        packet_type: PacketType::Control,
        nonce_counter: 0x0102_0304_0506,
    };
    let mut b = Vec::new();
    h.encode(&mut b).unwrap();
    assert_eq!(
        b,
        [0x25, 0xDE, 0xAD, 0xBE, 0xEF, 0x04, 1, 2, 3, 4, 5, 6]
    );
    rt(&h, OuterHeader::encode, OuterHeader::decode);
}

#[test]
fn outer_rejections() {
    let mut b = Vec::new();
    let mut h = OuterHeader::new(1, PacketType::Video, NONCE_MAX + 1);
    assert!(h.encode(&mut b).is_err());
    assert!(b.is_empty());
    h.nonce_counter = NONCE_MAX;
    h.flags = 16;
    assert!(h.encode(&mut b).is_err());
    h.flags = 0;
    h.encode(&mut b).unwrap();
    let mut bad = b.clone();
    bad[0] = 0x30;
    assert_eq!(
        OuterHeader::decode(&bad),
        Err(ProtoError::UnsupportedVersion(3))
    );
    bad[0] = 0x20;
    bad[5] = 0x7F;
    assert_eq!(
        OuterHeader::decode(&bad),
        Err(ProtoError::UnknownPacketType(0x7F))
    );
}

fn video(len: usize) -> VideoPacket {
    VideoPacket {
        frame_id: 7,
        capture_ts_us: 123456,
        codec_flags: codec_flags::CODEC_H264 | codec_flags::FLAG_KEYFRAME,
        block_idx: 1,
        block_count: 3,
        shard_idx: 3,
        data_k: 4,
        parity_m: 2,
        payload: (0..len).map(|i| i as u8).collect(),
    }
}

#[test]
fn video_roundtrip() {
    rt(&video(0), VideoPacket::encode, VideoPacket::decode);
    rt(&video(1150), VideoPacket::encode, VideoPacket::decode);
    let mut b = Vec::new();
    video(10).encode(&mut b).unwrap();
    assert_eq!(b.len(), VIDEO_HEADER_LEN + 10);
    assert_eq!(&b[18..20], &[0, 10]);
}

#[test]
fn video_wide_fields_roundtrip() {
    let mut p = video(5);
    p.block_idx = 254;
    p.block_count = 255;
    p.shard_idx = 1000;
    p.data_k = 900;
    p.parity_m = 200;
    rt(&p, VideoPacket::encode, VideoPacket::decode);
}

#[test]
fn video_rejections() {
    let mut b = Vec::new();
    assert!(matches!(
        video(MAX_SHARD_PAYLOAD + 1).encode(&mut b),
        Err(ProtoError::TooLarge { .. })
    ));
    assert!(b.is_empty());
    let mut p = video(1);
    p.shard_idx = 6;
    assert!(p.encode(&mut b).is_err());
    p.shard_idx = 0;
    p.data_k = 0;
    assert!(p.encode(&mut b).is_err());
    p.data_k = 4;
    p.block_idx = 3;
    assert!(p.encode(&mut b).is_err());
    p.block_idx = 0;
    p.block_count = 0;
    assert!(p.encode(&mut b).is_err());
    p.block_count = 1;
    p.data_k = 32768;
    p.parity_m = 1;
    assert!(p.encode(&mut b).is_err());
    // oversize on decode
    video(1150).encode(&mut b).unwrap();
    b[18..20].copy_from_slice(&1151u16.to_be_bytes());
    b.push(0);
    assert!(matches!(
        VideoPacket::decode(&b),
        Err(ProtoError::TooLarge { .. })
    ));
}

#[test]
fn audio_roundtrip_and_limits() {
    let a = AudioPacket {
        seq_num: 65535,
        capture_ts_us: 99,
        duration_ms: 10,
        channels_rate: 0x21,
        payload: vec![9; 120],
    };
    rt(&a, AudioPacket::encode, AudioPacket::decode);
    let big = AudioPacket {
        payload: vec![0; MAX_AUDIO_PAYLOAD + 1],
        ..a
    };
    assert!(big.encode(&mut Vec::new()).is_err());
}

fn all_input_events() -> Vec<InputEvent> {
    vec![
        InputEvent::MouseRel { dx: -5, dy: 32767 },
        InputEvent::MouseAbs { x: 0, y: 65535 },
        InputEvent::MouseButton { button: 2, down: true },
        InputEvent::Wheel { dx: -120, dy: 120 },
        InputEvent::Key { scancode: 0xE05B, extended: true, down: false },
        InputEvent::Key { scancode: 0x1E, extended: false, down: true },
        InputEvent::Text("Xin chào, thế giới ạ".into()),
        InputEvent::Text(String::new()),
        InputEvent::Touch { points: vec![] },
        InputEvent::Touch {
            points: (0..10)
                .map(|i| TouchPoint { id: i, phase: phase::MOVE, x: i as u16 * 100, y: 5, pressure: 77 })
                .collect(),
        },
        InputEvent::Pen { x: 1, y: 2, pressure: 3, tilt_x: -60, tilt_y: 60, buttons: 3, phase: phase::DOWN },
        InputEvent::SecureAttention,
    ]
}

#[test]
fn input_roundtrip() {
    for (i, event) in all_input_events().into_iter().enumerate() {
        let p = InputPacket { input_seq: i as u16, flags: 0x80, event };
        rt(&p, InputPacket::encode, InputPacket::decode);
    }
}

#[test]
fn input_rejections() {
    let mut b = Vec::new();
    let too_many = InputEvent::Touch {
        points: vec![TouchPoint { id: 0, phase: 0, x: 0, y: 0, pressure: 0 }; 11],
    };
    assert!(InputPacket { input_seq: 0, flags: 0, event: too_many }.encode(&mut b).is_err());
    let long = InputEvent::Text("a".repeat(MAX_TEXT_BYTES + 1));
    assert!(InputPacket { input_seq: 0, flags: 0, event: long }.encode(&mut b).is_err());
    assert!(b.is_empty());
    // touch count 11 on decode
    assert!(InputEvent::decode_payload(sub_type::TOUCH, &[11]).is_err());
    // bad utf-8
    assert_eq!(
        InputEvent::decode_payload(sub_type::TEXT, &[0xFF, 0xFE]),
        Err(ProtoError::InvalidUtf8)
    );
    // unknown subtype, bad bool, trailing bytes, bad key flags
    assert_eq!(InputEvent::decode_payload(0xEE, &[]), Err(ProtoError::UnknownSubType(0xEE)));
    assert!(InputEvent::decode_payload(sub_type::MOUSE_BUTTON, &[1, 2]).is_err());
    assert!(InputEvent::decode_payload(sub_type::SECURE_ATTENTION, &[0]).is_err());
    assert!(InputEvent::decode_payload(sub_type::KEY, &[0, 1, 4]).is_err());
    // payload_len lying about length
    let mut ok = Vec::new();
    InputPacket { input_seq: 1, flags: 0, event: InputEvent::MouseAbs { x: 1, y: 2 } }
        .encode(&mut ok)
        .unwrap();
    ok[5] = 3;
    assert!(InputPacket::decode(&ok).is_err());
}

fn all_controls() -> Vec<ControlMessage> {
    vec![
        ControlMessage::Hello {
            proto_version: 2,
            codecs: codec_mask::H264 | codec_mask::AV1,
            max_w: 3840,
            max_h: 2160,
            max_fps: 144,
        },
        ControlMessage::DisplayConfigChange { w: 1920, h: 1080, fps: 60 },
        ControlMessage::RequestIdr,
        ControlMessage::CursorShape { w: 2, h: 3, hot_x: 1, hot_y: 1, rgba: vec![7; 24] },
        ControlMessage::CursorShape { w: 0, h: 0, hot_x: 0, hot_y: 0, rgba: vec![] },
        ControlMessage::ClipboardSync("clipboard \u{1F600} text".into()),
        ControlMessage::QualitySliderUpdate { quality: 100, width: 1280, height: 720, fps: 30 },
        ControlMessage::QualitySliderUpdate { quality: 1, width: 0, height: 0, fps: 0 },
        ControlMessage::PauseVideo(true),
        ControlMessage::PauseVideo(false),
        ControlMessage::FeedbackStats { rtt_us: 12_000, loss_permille: 25, recv_kbps: 20_000, decode_us: 3_500 },
        ControlMessage::Ack { ctrl_seq: 42 },
        ControlMessage::Keepalive,
        ControlMessage::StreamConfig {
            codec: codec_flags::CODEC_H265,
            width: 2800,
            height: 1752,
            fps: 120,
            bitrate_kbps: 80_000,
        },
        ControlMessage::DeviceInfo { name: "Galaxy Tab S10+ (SM-X826B)".into() },
        ControlMessage::DeviceInfo { name: String::new() },
        ControlMessage::CursorPos { x: 0, y: 65535, visible: true },
        ControlMessage::CursorPos { x: 32768, y: 1, visible: false },
        ControlMessage::LogChunk { name: "tab-s10.log".into(), seq: 7, last: false, data: vec![1; 1000] },
        ControlMessage::LogChunk { name: String::new(), seq: u32::MAX, last: true, data: vec![] },
        ControlMessage::LogChunk { name: "n".repeat(64), seq: 0, last: true, data: vec![9; 16 * 1024] },
        ControlMessage::Ping { ts_us: 0 },
        ControlMessage::Ping { ts_us: 0x0102_0304_0506_0708 },
        ControlMessage::Pong { ts_us: u64::MAX },
        ControlMessage::RequestLog,
        ControlMessage::TextInputFocus { active: true, x: 100, y: 65535, w: 3000, h: 40, password: false },
        ControlMessage::TextInputFocus { active: false, x: 0, y: 0, w: 0, h: 0, password: true },
        ControlMessage::ShowWindowsKeyboard { show: true },
        ControlMessage::ShowWindowsKeyboard { show: false },
        ControlMessage::ExternalKeyboard { present: true },
        ControlMessage::ExternalKeyboard { present: false },
        ControlMessage::BenchCommand { action: 1, phase: 0, secs: 90 },
        ControlMessage::BenchCommand { action: 3, phase: 255, secs: u16::MAX },
        ControlMessage::MicConfig(MicConfig {
            enabled: true,
            bitrate_kbps: 48,
            low_delay: false,
            fec: true,
            dtx: true,
            aec_mode: MicAecMode::SoftwareAec3.as_u8(),
        }),
        ControlMessage::MicConfig(MicConfig {
            enabled: false,
            bitrate_kbps: 64,
            low_delay: true,
            fec: false,
            dtx: false,
            aec_mode: MicAecMode::Off.as_u8(),
        }),
        ControlMessage::MicState(MicState {
            state: MicStateKind::Active.as_u8(),
            input_kind: MicInputKind::SpeakerPhone.as_u8(),
            message: "ok".into(),
        }),
        ControlMessage::MicState(MicState {
            state: MicStateKind::PausedByOs.as_u8(),
            input_kind: MicInputKind::Headset.as_u8(),
            message: String::new(),
        }),
        ControlMessage::MicTelemetry(MicTelemetry {
            loss_permille: 35,
            jitter_ms: 14,
        }),
    ]
}

#[test]
fn control_roundtrip() {
    for (i, message) in all_controls().into_iter().enumerate() {
        let p = ControlPacket { ctrl_seq: i as u16, message };
        rt(&p, ControlPacket::encode, ControlPacket::decode);
    }
    // Verify exact op codes and big-endian u64 layout for Ping/Pong/RequestLog.
    assert_eq!(op_code::PING, 0x0F);
    assert_eq!(op_code::PONG, 0x10);
    assert_eq!(op_code::REQUEST_LOG, 0x11);
    assert_eq!(op_code::TEXT_INPUT_FOCUS, 0x12);
    assert_eq!(op_code::SHOW_WINDOWS_KEYBOARD, 0x13);
    assert_eq!(op_code::EXTERNAL_KEYBOARD, 0x14);
    assert_eq!(op_code::BENCH_COMMAND, 0x15);
    let mut bc = Vec::new();
    ControlMessage::BenchCommand { action: bench_action::PHASE, phase: 2, secs: 0x0102 }.encode_payload(&mut bc).unwrap();
    assert_eq!(bc, [2, 2, 1, 2]);
    let mut e = Vec::new();
    ControlMessage::ExternalKeyboard { present: true }.encode_payload(&mut e).unwrap();
    assert_eq!(e, [1]);
    let mut f = Vec::new();
    ControlMessage::TextInputFocus { active: true, x: 0x0102, y: 0x0304, w: 0x0506, h: 0x0708, password: true }
        .encode_payload(&mut f)
        .unwrap();
    assert_eq!(f, [1, 1, 2, 3, 4, 5, 6, 7, 8, 1]);
    let mut b = Vec::new();
    ControlMessage::Ping { ts_us: 0x0102_0304_0506_0708 }.encode_payload(&mut b).unwrap();
    assert_eq!(b, [1, 2, 3, 4, 5, 6, 7, 8]);
    b.clear();
    ControlMessage::Pong { ts_us: 0x0102_0304_0506_0708 }.encode_payload(&mut b).unwrap();
    assert_eq!(b, [1, 2, 3, 4, 5, 6, 7, 8]);
    b.clear();
    ControlMessage::RequestLog.encode_payload(&mut b).unwrap();
    assert!(b.is_empty());
}

#[test]
fn control_rejections() {
    let enc = |m: ControlMessage| ControlPacket { ctrl_seq: 0, message: m }.encode(&mut Vec::new());
    assert!(enc(ControlMessage::QualitySliderUpdate { quality: 0, width: 1, height: 1, fps: 1 }).is_err());
    assert!(enc(ControlMessage::QualitySliderUpdate { quality: 101, width: 1, height: 1, fps: 1 }).is_err());
    assert!(enc(ControlMessage::LogChunk { name: "n".repeat(65), seq: 0, last: true, data: vec![] }).is_err());
    assert!(enc(ControlMessage::LogChunk { name: "a".into(), seq: 0, last: true, data: vec![0; 16 * 1024 + 1] }).is_err());
    assert!(ControlMessage::decode_payload(op_code::CURSOR_POS, &[0, 0, 0, 0, 2]).is_err());
    // rgba size mismatch
    assert!(enc(ControlMessage::CursorShape { w: 2, h: 2, hot_x: 0, hot_y: 0, rgba: vec![0; 15] }).is_err());
    // cursor too big for u16 payload (128*128*4 = 65536)
    assert!(enc(ControlMessage::CursorShape { w: 128, h: 128, hot_x: 0, hot_y: 0, rgba: vec![0; 65536] }).is_err());
    // clipboard too big
    assert!(enc(ControlMessage::ClipboardSync("a".repeat(65536))).is_err());
    assert!(enc(ControlMessage::ClipboardSync("a".repeat(65535))).is_ok());
    // decode side
    assert!(ControlMessage::decode_payload(op_code::QUALITY_SLIDER_UPDATE, &[0, 0, 1, 0, 1, 0, 1]).is_err());
    assert_eq!(ControlMessage::decode_payload(0xEE, &[]), Err(ProtoError::UnknownOpCode(0xEE)));
    assert!(ControlMessage::decode_payload(op_code::PAUSE_VIDEO, &[2]).is_err());
    assert!(ControlMessage::decode_payload(op_code::REQUEST_IDR, &[0]).is_err());
    // Ping / Pong / RequestLog truncated & trailing rejections
    assert!(matches!(
        ControlMessage::decode_payload(op_code::PING, &[]),
        Err(ProtoError::Truncated { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_payload(op_code::PING, &[0; 7]),
        Err(ProtoError::Truncated { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_payload(op_code::PING, &[0; 9]),
        Err(ProtoError::LengthMismatch { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_payload(op_code::PONG, &[]),
        Err(ProtoError::Truncated { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_payload(op_code::PONG, &[0; 7]),
        Err(ProtoError::Truncated { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_payload(op_code::PONG, &[0; 9]),
        Err(ProtoError::LengthMismatch { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_payload(op_code::REQUEST_LOG, &[0]),
        Err(ProtoError::LengthMismatch { .. })
    ));
    assert!(ControlMessage::decode_payload(op_code::TEXT_INPUT_FOCUS, &[1, 0, 0]).is_err());
    assert!(ControlMessage::decode_payload(op_code::TEXT_INPUT_FOCUS, &[0; 11]).is_err());
    assert!(ControlMessage::decode_payload(op_code::TEXT_INPUT_FOCUS, &[2, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
    assert!(ControlMessage::decode_payload(op_code::SHOW_WINDOWS_KEYBOARD, &[]).is_err());
    assert!(ControlMessage::decode_payload(op_code::SHOW_WINDOWS_KEYBOARD, &[1, 1]).is_err());
    assert_eq!(
        ControlMessage::decode_payload(op_code::CLIPBOARD_SYNC, &[0xC0]),
        Err(ProtoError::InvalidUtf8)
    );
    // cursor header claims huge image with tiny body: must not allocate/panic
    let hdr = [0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0];
    assert!(ControlMessage::decode_payload(op_code::CURSOR_SHAPE, &hdr).is_err());
}

#[test]
fn packet_enum_roundtrip() {
    let pkts = vec![
        Packet::Video(video(100)),
        Packet::Audio(AudioPacket { seq_num: 1, capture_ts_us: 2, duration_ms: 5, channels_rate: 3, payload: vec![1, 2, 3] }),
        Packet::Input(InputPacket { input_seq: 9, flags: 0, event: InputEvent::SecureAttention }),
        Packet::Control(ControlPacket { ctrl_seq: 3, message: ControlMessage::RequestIdr }),
    ];
    for p in pkts {
        let mut b = Vec::new();
        p.encode(&mut b).unwrap();
        let (d, n) = Packet::decode(p.packet_type(), &b).unwrap();
        assert_eq!(d, p);
        assert_eq!(n, b.len());
        // wrong type must not panic
        for t in [PacketType::Video, PacketType::Audio, PacketType::Input, PacketType::Control] {
            let _ = Packet::decode(t, &b);
        }
    }
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
}

#[test]
fn fuzz_random_bytes_never_panic() {
    let mut rng = Lcg(0x1234_5678);
    let types = [PacketType::Video, PacketType::Audio, PacketType::Input, PacketType::Control];
    for _ in 0..50_000 {
        let len = (rng.next() % 80) as usize;
        let mut data: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        // bias toward plausible headers sometimes
        if len > 5 && rng.next() & 1 == 0 {
            data[4] = 0;
            data[5] = (rng.next() % 4) as u8;
        }
        let _ = OuterHeader::decode(&data);
        for t in types {
            let _ = Packet::decode(t, &data);
        }
        for sub in 0..=0x18u8 {
            let _ = InputEvent::decode_payload(sub, &data);
            let _ = ControlMessage::decode_payload(sub, &data);
        }
    }
}

#[test]
fn fuzz_mutated_valid_packets() {
    let mut rng = Lcg(99);
    let mut samples = Vec::new();
    for e in all_input_events() {
        let mut b = Vec::new();
        InputPacket { input_seq: 1, flags: 0, event: e }.encode(&mut b).unwrap();
        samples.push((PacketType::Input, b));
    }
    for m in all_controls() {
        let mut b = Vec::new();
        ControlPacket { ctrl_seq: 1, message: m }.encode(&mut b).unwrap();
        samples.push((PacketType::Control, b));
    }
    let mut b = Vec::new();
    video(200).encode(&mut b).unwrap();
    samples.push((PacketType::Video, b));
    for (t, base) in &samples {
        for _ in 0..2000 {
            let mut d = base.clone();
            for _ in 0..(1 + rng.next() % 3) {
                let i = rng.next() as usize % d.len();
                d[i] = rng.next() as u8;
            }
            let _ = Packet::decode(*t, &d);
        }
    }
}

#[test]
fn decoder_bounds_reject_truncated_and_oversized_lengths() {
    // ControlPacket claiming payload_len larger than remaining buffer.
    let mut ctrl = Vec::new();
    ControlPacket { ctrl_seq: 1, message: ControlMessage::RequestIdr }.encode(&mut ctrl).unwrap();
    ctrl[4..6].copy_from_slice(&500u16.to_be_bytes());
    assert!(matches!(ControlPacket::decode(&ctrl), Err(ProtoError::Truncated { .. })));

    // InputPacket claiming payload_len larger than remaining buffer.
    let mut inp = Vec::new();
    InputPacket { input_seq: 1, flags: 0, event: InputEvent::SecureAttention }.encode(&mut inp).unwrap();
    inp[4..6].copy_from_slice(&120u16.to_be_bytes());
    assert!(matches!(InputPacket::decode(&inp), Err(ProtoError::Truncated { .. })));

    // AudioPacket claiming payload_len > MAX_AUDIO_PAYLOAD or > remaining.
    let mut aud = Vec::new();
    AudioPacket { seq_num: 1, capture_ts_us: 2, duration_ms: 10, channels_rate: 0x21, payload: vec![1, 2, 3] }
        .encode(&mut aud)
        .unwrap();
    aud[8..10].copy_from_slice(&((MAX_AUDIO_PAYLOAD + 1) as u16).to_be_bytes());
    assert!(matches!(AudioPacket::decode(&aud), Err(ProtoError::TooLarge { .. })));
    aud[8..10].copy_from_slice(&50u16.to_be_bytes());
    assert!(matches!(AudioPacket::decode(&aud), Err(ProtoError::Truncated { .. })));

    // VideoPacket claiming truncated payload.
    let mut vid = Vec::new();
    video(10).encode(&mut vid).unwrap();
    vid.truncate(vid.len() - 1);
    assert!(matches!(VideoPacket::decode(&vid), Err(ProtoError::Truncated { .. })));
}

#[test]
fn audio_mono_stereo_flags_and_dtx_helpers() {
    let stereo = AudioPacket {
        seq_num: 1,
        capture_ts_us: 10_000,
        duration_ms: 10,
        channels_rate: AUDIO_CHANNELS_RATE_STEREO_48K,
        payload: vec![1, 2, 3, 4],
    };
    assert_eq!(stereo.base_channels_rate(), 0x21);
    assert!(stereo.is_stereo_48k());
    assert!(!stereo.is_mono_48k());
    assert!(!stereo.is_dtx_silence());
    assert!(!stereo.has_fec());
    rt(&stereo, AudioPacket::encode, AudioPacket::decode);

    let mono_fec = AudioPacket {
        seq_num: 2,
        capture_ts_us: 20_000,
        duration_ms: 10,
        channels_rate: AUDIO_CHANNELS_RATE_MONO_48K | AUDIO_FLAG_HAS_FEC,
        payload: vec![0xAA; 60],
    };
    assert_eq!(mono_fec.base_channels_rate(), AUDIO_CHANNELS_RATE_MONO_48K);
    assert!(mono_fec.is_mono_48k());
    assert!(!mono_fec.is_stereo_48k());
    assert!(mono_fec.has_fec());
    assert!(!mono_fec.is_dtx_silence());
    let mut wire = Vec::new();
    mono_fec.encode(&mut wire).unwrap();
    assert_eq!(wire.len(), AUDIO_HEADER_LEN + 60);
    assert_eq!(wire[7], AUDIO_CHANNELS_RATE_MONO_48K | AUDIO_FLAG_HAS_FEC);
    rt(&mono_fec, AudioPacket::encode, AudioPacket::decode);

    // DTX via explicit flag bit 7
    let dtx_flag = AudioPacket {
        seq_num: 3,
        capture_ts_us: 30_000,
        duration_ms: 10,
        channels_rate: AUDIO_CHANNELS_RATE_MONO_48K | AUDIO_FLAG_DTX_SILENCE,
        payload: vec![0; 10],
    };
    assert!(dtx_flag.is_mono_48k());
    assert!(dtx_flag.is_dtx_silence());
    assert!(!dtx_flag.has_fec());

    // DTX via Opus <= 2 byte payload even without flag bit
    for len in [0usize, 1, 2] {
        let dtx_short = AudioPacket {
            seq_num: 4,
            capture_ts_us: 40_000,
            duration_ms: 10,
            channels_rate: AUDIO_CHANNELS_RATE_MONO_48K,
            payload: vec![0xF8; len],
        };
        assert!(dtx_short.is_dtx_silence(), "payload len {len} must count as DTX silence");
    }
    let non_dtx = AudioPacket {
        seq_num: 5,
        capture_ts_us: 50_000,
        duration_ms: 10,
        channels_rate: AUDIO_CHANNELS_RATE_MONO_48K,
        payload: vec![0xF8; 3],
    };
    assert!(!non_dtx.is_dtx_silence());
}

#[test]
fn mic_enums_roundtrip() {
    for (v, e) in [
        (0u8, MicAecMode::SoftwareAec3),
        (1, MicAecMode::HardwareVoiceComm),
        (2, MicAecMode::Off),
    ] {
        assert_eq!(e.as_u8(), v);
        assert_eq!(MicAecMode::from_u8(v), Some(e));
    }
    assert_eq!(MicAecMode::from_u8(3), None);

    for (v, e) in [
        (0u8, MicStateKind::Off),
        (1, MicStateKind::Active),
        (2, MicStateKind::Muted),
        (3, MicStateKind::PausedByOs),
        (4, MicStateKind::Error),
    ] {
        assert_eq!(e.as_u8(), v);
        assert_eq!(MicStateKind::from_u8(v), Some(e));
    }
    assert_eq!(MicStateKind::from_u8(5), None);

    for (v, e) in [
        (0u8, MicInputKind::SpeakerPhone),
        (1, MicInputKind::Headset),
    ] {
        assert_eq!(e.as_u8(), v);
        assert_eq!(MicInputKind::from_u8(v), Some(e));
    }
    assert_eq!(MicInputKind::from_u8(2), None);
}

#[test]
fn mic_control_layout_and_boundaries() {
    assert_eq!(op_code::MIC_CONFIG, 0x16);
    assert_eq!(op_code::MIC_STATE, 0x17);
    assert_eq!(op_code::MIC_TELEMETRY, 0x18);

    // Exact wire layouts
    let mut b = Vec::new();
    ControlMessage::MicConfig(MicConfig {
        enabled: true,
        bitrate_kbps: 0x0102,
        low_delay: true,
        fec: false,
        dtx: true,
        aec_mode: MicAecMode::HardwareVoiceComm.as_u8(),
    })
    .encode_payload(&mut b)
    .unwrap();
    assert_eq!(b, [1, 1, 2, 1, 0, 1, 1]);

    b.clear();
    ControlMessage::MicTelemetry(MicTelemetry {
        loss_permille: 0x0102,
        jitter_ms: 0x0304,
    })
    .encode_payload(&mut b)
    .unwrap();
    assert_eq!(b, [1, 2, 3, 4]);

    // MicState message at exact 128-byte limit roundtrips unchanged
    let exact_128 = MicState {
        state: MicStateKind::Error.as_u8(),
        input_kind: MicInputKind::Headset.as_u8(),
        message: "x".repeat(MIC_STATE_MSG_MAX_LEN),
    };
    rt(
        &ControlPacket {
            ctrl_seq: 9,
            message: ControlMessage::MicState(exact_128),
        },
        ControlPacket::encode,
        ControlPacket::decode,
    );

    // MicState message > 128 bytes is safely truncated on encode at UTF-8 char boundary
    let long_utf8 = format!("{}ế", "a".repeat(MIC_STATE_MSG_MAX_LEN - 1)); // 127 + 3 = 130 bytes
    let mut enc = Vec::new();
    ControlPacket {
        ctrl_seq: 10,
        message: ControlMessage::MicState(MicState {
            state: MicStateKind::Error.as_u8(),
            input_kind: MicInputKind::SpeakerPhone.as_u8(),
            message: long_utf8,
        }),
    }
    .encode(&mut enc)
    .unwrap();
    let (decoded, _) = ControlPacket::decode(&enc).unwrap();
    match decoded.message {
        ControlMessage::MicState(st) => {
            assert!(st.message.len() <= MIC_STATE_MSG_MAX_LEN);
            assert_eq!(st.message, "a".repeat(MIC_STATE_MSG_MAX_LEN - 1));
        }
        other => panic!("unexpected message: {other:?}"),
    }

    // MicState decode rejects > 128 bytes, invalid UTF-8, and short buffers
    let mut over = vec![1u8, 0u8];
    over.resize(2 + MIC_STATE_MSG_MAX_LEN + 1, b'a');
    assert!(matches!(
        ControlMessage::decode_payload(op_code::MIC_STATE, &over),
        Err(ProtoError::TooLarge { .. })
    ));
    assert_eq!(
        ControlMessage::decode_payload(op_code::MIC_STATE, &[1, 0, 0xFF, 0xFE]),
        Err(ProtoError::InvalidUtf8)
    );
    assert!(matches!(
        ControlMessage::decode_payload(op_code::MIC_STATE, &[]),
        Err(ProtoError::Truncated { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_payload(op_code::MIC_STATE, &[1]),
        Err(ProtoError::Truncated { .. })
    ));

    // MicConfig decode rejections: truncated, trailing, invalid bool
    assert!(matches!(
        ControlMessage::decode_payload(op_code::MIC_CONFIG, &[1, 0, 48, 0, 1, 1]),
        Err(ProtoError::Truncated { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_payload(op_code::MIC_CONFIG, &[1, 0, 48, 0, 1, 1, 0, 0]),
        Err(ProtoError::LengthMismatch { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_payload(op_code::MIC_CONFIG, &[2, 0, 48, 0, 1, 1, 0]),
        Err(ProtoError::InvalidValue(_))
    ));
    assert!(matches!(
        ControlMessage::decode_payload(op_code::MIC_CONFIG, &[1, 0, 48, 2, 1, 1, 0]),
        Err(ProtoError::InvalidValue(_))
    ));

    // MicTelemetry decode rejections: truncated, trailing
    assert!(matches!(
        ControlMessage::decode_payload(op_code::MIC_TELEMETRY, &[0, 1, 0]),
        Err(ProtoError::Truncated { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_payload(op_code::MIC_TELEMETRY, &[0, 1, 0, 2, 0]),
        Err(ProtoError::LengthMismatch { .. })
    ));
}
