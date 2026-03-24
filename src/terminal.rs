use anyhow::{Context, Result};
use std::io::stdin;
use std::os::unix::io::AsRawFd;
use termios::{ECHO, ICANON, ISIG, TCSANOW, Termios, tcsetattr};

pub struct RawModeGuard {
    original_termios: Termios,
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if let Err(e) = tcsetattr(stdin().as_raw_fd(), TCSANOW, &self.original_termios) {
            log::error!("[terminal] failed to restore terminal settings: {}", e);
        }
    }
}

pub fn enable_raw_mode() -> Result<RawModeGuard> {
    let fd = stdin().as_raw_fd();
    let original_termios = Termios::from_fd(fd).context("failed to get terminal settings")?;
    let mut new_termios = original_termios.clone();

    new_termios.c_lflag &= !(ICANON | ECHO | ISIG);
    tcsetattr(fd, TCSANOW, &new_termios).context("failed to set terminal to raw mode")?;

    Ok(RawModeGuard { original_termios })
}
