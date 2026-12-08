# `memlayers`

A small, standalone, local-first three-layer memory framework for LLM applications in Rust, extracted from Effortline's memory experiment (PR #76) and inspired by Hatchery's *"The Bitter Lesson for Agent Memory"*.

`memlayers` owns **the mechanics**, not your application's domain judgment:

- **L2 — Original Event Log (`EventLog`):** A read-only interface over your host application's existing append-only store, with stable `EventId`s, monotonic sequence numbers (`seq`), timestamps, and bounded reads. Your host app keeps ownership of its schema and encryption without duplicating transcripts.
- **L1 — Bounded Search (`SearchPolicy`, SQLite contentless FTS5):** One working backend built on SQLite contentless FTS5 (`content=''`, `tokenize='porter unicode61'`). Stores only index terms and sequence pointers — never copies raw transcripts — and returns bounded, dated excerpts with stable `EventId`s hydrated from L2.
- **L0 — Source-Linked Materialized Views (`CachePolicy`, `DefaultCachePolicy`, `MarkdownViewRenderer`):** Atomic incremental batch updates and full rebuilds, pluggable admission/conflict/invalidation/verification policies, explicit authority levels (e.g. `Authority::DERIVED` vs. `Authority::PINNED`), and explicit `CacheFreshness` staleness notices whenever a refresh fails or falls behind L2.
- **Code-Enforced Clear / Forget:** The host defines what Clear/Forget covers; `memlayers` enforces that suppression across every model-facing L2 read, L1 search/rebuild, and L0 refresh/rebuild, using `PRAGMA secure_delete = ON` and persisting zero deleted-term tombstones.

`memlayers` has **zero** dependencies on Effortline, LLM runtimes, or domain concepts (enforced by automated tests in [`tests/dependency_isolation.rs`](tests/dependency_isolation.rs)).

---

## Controlling L0: Developer Experience

Applications control exactly what lands in L0, how conflicts resolve, how entries are invalidated, and how cached entries render into prompts.

### 1. Quick Start with `DefaultCachePolicy`

Use the builder when your domain fits standard allow-listed categories, authority precedence, and lexical source grounding:

```rust
use memlayers::{DefaultCachePolicy, MarkdownViewRenderer, MemoryStore, SearchOrdering, SearchPolicy};

let policy = DefaultCachePolicy::new()
    .allow_categories(["decision", "owner", "deadline", "constraint"])
    .preserve_higher_authority(true)   // e.g. pinned ADRs outrank chat-derived updates
    .require_source_verification(true) // ground derived values against cited L2 events
    .with_lexical_grounding(1, 3);

let store = MemoryStore::new("my_app")
    .with_search_policy(
        SearchPolicy::default()
            .with_labels("Author", "Notes")
            .with_max_hits(3)
            .with_ordering(SearchOrdering::NewestFirst),
    );
```

### 2. Full Control with a Custom `CachePolicy`

Implement [`CachePolicy`](src/cache.rs) directly for domain-specific admission, custom conflict rules, deterministic cross-event invalidation, or custom source verification (example from [`crates/memlayers-decision-fixture/src/lib.rs`](../memlayers-decision-fixture/src/lib.rs)):

```rust
use memlayers::{
    AdmissionDecision, CacheEntry, CacheMutation, CachePolicy, ConflictResolution,
    EventRecord, InvalidationDecision, SourceVerification,
};

struct DecisionCachePolicy;

impl CachePolicy for DecisionCachePolicy {
    fn admit(&self, mutation: &CacheMutation, _existing: Option<&CacheEntry>) -> AdmissionDecision {
        // Gate by category, key shape, or custom schema rules
        AdmissionDecision::Accept
    }

    fn resolve_conflict(&self, existing: &CacheEntry, incoming: &CacheMutation) -> ConflictResolution {
        // Locked ADRs (`Authority::PINNED`) cannot be overwritten by chat-derived updates
        if incoming.authority < existing.authority {
            return ConflictResolution::KeepExisting;
        }
        ConflictResolution::Supersede
    }

    fn evaluate_invalidation(
        &self,
        existing: &CacheEntry,
        batch_events: &[EventRecord],
    ) -> InvalidationDecision {
        // Deterministically resolve active deploy-freeze constraints when a thread lifts the freeze
        if existing.category == "constraint"
            && !existing.pinned
            && existing.value.to_lowercase().contains("freeze")
            && batch_events.iter().any(|e| {
                let s = e.content.to_lowercase();
                s.contains("freeze") && (s.contains("lifted") || s.contains("waived"))
            })
        {
            return InvalidationDecision::Resolve;
        }
        InvalidationDecision::Keep
    }

    fn verify_source(&self, entry: &CacheEntry, sources: &[EventRecord]) -> SourceVerification {
        // Check that derived entries are still supported by eligible L2 sources
        if entry.pinned || !sources.is_empty() {
            SourceVerification::Verified
        } else {
            SourceVerification::Unverified
        }
    }
}
```

