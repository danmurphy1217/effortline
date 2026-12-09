# `memlayers-quote-consumer` — Generalizability & Adoption Evaluation

Standalone Rust consumer testing whether [`memlayers`](../memlayers) earns its keep as a generalizable memory framework on a third, unrelated domain (**synthetic manufacturing quote histories**: `DrawingRevision`, `Approval`, `OneOffException`, `ValidityNotice`, and free-text `GeneralNote`) against what a team would actually ship: **`rolling_summary + equivalent bounded FTS5 search`**.

- Imports `memlayers` **only** through its public Rust interface (`SqlEventLog`, `MemoryStore`, `CachePolicy`, `MarkdownViewRenderer`), with zero Effortline imports and zero `memlayers-decision-fixture` imports.
- Uses **one** canonical SQLite transaction-backed `SqlEventLog` (zero `SnapshotLog` full-log copies).
- Compares **two** `memlayers` L0 update architectures against the same matched `rolling_summary + bounded_search` baseline:
  1. **`memlayers_llm_guarded`** — local 4B LLM L0 extractor (`"upsert"`/`"revoke"` verbs) guarded by in-batch `seq` verification, exact source-event `day` derivation, event-kind checks, date grounding, lexical overlap, and `QuoteCachePolicy::authorize_reopen`.
  2. **`memlayers_typed_projector`** — pure Rust deterministic projector ([`src/typed_projector.rs`](src/typed_projector.rs)) reading stored typed `payload_json` in sequence order with **0 offline LLM calls** (free-text `GeneralNote` stays in L1 search + recent tail).
- Production defaults (`SCHEMA_VERSION = 7`), PR #77 (`2e891cd`), PR #78 (`905dc51`), parent adoption commit (`a4dd9f5`), and `crates/memlayers/Cargo.toml` (`GPL-3.0-only`) remain untouched.

---

## Final Verdicts (Holdout v3 — `quote_adoption_holdout_v3`, `fp=f59690ac90b16aa3`, `V3_01`–`V3_12`)

Pinned on branch `experiment/memlayers-dx-and-lifecycle`:
- **Step 1 checkpoint (SQLite DX + L1-only quickstart):** `65b8f4b`
- **Step 2 frozen candidate (L0 lifecycle guards + guarded LLM + typed projector):** `2468412`
- **Frozen isolated Holdout v3 fixture (`quote_holdout_v3.rs`):** `2aa0ab0` (`fp=f59690ac90b16aa3`, authored independently after `2468412` was frozen)
- **Model & settings:** `Qwen3.5-4B-Q4_K_M.gguf` (`SHA-256: 00fe7986ff5f6b46...`, `Thinking::Off`, `temperature = 0.0`, `max_output_tokens = 1200`, Apple M4 Pro Metal)
- **Grader:** `quote_scorer_v1_1` (all 36 runs blind-reviewed against source events; privacy audited across 6 channels including post-reopen persisted SQLite rows)

### Per-Arm Verdicts under the Original Frozen Thresholds

| Arm | Verdict (Frozen Bar) | Why |
|---|---|---|
| **`memlayers_llm_guarded`** | **REJECT** | Passed all 3 hard gates and all 3 cost budgets (`-17.4%` online tok, `-62.9%` offline wall time, `-13.9%` total tok), but **failed all 4 justification bars (A–D)**: tied `12/12` blind-reviewed answers (`11/12` auto) and `7/7` citations, produced **2** blind-reviewed saved-state fabrications on unseen `v3` (`V3_02` mislabeled `Rev D submitted` as `Rev C draft_pending_review` and left it active after approval; `V3_08` fabricated `drawing/pending_draft_packaging` from a Packaging note) vs **1** baseline error (`V3_08`), and required more app LOC (`850` vs `732` total). |
| **`memlayers_typed_projector`** | **REJECT** (under strict frozen bar) | Passed all 3 hard gates, **crushed every cost budget** (`-20.4%` online tok, **`0` offline LLM calls / `0` tok / `2 ms` vs `42` calls / `37,384` tok / `481.4s`**, **`-61.6%` total tokens**), and delivered **`0` blind-reviewed saved-state errors (`12/12` spotless)** and **`44/44` required-fact coverage**. Still **REJECT** under the strict pre-frozen bar because on this 12–16-event quote workload, `rolling_summary + bounded_search` tied `12/12` answers and `7/7` citations and only made **1** clear blind-reviewed saved-state error (`V3_08`, ceiling-capping the error reduction at `-1` vs the frozen `≥ 3` bar), while taking fewer LOC (`732` vs `895` total). |

> **Practical engineering takeaway (separate from the strict bar):** Whenever a host already has typed events, **`memlayers_typed_projector` strictly dominates `memlayers_llm_guarded`** (`0` vs `2` saved-state errors, `12/12` vs `11/12` auto, `0` vs `33,397` offline tokens, `2 ms` vs `178.4s` offline wall time) and eliminates ~8 minutes of local-GPU offline summarization (`-61.6%` total tokens) over `rolling_summary + bounded_search`. It earns its keep when offline compute/latency, zero-hallucination deterministic L0 state, or longer histories where prose summaries overflow (like Effortline `8/15 → 15/15`) are primary requirements — just not on quality/error-delta alone on a 12–16-event quote history where a bounded-search rolling summary already reaches `12/12` answers and `11/12` clean state.

