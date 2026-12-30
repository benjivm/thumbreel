//! Thumbnail extraction with jellyfin-ffmpeg: VAAPI decode and scale (frames leave the GPU at 320x240), VAAPI
//! decode with a CPU scale (drivers without video processing), or CPU decode and scale, with fallbacks.

use crate::{jpeg, stop};
use anyhow::{anyhow, Result};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct Ffmpeg {
    pub bin: PathBuf,
    /// the GPU to decode on (checked at startup); None decodes on the CPU only
    pub hw: Option<Hw>,
    /// the GPU can scale (`scale_vaapi` / `scale_cuda`); without it full-size frames are downloaded and scaled
    /// on the CPU, the way thumbreel worked before (e.g. Intel's free iHD build lacks video processing on Gen9)
    pub gpu_scale: bool,
    /// this ffmpeg has `tonemapx` (jellyfin-ffmpeg); without it HDR parts get plain, flat thumbnails
    pub tonemapx: bool,
    /// one frame per this many ms (Plex's GenerateBIFFrameInterval)
    pub interval_ms: u32,
}

/// A GPU ffmpeg can decode on.
#[derive(Clone, PartialEq, Debug)]
pub enum Hw {
    /// a DRM render node, e.g. /dev/dri/renderD128
    Vaapi(String),
    /// an NVIDIA GPU index (NVDEC). Experimental: not yet checked on real hardware
    Cuda(String),
}

impl Hw {
    /// ffmpeg's name for it (-hwaccel, -hwaccel_output_format, -init_hw_device), and thumbreel's in its modes
    pub fn name(&self) -> &'static str {
        match self {
            Hw::Vaapi(_) => "vaapi",
            Hw::Cuda(_) => "cuda",
        }
    }

    fn device(&self) -> &str {
        match self {
            Hw::Vaapi(d) | Hw::Cuda(d) => d,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Hw::Vaapi(d) => format!("VAAPI on {d}"),
            Hw::Cuda(i) => format!("CUDA on GPU {i}"),
        }
    }

    /// the GPU scale filter, with the options extraction uses (an output format is appended)
    pub fn scaler(&self) -> &'static str {
        match self {
            Hw::Vaapi(_) => VAAPI_SCALE,
            Hw::Cuda(_) => CUDA_SCALE,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Decode {
    /// on [`Ffmpeg::hw`]
    Gpu,
    Cpu,
}

pub struct Extracted {
    pub images: Vec<Vec<u8>>,
    pub mode: String,
}

/// One frame every 2 s, Plex's default for its own previews.
pub const DEFAULT_INTERVAL_MS: u32 = 2000;

/// One frame per `interval_ms`, as an exact rational (1000/2000 is the same rate as 0.5).
pub fn fps(interval_ms: u32) -> String {
    format!("fps=fps=1000/{interval_ms}:round=up")
}
/// Same size Plex uses.
const CPU_SCALE: &str = "scale=w=320:h=240:force_original_aspect_ratio=decrease";
/// The same on the GPU; the frame then leaves it at 320x240 instead of full size.
const VAAPI_SCALE: &str =
    "scale_vaapi=w=320:h=240:force_original_aspect_ratio=decrease:force_divisible_by=2";
const CUDA_SCALE: &str =
    "scale_cuda=w=320:h=240:force_original_aspect_ratio=decrease:force_divisible_by=2";

/// HDR (PQ/HLG) -> SDR BT.709 with jellyfin-ffmpeg's CPU `tonemapx`, after the downscale so it's nearly free.
/// Verified on a 4K HEVC HDR10 source: accepts the scaled VAAPI-downloaded frames directly,
/// saturation 3.5 -> 6.5, luma range 0-166 -> 0-225, no measurable time cost.
pub const TONEMAP: &str =
    "tonemapx=tonemap=bt2390:desat=0:peak=100:t=bt709:m=bt709:p=bt709:format=yuv420p";

/// `gpu_scaler` is [`Hw::scaler`] when scaling on the GPU, which keeps 10 bits (p010) for tone-mapping and
/// else downloads 8-bit nv12.
pub fn filter_chain(interval_ms: u32, gpu_scaler: Option<&str>, tonemap: bool) -> String {
    let fps = fps(interval_ms);
    let chain = match (gpu_scaler, tonemap) {
        (None, _) => format!("{fps},{CPU_SCALE}"),
        (Some(sc), false) => format!("{fps},{sc}:format=nv12,hwdownload,format=nv12"),
        (Some(sc), true) => format!("{fps},{sc}:format=p010,hwdownload,format=p010le"),
    };
    if tonemap {
        format!("{chain},{TONEMAP}")
    } else {
        chain
    }
}

/// `hw` and `gpu_scale` only matter for `Decode::Gpu`.
pub fn args(
    hw: Option<&Hw>,
    decode: Decode,
    gpu_scale: bool,
    keyframes_only: bool,
    tonemap: bool,
    interval_ms: u32,
    input: &Path,
) -> Vec<OsString> {
    // `level` tags each line, so error_head can pick out the errors
    let mut a: Vec<OsString> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "level+warning",
        "-y",
    ]
    .map(Into::into)
    .to_vec();
    let gpu = hw.filter(|_| decode == Decode::Gpu);
    let scaler = gpu.filter(|_| gpu_scale).map(Hw::scaler);
    match gpu {
        Some(h) => a.extend(["-hwaccel", h.name(), "-hwaccel_device", h.device()].map(Into::into)),
        None => a.extend(["-threads", "0"].map(Into::into)),
    }
    if let (Some(h), Some(_)) = (gpu, scaler) {
        // frames stay on the GPU, so a codec it can't decode is a quick error (the chain moves on to the CPU)
        // rather than a silent, slow software decode
        a.extend(["-hwaccel_output_format", h.name()].map(Into::into));
    }
    if keyframes_only {
        a.extend(["-skip_frame:v", "nokey"].map(Into::into));
    }
    a.push("-i".into());
    a.push(input.into());
    a.extend(["-map", "0:V:0", "-an", "-sn", "-dn", "-vf"].map(Into::into));
    a.push(filter_chain(interval_ms, scaler, tonemap).into());
    a.extend(["-q:v", "3", "-f", "image2pipe", "-c:v", "mjpeg", "pipe:1"].map(Into::into));
    a
}

