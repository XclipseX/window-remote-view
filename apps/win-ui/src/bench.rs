//! "Benchmark" page: a scripted ~60-90 s run while a client streams.
//!
//! The GUI is the conductor: it tells the worker (`{"cmd":"bench",...}`) when a phase starts, opens
//! a borderless test-pattern window on the captured display (scrolling text / moving gradient /
//! "game-like" full motion) and, when the worker answers with the finished report, shows a summary
//! table plus decision hints. Nothing here touches saved settings; A/B variants are process-local
//! overrides inside the worker that it reverts on stop / cancel.

use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use serde_json::Value;

use crate::control::{BenchEvent, HostCmd};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pattern {
    /// Idle desktop: no test window.
    None,
    Scroll,
    Gradient,
    Game,
    /// Full-screen flat colours that change every repaint, with a frame-counter band at the top and
    /// bottom: the host checks that every captured frame is a single colour (tear test).
    Tear,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub name: &'static str,
    pub variant: &'static str,
    pub pattern: Pattern,
    pub secs: u32,
    pub amf_input: Option<&'static str>,
    pub game_priority: Option<bool>,
    /// `Some(false)` = A/B with the synchronous AMF submit-then-wait path.
    pub amf_pipeline: Option<bool>,
    /// `Some(n)` = A/B with AMF pipeline depth `n` (1..=4); the baseline uses the host default (2).
    pub amf_depth: Option<u8>,
    /// `Some(true)` = A/B with the GPU completion wait before ReleaseFrame / AMF submit turned ON (it is off by
    /// default since it cost ~3 ms/frame in the 2026-12-06 benchmark; this shows what it costs / fixes).
    pub gpu_sync: Option<bool>,
    /// `Some(0)` = A/B with the encoder's gradual intra refresh off (the baseline has it on): shows its bitrate cost.
    pub intra_refresh: Option<u32>,
    /// `Some(false)` = A/B with legacy AMF polling on the video thread (`gradient/G`).
    pub amf_drain: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opts {
    /// Add the "game-like" full-motion phase.
    pub game: bool,
    /// A/B: repeat the gradient phase with the AMF BGRA input path (OPT-01).
    pub ab_amf: bool,
    /// A/B: repeat the gradient phase with `game_priority` off.
    pub ab_prio: bool,
    /// A/B: repeat the gradient phase with the synchronous AMF submit path (pipelining off).
    pub ab_pipe: bool,
    /// A/B: repeat the gradient (and, with the game phase, the game) phase with AMF pipeline depth 3.
    pub ab_depth: bool,
    /// Tear test: flat alternating colours, the host counts non-uniform (torn) captured frames; a second
    /// phase repeats it with the GPU sync turned ON (it is off by default) to show what it costs / fixes (+20 s).
    pub tear: bool,
    /// A/B: repeat the gradient phase with intra refresh off (bitrate / frame-time cost of the self-healing refresh).
    pub ab_refresh: bool,
    /// A/B: repeat the gradient phase with legacy AMF polling (dedicated drain thread off, `gradient/G`).
    pub ab_drain: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self { game: true, ab_amf: true, ab_prio: false, ab_pipe: true, ab_depth: true, tear: true, ab_refresh: true, ab_drain: true }
    }
}

