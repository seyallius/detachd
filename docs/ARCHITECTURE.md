# Detachd — Architecture

Status: approved architectural direction; the project is under development. Milestones 1 (foundation), 2 (daemon and local communication) and 3 (project and agent integration) are implemented and verified, the Claude Code integration against a mock model API only. Everything else is intended design, not yet implemented or validated. See [Specification](SPECIFICATION.md) and [Roadmap](ROADMAP.md).

## 1. Architectural approach

A pragmatic modular monolith using Ports and Adapters (Hexagonal Architecture). One executable, one daemon per OS user, one machine. Keep domain policies independent of Telegram payloads, Claude internals, SQLite and systemd. Introduce abstractions for real substitution/testing needs, not every struct or table.

```mermaid
flowchart TD
    CLI[CLI] --> IPC[Unix domain socket]
    Hooks[Agent hooks] --> IPC
    IPC --> Core[Application core]
    Telegram[Messaging adapter] <--> Core
    Core --> Agent[Agent adapter]
    Core --> DB[SQLite adapter]
    Core --> OS[Platform adapter]
    Core --> Domain[Domain models and policies]
```

Maintenance commands may use platform/configuration facilities directly when the daemon is stopped. The diagram is conceptual, not a mandated call graph.

| Core responsibility | Purpose |
|---|---|
| Project registry | Registration, canonical path authorization, preferences. |
| Session manager | Native session discovery, identity and working directory. |
| Message router | Authenticate and resolve replies without guessing. |
| Execution scheduler | Durable FIFO, concurrency, cancellation and outcomes. |
| Notification service | Rendering, delivery, retries and deduplication. |
| Lifecycle manager | Coordinate startup, shutdown and maintenance. |

## 2. Domain model

| Concept | Responsibility |
|---|---|
| Project | Stable internal identity, authorized directory, name and preferences. |
| Session | Internal UUID, agent integration identity, native session ID, project ID and actual working directory. |
| Execution | Individual prompt, session association, ordering and execution state. |
| Message | Incoming/outgoing provider message. |
| MessageMapping | External message identity to exactly one internal session. |
| AgentEvent | Normalized agent lifecycle or response event. |
| Notification | Outgoing content and delivery lifecycle. |

```mermaid
erDiagram
    PROJECT ||--o{ SESSION : authorizes
    SESSION ||--o{ EXECUTION : contains
    SESSION ||--o{ MESSAGE_MAPPING : routes
```

Conceptual relationships only; exact schema is deferred. Use stable identifiers rather than mutable names or directory labels. Native session identifiers must be scoped to the relevant agent integration. External message keys include provider instance, conversation and message ID. Every response chunk and accepted user prompt receives a mapping. Unknown/ambiguous references fail closed. Never reassign a message to a different session as a convenience fallback.

## 3. Process architecture and IPC

The same binary supports daemon, CLI and hook invocations. The daemon owns normal runtime state mutations. CLI and hook invocations communicate via a Unix domain socket under the user's runtime directory. No TCP listener or HTTP server is needed. Use length-prefixed JSON for v1. Protect the socket and validate requests; frame size limits, protocol versioning, peer identity checks and timeout behavior are proposed implementation safeguards. Installation, setup and recovery must work without a running daemon. Hook events are not buffered yet; define that or an explicit failure behavior before relying on delivery.

Systemd user service supervises the daemon; foreground operation is independent. Enforce single instance even outside systemd. On shutdown stop accepting new work and coordinate running subprocesses, persistence and delivery. Exact drain/termination policy is open. Privileged executable replacement/removal must be narrowly scoped and authorized; never elevate the daemon.

Implemented in Milestone 3:

