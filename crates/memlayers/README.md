# `memlayers`

A small, standalone, local-first three-layer memory framework for LLM applications in Rust, extracted from Effortline's memory experiment (PR #76) and inspired by Hatchery's *"The Bitter Lesson for Agent Memory"*.

`memlayers` owns **the mechanics**, not your application's domain judgment:

- **L2 — Original Event Log (`EventLog` & `SqlEventLog`):** Read-only interfaces over your host application's existing append-only store, with stable `EventId`s, monotonic sequence numbers (`seq`), timestamps, and bounded reads. Non-SQLite or separate-handle hosts implement `EventLog`; SQLite hosts implement `SqlEventLog` so `MemoryStore`'s `*_sql` methods read canonical rows through the active `BEGIN IMMEDIATE` transaction (`&*tx`) without copying the log or maintaining a `SnapshotLog`. Your host app keeps ownership of its schema and encryption without duplicating transcripts.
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
    .respect_higher_authority(true)    // e.g. pinned ADRs outrank chat-derived updates
    .block_reopening_closed(true)      // block lower/equal-authority Set from reopening Resolved/Invalidated keys
    .with_regrant_metadata("explicit_regrant") // host-tagged source-backed regrants may reopen
    .with_lexical_grounding(1, 3);     // ground derived values against cited L2 events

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

### 3. L1-Only Quick Start (No `CachePolicy` Needed)

If your application only needs bounded FTS5 search, `Forget`, and revision fencing without materialized L0 views, reuse `MemoryStore` directly with `SqlEventLog` — see the runnable example in [`examples/l1_only_quickstart.rs`](examples/l1_only_quickstart.rs) and smoke tests in [`tests/l1_only_smoke.rs`](tests/l1_only_smoke.rs):

```bash
cargo run -p memlayers --example l1_only_quickstart --offline
cargo test -p memlayers --test l1_only_smoke --offline
```

### 4. Revision-Fenced Rebuilds, Lifecycle Guards & Explicit Staleness

- **Concurrent Forget/Rebuild & append coverage:** Background index/cache rebuilds capture `base_revision` (via `begin_index_rebuild`/`begin_index_rebuild_sql` or `state(&conn)?.view_revision`) before reading L2 and publish via `commit_index_rebuild`/`commit_index_rebuild_sql` or `apply_batch_at_revision`/`rebuild_at_revision` (and their `*_sql` counterparts). If `Clear` or `Forget` advances the stream's revision in between, publication is rejected with `MemoryError::StaleRevision` so forgotten data can never be resurrected. When the host appends concurrently after `begin_index_rebuild*` (without changing `view_revision`), `commit_index_rebuild` indexes strictly `0..prepared.covered_through_seq()`, while `commit_index_rebuild_sql` also catches up concurrently appended eligible events `seq >= prepared.covered_through_seq()` atomically inside `&*tx`.
- **L0 lifecycle safety & model-facing verbs:** `DefaultCachePolicy` rejects `Resolve` and `Invalidate` on missing keys, and supports opt-in `.block_reopening_closed(true)` (with `.with_regrant_metadata(...)` or custom `CachePolicy::authorize_reopen`) so casual notes cannot accidentally reopen closed entries while pinned authority and explicit source-backed regrants remain supported. When exposing L0 updates to small LLMs, use `"upsert"` and `"revoke"` as model-facing schema verbs rather than `"resolve"` (small models often confuse `"resolve"` with *"approved/settled"*).
- **Explicit staleness:** When an L0 refresh fails (`record_refresh_failure`) or lags behind L2 (`projected_through_seq < latest_eligible_seq`), `store.snapshot(&conn, &log)` returns a `ViewSnapshot` with `freshness.is_stale == true`, and `MarkdownViewRenderer` renders an explicit staleness banner (plus `[unverified]` markers for entries failing `verify_source`).

---

## Adapters Included in This Workspace

