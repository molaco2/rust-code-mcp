use std::sync::Arc;

use rmcp::model::{JsonObject, Tool, ToolAnnotations};

use super::{MutationPolicy, is_write_capable_tool};

fn fake_tool(name: &str, ro: Option<bool>, destr: Option<bool>) -> Tool {
    let mut tool = Tool::new(name.to_owned(), "test", Arc::new(JsonObject::new()));
    let mut ann = ToolAnnotations::new();
    ann.read_only_hint = ro;
    ann.destructive_hint = destr;
    tool.annotations = Some(ann);
    tool
}

#[test]
fn policy_enforces_names_and_annotations() {
    assert!(MutationPolicy::ReadOnly.check("act", None).is_err());
    assert!(MutationPolicy::AllowMutations.check("act", None).is_ok());
    let w = fake_tool("custom_apply", Some(false), None);
    let d = fake_tool("custom_drop", None, Some(true));
    let r = fake_tool("observe", Some(true), Some(false));
    assert!(is_write_capable_tool("custom_apply", Some(&w)));
    assert!(is_write_capable_tool("custom_drop", Some(&d)));
    assert!(MutationPolicy::ReadOnly.check("observe", Some(&r)).is_ok());
}
