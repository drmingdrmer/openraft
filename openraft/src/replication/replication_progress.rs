use crate::RaftTypeConfig;
use crate::type_config::alias::LogIdOf;

/// Tracks the log replication state for a follower from the leader's perspective.
#[derive(Clone, Debug)]
#[derive(PartialEq, Eq)]
pub(crate) struct ReplicationProgress<C>
where C: RaftTypeConfig
{
    /// The last log id known to match on the follower.
    ///
    /// All logs up to and including this id are confirmed to exist on the follower.
    pub(crate) remote_matched: Option<LogIdOf<C>>,
}
