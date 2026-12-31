# Optional account approval service

`palpo-operations` is a separate Rust service for ordinary Matrix account signup
approvals. It retains the public request/receipt API, private Matrix approval
room, registration worker, and scoped native administration sessions. It does
not grant server administration privileges to applicants.

Hagency fleet installation, pairing, project/coordinator decisions, Agent
lifecycle, resource catalogs, budgets, Inbox, runtime status and leased relay
transport have been removed. The shared Hagency contract and legacy Node
migration fixtures are also removed. The standalone Palpo homeserver does not
mount this service automatically.

## Run

Build with `cargo build --locked -p palpo-operations`, then configure:

```sh
export PALPO_SERVER_NAME=example.test
export PALPO_URL=https://matrix.example.test
export PALPO_ADMIN_DATABASE=/private/palpo-accounts/admin.sqlite
export PUBLIC_ORIGIN=https://accounts.example.test
export PALPO_OPERATIONS_LISTEN=127.0.0.1:8091
export PALPO_ACCOUNT_CONFIG=/private/palpo-accounts/accounts.json
```

Run the built `palpo-operations` executable. These environment names and the
executable name are retained for existing account-approval deployments. The
worker is enabled only when `PALPO_ACCOUNT_CONFIG` is configured. `GET /healthz`
reports process health; `GET /api/account-access` reports live signup readiness.

The account configuration is a private regular JSON file (0600 on Unix, at most
64 KiB) with `botMxid`, `botToken`, `adminToken`, `approvers`, `passwordKey` and
`registrationToken`. `passwordKey` is 32 random bytes encoded as lowercase hex.
Use a dedicated local notification bot and explicitly listed local human
administrators. Configure a Matrix registration-token flow; the worker completes
that UIAA flow through the ordinary registration endpoint. The service does not
bypass delegated authentication or the homeserver's registration policy.

TLS termination must preserve the configured `PUBLIC_ORIGIN` Host. Public POSTs
require JSON and same-origin browser requests. Rate limits use the socket peer,
not caller-supplied forwarding headers. Store files contain credentials or
sealed passwords and must remain private.

## Signup API and decisions

- `GET /api/account-access` exposes configuration/readiness without credentials.
- `POST /api/account-requests` accepts `id` (32 lowercase hex characters),
  `receipt` (64 lowercase hex characters), `username`, `password`, `displayName`
  and `reason`. Keep the same ID and receipt when retrying a lost reply.
- `POST /api/account-requests/status` accepts only `id` and `receipt` and returns
  the bounded public request state.

The worker rechecks current bot/admin authority and private-room membership.
It sends `org.octos.approval_request` metadata in ordinary Matrix messages;
listed approvers reply with the matching request ID, digest, source event and
`org.octos.approval_response`. Native navigation resolves that original card.
Passwords are sealed with AES-GCM, removed on terminal outcomes, and never
included in approval messages or status responses. Registration retries use the
original random device as ownership proof after a lost response; an existing
unrelated account is never adopted or overwritten. Session access tokens from
registration are never persisted.

Only active requests count toward the 200-slot queue. Completed receipts and
audit entries are kept in separate SQLite tables. A retried request ID still
requires its original receipt and matching request details. Account status
reads remain available during Matrix calls, even when signup is unavailable.
New requests require a successful worker pass within the last 60 seconds.
Each pass handles up to 25 queued requests before reading approval history.
After 30 seconds from the start of the pass, the worker finishes its current
request and defers the rest. It always attempts at least one eligible request
after successful setup. This is a soft budget. A slow registration or history
read can still exceed the readiness window.

Approval revocation during provisioning and unsupported UIAA flows end in
`registration_failed`. After eight transient failures, an attempted registration
enters `reconciling` with the password removed. This phase only verifies the
original device, without making further registration calls. An outcome that
cannot be verified ends in `registration_unconfirmed` and warrants operator
review. After eight failed result notifications the worker archives the
decision and records the delivery error in the audit log.

`POST /_palpo/miniapp/v1/session`, `/call` and `/disconnect` retain the existing
`appId: im.palpo.operations`, SHA-256 `bundleDigest` and service-grant envelope.
Only these services remain:

- `palpo.intent.new`
- `palpo.session.open`, `palpo.session.disconnect`
- `palpo.accounts.list`, `palpo.accounts.open`

With approvals enabled, each administrator-only `palpo.accounts.list` page
includes a `worker` summary of the entire working set. `activeRequests` counts
occupied slots, including `awaitingDecision` requests. `pendingResults` counts
completed decisions awaiting notification separately. `oldestActiveAgeMs`
uses the earliest known active submission time and is null if none is known.

`lastSuccessfulPassAtMs` and `lastCursorChangeAtMs` are Unix milliseconds,
null until observed. Idle polls can complete without changing the history
cursor. A failed pass preserves both timestamps. They survive a restart,
while readiness requires a fresh successful pass. The cursor itself stays
private and the public account endpoints omit this summary.

Account lists are ordered by request ID. Pass `{}` for the first 200 entries,
then `{"after":"<next>"}` using the previous response's `next` field until the
response omits it. Start a new scan to include newly added IDs before the cursor.

These are private application interfaces. A native host supplies its Matrix
bearer to create an in-memory session lasting at most 15 minutes. Every call
revalidates the underlying identity; account reads/navigation require current
administrator authority and the exact service grant. Disconnecting the app
session does not log out the Matrix account. Session routes reject browser
cookies and Origin headers. Removed workflow capabilities and association/relay
routes are unavailable; clients must request only the supported service list.

## Existing databases and deployments

Stop the old service and back up the SQLite database before upgrading. First
open migrates version 1 to version 2 in one transaction. Rollback requires the
pre-upgrade backup. The server binding, signup IDs, password format, receipts,
worker cursor, private-room binding, historical JSON fields and existing writer
fences are retained. The retry budgets include failures recorded by version 1.
An attempted registration with an exhausted transient failure budget enters
device verification during migration. Outstanding result messages stay in the
working set unless their delivery budget was already exhausted.

The `.lock` file now remains in place. The OS releases its exclusive lock on
process exit, including a crash. Leave the empty file in place. A nonempty
legacy PID marker blocks startup until an operator confirms the old service has
stopped and removes that marker. Never run two writers against one database.

See the [retirement guide](../../docs/HAGENCY_MIGRATION.md) for application
ownership and deployment boundaries. This source change performs no deployment,
data migration or cutover to a replacement Hagency service.

## Validation

```sh
cargo test --locked -p palpo-operations
cargo clippy --locked -p palpo-operations --all-targets -- -D warnings
cargo +nightly fmt -p palpo-operations -- --check
```

The HTTP tests use a controlled Matrix peer and exercise actual Rust routing,
SQLite state, approval authorization, registration recovery, session grants and
removed routes. They do not claim a production deployment or cross-project E2E
acceptance. No Node runtime is required for these tests or for the service.
