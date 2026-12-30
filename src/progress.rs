//! Periodic progress line in the log, so a long run can be followed from journald alone.
//!
//! Like the rest of the log, nothing here names media: parts are identified by ratingKey, codec and size.

use crate::plex::Part;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often a run logs its progress line.
pub const INTERVAL: Duration = Duration::from_secs(5 * 60);

struct Current {
    part: Part,
    frames: Arc<AtomicUsize>,
    expected: Option<u64>,
    started: Instant,
}

#[derive(Default)]
struct Inner {
    done: usize,
    failed: usize,
    bytes_done: u64,
    current: BTreeMap<usize, Current>,
}

pub struct Progress {
    total: usize,
    bytes_total: u64,
    started: Instant,
    inner: Mutex<Inner>,
}

impl Progress {
    pub fn new(total: usize, bytes_total: u64) -> Self {
        Progress {
            total,
            bytes_total,
            started: Instant::now(),
            inner: Mutex::default(),
        }
    }

    /// `frames` is the worker's live frame counter for this part.
    pub fn begin(
        &self,
        worker: usize,
        part: &Part,
        frames: Arc<AtomicUsize>,
        expected: Option<u64>,
    ) {
        let cur = Current {
            part: part.clone(),
            frames,
            expected,
            started: Instant::now(),
        };
        self.inner.lock().unwrap().current.insert(worker, cur);
    }

    /// `interrupted` parts weren't read through, so they don't count towards bytes or done.
    pub fn end(&self, worker: usize, part: &Part, failed: bool, interrupted: bool) {
        let mut s = self.inner.lock().unwrap();
        s.current.remove(&worker);
        if !interrupted {
            s.done += 1;
            s.bytes_done += part.size;
        }
        s.failed += usize::from(failed);
    }

    /// e.g. `progress: 12/40 parts, 1 failed, 31% of 1.2 TiB, ETA 3h10m | w1 rk=7207 h264 720 41% 12m | w2 ...`
    pub fn line(&self) -> String {
        let s = self.inner.lock().unwrap();
        let now = Instant::now();
        let mut partial = 0.0;
        let mut workers = String::new();
        for (w, c) in &s.current {
            let frames = c.frames.load(Ordering::Relaxed);
            let pct = match c.expected.filter(|e| *e > 0) {
                Some(e) => {
                    let f = (frames as f64 / e as f64).min(1.0);
                    partial += c.part.size as f64 * f;
                    format!("{}%", (f * 100.0).floor())
                }
                None => format!("{frames} frames"),
            };
            workers += &format!(
                " | w{w} rk={} {} {}{} {pct} {}",
                c.part.rating_key,
                c.part.codec,
                c.part.resolution,
                if c.part.hdr { " hdr" } else { "" },
                hms(now.duration_since(c.started).as_secs())
            );
        }
        let moved = s.bytes_done as f64 + partial;
        let mut out = format!("progress: {}/{} parts", s.done, self.total);
        if s.failed > 0 {
            out += &format!(", {} failed", s.failed);
        }
        if self.bytes_total > 0 {
            out += &format!(
                ", {:.0}% of {}",
                (moved / self.bytes_total as f64 * 100.0).min(100.0).floor(),
                size(self.bytes_total)
            );
        }
        // by bytes, since NFS reads are what limits a run
        let el = now.duration_since(self.started).as_secs_f64();
        if el > 60.0 && moved > 0.0 {
            let eta = (self.bytes_total as f64 - moved).max(0.0) / (moved / el);
            out += &format!(", ETA {}", hms(eta.round() as u64));
        }
        out + &workers
    }
}

fn hms(secs: u64) -> String {
    match secs {
        s if s >= 3600 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        s if s >= 60 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// Human size: `812 MiB`, `2.2 GiB`, `1.6 TiB`.
fn size(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    match i {
        0 => format!("{b} B"),
        _ if v < 10.0 => format!("{v:.1} {}", UNITS[i]),
        _ => format!("{v:.0} {}", UNITS[i]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(rk: &str, size: u64) -> Part {
        Part {
            rating_key: rk.into(),
            part_id: 9,
            file: "/secret/Some Movie.mkv".into(),
            size,
            duration_ms: Some(20_000),
            codec: "hevc".into(),
            resolution: "4k".into(),
            has_sd: false,
            hdr: true,
        }
    }

    #[test]
    fn line_counts_live_frames_and_never_names_media() {
        let p = Progress::new(3, 4 << 30);
        p.begin(1, &part("100", 2 << 30), Arc::new(5.into()), Some(10));
        p.begin(2, &part("200", 1 << 30), Arc::default(), None);
        p.end(2, &part("200", 1 << 30), true, false);
        let l = p.line();
        assert!(!l.contains("secret") && !l.contains("Movie"), "{l}");
        // 1 GiB done + half of 2 GiB = 50% of 4 GiB; no ETA in the first minute
        assert_eq!(
            l,
            "progress: 1/3 parts, 1 failed, 50% of 4.0 GiB | w1 rk=100 hevc 4k hdr 50% 0s"
        );
        p.end(1, &part("100", 2 << 30), false, true);
        assert_eq!(p.line(), "progress: 1/3 parts, 1 failed, 25% of 4.0 GiB");
    }

    #[test]
    fn short_formats() {
        assert_eq!(hms(59), "59s");
        assert_eq!(hms(125), "2m");
        assert_eq!(hms(3 * 3600 + 600), "3h10m");
        assert_eq!(size(512), "512 B");
        assert_eq!(size(2_400_000_000), "2.2 GiB");
        assert_eq!(size(812 << 20), "812 MiB");
    }
}
