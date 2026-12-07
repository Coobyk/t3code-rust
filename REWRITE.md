# Rust/Rune rewrite architecture

T3RS is an unofficial Rust/Rune rewrite of the T3 Code control plane. The upstream TypeScript reference is `pingdotgg/t3code` at `ede75ee8513656675ae42acfb06e4324b9f5ec50`; agents should sparse-clone that repository when they need source reference rather than copying it into this repository.

## Crate ownership

| Crate | Ownership boundary |
| --- | --- |
| `t3rs-contracts` | serde wire/domain contracts, RPC method names, commands, events, projections, shared enums and identifiers |
| `t3rs-core` | pure orchestration and domain decisions; no filesystem, process, network, database, or clock side effects inside decision functions |
| `t3rs-store` | SQLite schema, event store, command receipts, projections, settings, secrets, migrations, maintenance |
| `t3rs-provider-core` | provider traits, capabilities, process/session runtime, common streaming/event mapping |
| `t3rs-provider-claude` | Claude Code adapter |
| `t3rs-provider-codex` | Codex adapter |
| `t3rs-provider-acp` | generic ACP adapter and ACP registry |
| `t3rs-provider-extra` | Cursor, OpenCode, Grok, Antigravity, Kiro, Pi, Muse Code, and fx adapters |
| `t3rs-git` | Git repositories, worktrees, checkpoints, diffs, review state, local branch/commit operations |
| `t3rs-forge` | GitHub/GitLab/other forge integrations, pull requests, issue trackers, repository cloning/publishing |
| `t3rs-terminal` | PTYs, terminals, shell processes, preview processes |
| `t3rs-remote` | auth, pairing, remote environments, peer links, relay/tunnel support |
| `t3rs-workflows` | workflow definitions/runs, scheduled tasks, automation triggers |
| `t3rs-assets` | attachments, media, asset URLs, image/file previews |
| `t3rs-server` | HTTP/WebSocket transport, RPC routing, service composition, authorization, host lifecycle |
| `t3rs-client` | client connection runtime, subscriptions, synchronization, offline/reconnect state |
| `t3rs-ui` | native Rune frontend and all UI state |
| `t3rs-cli` | user-facing CLI entrypoint and host/client commands |

## Coordination rules for parallel port agents

- Touch only your assigned crate unless your task explicitly says integration. Do not edit the workspace `Cargo.toml`; add crate-local dependencies in your own crate manifest when needed.
- Keep the upstream architecture's ownership boundaries: pure decisions in `t3rs-core`, external effects behind services, and typed contracts at the wire boundary.
- Preserve wire compatibility where practical. Upstream uses Effect/Schema tagged unions and websocket RPC; document any intentional incompatibility in the crate public API.
- Do not copy TypeScript wholesale. Port behavior, invariants, edge cases, and protocol semantics into idiomatic Rust.
- Do not use T3 Code trademarks as product branding. The working codename is T3RS and public copy must say it is unofficial.
- Run at least `cargo check -p <your-crate>` before pushing. Push a branch named `port/<crate-or-area>` and report it in structured output.
