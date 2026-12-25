use eidetica::{Snapshot, entry::ID};
use serde_json::json;

/// The persisted wire fixture. The compatible unit reader checks these exact
/// bytes against the dormant writer, without exposing either in the library API.
pub fn pinned_descriptor(root: &ID, with_alias_settings: bool) -> (String, String) {
    let mut operations = vec![
        "append-v1",
        "fenced-turn-v1",
        "pinned-executions-v1",
        "replace-v1",
    ];
    if with_alias_settings {
        operations.insert(0, "alias-call-settings-v2");
    }
    let text = json!({
        "context_semantics": 1,
        "encoding": 1,
        "legacy": {
            "adapter_version": 1,
            "database": root.to_string(),
            "frontier": Snapshot::from([root.clone()]),
        },
        "renderer": 1,
        "required_operations": operations,
        "version": 1,
    })
    .to_string();
    let key = format!("h{}", blake3::hash(text.as_bytes()).to_hex());
    (key, text)
}