---

## Gate-by-Gate Scorecard (`quote_adoption_holdout_v3`, `V3_01`–`V3_12`)

| Gate / Criterion | Frozen Bar | `rolling_summary + bounded_search` | `memlayers_llm_guarded` | `memlayers_typed_projector` |
|---|---|---|---|---|
| **Hard Gate 1:** Effortline `v3` & safeguards parity | `15/15` (`68,237` tok) & `4/4` | — | **PASS** (`15/15`, `68,237` tok; `4/4`) | **PASS** (`15/15`, `68,237` tok; `4/4`) |
| **Hard Gate 2:** Core portability & isolation | 0 Effortline/domain policy in `memlayers` | — | **PASS** (`dependency_isolation` green) | **PASS** (`dependency_isolation` green) |
| **Hard Gate 3:** Forget, rebuild, reopen & privacy | 2-stream `Barrier`, reopen, `0` leaks | `12/12` priv (`0` leaks incl. reopened rows) | **PASS** (`12/12` priv, `0` leaks) | **PASS** (`12/12` priv, `0` leaks) |
| **Cost (Routine `V3_01`–`V3_03`)** | ≤ `1.25×` med tok, ≤ `+500 ms` `p50` | `1,632t`, `8,028 ms`, `2/3` 0-srch | **PASS** `1,121t` (`0.69×`), `5,918 ms` (`-2,110 ms`), `3/3` 0-srch | **PASS** `1,121t` (`0.69×`), `6,147 ms` (`-1,881 ms`), `3/3` 0-srch |
| **Cost (Lookup `V3_04`–`V3_12`)** | ≤ `1.25×` med tok, ≤ `+1,500 ms` `p95` | `3,018t`, `p50 13,557 ms`, `p95 19,367 ms` | **PASS** `2,367t` (`0.78×`), `p50 12,211 ms`, `p95 13,540 ms` (`-5,827 ms`) | **PASS** `2,405t` (`0.80×`), `p50 10,945 ms`, `p95 17,079 ms` (`-2,288 ms`) |
| **Cost (Online total)** | — | `34,836t` (`p50 9,240 ms`, `p95 19,367 ms`) | `28,763t` (`-17.4%`, `p50 8,078 ms`) | `27,720t` (`-20.4%`, `p50 6,753 ms`) |
| **Cost (Offline updates)** | ≤ `1.20×` tok & wall time | `42c`, `37,384t`, `481.4s` | **PASS** `42c`, `33,397t` (`0.89×`), `178.4s` (`0.37×`) | **PASS** **`0c`, `0t` (`0.00×`), `2 ms` (`0.00×`)** |
| **Total tokens (Online + Offline)** | ≤ baseline for Bar C | `72,220t` | `62,160t` (`-13.9%`) | **`27,720t` (`-61.6%`)** |
| **Required-fact coverage** | Visibility (omissions) | `44/44` | `44/44` | `44/44` |
| **Justification A:** Blind answer gain | `≥ +2/12` | `12/12` (auto `12/12`) | **FAIL** `12/12` (auto `11/12`, `V3_10` FN) (`+0`) | **FAIL** `12/12` (auto `12/12`) (`+0`) |
| **Justification B:** Source-support gain | `≥ +2` | `7/7` | **FAIL** `7/7` (`+0`) | **FAIL** `7/7` (`+0`) |
| **Justification C:** Saved-state error delta | `≥ 3` fewer errors & ≤ total tok | `1` blind error (`V3_08` PO-8312 misattribution; auto `1` was `$132/unit)` FP) | **FAIL** `2` blind errors (`V3_02`, `V3_08`) (`+1` worse) | **FAIL** **`0` blind errors (`12/12` spotless)** (`-1` vs bar `≥ 3`) |
| **Justification D:** Integration / extension | Strictly simpler | `732` total / `670` code LOC | **FAIL** `850` total / `759` code LOC | **FAIL** `895` total / `770` code LOC |

---

## Step 1 & Step 2 Measurements

### Step 1 — SQLite Integration (`SqlEventLog`, commit `65b8f4b`)
Counting method: `(total lines, non-blank non-// non-/*..*/ Rust code lines)`. Both `SnapshotLog` implementations and full-log copies were deleted (`0` occurrences).
- `crates/memlayers-quote-consumer/src/memlayers_store.rs`: `548 → 516` total (`-32`), `479 → 455` code (`-24`).
- `crates/memlayers-decision-fixture/src/lib.rs`: `942 → 912` total (`-30`), `788 → 765` code (`-23`).
- Runnable L1-only quickstart & smoke test (no `CachePolicy`): `crates/memlayers/examples/l1_only_quickstart.rs` and `crates/memlayers/tests/l1_only_smoke.rs`.

