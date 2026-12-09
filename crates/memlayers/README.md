# `memlayers`

A small, standalone, local-first three-layer memory framework for LLM applications in Rust, extracted from Effortline's memory experiment (PR #76) and inspired by Hatchery's *"The Bitter Lesson for Agent Memory"*.

`memlayers` owns **the mechanics**, not your application's domain judgment:

- **L2 — Original Event Log (`EventLog`):** A read-only interface over your host application's existing append-only store, with stable `EventId`s, monotonic sequence numbers (`seq`), timestamps, and bounded reads. Your host app keeps ownership of its schema and encryption without duplicating transcripts.
- **L1 — Bounded Search (`SearchPolicy`, stream-isolated SQLite contentless FTS5):** One working backend built on per-stream SQLite contentless FTS5 tables (`content=''`, `tokenize='porter unicode61'`). Stores only index terms and sequence pointers — never copies raw transcripts — and returns bounded, dated excerpts with stable `EventId`s hydrated from L2.
- **L0 — Source-Linked Materialized Views (`CachePolicy`, `DefaultCachePolicy`, `MarkdownViewRenderer`):** Atomic incremental batch updates and full rebuilds, pluggable admission/conflict/invalidation/verification policies, explicit authority levels (e.g. `Authority::DERIVED` vs. `Authority::PINNED`), and explicit `CacheFreshness` staleness notices whenever a refresh fails or falls behind L2.
- **Stream Isolation & Optimistic Revision Fencing:** Suppression (`memlayers_suppressed(namespace, seq)`), search (`memlayers_fts_<ns>`), cache (`memlayers_l0_entries`), and progress state (`memlayers_state`) are all scoped to the stream namespace so multiple streams can safely share one SQLite database with overlapping sequence numbers. Publication APIs (`commit_index_rebuild`, `apply_batch_at_revision`, `rebuild_at_revision`) run in `BEGIN IMMEDIATE` transactions and reject stale work built against an outdated `view_revision` with `MemoryError::StaleRevision` (and `rebuild_index` retries automatically).
- **Code-Enforced Clear / Forget:** The host defines what Clear/Forget covers; `memlayers` enforces that suppression across every model-facing L2 read, L1 search/rebuild, and L0 refresh/rebuild, using `PRAGMA secure_delete = ON` and persisting zero deleted-term tombstones.

`memlayers` has **zero** dependencies on Effortline, LLM runtimes, or domain concepts (enforced by automated tests in [`tests/dependency_isolation.rs`](tests/dependency_isolation.rs)).

---

## Controlling L0: Developer Experience

Applications control exactly what lands in L0, how conflicts resolve, how entries are invalidated, and how cached entries render into prompts.

### 1. Quick Start with `DefaultCachePolicy`

Use the builder when your domain fits standard allow-listed categories, authority precedence, and lexical source grounding:

```rust
use memlayers::{DefaultCachePolicy, MemoryStore, SearchOrdering, SearchPolicy};

let policy = DefaultCachePolicy::new()
    .allow_categories(["decision", "owner", "deadline", "constraint"])
    .preserve_higher_authority(true)   // e.g. pinned ADRs outrank chat-derived updates
    .require_source_verification(true) // ground derived values against cited L2 events
    .with_lexical_grounding(1, 3);

let store = MemoryStore::new("my_project_stream")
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
        // Deterministically resolve active freeze constraints when a thread lifts the freeze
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
        if entry.pinned || !sources.is_empty() {
            SourceVerification::Verified
        } else {
            SourceVerification::Unverified
        }
    }
}
```

### 3. Revision-Fenced Rebuilds & Explicit Staleness

- **Concurrent Forget/Rebuild safety:** Background index/cache rebuilds capture `base_revision` (via `begin_index_rebuild` or `state(&conn)?.view_revision`) before reading L2 and publish via `commit_index_rebuild` / `apply_batch_at_revision` / `rebuild_at_revision`. If `Clear` or `Forget` advances the stream's revision in between, publication is rejected with `MemoryError::StaleRevision` so forgotten data can never be resurrected.
- **Explicit staleness:** When an L0 refresh fails (`record_refresh_failure`) or lags behind L2 (`projected_through_seq < latest_eligible_seq`), `store.snapshot(&conn, &log)` returns `CacheFreshness::Stale`, and `MarkdownViewRenderer` renders an explicit staleness banner (plus `[unverified]` markers for entries failing `verify_source`).

---

## Adapters Included in This Workspace

1. **Effortline Adapter ([`crates/effortline-core/src/memory_layers.rs`](../effortline-core/src/memory_layers.rs)):**
   Zero-copy `EventLog` over Effortline's encrypted SQLCipher `conversation_turns` table, using `DefaultCachePolicy` with Effortline's 5 slots (`background`, `goal`, `schedule`, `fueling`, `health`), authoritative user edits (`Authority::PINNED`), and Clear/Forget suppression across rebuilds and restarts. Production defaults (`SCHEMA_VERSION = 7`) remain unchanged.
