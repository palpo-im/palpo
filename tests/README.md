# Complement

## What's that?

Have a look at [its repository](https://github.com/matrix-org/complement).

For the Palpo/Synapse mixed coverage inventory, remaining gaps and focused runs,
see [Mixed federation coverage](complement/MIXED_FEDERATION.md).
Dependency exceptions, the full-suite failure/skip baseline and source/binary
evidence requirements are documented in [CI gates](../docs/development/ci-gates.md).

## How do I use it with Palpo?

Use [the full runner](complement.sh) with Bash, Git, Go, jq and a Docker
builder. The local Complement clone needs the commit pinned in
[the suite baseline](complement/suite-baseline.json). Both full and mixed
runs apply the audited patches and overlay in a temporary clone, preserving
the original checkout. Check the recorded Git tree hash against the CI
`fixture.txt` artifact when comparing runs.

```bash
bash ./tests/complement.sh ../complement __test.result.log __test.result.jsonl
```

The runner returns a failure if Go or log capture fails. Alongside the
readable log, it keeps `__test.result.log.jsonl` (raw output),
`__test.result.log.exit-code` and `__test.result.log.fixture`. Use the raw
output for the [CI results gates](../docs/development/ci-gates.md).

## Appservice delivery retry

`appservice_delivery_retry.py` drives a disposable real Palpo homeserver and its
real database. Its local appservice receiver first returns 503, then 200. The
check requires the same transaction ID and stable event content on retry. The
only ignored event field is `unsigned.age`, which advances between deliveries.

```sh
python3 tests/appservice_delivery_retry.py \
  --origin http://127.0.0.1:24682 \
  --server-name palpo-regression.test \
  --accounts /private/palpo-test/accounts.json \
  --binary target/debug/palpo \
  --output target/appservice-retry-evidence
```

Use owner-private JSON containing `admin` and `manager` entries with `user_id`
and `access_token` for the selected disposable `.test` server. The test creates
an isolated bot and room; it unregisters its temporary appservice afterward.
The report records the executable SHA-256, transaction IDs, event IDs and event
digests, and excludes credentials. Keep the tested binary unchanged during the
run. The receiver is a controlled HTTP peer; the homeserver and database are real.

## Membership profile sync

`membership_profile_sync.py` checks real incremental sync responses after two
display-name changes, an avatar change, and several unsynced name changes. Both
the changed user and another room member must receive the updates without a false
timeline gap. A real leave/rejoin and a truncated timeline must still signal
gaps; pagination must recover the omitted messages.

```sh
python3 tests/membership_profile_sync.py \
  --origin http://127.0.0.1:24682 \
  --server-name palpo-regression.test \
  --accounts /private/local-codex-e2e/accounts.json \
  --binary /private/frozen/palpo \
  --output target/membership-profile-sync-evidence
```

The private accounts file needs `manager` and `owner` entries for the selected
disposable `.test` server. The check creates a private room and changes only that
room's membership profiles, then leaves the room. Its report includes the
tested binary's SHA-256 and each check's result, without credentials. Keep the
binary unchanged for the run. This regression covers Matrix membership and sync.

## Performance probes

`performance_load.py` measures real loopback HTTP history, sync and optional
message writes against a disposable Palpo server and PostgreSQL. See
[the performance guide](../docs/development/performance-load-testing.md) for
fixture preparation, before/after runs, telemetry and measurement limits.
