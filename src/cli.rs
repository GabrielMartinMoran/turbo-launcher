//! Command-line actions for the resident launcher.
//!
//! This module stays free of GTK so the parser can be tested without a
//! display server.

use std::ffi::OsStr;

/// Short reminder printed when an invocation is rejected.
pub const USAGE: &str = "usage: turbo-launcher [--background | --show | --quit]";

/// One action accepted by the resident process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Keep one resident process with the palette retained but hidden.
    StartHidden,
    /// Present and focus the retained palette, starting the process if needed.
    Present,
    /// Stop the resident process.
    Stop,
}

/// The invocation carried an action the launcher does not implement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageError;

/// Parses the arguments that follow the program name.
///
/// No arguments is the launcher's default activation and presents the palette.
pub fn parse<I, S>(arguments: I) -> Result<Command, UsageError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut arguments = arguments.into_iter();
    let action = arguments.next();
    if arguments.next().is_some() {
        return Err(UsageError);
    }

    let Some(action) = action else {
        return Ok(Command::Present);
    };

    let Some(flag) = action.as_ref().to_str() else {
        return Err(UsageError);
    };

    command_for(flag).ok_or(UsageError)
}

fn command_for(flag: &str) -> Option<Command> {
    match flag {
        "--background" => Some(Command::StartHidden),
        "--show" => Some(Command::Present),
        "--quit" => Some(Command::Stop),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{parse, Command};

    #[test]
    fn background_starts_hidden() {
        assert_eq!(parse(["--background"]), Ok(Command::StartHidden));
    }

    #[test]
    fn show_presents_palette() {
        assert_eq!(parse(["--show"]), Ok(Command::Present));
    }

    #[test]
    fn quit_stops_application() {
        assert_eq!(parse(["--quit"]), Ok(Command::Stop));
    }

    #[test]
    fn unknown_argument_is_usage_error() {
        assert!(parse(["--unknown"]).is_err());
    }

    #[test]
    fn missing_argument_presents_palette() {
        assert_eq!(parse(std::iter::empty::<&str>()), Ok(Command::Present));
    }

    #[test]
    fn extra_arguments_are_usage_error() {
        assert!(parse(["--show", "--quit"]).is_err());
    }
}
