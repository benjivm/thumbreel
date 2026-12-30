//! Command line, defaults that depend on the environment, and the startup checks on ffmpeg and the GPU.

use crate::ffmpeg::{self, Hw};
use crate::pathmap::PathMap;
use crate::{color, say};
use anyhow::{anyhow, bail, Result};
use std::path::{Path, PathBuf};

const USAGE: &str = "\
thumbreel: generate Plex preview thumbnails (index-sd.bif) on the GPU (VAAPI, CUDA) or the CPU

USAGE: thumbreel [OPTIONS]

  -n, --dry-run            list what would be done; decode/write/analyze nothing
  -w, --workers N          parallel jobs (default 2)
  -l, --limit N            process at most N parts this run (default: no limit)
      --section KEY        only this library section (repeatable)
      --regenerate RK      redo the previews of this item (ratingKey; repeatable), replacing any existing BIF
                           once the new one is complete; no library scan, ignores --section, --limit
                           and the failed-parts list. Restart Plex afterwards
      --ffmpeg PATH        default $THUMBREEL_FFMPEG, else ffmpeg on PATH
      --decode MODE        auto (default: the first GPU whose startup check passes: CUDA if an NVIDIA
                           driver is loaded, then each /dev/dri/renderD* with VAAPI; else the CPU), vaapi, cuda
                           (experimental), sw
      --device DEV         a VAAPI render node (e.g. /dev/dri/renderD129) or a CUDA GPU index (e.g. 1)
      --plex-data DIR      default $THUMBREEL_PLEX_DATA, else the first with a Preferences.xml of
                           $PLEX_MEDIA_SERVER_APPLICATION_SUPPORT_DIR/Plex Media Server and the usual
                           places (Debian/RPM, Docker /config, snap, Synology, QNAP, FreeBSD)
      --url URL            default http://127.0.0.1:32400; off this host use https://<plex.direct name>:32400
                           token: $PLEX_TOKEN, else Preferences.xml in the Plex data dir
      --path-map FROM=TO   read Plex's FROM/... paths at TO/... on this host (repeatable; longest wins)
      --state-dir DIR      default $STATE_DIRECTORY, else $XDG_STATE_HOME/thumbreel, else ~/.local/state/thumbreel
      --analyze-timeout S  seconds to wait for the preview flag (default 120)
      --audit              read-only: check every existing preview's frame count against the part's
                           duration and list short ones (a truncated or damaged file); then exit
      --every SECS         keep running: start a new run SECS seconds after each one ends, until stopped
                           (for containers; with systemd, use a timer instead)
      --no-color           plain output (also NO_COLOR=1; color is only used on a terminal anyway)
  -h, --help
  -V, --version

Exit (--every exits only on a signal, with 130): 0 ok (including runs where some parts failed: see the summary line and the failed-parts list), 1 a fatal error, 2 Plex stopped setting the preview flag, 130 stopped by a signal.";

pub struct Args {
    pub dry_run: bool,
    pub workers: usize,
    pub limit: Option<usize>,
    pub sections: Vec<String>,
    pub regenerate: Vec<String>,
    pub ffmpeg: Option<PathBuf>,
    pub decode: DecodeMode,
    pub device: Option<String>,
    pub plex_data: Option<PathBuf>,
    pub url: String,
    pub path_map: PathMap,
    pub state_dir: Option<PathBuf>,
    pub analyze_timeout: u64,
    pub audit: bool,
    /// --every: run again this many seconds after each run ends, until stopped
    pub every: Option<u64>,
}