/// The phase script. Variant `A` is always the baseline (the user's settings); A/B phases reuse the
/// name of the baseline phase they are compared against.
pub fn plan(o: Opts) -> Vec<Step> {
    let mut v = vec![
        Step { name: "static", variant: "A", pattern: Pattern::None, secs: 10, amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh: None, amf_drain: None },
        Step { name: "scroll", variant: "A", pattern: Pattern::Scroll, secs: 20, amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh: None, amf_drain: None },
        Step { name: "gradient", variant: "A", pattern: Pattern::Gradient, secs: 20, amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh: None, amf_drain: None },
    ];
    if o.game {
        v.push(Step { name: "game", variant: "A", pattern: Pattern::Game, secs: 15, amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh: None, amf_drain: None });
    }
    if o.ab_amf {
        v.push(Step { name: "gradient", variant: "B", pattern: Pattern::Gradient, secs: 15, amf_input: Some("bgra"), game_priority: None, amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh: None, amf_drain: None });
    }
    if o.ab_prio {
        v.push(Step { name: "gradient", variant: "C", pattern: Pattern::Gradient, secs: 15, amf_input: None, game_priority: Some(false), amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh: None, amf_drain: None });
    }
    if o.ab_pipe {
        v.push(Step { name: "gradient", variant: "D", pattern: Pattern::Gradient, secs: 15, amf_input: None, game_priority: None, amf_pipeline: Some(false), amf_depth: None, gpu_sync: None, intra_refresh: None, amf_drain: None });
    }
    if o.ab_depth {
        v.push(Step { name: "gradient", variant: "E", pattern: Pattern::Gradient, secs: 15, amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: Some(3), gpu_sync: None, intra_refresh: None, amf_drain: None });
        if o.game {
            v.push(Step { name: "game", variant: "E", pattern: Pattern::Game, secs: 15, amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: Some(3), gpu_sync: None, intra_refresh: None, amf_drain: None });
        }
    }
    if o.ab_refresh {
        v.push(Step { name: "gradient", variant: "F", pattern: Pattern::Gradient, secs: 15, amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh: Some(0), amf_drain: None });
    }
    if o.ab_drain {
        v.push(Step { name: "gradient", variant: "G", pattern: Pattern::Gradient, secs: 15, amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh: None, amf_drain: Some(false) });
    }
    if o.tear {
        v.push(Step { name: "tear", variant: "A", pattern: Pattern::Tear, secs: 10, amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh: None, amf_drain: None });
        v.push(Step { name: "tear", variant: "B", pattern: Pattern::Tear, secs: 10, amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: None, gpu_sync: Some(true), intra_refresh: None, amf_drain: None });
    }
    v
}

pub fn total_secs(steps: &[Step]) -> u32 {
    steps.iter().map(|s| s.secs).sum()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// `start` sent, waiting for the worker's `started` event.
    WaitStart,
    Running,
    /// `stop` sent, waiting for the report.
    Finalizing,
}

struct Run {
    steps: Vec<Step>,
    idx: usize,
    stage: Stage,
    stage_since: Instant,
    step_started: Instant,
    rect: Option<[i32; 4]>,
    /// Streaming was lost since this instant.
    lost_since: Option<Instant>,
}

pub struct BenchResult {
    pub id: String,
    pub md_path: Option<String>,
    pub json_path: Option<String>,
    pub report: Value,
}

type EncLimitsResult = std::sync::Arc<std::sync::Mutex<Option<Result<(String, String), String>>>>;

/// "Giới hạn encoder laptop": AMF throughput test on a worker thread (no network, no capture).
#[derive(Default)]
pub struct EncLimits {
    pub running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub progress: std::sync::Arc<std::sync::Mutex<String>>,
    /// (markdown, saved path) once finished; or an error text.
    pub result: EncLimitsResult,
}

impl EncLimits {
    pub fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn start(&self) {
        use std::sync::atomic::Ordering;
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancel.store(false, Ordering::SeqCst);
        *self.result.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let (running, cancel, progress, result) = (self.running.clone(), self.cancel.clone(), self.progress.clone(), self.result.clone());
        std::thread::Builder::new()
            .name("rv-enc-limits".into())
            .spawn(move || {
                let p = progress.clone();
                let r = rv_host_win::encode_limits::run(
                    &move |s| *p.lock().unwrap_or_else(|e| e.into_inner()) = s.to_string(),
                    &cancel,
                );
                let out = r.map(|rep| {
                    let dir = rv_host_win::bench::bench_dir();
                    let _ = std::fs::create_dir_all(&dir);
                    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                    let md = dir.join(format!("bench-encoder-limits-{stamp}.md"));
                    let _ = std::fs::write(dir.join(format!("bench-encoder-limits-{stamp}.json")), serde_json::to_vec_pretty(&rep.json).unwrap_or_default());
                    let _ = std::fs::write(&md, rep.md.as_bytes());
                    (rep.md, md.display().to_string())
                });
                *result.lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
                running.store(false, Ordering::SeqCst);
            })
            .ok();
    }
}

#[derive(Default)]
pub struct BenchUi {
    pub enc: EncLimits,
    pub opts: Opts,
    run: Option<Run>,
    pub result: Option<BenchResult>,
    /// (ok, text) shown under the buttons.
    pub note: Option<(bool, String)>,
    frame: u64,
    /// `start` got no `started` event (or the worker said `unknown cmd bench`): `Some(true)` = the
    /// worker certainly does not know `bench` (old build), `Some(false)` = just no reply.
    start_failure: Option<bool>,
    /// Waiting for the service to update itself; the run restarts by itself afterwards.
    pub waiting_update: Option<Instant>,
    /// The automatic retry after a service update was already used.
    pub retried: bool,
}

