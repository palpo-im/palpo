# Timeline HTTP load probe

`tests/performance_load.py` exercises a real Palpo process and PostgreSQL over
loopback HTTP, using persistent connections and a closed-loop thread pool. It
covers `/versions`, history pages of 20 and 100 events, initial sync and idle
incremental sync at configurable concurrency. Setup sends 120 messages through
the real client API into a private room. Setup and warmup are outside timings.
Size both `rc_read` and `rc_message` for the disposable fixture. Consecutive
GET scenarios share the same read bucket and can exhaust it during warmup.
`--include-writes` additionally sends unique transactions into a separate room,
so it leaves the read fixture's history unchanged. Keep the test server's
`rc_message` rate and burst high enough for the selected load and fixture setup;
rate-limit errors fail the probe rather than being retried or hidden.

Use an isolated database and a disposable `.test` server, with a local `owner`
account. Bind the server to `127.0.0.1`; disable federation and update checks.
The probe refuses remote HTTP origins, and prepare refuses a non-`.test` account.
The fixture contains an access token and must stay private and untracked.
Reports contain binary/probe SHA-256 hashes, successful request throughput,
nearest-rank p50/p95/p99, individual successful latency samples, errors, pool
capacities and query-pool telemetry deltas. Pool counters include background
activity and occasional diagnostics queue refreshes; they are not SQL counts.

For a contention comparison, pass `--include-writes --spread-rooms 32` both
when preparing and when reusing a fixture. This adds 32 more private rooms.
The probe measures the single writer room first at each concurrency, then
round-robins unique transactions across the extra rooms. Allow for room
creation rate limits and use a multiple of 32 measured requests.

On builds with `/diagnostics` timeline counters, `timeline_stage_delta` gives
sample counts, total microseconds and disjoint bucket counts per scenario.
The last bucket exceeds the largest `latency_bucket_upper_us` limit. Compare
deltas on an otherwise idle instance. These are process-wide elapsed times
including failed or cancelled work, and overlapping stages must not be added.

| Stages | Scope |
| --- | --- |
| `client_room_wait`, `client_room_hold` | PUT and POST message handlers, from waiting for the local state mutex through handler return |
| `local_append_wait`, `local_append_hold` | Local builder advisory lock query and subsequent transaction through commit or rollback. Remote policy calls separate two lock samples. Pool checkout is excluded. |
| `live_publication`, `live_push` | Live timeline appends including inbound events. Frame preparation through publication commit, then separately thread resolution through push enqueue. |
| `local_federation_enqueue` | Participating server lookup and enqueue after local append, including delivery retries |

Build using the workspace's ordinary Cargo configuration. Discover the artifact
directory with `cargo metadata --no-deps --format-version 1`; do not redirect
Cargo home, target or temporary directories. Keep frozen copies of each tested
binary and use exactly the same profile, configuration and fixture for both.
Do not build or run other benchmarks during timing intervals.

```sh
python tests/performance_load.py --prepare --password DISPOSABLE_OWNER_PASSWORD \
  --fixture target/performance/private-fixture.json \
  --binary target/performance/before --output target/performance/before-1.json \
  --requests 96 --concurrency 1 8 32

# Stop the first process and start the fixed binary against the same database.
python tests/performance_load.py \
  --fixture target/performance/private-fixture.json \
  --binary target/performance/after --output target/performance/after-1.json \
  --requests 96 --concurrency 1 8 32
```

Repeat in alternating binary order to expose machine and cache variation. Verify
that the supplied binary is the actual server executable. The probe records its
file hash but does not attest a remote process. The history-response hashes
normalize only `unsigned.age`; equal hashes compare event order, contents,
pagination and recipient metadata across runs. Inspect errors separately from
successful latency statistics; any measured error exits nonzero. Warmup failures
also fail the run.

This is a diagnostic read workload, not a production capacity estimate. It does
not measure distributed federation, large-room state, sustained writes,
multi-process operation or long-poll fanout. Debug builds help locate excess
database work, but publish capacity numbers only after optimized builds and
representative deployment workloads. More concurrent clients than query-pool
connections deliberately tests queueing pressure.

## Storage regression