- `detachd project ...` commands go to the daemon over IPC and need it running; there is no direct database path. This is narrower than "maintenance works without a daemon", which covers installation, setup and recovery.
- The client only makes paths absolute. The daemon canonicalizes them, checks for a readable directory and validates names. Stored paths are canonical; one that no longer resolves to itself is shown as unavailable.
- Project directories are checked on Tokio's blocking pool, never on the database thread, at most 16 at a time and with a 2 s wait per round. A check cannot be cancelled: after the wait the request carries on (the project reads as unavailable, or `add` and `which` fail having changed nothing) while the thread stays busy until the kernel returns. Sixteen stuck checks, from repeated requests or one `list` with that many projects on a dead mount, use up the limit: until it answers, healthy projects can read as unavailable and `add` and `which` fail even for healthy directories. Database work is unaffected.
- The daemon leaves its runtime without waiting for such checks. This does not make shutdown bounded: the database thread is still joined without a limit, and a thread in uninterruptible kernel I/O can delay process exit.
- A directory is owned by its deepest registered ancestor, matched by path component. A disabled owner does not fall back to an enabled parent.
- The Milestone 3 IPC additions are the `project`, `turn_completed` and `sessions` requests with their replies. Milestone 4 adds `completion`, `capabilities` and the notification preference requests, and extends `status`. The changes are additive, so the protocol version is unchanged. The delivery state's `connecting` form gained an optional `reason`, which older readers ignore. A reply that exceeds one frame is reported as an error.
- `detachd hook claude` turns a `Stop` payload into an agent-neutral completed turn; only `adapters/claude/` knows Claude's shapes. The daemon authorizes the session's starting directory, ignores it while the agent is in a disabled project, and records it in one database job. Details and evidence: [Claude Code integration](claude-code.md).

Implemented in Milestone 2:

- `detachd run` is the foreground daemon on a current-thread Tokio runtime. Exclusive `flock`s on `$XDG_RUNTIME_DIR/detachd/socket.lock` and `<data dir>/database.lock` enforce one instance per socket and database; the files are never deleted. A second instance exits with code 75.
- The socket is `$XDG_RUNTIME_DIR/detachd/daemon.sock` (directory `0700`, socket `0600`); `XDG_RUNTIME_DIR` is required, with no fallback; it must already be a directory owned by the user, and is never created. A dead socket is replaced; anything else at that path is left alone. Peers must have the daemon's UID.
- One request and one response per connection, each a big-endian `u32` length plus at most 64 KiB of JSON carrying a protocol version. Requests were `status` and `stop` (Milestone 3 adds those listed above). At most 32 connections, each bounded to 5 s.
- SIGTERM, SIGINT or a `stop` request stops accepting, drains connections for up to 5 s, then removes the socket. The CLI client is synchronous.

Implemented in Milestone 4:

- A request may be larger than a reply: up to 4 MiB of JSON (`MAX_REQUEST_FRAME`), while replies stay at 64 KiB. JSON escaping of reply text counts toward the limit. A reply too large to send is replaced by its size and a notice, never truncated.
- At most two large requests are read at once. Each takes a permit before its body is read and holds it until its reply is composed. A permit that is not free within 1 s gets a busy reply, and the body is drained so the client sees the reply. A stalled body holds its permit only until its connection times out. The permit wait and the header read share the connection's 5 s I/O budget, so the 1 s wait must end inside it (a compile-time check enforces this). A busy reply is therefore not guaranteed: a client that sends its header slowly, or stalls, may be cut off before any reply.
- Memory ceiling (an estimate, not measured): two permits, each with a 4 MiB raw frame, 4 MiB of decoded text and 2 MiB of composed Markdown, about 20 MiB, plus up to 32 small connections of 64 KiB, about 2 MiB.
- Completion flow: the hook sends the reply text and the background-task count. The daemon authorizes the session, upserts it, checks preferences and enqueues the notification in one database transaction, with its destination bound from the validated settings and the token's bot id, without network access. Expected refusals commit the session. A hook talking to an older daemon falls back to the record-only `turn_completed`.
- `detachd service install|remove` manages `$XDG_CONFIG_HOME/systemd/user/detachd.service`, pinning the installing shell's XDG config and data directories. Only a unit carrying Detachd's marker is replaced or removed. `start` and `restart` confirm readiness over IPC; `stop` also stops a foreground daemon. Lingering is explained, never changed.
- The daemon refuses to run with effective UID 0, before touching anything, and so do `service install`, `start` and `restart`. The root check does not block `status`, `stop` or `service remove`, though `status` and `stop` still need a runtime directory owned by the caller. There is no override.

## 4. Concurrency and execution lifecycle

Tokio runtime, channels and synchronization primitives; no actor framework. Scheduler maintains durable per-session FIFO queues and configurable global concurrency. Spawn tasks for active work, not every historical session. Avoid blocking async workers on SQLite or subprocess output. Different sessions can run concurrently, including within one project; this does not isolate filesystem writes.

