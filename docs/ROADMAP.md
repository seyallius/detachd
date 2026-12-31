# Detachd — Implementation roadmap

Status: approved high-level roadmap; checked items are verified. See [Specification](SPECIFICATION.md) and [Architecture](ARCHITECTURE.md). Milestones are ordered by dependencies, not calendar estimates. Security and tests are continuous work.

## Milestone 1 — Foundation

- [x] Initialize Cargo package with library and binary targets.
- [x] Establish CLI skeleton, configuration and structured logging.
- [x] Define initial domain models and identity invariants.
- [x] Initialize SQLite and versioned migrations.

Exit: runnable foundation with configuration and database initialization tested.

## Milestone 2 — Daemon and local communication

- [x] Implement foreground daemon and single-instance enforcement.
- [x] Implement Unix socket IPC with framed JSON.
- [x] Implement graceful shutdown and basic systemd user service management.
- [x] Provide status and actionable diagnostics.

Exit: daemon can be managed locally, with no root runtime or TCP listener. Verify repeated registration, socket access and shutdown.

## Milestone 3 — Project and agent integration

- [x] Implement project registration, naming, enable/disable and canonical path matching.
- [x] Discover and validate Claude Code.
- [x] Install/remove owned hooks without disturbing existing settings.
- [x] Normalize agent events and persist discovered sessions.
- [x] Investigate native-session activity, unattended permissions and hook delivery failure behavior.

Exit: Detachd recognizes authorized local Claude activity, preserves actual working directory and rejects unauthorized paths.

Verified against the real Claude Code with a mock model API, not the Anthropic API. Only the completed-turn (`Stop`) event is normalized, and reply text is not read yet. The investigation settled no policy for native activity or unattended permissions. Findings and limits: [Claude Code integration](claude-code.md).

## Milestone 4 — Outbound messaging

- [x] Decide whether completions lost while the daemon is down or unresponsive need buffering.
- [x] Implement Telegram-compatible provider and owner configuration.
- [x] Implement Markdown rendering and lossless chunking.
- [x] Persist message associations for every delivered chunk.
- [x] Implement global and per-project notification controls.
- [ ] Validate provider limits and conversation structure. Open: official rich-message limits are not independently verified (see outstanding verification).

Milestone 4 is complete. The owner approved closing it before official Telegram was reachable, so the outstanding verification below is retained, not waived. Closing it does not claim that Rasagram behaves identically to the official Bot API.

Verified on the official Telegram Bot API (direct delivery and all four formatting modes, checkpoint 4) and on Rasagram (end to end, checkpoint 7): [Telegram compatibility](telegram.md).

Exit criteria: responses reach the owner's phone (Rasagram end to end at checkpoint 7; official direct delivery at checkpoint 4, with the official completion retest outstanding); muting and routing metadata across restart are covered by the mock-provider tests and the automated harness.

Checkpoint 5 (durable outbox, migration 0002) is verified by build, rustfmt, `clippy -D warnings` and 350 Nextest tests run as a non-root user. Mock-provider integration covers, through the real daemon wiring against a loopback mock Telegram API: startup with a dummy token, session-bound delivery with its mapping and progress recorded together, recovery from a transient failure, restart without resending what was sent, a changed destination holding its rows until reverted, and clean shutdown with pending or in-flight delivery. Not yet verified: real-provider end-to-end delivery through the queue to Telegram or Rasagram. Checkpoint 6 (notification controls and the Claude completion path) is verified at commit 73935b7 by build, rustfmt, `clippy -D warnings` and 401 Nextest tests run as a non-root user. It covers global and per-project preferences with muting that discards pending rows, the hook's completion path over the daemon, sender health in status, and end-to-end tests against the loopback mock Telegram API. The buffering decision is recorded: no offline spool, with the hook reporting lost completions visibly ([Claude Code integration](claude-code.md), Lost events). At checkpoint 6 these were still unverified: real Claude Code Stop hooks producing notifications end to end, real-provider delivery of completions, and older-daemon compatibility against a build from before checkpoint 6. Checkpoint 7 covers them, as recorded below.