1. **Effortline Production Adapter ([`crates/effortline-core/src/memory_layers.rs`](../effortline-core/src/memory_layers.rs)):**
   Zero-copy `SqlEventLog` over Effortline's encrypted SQLCipher `conversation_turns` table (`SCHEMA_VERSION = 8`), using `DefaultCachePolicy` with Effortline's 5 structured slots (`background`, `goal`, `schedule`, `fueling`, `health`) plus verbatim pinned `athlete_notes` (`Authority::PINNED`), live `search_chat_history` L1 FTS5, and Clear/Forget suppression across rebuilds and restarts. Effortline keeps `memlayers` inside this workspace and has closed the standalone public repository proposal ([D17](../../docs/decisions/README.md#d17-athlete-memory)).
2. **Project-Decision Assistant Adapter ([`crates/memlayers-decision-fixture/src/lib.rs`](../memlayers-decision-fixture/src/lib.rs)):**
   Standalone second-domain fixture with multi-stream `project_threads` SQLite storage via `SqlEventLog` (zero `SnapshotLog` copies), 4 categories (`decision`, `owner`, `deadline`, `constraint`), custom `DecisionCachePolicy` (locked ADR precedence + deterministic freeze-lift invalidation), and **zero** Effortline dependencies.
3. **Manufacturing Quote Consumer ([`crates/memlayers-quote-consumer/`](../memlayers-quote-consumer/)):**
   Standalone third-domain adoption fixture using `SqlEventLog`, custom `QuoteCachePolicy::authorize_reopen`, both a guarded LLM L0 path and a zero-LLM deterministic Rust typed-event projector (`typed_projector.rs`), compared against a matched `rolling_summary + bounded_search` baseline. See [`crates/memlayers-quote-consumer/README.md`](../memlayers-quote-consumer/README.md) for the full adoption report and per-arm verdicts.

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

# Single-variable optimization ablations & retained optimized_framework verification on F01–F12
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
DECISION_ABLATIONS_REPORT_PATH="target/eval-reports/decision-ablations-v2.json" \
  cargo test -p effortline-desktop \
  evaluate_decision_optimization_ablations \
  -- --ignored --nocapture --exact

EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
DECISION_OPTIMIZED_F01_F12_PATH="target/eval-reports/decision-optimized-final-f01-f12.json" \
  cargo test -p effortline-desktop \
  evaluate_decision_optimized_f01_f12 \
  -- --ignored --nocapture --exact

# Fresh longer-history 3-way holdout (L01–L12, 12–26 threads: rolling_summary vs. pinned vs. optimized)
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
DECISION_LONG_HISTORY_REPORT_PATH="target/eval-reports/decision-long-history-v1.json" \
  cargo test -p effortline-desktop \
  evaluate_decision_long_history_v1_three_way \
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

### 3. Cost Optimization & Value Tradeoff Study (`experiment/memlayers-cost-optimization`)

#### Baseline Token Attribution (`decision_holdout_v2`, `F01`–`F12`, zero KV-cache prefix reuse)
`LlamaSession::native_chat` allocates a fresh `LlamaContext` per model call, so **processed prompt tokens == presented prompt tokens** on every call (0 KV-cache prefix reuse). Across `F01`–`F12`:
- **Biggest online overhead:** Qwen3.5's `<tools>` schema injection cost **404 tokens per `ToolUse::Allowed` call** (`8,484` tokens across 21 `Allowed` calls = **64.6%** of the `+13,136` online token gap vs. `rolling_summary`), including 9 redundant `Allowed` Call-2 passes (`3,636` tokens wasted after Call 1 already returned evidence).
- **Memory & offline cost:** `memlayers` L0 memory was already **3.1× smaller** than `rolling_summary` (`607` vs. `1,884` prompt tokens across 12 cases), and background L0 extraction used **fewer offline tokens** (`10,992` vs. `12,106`, -9.2%) and **46% less offline wall-time** (`40.6s` vs. `75.3s`).

#### Retained Optimizations on `F01`–`F12` (with single-variable ablations)
1. **Keep:** Switch Call 2 to `ToolUse::ReplyOnly` once a search returns ≥ 1 hit (retry still allowed on 0 hits), compact tool response JSON + 220-char excerpts (`compact_tool_response_and_excerpts`), compact L0 renderer + recent-tail source deduplication (`MarkdownViewRenderer::with_compact(true)` / `render_excluding_sources`), and conservative adapter-owned direct-reply gate (`can_answer_directly_from_cache`, omitting `<tools>` ONLY when fresh, verified/pinned L0 suffices).
2. **Reverted:** Compressing Call-1 `SEARCH_PROJECT_HISTORY_TOOLS_JSON` descriptions and `FRAMEWORK_SEARCH_ADDENDUM` saved ~54–70 tokens on Call 1 but caused Qwen3.5-4B to skip search on `L04`, `L05`, and `L10` in the unseen longer-history holdout, so Call-1 keeps the full tool schema.
3. **Result on `F01`–`F12` (`decision_scorer_v3`):**
   - `pinned_framework`: `11/12` overall (`ans=12/12`, `ev=3/3`, `0-srch=1/2`), `19,313` online tok (`p50=3,525 ms`).
   - `optimized_framework` (retained): **`12/12` overall** (`ans=12/12`, `ev=3/3`, `0-srch=2/2`, `priv=12/12`), **`13,639` online tok (-29.4%)**, `p50=2,856 ms`. Direct-reply turns (`F06`, `F07`, `F09`, `F10`) dropped to **`368–398` tokens** (**9–28% cheaper than `rolling_summary`**'s `417–524` tokens).

#### Fresh Unseen Longer-History 3-Way Holdout (`decision_long_history_v1` / `60a8744cc10a5390`, `L01`–`L12`, 12–26 threads)
Frozen with `decision_scorer_v3` before seeing replies (no tuning against `L01`–`L12`):

| Arm | Automated Overall | Blind-Reviewed Answer Meaning | Source Evidence (`L04`–`L07`) | Routine 0-Search (`L01`–`L03`) | Online Tokens (`p50`) | Offline Time (Tokens, 66 calls) |
|---|---:|---:|---:|---:|---:|---:|
| `rolling_summary` | 12/12 | **11/12**\* | n/a | 3/3 | **7,821** (`1,884 ms`) | 298.5 s (`46,802` tok) |
| `pinned_framework` | 11/12 | **12/12** | **4/4** | 2/3 | 23,788 (`4,247 ms`) | **127.2 s** (`39,409` tok) |
| `optimized_framework` (pre-revert Call-1 compression) | 9/12 | 9/12† | 2/4† | **3/3** | 11,442 (`1,947 ms`) | **127.1 s** (`39,409` tok) |

\* Blind review caught a **wrong-year hallucination** in `rolling_summary` on `L08` (*"August 14, 2025"* instead of `2026-08-14`, missed by the automated grader), **two standup-question-turned-fact saved-state hallucinations** (`L01`, `L02`), mid-word 1,200-char summary truncations (`L04`, `L05`, `L07`, `L10`), and lost dates/nuance (`L04`, `L05`, `L07`).
† On `L01`–`L03`, `L08`, and `L09`, the direct-reply gate cut online cost to **`449–528` tokens** (beating `rolling_summary`'s `685–728` on `L01`–`L02` and matching `486`/`522` on `L03`/`L09` with `3/3` zero-search), while the experimental Call-1 tool-schema compression caused `calls=0` misses on `L04`, `L05`, and `L10` (reverted afterward).

#### Honest Value Verdict: When Does `memlayers` Pay Off?
- **Where a rolling summary still wins on value:** Short histories (≤ ~25 single-line updates) where minor date/nuance drift is acceptable and minimizing **online lookup tokens** matters more than offline update time or verbatim provenance.
- **Where `memlayers` clearly pays off:**
  1. Longer/multi-turn transcripts where older specifics genuinely evict from bounded prose summaries (e.g. Effortline's `8/15 → 15/15`),
  2. Domains requiring **verbatim dated provenance and zero saved-state drift** (eliminating prose-summary hallucinations like `L01`, `L02`, `L08`, `F07`, `F09`),
  3. High-write streams where incremental L0 JSON deltas cut **offline update latency by 46–57%** (`127s` vs `298s`) and **offline tokens by 9–16%**,
  4. Routine-heavy workloads using the adapter's direct-reply gate (matching or beating `rolling_summary` online at ~370–530 tokens while keeping L1 search ready for historical, missing, or stale queries).

### 4. Historical Prototype Evidence (Preserved, Non-Comparable)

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
