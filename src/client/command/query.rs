use rmcp::schemars;
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use crate::client::command::command_details::{CommandDetails, CommandState, QueueType, Stage};

/// The most commands returned, unless a limit is given.
pub const DEFAULT_LIMIT: usize = 100;
/// The most commands returned, whatever limit is given.
pub const MAX_LIMIT: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    Asc, Desc,
}

/// Which commands to list. A command must match every filter given, and any one of the values of
/// a filter that takes several. Times are in milliseconds since the Unix epoch.
// the doc comments are shown to clients, as the REST and MCP parameter descriptions
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, IntoParams, JsonSchema)]
#[into_params(parameter_in = Query)]
#[serde(default, deny_unknown_fields)]
pub struct CommandQuery {
    /// The most commands to return: 100 by default, and at most 1,000.
    pub limit: Option<usize>,
    /// How many matching commands to skip. 0 by default.
    pub offset: usize,
    /// `desc` (newest first, the default) or `asc`. With `updated_since`, the order commands last
    /// changed in, and `asc` is the default.
    #[param(inline)]
    pub order: Option<SortOrder>,
    /// Only commands in one of these states.
    #[param(style = Form, explode)]
    pub state: Vec<CommandState>,
    /// Only commands at one of these stages.
    #[param(style = Form, explode)]
    pub stage: Vec<Stage>,
    /// Only commands on one of these types of queue.
    #[param(style = Form, explode)]
    pub queue: Vec<QueueType>,
    /// Only commands with one of these names, e.g. `CreatePublicDataCommand`.
    #[param(style = Form, explode)]
    pub name: Vec<String>,
    /// Only commands that write to this address, in hex.
    pub address: Option<String>,
    /// Only commands with chunks paid for in this batch.
    pub batch_id: Option<String>,
    /// Only commands queued at or after this time.
    pub from: Option<u64>,
    /// Only commands queued at or before this time.
    pub to: Option<u64>,
    /// Only commands changed at or after this time, the one that changed longest ago first.
    pub updated_since: Option<u64>,
}

impl CommandQuery {
    /// The limit to use: the default if none was given, and never over the maximum.
    pub fn effective_limit(&self) -> usize {
        self.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT)
    }

    pub fn effective_order(&self) -> SortOrder {
        self.order.unwrap_or(if self.updated_since.is_some() { SortOrder::Asc } else { SortOrder::Desc })
    }

    pub fn matches(&self, details: &CommandDetails) -> bool {
        (self.state.is_empty() || self.state.contains(details.state()))
            && (self.stage.is_empty() || details.stage().is_some_and(|stage| self.stage.contains(&stage)))
            && (self.queue.is_empty() || self.queue.contains(&details.queue().queue_type))
            && (self.name.is_empty() || self.name.contains(details.name()))
            && self.address.as_ref().is_none_or(|address|
                details.payload().address.as_ref().is_some_and(|written| written.eq_ignore_ascii_case(address)))
            && self.batch_id.as_ref().is_none_or(|batch_id| details.batch_ids().contains(batch_id))
            && self.from.is_none_or(|from| details.waiting_at() >= from)
            && self.to.is_none_or(|to| details.waiting_at() <= to)
            && self.updated_since.is_none_or(|since| details.updated_at() >= since)
    }
}
