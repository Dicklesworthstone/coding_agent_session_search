//! A terminal deadline for work that must retain its caller's ownership.
//!
//! Database work stays on the caller thread. Only the timer runs elsewhere;
//! completion and unwinding disarm and join it before returning. A timeout
//! ends the process instead of returning while an uninterruptible database
//! future still owns storage resources or could resume writing later.
//!
//! The crate's own unit tests run thousands of tests in one process, where an
//! exit would end every test after this one without naming any of them. A
//! unit-test build (`cfg(test)`) therefore reports a timeout to the test that
//! owns the work: the timer prints the diagnostic with that test's name, and
//! the owner panics with it once its work has returned, so the work still
//! finishes first. The child process of a test that checks the real exit
//! exits as every other build does: see `UNIT_TEST_CHILDREN_THAT_EXIT`.

use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DIAGNOSTIC_REPORT_BUDGET: Duration = Duration::from_millis(50);

/// In a unit-test build, a timeout exits the process (as every other build
/// does) only in the child process of a test that checks that exit, which
/// sets one of these variables: the gh515 ownership test in `indexer::tests`.
#[cfg(test)]
const UNIT_TEST_CHILDREN_THAT_EXIT: &[&str] = &["CASS_TEST_GH515_CHECKPOINT_CHILD"];

fn abort_with_diagnostic(timeout_diagnostic: String) -> ! {
    // stderr can itself be held by the blocked owner or connected to a full
    // pipe. Reporting is best-effort after the timeout has already won; this
    // terminal scope never returns or lets its reporter escape the process.
    thread::scope(|scope| {
        let (sent, received) = std::sync::mpsc::sync_channel(1);
        let _reporter = thread::Builder::new()
            .name("cass-checkpoint-timeout-report".into())
            .spawn_scoped(scope, move || {
                let _ = writeln!(io::stderr(), "{timeout_diagnostic}");
                let _ = sent.send(());
            });
        let _ = received.recv_timeout(DIAGNOSTIC_REPORT_BUDGET);
        std::process::exit(70);
    })
}

struct Completion {
    disarmed: Mutex<bool>,
    wake: Condvar,
    /// The diagnostic of a timeout reported to its owner (unit tests only).
    #[cfg(test)]
    timed_out: Mutex<Option<String>>,
}

struct Deadline {
    completion: Arc<Completion>,
    thread: Option<JoinHandle<()>>,
}

impl Deadline {
    fn start(timeout: Duration, timeout_diagnostic: String) -> io::Result<Self> {
        let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "checkpoint deadline is out of range",
            )
        })?;
        let completion = Arc::new(Completion {
            disarmed: Mutex::new(false),
            wake: Condvar::new(),
            #[cfg(test)]
            timed_out: Mutex::new(None),
        });
        #[cfg(test)]
        let owner = thread::current()
            .name()
            .unwrap_or("an unnamed thread")
            .to_owned();
        let observer = Arc::clone(&completion);
        let thread = thread::Builder::new()
            .name("cass-checkpoint-deadline".into())
            .spawn(move || {
                let mut disarmed = observer
                    .disarmed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while !*disarmed {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        // Once the timer wins, the caller's Drop joins this
                        // thread and cannot return a late success before exit.
                        drop(disarmed);
                        #[cfg(test)]
                        {
                        if !UNIT_TEST_CHILDREN_THAT_EXIT
                            .iter()
                            .any(|name| dotenvy::var(name).is_ok())
                        {
                            // Direct stderr, not the test's captured output:
                            // a test whose work never returns is still named.
                            let _ = writeln!(
                                io::stderr(),
                                "{timeout_diagnostic}\ncheckpoint deadline exceeded in unit test {owner}; it fails once its work returns"
                            );
                            *observer
                                .timed_out
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                Some(timeout_diagnostic);
                            return;
                        }
                        }
                        abort_with_diagnostic(timeout_diagnostic);
                    }
                    let (next, _) = observer
                        .wake
                        .wait_timeout(disarmed, remaining)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    disarmed = next;
                }
            })?;
        Ok(Self {
            completion,
            thread: Some(thread),
        })
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        {
            let mut disarmed = self
                .completion
                .disarmed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *disarmed = true;
            self.completion.wake.notify_one();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Run `work` on this thread under a terminal deadline. The closure need not
/// be `Send`: thread-affine connections and their cleanup stay with the owner.
/// Timer creation errors prevent work from starting. The diagnostic must be a
/// preformatted single line; timeout attempts stderr reporting for at most
/// 50 milliseconds, then exits 70 even if diagnostic output is blocked. In a
/// unit-test build, other than a child process that checks the exit, a
/// timeout panics here with the diagnostic after `work` returns.
pub(super) fn run<T>(
    timeout: Duration,
    timeout_diagnostic: String,
    work: impl FnOnce() -> T,
) -> io::Result<T> {
    let deadline = Deadline::start(timeout, timeout_diagnostic)?;
    #[cfg(test)]
    let completion = Arc::clone(&deadline.completion);
    let result = work();
    // Joins the timer: after this, it has either been disarmed or fired.
    drop(deadline);
    #[cfg(test)]
    {
        if let Some(diagnostic) = completion
            .timed_out
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            panic!("checkpoint deadline exceeded: {diagnostic}");
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// uzbn5: one process runs the whole unit-test suite, so a deadline that
    /// fires inside a test must fail that test, not end the process.
    #[test]
    fn a_unit_test_timeout_fails_its_own_test_and_the_process_goes_on() {
        let owner = thread::current().id();
        let finished = std::cell::Cell::new(false);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(
                Duration::from_millis(20),
                "planted deadline diagnostic".to_owned(),
                || {
                    assert_eq!(thread::current().id(), owner);
                    thread::sleep(Duration::from_millis(300));
                    finished.set(true);
                    7
                },
            )
        }));
        assert!(
            finished.get(),
            "the work must finish before its owner hears of the timeout"
        );
        let panic = match outcome {
            Ok(result) => panic!("a timed-out run returned {result:?}"),
            Err(panic) => panic,
        };
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(
            message.contains("planted deadline diagnostic"),
            "the failure must carry the diagnostic: {message:?}"
        );
        // The process is still here, and its next deadline works as before.
        assert_eq!(
            run(Duration::from_secs(60), "unused".to_owned(), || 8).unwrap(),
            8
        );
    }
}
