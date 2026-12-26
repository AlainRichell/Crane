//! Frame-time diagnostics for the real window. The headless benches only measure
//! CPU paint; these counters record the actual UI time, eframe's total frame CPU
//! time and the wall gap between frames, one summary line per second, in
//! `%APPDATA%\GestorDB\perf.log` (truncated on every start).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

type ScopeMap = HashMap<String, (f64, u32)>;

/// Extra text the runtime sets once per second (present breakdown); appended
/// to the next `t=` line of perf.log.
pub fn set_extra(text: String) {
    if let Ok(mut slot) = extra_slot().lock() {
        *slot = text;
    }
}

fn extra_slot() -> &'static Mutex<String> {
    static EXTRA: OnceLock<Mutex<String>> = OnceLock::new();
    EXTRA.get_or_init(|| Mutex::new(String::new()))
}

fn scope_stats() -> &'static Mutex<ScopeMap> {
    static STATS: OnceLock<Mutex<ScopeMap>> = OnceLock::new();
    STATS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Install the tracing subscriber that turns eframe/egui `profiling::scope!`
/// markers into per-scope timings reported in perf.log.
pub fn install_profiling() {
    let _ = tracing::subscriber::set_global_default(ScopeSubscriber {
        next_id: AtomicU64::new(1),
        spans: Mutex::new(HashMap::new()),
    });
}

struct ScopeSubscriber {
    next_id: AtomicU64,
    spans: Mutex<HashMap<u64, (String, Instant)>>,
}

struct FieldVisitor {
    message: String,
}

impl Visit for FieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        }
    }
}

impl Subscriber for ScopeSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let mut visitor = FieldVisitor {
            message: String::new(),
        };
        attrs.record(&mut visitor);
        let meta = attrs.metadata().name();
        let label = if visitor.message.is_empty() {
            meta.to_owned()
        } else {
            visitor
                .message
                .rsplit("::")
                .next()
                .unwrap_or(meta)
                .to_owned()
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.spans
            .lock()
            .unwrap()
            .insert(id, (label, Instant::now()));
        Id::from_u64(id)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, _event: &Event<'_>) {}

    fn enter(&self, span: &Id) {
        if let Some(entry) = self.spans.lock().unwrap().get_mut(&span.into_u64()) {
            entry.1 = Instant::now();
        }
    }

    fn exit(&self, span: &Id) {
        let removed = self.spans.lock().unwrap().remove(&span.into_u64());
        if let Some((label, start)) = removed {
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            let mut stats = scope_stats().lock().unwrap();
            let entry = stats.entry(label).or_insert((0.0, 0));
            entry.0 += ms;
            entry.1 += 1;
        }
    }
}

