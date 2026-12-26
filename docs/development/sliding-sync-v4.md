# Sliding sync v4

`palpo_core::client::sync_events::v4` contains independent request and response
models behind `unstable-msc4186`, adapted from
[Ruma 472a23e](https://github.com/ruma/ruma/commit/472a23ef86bc0bb40a22d856fc0af539eb9d71b7).
Ruma's MIT permission notice is retained beside the models.

The new contract places `conn_id`, `pos`, `timeout` and `set_presence` in the
JSON body. Lists use one optional inclusive range; omitting it means all
matching rooms. Required state uses include/exclude matchers and explicit lazy
membership loading. List filters preserve the difference between omitted,
true and false. Numeric ranges, limits and response counters use JavaScript-safe
unsigned integers. Call `validate()` before mutating connection state to reject
reversed ranges and more than 100 lists or room subscriptions.

Room responses distinguish full data from stripped invite/knock state. Omitted
name/avatar fields mean unchanged, while JSON null clears them. Required state
can contain deleted-state stubs; these differ from an event with empty or null
content. Extension models follow the updated typing, to-device, E2EE, account
data and receipts contracts. Existing optional profile, presence, sticky-event
and subscription extensions remain feature-gated. Unknown extensions survive
JSON round trips.

## Server behavior

Build `palpo` with `--features sync-v4` to register the authenticated
`POST /_matrix/client/v4/sync` [handler](../../crates/server/src/routing/client/sync_v4.rs).
The [discovery table](../protocol-capabilities.md#simplified-sliding-sync-v4)
lists the flags and implemented extensions. The existing unstable route
continues to use its own models and connection state. An extension that
round-trips through the core model still needs a server handler to deliver data.

Send the complete configuration each time. Return the last received `pos`
in the next request body to acknowledge that snapshot. Requests sharing the
same user, device and connection ID serialize on that connection. The server
caps long polls at 30 seconds and timelines at 100 events per room.
The process keeps up to 16 connections per device and 1,024 in total.
Idle entries can expire after one hour or be evicted earlier under pressure.
On `M_UNKNOWN_POS`, omit `pos` to start again.

For to-device messages, return `extensions.to_device.next_batch` as
`extensions.to_device.since` on the next enabled request. This acknowledgement
is independent of the room position. The limit defaults to 100, is capped at
100 and must be positive.

## Regression coverage

`sync_v4_flags_are_advertised_only_when_built_in` checks discovery. The
[HTTP tests](../../crates/server/src/sync_v5/lazy_member_tests.rs)
`database_v4_sync_windows_state_and_positions` and
`database_v4_sync_extensions_and_threads` exercise window changes, state
exclusions, position scope, retries and extension delivery. Thread assertions
also require `unstable-msc4360`. Run each HTTP test on a fresh, dedicated
PostgreSQL database with `PALPO_TEST_DATABASE_URL` set.