const START_TIMEOUT: Duration = Duration::from_secs(3);
const FINAL_TIMEOUT: Duration = Duration::from_secs(25);
const STREAM_LOST_GRACE: Duration = Duration::from_secs(4);

impl BenchUi {
    pub fn running(&self) -> bool {
        self.run.is_some()
    }

    pub fn current(&self) -> Option<(usize, &Step, usize, Duration)> {
        let r = self.run.as_ref()?;
        let st = r.steps.get(r.idx)?;
        (r.stage == Stage::Running).then(|| (r.idx, st, r.steps.len(), r.step_started.elapsed()))
    }

    pub fn stage_text(&self) -> String {
        match self.run.as_ref().map(|r| r.stage) {
            None => String::new(),
            Some(Stage::WaitStart) => "Đang khởi động bộ đo trên host...".into(),
            Some(Stage::Finalizing) => "Đang thu số liệu từ Android và ghi báo cáo...".into(),
            Some(Stage::Running) => match self.current() {
                Some((i, s, n, el)) => format!("Pha {}/{}: {} [{}] - {}/{} s", i + 1, n, s.name, s.variant, el.as_secs().min(u64::from(s.secs)), s.secs),
                None => String::new(),
            },
        }
    }

    pub fn progress(&self) -> f32 {
        let Some(r) = self.run.as_ref() else { return 0.0 };
        let total = total_secs(&r.steps).max(1) as f32;
        let done: u32 = r.steps.iter().take(r.idx).map(|s| s.secs).sum();
        let cur = if r.stage == Stage::Running { r.step_started.elapsed().as_secs_f32().min(r.steps.get(r.idx).map_or(0.0, |s| s.secs as f32)) } else { 0.0 };
        match r.stage {
            Stage::WaitStart => 0.0,
            Stage::Running => ((done as f32 + cur) / total).clamp(0.0, 1.0),
            Stage::Finalizing => 1.0,
        }
    }

    /// Begins a run; returns the commands to send. `streaming` = a client is streaming right now.
    pub fn start(&mut self, streaming: bool, now: Instant) -> Vec<HostCmd> {
        if self.run.is_some() {
            return Vec::new();
        }
        if !streaming {
            self.note = Some((false, "Chưa có thiết bị nào đang nhận hình. Hãy kết nối Android (USB và/hoặc Wi-Fi) rồi bấm lại.".into()));
            return Vec::new();
        }
        self.note = None;
        self.result = None;
        self.start_failure = None;
        self.run = Some(Run {
            steps: plan(self.opts),
            idx: 0,
            stage: Stage::WaitStart,
            stage_since: now,
            step_started: now,
            rect: None,
            lost_since: None,
        });
        vec![HostCmd::bench("start")]
    }

    /// The worker answered `unknown cmd bench`: it is an older build. Only meaningful while waiting
    /// for `started`.
    pub fn on_unknown_cmd(&mut self) {
        if self.run.as_ref().is_some_and(|r| r.stage == Stage::WaitStart) {
            self.run = None;
            self.start_failure = Some(true);
        }
    }

    /// Takes the "could not start" flag set by a timeout / unknown cmd (see `start_failure`).
    pub fn take_start_failure(&mut self) -> Option<bool> {
        self.start_failure.take()
    }

    pub fn cancel(&mut self, why: &str) -> Vec<HostCmd> {
        if self.run.take().is_none() {
            return Vec::new();
        }
        self.note = Some((false, format!("Đã huỷ benchmark: {why}. Cài đặt của bạn không bị đổi.")));
        vec![HostCmd::bench("cancel")]
    }

    fn phase_cmd(s: &Step) -> HostCmd {
        HostCmd::Bench {
            action: "phase",
            name: Some(s.name.to_string()),
            variant: Some(s.variant.to_string()),
            amf_input: s.amf_input,
            game_priority: s.game_priority,
            amf_pipeline: s.amf_pipeline,
            amf_depth: s.amf_depth,
            gpu_sync: s.gpu_sync,
            intra_refresh_frames: s.intra_refresh,
            amf_drain: s.amf_drain,
        }
    }

