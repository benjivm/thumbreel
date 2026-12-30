//! One thread tells Plex about finished BIFs: it asks Plex to analyze each part, then polls all pending parts
//! until Plex flags them, while the workers move on to their next files.

use crate::job::{JobError, Outcome};
use crate::plex::{parts_of, Part, Plex};
use crate::stop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How often pending parts are checked for the flag.
pub const POLL: Duration = Duration::from_secs(3);

/// A part whose BIF is in place, waiting for Plex.
pub struct Ready {
    pub part: Part,
    /// the worker's log prefix for this part
    pub tag: String,
    pub outcome: Outcome,
}

pub struct Announcer<'a> {
    pub plex: &'a Plex,
    pub poll: Duration,
    /// a part not flagged this long after its analyze means Plex ignored the BIF
    pub timeout: Duration,
    /// at most this many analyzes in flight; more would queue up in Plex and look like timeouts
    pub cap: usize,
    /// set on a timeout; workers stop taking new parts
    pub abort: &'a AtomicBool,
}

struct Pending {
    ready: Ready,
    since: Instant,
}

impl Announcer<'_> {
    /// Runs until every sender is dropped and every part is settled. `done` gets each part with the seconds
    /// from analyze to flag, or why it wasn't flagged. After a stop or an abort the remaining parts settle as
    /// Interrupted without further requests: their BIFs are in place and the next run analyzes them.
    pub fn run(&self, rx: Receiver<Ready>, done: &mut dyn FnMut(Ready, Result<f64, JobError>)) {
        let tick = self.poll.min(Duration::from_millis(200));
        let mut pending: Vec<Pending> = Vec::new();
        let mut open = true;
        let mut last_poll = Instant::now();
        while (open || !pending.is_empty()) && !self.halted() {
            if open && pending.len() < self.cap {
                match rx.recv_timeout(tick) {
                    Ok(ready) => match self.plex.analyze(&ready.part.rating_key) {
                        Ok(()) => pending.push(Pending {
                            ready,
                            since: Instant::now(),
                        }),
                        Err(e) => done(
                            ready,
                            Err(JobError::Transient(format!(
                                "analyze request failed: {e:#}; the next run will retry"
                            ))),
                        ),
                    },
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => open = false,
                }
            } else {
                std::thread::sleep(tick);
            }
            if !pending.is_empty() && last_poll.elapsed() >= self.poll {
                last_poll = Instant::now();
                self.poll_round(&mut pending, done);
            }
        }
        for p in pending {
            done(p.ready, Err(JobError::Interrupted));
        }
        // workers finish their current part after a stop or abort; settle whatever they still hand over
        for ready in rx {
            done(ready, Err(JobError::Interrupted));
        }
    }

    fn halted(&self) -> bool {
        stop::requested() || self.abort.load(Ordering::SeqCst)
    }

    /// One item fetch per rating key, then time out whatever is still unflagged.
    fn poll_round(
        &self,
        pending: &mut Vec<Pending>,
        done: &mut dyn FnMut(Ready, Result<f64, JobError>),
    ) {
        let mut keys: Vec<String> = pending
            .iter()
            .map(|p| p.ready.part.rating_key.clone())
            .collect();
        keys.sort();
        keys.dedup();
        for rk in keys {
            if self.halted() {
                return;
            }
            let res = self.plex.item(&rk).map(|meta| {
                parts_of(&meta)
                    .into_iter()
                    .filter(|p| p.has_sd)
                    .map(|p| p.part_id)
                    .collect::<Vec<_>>()
            });
            let (this, rest) = std::mem::take(pending)
                .into_iter()
                .partition::<Vec<_>, _>(|p| p.ready.part.rating_key == rk);
            *pending = rest;
            for p in this {
                match &res {
                    Ok(flagged) if flagged.contains(&p.ready.part.part_id) => {
                        let secs = p.since.elapsed().as_secs_f64();
                        done(p.ready, Ok(secs));
                    }
                    Ok(_) => pending.push(p),
                    Err(e) => done(
                        p.ready,
                        Err(JobError::Transient(format!(
                            "checking the preview flag failed: {e:#}; the next run will retry"
                        ))),
                    ),
                }
            }
        }
        let (late, rest) = std::mem::take(pending)
            .into_iter()
            .partition::<Vec<_>, _>(|p| p.since.elapsed() > self.timeout);
        *pending = rest;
        for p in late {
            self.abort.store(true, Ordering::SeqCst);
            done(p.ready, Err(JobError::PlexIgnoredBif));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plex::fake;
    use std::sync::{Arc, Mutex};

    fn ready(rk: &str, part_id: u64) -> Ready {
        let part = parts_of(&serde_json::json!({
            "ratingKey": rk, "Media": [{"Part": [{"id": part_id, "file": "/m.mkv"}]}]
        }))
        .remove(0);
        Ready {
            part,
            tag: format!("rk={rk}"),
            outcome: Outcome::Existing,
        }
    }

    /// Plex flags rk `flag_rk` after `flag_after` item fetches; never flags anything else. Logs every request.
    fn plex(flag_rk: &'static str, flag_after: usize) -> (Plex, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        let fetches = Mutex::new(0);
        let url = fake::serve(move |method, path, _| {
            l.lock().unwrap().push(format!("{method} {path}"));
            let rk = path.strip_prefix("/library/metadata/")?;
            if let Some(rk) = rk.strip_suffix("/analyze") {
                // "bad" items refuse analyze
                return (method == "PUT" && rk != "bad").then(String::new);
            }
            let flagged = rk == flag_rk && {
                let mut n = fetches.lock().unwrap();
                *n += 1;
                *n > flag_after
            };
            let indexes = if flagged { r#","indexes":"sd""# } else { "" };
            Some(format!(
                r#"{{"MediaContainer":{{"Metadata":[{{"ratingKey":"{rk}","Media":[{{"Part":[{{"id":5{indexes}}}]}}]}}]}}}}"#
            ))
        });
        (Plex::new(&url, "t".into()).unwrap(), log)
    }

    fn run(
        plex: &Plex,
        timeout_ms: u64,
        cap: usize,
        abort: &AtomicBool,
        parts: Vec<Ready>,
    ) -> Vec<(String, Result<f64, String>)> {
        let (tx, rx) = std::sync::mpsc::sync_channel(parts.len());
        for r in parts {
            tx.send(r).unwrap();
        }
        drop(tx);
        let mut out = Vec::new();
        Announcer {
            plex,
            poll: Duration::from_millis(30),
            timeout: Duration::from_millis(timeout_ms),
            cap,
            abort,
        }
        .run(rx, &mut |r, res| {
            out.push((
                r.part.rating_key,
                res.map_err(|e| match e {
                    JobError::Interrupted => "interrupted".into(),
                    JobError::PlexIgnoredBif => "ignored".into(),
                    e => e.to_string(),
                }),
            ))
        });
        out
    }

    #[test]
    fn late_flag_is_waited_for() {
        let (plex, log) = plex("1", 3);
        let abort = AtomicBool::new(false);
        let out = run(&plex, 5_000, 2, &abort, vec![ready("1", 5)]);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].1, Ok(s) if s > 0.05), "{out:?}");
        assert!(!abort.load(Ordering::SeqCst));
        let log = log.lock().unwrap();
        assert_eq!(log[0], "PUT /library/metadata/1/analyze");
        assert_eq!(
            log.iter()
                .filter(|l| *l == "GET /library/metadata/1")
                .count(),
            4
        );
    }

    /// rk 1 is never flagged: it times out and aborts; rk 2 waited behind the cap, so it's never analyzed.
    #[test]
    fn missing_flag_aborts_and_spares_the_queue() {
        let (plex, log) = plex("none", 0);
        let abort = AtomicBool::new(false);
        let out = run(&plex, 200, 1, &abort, vec![ready("1", 5), ready("2", 5)]);
        assert_eq!(
            out.iter()
                .map(|(rk, r)| format!(
                    "{rk} {}",
                    r.as_ref().map_or_else(|e| e.clone(), |_| "ok".into())
                ))
                .collect::<Vec<_>>(),
            ["1 ignored", "2 interrupted"]
        );
        assert!(abort.load(Ordering::SeqCst));
        assert!(!log
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("/metadata/2")));
    }

    /// An analyze error is transient and doesn't hold up the other part.
    #[test]
    fn several_pending_and_transient_errors() {
        let (plex, _) = plex("1", 1);
        let abort = AtomicBool::new(false);
        let out = run(
            &plex,
            5_000,
            2,
            &abort,
            vec![ready("1", 5), ready("bad", 5)],
        );
        assert_eq!(out.len(), 2);
        assert!(
            matches!(&out[0], (rk, Err(e)) if rk == "bad" && e.contains("analyze request failed")),
            "{out:?}"
        );
        assert!(matches!(&out[1], (rk, Ok(_)) if rk == "1"), "{out:?}");
        assert!(!abort.load(Ordering::SeqCst));
    }
}
