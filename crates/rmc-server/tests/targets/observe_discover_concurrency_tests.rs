use rmc_tools_observe::observe::observe;
use rmc_tools_observe::observe::test_support::*;
use rmc_tools_params_request::{GotoParams, ObserveParams, ObserveRequest, ReadViewOptionsParams};

/// 10.10–10.12: concurrent observe and discover requests on one workspace overlap with a reader
/// that holds the shared guard the whole time, all complete, and each response renders the one
/// published revision (the observe cursor binds its graph id; discover finds its item).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_observe_and_discover_reads_overlap_on_one_graph_revision() {
    let runtime = rmc_tools_test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let directory = temp.path().display().to_string();
    let expected = snapshot_graph_binding(&open_test_snapshot(&runtime, &directory));
    let workspace = runtime.admit_workspace(temp.path()).unwrap();
    let held = runtime
        .workspace_locks()
        .lock_shared_root(&workspace, temp.path())
        .await;

    let observers = (0..2)
        .map(|_| {
            let (runtime, directory) = (runtime.clone(), directory.clone());
            tokio::spawn(async move { paged_body_graph_binding(&runtime, directory).await })
        })
        .collect::<Vec<_>>();
    let discoverers = (0..2)
        .map(|_| {
            let (runtime, directory) = (runtime.clone(), directory.clone());
            tokio::spawn(async move {
                rmc_tools_discover::discover::discover(
                    lookup_callee(directory),
                    &runtime,
                    runtime.workspace_locks(),
                    None,
                )
                .await
            })
        })
        .collect::<Vec<_>>();
    for observer in observers {
        let binding = tokio::time::timeout(READ_HANG, observer)
            .await
            .expect("observe finishes")
            .expect("observe joins");
        assert_eq!(binding, expected, "one response, one graph revision");
    }
    for discoverer in discoverers {
        let result = tokio::time::timeout(READ_HANG, discoverer)
            .await
            .expect("discover finishes")
            .expect("discover joins")
            .expect("discover result");
        let json: serde_json::Value =
            serde_json::from_str(&first_text(&result)).expect("discover JSON");
        assert!(json.to_string().contains("fixture::callee"), "{json}");
    }
    drop(held);
}

/// 10.09: observation failures keep each endpoint's mapping. On-point slice 2 (changed on
/// purpose): an unreadable workspace fingerprint is answered by `observe` and `discover` from the
/// snapshot with the `stale_answer` marker, whose workspace fingerprint is `unknown` (before: an
/// internal error for a strict observe and a stale compact refusal for discover); it is still the
/// unfingerprinted refusal for `delete_cascade`. A CURRENT that fails to open is an internal
/// `open_current` error for observe and a requires-setup refusal for `discover`.
#[tokio::test]
async fn observation_failures_keep_each_endpoint_mapping() {
    use std::os::unix::ffi::OsStrExt;
    let runtime = rmc_tools_test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let cleanup = persist_synthetic_observe_fixture(temp.path());
    let directory = temp.path().display().to_string();
    let goto = |allow_stale: bool| ObserveParams {
        workspace: directory.clone(),
        request: ObserveRequest::Goto(GotoParams {
            target: callee_target(),
            budget: None,
            allow_stale_snapshot: Some(allow_stale),
            exports_consumer: None,
            exports_kind: None,
            view_options: ReadViewOptionsParams::default(),
        }),
    };
    let bad = temp
        .path()
        .join(std::ffi::OsStr::from_bytes(b"src/bad\xff.rs"));
    std::fs::write(&bad, "pub fn bad() {}\n").unwrap();

    let unknown_marker = |json: &serde_json::Value| {
        json["diagnostics"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["kind"] == "stale_answer"))
            .is_some_and(|marker| marker["workspace_fingerprint"] == "unknown")
    };
    for allow_stale in [false, true] {
        let observed = observe(goto(allow_stale), &runtime)
            .await
            .expect("an unfingerprinted observe answers from the snapshot");
        let json: serde_json::Value = serde_json::from_str(&first_text(&observed)).unwrap();
        assert!(unknown_marker(&json), "{json}");
    }

    let locks = runtime.workspace_locks().clone();
    let discovered = rmc_tools_discover::discover::discover(
        lookup_callee(directory.clone()),
        &runtime,
        &locks,
        None,
    )
    .await
    .expect("discover result");
    let json: serde_json::Value = serde_json::from_str(&first_text(&discovered)).unwrap();
    assert_ne!(json["status"], "stale", "{json}");
    assert!(unknown_marker(&json), "{json}");

    #[cfg(feature = "rust-edit")]
    let cascade = rmc_tools_lifecycle::edit::simulate_edit(
        &runtime,
        serde_json::from_value(serde_json::json!({
            "workspace": directory.clone(),
            "delete_cascade": { "target": { "kind": "qualified", "path": "fixture::callee" } }
        }))
        .expect("delete_cascade request"),
    )
    .await
    .expect("cascade refusal");
    #[cfg(feature = "rust-edit")]
    let json: serde_json::Value = serde_json::from_str(&first_text(&cascade)).unwrap();
    #[cfg(feature = "rust-edit")]
    assert_eq!(json["status"], "stale", "{json}");
    #[cfg(feature = "rust-edit")]
    assert!(
        json["diagnostics"][0]
            .get("current_fingerprint")
            .is_none_or(serde_json::Value::is_null),
        "{json}"
    );
    #[cfg(feature = "rust-edit")]
    assert!(json.get("retry").is_none(), "{json}");
    std::fs::remove_file(&bad).unwrap();

    rmc_graph_store::test_seed_legacy_v20_snapshot(&cleanup.graph_store).unwrap();
    let error = observe(goto(true), &runtime)
        .await
        .expect_err("a CURRENT that fails to open is an internal error");
    assert!(
        error.message.starts_with("open_current:"),
        "{}",
        error.message
    );
    let discovered = rmc_tools_discover::discover::discover(
        lookup_callee(directory.clone()),
        &runtime,
        &locks,
        None,
    )
    .await
    .expect("discover result on unreadable CURRENT");
    let json: serde_json::Value = serde_json::from_str(&first_text(&discovered)).unwrap();
    assert_eq!(json["status"], "requires_setup", "{json}");
}
