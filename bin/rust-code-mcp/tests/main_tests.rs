use super::*;

fn parse(args: &[&str]) -> Result<Invocation, String> {
    parse_args(args.iter().map(OsString::from))
}

fn serve(args: &[&str]) -> ServerArgs {
    match parse(args).expect("valid arguments") {
        Invocation::Serve(args) => args,
        Invocation::Help => panic!("unexpected help"),
    }
}

#[test]
fn no_arguments_use_every_default() {
    assert_eq!(serve(&[]), ServerArgs::default());
}

#[test]
fn each_flag_is_accepted_alone_with_either_value_form() {
    assert_eq!(
        serve(&["--artifact-root", "/a"]).artifact_root,
        Some(PathBuf::from("/a"))
    );
    assert_eq!(
        serve(&["--artifact-root=/a"]).artifact_root,
        Some(PathBuf::from("/a"))
    );
    assert_eq!(
        serve(&["--unit-inputs", "/u.json"]).unit_inputs,
        Some(PathBuf::from("/u.json"))
    );
    assert_eq!(
        serve(&["--unit-inputs=/dir"]).unit_inputs,
        Some(PathBuf::from("/dir"))
    );
    for a in [
        &["--embedding-profiles", "/p"][..],
        &["--embedding-profiles=/p"],
    ] {
        assert_eq!(serve(a).embedding_profiles, Some("/p".into()));
    }
    assert!(serve(&["--legacy-cargo"]).legacy_cargo);
}

#[test]
fn flags_combine_in_any_order() {
    let args = serve(&["--unit-inputs", "/u", "--artifact-root", "/a"]);
    assert_eq!(
        (args.artifact_root, args.unit_inputs, args.legacy_cargo),
        (Some("/a".into()), Some("/u".into()), false)
    );
    let args = serve(&["--legacy-cargo", "--artifact-root", "/a"]);
    assert_eq!(
        (args.artifact_root, args.unit_inputs, args.legacy_cargo),
        (Some("/a".into()), None, true)
    );
}

#[test]
fn legacy_cargo_and_unit_inputs_together_are_a_usage_error() {
    for args in [
        &["--legacy-cargo", "--unit-inputs", "/u"][..],
        &["--unit-inputs=/u", "--legacy-cargo"][..],
    ] {
        let error = parse(args).unwrap_err();
        assert!(
            error.contains("mutually exclusive") && error.contains("usage: rust-code-mcp"),
            "{error}"
        );
    }
}

#[test]
fn missing_values_repeats_and_unknown_arguments_are_usage_errors() {
    for args in [
        &["--artifact-root"][..],
        &["--unit-inputs"][..],
        &["--unit-inputs="][..],
        &["--embedding-profiles"][..],
        &["--embedding-profiles="][..],
        &["--embedding-profiles", "/a", "--embedding-profiles", "/b"][..],
        &["--artifact-root", "/a", "--artifact-root", "/b"][..],
        &["--legacy-cargo", "--legacy-cargo"][..],
        &["--legacy-cargo=1"][..],
        &["--bogus"][..],
        &["positional"][..],
    ] {
        let error = parse(args).unwrap_err();
        assert!(error.contains("usage: rust-code-mcp"), "{args:?}: {error}");
    }
}

#[test]
fn help_prints_the_usage_text() {
    assert_eq!(parse(&["--help"]), Ok(Invocation::Help));
    assert_eq!(parse(&["-h"]), Ok(Invocation::Help));
    for flag in [
        "--artifact-root",
        "--unit-inputs",
        "--legacy-cargo",
        "--embedding-profiles",
        "RMC_UNIT_INPUTS",
        "RMC_LEGACY_CARGO",
        EMBEDDING_PROFILES_ENV,
        "embedding_profiles.toml",
        "rmc-input-capture",
    ] {
        assert!(USAGE.contains(flag), "usage omits {flag}");
    }
}

#[test]
fn removed_rmc_mode_env_fails_closed_for_every_value() {
    assert_eq!(reject_removed_rmc_mode_env(None), Ok(()));
    for value in [
        "read_only",
        "development_token_required",
        "development_immediate",
        "",
        "bogus",
    ] {
        let error = reject_removed_rmc_mode_env(Some(OsStr::new(value)))
            .expect_err("RMC_MODE must fail closed");
        assert!(error.contains("RMC_MODE"), "{value}: {error}");
        assert!(error.contains("--features rust-edit"), "{value}: {error}");
    }
}
