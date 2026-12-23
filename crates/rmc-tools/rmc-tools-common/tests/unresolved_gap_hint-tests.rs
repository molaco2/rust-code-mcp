use super::*;

fn gap_row(path: &str, start: u32, reason: ResolutionGapKind) -> DeclarationGapRow {
    DeclarationGapRow {
        path: Some(path.to_owned()),
        span: Some((start, start + 10)),
        reason,
        file: None,
        compilation: None,
    }
}

fn incomplete(gaps: Vec<DeclarationGapRow>) -> DeclarationCompleteness {
    DeclarationCompleteness::Incomplete {
        total_gaps: gaps.len(),
        gaps,
        unavailable: Vec::new(),
        total_unavailable: 0,
        truncated: false,
    }
}

#[test]
fn complete_unavailable_and_non_macro_gap_hint_classification() {
    let clean = [
        DeclarationCompleteness::Complete { keys: 2 },
        DeclarationCompleteness::Unavailable {
            files: Vec::new(),
            total_files: 1,
            truncated: false,
        },
    ];
    assert_eq!(summarize_completeness("app::a".into(), "T", &clean), None);

    let gap = gap_row("src/dropped.rs", 1, ResolutionGapKind::UnresolvedPath);
    let hint = summarize_completeness("app::dropped".into(), "Hidden", &[incomplete(vec![gap])])
        .expect("non-macro gap should yield a hint");
    assert_eq!(hint.hint, "declarations_incomplete");
    assert_eq!((hint.gap_count, hint.macro_gap_count), (1, 0));
    assert!(hint.guidance.contains(r#"workspace(action="search""#));
    assert!(is_macro_declaration_gap(&ResolutionGapKind::IncludeMacro));
}

#[test]
fn macro_gaps_dedup_prioritize_files_and_attach_to_error() {
    let macro_gap = gap_row("src/keybinds.rs", 12, ResolutionGapKind::GeneratedMacro);
    let other_gap = gap_row("src/alpha.rs", 4, ResolutionGapKind::UnresolvedPath);
    let hint = summarize_completeness(
        "tui_ui::keybinds".into(),
        "PromptAction",
        &[
            incomplete(vec![other_gap, macro_gap.clone()]),
            incomplete(vec![macro_gap]),
        ],
    )
    .expect("incomplete scope should yield a hint");

    assert_eq!(hint.hint, "macro_expansion_gap_possible");
    assert_eq!(hint.scope, "tui_ui::keybinds");
    assert_eq!((hint.gap_count, hint.macro_gap_count), (2, 1));
    assert_eq!(hint.sample_files, ["src/keybinds.rs", "src/alpha.rs"]);
    assert!(
        hint.guidance
            .contains(r#"workspace(action="search", query="PromptAction")"#),
        "{}",
        hint.guidance
    );

    let mut err = McpError::invalid_params(
        "qualified name did not resolve: tui_ui::keybinds::PromptAction",
        Some(serde_json::json!({ "kind": "unresolved_name" })),
    );
    hint.attach_to_error(&mut err);
    assert!(err.message.contains(&hint.guidance));
    let attached = &err.data.as_ref().expect("data")["declaration_gap_hint"];
    assert_eq!(attached["hint"], "macro_expansion_gap_possible");
    assert_eq!(attached["macro_gap_count"], 1);
}
