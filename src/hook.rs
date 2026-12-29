//! Shell snippets that show the banner when a shell starts.
//!
//! The snippet decides in the shell itself whether to run tazaa at all, so
//! scripts, `ssh host cmd` and scp never even start the binary, and a shell
//! whose PATH has no tazaa (it was uninstalled, or PATH is not set up yet)
//! starts silently.

use clap::ValueEnum;

#[derive(Clone, Copy, ValueEnum)]
pub enum Shell {
    Bash,
}

/// For `eval "$(tazaa init bash)"` or pasting into `~/.bashrc`.
///
/// `$-` contains `i` only in interactive shells; `-t 0`/`-t 1` additionally
/// require a terminal on both ends, which rules out `bash -i` fed from a pipe
/// and output captured by another program. The `case` form is POSIX so the
/// same lines are harmless if sourced by `sh` from a profile. `command`
/// skips any alias or function of the same name, and `|| :` keeps a failing
/// binary (say, an old one without `banner`) from ending a `set -e` rc file.
const BASH: &str = r#"# tazaa: show pending updates when an interactive shell starts.
case $- in
  *i*)
    if [ -t 0 ] && [ -t 1 ] && command -v tazaa >/dev/null 2>&1; then
      command tazaa banner 2>/dev/null || :
    fi
    ;;
esac
"#;

pub fn snippet(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash => BASH,
    }
}
