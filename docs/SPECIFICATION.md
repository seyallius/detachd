# Detachd — Product specification

Status: approved high-level direction; under development. Roadmap Milestones 1 (foundation), 2 (daemon and local communication) and 3 (project and agent integration) are implemented and verified; they cover only part of this specification, and the rest is not yet implemented or validated. Target: v1. This is a living document. See [Architecture](ARCHITECTURE.md) and [Roadmap](ROADMAP.md).

## 1. Purpose and scope

Detachd is a local-first, self-hosted remote companion for terminal AI coding agents. It lets an owner receive agent responses away from their workstation, continue the correct conversation by replying, and start new work remotely. It runs on the same machine as the agent; no central Detachd servers, remote workers or multi-user tenancy are planned. The native agent remains usable independently.

V1 targets Linux, Claude Code and Telegram-compatible messaging APIs. One executable provides management commands, daemon operation and agent hook entry points. Additional agents, providers and operating systems are future extensions, not v1 dependencies.

## 2. Application lifecycle

| ID | Requirement |
|---|---|
| AL-01–03 | Single executable; interactive initial setup; manual configuration supported. |
| AL-04–08 | Background daemon; start/stop/restart; one daemon per OS user; status/health; accessible logs. |
| AL-09–12 | Automatic startup at login or boot where configured; graceful shutdown; persisted-state recovery; unprivileged daemon and agent execution. |
| AL-13–18 | Single-command service registration; idempotent registration/removal; unregister preserves data; actionable unsupported-manager errors; independent foreground mode; OS supervision. |
| AL-19–28 | Setup offers service registration/start; self-managed installation lifecycle; self-update; authenticated and verified releases; safe failed-update recovery; complete self-uninstall; explicit confirmation for data deletion; remove only owned resources; diagnostics; preserve compatible configuration and state across updates. |

Linux uses a systemd user service and XDG config, data, cache and runtime locations. Boot or logout persistence may require lingering; explain and obtain authorization before changing it. Support installation via cargo install, cargo binstall, install script or manually placed executable without enforcing its location. If replacement/removal requires privilege, elevate only the specific operation with user authorization, not the daemon or entire CLI. Diagnose stale service paths after executable relocation; re-registration repairs them. Do not scan for relocated binaries.

Discover updates automatically and notify the owner; support manual checks. Installation requires an explicit update command in v1, and must not interrupt active executions. A configurable check interval is the intended approach. Uninstall removes owned integration/service artifacts and executable; preserve configuration/state unless explicitly authorized for deletion. Never delete project files, native session history or unrelated hooks.

Illustrative CLI (names provisional): `init`, `install`, `start`, `stop`, `restart`, `status`, `logs`, `doctor`, `update`, `uninstall`, `run`. Maintenance must remain possible when the daemon is stopped.

## 3. Project management

A project is an explicitly authorized existing directory, not necessarily a Git repository or a directory containing a build manifest. V1 registers individual directories; future hybrid registration will also allow workspaces.

| ID | Requirement |
|---|---|
| PM-01–05 | Add, remove, list, name and rename registrations. |
| PM-06–09 | Enable/disable; validate existence and accessibility; canonicalize absolute paths; prevent duplicate directory registrations. |
| PM-10–13 | Restrict remote execution to registered enabled projects; persist registrations; detect unavailable directories; never modify project contents through registry operations. |

Recognize descendant directories using component-aware canonical path matching, not raw string prefixes. The most specific registered ancestor wins; a disabled nested registration must not silently fall back to an enabled parent (proposed conservative interpretation). Preserve the actual session working directory when resuming. Revalidate authorization before execution. Project registration is not a filesystem sandbox.

Illustrative commands: `project add [path]` (defaults to current directory), `project remove <name>`, `project list`, `project rename <name> <new-name>`, `project enable <name>`, `project disable <name>`, `project info <name>`.

## 4. Agent integration

- Discover and validate installed Claude Code; configure and remove only Detachd-owned hooks/settings.
- Receive native agent lifecycle events and completed responses; discover sessions through events.
- Create and resume headless sessions, report outcomes and cancel Detachd-managed executions.
- Do not install agents, manage subscriptions/models, replace native CLIs or silently bypass their permission models.
- Translate agent-specific events and identifiers through adapters. Prevent duplicate notifications from headless execution results and hooks.

## 5. Sessions and execution

A project identifies where work is authorized; a session identifies the native conversation; an execution represents one prompt. Maintain known sessions and their actual working directories. Support listing sessions, inspecting status, remote creation, continuation, cancellation of queued prompts and cancellation of managed executions.

