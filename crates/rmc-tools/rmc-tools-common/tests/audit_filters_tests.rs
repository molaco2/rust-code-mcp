
use super::*;
use rmc_graph_query::model::{AuditUncertainty, UnsafeAuditFinding, UnsafeKind};

fn uncertainty(reason: &str, file: Option<&str>) -> AuditUncertainty {
    AuditUncertainty {
        file: file.map(str::to_string),
        span: None,
        capability: "source_parsing".into(),
        reason: reason.into(),
        gap_ids: Vec::new(),
    }
}

fn finding(file: &str, kind: &str) -> UnsafeAuditFinding {
    UnsafeAuditFinding {
        kind: UnsafeKind::Block,
        file: file.into(),
        span: (0, 1),
        line_count: 1,
        enclosing_function: None,
        enclosing_function_name: None,
        target_kind: Some(kind.into()),
        has_safety_comment: false,
        macro_output: None,
    }
}

#[test]
fn uncertainties_by_reason_matches_detail_union() {
    let rows = vec![
        uncertainty("gap_a", Some("crates/a.rs")),
        uncertainty("gap_b", Some("crates/b.rs")),
        uncertainty("gap_a", Some("crates/c.rs")),
        uncertainty("gap_a", Some("vendor/x.rs")),
    ];
    let filtered = filter_uncertainties(rows.clone(), AuditSourceScope::Local);
    let by_reason = count_uncertainties_by_reason(&filtered);
    assert_eq!(by_reason.get("gap_a"), Some(&2));
    assert_eq!(by_reason.get("gap_b"), Some(&1));
    assert_eq!(
        by_reason.values().sum::<usize>(),
        filtered.len(),
        "compact reason totals must equal filtered detail union"
    );
    assert!(
        !filtered
            .iter()
            .any(|u| { u.file.as_deref().is_some_and(|p| p.starts_with("vendor/")) })
    );
}

#[test]
fn summary_mode_omits_uncertainty_vector_and_stays_under_byte_cap() {
    let mut uncertainties = Vec::new();
    for i in 0..500 {
        uncertainties.push(uncertainty(
            if i % 2 == 0 {
                "reason_even"
            } else {
                "reason_odd"
            },
            Some(&format!("crates/f{i}.rs")),
        ));
    }
    let findings: Vec<_> = (0..100)
        .map(|i| {
            finding(
                &format!("crates/f{i}.rs"),
                if i % 3 == 0 { "test" } else { "lib" },
            )
        })
        .collect();
    let allowed = normalize_target_kinds(&Some(vec![CrateTargetKind::Lib]));
    let findings = filter_unsafe_findings(findings, allowed.as_ref(), AuditSourceScope::Local);
    let uncertainties = filter_uncertainties(uncertainties, AuditSourceScope::Local);
    let by_reason = count_uncertainties_by_reason(&uncertainties);
    let by_kind = count_findings_by_target_kind(&findings);
    let (details, uncertainty_total, returned) =
        page_uncertainties(uncertainties.clone(), false, 0, 50);
    assert!(details.is_none());
    assert_eq!(returned, 0);
    assert_eq!(uncertainty_total, uncertainties.len());

    #[derive(serde::Serialize)]
    struct Compact {
        finding_count: usize,
        uncertainty_count: usize,
        uncertainties_by_reason: BTreeMap<String, usize>,
        totals_by_target_kind: BTreeMap<String, usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        uncertainties: Option<Vec<AuditUncertainty>>,
        findings: Vec<UnsafeAuditFinding>,
    }
    let body = serde_json::to_vec(&Compact {
        finding_count: findings.len(),
        uncertainty_count: uncertainties.len(),
        uncertainties_by_reason: by_reason,
        totals_by_target_kind: by_kind,
        uncertainties: details,
        findings: Vec::new(),
    })
    .expect("serialize compact");
    // Agent-usable summary: counts only, well under a monorepo dump of 3k+ rows.
    assert!(
        body.len() < 8_192,
        "summary payload should stay under 8KiB, got {} bytes",
        body.len()
    );
    assert!(!String::from_utf8_lossy(&body).contains("gap_ids"));
}

#[test]
fn detail_pages_union_to_uncertainty_total() {
    let rows: Vec<_> = (0..120)
        .map(|i| uncertainty("same", Some(&format!("crates/{i}.rs"))))
        .collect();
    let total = rows.len();
    let mut seen = 0;
    let mut offset = 0;
    let limit = 50;
    while offset < total {
        let (page, page_total, returned) = page_uncertainties(rows.clone(), true, offset, limit);
        assert_eq!(page_total, total);
        seen += returned;
        offset += limit;
        assert_eq!(page.expect("details").len(), returned);
    }
    assert_eq!(seen, total);
}
