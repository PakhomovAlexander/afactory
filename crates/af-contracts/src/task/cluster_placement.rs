//! The owner-selected cluster destination and required hosts of a native Task plan.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{is_name, require};

pub const CLUSTER_TASK_PLACEMENT_V1: &str = "af/ClusterTaskPlacement@1";
pub const MAX_REQUIRED_HOSTS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClusterTaskPlacementVersion {
    #[serde(rename = "af/cluster-task-placement@1")]
    V1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterTaskPlacementV1 {
    pub schema: ClusterTaskPlacementVersion,
    pub context: String,
    pub attach_plan_id: String,
    pub required_hosts: BTreeMap<String, String>,
}

impl ClusterTaskPlacementV1 {
    pub fn validate(&self) -> Result<(), String> {
        fn label(value: &str) -> bool {
            !value.is_empty()
                && value.len() <= 64
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        }
        require(
            label(&self.context)
                && crate::is_digest(&self.attach_plan_id)
                && self.required_hosts.len() <= MAX_REQUIRED_HOSTS
                && self.required_hosts.iter().all(|(node, host)| {
                    node.len() <= 1024 && node.split('.').all(is_name) && label(host)
                }),
            "Invalid captured cluster context, attach plan or required host selector",
        )
    }
}