```mermaid
stateDiagram-v2
    [*] --> Queued
    Queued --> Running
    Queued --> Cancelled
    Running --> Completed
    Running --> Failed
    Running --> Cancelled
    Running --> Uncertain
```

Execution state and notification delivery state are separate. Persist accepted prompts and their mapping atomically where applicable. Claim queued work without allowing two active managed executions for one session. After an uncertain crash do not automatically replay the running prompt. Proposed safety rule: hold subsequent work for that session until it is safe to resume; define reconciliation and owner controls during implementation. Cancellation is not rollback of agent side effects. Native CLI concurrency detection is unresolved: nothing locks a session, and the one activity signal found is not yet proven ([findings](claude-code.md#unresolved)). Settle it, and unattended permissions, before enabling remote execution.

### 4.1 Milestone 5 remote execution design

Approved design, recorded before implementation. Checkpoint 1 provides its persistence. Polling and routing are checkpoints 2 and 3. Execution and containment are later batches.

- **Permission profiles.** `read-only` (`Read`, `Glob`, `Grep`), `edit` (adds `Write` and `Edit`; the default) and `full` (adds `Bash`; explicit opt-in). Each run sets `--tools` as the ceiling, `--allowedTools` as the allow set, and `--permission-prompts none`. Permission bypass modes are never used. Normal Claude configuration, authentication, instructions, skills and existing deny rules are kept: no isolated configuration directory and no `--restricted` or `--bare`. Tool profiles are tool policy, not filesystem sandboxing.
- **Serialization.** One managed execution per session, in FIFO order. Independent sessions run concurrently, including within one project.
- **Native activity.** A remote run is held while an independent native instance owns its session, including an idle one. If activity cannot be determined, the run is held (fail closed). The startup race between a native start and the check is residual and documented.
- **Project disabling.** Queued executions of the project are cancelled. Running work finishes. Solicited responses stay deliverable.
- **Destination.** A response is bound to the destination of the prompt that caused it.
- **Uncertainty.** An interrupted execution is marked `uncertain` and is never replayed. It blocks its session until the owner resolves it.
- **Containment.** Each execution has its own process group, the daemon is a child subreaper, and descendants are tracked by identity. The systemd service cgroup adds whole-service containment. Foreground mode has weaker guarantees: a descendant that clears its environment can survive a daemon crash.
- **Needs-you notifications** are deferred.
- **Inbound polling.** Updates are read with offset 0. Each batch is durably accepted before it is confirmed with the highest id it contained plus one. Prompts are deduplicated by their scoped message identity (provider instance, conversation, message). Update ids are an audit key only: they are not assumed to increase, to be globally unique, or to stay unused, so a reused update id never discards a new prompt.

Execution states (migration 0004; the domain enum in `domain/execution.rs`):

```text
queued → claimed → running → completed | failed | cancelled | uncertain
queued → cancelled
claimed → failed | cancelled | uncertain
uncertain → completed | failed        (owner resolution only)
```

`claimed` records that a run has been reserved but its process identity is not yet known. A crash in that window makes the run uncertain. A row carries the child's pid, start time and boot id once it is running.

Notifications have a kind. An `unsolicited` notification (a completed turn) is subject to the global and project flags and is discarded on mute or disable. A `solicited` response to a prompt is exempt from both and remains deliverable after its project is disabled. Admission limits apply to both.

Checkpoint 1 notes (persistence as implemented):

- Migration 0004 drops the never-written `executions` table and recreates it. A table that holds rows stops the migration, since those rows cannot be given origin data.
- Persistence operations exist but no daemon path calls them yet. Their modules are marked `allow(dead_code)` until checkpoints 2 and 3 wire them.
- A reply the queue refuses is reported to the caller. The execution outcome is still recorded, so a refused reply does not change the run's state.
- A reply refused for a full queue or full pending bytes is kept on its execution (migration 0006) until `retry_pending_reply` queues it to the original destination. A reply too large for the outbox can never fit, so it is only reported; the caller must send a notice in its place.
- Migration 0005 rebuilds `inbound_updates` keyed by an autoincrement row id, with a non-unique index on provider instance and update id. Its guard refuses the rebuild if the table holds rows.
- Resolving an uncertain run queues no response, because the owner's decision is not an observed outcome.
- Nothing in this checkpoint is verified by a built binary. The owner runs build, clippy and tests locally.

Checkpoints 2 and 3 notes (inbound messaging and routing as implemented):

- Authorization happens in the Telegram adapter before routing. An update is accepted only from a non-bot sender whose id equals the configured owner account, in the private chat with that owner. Anything else is recorded as unauthorized, without its content, and gets no reply. Edited messages and malformed updates are recorded as ignored.
- One poller runs per daemon for the configured provider. A fresh poll asks from offset 0, so updates pending across a restart are read again. Each batch is recorded in one immediate transaction. It is then confirmed with one short request whose offset is the highest id plus one. Newer updates in that confirmation are processed the same way. No offset is stored, so a stale offset is never reused.
- A failed recording is not confirmed, so the batch is read again from offset 0. Failed requests back off. Rate limits wait for the time the provider asks. A refused connection reconnects with backoff. Stop requests are honoured while waiting and during recording.
- A reply to a prompt is routed only by an exact scoped lookup of `message_mappings` (provider instance, conversation, replied-to message). A reply that maps to no session gets a direct reply and nothing is queued. A prompt with no reply reference is also answered directly. Nothing is routed by project name or by recency.
- `/new PROJECT PROMPT` creates a session in a registered, enabled project. The native session id is generated and stored before the first run. A disabled or unknown project is answered and nothing is created. The first project is never used as a fallback.
- Accepted prompts, their mapping and the execution are written in one transaction. A prompt sent again with the same scoped message identity is a duplicate and is not queued again.
- Admission is bounded. Per session, 20 queued prompts. Globally, 200 queued prompts and 4 MiB of queued prompt text. A refusal is answered with a message; the prompt is not stored.
- Deliberate deviation: replies that belong to no session (help, project list, unknown command or reference, missing reference, unsupported content, oversized prompt, unknown or disabled project for `/new`) are sent by the poller after the commit, best effort, with failures logged and not retried. Outbox rows require a session and a project, so these replies cannot be queued. Queueing them needs an outbox table rebuild under foreign keys, which is a separate migration. Replies to accepted prompts (queued, started, disabled project, refusals) go through the outbox. If the outbox refuses one, the reply is sent directly and the prompt stays queued.
- Audit records in `inbound_updates` are pruned to the newest 10,000 after each batch. This is a count bound, not an age bound.
- Pending replies on executions (checkpoint 1) are not yet retried by any scheduler, because execution scheduling is the next batch.
- Remote execution, native activity detection and process containment are not implemented in this checkpoint. Queued prompts wait for them.

Checkpoints 4 and 5 notes (execution and scheduling as implemented; unverified by a compiler or by the owner's local runs):

- Managed runs use `claude -p --output-format json` with `--permission-mode dontAsk`, `--permission-prompts none`, `--tools` and `--allowedTools` set to the profile's list (`read-only`: Read, Glob, Grep; `edit`, the default: plus Write, Edit; `full`: plus Bash), and `--strict-mcp-config`. The prompt goes on stdin, and the session id is the last argument. A new session uses `--session-id` and an existing one `--resume`, chosen from `sessions.native_started` (migration 0007). Hook-recorded sessions start as started. Claude's own refusals on stderr correct the marker.
- Results are classified from the exit status and JSON. A completed turn, a denied tool call, an API error and a result for another session are distinct outcomes. Malformed or truncated output after a clean exit is uncertain. Stderr is read for two refusal phrases and never stored. Standard output keeps 8 MiB; more makes the result incomplete, so the run is uncertain.
- The managed run's Stop hook is suppressed only when `DETACHD_EXECUTION_NONCE` matches a claimed or running execution of the same native session. The hook still records the session.
- Native activity: `claude agents --json` is run before each claim. Any entry with the session id holds it, whatever its status. A listing that cannot be run, read or parsed holds it too, and so does an entry without a string session id. A finished headless run leaves the listing empty.
- Process containment: the daemon is a child subreaper, set before anything starts. Each run is the leader of its own process group and carries a per-run marker in its environment (`DETACHD_EXECUTION_NONCE`). Its identity (PID, start ticks, boot id) is recorded before the prompt is sent. The leader is observed with `waitid` without being reaped, so its PID and group id stay reserved. Then its group and every process carrying the marker are killed, and only then is the leader reaped. A stop sends SIGTERM to the group, then SIGKILL after five seconds. A run is limited to two hours. At startup, a recorded leader is stopped only if its identity and marker still match, and every process with the run's marker is stopped, whether or not the leader survived.
- Execution-time authorization: before a claim is started, the session directory must canonicalize to the recorded path and its most specific project must be enabled. Otherwise the run fails with `not_authorized` and nothing starts.
- Scheduling: one active run per session, oldest prompt first, up to `execution.concurrency` runs at once (default 4). A claim is durable before the process starts. A run that was claimed or running at restart is uncertain and its owner is told. Its session stays held.
- Replies: a reply is bound to its run's destination. A reply that the outbox refuses waits for a retry, and replies to one destination keep their order. Pending replies share a 4 MiB budget, and past it a notice replaces the reply.
- Managed runs carry `--strict-mcp-config`, so neither the project's `.mcp.json` nor the owner's user-scope MCP servers start. Checked with isolated mock-model runs: without the flag both started. The trade-off: MCP servers the owner uses day to day do not run inside managed executions.
- Permission denials: a run that had tool calls refused is a failure, and its owner notice says how many were refused before the reply.
- Native session ids must be canonical lower-case UUIDs. Any other value fails the run with `native_session_invalid` before Claude Code starts.
- Settlement: a transient database failure is retried a few times, and each retry repeats only the database write. Settling is idempotent: the same outcome again changes nothing and queues nothing. An outcome that cannot be recorded for a run still unfinished is recorded instead as uncertain (`settlement_failed`), which holds its session. An outcome for a run already final is dropped with an error log. If even that fails, the outcome is kept, retried on each pass, and no new run starts until it is recorded. Nothing is executed again. A task that ends without an outcome is recorded as uncertain.
- Containment failure: if any process of a run cannot be confirmed stopped, the run is uncertain (`containment_failed`) and its session is held, whatever its output says.
- Shutdown: the scheduler stops claiming, asks runs to stop, and waits up to 20 seconds before recovery takes over. The systemd unit uses `KillMode=mixed` and a 60 second stop timeout. Foreground mode has no such supervision.

Deviations and limits, recorded so they are not mistaken for guarantees:

- Descendants are tracked by the run's marker rather than by the identity the design describes. The marker survives a move out of the group (for example with `setsid`). Each such process is named by a pidfd opened before its marker is checked, so a reused PID cannot receive the signal. A descendant that clears its environment is not found, and a daemon crash in foreground mode can leave such processes running. Under systemd the service cgroup is killed after the daemon exits, which covers this only for the service. Orphans adopted by the subreaper are reaped on each scheduler tick, never by waiting on any child at large, and never a run's own leader.
- The group is signalled only while its leader is unreaped, so its group id cannot be reused. Recovery signals a recorded leader through a pidfd, after checking its identity and marker, and never signals a group by PID. The pidfd system calls are issued by number (424, 434), the same on x86_64 and aarch64; other architectures need checking before they are supported.
- `--tools` limits built-in tools only. Managed runs add `--strict-mcp-config`, so MCP servers from the project or user scope do not start. Plugin-bundled MCP servers are not yet checked. A profile is tool policy, not a sandbox.
- The `full` profile adds unrestricted `Bash`. It is an explicit opt-in, as approved, and the default is `edit`.
- Uncertain runs block their sessions. The owner-facing resolution command belongs to Batch C, so until then the owner resolves them by hand.
- Cancellation has a mechanism (`request_cancel`, a stop channel per run) but no owner command. `/cancel` is Batch C.
- `SkipReason::Managed` is a new IPC reply variant. A hook from before this change, talking to this daemon, cannot parse it.
- Not verified here: the behaviour of a real busy session in `agents --json`, and the denial of a real tool call under `dontAsk`. Both are part of the owner's local checks.

## 5. Integration ports

| Port | Responsibilities |
|---|---|
| AgentAdapter | Discovery, integration setup/cleanup, event interpretation, session creation/resumption and execution management. |
| MessagingProvider | Receive updates, send responses, acknowledge requests, expose provider capabilities. |
| ServiceManager | Register/start/stop/inspect/remove OS service. |

Neither `AgentAdapter` nor `ServiceManager` is a trait yet. `adapters/claude/` is the only agent and is called directly; the boundary is the agent-neutral message it produces.

`adapters/systemd.rs` is the only service manager and callers use it directly, with `systemctl` injected for tests. Introduce each trait with a second implementation. Persistence has a clear boundary without requiring a repository trait for every table. Compile-time adapters are sufficient. Keep provider formatting and native agent event shapes outside core policy. Adding Codex or Discord should mostly involve adapters; streaming, workspace registration and new platform capabilities may legitimately change core contracts.

## 6. Storage and recovery

| Storage | Contents |
|---|---|
| SQLite | Projects, sessions, message mappings, execution queues/status, delivery records, polling offsets, mutable preferences. |
| TOML | Application settings, integration configuration and operational defaults. |
| Protected credentials | Messaging bot token in `$XDG_CONFIG_HOME/detachd/telegram.token`, owner-only (see below); other secrets pending. |

Use rusqlite with a dedicated blocking database worker, WAL mode and transactions. No large connection pool. Version schema through migrations. Proposed transaction boundaries: persist incoming update identity, prompt, mapping and applicable polling progress together; persist execution outcome and pending delivery together. A durable delivery queue separates external messaging failure from agent execution. External send success followed by a crash may still cause duplicate delivery; do not claim exactly-once semantics. Retain enough state to diagnose uncertainty. Define retention, migration rollback and backup policy during implementation.

The Telegram bot token is read from `telegram.token` beside the configuration. The file must be a regular file owned by the user, with no group or other access, and is opened without following links. Its contents never appear in errors, and `Debug` output is redacted. `detachd notify test` uses it to verify the bot and send one test message. The daemon does not send messages yet.

Implemented so far (Milestone 1):

- Locations follow XDG: configuration `$XDG_CONFIG_HOME/detachd/config.toml` (optional; absent means defaults, unknown keys are rejected), state in `$XDG_DATA_HOME/detachd/` (directory `0700`, `detachd.db` `0600`; WAL sidecar files inherit the file mode).
- Migrations are `migrations/NNNN_*.sql`, embedded at build time and tracked in `PRAGMA user_version`. Each runs in one immediate transaction together with its version bump, so concurrent processes cannot double-apply. A database from a newer build is refused. Shipped migrations are append-only.
- Migration `0001` creates the four ER entities and enforces identity invariants in the schema: native session ids unique per agent, one session per `(provider instance, conversation, message)`, at most one `running` execution per session, FIFO `sequence`, case-insensitive unique project names, `RESTRICT` foreign keys, and paths stored as `BLOB` so non-UTF-8 paths are preserved. Removal of projects with sessions was left to Milestone 3 (below).
- Connections enable WAL (verified after setting it), foreign keys and a busy timeout; `synchronous` keeps SQLite's default (`FULL`) so a committed acceptance survives power loss.
- The daemon opens and migrates the database before serving. Since Milestone 3 it then hands it to one dedicated thread that runs queued database jobs in order, and nothing that touches project directories. Removing a project that has sessions is refused; disabling it remains available.
- The outbox (migration 0002) is the durable notification queue. One sender per daemon delivers to one bound destination (provider instance and conversation), strictly first-in first-out. Its head-of-line blocking is accepted for v1: a head waiting on a retry holds back the notifications behind it. Destinations are bound at enqueue and never rebound; rows for another destination stay queued and are reported as held.
- Each attempt is claimed in one transaction, sent outside the database, and its outcome is settled in one transaction with the message mapping and any delivered part. A settlement is idempotent per attempt number, so a failed commit is retried with the same outcome and never re-sends. A restart returns in-flight rows to the queue as possibly ambiguous, and only under the instance locks, never in `Database::open`.
- Duplicate-delivery window: a send that completes but is not recorded before a crash is sent again on restart. An ambiguous transport outcome is retried and may also reach the owner twice. This is at-least-once delivery, not exactly-once.
- Admission (queue policy, not provider limits): 2 MiB of canonical Markdown per notification, 500 non-terminal notifications and 16 MiB pending globally, counting rows for all destinations. Refusals change nothing else. Canonical content is cleared after delivery. Failed content is kept within a 16 MiB budget, oldest evicted first; metadata, delivered parts and mappings are kept. Retention of metadata and long-term database maintenance are future work.
- Disabling a project discards its remaining notifications; an in-flight row is marked discarded at once, and the outcome of a send already under way is still recorded when it arrives.
- Notification preferences (migration 0003): one global flag and one flag per project, both enabled by default. They are independent of execution authorization. Turning one off discards the waiting rows it covers, for all destinations, in the same transaction. Turning it back on resurrects nothing, and delivered parts and mappings are kept. The global flag overrides a project's.
- Each row stores the project that authorized it (`outbox.project_id`), backfilled by the migration and required by a trigger. Cancellation follows that stored project, so a session that moved to another project cannot cancel notifications another project authorized.
- Status reads the sender's published state, which never waits on the sender. The queue counts and the global flag are read in database jobs bounded to 1 s each. A database that does not answer leaves the daemon and sender lines in status, with the queue marked unavailable. Waiting rows count as pending only for a connected destination. Otherwise they count as held. While connecting after a failed attempt, status shows that attempt's fixed reason, such as the bot being unreachable or the token belonging to another bot. It never shows a token, URL, bot or chat id, or provider reply text; those stay in the daemon log.

## 7. Project layout

One Cargo package with library and binary targets; extract workspace crates only when justified by reuse or independent distribution. `main.rs` handles initialization, wiring and dispatch; testable logic belongs in the library.

```text
detachd/
  Cargo.toml
  src/
    main.rs
    lib.rs
    cli/
    domain/
    application/
    ports/
    adapters/
      agents/claude/
      messaging/telegram/
      persistence/
      platform/linux/
    ipc/
    config/
    daemon/
  tests/
  migrations/
```

Illustrative layout; create modules when needed, not empty scaffolding. Follow existing repository conventions once established. Established so far: `src/{cli,config,daemon,ipc,logging,paths,projects,service,sessions}.rs`, `src/domain/`, `src/adapters/{claude,persistence}/`, `src/adapters/systemd.rs`, `migrations/` and integration tests in `tests/`; `config` and `platform` grow into directories when they have more than one concern.

## 8. Candidate dependencies

| Crate | Purpose |
|---|---|
| clap | CLI parsing |
| tokio, tokio-util | Runtime, IPC, subprocesses, cancellation |
| reqwest | HTTP APIs; Telegram client with Rustls and no default features |
| serde, serde_json | Serialization, agent events and IPC |
| toml | Configuration |
| url | Messaging API address validation and normalization |
| libc | Open flags for the bot token file (`O_NOFOLLOW`, `O_NONBLOCK`) |
| rusqlite | Embedded persistence |
| pulldown-cmark | Markdown parsing |
| tracing, tracing-subscriber | Structured logs |
| thiserror, anyhow | Typed errors and top-level reporting |
| uuid | Internal identifiers |
| dialoguer | Interactive setup |
| tempfile | Temporary files and tests |

Add dependencies as required; versions, features, MSRV and release targets are not selected. The current set (see `Cargo.toml`) requires Rust 1.89 or newer because of `rusqlite` 0.44 and `uuid` 1.30; SQLite is compiled in via rusqlite's `bundled` feature. No Axum/Actix server, Redis, message broker, ORM, actor framework, dynamic plugin loader or Docker requirement for v1.

## 9. Security boundaries and maintenance

Use XDG paths, restrictive file/socket permissions, authenticated messaging owner and conversation checks, canonical path authorization at execution time, safe subprocess argument/input handling and redacted logs. Registration is not an OS sandbox. Keep native permission handling intact. Hook installation and removal must preserve unrelated settings. Update authenticity, trusted keys, atomic replacement/rollback and Cargo metadata behavior require investigation. Do not interrupt active executions for updates. Only remove owned artifacts; data deletion requires explicit consent. Diagnose stale service executable paths and repair through registration.

## 10. Validation backlog

| Question | Required evidence |
|---|---|
| Native session concurrency | Real Claude lifecycle events and behavior during local/headless overlap. |
| Headless permissions | Safe unattended behavior without bypassing native permissions. |
| Hook delivery | Offline durability and duplicate notifications. Settled in Milestone 3: a failing hook never blocks Claude, and repeated events keep one session record. |
| Telegram compatibility | Supported update types, message limits, chat identity and formatting. |
| IPC | Framing, limits, authentication, versioning and shutdown tests. |
| Persistence | Transaction boundaries, crash recovery, migrations and uncertain outcomes. |
| Self-maintenance | Trusted release verification, rollback, permissions and installation-method edge cases. |

These are implementation investigations, not reasons to redesign the product before writing code.
