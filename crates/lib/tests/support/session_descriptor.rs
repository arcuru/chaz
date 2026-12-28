use eidetica::{Snapshot, entry::ID};
use serde_json::json;

// Unit tests of the decoder only need `pinned_descriptor`; binary and
// integration tests also construct the signed disposable Stores.
#[allow(unused_macros)]
macro_rules! wire_store {
    ($name:ident, $type_id:literal) => {
        struct $name(eidetica::store::DocStore);

        impl eidetica::Registered for $name {
            fn type_id() -> &'static str {
                $type_id
            }
        }

        #[async_trait::async_trait]
        impl eidetica::Store for $name {
            type Data = eidetica::crdt::Doc;

            async fn load(txn: &eidetica::Transaction, name: String) -> eidetica::Result<Self> {
                Ok(Self(eidetica::store::DocStore::load(txn, name).await?))
            }

            fn name(&self) -> &str {
                self.0.name()
            }

            fn transaction(&self) -> &eidetica::Transaction {
                self.0.transaction()
            }
        }
    };
}

#[allow(unused_imports)]
pub(crate) use wire_store;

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
    atom(text)
}

pub fn atom(text: String) -> (String, String) {
    (format!("h{}", blake3::hash(text.as_bytes()).to_hex()), text)
}