    /// Worker event. Returns commands to send (the first phase after `started`).
    pub fn on_event(&mut self, ev: &BenchEvent, now: Instant) -> Vec<HostCmd> {
        match ev.state.as_str() {
            "started" => {
                if let Some(r) = self.run.as_mut() {
                    if r.stage == Stage::WaitStart {
                        r.rect = ev.rect;
                        r.stage = Stage::Running;
                        r.idx = 0;
                        r.stage_since = now;
                        r.step_started = now;
                        return vec![Self::phase_cmd(&r.steps[0])];
                    }
                }
            }
            "done" => {
                self.run = None;
                if let Some(rep) = ev.report.clone() {
                    self.result = Some(BenchResult {
                        id: ev.id.clone().unwrap_or_default(),
                        md_path: ev.md_path.clone(),
                        json_path: ev.json_path.clone(),
                        report: rep,
                    });
                    self.note = Some((true, "Benchmark xong. Báo cáo đã lưu và sẽ nằm trong gói \"Xuất log\".".into()));
                } else {
                    self.note = Some((false, "Host báo xong nhưng không kèm báo cáo.".into()));
                }
            }
            "cancelled" => {
                self.run = None;
            }
            "error" => {
                self.run = None;
                self.note = Some((false, format!("Lỗi benchmark: {}", ev.message.clone().unwrap_or_default())));
            }
            _ => {}
        }
        Vec::new()
    }

    /// Called every frame while the app runs; advances the script. `streaming` = stream is alive.
    pub fn tick(&mut self, streaming: bool, now: Instant) -> Vec<HostCmd> {
        let Some(r) = self.run.as_mut() else { return Vec::new() };
        match r.stage {
            Stage::WaitStart => {
                if now.duration_since(r.stage_since) > START_TIMEOUT {
                    self.run = None;
                    self.start_failure = Some(false);
                    return vec![HostCmd::bench("cancel")];
                }
            }
            Stage::Running => {
                if streaming {
                    r.lost_since = None;
                } else if now.duration_since(*r.lost_since.get_or_insert(now)) > STREAM_LOST_GRACE {
                    return self.cancel("luồng hình bị ngắt giữa chừng");
                }
                let Some(step) = r.steps.get(r.idx) else { return Vec::new() };
                if now.duration_since(r.step_started) >= Duration::from_secs(u64::from(step.secs)) {
                    r.idx += 1;
                    r.step_started = now;
                    if let Some(next) = r.steps.get(r.idx) {
                        return vec![Self::phase_cmd(next)];
                    }
                    r.stage = Stage::Finalizing;
                    r.stage_since = now;
                    return vec![HostCmd::bench("stop")];
                }
            }
            Stage::Finalizing => {
                if now.duration_since(r.stage_since) > FINAL_TIMEOUT {
                    self.run = None;
                    self.note = Some((false, "Quá thời gian chờ báo cáo từ host.".into()));
                }
            }
        }
        Vec::new()
    }

    /// Draws the test-pattern window for the current phase. Returns `true` when the user closed it
    /// (the run should then be cancelled).
    pub fn pattern_window(&mut self, ctx: &egui::Context) -> bool {
        let Some(r) = self.run.as_ref() else { return false };
        let pattern = if r.stage == Stage::Running { r.steps.get(r.idx).map_or(Pattern::None, |s| s.pattern) } else { Pattern::None };
        if pattern == Pattern::None {
            return false;
        }
        let ppp = ctx.pixels_per_point().max(0.5);
        let (pos, size) = match r.rect {
            Some([l, t, rr, b]) if rr > l && b > t => (egui::pos2(l as f32 / ppp, t as f32 / ppp), egui::vec2((rr - l) as f32 / ppp, (b - t) as f32 / ppp)),
            _ => (egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0)),
        };
        self.frame += 1;
        let frame = self.frame;
        let t = r.step_started.elapsed().as_secs_f64();
        let builder = egui::ViewportBuilder::default()
            .with_title("RemoteView - mẫu thử benchmark (đừng đóng)")
            .with_decorations(false)
            .with_always_on_top()
            .with_position(pos)
            .with_inner_size(size);
        ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("rv_bench_pattern"), builder, |ctx, _class| {
            egui::CentralPanel::default().frame(egui::Frame::new().fill(Color32::BLACK)).show(ctx, |ui| {
                let rect = ui.max_rect();
                draw_pattern(ui.painter(), rect, pattern, t, frame);
            });
            ctx.request_repaint();
            ctx.input(|i| i.viewport().close_requested())
        })
    }
}

