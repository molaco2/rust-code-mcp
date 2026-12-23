//! `shlex`-based line parser for `rmc repl`.

use std::path::PathBuf;

/// Parsed REPL user directive or tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplAction {
    Empty,
    Help(Vec<String>),
    Tools,
    Last,
    Save(PathBuf),
    Quit,
    Run(Vec<String>),
}

/// Typed REPL line-parsing error.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ReplError {
    #[error("unmatched quote in REPL input")]
    UnmatchedQuote,
    #[error(":save requires a destination path")]
    MissingSavePath,
    #[error("unknown REPL command '{0}' (try :help, :tools, :last, :save, :quit)")]
    UnknownDirective(String),
}

/// Parses one raw REPL line into a [`ReplAction`].
pub(crate) fn parse_line(line: &str) -> Result<ReplAction, ReplError> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(ReplAction::Empty);
    }
    let words = shlex::split(trimmed).ok_or(ReplError::UnmatchedQuote)?;
    let Some((first, rest)) = words.split_first() else {
        return Ok(ReplAction::Empty);
    };
    if !first.starts_with(':') {
        return Ok(ReplAction::Run(words));
    }
    match first.as_str() {
        ":help" | ":h" => Ok(ReplAction::Help(rest.to_vec())),
        ":tools" => Ok(ReplAction::Tools),
        ":last" => Ok(ReplAction::Last),
        ":save" => {
            let path = rest.first().ok_or(ReplError::MissingSavePath)?;
            Ok(ReplAction::Save(PathBuf::from(path)))
        }
        ":quit" | ":q" | ":exit" => Ok(ReplAction::Quit),
        other => Err(ReplError::UnknownDirective(other.to_owned())),
    }
}

#[cfg(test)]
#[path = "../tests/repl-tests.rs"]
mod tests;
