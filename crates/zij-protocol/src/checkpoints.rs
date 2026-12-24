//! Checkpoint request and response payloads shared by clients and daemon.

use serde::{Deserialize, Serialize};

pub const HARDLINK_OVERRIDE_REQUIRED_PREFIX: &str = "checkpoint-hardlink-override-required:";
pub const EXTERNAL_GIT_APPROVAL_REQUIRED_PREFIX: &str =
    "checkpoint-external-git-approval-required:";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: String,
    pub name: String,
    pub commit: Option<String>,
    pub files: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteApprovals {
    #[serde(default)]
    pub hardlink_paths: Vec<String>,
    #[serde(default)]
    pub external_git_dir: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Operation {
    Create {
        name: String,
        #[serde(default)]
        approvals: WriteApprovals,
    },
    List {
        #[serde(default)]
        approvals: WriteApprovals,
    },
    Apply {
        checkpoint: Checkpoint,
        #[serde(default)]
        approvals: WriteApprovals,
    },
}

#[cfg(test)]
mod tests {
    use super::{Operation, WriteApprovals};

    #[test]
    fn operation_uses_the_shared_checkpoint_wire_shape() {
        let operation = Operation::Create {
            name: "before edit".into(),
            approvals: WriteApprovals {
                hardlink_paths: vec!["src/main.rs".into()],
                external_git_dir: None,
            },
        };
        let value = serde_json::to_value(&operation).expect("serialize checkpoint operation");
        assert_eq!(value["operation"], "create");
        assert_eq!(value["name"], "before edit");
        assert_eq!(value["approvals"]["hardlink_paths"][0], "src/main.rs");
        assert_eq!(
            serde_json::from_value::<Operation>(value).expect("deserialize checkpoint operation"),
            operation
        );
    }
}