Checkpoint 7 (final milestone 4 verification) is verified by the owner's local runs at branch head `74ea8e2`: build, rustfmt, `clippy -D warnings` and 406 Nextest tests passed; the full automated harness passed, including the mock-provider run of the real-provider path; older-daemon compatibility against baseline `6a0523c` passed in both directions, after the mixed-binary status assertions were corrected to the hook-embedding contract; and a real-provider run against Rasagram passed with Claude Code 2.1.207 and the mock Anthropic API. There the formatting test message and a real completion were both visually confirmed in the client. An official Telegram end-to-end run was attempted but blocked: requests from the owner's network timed out, with and without proxies, while Rasagram stayed reachable. The owner closed milestone 4 without it.

Outstanding verification, retained:

- Official Telegram full end-to-end retest (a completion through the hook, daemon and outbox to the official Bot API, in real-provider mode) when connectivity is restored.
- Official Telegram rich-message limits. The 32,768-byte and 500-object stand-ins are not independently verified (see [Telegram compatibility](telegram.md)).
- Real-model verification against the Anthropic API, in Milestone 6.

Deferred decisions and known limitations, carried forward:

- At-least-once delivery. A send that completes but is not recorded before a crash is sent again on restart, and an ambiguous transport outcome may reach the owner twice. Delivery is not exactly-once.
- No offline completion spool. A completion that arrives while the daemon is down or unresponsive is reported by the hook, not queued.
- Queue admission: 2 MiB of Markdown per notification, 500 non-terminal notifications and 16 MiB pending globally. A notification that is refused, or a reply that is too large, is reported by the hook with its reason and is never truncated. An oversized reply is replaced by its size and a notice.
- FIFO delivery and destination isolation. One sender delivers in order to one bound destination, so a head waiting on a retry holds back the rows behind it. Rows for another destination are held and never sent there.
- Milestone 5 decisions, before any remote execution: native-session activity detection, unattended execution permissions, and whether and when to notify that a session needs the owner. Milestone 4 sends completions only and decides none of these.

Exit: authorized local Claude responses reach the owner's phone; muting works and routing metadata survives restart.

## Milestone 5 — Bidirectional messaging

Checkpoint 1 (design and persistence) is complete. The owner verified it locally: build, formatting, clippy with warnings denied, and all 432 tests passed. The design and its checkpoint notes are in [Architecture §4.1](ARCHITECTURE.md). Checkpoints 2 (inbound polling) and 3 (session routing) are complete. The owner verified them locally after the Batch A fixes: build, formatting, clippy with warnings denied, and all 475 tests passed. The `/new` and `/projects` parts of "remote session creation, project/session selection and status" are in place; `/status`, `/sessions` and `/cancel` are not, so that item stays open. Checkpoints 4 (Claude execution adapter) and 5 (scheduler and recovery) are implemented on the branch and await the owner's local verification. Durable sessionless responses, the remaining bot commands and end-to-end verification are Batch C. The execution items below stay open until verified. The sessionless-reply deviation and the authorization and polling design are recorded in [Architecture §4.1](ARCHITECTURE.md).

- [ ] Before enabling remote execution, settle native-session activity detection and unattended execution permissions.
- [x] Poll incoming updates with authentication and durable acceptance/deduplication.
- [x] Resolve replies to agent responses, user prompts and response chunks.
- [ ] Resume the correct native session in its actual working directory.
- [ ] Support remote session creation, project/session selection and status.
- [ ] Implement durable per-session FIFO queues, cross-session concurrency and global limit.
- [ ] Implement cancellation and prevent duplicate headless-hook notifications.

Exit: original prototype workflow works end to end in Rust, plus remote creation and queued replies. Unknown or ambiguous replies never execute.