fn hsv(h: f32, s: f32, v: f32) -> Color32 {
    let h = h.rem_euclid(1.0) * 6.0;
    let (i, f) = (h.floor() as i32, h - h.floor());
    let (p, q, t) = (v * (1.0 - s), v * (1.0 - s * f), v * (1.0 - s * (1.0 - f)));
    let (r, g, b) = match i {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    Color32::from_rgb((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8)
}

fn draw_pattern(p: &egui::Painter, rect: egui::Rect, pattern: Pattern, t: f64, frame: u64) {
    match pattern {
        Pattern::None => {}
        Pattern::Scroll => {
            p.rect_filled(rect, egui::CornerRadius::ZERO, Color32::from_rgb(18, 18, 24));
            let line_h = 26.0f32;
            let speed = 520.0f32; // px/s
            let off = (t as f32 * speed) % line_h;
            let rows = (rect.height() / line_h) as i32 + 2;
            let base = (t as f32 * speed / line_h) as i64;
            for i in 0..rows {
                let n = base + i64::from(i);
                let y = rect.top() + i as f32 * line_h - off;
                let txt = format!("{n:06}  The quick brown fox jumps over the lazy dog 0123456789 - RemoteView scroll test {}", n.wrapping_mul(2_654_435_761) % 100_000);
                let c = if n % 2 == 0 { Color32::from_rgb(220, 225, 235) } else { Color32::from_rgb(140, 190, 255) };
                p.text(egui::pos2(rect.left() + 12.0, y), egui::Align2::LEFT_TOP, txt, egui::FontId::monospace(18.0), c);
            }
        }
        Pattern::Gradient => {
            let stripes = 96usize;
            let w = rect.width() / stripes as f32;
            let mut mesh = egui::Mesh::default();
            for i in 0..stripes {
                let x0 = rect.left() + i as f32 * w;
                let h0 = (i as f32 / stripes as f32 + t as f32 * 0.35).rem_euclid(1.0);
                let top = hsv(h0, 0.85, 1.0);
                let bot = hsv(h0 + 0.5, 0.9, 0.35);
                let base = mesh.vertices.len() as u32;
                mesh.colored_vertex(egui::pos2(x0, rect.top()), top);
                mesh.colored_vertex(egui::pos2(x0 + w + 1.0, rect.top()), top);
                mesh.colored_vertex(egui::pos2(x0 + w + 1.0, rect.bottom()), bot);
                mesh.colored_vertex(egui::pos2(x0, rect.bottom()), bot);
                mesh.add_triangle(base, base + 1, base + 2);
                mesh.add_triangle(base, base + 2, base + 3);
            }
            p.add(egui::Shape::mesh(mesh));
            // A bouncing bar so the motion is visible on a flat gradient too.
            let bx = rect.left() + ((t as f32 * 0.6).rem_euclid(2.0) - 1.0).abs() * (rect.width() - 80.0);
            p.rect_filled(egui::Rect::from_min_size(egui::pos2(bx, rect.top()), egui::vec2(80.0, rect.height())), egui::CornerRadius::ZERO, Color32::from_white_alpha(70));
        }
        Pattern::Tear => {
            // One flat colour per repaint (6 clearly different hues). A frame that mixes two colours
            // was captured/converted while the surface changed = a tear. The counter text sits in the
            // middle third of the top / bottom band, away from the host's sample columns.
            const PALETTE: [(u8, u8, u8); 6] = [(235, 30, 30), (30, 220, 40), (40, 60, 240), (240, 230, 30), (30, 220, 230), (230, 40, 220)];
            let (r, g, b) = PALETTE[(frame % PALETTE.len() as u64) as usize];
            let fill = Color32::from_rgb(r, g, b);
            p.rect_filled(rect, egui::CornerRadius::ZERO, fill);
            let txt = format!("TEAR TEST  frame {frame}");
            let font = egui::FontId::monospace(22.0);
            p.text(egui::pos2(rect.center().x, rect.top() + 4.0), egui::Align2::CENTER_TOP, &txt, font.clone(), Color32::BLACK);
            p.text(egui::pos2(rect.center().x, rect.bottom() - 4.0), egui::Align2::CENTER_BOTTOM, &txt, font, Color32::BLACK);
        }
        Pattern::Game => {
            p.rect_filled(rect, egui::CornerRadius::ZERO, hsv(t as f32 * 0.2, 0.5, 0.3));
            let mut s = frame.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut rnd = || {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (s >> 11) as f32 / (1u64 << 53) as f32
            };
            for _ in 0..500 {
                let (x, y) = (rect.left() + rnd() * rect.width(), rect.top() + rnd() * rect.height());
                let (w, h) = (8.0 + rnd() * 140.0, 8.0 + rnd() * 90.0);
                p.rect_filled(egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, h)), egui::CornerRadius::ZERO, hsv(rnd(), 0.8, 0.4 + rnd() * 0.6));
            }
            let c = rect.center() + egui::vec2((t as f32 * 3.0).cos() * rect.width() * 0.3, (t as f32 * 2.0).sin() * rect.height() * 0.3);
            p.circle_filled(c, rect.height() * 0.15, Color32::WHITE);
        }
    }
}

