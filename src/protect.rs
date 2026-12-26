//! Rules that keep a slip of the mouse from breaking the system or losing data everywhere.

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Allow,
    Warn(String),
    Block(String),
}

#[cfg(windows)]
#[path = "protect/windows.rs"]
mod platform;
#[cfg(unix)]
#[path = "protect/unix.rs"]
mod platform;

pub use platform::Rules;