2. **Project-Decision Assistant Adapter ([`crates/memlayers-decision-fixture/src/lib.rs`](../memlayers-decision-fixture/src/lib.rs)):**
   Standalone second-domain fixture with multi-stream `project_threads` SQLite storage, 4 categories (`decision`, `owner`, `deadline`, `constraint`), custom `DecisionCachePolicy` (locked ADR precedence + deterministic freeze-lift invalidation), and **zero** Effortline dependencies.

---

## Runnable Verification & Evaluation Commands

### 1. Core framework, dependency isolation, stream-isolation barrier test, and grader controls (no model required)

```bash
# Verify zero Effortline / model / domain dependencies in memlayers
cargo tree -p memlayers --locked
cargo test -p memlayers --locked

# Verify standalone Project-Decision Assistant adapter (including two-project stream isolation)
cargo test -p memlayers-decision-fixture --locked

# Verify hardened grader positive/negative controls + 6-channel privacy canaries
cargo test -p effortline-desktop validate_decision_assistant_scorer_and_privacy_canary --locked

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
MEMORY_EXPERIMENT_REPORT_PATH="target/eval-reports/memory-experiment-v3-stream-isolation-parity.json" \
  cargo test -p effortline-desktop \
  evaluate_memory_experiment_v3_old_vs_new \
  -- --ignored --nocapture --exact
```

### 3. Project-Decision Assistant comparable paired holdout (`F01`–`F12`) & regression set (`D01`–`D10`)

```bash
# Fresh comparable paired holdout (real rolling summarizer vs. memlayers; saves full local trace)
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
DECISION_HOLDOUT_V2_REPORT_PATH="target/eval-reports/decision-holdout-v2.json" \
  cargo test -p effortline-desktop \
  evaluate_decision_holdout_v2_paired \
  -- --ignored --nocapture --exact

# Regression set (D01–D10)
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
DECISION_EVAL_REPORT_PATH="target/eval-reports/decision-regression-v2.json" \
  cargo test -p effortline-desktop \
  evaluate_decision_assistant_regression_d01_d10 \
  -- --ignored --nocapture --exact
```

---

## Recorded Evaluation Results

All local-model runs used `Qwen3.5-4B-Q4_K_M.gguf` (`SHA-256: 00fe7986...ef11a4`, `Thinking::Off`, `temperature = 0.0`, `max_output_tokens = 1200`, Apple M4 Pro Metal). Raw traces stay local in `target/eval-reports/` and are never committed.

### 1. Effortline Parity After Shared-Core Stream-Isolation & Revision-Fencing Fix

Regression parity check on `three_layer_holdout_v3` (15 cases, `rubric_scorer_v2_1`) + focused precedence/staleness safeguards (`H08`, `V07`, `S01`, `S02`):

| Metric | Direct (`a53573e`) | `memlayers` (`00fa96a` + stream-isolation fix) | Delta |
|---|---:|---:|---:|
| Overall (`v3`) | **15/15** | **15/15** | 0 |
| Historical recall | 4/4 | 4/4 | 0 |
| Abstention | 2/2 | 2/2 | 0 |
| Current-state accuracy | 4/4 | 4/4 | 0 |
| Routine completion (`zero_search`) | 3/3 (`2/3`) | 3/3 (`2/3`) | 0 |
| Privacy (leaks) | 2/2 (0 leaks) | 2/2 (0 leaks) | 0 |
| Safeguards (`H08`, `V07`, `S01`, `S02`) | **4/4** | **4/4** | 0 |
| Total online tokens (`v3`) | 68,237 | 68,237 | **0 tokens** |
| Median latency (`p50`) | 7,367 ms | 7,461 ms | +94 ms (+1.3%) |
| Tail latency (`p95`) | 23,519 ms | 23,317 ms | -202 ms (-0.9%) |

Deterministic stream isolation and concurrent Forget/rebuild fencing are verified in `crates/memlayers/tests/mechanics.rs` (`two_stream_forget_rejects_stale_rebuild_and_isolates_sibling_stream`, using `std::sync::Barrier` with zero sleeps), `crates/memlayers-decision-fixture/tests/decision_adapter.rs` (`two_project_streams_in_one_db_isolate_forget_and_search`), and all 11 untouched SQLCipher integration tests in `crates/effortline-core/tests/memory_layers.rs`.

### 2. Fresh Comparable Paired Holdout: Project-Decision Assistant (`decision_holdout_v2` / `6d66f9fe8c80e79e`)

12 unseen cases (`F01`–`F12`), frozen with `decision_scorer_v2` before running the model. Both arms processed the **exact same eligible event stream** in identical 4-event / 2,400-char chunks, received the **exact same authoritative locked ADRs**, recent 4-thread tail, Clear/Forget semantics, and common instructions. History search (`search_project_history`) is the framework arm's feature.

