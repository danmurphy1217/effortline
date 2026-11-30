# Effortline agent instructions

This is the canonical entry point for coding agents. Read it before changing code. The linked guides hold detailed shared policy. A local module guide may add facts about its module, but it cannot override these rules. If instructions conflict, stop and report the conflict.

## Documents and precedence

- Approved decisions in the [decision log](docs/decisions/README.md) come first. Then this file, then the guides under `docs/engineering/`, then the [roadmap](docs/product/roadmap.md) and [vision](docs/product/vision.md). The README summarizes and links; it does not set rules.
- A proposal, a future milestone, or a hypothesis is not authorization. Never describe planned work as shipped.
- If two documents conflict, stop and report the conflict.

## Product boundaries

- Build a free, local-first companion for any endurance athlete's own training history. Local-first is a permanent floor: no account required, no remote inference of athlete data unless the athlete opts in with their own API key ([D13](docs/decisions/README.md#d13-optional-remote-model-with-the-athletes-own-key)), and no hidden network traffic. The local model stays the free default. Do not add a social feed, paywall, or analytics SDK. Any optional network feature needs its own approved decision. Development-only evaluation judges may receive synthetic data, never athlete data.
- Chat leads the experience. Users ask anything; do not route or restrict questions. The model answers through a small, sport-agnostic set of typed tools. Rust tools calculate every measure and choose evidence. The model may explain and coach, including training prescriptions, behind a clear no-liability statement. It cannot invent a number about the athlete's data, turn a guess into a recorded fact, or invent a citation. Guidance numbers, such as a prescribed distance or grams of carbohydrate per hour, are allowed when framed as guidance.
- Keep original imported files immutable and encrypted once storage exists. Keep source identity, provenance, and derived measures separate. New sources must use one canonical importer.
- Treat FIT files, provider fields, filenames, notes, prompts, and model tool arguments as untrusted input. A model never gets direct database or filesystem access.
- Keep private athlete files, credentials, model traces, and unsanitized recordings out of Git. Do not use personal training data in examples or tests that are committed.
- M1 targets Apple Silicon macOS. Design the core and backup format for later Windows and Linux adapters. Do not add future-platform UI or providers before their need is proven.

## Code boundaries

- `crates/effortline-core/` owns import, canonical records, encryption-independent domain rules, analysis, evidence, and investigation contracts. It must not import Tauri, React, AppKit, Keychain, or platform paths.
- `apps/desktop/src-tauri/` owns the desktop command boundary and OS adapters: file selection, secret storage, model process, windows, and packaging. Commands validate input and call the core. They do not duplicate analysis rules.
- `apps/desktop/src/` owns presentation and user interaction. It uses typed, versioned commands. It does not read the database or activity files directly.
- Keep the toolset small. Prefer a new parameter to a new tool, and add a tool only when no existing tool can express the need. A new sport must not need a new tool.
- Give each durable fact one owner. Use explicit types and stable error codes across boundaries. Add a new layer only for a real ownership, security, or reuse need.
- Model application-owned data with explicit Rust structs and enums. Use typed Serde DTOs for every command, provider, and local-model request or response; do not pass `serde_json::Value`, string-keyed maps, or untyped objects across those boundaries. Parse external JSON into a typed DTO at ingress, reject unknown fields where the contract is closed, and map provider data into core-owned types. Use distinct newtypes or enums when two string or numeric values have different meanings.
- Keep the app honest. A placeholder screen must not claim that import, encryption, or analysis works before it does.

## Scope and approval

- Build only what the [roadmap](docs/product/roadmap.md) lists for the current release (v0, [D16](docs/decisions/README.md#d16-v0-release-scope)), or a task the maintainer approved, and state its non-goals. A bug fix, security fix, or doc correction that stays inside the existing guarantees needs no separate approval.
- A feature with a proposed design, such as [athlete memory](docs/engineering/athlete-memory.md), waits for the maintainer to approve that design. Then build it one reviewable PR at a time, in the roadmap's order.
- Stop for maintainer approval before you add a network data flow, accounts, identity, cloud sync, external writes, or sharing; change a product guarantee; add scope to the current release; or start work for a later release.
- Update the affected docs, roadmap status, and evaluation status in the same PR as a behavior change.

## Required workflow

1. Read [architecture](docs/engineering/architecture.md), [code guidelines](docs/engineering/code-guidelines.md), [testing](docs/engineering/testing.md), and [delivery](docs/engineering/delivery.md). Read any local guide for the files you change.
2. Inspect nearby code and tests. State the intended behavior and any material uncertainty before a broad change.
3. Make the smallest complete change. Do not copy product code or configuration from another project. Do not add speculative layers or tests.
4. Run checks that match the risk. Review the full diff and scan for secrets or private activity data before a commit or push.
5. Report the user-visible outcome, the tests and evaluations that ran and their results, what did not run or stays unverified, remaining risk, open decisions, and the next unblocked task. Never claim a test passed unless it ran.

## Commands

- Install locked Rust and desktop dependencies: `./scripts/setup-dev.sh`
- Rust core tests: `cargo test -p effortline-core --locked`
- Workspace tests: `cargo test --workspace --locked`
- Rust core format: `cargo fmt --all --check`
- Rust core lint: `cargo clippy -p effortline-core --all-targets --locked -- -D warnings`
- Desktop and core lint: `cargo clippy --workspace --all-targets --locked -- -D warnings`
- Desktop tests: `pnpm --dir apps/desktop test`
- Desktop type check: `pnpm --dir apps/desktop check`
- Desktop lint: `pnpm --dir apps/desktop lint`
- Desktop format check: `pnpm --dir apps/desktop format:check`
- Desktop build: `pnpm --dir apps/desktop build`
- Desktop development: `pnpm --dir apps/desktop tauri dev`

These commands are the current baseline. Add behavior tests and wider checks when the relevant feature exists.