// ------------------------------------------------------------------ result table (pure)

fn n(v: &Value, path: &[&str]) -> Option<f64> {
    let mut c = v;
    for k in path {
        c = c.get(*k)?;
    }
    c.as_f64()
}

fn fmt(x: Option<f64>) -> String {
    x.map_or("-".into(), |x| if x.abs() >= 100.0 { format!("{x:.0}") } else { format!("{x:.1}") })
}

/// (header, rows) for the host table of the report.
pub fn host_table(report: &Value) -> (Vec<&'static str>, Vec<Vec<String>>) {
    let header = vec!["Phase", "FPS tb / 1% low", "Encode p50 / p95 / p99 (ms)", "Capture / convert p95 (ms)", "VP / 3D / Copy của RV (%)", "CPU RV / máy (%)", "kbps", "IDR KB max", "Rớt %"];
    let mut rows = Vec::new();
    for p in report.get("phases").and_then(Value::as_array).into_iter().flatten() {
        let name = format!("{}/{}", p.get("name").and_then(Value::as_str).unwrap_or("?"), p.get("variant").and_then(Value::as_str).unwrap_or("A"));
        let own = |t: &str| fmt(n(p, &["system", "gpu_engine_own", t, "mean"]));
        let vp = fmt(rv_host_win::bench::gpu_mean(p, "gpu_engine_own", rv_host_win::bench::ENG_VIDEO_PROC));
        rows.push(vec![
            name,
            format!("{} / {}", fmt(n(p, &["send", "fps_avg"])), fmt(n(p, &["send", "fps_low1"]))),
            format!("{} / {} / {}", fmt(n(p, &["encode", "encode_ms", "p50"])), fmt(n(p, &["encode", "encode_ms", "p95"])), fmt(n(p, &["encode", "encode_ms", "p99"]))),
            format!("{} / {}", fmt(n(p, &["capture", "capture_ms", "p95"])), fmt(n(p, &["capture", "convert_ms", "p95"]))),
            format!("{} / {} / {}", vp, own("3D"), own("Copy")),
            format!("{} / {}", fmt(n(p, &["system", "cpu_process_pct", "mean"])), fmt(n(p, &["system", "cpu_system_pct", "mean"]))),
            fmt(n(p, &["encode", "bitrate_kbps"])),
            fmt(n(p, &["encode", "idr_kb", "max"])),
            fmt(n(p, &["send", "drop_pct"])),
        ]);
    }
    (header, rows)
}

/// (header, rows) for the Android phases (empty when the client sent nothing).
pub fn android_table(report: &Value) -> (Vec<&'static str>, Vec<Vec<String>>) {
    let header = vec!["Pha", "Decode p50 / p95 / p99 (ms)", "Present p95 (ms)", "Bỏ khung", "Hz", "Thermal", "Pin mW", "CPU app %"];
    let mut rows = Vec::new();
    for p in report.get("android").and_then(|a| a.get("phases")).and_then(Value::as_array).into_iter().flatten() {
        rows.push(vec![
            rv_host_win::bench::android_phase_label(report, p),
            format!("{} / {} / {}", fmt(n(p, &["decode_ms", "p50"])), fmt(n(p, &["decode_ms", "p95"])), fmt(n(p, &["decode_ms", "p99"]))),
            fmt(n(p, &["present_ms", "p95"])),
            fmt(n(p, &["dropped"])),
            fmt(n(p, &["display_hz"])),
            fmt(n(p, &["thermal", "status"])),
            fmt(n(p, &["battery", "power_mw_mean"])),
            fmt(n(p, &["app_cpu_pct"])),
        ]);
    }
    (header, rows)
}

