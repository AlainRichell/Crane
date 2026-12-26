//! Frame-time diagnostics for the real window. The headless benches only measure
//! CPU paint; these counters record the actual UI time, eframe's total frame CPU
//! time and the wall gap between frames, one summary line per second, in
//! `%APPDATA%\GestorDB\perf.log` (truncated on every start).

use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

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

fn log_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("GestorDB");
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config/gestor-db")
}