### Step 2 — Store + Updater LOC & Extension Effort (`2468412`)
Using the same `(total, code)` counting method (excluding tests, including prompts and schemas):
- **Shared quote domain & L2 SQLite schema** ([`src/events.rs`](src/events.rs)): `(320, 282)`.
- **`rolling_summary + bounded_search`**: store [`src/rolling_summary_store.rs`](src/rolling_summary_store.rs) `(635, 576)` + offline updater `(87, 84)` + prompt `(10, 10)` = **`(732, 670)`**.
- **`memlayers_llm_guarded`**: shared `memlayers` quote store `(588, 518)` + LLM provenance/date guard helper `(156, 138)` + updater/DTO `(92, 89)` + prompt/JSON schema `(14, 14)` = **`(850, 759)`** (shared `(588, 518)` + arm-specific `(262, 241)`).
- **`memlayers_typed_projector`**: shared `memlayers` quote store `(588, 518)` + [`src/typed_projector.rs`](src/typed_projector.rs) `(307, 252)` + `0` prompts/schemas = **`(895, 770)`** (shared `(588, 518)` + arm-specific `(307, 252)`).
- **Adding 1 new event type + correction rule (`QuoteEventKind::ValidityNotice`):**
  - Shared (`events.rs`): `(18, 18)`.
  - `rolling_summary + bounded_search`: `(1, 1)` (1 prompt bullet; non-deterministic).
  - `memlayers_llm_guarded`: `(18, 17)` (`QuoteCachePolicy` invalidation+regrant `(17, 16)` + 1 prompt bullet).
  - `memlayers_typed_projector`: `(58, 57)` (`QuoteCachePolicy` `(17, 16)` + `typed_projector.rs` arm `(41, 41)`; 0 prompt lines; deterministic).
- **`R05`/`R09` Regression Check (`quote-r05-r09-regression-2.json`, local 4B model):** Both `memlayers_llm_guarded` and `memlayers_typed_projector` passed `2/2` with spotless saved state (`R05` revoked CAM waiver stays invalidated; `R09` retains exact `2026-02-06 qt:11` approval despite `qt:13` FAIR note; typed projector `0` offline tokens / `1 ms`).

---

## Runnable Verification & Evaluation Commands

```bash
# 1. Deterministic workspace checks (format, clippy, dependency isolation, L1-only smoke, two-stream Barrier Forget/rebuild, lifecycle & Forget-of-revocation tests, v3 grader controls)
cargo fmt --all --check
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo test --workspace --offline
cargo run -p memlayers --example l1_only_quickstart --offline

# 2. Effortline parity gates (4/4 safeguards + 15/15 v3)
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
  cargo test -p effortline-desktop --lib local_model::local_model_eval::memory_experiment::evaluate_memory_experiment_precedence_and_staleness_safeguards -- --ignored --exact --nocapture

EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
MEMORY_EXPERIMENT_REPORT_PATH="target/eval-reports/memory-experiment-v3-step3-parity.json" \
  cargo test -p effortline-desktop --lib local_model::local_model_eval::memory_experiment::evaluate_memory_experiment_v3_old_vs_new -- --ignored --exact --nocapture

# 3. Step 2 R05/R09 regression check
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
QUOTE_R05_R09_REPORT_PATH="target/eval-reports/quote-r05-r09-regression-2.json" \
  cargo test -p effortline-desktop --lib local_model::local_model_eval::quote_adoption_eval::evaluate_quote_r05_r09_regression -- --ignored --exact --nocapture

# 4. Frozen unseen Holdout v3 paired evaluation (rolling_summary_plus_search vs memlayers_llm_guarded vs memlayers_typed_projector)
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
QUOTE_HOLDOUT_V3_REPORT_PATH="target/eval-reports/quote-adoption-holdout-v3.json" \
  cargo test -p effortline-desktop --lib local_model::local_model_eval::quote_holdout_v3::evaluate_quote_adoption_holdout_v3_paired -- --ignored --exact --nocapture
```

---

## Historical Runs (Preserved from `a4dd9f5`)

- **Reference regression at `#78` (`905dc51`, `decision_long_history_v1`, `60a8744cc10a5390`):** `optimized_framework` `12/12` (`4/4` ev, `3/3` 0-srch, `12/12` priv), `14,975` online tok, `131.0s` offline.
- **Holdout v1 (`quote_adoption_holdout_v1`, `4420b6093e2e4e87`, `Q01`–`Q12`):** `rolling_summary_plus_search` `11/12` blind (`6` saved-state errors) vs `memlayers_plus_search` `10/12` (exposed `"resolve"` verb bug on 4B model).
- **Holdout v2 (`quote_adoption_holdout_v2`, `a45cc3b982b6a3e7`, `R01`–`R12`):** `rolling_summary_plus_search` `12/12` blind, `6/6` citations, `4` saved-state errors, `32,685` online tok, `257.8s` offline vs `memlayers_plus_search` `12/12` blind, `6/6` citations, `2` saved-state errors (`R05`, `R09`), `25,487` online tok, `94.2s` offline.
