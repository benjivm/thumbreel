//! A run: find the parts to do, then either work through them with a pool of workers or, for a dry run, just
//! say what would happen to each.

use crate::announce::{self, Announcer, Ready};
use crate::color::Paint;
use crate::config::Args;
use crate::job::{self, Env, JobError, Outcome};
use crate::plex::{parts_of, Part, Plex, Scanned};
use crate::state::{Failed, Halted};
use crate::{progress, say, stop};
use anyhow::{bail, Context, Result};
use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Stats {
    generated: usize,
    existing: usize,
    failed: usize,
    transient: usize,
    interrupted: usize,
    replaced: usize,
    media_secs: f64,
    decode_secs: f64,
}

/// The parts this run works on: the --regenerate items, else everything Plex hasn't flagged.
fn targets(a: &Args, plex: &Plex, failed: &Failed) -> Result<VecDeque<Part>> {
    if a.regenerate.is_empty() {
        discover(a, plex, failed)
    } else {
        regenerate_targets(a, plex)
    }
}

/// Counts and logs a part that didn't make it (anything but a stop).
fn settle_err(st: &mut Stats, failed: &Failed, part: &Part, log: &dyn Fn(String), e: JobError) {
    let c = Paint::auto();
    match e {
        JobError::Interrupted => {}
        JobError::PlexIgnoredBif => {
            st.failed += 1;
            log(format!("{} {e}", c.on("1;31", "FATAL:")));
        }
        JobError::Transient(_) => {
            st.transient += 1;
            log(format!("{} {e}", c.yellow("skipped:")));
        }
        JobError::Failed(_) => {
            st.failed += 1;
            failed.add(part);
            log(format!("{} {e}", c.on("1;31", "FAILED:")));
        }
    }
}

/// A non-zero count of something bad stands out; zero stays plain.
fn bad(n: usize, what: &str) -> String {
    let s = format!("{n} {what}");
    if n > 0 {
        Paint::auto().red(s)
    } else {
        s
    }
}

