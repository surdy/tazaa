//! `install`, `uninstall`, `doctor` and `init` for zsh and fish, inside a
//! sandboxed HOME. The hooks themselves are run by real zsh and fish in
//! `tests/container/shells.sh`; here only what tazaa writes and reads.

mod common;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use common::{Sandbox, stdout};

struct Home {
    sandbox: Sandbox,
}

impl Home {
    fn new(name: &str) -> Self {
        let sandbox = Sandbox::new(name);
        for dir in ["home", "config", "cache"] {
            fs::create_dir_all(sandbox.root.join(dir)).unwrap();
        }
        Self { sandbox }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.sandbox.root.join(rel)
    }

    fn exe(&self) -> &'static str {
        env!("CARGO_BIN_EXE_tazaa")
    }

    /// `tazaa args` with `$SHELL` set to `shell` (unset if empty) and
    /// nothing else from the real environment.
    fn tazaa_as(&self, shell: &str, args: &[&str]) -> Output {
        let mut cmd = Command::new(self.exe());
        cmd.args(args)
            .env_clear()
            .env("HOME", self.path("home"))
            .env("PATH", self.path("bin"))
            .env("XDG_CACHE_HOME", self.path("cache"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("TAZAA_NO_KICK", "1")
            .stdin(Stdio::null());
        if !shell.is_empty() {
            cmd.env("SHELL", shell);
        }
        cmd.output().unwrap()
    }

    fn read(&self, rel: &str) -> Option<String> {
        fs::read_to_string(self.path(rel)).ok()
    }
}

fn zsh_line(exe: &str) -> String {
    format!(r#"if [ -x '{exe}' ]; then eval "$('{exe}' init zsh 2>/dev/null)"; fi"#)
}

const FISH_FILE: &str = "config/fish/conf.d/tazaa.fish";

#[test]
fn install_follows_shell_and_uninstall_restores_zshrc() {
    let home = Home::new("shells-zsh");
    let original = "PROMPT='%% '\n";
    fs::write(home.path("home/.zshrc"), original).unwrap();
    let out = home.tazaa_as("/usr/bin/zsh", &["install", "--no-timer"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("Added the shell hook to"), "{text}");
    let zshrc = home.read("home/.zshrc").unwrap();
    assert!(zshrc.starts_with(original), "{zshrc}");
    assert_eq!(zshrc.matches(&zsh_line(home.exe())).count(), 1, "{zshrc}");
    // Only the login shell: no ~/.bashrc, no fish file.
    assert_eq!(home.read("home/.bashrc"), None);
    assert_eq!(home.read(FISH_FILE), None);

    // Again: unchanged.
    let out = home.tazaa_as("/usr/bin/zsh", &["install", "--no-timer"]);
    assert!(
        stdout(&out).contains("The shell hook is already in"),
        "{out:?}"
    );
    assert_eq!(home.read("home/.zshrc").unwrap(), zshrc);

    let out = home.tazaa_as("/usr/bin/zsh", &["doctor"]);
    let text = stdout(&out);
    let rc = home.path("home/.zshrc");
    assert!(
        text.contains(&format!(
            "hook    installed in {}, runs {}\n",
            rc.display(),
            home.exe()
        )),
        "{text}"
    );
    assert!(!text.contains("hook not installed"), "{text}");

    // Uninstall needs no --shell, whatever $SHELL says.
    let out = home.tazaa_as("", &["uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains(&format!("Removed the shell hook from {}", rc.display())),
        "{out:?}"
    );
    assert_eq!(home.read("home/.zshrc").unwrap(), original);
}

#[test]
fn zdotdir_is_respected() {
    let home = Home::new("shells-zdotdir");
    let dir = home.path("home/zsh");
    let out = Command::new(home.exe())
        .args(["install", "--no-timer", "--shell", "zsh"])
        .env_clear()
        .env("HOME", home.path("home"))
        .env("PATH", home.path("bin"))
        .env("XDG_CONFIG_HOME", home.path("config"))
        .env("ZDOTDIR", &dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let zshrc = fs::read_to_string(dir.join(".zshrc")).unwrap();
    assert!(zshrc.contains(&zsh_line(home.exe())), "{zshrc}");
    assert_eq!(home.read("home/.zshrc"), None);
}

#[test]
fn fish_gets_a_file_of_its_own() {
    let home = Home::new("shells-fish");
    let out = home.tazaa_as("/usr/bin/fish", &["install", "--no-timer"]);
    assert!(out.status.success(), "{out:?}");
    let file = home.read(FISH_FILE).expect("no fish file");
    assert!(file.starts_with("# Written by `tazaa install`"), "{file}");
    assert!(
        file.contains(&format!("test -x '{}'", home.exe())),
        "{file}"
    );
    assert!(file.contains(&format!("'{}' banner", home.exe())), "{file}");
    // The file is what `init fish` prints, under the header.
    let init = stdout(&home.tazaa_as("", &["init", "fish"]));
    assert!(file.ends_with(&init), "{file}\n---\n{init}");
    assert_eq!(home.read("config/fish/config.fish"), None);
    assert_eq!(home.read("home/.bashrc"), None);

    let out = home.tazaa_as("/usr/bin/fish", &["install", "--no-timer"]);
    assert!(
        stdout(&out).contains("The shell hook is already in"),
        "{out:?}"
    );

    let out = home.tazaa_as("/usr/bin/fish", &["doctor"]);
    let text = stdout(&out);
    assert!(
        text.contains(&format!(
            "hook    installed in {}, runs {}\n",
            home.path(FISH_FILE).display(),
            home.exe()
        )),
        "{text}"
    );

    let out = home.tazaa_as("", &["uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("Removed "), "{out:?}");
    assert!(!home.path(FISH_FILE).exists());
    // Uninstalling again is fine.
    let out = home.tazaa_as("", &["uninstall"]);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_fish_file_or_line_of_the_users_own_is_left_alone() {
    let home = Home::new("shells-fish-own");
    fs::create_dir_all(home.path("config/fish/conf.d")).unwrap();
    let own = "tazaa init fish | source\n";
    fs::write(home.path(FISH_FILE), own).unwrap();
    let out = home.tazaa_as("", &["install", "--no-timer", "--shell", "fish"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("was not written by `tazaa install`; left it as it is"),
        "{out:?}"
    );
    assert_eq!(home.read(FISH_FILE).unwrap(), own);
    let out = home.tazaa_as("/bin/fish", &["doctor"]);
    assert!(
        stdout(&out).contains(&format!(
            "hook    installed in {}\n",
            home.path(FISH_FILE).display()
        )),
        "{out:?}"
    );
    let out = home.tazaa_as("", &["uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("did not write it"), "{out:?}");
    assert_eq!(home.read(FISH_FILE).unwrap(), own);

    // A hook in config.fish: no second one.
    fs::remove_file(home.path(FISH_FILE)).unwrap();
    fs::write(home.path("config/fish/config.fish"), own).unwrap();
    let out = home.tazaa_as("", &["install", "--no-timer", "--shell", "fish"]);
    assert!(
        stdout(&out).contains("already runs tazaa outside a tazaa block"),
        "{out:?}"
    );
    assert!(!home.path(FISH_FILE).exists());
}

#[test]
fn several_shells_and_reinstall_updates_every_hook() {
    let home = Home::new("shells-all");
    let out = home.tazaa_as(
        "/bin/bash",
        &[
            "install",
            "--no-timer",
            "--shell",
            "zsh",
            "--shell",
            "fish",
            "--shell",
            "zsh",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert_eq!(text.matches("Added the shell hook to").count(), 2, "{text}");
    assert_eq!(home.read("home/.bashrc"), None, "named shells only");

    // Now from somewhere else, with no --shell: bash (the login shell) is
    // added and the other two are moved to the new binary.
    let moved = home.path("bin/tazaa");
    fs::copy(home.exe(), &moved).unwrap();
    let out = Command::new(&moved)
        .args(["install", "--no-timer"])
        .env_clear()
        .env("HOME", home.path("home"))
        .env("PATH", home.path("bin"))
        .env("XDG_CONFIG_HOME", home.path("config"))
        .env("SHELL", "/bin/bash")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert_eq!(text.matches("Added the shell hook to").count(), 1, "{text}");
    assert_eq!(
        text.matches("Updated the shell hook in").count(),
        2,
        "{text}"
    );
    let moved = moved.display().to_string();
    assert!(
        home.read("home/.zshrc")
            .unwrap()
            .contains(&zsh_line(&moved))
    );
    assert!(
        home.read(FISH_FILE)
            .unwrap()
            .contains(&format!("'{moved}' banner"))
    );
    assert!(
        home.read("home/.bashrc")
            .unwrap()
            .contains(&format!("'{moved}' init bash"))
    );

    // doctor shows all three; the binary going away is reported per shell.
    fs::remove_file(&moved).unwrap();
    let text = stdout(&home.tazaa_as("/bin/bash", &["doctor"]));
    assert_eq!(
        text.matches(&format!("runs {moved} (missing)")).count(),
        3,
        "{text}"
    );
    for name in ["shell hook", "zsh hook", "fish hook"] {
        assert!(
            text.contains(&format!(
                "warn   the {name} runs {moved}, which is not there any more"
            )),
            "{name}: {text}"
        );
    }

    let out = home.tazaa_as("", &["uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(home.read("home/.zshrc").unwrap(), "");
    assert_eq!(home.read("home/.bashrc").unwrap(), "");
    assert!(!home.path(FISH_FILE).exists());
}

#[test]
fn doctor_warns_about_the_login_shell_only() {
    let home = Home::new("shells-doctor");
    let text = stdout(&home.tazaa_as("/usr/bin/zsh", &["doctor"]));
    assert!(
        text.contains(&format!(
            "hook    not installed for zsh (looked in {})",
            home.path("home/.zshrc").display()
        )),
        "{text}"
    );
    assert!(
        text.contains("warn   zsh hook not installed: no banner when zsh starts"),
        "{text}"
    );
    // No bash row and no bash warning for a zsh user.
    assert!(
        !text.contains("hook    not installed (looked in ~/.bashrc"),
        "{text}"
    );
    assert!(!text.contains("shell hook not installed"), "{text}");

    let text = stdout(&home.tazaa_as("/usr/bin/fish", &["doctor"]));
    assert!(
        text.contains("hook    not installed for fish (looked in "),
        "{text}"
    );
    assert!(text.contains("config/fish/config.fish)"), "{text}");
    assert!(text.contains("warn   fish hook not installed"), "{text}");

    // An unknown shell counts as bash, as before.
    let text = stdout(&home.tazaa_as("/bin/tcsh", &["doctor"]));
    assert!(text.contains("warn   shell hook not installed"), "{text}");
}

#[test]
fn init_prints_zsh_and_fish_hooks() {
    let home = Home::new("shells-init");
    let zsh = stdout(&home.tazaa_as("", &["init", "zsh"]));
    let bash = stdout(&home.tazaa_as("", &["init", "bash"]));
    assert_eq!(zsh, bash);
    let fish = stdout(&home.tazaa_as("", &["init", "fish"]));
    assert!(fish.starts_with("# tazaa"), "{fish}");
    assert!(fish.contains("if status is-interactive\n"), "{fish}");
    assert!(fish.trim_end().ends_with("end"), "{fish}");
}

#[test]
fn zdotdir_set_only_in_zshenv_is_found_from_another_shell() {
    let home = Home::new("shells-zshenv");
    let dir = home.path("home/.config/zsh");
    // What `zsh -c` prints when `~/.zshenv` sets ZDOTDIR (and says hello).
    home.sandbox.fake(
        "zsh",
        &format!(
            r#"[ -z "$ZDOTDIR" ] || exit 9; printf 'hello from zshenv\n%s' '{}'"#,
            dir.display()
        ),
    );
    let out = home.tazaa_as("/bin/bash", &["install", "--no-timer", "--shell", "zsh"]);
    assert!(out.status.success(), "{out:?}");
    let zshrc = fs::read_to_string(dir.join(".zshrc")).unwrap();
    assert!(zshrc.contains(&zsh_line(home.exe())), "{zshrc}");
    assert_eq!(home.read("home/.zshrc"), None);
    let text = stdout(&home.tazaa_as("/usr/bin/zsh", &["doctor"]));
    assert!(
        text.contains(&format!(
            "hook    installed in {}",
            dir.join(".zshrc").display()
        )),
        "{text}"
    );
    let out = home.tazaa_as("/bin/bash", &["uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read_to_string(dir.join(".zshrc")).unwrap(), "");
}

#[test]
fn uninstall_with_zdotdir_also_cleans_the_home_zshrc() {
    let home = Home::new("shells-zdotdir-later");
    fs::write(home.path("home/.zshrc"), "# mine\n").unwrap();
    let out = home.tazaa_as("/usr/bin/zsh", &["install", "--no-timer"]);
    assert!(out.status.success(), "{out:?}");
    let out = Command::new(home.exe())
        .arg("uninstall")
        .env_clear()
        .env("HOME", home.path("home"))
        .env("PATH", home.path("bin"))
        .env("XDG_CONFIG_HOME", home.path("config"))
        .env("ZDOTDIR", home.path("home/zsh"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("Removed the shell hook from"),
        "{out:?}"
    );
    assert_eq!(home.read("home/.zshrc").unwrap(), "# mine\n");
}

#[test]
fn a_mention_in_a_config_fish_comment_does_not_count() {
    let home = Home::new("shells-fish-comment");
    fs::create_dir_all(home.path("config/fish")).unwrap();
    fs::write(
        home.path("config/fish/config.fish"),
        "set -gx TAZAA_NO_KICK 1  # quieter tazaa banner\n",
    )
    .unwrap();
    let out = home.tazaa_as("/usr/bin/fish", &["install", "--no-timer"]);
    assert!(stdout(&out).contains("Added the shell hook to"), "{out:?}");
    assert!(home.path(FISH_FILE).exists());
}
