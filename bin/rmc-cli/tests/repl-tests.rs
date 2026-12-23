use std::path::PathBuf;

use super::{ReplAction, ReplError, parse_line};

#[test]
fn repl_parses_directives_comments_and_tool_lines() {
    assert_eq!(parse_line("   # note").unwrap(), ReplAction::Empty);
    assert_eq!(parse_line(":quit").unwrap(), ReplAction::Quit);
    assert_eq!(parse_line(":tools").unwrap(), ReplAction::Tools);
    assert_eq!(parse_line(":last").unwrap(), ReplAction::Last);
    assert_eq!(
        parse_line(":save out/req.json").unwrap(),
        ReplAction::Save(PathBuf::from("out/req.json"))
    );
    let words: Vec<String> = ["discover", "by-content", "retry logic", "-n", "5"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        parse_line(r#"discover by-content "retry logic" -n 5"#).unwrap(),
        ReplAction::Run(words)
    );
    assert_eq!(
        parse_line("discover \"unclosed"),
        Err(ReplError::UnmatchedQuote)
    );
    assert_eq!(parse_line(":save"), Err(ReplError::MissingSavePath));
    assert!(matches!(
        parse_line(":bogus"),
        Err(ReplError::UnknownDirective(_))
    ));
}