/// Decode, write and announce every target with `a.workers` workers. Returns the exit code.
pub fn work(
    a: &Args,
    env: Env,
    plex: Plex,
    failed: &Failed,
    halted: &Halted,
    started: Instant,
) -> Result<i32> {
    let queue = targets(a, &plex, failed)?;
    let total = queue.len();
    let workers = a.workers.min(total.max(1));
    let progress = progress::Progress::new(total, queue.iter().map(|p| p.size).sum());
    let queue = Mutex::new(queue.into_iter().enumerate().collect::<VecDeque<_>>());
    let stats = Mutex::new(Stats::default());
    let abort = AtomicBool::new(false);
    let working = AtomicBool::new(true);
    // bounded: with Plex broken, at most about 2 x workers BIFs get written before the timeout stops the run
    let (tx, rx) = std::sync::mpsc::sync_channel::<Ready>(workers);

    std::thread::scope(|s| {
        {
            let (progress, working) = (&progress, &working);
            // short sleeps so the run isn't held up at exit
            s.spawn(move || {
                let mut last = Instant::now();
                while working.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(250));
                    if last.elapsed() >= progress::INTERVAL {
                        say(progress.line());
                        last = Instant::now();
                    }
                }
            });
        }
        let announcer = {
            let (plex, stats, abort) = (&plex, &stats, &abort);
            let timeout = Duration::from_secs(a.analyze_timeout);
            s.spawn(move || {
                let announcer = Announcer {
                    plex,
                    poll: announce::POLL,
                    timeout,
                    cap: workers,
                    abort,
                };
                announcer.run(rx, &mut |r, res| {
                    let c = Paint::auto();
                    let log = |m: String| say(format!("{}: {m}", c.dim(&r.tag)));
                    let mut st = stats.lock().unwrap();
                    match (res, r.outcome) {
                        (Ok(secs), Outcome::Generated { replaced, .. }) => {
                            st.generated += 1;
                            st.replaced += usize::from(replaced);
                            log(format!("{} after {secs:.0}s", c.green("flag set")));
                        }
                        (Ok(secs), Outcome::Existing) => {
                            st.existing += 1;
                            log(format!("{} flag set after {secs:.0}s", c.green("existing")));
                        }
                        (Err(JobError::Interrupted), _) => {
                            st.interrupted += 1;
                            log(c.yellow("not analyzed (stopped); the next run will analyze it"));
                        }
                        (Err(e), _) => settle_err(&mut st, failed, &r.part, &log, e),
                    }
                });
            })
        };
        let handles: Vec<_> = (1..=workers)
            .map(|w| {
                let (env, queue, stats, abort, progress) = (&env, &queue, &stats, &abort, &progress);
                let tx = tx.clone();
                s.spawn(move || loop {
                    if stop::requested() || abort.load(Ordering::SeqCst) {
                        return;
                    }
                    let Some((i, part)) = queue.lock().unwrap().pop_front() else {
                        return;
                    };
                    let tag = format!("[w{w} {}/{total}] {}", i + 1, part.describe());
                    let c = Paint::auto();
                    let log = |m: String| say(format!("{}: {m}", c.dim(&tag)));
                    let frames = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    progress.begin(w, &part, frames.clone(), job::expected_frames(&part, env.ff.interval_ms));
                    let res = job::process(env, w, &part, &frames, &log);
                    // any failure seen after a stop request is the stop, not a real error
                    let res = match res {
                        Err(_) if stop::requested() => Err(JobError::Interrupted),
                        r => r,
                    };
                    progress.end(
                        w,
                        &part,
                        matches!(res, Err(JobError::Failed(_))),
                        matches!(res, Err(JobError::Interrupted)),
                    );
                    match res {
                        Ok(outcome) => {
                            if let Outcome::Generated {
                                frames,
                                ref mode,
                                secs,
                                replaced,
                            } = outcome
                            {
                                let media = part.duration_ms.unwrap_or(0) as f64 / 1000.0;
                                {
                                    let mut st = stats.lock().unwrap();
                                    st.media_secs += media;
                                    st.decode_secs += secs;
                                }
                                let speed = if secs > 0.0 { media / secs } else { 0.0 };
                                let wrote = if replaced {
                                    "replaced the old BIF"
                                } else {
                                    "written"
                                };
                                log(format!(
                                    "{} {mode} {frames} frames in {secs:.0}s ({speed:.1}x), {wrote}",
                                    c.green("generated")
                                ));
                            }
                            // blocks while the announcer is full, which holds this worker back too
                            let _ = tx.send(Ready { part, tag, outcome });
                        }
                        Err(JobError::Interrupted) => {
                            stats.lock().unwrap().interrupted += 1;
                            log(c.yellow("interrupted; will redo next run"));
                        }
                        Err(e) => settle_err(&mut stats.lock().unwrap(), failed, &part, &log, e),
                    }
                })
            })
            .collect();
        // the announcer finishes once every worker has dropped its sender
        drop(tx);
        for h in handles {
            let _ = h.join();
        }
        let _ = announcer.join();
        working.store(false, Ordering::SeqCst);
    });

    let st = stats.into_inner().unwrap();
    let left = queue.into_inner().unwrap().len();
    let el = started.elapsed().as_secs_f64();
    let c = Paint::auto();
    let speed = if st.decode_secs > 0.0 {
        st.media_secs / st.decode_secs
    } else {
        0.0
    };
    say(format!(
        "{} {} generated, {} existing analyzed, {}, {} skipped (transient), {left} not started; \
         {el:.0}s wall, {speed:.1}x realtime per job",
        c.bold("done:"),
        c.green(st.generated.to_string()),
        st.existing,
        bad(st.failed, "failed"),
        st.transient
    ));
    if st.replaced > 0 {
        // Plex caches a BIF's index; after a replace it reads the new file with the old offsets (broken thumbnails)
        say(c.yellow(format!(
            "{} BIF(s) replaced: restart Plex Media Server so it stops serving the cached old index",
            st.replaced
        )));
    }
    if stop::requested() {
        say(c.yellow(format!(
            "stopped by signal; {} job(s) interrupted and cleaned up",
            st.interrupted
        )));
        return Ok(130);
    }
    if abort.load(Ordering::SeqCst) {
        say("");
        say("!!! STOPPED: Plex did not mark a part as having previews after analyze.");
        say("!!! The BIF location, hash or Analyze behaviour may have changed in a Plex update.");
        say("!!! Not continuing. Check one item by hand before running again.");
        if halted.set().is_ok() {
            say(format!(
                "!!! Further runs are blocked until you delete {}",
                halted.path().display()
            ));
        }
        return Ok(2);
    }
    // per-part failures are in the log summary and failed-parts; a non-zero exit here would just leave the
    // unit showing failed until the next run because of one bad file
    Ok(0)
}