pub fn parse_args() -> Result<Args> {
    use lexopt::prelude::*;
    let mut a = Args {
        dry_run: false,
        workers: 2,
        limit: None,
        sections: Vec::new(),
        regenerate: Vec::new(),
        ffmpeg: None,
        decode: DecodeMode::Auto,
        device: None,
        plex_data: None,
        url: "http://127.0.0.1:32400".into(),
        path_map: PathMap::default(),
        state_dir: None,
        analyze_timeout: 120,
        audit: false,
        every: None,
    };
    let mut p = lexopt::Parser::from_env();
    while let Some(arg) = p.next()? {
        match arg {
            Short('n') | Long("dry-run") => a.dry_run = true,
            Short('w') | Long("workers") => a.workers = p.value()?.parse()?,
            Short('l') | Long("limit") => a.limit = Some(p.value()?.parse()?),
            Long("section") => a.sections.push(p.value()?.string()?),
            Long("regenerate") => a.regenerate.push(rating_key(&p.value()?.string()?)?),
            Long("ffmpeg") => a.ffmpeg = Some(p.value()?.into()),
            Long("decode") => {
                a.decode = match p.value()?.string()?.as_str() {
                    "auto" => DecodeMode::Auto,
                    "vaapi" => DecodeMode::Vaapi,
                    "cuda" => DecodeMode::Cuda,
                    "sw" => DecodeMode::Sw,
                    m => bail!("--decode wants auto, vaapi, cuda or sw, got {m:?}"),
                }
            }
            Long("device") => a.device = Some(p.value()?.string()?),
            Long("plex-data") => a.plex_data = Some(p.value()?.into()),
            Long("url") => a.url = p.value()?.string()?,
            Long("path-map") => a.path_map.add(&p.value()?.string()?)?,
            Long("state-dir") => a.state_dir = Some(p.value()?.into()),
            Long("analyze-timeout") => a.analyze_timeout = p.value()?.parse()?,
            Long("audit") => a.audit = true,
            Long("every") => a.every = Some(p.value()?.parse()?),
            Long("no-color") => color::disable(),
            Short('h') | Long("help") => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            Short('V') | Long("version") => {
                println!("thumbreel {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            _ => return Err(arg.unexpected().into()),
        }
    }
    if !(1..=16).contains(&a.workers) {
        bail!("--workers must be 1..16");
    }
    if a.limit == Some(0) {
        bail!("--limit must be at least 1");
    }
    if !a.regenerate.is_empty() && (a.audit) {
        bail!("--regenerate can't be combined with --audit");
    }
    if let Some(secs) = a.every {
        if secs == 0 {
            bail!("--every wants a number of seconds above 0");
        }
        if a.dry_run || a.audit || !a.regenerate.is_empty() {
            bail!("--every can't be combined with --dry-run, --audit or --regenerate");
        }
    }
    Ok(a)
}

/// A ratingKey goes into a URL path, so digits only.
fn rating_key(s: &str) -> Result<String> {
    let s = s.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        bail!("--regenerate wants a numeric ratingKey, got {s:?}");
    }
    Ok(s.to_string())
}

fn own_home() -> Option<PathBuf> {
    unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        (!pw.is_null()).then(|| {
            PathBuf::from(
                std::ffi::CStr::from_ptr((*pw).pw_dir)
                    .to_string_lossy()
                    .into_owned(),
            )
        })
    }
}

/// A non-empty environment variable.
pub fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum DecodeMode {
    Auto,
    Vaapi,
    Cuda,
    Sw,
}

/// Where Plex keeps its data on the platforms thumbreel runs on, from Plex's support article "Where is the Plex
/// Media Server data directory located?". A candidate counts only if it holds Preferences.xml.
const PLEX_DATA_DIRS: [&str; 7] = [
    // Debian/Ubuntu, Fedora/CentOS packages
    "/var/lib/plexmediaserver/Library/Application Support/Plex Media Server",
    // linuxserver/plex and plexinc/pms-docker
    "/config/Library/Application Support/Plex Media Server",
    "/var/snap/plexmediaserver/common/Library/Application Support/Plex Media Server",
    // Synology DSM 7, then DSM 6
    "/volume1/PlexMediaServer/AppData/Plex Media Server",
    "/volume1/Plex/Library/Application Support/Plex Media Server",
    // QNAP (the article's example; the volume can differ)
    "/share/CACHEDEV1_DATA/.qpkg/PlexMediaServer/Library/Plex Media Server",
    "/usr/local/plexdata/Plex Media Server",
];

