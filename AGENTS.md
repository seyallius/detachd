# AGENTS.md

Canonical, agent-agnostic instructions for this repository. `CLAUDE.md` imports this file; do not duplicate its content elsewhere. Agent-specific notes go in that agent's own file, never here.

## Project

Detachd is a local-first, self-hosted remote companion for terminal AI coding agents, written in Rust. V1 targets Linux, Claude Code and Telegram-compatible messaging. One executable provides CLI, daemon and agent-hook entry points.

Read before non-trivial work. These are the approved source of truth; if code and docs disagree, say so and propose a doc update rather than silently diverging.

- [docs/SPECIFICATION.md](docs/SPECIFICATION.md): requirements, routing invariant, security, failure behavior.
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): ports/adapters design, IPC, storage, layout, candidate dependencies.
- [docs/ROADMAP.md](docs/ROADMAP.md): ordered milestones, exit criteria, testing strategy. Check items off only when verified.

Do not redesign the product or work ahead of the current milestone. Resolve unknowns in their owning milestone; ask the user when a consequential decision cannot be inferred.

## Architecture rules

- Pragmatic modular monolith, Ports and Adapters. One Cargo package with `lib` + `bin`; `main.rs` only wires and dispatches, testable logic lives in the library.
- Domain and application code must not depend on Telegram payloads, Claude event shapes, SQLite or systemd. Those live behind adapters (`AgentAdapter`, `MessagingProvider`, `ServiceManager`).
- Add an abstraction only for a real substitution or testing need. No trait per struct, no repository per table, no actor framework, no empty scaffolding modules.
- Routing invariant: every recognized message maps to exactly one internal session. Unknown or ambiguous references fail closed. Never guess a session from project name or recency.
- Execution state and notification delivery state are separate. Never re-execute a prompt because delivery failed. Never blindly replay an execution that was running at a crash.
- Dependencies: add only when needed, with the smallest feature set. Prefer std and already-chosen crates (see Architecture §8). Excluded for v1: web frameworks, ORMs, brokers, actor frameworks, plugin loaders, Docker requirement.

## Rust conventions

- Stable toolchain, latest edition. MSRV is not selected; do not raise requirements casually.
- `cargo fmt` defaults and `clippy` defaults; no custom `rustfmt.toml`/`clippy.toml` without a concrete reason. Fix warnings, do not `#[allow]` without a one-line justification.
- Imports that share a root are grouped into one nested `use` tree, for example `use std::{io::{self, Write}, path::{Path, PathBuf}};`. Keep `#[cfg]` attributes, aliases, glob imports and differing visibility on their own lines, and do not merge across blank-line groups or unrelated scopes. This is manual: stable rustfmt does not merge imports, and nightly-only import settings are not used.
- Library code: typed errors with `thiserror`, propagate with `?`, add context at boundaries. `anyhow` only in `main`/top-level reporting. No `unwrap`/`expect`/`panic!` outside tests, except for proven invariants with an explanatory message.
- No `unsafe` unless unavoidable, isolated and documented with a `// SAFETY:` comment.
- Parse, don't validate: use newtypes and enums to make invalid states unrepresentable (IDs, canonical paths, states). Prefer `&str`/`&Path`/slices in parameters; avoid needless clones and `Arc<Mutex<_>>`.
- Async: Tokio only where I/O requires it. Never block async workers on SQLite or subprocess output (use the dedicated DB worker / `spawn_blocking`). Every spawned task has an owner and a cancellation path.
- Paths are `Path`/`PathBuf`, never lossy strings; compare canonicalized, component-aware paths, never string prefixes.
- Subprocesses: `Command` with explicit args or stdin. Never build shell strings from untrusted input.
- Modules are small and named for what they own. Public API is minimal (`pub(crate)` by default). Doc comments on public items state contract and failure modes; comments elsewhere explain *why* only.

## Simplicity

Use the installed `ponytail` skill's ladder: does it need to exist, is it already here, does std cover it, is a dependency already present, then the minimum code. Be lazy about the solution, never about understanding the problem, trust-boundary validation, error handling, security or the tests the change requires. Mark deliberate shortcuts with a `shortcut: <limit>, <when to upgrade>` comment. Keep diffs focused; no drive-by refactors.

## Errors and testing

- Failures are explicit and actionable for the owner. No silent drops, truncation or swallowed errors. Uncertain outcomes are recorded and surfaced.
- Test behavior, not accessors. Core logic is testable without real agents or providers: use fakes for ports, temporary SQLite databases, simulated subprocesses and mock HTTP.
- Add a failing test before fixing a bug. Cover the cases listed in the ROADMAP testing table for the area you touch (nested paths, duplicate messages, crash recovery, shell metacharacters, etc.).
- Automated tests never use real credentials or the user's real home, config or Claude settings; use temp dirs and injected paths.