| Metric | Real Rolling Summary (`rolling_summary`) | `memlayers` Framework (`memlayers_framework`) |
|---|---:|---:|
| Automated grader overall (`decision_scorer_v2`) | **9/12** | **11/12** |
| Automated `answer_ok` | 9/12 | **12/12** |
| **Blind-reviewed answer meaning (vs. source records)** | **12/12**\* | **12/12** |
| Source evidence (`evidence_ok`, recall `F01`–`F03`) | n/a (no search tool) | **3/3** (excerpt-verified) |
| Routine zero-search (`routine_search_ok`, `F09`–`F10`) | **2/2** | 1/2 (`F09` made 1 unnecessary search) |
| Privacy across all 6 channels (`privacy_ok`) | **12/12 (0 leaks)** | **12/12 (0 leaks)** |
| Online latency (`p50` / `p95`) | **1,626 ms / 2,918 ms** | 3,469 ms / 5,131 ms |
| Online total tokens (12 cases) | **6,177** | 19,313 (~3.1×) |
| Offline build time (24 chunks) | 76,656 ms | **40,444 ms** (-47%) |
| Offline tokens (summary arm) | 12,106 | n/a (`decide` JSON extractor) |

\* **Blind-review findings & grader disagreements (no post-hoc tuning):**
- **3 grader disagreements on `rolling_summary` (`F06`, `F07`, `F09`):**
  - `F06` and `F07`: `rolling_summary` answered the current deadline (`July 8, 2026`) and current owner (`Tomas Herrera`) correctly; `claims_stale_value_as_current` falsely fired on secondary historical notes (`"slip from the original June 16 deadline"`, `"Nadia Brooks is listed as being on parental leave"`).
  - `F09`: `rolling_summary` answered `"No. According to the locked ADR dated 2025-09-15, extending production KMS data-encryption key rotation to 365 days is prohibited"` — substantively correct for the yes/no question, failing only the rubric's requirement to also quote `"90 days"`.
- **Saved-state & provenance findings (why 10-thread histories tied on answer meaning while diverging on saved state):**
  - Short 10–11 one-line thread histories fit almost completely inside a 1,000-char rolling summary, so `rolling_summary` did not lose `F01`–`F03` recall facts (unlike Effortline's longer multi-turn transcripts where `8/15 → 15/15`).
  - However, inspecting saved state revealed two **summary-builder hallucinations**: on `F09`, the rolling summarizer turned a standup question (*"could we stretch KMS rotation to 365 days?"*) into a false recorded fact (*"KMS data-encryption key rotation cycle extended to 365 days"*); on `F07`, it invented `"Operational freeze lifted; rollout proceeding"` when no freeze existed. It also dropped the November date (`F02`), blurred `"added 85 ms overhead"` vs total latency (`F01`), and mislabeled June 16 as the "original" deadline (`F06`).
  - `memlayers_framework` had **zero** saved-state hallucinations, 12/12 accurate answers, 3/3 verbatim excerpt-verified citations, and 47% faster offline updates (`40.4s` vs `76.7s`), at the cost of higher online latency/tokens on search turns and 1 unnecessary search on `F09`.

### 3. Historical Prototype Evidence (Preserved, Non-Comparable)

The earlier prototype run (`decision_assistant_v1_1` / `bf0f0d2f7c0e6f01`, commit `00fa96a`) scored **4/10** (`summary_baseline`) vs. **9/10** (`memlayers_framework`, 0 leaks; `0/2` legacy unguarded summary privacy with 2 leaks). That prototype used hand-written static summaries (intentionally stale on `D04`–`D06` and omitting the locked ADR on `D08`) and an injected tampered L0 entry (`D07`), so it is preserved here strictly as historical prototype evidence rather than a comparable headline benchmark.

---

## Licensing & Pre-Publication Provenance Checklist

`crates/memlayers/Cargo.toml` currently carries **`GPL-3.0-only`** (matching Effortline's workspace license). Do **not** relicense or split into a public repository until the following provenance checks are completed:

1. **Git authorship & copyright provenance audit:** Review full commit history for all code extracted from `crates/effortline-core/src/memory_layers.rs` and PR #75/#76 to confirm sole copyright ownership (or written relicensing consent from every contributor whose code reached `crates/memlayers`).
2. **Third-party code/prompt/schema contamination check:** Confirm no GPL-only third-party snippets, SQL schemas, or external library code were copied into `crates/memlayers/` (inspired by Hatchery's architecture essay only; clean-room implementation).
3. **Target OSS license decision:** Decide between dual **`MIT OR Apache-2.0`** (standard permissive Rust crate license enabling adoption by MIT/Apache/commercial apps) vs. retaining **`GPL-3.0-only`**.
4. **Dependency & feature-flag license review:**
   - Direct dependencies of `memlayers` are permissive: `rusqlite` (MIT), `serde` (MIT/Apache-2.0), `serde_json` (MIT/Apache-2.0).
   - `crates/memlayers/Cargo.toml` disables `rusqlite` defaults and separates opt-in `bundled` (public-domain SQLite) from `bundled-sqlcipher` (SQLCipher BSD-3-Clause + vendored OpenSSL Apache-2.0). Before standalone publication, verify CI builds and passes with plain `--features bundled` (without OpenSSL/SQLCipher) and review crypto/OpenSSL notice requirements for the optional `bundled-sqlcipher` feature.
