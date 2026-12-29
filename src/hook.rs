//! Shell snippets that show the banner when a shell starts.
//!
//! The snippet decides in the shell itself whether to run tazaa at all, so
//! scripts, `ssh host cmd` and scp never even start the binary, and a shell
//! whose binary is gone (moved, deleted, uninstalled) starts silently.
//!
//! It runs this binary by its absolute path rather than by name: on Debian
//! and Ubuntu, `~/.profile` reads `~/.bashrc` before it puts `~/.local/bin`
//! on PATH, so in a login shell (ssh) `tazaa` is not found by name yet.
//!
//! bash and zsh share one POSIX snippet; fish has its own syntax (and its
//! own quoting rules, see [`fish_quote`]).

use std::fs;
use std::path::{Path, PathBuf};

use clap::ValueEnum;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
}

impl Shell {
    pub const ALL: [Shell; 3] = [Shell::Bash, Shell::Zsh, Shell::Fish];

    pub fn name(self) -> &'static str {
        match self {
            Shell::Bash => "bash",
            Shell::Zsh => "zsh",
            Shell::Fish => "fish",
        }
    }

    /// The shell a program path such as `$SHELL` (`/usr/bin/zsh`) names.
    pub fn from_program(path: &str) -> Option<Shell> {
        let name = path.rsplit('/').next()?;
        Shell::ALL.into_iter().find(|s| s.name() == name)
    }

    /// The user's login shell, from `$SHELL`, when it is one tazaa has a
    /// hook for; bash otherwise.
    pub fn login() -> Shell {
        std::env::var("SHELL")
            .ok()
            .and_then(|s| Shell::from_program(&s))
            .unwrap_or(Shell::Bash)
    }
}

/// For `eval "$(tazaa init bash)"` or pasting into `~/.bashrc`; the same
/// for zsh, where `$-`, `[ -t ]`, `case` and the quoting all work alike.
///
/// `$-` contains `i` only in interactive shells; `-t 0`/`-t 1` additionally
/// require a terminal on both ends, which rules out `bash -i` fed from a pipe
/// and output captured by another program. The `case` form is POSIX so the
/// same lines are harmless if sourced by `sh` from a profile. `[ -x ]` keeps
/// a moved or deleted binary silent, and `|| :` keeps a failing binary (say,
/// an old one without `banner`) from ending a `set -e` rc file.
const BASH: &str = r#"# tazaa: show pending updates when an interactive shell starts.
case $- in
  *i*)
    if [ -t 0 ] && [ -t 1 ] && [ -x @EXE@ ]; then
      @EXE@ banner 2>/dev/null || :
    fi
    ;;
esac
"#;

/// The same, by name, for when this binary's path cannot be told or written
/// in a shell (not UTF-8). `command` skips any alias or function of the name.
const BASH_BY_NAME: &str = r#"# tazaa: show pending updates when an interactive shell starts.
case $- in
  *i*)
    if [ -t 0 ] && [ -t 1 ] && command -v tazaa >/dev/null 2>&1; then
      command tazaa banner 2>/dev/null || :
    fi
    ;;
esac
"#;

/// For `tazaa init fish | source`, or a file in `~/.config/fish/conf.d/`.
///
/// fish reads `conf.d` for every shell, `fish -c` and scripts included, so
/// `status is-interactive` comes first. It reads `conf.d` before
/// `config.fish`, too, so the banner waits for the first prompt: by then
/// `config.fish` has set PATH or `XDG_CACHE_HOME` as the user wants them,
/// which the banner (and the refresh its stale kick starts) should see, as
/// they do in bash, where the hook is at the end of `~/.bashrc`. The
/// handler removes itself, so it runs once per shell. The tests are the
/// bash snippet's, in fish syntax; fish has no `set -e`, so `or true` only
/// keeps `$status` clean.
const FISH: &str = r#"# tazaa: show pending updates when an interactive shell starts.
if status is-interactive
    function __tazaa_banner --on-event fish_prompt
        functions --erase __tazaa_banner
        if test -t 0; and test -t 1; and test -x @EXE@
            @EXE@ banner 2>/dev/null; or true
        end
    end
end
"#;

const FISH_BY_NAME: &str = r#"# tazaa: show pending updates when an interactive shell starts.
if status is-interactive
    function __tazaa_banner --on-event fish_prompt
        functions --erase __tazaa_banner
        if test -t 0; and test -t 1; and command -q tazaa
            command tazaa banner 2>/dev/null; or true
        end
    end
end
"#;

/// The snippet that runs the binary at `exe`, or `tazaa` by name if `None`.
pub fn snippet(shell: Shell, exe: Option<&Path>) -> String {
    let exe = exe.and_then(Path::to_str);
    match shell {
        Shell::Bash | Shell::Zsh => match exe {
            Some(exe) => BASH.replace("@EXE@", &quote(exe)),
            None => BASH_BY_NAME.to_string(),
        },
        Shell::Fish => match exe {
            Some(exe) => FISH.replace("@EXE@", &fish_quote(exe)),
            None => FISH_BY_NAME.to_string(),
        },
    }
}