fn table_ui(ui: &mut egui::Ui, id: &str, header: &[&str], rows: &[Vec<String>]) {
    egui::ScrollArea::horizontal().id_salt(id).show(ui, |ui| {
        egui::Grid::new(id).striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
            for h in header {
                ui.label(RichText::new(*h).strong().size(12.0));
            }
            ui.end_row();
            for r in rows {
                for (i, c) in r.iter().enumerate() {
                    if i == 0 {
                        ui.label(RichText::new(c).strong().monospace().size(12.5));
                    } else {
                        ui.label(RichText::new(c).monospace().size(12.5));
                    }
                }
                ui.end_row();
            }
        });
    });
}

/// Summary of a finished run: tables + decision hints (pass / warn).
pub fn show_result(ui: &mut egui::Ui, res: &BenchResult) {
    let (h, rows) = host_table(&res.report);
    ui.label(RichText::new("Host theo phase").strong());
    table_ui(ui, "bench_host", &h, &rows);
    let (ah, arows) = android_table(&res.report);
    ui.add_space(8.0);
    if arows.is_empty() {
        ui.weak("Android: không nhận được số liệu (APK cũ hoặc chưa gửi kịp).");
    } else {
        ui.label(RichText::new("Android theo phase").strong());
        table_ui(ui, "bench_android", &ah, &arows);
    }
    ui.add_space(8.0);
    ui.label(RichText::new("Gợi ý cho các quyết định đang mở").strong());
    for x in res.report.get("hints").and_then(Value::as_array).into_iter().flatten() {
        let (tag, c) = match x.get("level").and_then(Value::as_str) {
            Some("warn") => ("CẢNH BÁO", Color32::from_rgb(230, 160, 40)),
            Some("ok") => ("OK", Color32::from_rgb(60, 170, 90)),
            _ => ("INFO", Color32::from_rgb(120, 150, 210)),
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(tag).strong().color(c));
            ui.label(RichText::new(format!("[{}]", x.get("item").and_then(Value::as_str).unwrap_or("-"))).monospace());
            ui.label(x.get("text").and_then(Value::as_str).unwrap_or(""));
        });
    }
}