/// --dry-run: find the targets, then hash each and look for a BIF at its bundle path. Decodes, writes and
/// analyzes nothing. Returns the exit code.
pub fn dry_run(
    a: &Args,
    plex: &Plex,
    plex_data: &std::path::Path,
    failed: &Failed,
    started: Instant,
) -> Result<i32> {
    let queue = targets(a, plex, failed)?;
    let regenerate = !a.regenerate.is_empty();
    let total = queue.len();
    let c = Paint::auto();
    let (mut would_generate, mut would_analyze, mut failed_checks, mut interrupted) = (0, 0, 0, 0);
    for (i, part) in queue.iter().enumerate() {
        if stop::requested() {
            break;
        }
        let tag = format!("[w1 {}/{total}] {}", i + 1, part.describe());
        let log = |m: String| say(format!("{}: {m}", c.dim(&tag)));
        let res = job::locate(plex_data, part).and_then(|l| {
            let exists = l.target.exists();
            if exists && !regenerate {
                job::check_existing(&l)?;
            }
            Ok(exists)
        });
        match res {
            Ok(exists) if regenerate => {
                would_generate += 1;
                log(if exists {
                    "would regenerate, replacing the existing BIF"
                } else {
                    "would generate (no BIF yet)"
                }
                .into());
            }
            Ok(true) => {
                would_analyze += 1;
                log("BIF already at bundle path; would analyze".into());
            }
            Ok(false) => {
                would_generate += 1;
                log("would generate".into());
            }
            Err(_) if stop::requested() => {
                interrupted += 1;
                log(c.yellow("interrupted; will redo next run"));
            }
            Err(e @ JobError::Transient(_)) => log(format!("{} {e}", c.yellow("skipped:"))),
            Err(e) => {
                failed_checks += 1;
                log(format!("{} {e}", c.on("1;31", "FAILED:")));
            }
        }
    }
    let el = started.elapsed().as_secs_f64();
    say(format!(
        "{} {would_generate} would generate, {would_analyze} already have a BIF (would analyze), {}; {el:.0}s",
        c.bold("dry run:"),
        bad(failed_checks, "failed checks")
    ));
    if stop::requested() {
        say(c.yellow(format!(
            "stopped by signal; {interrupted} job(s) interrupted and cleaned up"
        )));
        return Ok(130);
    }
    Ok(0)
}

/// Every part Plex hasn't flagged as having previews (minus known failures), up to --limit.
fn discover(a: &Args, plex: &Plex, failed: &Failed) -> Result<VecDeque<Part>> {
    let mut queue: VecDeque<Part> = VecDeque::new();
    let (mut listed, mut flagged_in_listing, mut skipped_failed, mut no_file) = (0, 0, 0, 0);
    let details = Cell::new(0);
    let limit = a.limit.unwrap_or(usize::MAX);
    // the listing may omit the flag (and streams); the item's own record is authoritative
    let needs_detail = |ps: &[Part]| {
        let unflagged = ps.iter().any(|p| !p.has_sd);
        details.set(details.get() + usize::from(unflagged));
        unflagged
    };
    plex.scan(&a.sections, &needs_detail, &mut |s| {
        match s {
            Scanned::Listed(ps) => {
                listed += ps.len();
                flagged_in_listing += ps.iter().filter(|p| p.has_sd).count();
            }
            Scanned::Part(mut p) => {
                if p.has_sd {
                    // flagged in its own record
                } else if p.file.is_empty() {
                    no_file += 1;
                } else if failed.contains(&p) {
                    skipped_failed += 1;
                } else {
                    p.file = a.path_map.apply(&p.file);
                    queue.push_back(p);
                    if queue.len() >= limit {
                        return ControlFlow::Break(());
                    }
                }
            }
        }
        ControlFlow::Continue(())
    })?;
    say(format!(
        "{} {} part(s) to do{}; listed {listed} parts ({flagged_in_listing} flagged in listing), {} detail fetches, \
         {skipped_failed} previously failed skipped, {no_file} without a file path",
        Paint::auto().bold("found"),
        queue.len(),
        if queue.len() >= limit { " (limit reached)" } else { "" },
        details.get(),
    ));
    Ok(queue)
}

/// --regenerate: every part of the given items, flagged or not.
fn regenerate_targets(a: &Args, plex: &Plex) -> Result<VecDeque<Part>> {
    let mut queue = VecDeque::new();
    let mut seen = HashSet::new();
    for rk in &a.regenerate {
        let meta = plex
            .item(rk)
            .with_context(|| format!("--regenerate {rk}"))?;
        let parts = parts_of(&meta);
        if parts.is_empty() {
            bail!("--regenerate {rk}: item has no media parts (a show or season? use an episode's ratingKey)");
        }
        for mut p in parts {
            if p.file.is_empty() {
                say(format!(
                    "rk={rk} part={}: no file path, skipping",
                    p.part_id
                ));
            } else if seen.insert(p.part_id) {
                p.file = a.path_map.apply(&p.file);
                queue.push_back(p);
            }
        }
    }
    say(format!(
        "regenerating {} part(s) of {} item(s)",
        queue.len(),
        a.regenerate.len()
    ));
    Ok(queue)
}
