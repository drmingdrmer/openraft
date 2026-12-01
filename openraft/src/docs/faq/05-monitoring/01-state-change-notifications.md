### How to get notified when the server state changes?

To monitor the state of a Raft node,
it's recommended to subscribe to updates in the [`RaftMetrics`][]
by calling [`Raft::metrics()`][].
It returns a watch receiver of the runtime;
import the [`WatchReceiver`][] trait to call its methods.

[`WatchReceiver::borrow_and_update()`][] returns the latest metrics and marks them as seen,
so that the following `changed()` waits for a newer value.
Its guard can hold a read lock that blocks Raft from publishing new metrics:
copy or clone the needed fields into locals,
so that the guard is released before calling application code or `.await`.

The following code snippet provides an example of how to wait for changes in `RaftMetrics` until a leader is elected:

```ignore
use openraft::async_runtime::WatchReceiver;

let mut rx = raft.metrics();
loop {
    let current_leader = rx.borrow_and_update().current_leader.clone();
    if let Some(l) = current_leader {
        return Ok(Some(l));
    }

    rx.changed().await?;
}
```

The second example calls a function when the current node becomes the leader:

```ignore
use openraft::ServerState;
use openraft::async_runtime::WatchReceiver;

let mut rx = raft.metrics();
loop {
    let state = rx.borrow_and_update().state;
    if state == ServerState::Leader {
         app_init_leader();
    }

    rx.changed().await?;
}
```

There is also:
- a [`RaftServerMetrics`][] struct that provides only server/cluster related metrics,
  including node id, vote, server state, current leader, etc.,
- and a [`RaftDataMetrics`][] struct that provides only data related metrics,
  such as log, snapshot, etc.

If you are only interested in server metrics, but not data metrics,
subscribe [`RaftServerMetrics`][] with [`Raft::server_metrics()`][] instead.
For example:

```ignore
use openraft::ServerState;
use openraft::async_runtime::WatchReceiver;

let mut rx = raft.server_metrics();
loop {
    let state = rx.borrow_and_update().state;
    if state == ServerState::Leader {
         app_init_leader();
    }

    rx.changed().await?;
}
```

[`RaftMetrics`]: `crate::metrics::RaftMetrics`
[`Raft::metrics()`]: `crate::Raft::metrics`
[`WatchReceiver`]: `crate::async_runtime::WatchReceiver`
[`WatchReceiver::borrow_and_update()`]: `crate::async_runtime::WatchReceiver::borrow_and_update`
[`RaftServerMetrics`]: `crate::metrics::RaftServerMetrics`
[`RaftDataMetrics`]: `crate::metrics::RaftDataMetrics`
[`Raft::server_metrics()`]: `crate::Raft::server_metrics`
