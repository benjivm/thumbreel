//! `--every SECS`: one run, a pause, another run, until a signal arrives. For containers, where there's no timer.

use anyhow::Result;

/// How one round ended.
pub enum Round {
    /// it ran; the exit code a single run would have had
    Ran(i32),
    /// `HALTED` is there, so it didn't run (the message says why)
    Halted(String),
}

/// Calls `round` every `secs` seconds (counted from the end of the previous round), sleeping through `tick`,
/// which sleeps one second and returns whether a stop was requested. Returns only on a stop: 130.
///
/// A round that errors (Plex down, another run holding the lock, ...) is logged and retried next time. `HALTED`
/// is logged once, then checked again quietly every round, so deleting it resumes the loop without a restart.
pub fn every(
    secs: u64,
    round: &mut dyn FnMut() -> Result<Round>,
    tick: &mut dyn FnMut() -> bool,
    log: &dyn Fn(String),
) -> i32 {
    let mut halted_logged = false;
    loop {
        match round() {
            Ok(Round::Ran(130)) => return 130,
            Ok(Round::Ran(_)) => halted_logged = false,
            Ok(Round::Halted(why)) => {
                if !halted_logged {
                    log(format!("{why}. Checking again every {secs}s"));
                    halted_logged = true;
                }
            }
            Err(e) => log(format!("error: {e:#}; next try in {secs}s")),
        }
        for _ in 0..secs.max(1) {
            if tick() {
                return 130;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::cell::{Cell, RefCell};

    /// Runs the loop over scripted rounds; the stop arrives during the sleep after the last one.
    fn drive(secs: u64, script: Vec<Result<Round>>) -> (i32, usize, u64, Vec<String>) {
        let rounds = script.len();
        let script = RefCell::new(script.into_iter());
        let ran = Cell::new(0);
        let ticks = Cell::new(0u64);
        let logs = RefCell::new(Vec::new());
        let code = every(
            secs,
            &mut || {
                ran.set(ran.get() + 1);
                script.borrow_mut().next().expect("ran past the script")
            },
            &mut || {
                ticks.set(ticks.get() + 1);
                ran.get() == rounds && ticks.get() > (rounds as u64 - 1) * secs.max(1)
            },
            &|m| logs.borrow_mut().push(m),
        );
        (code, ran.get(), ticks.get(), logs.into_inner())
    }

    #[test]
    fn rounds_are_spaced_by_secs_and_a_stop_ends_with_130() {
        let (code, ran, ticks, logs) = drive(3, vec![Ok(Round::Ran(0)), Ok(Round::Ran(0))]);
        assert_eq!((code, ran), (130, 2));
        // 3 one-second ticks between the rounds, then the first tick after the second one sees the stop
        assert_eq!(ticks, 4);
        assert!(logs.is_empty());
    }

    #[test]
    fn a_round_stopped_by_signal_returns_at_once() {
        let ran = Cell::new(0);
        let code = every(
            300,
            &mut || {
                ran.set(ran.get() + 1);
                Ok(Round::Ran(130))
            },
            &mut || panic!("must not sleep after a stopped round"),
            &|_| {},
        );
        assert_eq!((code, ran.get()), (130, 1));
    }

    #[test]
    fn errors_are_logged_and_retried() {
        let (code, ran, _, logs) = drive(
            1,
            vec![
                Err(anyhow!("another thumbreel run is active")),
                Ok(Round::Ran(2)),
                Ok(Round::Ran(0)),
            ],
        );
        assert_eq!((code, ran), (130, 3));
        assert_eq!(
            logs,
            vec!["error: another thumbreel run is active; next try in 1s"]
        );
    }

    #[test]
    fn halted_is_logged_once_and_rechecked_every_round() {
        let h = || Ok(Round::Halted("HALTED".into()));
        let (code, ran, _, logs) = drive(
            2,
            vec![h(), h(), h(), Ok(Round::Ran(0)), h(), Ok(Round::Ran(0))],
        );
        assert_eq!((code, ran), (130, 6));
        // once for the first stretch, once more after it was cleared and came back
        assert_eq!(logs, vec!["HALTED. Checking again every 2s"; 2]);
    }
}
