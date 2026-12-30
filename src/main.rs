//! thumbreel: generate Plex preview thumbnails (index-sd.bif) on the GPU.
//!
//! Output never names media: items are identified by ratingKey and part id only.

mod announce;
mod audit;
mod bif;
mod color;
mod config;
mod every;
mod ffmpeg;
mod hash;
mod job;
mod jpeg;
mod pathmap;
mod plex;
mod progress;
mod run;
mod state;
mod stop;

use anyhow::Result;
use color::Paint;
use plex::Plex;
use state::{Failed, Halted};
use std::io::Write;
use std::path::Path;
use std::time::Instant;

const NICE: i32 = 10;

pub(crate) fn say(s: impl AsRef<str>) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", Paint::auto().line(s.as_ref()));
    let _ = out.flush();
}

/// Fixed niceness for us and ffmpeg (which inherits it); never raises priority.
fn set_nice(n: i32) {
    unsafe {
        let cur = libc::getpriority(libc::PRIO_PROCESS as _, 0);
        if cur < n && libc::setpriority(libc::PRIO_PROCESS as _, 0, n) != 0 {
            say(format!("warning: could not set nice {n}"));
        }
    }
}

fn connect(url: &str, plex_data: &Path) -> Result<Plex> {
    let plex = Plex::new(url, plex::token(plex_data)?)?;
    if plex.plaintext_off_host() {
        say("warning: the token is sent in plaintext; use https:// with the server's plex.direct name");
    }
    Ok(plex)
}

/// Plex's preview settings: from the API, else Preferences.xml (absent there = Plex's default). Prints the notes.
fn bif_prefs(plex: &Plex, plex_data: &Path) -> config::BifPrefs {
    let api = plex.prefs().unwrap_or_else(|e| {
        say(format!(
            "warning: could not read Plex's settings ({e:#}); using Preferences.xml"
        ));
        Default::default()
    });
    let xml = std::fs::read_to_string(plex_data.join("Preferences.xml")).unwrap_or_default();
    let pref = |id: &str| api.get(id).cloned().or_else(|| plex::xml_attr(&xml, id));
    let p = config::bif_prefs(&pref, config::env("THUMBREEL_TEST_INTERVAL_SECS"));
    for n in &p.notes {
        say(n);
    }
    p
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            say(format!("fatal: {e:#}"));
            std::process::exit(1);
        }
    }
}

fn run() -> Result<i32> {
    let a = config::parse_args()?;
    // Plex has to read what we write (BIFs 0644, dirs 0755), whatever umask we were started with
    unsafe { libc::umask(0o022) };
    let plex_data = config::resolve_plex_data(a.plex_data.clone(), &config::env, &|p| p.is_file())?;
    let state_dir = config::resolve_state_dir(a.state_dir.clone(), &config::env)?;
    stop::install();
    if a.audit {
        // read-only and lock-free, so it can run next to a timer run
        set_nice(NICE);
        let plex = connect(&a.url, &plex_data)?;
        return audit::run(&plex, &plex_data, &a.sections, &a.path_map);
    }
    set_nice(NICE);
    if a.dry_run {
        // read-only too: no lock, and HALTED doesn't block it
        let started = Instant::now();
        let failed = Failed::load(state_dir.join("failed-parts"));
        let plex = connect(&a.url, &plex_data)?;
        bif_prefs(&plex, &plex_data);
        return run::dry_run(&a, &plex, &plex_data, &failed, started);
    }
    // None when the data dir can't be read: the token read below fails with a clearer message
    let owner =
        config::data_owner(&plex_data).and_then(|o| config::give_to(unsafe { libc::geteuid() }, o));
    match a.every {
        None => match real_run(&a, &plex_data, &state_dir, owner)? {
            every::Round::Ran(code) => Ok(code),
            every::Round::Halted(why) => anyhow::bail!(why),
        },
        Some(secs) => {
            say(format!("running every {secs}s until stopped"));
            Ok(every::every(
                secs,
                &mut || real_run(&a, &plex_data, &state_dir, owner),
                &mut || {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    stop::requested()
                },
                &|m| say(m),
            ))
        }
    }
}

/// One run that decodes and writes: what a timer starts, and one round of --every. Holds the lock throughout.
fn real_run(
    a: &config::Args,
    plex_data: &Path,
    state_dir: &Path,
    owner: Option<(u32, u32)>,
) -> Result<every::Round> {
    let started = Instant::now();
    let _lock = state::lock(state_dir)?;
    let halted = Halted::new(state_dir);
    if let Err(why) = halted.check() {
        return Ok(every::Round::Halted(format!("{why:#}")));
    }
    let failed = Failed::load(state_dir.join("failed-parts"));
    let mut ff = config::probe_ffmpeg(a)?;
    let plex = connect(&a.url, plex_data)?;
    ff.interval_ms = bif_prefs(&plex, plex_data).interval_ms;
    let env = job::Env {
        ff,
        plex_data: plex_data.to_path_buf(),
        regenerate: !a.regenerate.is_empty(),
        owner,
    };
    run::work(a, env, plex, &failed, &halted, started).map(every::Round::Ran)
}
