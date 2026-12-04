// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Child processes that never open a console window.
//!
//! A Windows GUI process (Munrel ships with `windows_subsystem = "windows"`)
//! that starts a console program — `powershell`, `cmd`, `git`, `claude`,
//! `llama-server`… — makes Windows allocate a fresh console for the child
//! unless the spawn passes `CREATE_NO_WINDOW`: the user sees a terminal flash
//! (or stay) before or while the app runs. Every spawn in the apps and the
//! libraries they link goes through [`NoConsole::no_console`]; a guard test in
//! the host app fails on a `Command::new(` that does not.
//!
//! Elsewhere than Windows the call is a no-op, so it is written on every
//! spawn without a `cfg`.
//!
//! Lives in `munrel-paths` because it is the lowest workspace crate every
//! spawning crate can depend on without a new external dependency
//! (`std` only; the `tokio` impl sits behind this crate's `tokio` feature).

/// `CREATE_NO_WINDOW` from `winbase.h` — the child gets no console window.
/// Kept as a literal: no `windows-sys` dependency for one constant.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Builder extension: start the child without a console window on Windows.
pub trait NoConsole {
    /// Sets `CREATE_NO_WINDOW` on Windows; does nothing elsewhere. Returns
    /// the builder so it chains like any other `Command` setter.
    fn no_console(&mut self) -> &mut Self;
}

impl NoConsole for std::process::Command {
    #[cfg(windows)]
    fn no_console(&mut self) -> &mut Self {
        use std::os::windows::process::CommandExt;
        self.creation_flags(CREATE_NO_WINDOW)
    }

    #[cfg(not(windows))]
    fn no_console(&mut self) -> &mut Self {
        self
    }
}

#[cfg(feature = "tokio")]
impl NoConsole for tokio::process::Command {
    #[cfg(windows)]
    fn no_console(&mut self) -> &mut Self {
        self.creation_flags(CREATE_NO_WINDOW)
    }

    #[cfg(not(windows))]
    fn no_console(&mut self) -> &mut Self {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_no_window_matches_winbase() {
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
    }

    #[test]
    fn no_console_chains_and_keeps_the_command() {
        let mut command = std::process::Command::new("munrel-no-such-program");
        command.no_console().arg("--flag");
        assert_eq!(command.get_program(), "munrel-no-such-program");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["--flag"]);
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn no_console_chains_on_tokio_commands() {
        let mut command = tokio::process::Command::new("munrel-no-such-program");
        command.no_console().arg("--flag");
        assert_eq!(command.as_std().get_program(), "munrel-no-such-program");
    }
}