/// `text` as one fish word. Inside fish's single quotes `\\` and `\'` are
/// escapes (unlike POSIX), and nothing else is special.
pub fn fish_quote(text: &str) -> String {
    format!("'{}'", text.replace('\\', r"\\").replace('\'', r"\'"))
}

/// The word [`fish_quote`] wrote at the start of `text`, and the rest.
pub fn fish_unquote(text: &str) -> Option<(String, &str)> {
    let mut chars = text.strip_prefix('\'')?.char_indices();
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '\'' => return Some((out, &text[i + 2..])),
            '\\' => match chars.next()? {
                (_, c @ ('\\' | '\'')) => out.push(c),
                (_, c) => {
                    out.push('\\');
                    out.push(c);
                }
            },
            c => out.push(c),
        }
    }
    None
}

/// `text` as one POSIX shell word, in single quotes (`'` becomes `'\''`).
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The word [`quote`] wrote at the start of `text`, and the rest of `text`;
/// `None` if `text` does not start with one.
pub fn unquote(text: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut rest = text;
    loop {
        if let Some(after) = rest.strip_prefix('\'') {
            let end = after.find('\'')?;
            out.push_str(&after[..end]);
            rest = &after[end + 1..];
        } else if let Some(after) = rest.strip_prefix(r"\'") {
            out.push('\'');
            rest = after;
        } else {
            break;
        }
    }
    (rest.len() < text.len()).then_some((out, rest))
}

/// This binary's absolute path as the user reached it, for the hook to run.
///
/// The kernel's answer ([`std::env::current_exe`]) has every symlink
/// resolved, so for `~/.local/bin/tazaa` linking to a versioned directory
/// (Homebrew's Cellar, a `cargo install --root` tree, a dotfiles checkout)
/// it names the version that happens to be installed now, and an upgrade
/// that re-points the link would leave the hook running a deleted file.
/// So the path it was started by (`argv[0]`, when that has a `/`), or else
/// the `tazaa` found on PATH, is used instead when it leads to this same
/// file; the resolved path only when neither does.
pub fn self_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let real = fs::canonicalize(&exe).ok();
    let argv0 = std::env::args_os()
        .next()
        .map(PathBuf::from)
        .filter(|p| p.as_os_str().as_encoded_bytes().contains(&b'/'))
        .and_then(|p| std::path::absolute(p).ok());
    let on_path = crate::source::find_program("tazaa");
    if let Some(real) = &real {
        let same = [argv0, on_path]
            .into_iter()
            .flatten()
            .find(|p| p.is_absolute() && fs::canonicalize(p).ok().as_ref() == Some(real));
        if same.is_some() {
            return same;
        }
    }
    Some(real.unwrap_or(exe))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_round_trips() {
        for text in [
            "/usr/bin/tazaa",
            "/opt/my tools/ta'zaa",
            "''",
            "$(x) `y` \"z\"",
        ] {
            let quoted = quote(text);
            assert_eq!(
                unquote(&format!("{quoted} banner")),
                Some((text.to_string(), " banner"))
            );
        }
        assert_eq!(unquote("tazaa banner"), None);
        assert_eq!(unquote("'unterminated"), None);
    }

    #[test]
    fn snippet_quotes_the_path() {
        let text = snippet(Shell::Bash, Some(Path::new("/opt/a b/it's/tazaa")));
        assert!(text.contains(r"[ -x '/opt/a b/it'\''s/tazaa' ]"), "{text}");
        assert!(text.contains(r"'/opt/a b/it'\''s/tazaa' banner"), "{text}");
        assert!(snippet(Shell::Bash, None).contains("command tazaa banner"));
        assert_eq!(
            snippet(Shell::Zsh, Some(Path::new("/x"))),
            snippet(Shell::Bash, Some(Path::new("/x")))
        );
    }

    #[test]
    fn fish_quote_round_trips() {
        for text in [
            "/usr/bin/tazaa",
            "/opt/my tools/ta'zaa",
            r"/a\b/\'c\",
            "$(x) `y` \"z\" (w)",
        ] {
            let quoted = fish_quote(text);
            assert_eq!(
                fish_unquote(&format!("{quoted} banner")),
                Some((text.to_string(), " banner")),
                "{quoted}"
            );
        }
        assert_eq!(fish_quote(r"a'b\c"), r"'a\'b\\c'");
        assert_eq!(fish_unquote("tazaa"), None);
        assert_eq!(fish_unquote(r"'unterminated\'"), None);
        let text = snippet(Shell::Fish, Some(Path::new("/opt/it's/tazaa")));
        assert!(text.contains(r"test -x '/opt/it\'s/tazaa'"), "{text}");
        assert!(text.contains(r"'/opt/it\'s/tazaa' banner"), "{text}");
        assert!(snippet(Shell::Fish, None).contains("command tazaa banner"));
    }

    #[test]
    fn login_shell_from_its_path() {
        assert_eq!(Shell::from_program("/usr/bin/zsh"), Some(Shell::Zsh));
        assert_eq!(Shell::from_program("fish"), Some(Shell::Fish));
        assert_eq!(Shell::from_program("/bin/bash"), Some(Shell::Bash));
        assert_eq!(Shell::from_program("/bin/tcsh"), None);
    }
}