Different sessions may run concurrently, including within one project. Within a session, managed prompts run sequentially in FIFO order. A configurable global concurrency limit bounds work. Concurrent sessions can still modify the same files; no filesystem isolation is promised.

### Primary workflows

**Continue:** owner starts Claude normally in a registered project → completed turn triggers notification → owner replies remotely → Detachd resolves the exact session → resumes it in the original directory → delivers result.

**Start:** owner selects an authorized project remotely → submits initial prompt → Detachd creates a new native session → delivers response → subsequent replies continue that session.

### Routing invariant

Every recognized incoming prompt and outgoing response (including each chunk) maps to exactly one internal session. Replying to an agent response, an earlier user prompt or another recognized associated message follows the same rule. Idle sessions execute; busy sessions enqueue. Persist mappings rather than recursively traversing reply chains. Scope external message identity by provider instance and conversation. Reject unknown or ambiguous mappings; never guess a session from the project name or most recent activity.

Native CLI activity detection remains an implementation investigation. V1 does not promise live control of a running local agent process.

## 6. Messaging

Support text prompts and completed responses over Telegram-compatible APIs. Authenticate incoming requests before processing. Preserve Markdown, code blocks and tables as far as the provider supports; split long responses without losing content, and permit replies to every chunk. Associate responses with project, agent and session. Acknowledge prompts, indicate queued/running state and report failures. Deduplicate inbound requests and suppress duplicate logical notifications.

Unsolicited local-turn notifications are enabled by default. Global and per-project toggles are available via CLI and messaging integration. Muting notifications does not disable project authorization, remote execution or responses to explicitly remote prompts. Global mute overrides project notification preferences (proposed precedence). No AFK detection.

Illustrative bot commands: `/start`, `/help`, `/projects`, `/new`, `/sessions`, `/status`, `/cancel`; use interactive controls where supported. Exact private chat/group/channel arrangement and provider capability differences remain open.

## 7. Persistence and recovery

Persist registrations, sessions, message associations, execution queues/status, polling state, pending deliveries and notification preferences locally. Use SQLite for mutable state. Acknowledge durable acceptance only after committing the request; avoid advancing polling state past unpersisted requests.

| Failure | Expected behavior |
|---|---|
| Network/API outage | Retain pending deliveries and retry with backoff. |
| Duplicate incoming message | Do not create another execution. |
| Agent failure/unavailable executable | Report actionable failure. |
| Missing project directory | Reject execution and explain. |
| Daemon restart | Restore persisted queues and mappings. |
| Crash during execution | Mark interrupted/uncertain; do not blindly replay side effects. |
| Delivery failure after agent success | Retry delivery, never re-execute the prompt. |

Exactly-once external execution or delivery is not guaranteed. Uncertain outcomes must be visible to the owner. Recovery of queued work must respect current authorization and session safety.

## 8. Security and privacy

Authenticate the configured messaging owner and validate conversation context. Restrict execution to registered enabled projects; canonicalize paths and enforce directory boundaries. Run daemon/agents unprivileged. Protect credentials and sensitive state with restrictive permissions; redact secrets from logs. Pass prompts as subprocess arguments or input, never shell interpolation. Respect agent permissions. Verify updates and require explicit authorization for destructive maintenance. Keep state local and avoid unnecessary telemetry. Messaging content necessarily passes through the configured provider. A compromised messaging account can expose the user's machine through agent capabilities; document this risk.

## 9. Non-functional requirements

- Reliability: no silent prompt loss or response truncation; explicit failures and uncertainty.
- Performance: low idle CPU/memory; measure before setting targets or optimizing.
- Concurrency: independent sessions do not unnecessarily block each other.
- Portability: isolate OS-specific behavior.
- Maintainability/testability: clear boundaries; test core without real agents or providers.
- Usability: normal operation does not require editing service or hook files.
- Observability: actionable errors, logs and diagnostics.
- Privacy: local state, no unnecessary telemetry.

## 10. Deferred scope

Hybrid workspace discovery; additional agents/providers; macOS/Windows support; live native-process interaction; remote permission approvals; streaming responses; images/files/voice; importing all historical sessions; unattended update installation. Multi-user tenancy and centralized infrastructure are not product goals.

## 11. Open implementation questions

Claude lifecycle and native-session concurrency; unattended agent permissions; hook buffering while daemon is unavailable; Telegram-compatible conversation/capability differences; exact update verification and rollback; IPC and database contracts. Resolve in the relevant milestones, not through speculative feature expansion.