`room::timeline::batch_tests::review_timeline_batch_preserves_events_and_bounds_storage_queries`
runs alone in an empty dedicated `PALPO_TEST_DATABASE_URL`. CI runs it with both
default and all features. It checks that a 20-event history page uses one
event storage query and that 260 event IDs use two batches. It compares batch
and single-event results and covers duplicate input, caller
ordering, outlier/soft-failure/backfill/rejection flags, trusted device provenance,
empty input, missing event bodies and lazily decoded malformed JSON.

Single-event reads join event metadata and JSON in one query. Timeline readers
fetch up to 256 event bodies at a time using the same projection. They apply
retention, client metadata hydration and visibility checks in timeline order.

The isolated `room::timeline::batch_tests::fanout_reuses_before_frame_and_bridge_inputs`
test also sends 100 messages through an authenticated device and checks the
complete HTTP query budget for 20- and 100-event pages. It exercises the
single-sender case before other users join. The default budget is 50 queries
per page. The retention feature has a separate allowance for expiry checks.

## Message send WAL measurement

Run [Message send WAL measurement](../../.github/workflows/message-wal.yml)
from Actions for the revision under test. The workflow also runs on pull
requests that change the probe source or this workflow. It uses an exclusive
PostgreSQL 17 service and runs the default-feature
`room::push_action::review_tests::message_send_wal_commits` test three times.
Each round starts a fresh process and database, creates a two-user room,
warms up with one send and measures 20 serial sends. The job summary includes
the checked-out commit, Rust and PostgreSQL versions and each round's counts.

For local measurements, use a dedicated idle PostgreSQL 15+ cluster. Install
`pg_walinspect` in an empty database, set `PALPO_TEST_DATABASE_URL` to that
database and use a role allowed to inspect WAL. Repeat with a new database
for each round.

```sh
cargo test --locked -p palpo --lib -- --ignored --exact \
  room::push_action::review_tests::message_send_wal_commits --test-threads=1 --nocapture
```

WAL spans the entire cluster. Other writers can inflate the count even if
they use a different database. Compare all three rounds under matching
conditions. Commit records do not measure SQL statement count, disk flushes
or request latency. Use the HTTP probe above for latency comparisons.

## Timeline comparison against 3b826927a

[Paired HTTP results](timeline-load-comparison.csv) include 128 requests per
scenario and concurrency level on Windows with PostgreSQL 18, query pool 8,
coordination pool 2, and both rate limits set to 1,000/s with a burst of 5,000.
Federation and update checks were disabled. Both binaries used the default
features and unoptimized dev profile. MSVC rejected the oversized Rust library
archive. For both binaries we stripped debug sections from the compiled server
objects and linked a supplemental archive of those objects with Cargo.

Round 1 ran baseline then candidate at concurrency 1, 8 and 32, reusing the
fixture and growing the separate writer room. Round 2 reversed binary order
at 32 then 8, starting each process from its own clone of the same database
snapshot. All 7,680 timed requests succeeded. The normalized history hashes
matched in all four runs. The CSV reports query pool checkout counts and
cumulative checkout time per request, including background activity.

| Concurrency 32 | Round 1 baseline → candidate, requests/s | Round 2 baseline → candidate, requests/s | Round 2 p95, ms |
| --- | ---: | ---: | ---: |
| History 20 | 99.4 → 639.8 | 136.2 → 753.5 | 244.5 → 45.1 |
| History 100 | 20.9 → 303.2 | 28.1 → 361.9 | 1240.3 → 92.2 |
| Initial sync | 65.5 → 180.0 | 101.8 → 234.3 | 318.0 → 140.5 |
| Idle sync | 343.9 → 447.2 | 578.8 → 546.8 | 56.6 → 60.0 |
| Same-room send | 23.6 → 24.9 | 24.2 → 27.3 | 1428.5 → 1283.1 |

Outside timing, PostgreSQL statement logs for individual 100-event reads
fell from 715–719 executions to 17–21. The 20-event reads fell from 151 to
17–21. A fresh send fell from 73 to 59–63. A retry returned the original
event ID on both builds. These short log windows can include background
statements. The isolated SQL recorder measured 18 and 16 queries respectively
for the candidate's 20- and 100-event HTTP pages.

The main read gain applies to contiguous messages sharing membership state.
State changes, outlier ancestry, retention and thread hydration can add work.
Writes remain serialized per room. Send p95 fell by 4–10% at 32 clients,
below the proposed 20% improvement. Idle sync varied in both directions.
These short, single-device runs do not establish production capacity.