/// Writes (overwrites) the report files into the GUI user's bench folder so they always exist where
/// the "Xuất log" zip looks, even when the worker ran as SYSTEM with another profile.
pub fn persist(res: &BenchResult) -> Option<std::path::PathBuf> {
    let dir = rv_host_win::bench::bench_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let id = if res.id.is_empty() { "unknown".to_string() } else { res.id.clone() };
    let md = dir.join(format!("bench-{id}.md"));
    std::fs::write(dir.join(format!("bench-{id}.json")), serde_json::to_vec_pretty(&res.report).ok()?).ok()?;
    std::fs::write(&md, rv_host_win::bench::to_markdown(&res.report)).ok()?;
    Some(md)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plan_default_is_about_80s_and_baseline_first() {
        let p = plan(Opts::default());
        assert_eq!(p[0].name, "static");
        assert_eq!(p[0].pattern, Pattern::None);
        assert!(p.iter().all(|s| s.variant == "A" || p.iter().any(|a| a.name == s.name && a.variant == "A")));
        assert_eq!(total_secs(&p), 175);
        let b = p.iter().find(|s| s.variant == "B").unwrap();
        assert_eq!((b.name, b.amf_input), ("gradient", Some("bgra")));
        let g = p.iter().find(|s| s.variant == "G").unwrap();
        assert_eq!((g.name, g.amf_drain), ("gradient", Some(false)));
        let minimal = plan(Opts { game: false, ab_amf: false, ab_prio: false, ab_pipe: false, ab_depth: false, tear: false, ab_refresh: false, ab_drain: false });
        assert_eq!(total_secs(&minimal), 50);
        assert_eq!(total_secs(&plan(Opts { tear: true, ..Opts { game: false, ab_amf: false, ab_prio: false, ab_pipe: false, ab_depth: false, tear: false, ab_refresh: false, ab_drain: false } })), 70);
        let full = plan(Opts { game: true, ab_amf: true, ab_prio: true, ab_pipe: true, ab_depth: true, tear: true, ab_refresh: true, ab_drain: true });
        assert_eq!(total_secs(&full), 190);
        let tear: Vec<_> = full.iter().filter(|s| s.name == "tear").collect();
        assert_eq!(tear.len(), 2);
        assert_eq!((tear[0].gpu_sync, tear[1].gpu_sync), (None, Some(true)));
        assert_eq!(full.iter().find(|s| s.variant == "C").unwrap().game_priority, Some(false));
        assert_eq!(full.iter().find(|s| s.variant == "D").unwrap().amf_pipeline, Some(false));
        let e: Vec<_> = full.iter().filter(|s| s.variant == "E").collect();
        assert_eq!(e.len(), 2);
        assert!(e.iter().all(|s| s.amf_depth == Some(3)));
    }

    #[test]
    fn run_state_machine() {
        let t0 = Instant::now();
        let mut b = BenchUi::default();
        assert!(b.start(false, t0).is_empty());
        assert!(b.note.as_ref().is_some_and(|(ok, _)| !ok));
        let cmds = b.start(true, t0);
        assert_eq!(cmds, vec![HostCmd::bench("start")]);
        assert!(b.running());
        // worker acknowledges -> first phase
        let ev = BenchEvent { state: "started".into(), rect: Some([0, 0, 100, 100]), ..Default::default() };
        let c = b.on_event(&ev, t0);
        assert!(matches!(&c[0], HostCmd::Bench { action: "phase", name: Some(n), .. } if n == "static"));
        // not due yet
        assert!(b.tick(true, t0 + Duration::from_secs(5)).is_empty());
        // static (10 s) elapsed -> next phase
        let c = b.tick(true, t0 + Duration::from_secs(10));
        assert!(matches!(&c[0], HostCmd::Bench { name: Some(n), .. } if n == "scroll"));
        // jump through all phases to the end
        let mut t = t0 + Duration::from_secs(10);
        let mut last = Vec::new();
        for _ in 0..15 {
            t += Duration::from_secs(25);
            let c = b.tick(true, t);
            if !c.is_empty() {
                last = c;
            }
            if b.stage_text().contains("thu số liệu") {
                break;
            }
        }
        assert_eq!(last, vec![HostCmd::bench("stop")]);
        // report arrives
        let done = BenchEvent { state: "done".into(), id: Some("x".into()), report: Some(json!({"phases": []})), ..Default::default() };
        assert!(b.on_event(&done, t).is_empty());
        assert!(!b.running() && b.result.is_some());
    }

    #[test]
    fn cancels_on_lost_stream_and_missing_ack() {
        let t0 = Instant::now();
        let mut b = BenchUi::default();
        b.start(true, t0);
        let c = b.tick(true, t0 + Duration::from_secs(7)); // no `started` event
        assert_eq!(c, vec![HostCmd::bench("cancel")]);
        assert!(!b.running());
        b.start(true, t0);
        b.on_event(&BenchEvent { state: "started".into(), ..Default::default() }, t0);
        assert!(b.tick(false, t0 + Duration::from_secs(1)).is_empty()); // grace
        assert_eq!(b.tick(false, t0 + Duration::from_secs(6)), vec![HostCmd::bench("cancel")]);
        assert!(b.cancel("x").is_empty()); // idempotent
    }

    #[test]
    fn tables_render_report() {
        let rep = json!({"phases":[{"name":"scroll","variant":"A","send":{"fps_avg":59.9,"fps_low1":50.0},
            "encode":{"encode_ms":{"p50":2.0,"p95":3.0,"p99":4.0},"bitrate_kbps":30000.0},
            "system":{"gpu_engine_own":{"VideoProcessing":{"mean":12.0}}}}],
            "android":{"phases":[{"idx":1,"decode_ms":{"p50":2.0,"p95":3.0,"p99":5.0}}]}});
        let (h, rows) = host_table(&rep);
        assert_eq!(rows[0].len(), h.len());
        assert_eq!(rows[0][0], "scroll/A");
        assert!(rows[0][1].starts_with("59.9"));
        assert!(rows[0][4].starts_with("12.0"));
        let (ah, ar) = android_table(&rep);
        assert_eq!(ar[0].len(), ah.len());
        assert_eq!(ar[0][1], "2.0 / 3.0 / 5.0");
    }
}