## Security and reliability

- Authenticate the configured messaging owner and conversation before any processing. Re-validate project authorization at execution time.
- Secrets: never commit, log or echo them; redact in logs and errors. Restrictive permissions (0600 files, 0700 dirs/sockets). Daemon and agents run unprivileged; never elevate the daemon.
- Treat all external input (messages, hook payloads, IPC frames, agent output, filesystem contents) as untrusted: bound sizes, validate, time out.
- Modify only Detachd-owned hook/service artifacts; preserve unrelated user settings. Never delete project files or native agent history.
- Persist before acknowledging. Do not claim exactly-once semantics.
- Never mutate the user's real `~/.claude`, `~/.codex`, systemd units or shell config during development or tests without explicit approval.

## Workflow and verification

Once `Cargo.toml` exists, a change is done only when these pass (state which you ran, and which you could not):

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo nextest run --all-features
```

Prefer `cargo nextest run --all-features` for tests. Fall back to `cargo test --all-features` when Nextest fails to run or does not cover what is required, such as doctests, and say which runner was used. Run the tests as a non-root user: the daemon refuses root, so its tests fail there.

- Search with `rg`, not `grep -r`.
- Read the real code before editing; keep roadmap checkboxes and docs in sync with verified reality.
- Do not install global tools or change global agent configuration without user approval.

## Git workflow

- One feature branch (`feat/milestone-<n>-<name>`) and one pull request per milestone. Never commit to `main`.
- A milestone is verified, approved and merged into `main` before the next milestone's branch exists. Create that branch from the updated `main`, never from another milestone branch.
- Commit small, focused changes on the milestone branch without asking.
- Never push. The user pushes, opens pull requests and merges.
- Do not merge, rebase, delete branches or rewrite history unless the user asks.

## Commits

[Conventional Commits](https://www.conventionalcommits.org/): `type(scope): imperative summary` (≤72 chars), body explains *why*. Types: `feat fix docs refactor test perf build ci chore revert`. Scope is the module or area, e.g. `cli daemon ipc domain app ports claude telegram db platform config deps agents docs`. Breaking changes use `!` and a `BREAKING CHANGE:` footer. One logical change per commit; code, its tests and its doc update travel together.

> For commit author, ask the user what the username and email should be. Don't commit with agent name (e.g., co-author by claude).

## Skills

Shared skills live in `.agents/skills/` (single source; `.claude/skills/<name>` are symlinks to it). Pinned in `skills-lock.json`; restore or update with `npx skills install` / `npx skills update`. Do not hand-edit installed skills; to change one, fork it deliberately and say so.

| Skill | Upstream | Use |
|---|---|---|
| `ponytail` | DietrichGebert/ponytail | Minimal-change discipline on any coding task. |
| `handoff` | mattpocock/skills | User-invoked (`/handoff` in Claude Code, `$handoff` in Codex) to pass work between sessions/agents. |

Add a skill only for a concrete, recurring need, and record it in this table.

## Agent interoperability and handoff

- This file is the only shared instruction source. Per-agent files stay minimal: `CLAUDE.md` imports `@AGENTS.md`; Codex reads `AGENTS.md` directly. Personal/local overrides go in gitignored files (`CLAUDE.local.md`, `.claude/settings.local.json`, `AGENTS.override.md`).
- Durable state lives in the repo, not in chat: the ROADMAP checkboxes, docs, tests, commits. Do not keep plans or progress notes only in agent memory.
- At a session boundary, leave the tree in a describable state: say what is done and verified, what is in progress, what is next, and what is blocked or assumed. Distinguish verified facts from assumptions.
- Handoff documents are written to the OS temp directory and are not durable: copy one somewhere safe if the next session may not start soon. They reference docs, issues and commits by path instead of copying them, and never contain secrets.
- A receiving agent re-checks `git status`, branch and test state before trusting a handoff.

### Compacting the conversation

When the user asks to compact the conversation (or similar: "let's compact", "free some context"), you can't run the compaction command yourself. Give them your CLI's command (e.g. `/compact` or `/compress`) with instructions for the summary, as one block ready to paste. If the command takes no instructions, give the bare command, then the instructions as a second block to paste right after compacting.

The instructions say what must be kept for the work to go on: the milestone or task, branch and worktree, the spec/plan files by path, settled decisions with their reasons, what is built and committed (hashes) and what is next, open questions, and anything already ruled out so it isn't redone. Leave out what those files or `git log` already hold in full.
