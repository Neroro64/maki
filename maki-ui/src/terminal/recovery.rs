use std::env;
use std::io::{self, IsTerminal, Read, Write, stdin, stdout};
use std::process::{Child, Command, Stdio};

use super::native::Console;
use super::{pop_terminal_modes, write_sequence};

const RECOVERY_ARG: &str = "--internal-terminal-recovery";
const READY: u8 = b'R';
const CLEAN: u8 = b'C';
const RESET_SCREEN: &str = "\x1b[0m\x1b[?1049l\x1b[?25h";

pub(super) struct Recovery(Child);

impl Recovery {
    pub(super) fn start() -> io::Result<Self> {
        let mut child = Command::new(env::current_exe()?)
            .arg(RECOVERY_ARG)
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut byte = [0];
        if let Some(mut pipe) = child.stderr.take()
            && pipe.read_exact(&mut byte).is_ok()
            && byte == [READY]
        {
            return Ok(Self(child));
        }
        let _ = child.kill();
        let _ = child.wait();
        Err(io::Error::other("terminal helper did not start"))
    }

    pub(super) fn disarm(mut self) {
        if let Some(mut pipe) = self.0.stdin.take() {
            let _ = pipe.write_all(&[CLEAN]);
        }
        let _ = self.0.wait();
    }
}

fn needs_recovery(mut pipe: impl Read) -> bool {
    let mut byte = [0];
    pipe.read_exact(&mut byte).is_err() || byte != [CLEAN]
}

pub fn run_terminal_recovery() -> bool {
    if env::args_os().nth(1).as_deref() != Some(RECOVERY_ARG.as_ref()) {
        return false;
    }
    if !stdin().is_terminal()
        && stdout().is_terminal()
        && let Ok(console) = Console::capture()
        && io::stderr().write_all(&[READY]).is_ok()
        && needs_recovery(stdin().lock())
    {
        pop_terminal_modes();
        let _ = write_sequence(RESET_SCREEN);
        console.restore();
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{CLEAN, needs_recovery};
    use test_case::test_case;

    #[test_case(&[], true ; "abrupt_exit")]
    #[test_case(&[CLEAN], false ; "normal_exit")]
    fn recovery_follows_parent_exit(pipe: &[u8], expected: bool) {
        assert_eq!(needs_recovery(pipe), expected);
    }
}
