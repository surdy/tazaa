//! Running a source's commands under the deadline of the check they belong to.
//!
//! The refresh sets a deadline on the thread that runs a source's `check`;
//! every command started through [`super::run`] on that thread is killed,
//! together with anything it spawned, once the deadline passes. Keeping the
//! deadline thread-local means sources call `run(program, args)` without
//! threading a timeout through their own code. A source that starts commands
//! from threads of its own does not inherit the deadline; the refresh's
//! watchdog still records it as timed out, but cannot kill those commands.
//!
//! The same groups keep the terminal's Ctrl-C from reaching the commands, so
//! a refresh calls [`stop_on_signal`] first: every group still running is
//! listed in [`GROUPS`], and SIGINT, SIGTERM or SIGHUP kills them all before
//! tazaa itself dies of that signal.

use std::cell::Cell;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

thread_local! {
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
    static TIMED_OUT: Cell<bool> = const { Cell::new(false) };
}

/// Run `f` with commands limited to `deadline`. Also says whether any command
/// had to be stopped, so a source that swallows the error is still recorded
/// as timed out.
pub(crate) fn with_deadline<T>(deadline: Instant, f: impl FnOnce() -> T) -> (T, bool) {
    DEADLINE.set(Some(deadline));
    TIMED_OUT.set(false);
    let result = f();
    DEADLINE.set(None);
    (result, TIMED_OUT.replace(false))
}

/// Run `f`, an optional step whose failure the caller shrugs off, with its
/// commands stopped `margin` before the thread's deadline, and without a
/// stop counting as the whole check timing out. The margin leaves time to
/// finish the check, so what was found before the step is still reported.
pub(crate) fn optional<T>(margin: Duration, f: impl FnOnce() -> T) -> T {
    let deadline = DEADLINE.get();
    let timed_out = TIMED_OUT.get();
    if let Some(deadline) = deadline {
        let earlier = deadline.checked_sub(margin).unwrap_or(deadline);
        DEADLINE.set(Some(earlier));
    }
    let result = f();
    DEADLINE.set(deadline);
    TIMED_OUT.set(timed_out);
    result
}

/// The process group of every command started by [`capture`] that may still
/// be running. A command is spawned while holding the lock, so a signal never
/// falls between its spawn and its listing; the signal thread keeps the lock
/// until the process dies, so nothing is started after the kill.
static GROUPS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

fn groups() -> MutexGuard<'static, Vec<i32>> {
    GROUPS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Removes a group from [`GROUPS`] when its command is done with. That is
/// after the leader is reaped and its output collected, so helpers that
/// still hold the output open are killed too; their membership keeps the
/// group id from being reused meanwhile.
struct Listed(i32);

impl Drop for Listed {
    fn drop(&mut self) {
        groups().retain(|&g| g != self.0);
    }
}

/// The signals that stop a refresh: Ctrl-C, `systemctl stop`, a closed
/// terminal.
const STOP_SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// Kill every running command's group when tazaa is told to stop, then die
/// of the same signal, so the shell reports 130 for Ctrl-C and systemd sees
/// a clean stop. The refresh lock is an `flock`, released by the kernel as
/// the process dies.
///
/// Must be called before any other thread exists: the signals are blocked
/// here, every later thread inherits that, and one thread of its own waits
/// for them with `sigwait`, so its work is ordinary code rather than a
/// signal handler. [`capture`] unblocks them again in each command, which
/// would otherwise inherit the block. A signal that was ignored
/// when tazaa started (`nohup`, a background job) is left out, so it stays
/// ignored: Linux queues a blocked signal even when its action is to ignore
/// it, and `sigwait` would take it.
pub(crate) fn stop_on_signal() -> Result<()> {
    // SAFETY: plain libc calls on a sigset_t and sigaction we own.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in STOP_SIGNALS {
            let mut action: libc::sigaction = std::mem::zeroed();
            let ignored = libc::sigaction(sig, std::ptr::null(), &mut action) == 0
                && action.sa_sigaction == libc::SIG_IGN;
            if !ignored {
                libc::sigaddset(&mut set, sig);
            }
        }
        let err = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        if err != 0 {
            return Err(std::io::Error::from_raw_os_error(err)).context("blocking signals");
        }
        set
    };
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut sig: libc::c_int = 0;
            // SAFETY: waits on the set built above.
            while unsafe { libc::sigwait(&set, &mut sig) } != 0 {}
            stop(sig)
        })
        .context("starting the signal thread")?;
    Ok(())
}

fn stop(sig: libc::c_int) -> ! {
    let groups = groups();
    for &group in groups.iter() {
        // SAFETY: a negative pid addresses the group.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
    }
    // Let a cache write under way finish, so no temporary file is left.
    let _writing = crate::cache::writing();
    // SAFETY: restore the default action and let it take this thread.
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        libc::raise(sig);
    }
    std::process::exit(128 + sig)
}