/// --plex-data, else $THUMBREEL_PLEX_DATA (both taken as given), else the first candidate with a Preferences.xml:
/// Plex's own $PLEX_MEDIA_SERVER_APPLICATION_SUPPORT_DIR (set by its systemd unit and package defaults file),
/// then [`PLEX_DATA_DIRS`]. `is_file` is asked about each candidate's Preferences.xml.
pub fn resolve_plex_data(
    flag: Option<PathBuf>,
    get: &dyn Fn(&str) -> Option<String>,
    is_file: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf> {
    if let Some(p) = flag.or_else(|| get("THUMBREEL_PLEX_DATA").map(PathBuf::from)) {
        return Ok(p);
    }
    let candidates: Vec<PathBuf> = get("PLEX_MEDIA_SERVER_APPLICATION_SUPPORT_DIR")
        .map(|d| PathBuf::from(d).join("Plex Media Server"))
        .into_iter()
        .chain(PLEX_DATA_DIRS.iter().map(PathBuf::from))
        .collect();
    if let Some(p) = candidates
        .iter()
        .find(|p| is_file(&p.join("Preferences.xml")))
    {
        return Ok(p.clone());
    }
    let tried: Vec<String> = candidates
        .iter()
        .map(|p| format!("  {}", p.display()))
        .collect();
    bail!(
        "Plex data dir not found (no Preferences.xml in any of these); pass --plex-data:\n{}",
        tried.join("\n")
    )
}

/// What thumbreel takes from Plex's own preview settings.
#[derive(Debug, PartialEq)]
pub struct BifPrefs {
    pub interval_ms: u32,
    /// lines to print at startup (warnings, or a non-default interval)
    pub notes: Vec<String>,
}

/// `pref` looks a setting up by id (the API, then Preferences.xml). `forced_secs` is the test-only
/// $THUMBREEL_TEST_INTERVAL_SECS.
pub fn bif_prefs(pref: &dyn Fn(&str) -> Option<String>, forced_secs: Option<String>) -> BifPrefs {
    let mut notes = Vec::new();
    match pref("GenerateBIFBehavior") {
        Some(b) if b != "never" => notes.push(format!(
            "warning: Plex is generating video preview thumbnails too (GenerateBIFBehavior={b}): that's duplicate \
             work, and Plex may replace ours. Set Settings > Library > \"Generate video preview thumbnails\" to \
             never"
        )),
        _ => {}
    }
    let (raw, from) = match forced_secs {
        Some(s) => (Some(s), "$THUMBREEL_TEST_INTERVAL_SECS"),
        None => (pref("GenerateBIFFrameInterval"), "GenerateBIFFrameInterval"),
    };
    let default_s = ffmpeg::DEFAULT_INTERVAL_MS / 1000;
    let secs = match raw {
        None => default_s,
        Some(r) => match r.trim().parse::<u32>() {
            Ok(s @ 1..=60) => s,
            _ => {
                notes.push(format!(
                    "warning: {from}={r:?} isn't 1..60 seconds; using {default_s}"
                ));
                default_s
            }
        },
    };
    if secs != default_s {
        notes.push(format!("previews: one frame every {secs} s ({from})"));
    }
    BifPrefs {
        interval_ms: secs * 1000,
        notes,
    }
}

/// Who the dirs and BIFs we create should belong to: Plex's owner when we're root and Plex isn't, else None
/// (we already are the owner, or can't change it: Plex can then read what we create but not change it).
pub fn give_to(euid: u32, owner: (u32, u32)) -> Option<(u32, u32)> {
    (euid == 0 && owner.0 != 0).then_some(owner)
}

/// Owner of `Media/localhost`, or of the data dir itself on a server that has no media bundles yet.
pub fn data_owner(plex_data: &Path) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    owner_of(plex_data, &|p| {
        std::fs::metadata(p).ok().map(|m| (m.uid(), m.gid()))
    })
}