/// Per-frame totals of every profiling scope seen since the last call.
fn drain_scopes_per_frame(frames: f64) -> String {
    let mut items: Vec<(String, f64)> = match scope_stats().lock() {
        Ok(mut stats) => stats
            .drain()
            .map(|(name, (ms, _count))| (name, ms / frames))
            .collect(),
        Err(_) => return String::new(),
    };
    items.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    items.truncate(12);
    items
        .iter()
        .map(|(name, ms)| format!("{name}={ms:.2}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub struct PerfLog {
    file: Option<File>,
    window_start: Instant,
    last_frame: Option<Instant>,
    frames: u32,
    ui_ms_sum: f64,
    cpu_ms_sum: f64,
    cpu_ms_max: f64,
    gap_ms_sum: f64,
    gap_ms_max: f64,
    gaps: u32,
    events: u32,
    last_cpu_ms: f32,
}

impl PerfLog {
    fn empty() -> Self {
        Self {
            file: None,
            window_start: Instant::now(),
            last_frame: None,
            frames: 0,
            ui_ms_sum: 0.0,
            cpu_ms_sum: 0.0,
            cpu_ms_max: 0.0,
            gap_ms_sum: 0.0,
            gap_ms_max: 0.0,
            gaps: 0,
            events: 0,
            last_cpu_ms: 0.0,
        }
    }

    #[cfg(test)]
    pub fn disabled() -> Self {
        Self::empty()
    }

    pub fn start(header: &str) -> Self {
        let mut log = Self::empty();
        let dir = log_dir();
        if fs::create_dir_all(&dir).is_ok() {
            if let Ok(mut file) = File::create(dir.join("perf.log")) {
                let _ = writeln!(file, "{header}");
                let _ = file.flush();
                log.file = Some(file);
            }
        }
        log
    }

    pub fn last_cpu_ms(&self) -> f32 {
        self.last_cpu_ms
    }

    pub fn frame_time(
        &mut self,
        ui_ms: f32,
        cpu_ms: Option<f32>,
        events: usize,
        width: f32,
        height: f32,
        pixels_per_point: f32,
    ) {
        let now = Instant::now();
        let Some(file) = self.file.as_mut() else {
            return;
        };
        self.frames += 1;
        self.ui_ms_sum += ui_ms as f64;
        if let Some(cpu) = cpu_ms {
            self.last_cpu_ms = cpu;
            self.cpu_ms_sum += cpu as f64;
            self.cpu_ms_max = self.cpu_ms_max.max(cpu as f64);
        }
        if let Some(prev) = self.last_frame {
            let gap = now.duration_since(prev).as_secs_f64() * 1000.0;
            self.gap_ms_sum += gap;
            self.gap_ms_max = self.gap_ms_max.max(gap);
            self.gaps += 1;
        }
        self.last_frame = Some(now);
        self.events += events as u32;

        let elapsed = self.window_start.elapsed().as_secs_f64();
        if elapsed >= 1.0 {
            let n = self.frames.max(1) as f64;
            let _ = writeln!(
                file,
                "t={elapsed:.1}s frames={} ui_avg={:.2}ms cpu_avg={:.2}ms cpu_max={:.2}ms gap_avg={:.1}ms gap_max={:.1}ms events={} size={width:.0}x{height:.0} ppp={pixels_per_point:.2}",
                self.frames,
                self.ui_ms_sum / n,
                self.cpu_ms_sum / n,
                self.cpu_ms_max,
                if self.gaps > 0 {
                    self.gap_ms_sum / self.gaps as f64
                } else {
                    0.0
                },
                self.gap_ms_max,
                self.events,
            );
            let scopes = drain_scopes_per_frame(n);
            if !scopes.is_empty() {
                let _ = writeln!(file, "  scopes(ms/frame): {scopes}");
            }
            let extra = extra_slot()
                .lock()
                .map(|mut slot| std::mem::take(&mut *slot))
                .unwrap_or_default();
            if !extra.is_empty() {
                let _ = writeln!(file, "  {extra}");
            }
            let _ = file.flush();
            self.window_start = now;
            self.frames = 0;
            self.ui_ms_sum = 0.0;
            self.cpu_ms_sum = 0.0;
            self.cpu_ms_max = 0.0;
            self.gap_ms_sum = 0.0;
            self.gap_ms_max = 0.0;
            self.gaps = 0;
            self.events = 0;
        }
    }
}

/// Append a diagnostic line to `%APPDATA%\GestorDB\crash.log`. Release builds
/// are `windows_subsystem = "windows"`, so stderr is invisible: startup errors
/// and panics must land in a file to be debugged.
pub fn diag(message: &str) {
    let dir = log_dir();
    let _ = fs::create_dir_all(&dir);
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("crash.log"))
    {
        let _ = writeln!(file, "{message}");
    }
}

pub fn reset_diag() {
    let dir = log_dir();
    let _ = fs::create_dir_all(&dir);
    let _ = fs::write(dir.join("crash.log"), "");
}

fn log_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("GestorDB");
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config/gestor-db")
}
