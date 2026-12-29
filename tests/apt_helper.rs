//! End-to-end runs of `tazaa apt enable-refresh` against fake `apt-config`,
//! `sudo` and `systemctl` that record how they were called. The fake `sudo`
//! never runs anything: it logs its arguments, keeps a copy of the file it
//! was asked to install, and flips the fake apt configuration to "on".

mod common;

use std::fs;

use common::{Sandbox, stdout};

const CONF: &str = "/etc/apt/apt.conf.d/99tazaa-periodic";

struct Apt {
    sandbox: Sandbox,
}

impl Apt {
    /// An apt system whose daily list refresh is `update` ("" for unset),
    /// with `APT::Periodic::Enable` set to `enable` ("" for unset).
    fn new(name: &str, update: &str, enable: &str) -> Self {
        let sandbox = Sandbox::new(name);
        let root = sandbox.root.display().to_string();
        fs::write(sandbox.root.join("update"), update).unwrap();
        sandbox.fake("apt-get", "exit 0");
        sandbox.fake(
            "apt-config",
            &format!(
                r#"echo "apt-config $*" >> {root}/calls
[ "$*" = "shell U APT::Periodic::Update-Package-Lists E APT::Periodic::Enable" ] || exit 100
u=$(/bin/cat {root}/update)
[ -n "$u" ] && echo "U='$u'"
[ -n "{enable}" ] && echo "E='{enable}'"
exit 0"#
            ),
        );
        sandbox.fake(
            "sudo",
            &format!(
                r#"echo "sudo $*" >> {root}/calls
echo "$*" >> {root}/sudo
if [ "$1" = install ]; then /bin/cp "$8" {root}/installed; echo 1 > {root}/update; fi
if [ "$1" = systemctl ]; then echo enabled > {root}/timer; fi
exit 0"#
            ),
        );
        Self { sandbox }
    }

    /// systemd running, with the timer in the given `is-enabled` state.
    fn systemd(self, timer: &str) -> Self {
        let root = self.sandbox.root.display().to_string();
        fs::write(self.sandbox.root.join("timer"), timer).unwrap();
        self.sandbox.fake(
            "systemctl",
            &format!(
                r#"echo "systemctl $*" >> {root}/calls
t=$(/bin/cat {root}/timer)
case "$*" in
  is-system-running) echo degraded; exit 1 ;;
  "is-enabled apt-daily.timer") echo "$t"; [ "$t" = enabled ] ;;
  "is-active apt-daily.timer") if [ "$t" = enabled ]; then echo active; else echo inactive; exit 3; fi ;;
  *) echo "unexpected: $*" >&2; exit 100 ;;