fn owner_of(plex_data: &Path, stat: &dyn Fn(&Path) -> Option<(u32, u32)>) -> Option<(u32, u32)> {
    stat(&plex_data.join("Media/localhost")).or_else(|| stat(plex_data))
}

pub fn resolve_state_dir(
    flag: Option<PathBuf>,
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf> {
    if let Some(p) = flag {
        return Ok(p);
    }
    // systemd's StateDirectory= (may list several, colon-separated)
    if let Some(s) = get("STATE_DIRECTORY") {
        return Ok(s.split(':').next().unwrap_or_default().into());
    }
    if let Some(x) = get("XDG_STATE_HOME").filter(|x| x.starts_with('/')) {
        return Ok(PathBuf::from(x).join("thumbreel"));
    }
    let home = get("HOME")
        .map(PathBuf::from)
        .or_else(own_home)
        .ok_or_else(|| anyhow!("no home directory; pass --state-dir"))?;
    Ok(home.join(".local/state/thumbreel"))
}

/// --ffmpeg, then $THUMBREEL_FFMPEG, then `ffmpeg` on $PATH.
fn resolve_ffmpeg(flag: Option<PathBuf>, get: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf> {
    let want = flag
        .or_else(|| get("THUMBREEL_FFMPEG").map(PathBuf::from))
        .unwrap_or_else(|| "ffmpeg".into());
    if want.components().count() > 1 {
        return if want.is_file() {
            Ok(want)
        } else {
            bail!("ffmpeg not found at {}", want.display())
        };
    }
    get("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|d| !d.is_empty())
        .map(|d| Path::new(d).join(&want))
        .find(|p| p.is_file())
        .ok_or_else(|| {
            anyhow!(
                "{} not found on PATH; pass --ffmpeg or set THUMBREEL_FFMPEG",
                want.display()
            )
        })
}

/// Every render node in `dir`, in order (a box can have two GPUs, and the first may not do VAAPI).
fn find_render_nodes(dir: &Path) -> Vec<String> {
    let mut nodes: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
        .map(|e| e.path().to_string_lossy().into_owned())
        .collect();
    nodes.sort();
    nodes
}

fn is_gpu_index(d: &str) -> bool {
    !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())
}

/// The GPU to decode on, or None for the CPU: the first candidate `check` passes. Candidates: --device (a
/// number is a CUDA index, anything else a render node), else for auto CUDA GPU 0 when `nvidia` (an NVIDIA
/// driver is loaded) and then every render node in `nodes`.
fn pick_hw(
    mode: DecodeMode,
    flag: Option<String>,
    nodes: &[String],
    nvidia: bool,
    check: &dyn Fn(&Hw) -> Result<(), String>,
) -> Result<Option<Hw>> {
    let candidates: Vec<Hw> = match (mode, flag) {
        (DecodeMode::Sw, _) => return Ok(None),
        (DecodeMode::Cuda, Some(d)) if !is_gpu_index(&d) => {
            bail!("--decode cuda: --device wants a GPU index (0, 1, ...), got {d:?}")
        }
        (DecodeMode::Vaapi, Some(d)) if is_gpu_index(&d) => {
            bail!("--decode vaapi: --device wants a render node path, got {d:?}")
        }
        (DecodeMode::Cuda, d) => vec![Hw::Cuda(d.unwrap_or_else(|| "0".into()))],
        (_, Some(d)) if is_gpu_index(&d) => vec![Hw::Cuda(d)],
        (_, Some(d)) => vec![Hw::Vaapi(d)],
        (DecodeMode::Vaapi, None) => nodes.iter().cloned().map(Hw::Vaapi).collect(),
        (DecodeMode::Auto, None) => nvidia
            .then(|| Hw::Cuda("0".into()))
            .into_iter()
            .chain(nodes.iter().cloned().map(Hw::Vaapi))
            .collect(),
    };
    let mut why = Vec::new();
    for hw in candidates {
        match check(&hw) {
            Ok(()) => return Ok(Some(hw)),
            Err(e) => why.push(format!("{} doesn't work ({e})", hw.describe())),
        }
    }
    if why.is_empty() {
        why.push(match mode {
            DecodeMode::Vaapi => "no render node in /dev/dri".into(),
            _ => "no GPU found (no NVIDIA driver, no render node in /dev/dri)".into(),
        });
    }
    let why = why.join("; ");
    match mode {
        DecodeMode::Auto => {
            say(format!("{why}; decoding on the CPU"));
            Ok(None)
        }
        DecodeMode::Cuda => bail!("--decode cuda: {why}"),
        _ => bail!("--decode vaapi: {why}"),
    }
}

/// An NVIDIA driver is loaded: /dev/nvidiactl on Linux; on WSL2 there's only /dev/dxg, and libcuda comes from
/// the Windows driver under /usr/lib/wsl/lib.
fn nvidia_present() -> bool {
    Path::new("/dev/nvidiactl").exists() || Path::new("/usr/lib/wsl/lib/libcuda.so.1").exists()
}

/// Find ffmpeg and check once what it can do here, so per-file fallbacks don't rediscover it.
pub fn probe_ffmpeg(a: &Args) -> Result<ffmpeg::Ffmpeg> {
    let bin = resolve_ffmpeg(a.ffmpeg.clone(), &env)?;
    // the scale result of the last check, which is the chosen GPU's: picking stops at the first that works
    let scale_err = std::cell::RefCell::new(None);
    let hw = pick_hw(
        a.decode,
        a.device.clone(),
        &find_render_nodes(Path::new("/dev/dri")),
        nvidia_present(),
        &|hw| {
            if let Hw::Vaapi(node) = hw {
                std::fs::File::open(node).map_err(|e| e.to_string())?;
            }
            *scale_err.borrow_mut() = ffmpeg::gpu_check(&bin, hw)?.err();
            Ok(())
        },
    )?;
    let scale_err = scale_err.into_inner();
    let gpu_scale = hw.is_some() && scale_err.is_none();
    match (&hw, &scale_err) {
        (Some(h), None) => say(format!("decoding and scaling with {}", h.describe())),
        (Some(h), Some(e)) => {
            let scaler = h.scaler().split('=').next().unwrap_or_default();
            say(format!(
                "decoding with {}, scaling on the CPU: {scaler} doesn't work ({e})",
                h.describe()
            ));
            if matches!(h, Hw::Vaapi(_)) {
                say("  on Intel this usually means the free iHD driver build; intel-media-va-driver-non-free adds video processing");
            }
        }
        // auto already said why, ending in "decoding on the CPU"; forced GPU modes never get here
        (None, _) if a.decode == DecodeMode::Sw => say("decoding on the CPU"),
        (None, _) => {}
    }
    if matches!(hw, Some(Hw::Cuda(_))) {
        say("  CUDA support is experimental: please report how it goes");
    }
    let tonemapx = ffmpeg::has_filter(&bin, "tonemapx");
    if !tonemapx {
        say("warning: this ffmpeg has no tonemapx filter (jellyfin-ffmpeg does), so HDR thumbnails will look flat");
    }
    Ok(ffmpeg::Ffmpeg {
        bin,
        hw,
        gpu_scale,
        tonemapx,
        interval_ms: ffmpeg::DEFAULT_INTERVAL_MS,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn plex_data_order() {
        let none = vars(&[]);
        let envd = vars(&[("THUMBREEL_PLEX_DATA", "/env")]);
        assert_eq!(
            resolve_plex_data(Some("/flag".into()), &envd, &|_| true).unwrap(),
            PathBuf::from("/flag")
        );
        assert_eq!(
            resolve_plex_data(None, &envd, &|_| true).unwrap(),
            PathBuf::from("/env")
        );
        assert_eq!(
            resolve_plex_data(None, &none, &|_| true).unwrap(),
            PathBuf::from(PLEX_DATA_DIRS[0])
        );
        // only a dir with Preferences.xml in it counts
        let asked = std::cell::RefCell::new(Vec::new());
        let docker = |p: &Path| {
            asked.borrow_mut().push(p.to_path_buf());
            p == Path::new("/config/Library/Application Support/Plex Media Server/Preferences.xml")
        };
        assert_eq!(
            resolve_plex_data(None, &none, &docker).unwrap(),
            PathBuf::from(PLEX_DATA_DIRS[1])
        );
        assert_eq!(asked.borrow().len(), 2);
        assert!(asked
            .borrow()
            .iter()
            .all(|p| p.ends_with("Preferences.xml")));

        // Plex's own variable comes before the list
        let pms = vars(&[("PLEX_MEDIA_SERVER_APPLICATION_SUPPORT_DIR", "/srv/plex/AS")]);
        assert_eq!(
            resolve_plex_data(None, &pms, &|_| true).unwrap(),
            PathBuf::from("/srv/plex/AS/Plex Media Server")
        );
        // the list, in order, when nothing matches; the error names every candidate
        let e = resolve_plex_data(None, &pms, &|_| false)
            .unwrap_err()
            .to_string();
        let mut want = vec!["/srv/plex/AS/Plex Media Server"];
        want.extend(PLEX_DATA_DIRS);
        let lines: Vec<&str> = e.lines().skip(1).map(str::trim).collect();
        assert_eq!(lines, want, "{e}");
        let synology = |p: &Path| p.starts_with("/volume1/PlexMediaServer");
        assert_eq!(
            resolve_plex_data(None, &none, &synology).unwrap(),
            PathBuf::from("/volume1/PlexMediaServer/AppData/Plex Media Server")
        );
    }

    #[test]
    fn bif_prefs_behaviour_and_interval() {
        let prefs = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(id, _)| *id == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        // default server: nothing to say, 2 s
        let p = bif_prefs(&prefs(&[("GenerateBIFBehavior", "never")]), None);
        assert_eq!(
            p,
            BifPrefs {
                interval_ms: 2000,
                notes: vec![]
            }
        );
        let p = bif_prefs(&prefs(&[]), None);
        assert_eq!(
            p,
            BifPrefs {
                interval_ms: 2000,
                notes: vec![]
            }
        );

        // Plex generating too: warn, carry on
        let p = bif_prefs(
            &prefs(&[
                ("GenerateBIFBehavior", "scheduled"),
                ("GenerateBIFFrameInterval", "2"),
            ]),
            None,
        );
        assert_eq!(p.interval_ms, 2000);
        assert!(p.notes.len() == 1 && p.notes[0].contains("GenerateBIFBehavior=scheduled"));

        // a custom interval is used and mentioned
        let p = bif_prefs(&prefs(&[("GenerateBIFFrameInterval", "5")]), None);
        assert_eq!(p.interval_ms, 5000);
        assert_eq!(
            p.notes,
            vec!["previews: one frame every 5 s (GenerateBIFFrameInterval)"]
        );

        // out of range or junk: warn, use 2
        for bad in ["0", "61", "1.5", "x"] {
            let get = move |k: &str| (k == "GenerateBIFFrameInterval").then(|| bad.to_string());
            let p = bif_prefs(&get, None);
            assert_eq!(p.interval_ms, 2000, "{bad}");
            assert!(
                p.notes[0].starts_with("warning: GenerateBIFFrameInterval="),
                "{bad}"
            );
        }

        // the test override beats Plex's value
        let p = bif_prefs(
            &prefs(&[("GenerateBIFFrameInterval", "3")]),
            Some("5".into()),
        );
        assert_eq!(p.interval_ms, 5000);
        assert!(p.notes[0].contains("$THUMBREEL_TEST_INTERVAL_SECS"));
    }

    #[test]
    fn state_dir_order() {
        let all = vars(&[
            ("STATE_DIRECTORY", "/sd:/sd2"),
            ("XDG_STATE_HOME", "/xdg"),
            ("HOME", "/home/u"),
        ]);
        let xdg = vars(&[("XDG_STATE_HOME", "/xdg"), ("HOME", "/home/u")]);
        let home = vars(&[("XDG_STATE_HOME", "relative"), ("HOME", "/home/u")]);
        let r = |f: Option<&str>, g: &dyn Fn(&str) -> Option<String>| {
            resolve_state_dir(f.map(PathBuf::from), g).unwrap()
        };
        assert_eq!(r(Some("/f"), &all), PathBuf::from("/f"));
        assert_eq!(r(None, &all), PathBuf::from("/sd"));
        assert_eq!(r(None, &xdg), PathBuf::from("/xdg/thumbreel"));
        assert_eq!(
            r(None, &home),
            PathBuf::from("/home/u/.local/state/thumbreel")
        );
    }

    #[test]
    fn ffmpeg_lookup() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("thumbreel-ff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let ff = dir.join("bin/ffmpeg");
        std::fs::write(&ff, "").unwrap();
        std::fs::set_permissions(&ff, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("/nonexistent:{}", dir.join("bin").display());
        let on_path = vars(&[("PATH", path.as_str())]);
        assert_eq!(resolve_ffmpeg(None, &on_path).unwrap(), ff);
        let ff_s = ff.to_string_lossy().into_owned();
        let envd = vars(&[("THUMBREEL_FFMPEG", ff_s.as_str())]);
        assert_eq!(resolve_ffmpeg(None, &envd).unwrap(), ff);
        assert_eq!(resolve_ffmpeg(Some(ff.clone()), &vars(&[])).unwrap(), ff);
        assert!(resolve_ffmpeg(None, &vars(&[("PATH", "/nonexistent")])).is_err());
        assert!(resolve_ffmpeg(Some(dir.join("nope")), &on_path).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn render_nodes_in_order() {
        let dir = std::env::temp_dir().join(format!("thumbreel-dri-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["card0", "renderD129", "renderD128"] {
            std::fs::write(dir.join(n), "").unwrap();
        }
        let n = |x: &str| dir.join(x).to_string_lossy().into_owned();
        assert_eq!(
            find_render_nodes(&dir),
            vec![n("renderD128"), n("renderD129")]
        );
        assert!(find_render_nodes(&dir.join("missing")).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn gpu_choice() {
        use DecodeMode::*;
        let nodes = [
            "/dev/dri/renderD128".to_string(),
            "/dev/dri/renderD129".to_string(),
        ];
        let va = |d: &str| Some(Hw::Vaapi(d.into()));
        let cu = |i: &str| Some(Hw::Cuda(i.into()));
        // which candidates work, and which were tried
        let pick = |mode, flag: Option<&str>, nodes: &[String], nvidia, works: &[Hw]| {
            let tried = std::cell::RefCell::new(Vec::new());
            let r = pick_hw(mode, flag.map(Into::into), nodes, nvidia, &|hw| {
                tried.borrow_mut().push(hw.clone());
                if works.contains(hw) {
                    Ok(())
                } else {
                    Err("[error] broken".into())
                }
            });
            (r.map_err(|e| e.to_string()), tried.into_inner())
        };
        let all = [
            Hw::Cuda("0".into()),
            Hw::Vaapi(nodes[0].clone()),
            Hw::Vaapi(nodes[1].clone()),
        ];

        // auto: nvidia only, intel only, both (cuda wins), nvidia broken -> vaapi, nothing works -> CPU
        assert_eq!(pick(Auto, None, &[], true, &all).0, Ok(cu("0")));
        assert_eq!(pick(Auto, None, &nodes, false, &all).0, Ok(va(&nodes[0])));
        assert_eq!(pick(Auto, None, &nodes, true, &all).0, Ok(cu("0")));
        let (r, tried) = pick(Auto, None, &nodes, true, &all[1..]);
        assert_eq!(r, Ok(va(&nodes[0])));
        assert_eq!(tried, all[..2]);
        assert_eq!(pick(Auto, None, &nodes, true, &[]).0, Ok(None));
        assert_eq!(pick(Auto, None, &[], false, &all).0, Ok(None));

        // two render nodes, the first without VAAPI: the second is used
        let (r, tried) = pick(Vaapi, None, &nodes, true, &all[2..]);
        assert_eq!(r, Ok(va(&nodes[1])));
        assert_eq!(tried, all[1..]);

        // forced modes fail loudly, naming what was tried
        let (r, _) = pick(Vaapi, None, &nodes, false, &[]);
        let e = r.unwrap_err();
        assert!(
            e.starts_with("--decode vaapi:") && e.contains("renderD129") && e.contains("broken"),
            "{e}"
        );
        assert!(pick(Vaapi, None, &[], false, &all)
            .0
            .unwrap_err()
            .contains("no render node"));
        assert!(pick(Cuda, None, &nodes, true, &[])
            .0
            .unwrap_err()
            .contains("CUDA on GPU 0"));
        assert_eq!(pick(Cuda, None, &[], false, &all).0, Ok(cu("0")));

        // --device: a number is a CUDA index, a path a render node; each mode refuses the other kind
        assert_eq!(
            pick(Cuda, Some("1"), &[], false, &[Hw::Cuda("1".into())]).0,
            Ok(cu("1"))
        );
        assert_eq!(
            pick(Auto, Some("1"), &nodes, false, &[Hw::Cuda("1".into())]).0,
            Ok(cu("1"))
        );
        let (r, tried) = pick(Auto, Some("/dev/dri/renderD129"), &nodes, true, &all);
        assert_eq!((r, tried.len()), (Ok(va("/dev/dri/renderD129")), 1));
        assert!(pick(Cuda, Some("/dev/dri/renderD128"), &[], true, &all)
            .0
            .is_err());
        assert!(pick(Vaapi, Some("0"), &nodes, false, &all).0.is_err());

        // sw never looks
        assert_eq!(pick(Sw, None, &nodes, true, &all), (Ok(None), vec![]));
    }

    #[test]
    fn regenerate_takes_numeric_rating_keys_only() {
        assert_eq!(rating_key(" 20057 ").unwrap(), "20057");
        for bad in ["", "abc", "20057/../1", "1?x=2", "-5"] {
            assert!(rating_key(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn give_to_only_as_root() {
        assert_eq!(give_to(0, (998, 997)), Some((998, 997)));
        assert_eq!(give_to(0, (0, 0)), None);
        assert_eq!(give_to(998, (998, 997)), None);
        assert_eq!(give_to(1000, (998, 997)), None);
    }

    #[test]
    fn data_owner_prefers_media_localhost() {
        let d = Path::new("/pd");
        let stat = |have: &'static [(&'static str, (u32, u32))]| {
            move |p: &Path| {
                have.iter()
                    .find(|(q, _)| Path::new(q) == p)
                    .map(|&(_, o)| o)
            }
        };
        let both = stat(&[("/pd/Media/localhost", (1, 1)), ("/pd", (2, 2))]);
        assert_eq!(owner_of(d, &both), Some((1, 1)));
        assert_eq!(owner_of(d, &stat(&[("/pd", (2, 2))])), Some((2, 2)));
        assert_eq!(owner_of(d, &stat(&[])), None);
    }
}
