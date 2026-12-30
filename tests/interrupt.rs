//! Stopping a refresh part-way (Ctrl-C, `systemctl stop`, a closed terminal)
//! kills the source commands it started, and leaves nothing behind that
//! blocks or confuses the next refresh.

mod common;

use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::{Sandbox, fixture};

/// Generous, so a loaded machine does not fail the test; it only bounds how
/// long a broken build takes to fail.
const PATIENCE: Duration = Duration::from_secs(30);

fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + PATIENCE;
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    done()
}

/// A process as identified by its start time too, so a reused pid is not
/// mistaken for it.
struct Process {
    pid: String,
    started: String,
}

impl Process {
    fn new(pid: &str) -> Self {
        let pid = pid.trim().to_string();
        let started = stat(&pid).expect("process is running")[19].clone();
        Self { pid, started }
    }

    /// Running, rather than gone or a zombie waiting to be reaped.
    fn alive(&self) -> bool {
        stat(&self.pid).is_some_and(|f| f[0] != "Z" && f[19] == self.started)
    }
}

/// The fields of `/proc/<pid>/stat` after the command name.
fn stat(pid: &str) -> Option<Vec<String>> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &text[text.rfind(')')? + 2..];
    Some(rest.split_whitespace().map(String::from).collect())
}

struct Run {
    sandbox: Sandbox,
}

impl Run {
    fn new(name: &str) -> Self {
        let sandbox = Sandbox::new(name);
        for dir in ["home", "config", "cache"] {
            fs::create_dir_all(sandbox.root.join(dir)).unwrap();
        }
        Self { sandbox }
    }

    fn path(&self, rel: &str) -> String {
        self.sandbox.root.join(rel).display().to_string()
    }

    /// A flatpak whose update listing never finishes: it starts a helper in
    /// its own process group, notes both pids and its signal mask, and waits.
    /// The mask is read with builtins only: a shell that starts commands with
    /// vfork (dash) blocks every signal while it does, and a `grep` it started
    /// could read that instead.
    fn hanging_flatpak(&self) {
        self.sandbox.fake(
            "flatpak",
            &format!(
                r#"case "$1 $2" in
  "remote-ls --system")
    /bin/sleep 300 &
    while read -r key value; do
      case "$key" in SigBlk:) echo "$key $value" > "{mask}" ;; esac
    done < /proc/$$/status
    echo "$$ $!" > "{pids}.tmp"; /bin/mv "{pids}.tmp" "{pids}"
    wait ;;
  "list --system") /bin/cat "{installed}" ;;
esac"#,
                mask = self.path("mask"),
                pids = self.path("pids"),
                installed = fixture("flatpak-list.txt"),
            ),
        );
    }

    fn quick_flatpak(&self) {
        self.sandbox.fake(
            "flatpak",
            &format!(
                r#"case "$1 $2" in
  "remote-ls --system") /bin/cat "{updates}" ;;
  "list --system") /bin/cat "{installed}" ;;
esac"#,
                updates = fixture("flatpak-remote-ls-updates.txt"),
                installed = fixture("flatpak-list.txt"),
            ),
        );
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.command(args).spawn().unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tazaa"));
        command
            .args(args)
            .env_clear()
            .env("HOME", self.path("home"))
            .env("PATH", self.path("bin"))
            .env("XDG_CACHE_HOME", self.path("cache"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("TAZAA_BOOT_TIME", "")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// Start `args`, wait until the hanging check is under way, send `signal`
    /// and check that tazaa died of it, taking the check with it.
    fn interrupt(&self, args: &[&str], signal: i32) {
        self.interrupt_after(self.command(args), &[], signal);
    }

    /// [`Self::interrupt`], sending `first` signals before the one that
    /// must stop it.
    fn interrupt_after(&self, mut command: Command, first: &[i32], signal: i32) {
        self.hanging_flatpak();
        let mut tazaa = command.spawn().unwrap();
        let pids = self.path("pids");
        assert!(wait_for(|| fs::metadata(&pids).is_ok()), "check never ran");
        let text = fs::read_to_string(&pids).unwrap();
        let checks: Vec<Process> = text.split_whitespace().map(Process::new).collect();
        assert_eq!(checks.len(), 2, "{text}");

        // The command must not inherit tazaa's blocked signals (the shell
        // blocks SIGCHLD of its own while it waits).
        let mask = fs::read_to_string(self.path("mask")).unwrap();
        let blocked = u64::from_str_radix(mask.split_whitespace().nth(1).unwrap(), 16).unwrap();
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            assert_eq!(blocked & 1 << (sig - 1), 0, "{mask}");
        }

        for &sig in first.iter().chain([&signal]) {
            // SAFETY: plain syscall on a child we have not reaped yet.
            assert_eq!(unsafe { libc::kill(tazaa.id() as i32, sig) }, 0);
        }
        let mut status = None;
        assert!(
            wait_for(|| {
                status = tazaa.try_wait().unwrap();
                status.is_some()
            }),
            "tazaa did not stop"
        );
        let status = status.unwrap();
        assert_eq!(status.signal(), Some(signal), "{status:?}");
        assert!(
            wait_for(|| checks.iter().all(|p| !p.alive())),
            "a check outlived tazaa"
        );

        let cache = self.path("cache/tazaa");
        let leftovers: Vec<String> = fs::read_dir(&cache)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// The next refresh takes the lock and checks flatpak.
    fn next_refresh_runs(&self) {
        self.quick_flatpak();
        let started = Instant::now();
        let status = self.spawn(&["refresh"]).wait().unwrap();
        assert!(status.code().is_some(), "{status:?}");
        assert!(started.elapsed() < PATIENCE);
        let entry = fs::read_to_string(self.path("cache/tazaa/flatpak.json")).unwrap();
        assert!(entry.contains("com.github.tchx84.Flatseal"), "{entry}");
    }
}

#[test]
fn ctrl_c_stops_a_refresh_and_its_checks() {
    let run = Run::new("interrupt-int");
    run.interrupt(&["refresh"], libc::SIGINT);
    run.next_refresh_runs();
}

#[test]
fn sigterm_stops_status_refresh_and_its_checks() {
    let run = Run::new("interrupt-term");
    run.interrupt(&["status", "--refresh"], libc::SIGTERM);
    run.next_refresh_runs();
}

#[test]
fn hangup_stops_a_forced_refresh_and_its_checks() {
    let run = Run::new("interrupt-hup");
    run.interrupt(&["refresh", "--force"], libc::SIGHUP);
    run.next_refresh_runs();
}

#[test]
fn an_ignored_hangup_stays_ignored() {
    use std::os::unix::process::CommandExt;
    let run = Run::new("interrupt-nohup");
    let mut command = run.command(&["refresh"]);
    // As `nohup` starts it.
    // SAFETY: only an async-signal-safe call between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    // Had the hangup been taken, tazaa would die of it, as it comes first.
    run.interrupt_after(command, &[libc::SIGHUP], libc::SIGINT);
    run.next_refresh_runs();
}
