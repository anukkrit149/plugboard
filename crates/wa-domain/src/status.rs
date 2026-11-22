use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AccountStatus {
    Unlinked,
    Linking,
    Connecting,
    Connected,
    Reconnecting,
    LoggedOut,
    TempBanned { until_ms: i64 },
    Outdated,
    Replaced,
}