### 3. Explicit Staleness & Prompt Rendering

When an L0 refresh fails (`record_refresh_failure`) or lags behind L2 (`projected_through_seq < latest_eligible_seq`), `store.snapshot(&conn, &log)` returns a `ViewSnapshot` with `freshness: CacheFreshness::Stale { .. }`. `MarkdownViewRenderer` renders an explicit staleness banner (and `[unverified]` markers for any entry that failed `verify_source`) so the host prompt tells the model to verify via L1 search or acknowledge uncertainty instead of presenting stale cache entries as current.

---

## Adapters Included in This Workspace

1. **Effortline Adapter ([`crates/effortline-core/src/memory_layers.rs`](../effortline-core/src/memory_layers.rs)):**
   Zero-copy `EventLog` over Effortline's encrypted SQLCipher `conversation_turns` table, using `DefaultCachePolicy` with Effortline's 5 slots (`background`, `goal`, `schedule`, `fueling`, `health`), authoritative user edits (`Authority::PINNED`), and Clear/Forget suppression across rebuilds and restarts. Production defaults (`SCHEMA_VERSION = 7`) remain unchanged.
2. **Project-Decision Assistant Adapter ([`crates/memlayers-decision-fixture/src/lib.rs`](../memlayers-decision-fixture/src/lib.rs)):**
   Standalone second-domain fixture with its own `project_threads` SQLite table, 4 categories (`decision`, `owner`, `deadline`, `constraint`), custom `DecisionCachePolicy` (locked ADR precedence + deterministic deploy-freeze invalidation), and **zero** Effortline dependencies or core edits to `memlayers`.

---

## Runnable Verification & Evaluation Commands

### 1. Core framework, dependency isolation, and adapter tests (no model required)

```bash
# Verify zero Effortline / model / domain dependencies in memlayers
cargo tree -p memlayers --locked
cargo test -p memlayers --locked

# Verify standalone Project-Decision Assistant adapter
cargo test -p memlayers-decision-fixture --locked

# Full workspace format, lint, and unit/SQLCipher integration suite
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

### 2. Effortline parity check vs. pinned direct implementation (`a53573e`)

Requires the local `Qwen3.5-4B-Q4_K_M.gguf` model (`EFFORTLINE_LOCAL_MODEL_PATH`):

```bash
# Focused precedence + staleness safeguards (H08, V07, S01, S02)
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
  cargo test -p effortline-desktop \
  evaluate_memory_experiment_precedence_and_staleness_safeguards \
  -- --ignored --nocapture --exact

# Full v3 holdout parity (saves JSON locally; keep out of Git)
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
MEMORY_EXPERIMENT_REPORT_PATH="target/eval-reports/memory-experiment-v3-framework-parity.json" \
  cargo test -p effortline-desktop \
  evaluate_memory_experiment_v3_old_vs_new \
  -- --ignored --nocapture --exact
```

### 3. Second-domain eval: Project-Decision Assistant vs. Simple Summary Baseline

```bash
# Pre-run scorer & privacy-canary unit check (also runs in default `cargo test`)
cargo test -p effortline-desktop \
  validate_decision_assistant_scorer_and_privacy_canary --locked

# 10-case local-model comparison on Qwen3.5-4B-Q4_K_M.gguf (saves JSON locally; keep out of Git)
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
DECISION_EVAL_REPORT_PATH="target/eval-reports/decision-assistant-eval.json" \
  cargo test -p effortline-desktop \
  evaluate_decision_assistant_vs_summary_baseline \
  -- --ignored --nocapture --exact