/// Is filter `name` in this `-h filter=NAME` output? ffmpeg exits 0 either way; a missing one prints
/// `Unknown filter 'NAME'.` instead of `Filter NAME`.
fn filter_listed(help: &str, name: &str) -> bool {
    help.lines()
        .any(|l| l.trim_end() == format!("Filter {name}"))
}

pub fn has_filter(bin: &Path, name: &str) -> bool {
    Command::new(bin)
        .args(["-hide_banner", "-h"])
        .arg(format!("filter={name}"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| filter_listed(&String::from_utf8_lossy(&o.stdout), name))
}

/// Run a one-frame filter test on `hw`: upload, `hw_chain`, download. Err has ffmpeg's error lines.
fn gpu_filter_test(bin: &Path, hw: &Hw, hw_chain: &str) -> Result<(), String> {
    let o = Command::new(bin)
        .args(["-hide_banner", "-nostdin", "-loglevel", "level+error"])
        .args(["-init_hw_device"])
        .arg(format!("{}=gpu:{}", hw.name(), hw.device()))
        .args([
            "-filter_hw_device",
            "gpu",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=64x64",
        ])
        .args([
            "-vf",
            &format!("format=nv12,hwupload,{hw_chain}hwdownload,format=nv12"),
            "-frames:v",
            "1",
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run ffmpeg: {e}"))?;
    if o.status.success() {
        return Ok(());
    }
    let log = String::from_utf8_lossy(&o.stderr);
    Err(format!(
        "exit {}: {}",
        o.status.code().unwrap_or(-1),
        error_head(&log).lines().collect::<Vec<_>>().join(" | ")
    ))
}

/// Can this ffmpeg use `hw`, and can it scale there with the options extraction uses? Ok(Ok(())) scales on
/// the GPU; Ok(Err(why)) decodes on the GPU but scales on the CPU; Err has ffmpeg's error lines.
pub fn gpu_check(bin: &Path, hw: &Hw) -> Result<Result<(), String>, String> {
    match gpu_filter_test(bin, hw, &format!("{}:format=nv12,", hw.scaler())) {
        Ok(()) => Ok(Ok(())),
        Err(scale_err) => gpu_filter_test(bin, hw, "").map(|()| Err(scale_err)),
    }
}

/// Replace anything that could name the media in ffmpeg's messages.
pub fn redact(msg: &str, input: &Path) -> String {
    let mut s = msg.to_string();
    let full = input.to_string_lossy();
    if !full.is_empty() {
        s = s.replace(full.as_ref(), "<input>");
    }
    for part in [input.file_name(), input.file_stem()].into_iter().flatten() {
        let p = part.to_string_lossy();
        if p.len() > 3 {
            s = s.replace(p.as_ref(), "<input>");
        }
    }
    s.lines()
        .filter(|l| !l.to_ascii_lowercase().contains("title"))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The lines that explain a failure: error-level ones if tagged (the first three plus the last, which is
/// usually what ended the run), else the first few.
fn error_head(log: &str) -> String {
    let tagged: Vec<&str> = log
        .lines()
        .filter(|l| {
            ["[error]", "[fatal]", "[panic]"]
                .iter()
                .any(|t| l.contains(t))
        })
        .collect();
    match tagged.len() {
        0 => log.lines().take(4).collect::<Vec<_>>().join("\n"),
        1..=4 => tagged.join("\n"),
        n => format!("{}\n...\n{}", tagged[..3].join("\n"), tagged[n - 1]),
    }
}

/// Without `-hwaccel_output_format`, ffmpeg prints these (and exits 0) when it can't set up the GPU for this
/// stream and decodes in software instead: the generic hwaccel notices, VAAPI's, then NVDEC's.
const SW_FALLBACK: [&str; 5] = [
    "Failed setup for format",
    "hwaccel initialisation returned error",
    "No support for codec",
    "Codec type or format not supported",
    "Hardware is lacking required capabilities",
];

fn fell_back_to_sw(log: &str) -> bool {
    SW_FALLBACK.iter().any(|m| log.contains(m))
}

/// Frames that differ from the one before. `fps` fills gaps between sparse keyframes by repeating a frame,
/// and a repeat encodes to the same bytes, so this counts the frames that actually show something new.
fn distinct(images: &[Vec<u8>]) -> usize {
    images.len().min(1) + images.windows(2).filter(|w| w[0] != w[1]).count()
}

fn too_few(frames: usize, expected: Option<u64>) -> bool {
    match expected {
        Some(e) if e >= 5 => (frames as f64) < e as f64 * 0.8,
        _ => frames == 0,
    }
}

/// ffmpeg's stderr, capped: the first `HEAD_BYTES` (where setup errors and fallback notices are) and the last
/// `TAIL_LINES` lines (what ended the run). A damaged stream can log far more than that.
const HEAD_BYTES: usize = 64 << 10;
const TAIL_LINES: usize = 32;

fn read_log(r: impl Read) -> String {
    let mut r = BufReader::new(r);
    let (mut head, mut tail, mut dropped) = (String::new(), VecDeque::new(), false);
    let mut line = Vec::new();
    loop {
        line.clear();
        match r.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let l = String::from_utf8_lossy(&line);
        if !dropped && head.len() + l.len() <= HEAD_BYTES {
            head += &l;
            continue;
        }
        tail.push_back(l.into_owned());
        if tail.len() > TAIL_LINES {
            tail.pop_front();
            dropped = true;
        }
    }
    if dropped {
        head += "...\n";
    }
    head + &tail.into_iter().collect::<String>()
}

impl Ffmpeg {
    /// One ffmpeg pass; `frames` counts frames as they arrive (the progress line reads it). The bool is set when
    /// a VAAPI pass quietly decoded in software.
    fn run(
        &self,
        decode: Decode,
        keyframes_only: bool,
        tonemap: bool,
        input: &Path,
        frames: &AtomicUsize,
    ) -> Result<(Vec<Vec<u8>>, bool), String> {
        frames.store(0, Ordering::Relaxed);
        let mut child = Command::new(&self.bin)
            .args(args(
                self.hw.as_ref(),
                decode,
                self.gpu_scale,
                keyframes_only,
                tonemap,
                self.interval_ms,
                input,
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run ffmpeg: {e}"))?;
        let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("ffmpeg pipes missing".into());
        };
        // both pipes are read on their own threads: ffmpeg blocks if either fills up. Killing it gives both EOF.
        let (status, split, log) = std::thread::scope(|s| {
            let split = s.spawn(move || {
                let mut out = out;
                let r = jpeg::split(&mut out, &|n| frames.store(n, Ordering::Relaxed));
                // on a parse error, keep draining so ffmpeg can finish
                if r.is_err() {
                    let _ = std::io::copy(&mut out, &mut std::io::sink());
                }
                r
            });
            let log = s.spawn(move || read_log(err));
            let status = loop {
                match child.try_wait() {
                    Ok(Some(st)) => break Ok(st),
                    Ok(None) => {}
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(format!("waiting for ffmpeg: {e}"));
                    }
                }
                if stop::requested() {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err("stopped".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            };
            let split = split
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("panicked")));
            let log = log.join().unwrap_or_default();
            (status, split, log)
        });
        let status = status?;
        if !status.success() {
            return Err(format!(
                "ffmpeg exit {}: {}",
                status.code().unwrap_or(-1),
                redact(&error_head(&log), input)
            ));
        }
        let images = split.map_err(|e| format!("reading frames from ffmpeg: {e}"))?;
        if images.is_empty() {
            return Err("ffmpeg wrote no frames".into());
        }
        let sw = decode == Decode::Gpu && !self.gpu_scale && fell_back_to_sw(&log);
        Ok((images, sw))
    }

    /// Returns the JPEGs in order. `log` receives fallback notices.
    ///
    /// Passes are tried in `chain` order: one that errors moves to the next; a keyframe pass with too few
    /// (or too few distinct) frames skips the other keyframe passes. A full decode that's still short (a
    /// truncated file, or a still image) is used as it is.
    pub fn extract(
        &self,
        input: &Path,
        frames: &AtomicUsize,
        expected: Option<u64>,
        hdr: bool,
        log: &dyn Fn(String),
    ) -> Result<Extracted> {
        let tonemap = hdr && self.tonemapx;
        let chain: &[(Decode, bool)] = if self.hw.is_some() {
            &GPU_CHAIN
        } else {
            &CPU_CHAIN
        };
        let mut skip_keyframes = false;
        let mut note = String::new();
        let mut last_err = String::new();
        for &(decode, keyframes) in chain {
            if keyframes && skip_keyframes {
                continue;
            }
            let label = format!("{}+{}", self.name(decode), keyframes_name(keyframes));
            let r = self.run(decode, keyframes, tonemap, input, frames);
            // any failure seen after a stop request is the stop, not a real error
            if stop::requested() {
                return Err(stop::Interrupted.into());
            }
            let (images, sw) = match r {
                Ok(p) => p,
                Err(e) => {
                    log(format!("{label} failed ({e})"));
                    last_err = e;
                    continue;
                }
            };
            let n = images.len();
            let want = expected.unwrap_or(0);
            if keyframes {
                let d = distinct(&images);
                if too_few(n, expected) {
                    log(format!(
                        "{label}: only {n} frames for ~{want} expected; trying a full decode"
                    ));
                    skip_keyframes = true;
                    continue;
                }
                if too_few(d, expected) {
                    log(format!("{label}: only {d} of {n} frames distinct for ~{want} expected (sparse keyframes); trying a full decode"));
                    note = format!(" (keyframes {d}/{n} distinct)");
                    skip_keyframes = true;
                    continue;
                }
            } else if too_few(n, expected) {
                log(format!(
                    "{label}: still only {n} frames for ~{want} expected; using them"
                ));
            }
            let mode = format!(
                "{}{}{}{note}",
                if sw {
                    format!("{}->sw", self.name(decode))
                } else {
                    self.name(decode).to_string()
                },
                if keyframes { "+keyframes" } else { "+full" },
                if tonemap { "+tonemap" } else { "" }
            );
            return Ok(Extracted { images, mode });
        }
        Err(anyhow!(last_err))
    }
}

/// With a GPU: keyframes first (fast), on the GPU then CPU; then full decodes. Some h264 encodes break
/// keyframe-only decoding on both decoders (reference errors, exit 234) but decode cleanly in full; that's the
/// stream, not the GPU, so the full decode starts on the GPU again.
const GPU_CHAIN: [(Decode, bool); 4] = [
    (Decode::Gpu, true),
    (Decode::Cpu, true),
    (Decode::Gpu, false),
    (Decode::Cpu, false),
];
const CPU_CHAIN: [(Decode, bool); 2] = [(Decode::Cpu, true), (Decode::Cpu, false)];

impl Ffmpeg {
    /// how modes and log lines name a decoder: vaapi, cuda or cpu
    fn name(&self, d: Decode) -> &'static str {
        match (d, &self.hw) {
            (Decode::Gpu, Some(h)) => h.name(),
            _ => "cpu",
        }
    }
}

fn keyframes_name(keyframes: bool) -> &'static str {
    if keyframes {
        "keyframes"
    } else {
        "full"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fps_follows_the_interval() {
        assert_eq!(fps(2000), "fps=fps=1000/2000:round=up");
        assert_eq!(fps(5000), "fps=fps=1000/5000:round=up");
        assert!(filter_chain(5000, None, false).starts_with("fps=fps=1000/5000:round=up,scale="));
    }

    #[test]
    fn vaapi_args() {
        let va = Hw::Vaapi("d".into());
        let s = |a: Vec<OsString>| {
            a.iter()
                .map(|x| x.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let v = s(args(
            Some(&Hw::Vaapi("/dev/dri/renderD128".into())),
            Decode::Gpu,
            true,
            true,
            false,
            2000,
            Path::new("/m/in.mkv"),
        ));
        assert!(
            v.contains(
                "-hwaccel vaapi -hwaccel_device /dev/dri/renderD128 -hwaccel_output_format vaapi \
             -skip_frame:v nokey -i /m/in.mkv"
            ),
            "{v}"
        );
        assert!(v.contains(
            "-vf fps=fps=1000/2000:round=up,scale_vaapi=w=320:h=240:force_original_aspect_ratio=decrease:\
             force_divisible_by=2:format=nv12,hwdownload,format=nv12 -q:v 3 -f image2pipe -c:v mjpeg pipe:1"
        ), "{v}");
        let tm = s(args(
            Some(&va),
            Decode::Gpu,
            true,
            false,
            true,
            2000,
            Path::new("i"),
        ));
        assert!(
            tm.contains(&format!(":format=p010,hwdownload,format=p010le,{TONEMAP} "))
                && !tm.contains("skip_frame"),
            "{tm}"
        );
        let cpu = s(args(
            Some(&va),
            Decode::Cpu,
            true,
            false,
            false,
            2000,
            Path::new("i"),
        ));
        assert!(cpu.contains(
            "-threads 0 -i i -map 0:V:0 -an -sn -dn \
             -vf fps=fps=1000/2000:round=up,scale=w=320:h=240:force_original_aspect_ratio=decrease -q:v 3"
        ), "{cpu}");
        assert!(!cpu.contains("hwaccel") && !cpu.contains("tonemapx"));
        let cpu_tm = s(args(
            Some(&va),
            Decode::Cpu,
            true,
            true,
            true,
            2000,
            Path::new("i"),
        ));
        assert!(
            cpu_tm.contains(&format!("force_original_aspect_ratio=decrease,{TONEMAP} ")),
            "{cpu_tm}"
        );
        // VAAPI without scale_vaapi: the pre-step-3 args (decode on the GPU, everything else on the CPU)
        let dl = s(args(
            Some(&va),
            Decode::Gpu,
            false,
            true,
            true,
            2000,
            Path::new("i"),
        ));
        assert!(
            dl.contains(&format!(
                "-hwaccel vaapi -hwaccel_device d -skip_frame:v nokey -i i -map 0:V:0 -an -sn -dn \
                 -vf fps=fps=1000/2000:round=up,scale=w=320:h=240:force_original_aspect_ratio=decrease,{TONEMAP} -q:v 3"
            )),
            "{dl}"
        );
    }

    #[test]
    fn cuda_args() {
        let cu = Hw::Cuda("1".into());
        let s = |a: Vec<OsString>| {
            a.iter()
                .map(|x| x.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let full = s(args(
            Some(&cu),
            Decode::Gpu,
            true,
            true,
            false,
            2000,
            Path::new("i"),
        ));
        assert!(
            full.contains(
                "-hwaccel cuda -hwaccel_device 1 -hwaccel_output_format cuda -skip_frame:v nokey -i i \
                 -map 0:V:0 -an -sn -dn -vf fps=fps=1000/2000:round=up,scale_cuda=w=320:h=240:\
                 force_original_aspect_ratio=decrease:force_divisible_by=2:format=nv12,hwdownload,format=nv12 -q:v 3"
            ),
            "{full}"
        );
        let hdr = s(args(
            Some(&cu),
            Decode::Gpu,
            true,
            false,
            true,
            2000,
            Path::new("i"),
        ));
        assert!(
            hdr.contains(&format!(
                "scale_cuda=w=320:h=240:force_original_aspect_ratio=decrease:force_divisible_by=2:\
                 format=p010,hwdownload,format=p010le,{TONEMAP} "
            )),
            "{hdr}"
        );
        // without scale_cuda: decode on the GPU, download, scale on the CPU
        let dl = s(args(
            Some(&cu),
            Decode::Gpu,
            false,
            false,
            false,
            2000,
            Path::new("i"),
        ));
        assert!(
            dl.contains(
                "-hwaccel cuda -hwaccel_device 1 -i i -map 0:V:0 -an -sn -dn \
                 -vf fps=fps=1000/2000:round=up,scale=w=320:h=240:force_original_aspect_ratio=decrease -q:v 3"
            ),
            "{dl}"
        );
        // the CPU passes of the chain ignore the GPU
        let cpu = s(args(
            Some(&cu),
            Decode::Cpu,
            true,
            false,
            false,
            2000,
            Path::new("i"),
        ));
        assert!(!cpu.contains("cuda") && cpu.contains("-threads 0"), "{cpu}");
    }

    #[test]
    fn redaction() {
        let p = Path::new("/mnt/share/Some Movie (2020)/Some Movie (2020).mkv");
        let msg = "[in#0 @ 0x1] Error opening input: /mnt/share/Some Movie (2020)/Some Movie (2020).mkv\n  title : Foo\nSome Movie (2020).mkv: Invalid data";
        let r = redact(msg, p);
        assert!(
            !r.contains("Some Movie") && !r.contains("share") && !r.contains("Foo"),
            "{r}"
        );
    }

    /// A shell-script ffmpeg in its own temp dir. It sets `d` (vaapi|cuda|cpu) and `k` (keyframes|full) from its
    /// args and appends `$d+$k` to `<root>/calls`; then `body` decides failures and sets `n` (and `rep`);
    /// then it writes `n` JPEG-shaped frames to stdout, frame i holding `i / rep` (so `rep` > 1 repeats frames).
    fn fake_ffmpeg(tag: &str, body: &str) -> (Ffmpeg, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("thumbreel-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let fake = root.join("ffmpeg");
        let script = format!(
            "#!/bin/sh\n\
             d=cpu; case \"$*\" in *'hwaccel cuda'*) d=cuda;; *hwaccel*) d=vaapi;; esac\n\
             k=full; case \"$*\" in *skip_frame*) k=keyframes;; esac\n\
             echo \"$d+$k\" >> '{calls}'\nrep=1\n{body}\n\
             i=1; while [ $i -le $n ]; do printf '\\377\\330\\377\\332\\000\\002%s\\377\\331' $((i / rep)); i=$((i+1)); done\n",
            calls = root.join("calls").display()
        );
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        (
            Ffmpeg {
                bin: fake,
                hw: Some(Hw::Vaapi("/dev/null".into())),
                gpu_scale: true,
                tonemapx: true,
                interval_ms: DEFAULT_INTERVAL_MS,
            },
            root,
        )
    }

    struct Case {
        name: &'static str,
        body: &'static str,
        /// None: no GPU
        hw: Option<&'static str>,
        gpu_scale: bool,
        tonemapx: bool,
        hdr: bool,
        expected: Option<u64>,
        /// passes run, in order
        calls: &'static [&'static str],
        /// Ok((mode, frames)) or Err(substrings of the error)
        result: Result<(&'static str, usize), &'static [&'static str]>,
    }

    const C: Case = Case {
        name: "",
        body: "n=10",
        hw: Some("vaapi"),
        gpu_scale: true,
        tonemapx: true,
        hdr: false,
        expected: Some(10),
        calls: &[],
        result: Err(&[]),
    };

    const ALL4: &[&str] = &["vaapi+keyframes", "cpu+keyframes", "vaapi+full", "cpu+full"];

    #[test]
    fn fallback_chain() {
        let cases = [
            Case {
                name: "first pass works",
                calls: &["vaapi+keyframes"],
                result: Ok(("vaapi+keyframes", 10)),
                ..C
            },
            Case {
                name: "vaapi always fails, keyframes too few",
                body: "[ $d = vaapi ] && { echo 'Failed to init VAAPI /secret/Movie.mkv' >&2; exit 1; }\n\
                       if [ $k = keyframes ]; then n=2; else n=10; fi",
                calls: ALL4,
                result: Ok(("cpu+full", 10)),
                ..C
            },
            Case {
                name: "keyframe decode errors on both (h264 reference errors), full vaapi works",
                body: "[ $k = keyframes ] && { echo '[h264 @ 0x1] [error] mmco: unref short failure' >&2; exit 234; }\nn=10",
                calls: &["vaapi+keyframes", "cpu+keyframes", "vaapi+full"],
                result: Ok(("vaapi+full", 10)),
                ..C
            },
            Case {
                name: "too few keyframes skips the cpu keyframe pass",
                body: "if [ $k = keyframes ]; then n=2; else n=10; fi",
                calls: &["vaapi+keyframes", "vaapi+full"],
                result: Ok(("vaapi+full", 10)),
                ..C
            },
            Case {
                name: "sparse keyframes: repeated frames redo with a full decode",
                body: "n=10; [ $k = keyframes ] && rep=5",
                calls: &["vaapi+keyframes", "vaapi+full"],
                result: Ok(("vaapi+full (keyframes 3/10 distinct)", 10)),
                ..C
            },
            Case {
                name: "still image: few distinct even in full, used as is",
                body: "n=10; rep=100",
                calls: &["vaapi+keyframes", "vaapi+full"],
                result: Ok(("vaapi+full (keyframes 1/10 distinct)", 10)),
                ..C
            },
            Case {
                name: "unknown duration: no frame or repeat checks",
                body: "n=3; rep=5",
                expected: None,
                calls: &["vaapi+keyframes"],
                result: Ok(("vaapi+keyframes", 3)),
                ..C
            },
            Case {
                name: "full decode still short: used as is",
                body: "n=2",
                calls: &["vaapi+keyframes", "vaapi+full"],
                result: Ok(("vaapi+full", 2)),
                ..C
            },
            Case {
                name: "every pass fails: the last error, with its first and last lines",
                body: "for i in 1 2 3 4 5; do echo \"[h264 @ 0x1] [error] noise $i\" >&2; done\n\
                       echo '[fatal] the real reason' >&2; exit 234",
                calls: ALL4,
                result: Err(&["exit 234", "the real reason", "noise 1"]),
                ..C
            },
            Case {
                name: "no render node: CPU only",
                body: "[ $d = vaapi ] && exit 1; n=10",
                hw: None,
                calls: &["cpu+keyframes"],
                result: Ok(("cpu+keyframes", 10)),
                ..C
            },
            Case {
                name: "no render node, too few keyframes",
                body: "if [ $k = keyframes ]; then n=2; else n=10; fi",
                hw: None,
                calls: &["cpu+keyframes", "cpu+full"],
                result: Ok(("cpu+full", 10)),
                ..C
            },
            Case {
                name: "HDR is tone-mapped",
                body: "case \"$*\" in *tonemapx*) ;; *) exit 9;; esac; n=10",
                hdr: true,
                calls: &["vaapi+keyframes"],
                result: Ok(("vaapi+keyframes+tonemap", 10)),
                ..C
            },
            Case {
                name: "HDR without tonemapx: plain",
                body: "case \"$*\" in *tonemapx*) exit 9;; esac; n=10",
                hdr: true,
                tonemapx: false,
                calls: &["vaapi+keyframes"],
                result: Ok(("vaapi+keyframes", 10)),
                ..C
            },
            Case {
                name: "a codec VAAPI can't decode: a hard error, then the CPU",
                body: "[ $d = vaapi ] && { echo '[mpeg4 @ 0x1] [error] No support for codec mpeg4 profile 15.' >&2;\n\
                       echo '[vist#0:0/mpeg4 @ 0x2] [error] Impossible to convert between the formats' >&2; exit 218; }\nn=10",
                calls: &["vaapi+keyframes", "cpu+keyframes"],
                result: Ok(("cpu+keyframes", 10)),
                ..C
            },
            Case {
                name: "no scale_vaapi: VAAPI decode without hwaccel_output_format",
                body: "case \"$*\" in *hwaccel_output_format*|*scale_vaapi*) exit 9;; esac; n=10",
                gpu_scale: false,
                calls: &["vaapi+keyframes"],
                result: Ok(("vaapi+keyframes", 10)),
                ..C
            },
            Case {
                name: "no scale_vaapi, codec VAAPI can't decode: ffmpeg quietly decodes in software",
                body: "[ $d = vaapi ] && echo '[mpeg4 @ 0x1] [warning] Failed setup for format vaapi: hwaccel initialisation returned error.' >&2\nn=10",
                gpu_scale: false,
                calls: &["vaapi+keyframes"],
                result: Ok(("vaapi->sw+keyframes", 10)),
                ..C
            },
            Case {
                name: "cuda: the same chain, named cuda",
                body: "[ $d = cuda ] && [ $k = keyframes ] && exit 1; n=10",
                hw: Some("cuda"),
                calls: &["cuda+keyframes", "cpu+keyframes"],
                result: Ok(("cpu+keyframes", 10)),
                ..C
            },
            Case {
                name: "cuda scales with scale_cuda and keeps frames on the GPU",
                body: "case \"$*\" in *'hwaccel_output_format cuda'*scale_cuda*) n=10;; *) exit 9;; esac",
                hw: Some("cuda"),
                calls: &["cuda+keyframes"],
                result: Ok(("cuda+keyframes", 10)),
                ..C
            },
            Case {
                name: "no scale_cuda, codec NVDEC can't decode: ffmpeg quietly decodes in software",
                body: "[ $d = cuda ] && echo '[vc1 @ 0x1] [warning] Codec type or format not supported' >&2\nn=10",
                hw: Some("cuda"),
                gpu_scale: false,
                calls: &["cuda+keyframes"],
                result: Ok(("cuda->sw+keyframes", 10)),
                ..C
            },
            Case {
                name: "with scale_vaapi the same notice isn't a software decode",
                body: "[ $d = vaapi ] && echo '[mpeg4 @ 0x1] [warning] Failed setup for format vaapi' >&2\nn=10",
                calls: &["vaapi+keyframes"],
                result: Ok(("vaapi+keyframes", 10)),
                ..C
            },
        ];
        for (i, c) in cases.iter().enumerate() {
            let (mut ff, root) = fake_ffmpeg(&format!("chain{i}"), c.body);
            ff.hw = match c.hw {
                None => None,
                Some("cuda") => Some(Hw::Cuda("0".into())),
                Some(_) => Some(Hw::Vaapi("/dev/null".into())),
            };
            ff.gpu_scale = c.gpu_scale;
            ff.tonemapx = c.tonemapx;
            let msgs = std::cell::RefCell::new(Vec::new());
            let r = ff.extract(
                Path::new("/secret/Movie.mkv"),
                &AtomicUsize::new(0),
                c.expected,
                c.hdr,
                &|m| msgs.borrow_mut().push(m),
            );
            let calls = std::fs::read_to_string(root.join("calls")).unwrap_or_default();
            assert_eq!(calls.lines().collect::<Vec<_>>(), c.calls, "{}", c.name);
            match (r, &c.result) {
                (Ok(ex), Ok((mode, n))) => {
                    assert_eq!(
                        (ex.mode.as_str(), ex.images.len()),
                        (*mode, *n),
                        "{}",
                        c.name
                    )
                }
                (Err(e), Err(want)) => {
                    let e = format!("{e:#}");
                    assert!(want.iter().all(|w| e.contains(w)), "{}: {e}", c.name);
                }
                (r, _) => panic!("{}: got {:?}", c.name, r.map(|ex| ex.mode)),
            }
            let msgs = msgs.into_inner();
            assert!(
                !msgs
                    .iter()
                    .any(|m| m.contains("secret") || m.contains("Movie")),
                "{}: {msgs:?}",
                c.name
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn gpu_check_levels() {
        // the fake fails unless the device it was given is the one under test
        let cuda = gpu_check_with(&Hw::Cuda("1".into()), "cuda=gpu:1", "scale_cuda");
        let vaapi = gpu_check_with(
            &Hw::Vaapi("/dev/dri/renderD128".into()),
            "vaapi=gpu:/dev/dri/renderD128",
            "scale_vaapi",
        );
        assert_eq!((cuda, vaapi), (true, true));

        let check = |tag: &str, body: &str| {
            let (ff, root) = fake_ffmpeg(tag, body);
            let r = gpu_check(&ff.bin, &Hw::Vaapi("/dev/dri/renderD128".into()));
            let _ = std::fs::remove_dir_all(&root);
            r
        };
        assert_eq!(check("vc-ok", "exit 0"), Ok(Ok(())));
        let no_scale = check(
            "vc-noscale",
            "case \"$*\" in *scale_vaapi*) echo '[error] the requested VAProfile is not supported' >&2; exit 251;; esac; exit 0",
        );
        assert!(
            matches!(&no_scale, Ok(Err(e)) if e.contains("exit 251") && e.contains("VAProfile")),
            "{no_scale:?}"
        );
        let broken = check(
            "vc-broken",
            "echo '[error] Failed to initialise VAAPI connection' >&2; exit 1",
        );
        assert!(
            matches!(&broken, Err(e) if e.contains("initialise")),
            "{broken:?}"
        );
    }

    /// gpu_check's full test names the device and the GPU's scaler, and succeeds on a fake that requires both.
    fn gpu_check_with(hw: &Hw, init: &str, scaler: &str) -> bool {
        let (ff, root) = fake_ffmpeg(
            &format!("gc-{}", hw.name()),
            &format!("case \"$*\" in *'{init} -filter_hw_device gpu'*'{scaler}=w=320'*) exit 0;; esac; exit 1"),
        );
        let r = gpu_check(&ff.bin, hw);
        let _ = std::fs::remove_dir_all(&root);
        r == Ok(Ok(()))
    }

    #[test]
    fn capability_parsing() {
        let present = "Filter tonemapx\n  HDR to SDR tonemapping\n    Inputs:\n";
        assert!(filter_listed(present, "tonemapx"));
        assert!(!filter_listed(present, "tonemap"));
        assert!(!filter_listed(
            "Unknown filter 'tonemapx'.\n\nExiting with exit code 0\n",
            "tonemapx"
        ));
        assert!(!filter_listed("", "scale_vaapi"));
    }

    #[test]
    fn distinct_counts_runs() {
        let f = |b: &[u8]| b.iter().map(|&x| vec![x]).collect::<Vec<_>>();
        assert_eq!(distinct(&f(b"")), 0);
        assert_eq!(distinct(&f(b"a")), 1);
        assert_eq!(distinct(&f(b"aaabbc")), 3);
        // a frame that comes back later is a new run, not a repeat
        assert_eq!(distinct(&f(b"abab")), 4);
    }

    /// Far more stderr than a pipe holds (a damaged stream at level+warning) must not block ffmpeg, and the
    /// capped log still has the first and last lines.
    #[test]
    fn stderr_flood_does_not_block() {
        let (ff, root) = fake_ffmpeg(
            "flood",
            "echo '[error] first' >&2; i=0; while [ $i -lt 4000 ]; do echo \"[h264 @ 0x1] [warning] noise line $i padding padding\" >&2; i=$((i+1)); done\n\
             case \"$*\" in *hwaccel*) echo '[fatal] last' >&2; exit 1;; esac\nn=10",
        );
        let msgs = std::cell::RefCell::new(Vec::new());
        let ex = ff
            .extract(
                Path::new("/x.mkv"),
                &AtomicUsize::new(0),
                Some(10),
                false,
                &|m| msgs.borrow_mut().push(m),
            )
            .unwrap();
        assert_eq!((ex.mode.as_str(), ex.images.len()), ("cpu+keyframes", 10));
        let m = &msgs.borrow()[0];
        assert!(
            m.contains("[error] first") && m.contains("[fatal] last"),
            "{m}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn error_head_prefers_tagged_lines() {
        let log = "[swscaler @ 0x2] [warning] deprecated pixel format used\n[in#0 @ 0x3] [error] Error opening input\n[fatal] Conversion failed!";
        assert_eq!(
            error_head(log),
            "[in#0 @ 0x3] [error] Error opening input\n[fatal] Conversion failed!"
        );
        assert_eq!(error_head("plain one\nplain two"), "plain one\nplain two");
        let many = "[error] a\n[error] b\n[warning] w\n[error] c\n[error] d\n[fatal] end";
        assert_eq!(
            error_head(many),
            "[error] a\n[error] b\n[error] c\n...\n[fatal] end"
        );
    }

    #[test]
    fn frame_threshold() {
        assert!(too_few(100, Some(300)));
        assert!(!too_few(290, Some(300)));
        assert!(too_few(0, None));
        assert!(!too_few(1, Some(2)));
    }
}