esac"#
            ),
        );
        self
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.sandbox.root.join(name)).unwrap_or_default()
    }

    fn sudo_calls(&self) -> Vec<String> {
        self.read("sudo").lines().map(String::from).collect()
    }
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn refuses_on_a_system_without_apt() {
    let sandbox = Sandbox::new("apt-helper-none");
    sandbox.fake(
        "sudo",
        &format!("echo \"$*\" >> {}/sudo", sandbox.root.display()),
    );
    let out = sandbox.tazaa(&["apt", "enable-refresh", "--yes"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("not an apt-based system"), "{out:?}");
    assert!(!sandbox.root.join("sudo").exists());
}

#[test]
fn dry_run_shows_the_change_and_runs_nothing() {
    let apt = Apt::new("apt-helper-dry", "", "").systemd("disabled");
    let out = apt.sandbox.tazaa(&["apt", "enable-refresh", "--dry-run"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{out:?}");
    assert!(
        text.contains(&format!("Write {CONF} (owner root:root, mode 0644)")),
        "{text}"
    );
    assert!(
        text.contains("    APT::Periodic::Update-Package-Lists \"1\";"),
        "{text}"
    );
    assert!(
        text.contains("APT::Periodic::Update-Package-Lists is not set (off)"),
        "{text}"
    );
    assert!(
        text.contains("Unattended-Upgrade is left as it is"),
        "{text}"
    );
    assert!(
        text.contains("sudo install -m 0644 -o root -g root "),
        "{text}"
    );
    assert!(
        text.contains("    sudo systemctl enable --now apt-daily.timer"),
        "{text}"
    );
    assert!(text.contains("Dry run: nothing changed."), "{text}");
    assert!(apt.sudo_calls().is_empty());
}

#[test]
fn without_a_terminal_it_refuses_unless_told_yes() {
    let apt = Apt::new("apt-helper-notty", "0", "").systemd("disabled");
    // The test harness gives the binary no stdin, as a script would.
    let out = apt.sandbox.tazaa(&["apt", "enable-refresh"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("re-run with --yes"), "{out:?}");
    // The plan was still shown, but only read-only queries ran.
    assert!(stdout(&out).contains("is \"0\" (off)"), "{out:?}");
    assert!(apt.sudo_calls().is_empty());
    assert!(!apt.read("calls").contains("enable --now"));
}

#[test]
fn yes_installs_the_fixed_file_and_enables_the_timer() {
    let apt = Apt::new("apt-helper-yes", "0", "1").systemd("disabled");
    let out = apt.sandbox.tazaa(&["apt", "enable-refresh", "--yes"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{out:?}");

    let calls = apt.sudo_calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    let install: Vec<&str> = calls[0].split(' ').collect();
    assert_eq!(
        install[..7],
        ["install", "-m", "0644", "-o", "root", "-g", "root"]
    );
    assert!(install[7].contains("tazaa-apt-periodic-"), "{calls:?}");
    assert_eq!(install[8], CONF);
    assert_eq!(install.len(), 9);
    assert_eq!(calls[1], "systemctl enable --now apt-daily.timer");

    let installed = apt.read("installed");
    assert!(
        installed.starts_with("// Written by `tazaa apt enable-refresh`"),
        "{installed}"
    );
    assert!(installed.ends_with("APT::Periodic::Update-Package-Lists \"1\";\n"));
    // Each command is printed before it runs, and the staged copy is gone.
    assert!(text.contains(&format!("+ sudo {}", calls[0])), "{text}");
    assert!(
        text.contains("+ sudo systemctl enable --now apt-daily.timer"),
        "{text}"
    );
    assert!(!std::path::Path::new(install[7]).exists());
    assert!(
        text.contains("Done: apt's daily package-list refresh is switched on."),
        "{text}"
    );

    // Run again: everything is already in place.
    let again = apt.sandbox.tazaa(&["apt", "enable-refresh"]);
    assert!(again.status.success(), "{again:?}");
    assert!(stdout(&again).contains("already enabled"), "{again:?}");
    assert_eq!(apt.sudo_calls().len(), 2);
}

#[test]
fn already_enabled_does_nothing() {
    let apt = Apt::new("apt-helper-on", "1", "").systemd("enabled");
    let out = apt.sandbox.tazaa(&["apt", "enable-refresh", "--yes"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(
        text.contains(
            "already enabled (APT::Periodic::Update-Package-Lists is \"1\"); nothing to do."
        ),
        "{text}"
    );
    assert!(apt.sudo_calls().is_empty());
}

#[test]
fn only_the_timer_is_enabled_when_the_setting_is_on() {
    let apt = Apt::new("apt-helper-timer", "always", "").systemd("disabled");
    let out = apt.sandbox.tazaa(&["apt", "enable-refresh", "--yes"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!stdout(&out).contains("Write /etc"), "{out:?}");
    assert_eq!(apt.sudo_calls(), ["systemctl enable --now apt-daily.timer"]);
}

#[test]
fn without_systemd_it_writes_the_file_and_explains_the_timer() {
    let apt = Apt::new("apt-helper-nosystemd", "", "");
    let out = apt.sandbox.tazaa(&["apt", "enable-refresh", "--yes"]);
    assert!(out.status.success(), "{out:?}");
    let calls = apt.sudo_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].starts_with("install "), "{calls:?}");
    assert!(
        stdout(&out).contains("apt-daily.timer could not be checked or enabled"),
        "{out:?}"
    );

    let again = apt.sandbox.tazaa(&["apt", "enable-refresh", "--yes"]);
    assert!(stdout(&again).contains("already enabled"), "{again:?}");
    assert!(stdout(&again).contains("could not be checked"), "{again:?}");
    assert_eq!(apt.sudo_calls().len(), 1);
}

#[test]
fn leaves_a_deliberate_off_switch_alone() {
    let apt = Apt::new("apt-helper-disabled", "", "0").systemd("disabled");
    let out = apt.sandbox.tazaa(&["apt", "enable-refresh", "--yes"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("APT::Periodic::Enable is \"0\""),
        "{out:?}"
    );
    assert!(apt.sudo_calls().is_empty());

    let apt = Apt::new("apt-helper-masked", "", "").systemd("masked");
    let out = apt.sandbox.tazaa(&["apt", "enable-refresh", "--yes"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("apt-daily.timer is masked"),
        "{out:?}"
    );
    assert!(apt.sudo_calls().is_empty());
}

#[test]
fn a_later_override_is_reported() {
    let apt = Apt::new("apt-helper-override", "0", "").systemd("enabled");
    // sudo "installs", but the effective value stays off.
    let root = apt.sandbox.root.display().to_string();
    apt.sandbox
        .fake("sudo", &format!("echo \"$*\" >> {root}/sudo"));
    let out = apt.sandbox.tazaa(&["apt", "enable-refresh", "--yes"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("is still off"), "{out:?}");
    assert_eq!(apt.sudo_calls().len(), 1);
}