pub(crate) struct Captured {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Spawn `command` with no stdin, in a process group of its own, and collect
/// its output, killing the whole group if the thread's deadline passes.
pub(crate) fn capture(mut command: Command, shown: &str) -> Result<Captured> {
    let deadline = DEADLINE.get();
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return stopped(shown, "was not started");
    }
    let mut listed = groups();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // A group of its own, so a timeout can stop helpers it spawned too.
        // It also keeps the command off the terminal, which it must not use.
        .process_group(0);
    // SAFETY: only an async-signal-safe call between fork and exec.
    unsafe {
        command.pre_exec(|| {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("running `{shown}`"))?;
    let group = i32::try_from(child.id()).context("process id out of range")?;
    listed.push(group);
    drop(listed);
    let _listed = Listed(group);
    let stdout = reader(child.stdout.take());
    let stderr = reader(child.stderr.take());

    let status = match deadline {
        None => child
            .wait()
            .with_context(|| format!("waiting for `{shown}`"))?,
        Some(deadline) => loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                kill(&mut child);
                return stopped(shown, "was stopped");
            }
            thread::sleep(left.min(Duration::from_millis(20)));
        },
    };
    // A helper that outlives the command may still hold its output open.
    let collect = |rx: mpsc::Receiver<Vec<u8>>| match deadline {
        None => Ok(rx.recv().unwrap_or_default()),
        Some(deadline) => {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(bytes) => Ok(bytes),
                Err(mpsc::RecvTimeoutError::Disconnected) => Ok(Vec::new()),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    kill_group(child.id());
                    stopped(shown, "left helpers running and was stopped")
                }
            }
        }
    };
    Ok(Captured {
        status,
        stdout: collect(stdout)?,
        stderr: collect(stderr)?,
    })
}

fn stopped<T>(shown: &str, what: &str) -> Result<T> {
    TIMED_OUT.set(true);
    bail!("`{shown}` {what} at the timeout")
}

/// The most of one stream kept from a command; real tools print far less,
/// and a runaway one must not exhaust memory.
const MAX_OUTPUT: u64 = 64 * 1024 * 1024;

fn reader(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    if let Some(mut pipe) = pipe {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            // Keep at most MAX_OUTPUT, but drain the rest so the command is
            // not blocked writing to a pipe nobody reads.
            let _ = (&mut pipe).take(MAX_OUTPUT).read_to_end(&mut bytes);
            let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            let _ = tx.send(bytes);
        });
    }
    rx
}

fn kill(child: &mut Child) {
    // The child is not reaped yet, so its pid (and group id) cannot have
    // been reused.
    kill_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

fn kill_group(leader: u32) {
    if let Ok(pgid) = i32::try_from(leader) {
        // SAFETY: plain syscall wrapper; a negative pid addresses the group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    fn alive(pid: &str) -> bool {
        std::path::Path::new(&format!("/proc/{}", pid.trim())).exists()
    }

    #[test]
    fn without_deadline_collects_output() {
        let out = capture(sh("echo out; echo err >&2"), "sh").unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"out\n");
        assert_eq!(out.stderr, b"err\n");
    }

    #[test]
    fn deadline_kills_the_command_and_what_it_spawned() {
        let dir = std::env::temp_dir().join(format!("tazaa-process-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("grandchild");
        let script = format!("/bin/sleep 30 & echo $! > {}; wait", pidfile.display());

        let started = Instant::now();
        let (result, timed_out) = with_deadline(started + Duration::from_millis(500), || {
            capture(sh(&script), "sleepy")
        });
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(timed_out);
        let err = result.err().unwrap().to_string();
        assert!(err.contains("`sleepy` was stopped at the timeout"), "{err}");

        let grandchild = std::fs::read_to_string(&pidfile).unwrap();
        // Killed processes are reaped by init asynchronously.
        let gone = (0..100).any(|_| {
            thread::sleep(Duration::from_millis(20));
            !alive(&grandchild)
        });
        assert!(gone, "grandchild {grandchild} survived");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn optional_step_stops_early_and_is_not_a_timeout() {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(3);
        let ((optional, after), timed_out) = with_deadline(deadline, || {
            let optional = optional(Duration::from_millis(2500), || {
                capture(sh("/bin/sleep 30"), "sleepy")
            });
            (optional, capture(sh("true"), "true"))
        });
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(optional.is_err());
        assert!(after.is_ok(), "the check's own deadline is back");
        assert!(!timed_out);
    }

    #[test]
    fn deadline_is_cleared_afterwards() {
        let (_, timed_out) = with_deadline(Instant::now(), || ());
        assert!(!timed_out);
        assert!(capture(sh("true"), "true").is_ok());
    }
}