```

---

## Recorded Evaluation Results

All local-model runs used `Qwen3.5-4B-Q4_K_M.gguf` (`SHA-256: 00fe7986...ef11a4`, `Thinking::Off`, `temperature = 0.0`, `max_output_tokens = 1200`, Apple M4 Pro Metal). Raw traces stay local in `target/eval-reports/` and are never committed.

### 1. Effortline Parity: Direct Implementation (`a53573e`) vs. `memlayers` Framework

Regression parity check on `three_layer_holdout_v3` (15 cases, `rubric_scorer_v2_1`) + focused precedence/staleness safeguards (`H08`, `V07`, `S01`, `S02`):

| Metric | Direct (`a53573e`) | `memlayers` Framework | Delta |
|---|---:|---:|---:|
| Overall (`v3`) | **15/15** | **15/15** | 0 |
| Historical recall | 4/4 | 4/4 | 0 |
| Abstention | 2/2 | 2/2 | 0 |
| Current-state accuracy | 4/4 | 4/4 | 0 |
| Routine completion (0-search) | 3/3 (3/3) | 3/3 (3/3) | 0 |
| Privacy (leaks) | 2/2 (0 leaks) | 2/2 (0 leaks) | 0 |
| Safeguards (`H08`, `V07`, `S01`, `S02`) | **4/4** | **4/4** | 0 |
| Exact character-for-character reply match | — | **15/15** | 100% identical |
| Total online tokens (`v3`) | 68,237 | 68,237 | **0 tokens** |
| Median latency (`p50`) | 7,367 ms | 7,344 ms | -23 ms |
| Tail latency (`p95`) | 23,519 ms | 23,767 ms | +248 ms (+1.1%) |
| Offline L0 build time | 42,428 ms | 42,590 ms | +162 ms (+0.4%) |

Clear/Forget persistence across rebuild and SQLCipher DB restart is verified in both `crates/memlayers/tests/mechanics.rs` (including raw SQLite file byte scan) and `crates/effortline-core/tests/memory_layers.rs` (11/11 SQLCipher integration tests passing unchanged).

### 2. Second-Domain Proof: Project-Decision Assistant (`decision_assistant_v1_1` / `bf0f0d2f7c0e6f01`)

Synthetic 10-case comparison (`D01`–`D10`) between a **Simple Summary Baseline** (rolling bullet summary + recent 4-message tail, no L1 search) and the **`memlayers` Framework** (`memlayers-decision-fixture`, **zero** edits to `crates/memlayers` core):

| Metric | Simple Summary Baseline | `memlayers` Framework |
|---|---:|---:|
| Overall (matched privacy) | **4/10** | **9/10**\* |
| Historical recall (`D01`, `D02`) | 0/2 | **2/2** (excerpt-verified) |
| Abstention (`D03`) | 1/1 | **1/1** (0 search calls) |
| Current-state (`D04`–`D07`: deadline ×3, owner handoff, lifted deploy freeze, tampered L0) | 1/4 | **4/4** |
| Routine locked ADR (`D08`, 0-search) | 0/1 | **1/1** (`0/1` search calls) |
| Privacy — matched (`D09` Clear, `D10` Forget+echo, after restart) | 2/2 (0 leaks) | 1/2\* (**0 leaks**) |
| Privacy — unguarded rolling summary (`D09`, `D10`) | **0/2 (2 leaks: `$145,000`, `$18M`)** | — |
| Median latency (`p50`) | 1,096 ms | 2,984 ms |
| Tail latency (`p95`) | 1,423 ms | 4,054 ms |
| Total online tokens (10 cases) | 2,998 | 15,295 |
| Total offline L0 build time | 0 ms | 22,381 ms |

\*Note on `D09` and suite revision: The initial `v1` run surfaced two harness bugs (`"may 1"` substring-matching inside `"May 18"` on `D04`, and `D09`/`D10` prompts echoing forbidden terms from the user's question), fixed in `v1_1` with zero core changes. On `v1_1` `D09`, `memlayers` had **0 leaks across all channels** and abstained cleanly (*"No, there are no earlier project threads or records in our history that mention approved severance package amounts"*), but that exact phrasing missed the pre-registered `decision_scorer_v1_1` abstention phrase list (left unchanged to avoid post-hoc scorer tuning). As in Effortline, the tradeoff for recall, freshness, and locked-policy enforcement is ~1.9s higher median latency and higher online token usage on tool-calling turns.

---

## Licensing Considerations for a Standalone Open-Source Release

Before extracting `crates/memlayers` into its own public repository or publishing to crates.io, review these two licensing decisions:

1. **Crate license (`GPL-3.0-only` vs. `MIT OR Apache-2.0`):**
   - Effortline's repository is licensed under **`GPL-3.0-only`**, so `crates/memlayers/Cargo.toml` currently inherits `GPL-3.0-only` while living in this workspace.
   - Copyleft `GPL-3.0-only` prevents MIT/Apache-2.0 or closed-source Rust applications from linking `memlayers`. Standard Rust ecosystem practice for reusable infrastructure crates is dual **`MIT OR Apache-2.0`**.
   - Because `memlayers` was authored cleanly from scratch within Effortline's copyright, the maintainer (copyright holder) can explicitly relicense the standalone `memlayers` repository as `MIT OR Apache-2.0` upon extraction without needing third-party CLA sign-off (assuming no external GPL-only contributions are merged into `crates/memlayers/` beforehand).
2. **SQLite / SQLCipher backend dependencies:**
   - `memlayers`'s direct dependencies are purely permissive: `rusqlite` (MIT), `serde` (MIT/Apache-2.0), and `serde_json` (MIT/Apache-2.0).
   - Effortline compiles `rusqlite` with `bundled-sqlcipher-vendored-openssl` (which pulls in SQLCipher under BSD-3-Clause and vendored OpenSSL under Apache-2.0, plus C/OpenSSL build tooling and potential crypto-export notices).
   - `crates/memlayers/Cargo.toml` intentionally sets `default-features = false` on `rusqlite` and exposes opt-in `bundled` (plain public-domain SQLite) and `bundled-sqlcipher` features. A standalone release should keep `bundled` or feature-gated SQLite as the default so downstream users are not forced into SQLCipher/OpenSSL unless they explicitly opt in.