## Milestone 6 — Reliability and security hardening

- [ ] Exercise durable execution and delivery queues across crashes and network outages.
- [ ] Handle uncertain executions without blind replay; define safe session reconciliation.
- [ ] Verify cancellation, timeouts and subprocess cleanup.
- [ ] Test permission boundaries, owner checks, path revalidation and credential redaction.
- [ ] Test project directory checks against a really stalled filesystem (only simulated so far).
- [ ] Verify native CLI overlap policy and document remaining limitations.
- [ ] Verify the Claude Code integration with a real model on the Anthropic API.
- [ ] Measure idle CPU/memory and processing latency; optimize only where evidence warrants.

Exit: dependable daily-use application with explicit failure behavior. Durability and security foundations must already exist in earlier milestones; this milestone validates and hardens them.

## Milestone 7 — Distribution and maintenance

- [ ] Complete interactive setup and service registration/start offers.
- [ ] Support update discovery, explicit verified update, failure recovery and rollback.
- [ ] Handle authorized narrow privilege elevation for protected executable paths.
- [ ] Implement self-uninstall with owned-resource cleanup and explicit data-deletion consent.
- [ ] Complete doctor, relocation repair, logs and service startup configuration.
- [ ] Prepare release automation, Cargo/binstall/install-script/manual installation paths and user documentation.

Exit: publicly distributable Linux v1, with installation/update/uninstallation verified on supported environments.

## Testing strategy

Prefer behavior tests over trivial accessor tests. Unit-test domain policies; use temporary SQLite databases and fake adapters for integration tests; use simulated subprocesses and mock HTTP APIs for failure cases. Real Claude and Telegram-compatible smoke tests are necessary before release; avoid using real credentials in automated fixtures.

| Area | Coverage |
|---|---|
| Projects | Nested directories, most-specific match, symlinks, misleading prefixes, duplicate paths, missing/disabled directories. |
| Routing | Two sessions in one project, different projects, same message ID in different conversations/providers, own replies, split responses, unknown/ambiguous references, restart. |
| Scheduler | FIFO, independent concurrency, global limit, cancellation, duplicate requests and races. |
| Rendering | Long code blocks, tables, Unicode, provider limits and content preservation. |
| Persistence | Transactions, migrations, restart, interrupted execution, polling progress and delivery retry. |
| Security | Unauthorized sender/conversation, path changes, shell metacharacters, secret redaction, socket permissions. |
| Lifecycle | Repeated registration, foreground/service exclusivity, shutdown, relocation, verified updates, rollback and owned-only uninstall. |

## V1 release criteria

- [ ] Install/configure without manual service or hook file edits.
- [ ] Receive Claude responses from registered projects.
- [ ] Continue the exact session by replying to any associated message.
- [ ] Start new sessions remotely.
- [ ] Queue prompts without mixing sessions.
- [ ] Execute independent sessions concurrently.
- [ ] Recover safely from daemon restarts and temporary network failures.
- [ ] Toggle notifications through CLI and messaging provider.
- [ ] Update and completely uninstall through Detachd CLI, preserving data unless explicitly authorized for removal.
- [ ] Operate with low measured idle resource consumption and no required root runtime.

Release gates also include the security requirements in the specification and documented limitations for native session overlap, permissions and provider compatibility. Do not mark a criterion complete without verification.

## After v1

Hybrid workspace registration; additional agent/provider adapters; macOS/Windows; streaming and live interaction where technically feasible; permission-request interaction; attachments and voice; historical session import. Reprioritize using actual usage and measured bottlenecks. No centralized infrastructure or multi-user tenancy planned.

## Working agreement

Keep documents living and update them when implementation evidence changes a decision. Resolve technical unknowns in their owning milestone. Use conventional commits (`type(scope): message`), readable Rust and meaningful behavioral tests. Start with the simplest working vertical slice; do not add speculative dependencies or empty architectural layers.
