# `memlayers-quote-consumer` — Generalizability & Adoption Evaluation

Standalone Rust consumer testing whether [`memlayers`](../memlayers) earns its keep as a generalizable memory framework on a third, unrelated domain (**synthetic manufacturing quote histories**: drawing revisions, approvals, one-off exceptions, and validity/revocation notices) against what a team would actually ship: **`rolling_summary + equivalent bounded FTS5 search`**.

- Imports `memlayers` **only** through its public Rust interface (`crates/memlayers` has **0 lines modified** from commit `905dc51`).
- Zero Effortline imports and zero `memlayers-decision-fixture` imports (no wording-based search gate, no stop-after-any-hit rule).
- Production defaults (`SCHEMA_VERSION = 7`), PR #77 (`2e891cd`), PR #78 (`905dc51`), and `crates/memlayers/Cargo.toml` (`GPL-3.0-only`) remain untouched.

---

## Verdict: **REJECT `memlayers` (full L0+L1+L2) for this 10–20-event quote-history workload under pre-frozen thresholds**

Even after fixing an adapter-level 4B schema-verb bug (`"resolve"` → `"upsert"` / `"revoke"`) on dev cases and beating `rolling_summary + bounded_search` on every cost/latency metric on a genuinely fresh unseen holdout (`quote_adoption_holdout_v2`, `R01`–`R12`), `memlayers` **did not clear any pre-frozen justification bar** over `rolling_summary + bounded_search`:

| Pre-Frozen Adoption Gate / Criterion | Bar | Observed (`R01`–`R12`, `a45cc3b982b6a3e7`) | Result |
|---|---|---|---|
| **Hard Gate 1:** Effortline parity (`v3` / safeguards) | `15/15` & `4/4` | `15/15` (`68,237` tok) & `4/4` at `905dc51`; 0 lines changed in `crates/memlayers/` | **PASS** |
| **Hard Gate 2:** Portability & isolation | 0 Effortline/domain policy in core | Automated dependency-isolation tests pass | **PASS** |
| **Hard Gate 3:** Deterministic Forget & stream isolation | 2-stream `Barrier` test + reopen + 0 leaks | `MemoryError::StaleRevision`, 0 resurrections, sibling unchanged, 0/6-channel leaks | **PASS** |
| **Cost Budget (Routine `R01`–`R03`)** | ≤ `1.25×` median tok, ≤ `+500 ms` `p50` | `1,135` vs `1,414` (`0.80×`), `3,906` vs `4,344 ms` (`-438 ms`) | **PASS (cheaper & faster)** |
| **Cost Budget (Lookup `R04`–`R12`)** | ≤ `1.25×` median tok, ≤ `+1,500 ms` `p95` | `2,235` vs `2,891` (`0.77×`), `8,097` vs `8,931 ms` (`-834 ms`) | **PASS (cheaper & faster)** |
| **Cost Budget (Offline updates, 46 chunks)** | ≤ `1.20×` tok & wall-time | `34,263` vs `38,075` (`0.90×`), `94.2s` vs `257.8s` (`0.37×`, **2.7× faster**) | **PASS (cheaper & faster)** |
| **Justification A:** Blind-reviewed answer gain | `≥ +2/12` | `12/12` vs `12/12` (`+0/12`) | **FAIL** |
| **Justification B:** Verified source-support gain | `≥ +2` cases | `6/6` vs `6/6` (`+0`) | **FAIL** |
| **Justification C:** Saved-state error reduction | `≥ 3` fewer errors & ≤ total tok | `2` vs `4` errors (`-2` errors; total tok `59,750` vs `70,760`) | **FAIL (short by 1)** |
| **Justification D:** Integration / extension advantage | Strictly simpler to integrate & extend | Wash-to-worse (`~637` vs `~656` app LOC, `SnapshotLog` friction, 4B extractor prompt/verb fragility) | **FAIL** |

### Why this matters
- **Bounded search + Forget/stream isolation** (not LLM-extracted L0) provided the essential reliability gain over `summary_only` (preventing `summary_only`'s fabricated `qt:15` citations on `Q08`/`R08`).
- Once `rolling_summary` receives the **exact same bounded FTS5 search tool**, it matched `memlayers` at **`12/12` answer meaning** and **`6/6` source support** on `R01`–`R12` with zero schema/extractor verb debugging.
- `memlayers` DID deliver real **cost/speed wins** (`-22.0%` online tokens, `-63.5%` offline wall-time, `-15.6%` total tokens), so if a team faces **high-write offline latency bottlenecks** or **long multi-turn transcripts where rolling prose summaries overflow** (like Effortline `8/15 → 15/15`), L0 earns its keep; for this 10–20-event quote workload under our pre-frozen bar, **`rolling_summary + bounded_search` wins on simplicity and matches on quality**.

---

## Pinned Versions & Runnable Commands

- **Parent stack:** PR #77 (`2e891cd`), PR #78 (`905dc51`, retained config with Call-1 tool-schema compression off)
- **Model:** `Qwen3.5-4B-Q4_K_M.gguf` (`SHA-256: 00fe7986ff5f6b46...`, `Thinking::Off`, `temperature = 0.0`, `max_output_tokens = 1200`, Apple M4 Pro Metal)
- **Grader:** `quote_scorer_v1_1` (calibrated positive/negative unit controls for wrong-year dates, half-answers, unapproved drafts, fabricated citations, unsupported saved facts, and 6-channel privacy leaks)

```bash
# 1. Standalone quote consumer tests (dependency isolation, search equivalence, two-stream Barrier Forget/rebuild)
cargo test -p memlayers-quote-consumer --offline
cargo clippy -p memlayers-quote-consumer --all-targets --offline -- -D warnings

# 2. Grader & saved-state auditor calibration controls (no model required)
cargo test -p effortline-desktop validate_quote_adoption_scorer_and_saved_state_auditor --offline

# 3. Reference regression at #78 retained config (L01-L12)
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
DECISION_LONG_HISTORY_REPORT_PATH="target/eval-reports/decision-long-history-v1-ref-905dc51.json" \
  cargo test -p effortline-desktop evaluate_decision_long_history_v1_three_way -- --ignored --nocapture --exact

# 4. Development suite (QDEV01-QDEV04, including compound 2-evidence QDEV01)
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
QUOTE_DEV_REPORT_PATH="target/eval-reports/quote-dev-v1-upsert-fix.json" \
  cargo test -p effortline-desktop evaluate_quote_dev_v1_paired -- --ignored --nocapture --exact

# 5. Holdout v1 (Q01-Q12, preserved pre-fix Run 1) & Fresh Unseen Holdout v2 (R01-R12, adoption read)
EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
QUOTE_HOLDOUT_REPORT_PATH="target/eval-reports/quote-adoption-holdout-v1.json" \
  cargo test -p effortline-desktop evaluate_quote_adoption_holdout_v1_paired -- --ignored --nocapture --exact

EFFORTLINE_LOCAL_MODEL_PATH="/path/to/Qwen3.5-4B-Q4_K_M.gguf" \
QUOTE_HOLDOUT_V2_REPORT_PATH="target/eval-reports/quote-adoption-holdout-v2.json" \
  cargo test -p effortline-desktop evaluate_quote_adoption_holdout_v2_paired -- --ignored --nocapture --exact
```

---

## Recorded Results Summary

### 1. Reference Regression at `905dc51` (`decision_long_history_v1` / `60a8744cc10a5390`, `decision_scorer_v3`)
- `rolling_summary`: `12/12` automated (`11/12` blind-reviewed, `L08` wrong year), `7,821` online tok (`p50 1,914 ms`), `309.6s` offline (`46,802` tok).
- `pinned_framework`: `11/12` automated (`12/12` blind-reviewed, `4/4` ev, `2/3` 0-srch), `23,788` online tok (`p50 4,285 ms`), `131.2s` offline (`39,409` tok).
- `optimized_framework` (`905dc51`, Call-1 compression off): **`12/12`** (`12/12` ans, `4/4` ev, `3/3` 0-srch, `12/12` priv), `14,975` online tok (`p50 2,179 ms`, `p95 4,919 ms`), `131.0s` offline (`39,409` tok). Zero regressions.

### 2. Holdout v1 (`quote_adoption_holdout_v1` / `4420b6093e2e4e87`, `Q01`–`Q12`, Run 1 — Preserved)
- `rolling_summary_plus_search`: `12/12` automated, **`11/12` blind-reviewed** (missed future-year hallucination `2026-12-04` vs `2025-12-04` on `Q12`), `6` saved-state errors (`Q01`, `Q02`, `Q05`, `Q06`, `Q11`, `Q12`), `29,884` online tok, `279.7s` offline (`39,447` tok).
- `memlayers_plus_search`: **`10/12` automated & blind-reviewed** (missed `Q04` and `Q06`), `27,035` online tok, `105.7s` offline (`32,958` tok).
- **Root-cause diagnosis (verified on dev suite):** Qwen3.5-4B misread schema action `"resolve"` as *"settled/approved"* on brand-new `[APPROVAL]` events, storing them as `EntryStatus::Resolved` (hidden from L0 prompt view) on 6/12 cases. Fixed on dev (`QDEV01`–`QDEV04` → `4/4`, all active entries preserved) by renaming schema verbs to `"upsert"` / `"revoke"` and guarding `QuoteCachePolicy::admit`.

### 3. Fresh Unseen Holdout v2 (`quote_adoption_holdout_v2` / `a45cc3b982b6a3e7`, `R01`–`R12`, Adoption Read)
- `summary_only` (reference): `11/12` automated (`12/12` blind meaning, fabricated bogus citation `qt:15` on `R08`), `11,206` online tok (`p50 3,711 ms`), `257.8s` offline (`38,075` tok).
- `rolling_summary_plus_search`: **`12/12`** blind-reviewed answer meaning, **`6/6`** source support, `4` blind-reviewed saved-state errors (`R01`, `R06` hallucinated confirmation, `R07` Lot 1/2 conflation, `R09` hallucinated `"active exception"`), `2/3` routine zero-search, `32,685` online tok (`routine med 1,414t / p50 4,344ms`, `lookup med 2,891t / p50 6,293ms / p95 8,931ms`), `257.8s` offline (`38,075` tok).
- `memlayers_plus_search`: **`12/12`** blind-reviewed answer meaning, **`6/6`** source support, `2` blind-reviewed saved-state errors (`R05` extractor re-activated revoked waiver from buyer inquiry `qt:13`; `R09` wrong `effective_at` `qt:13`), `3/3` routine zero-search, **`25,487` online tok (-22.0%)** (`routine med 1,135t / p50 3,906ms`, `lookup med 2,235t / p50 5,296ms / p95 8,097ms`), **`94.2s` offline (-63.5%) (`34,263` tok, -10.0%)**.

### 4. Integration & Extension Effort Comparison
- **Store + offline updater LOC:**
  - `memlayers_plus_search`: `522` LOC ([memlayers_store.rs](src/memlayers_store.rs), including `EventLog` + `SnapshotLog` borrow-checker workaround + `QuoteCachePolicy`) + `~115` LOC extractor DTO/schema/prompt = **`~637` app LOC** (reusing `2,777` LOC in `crates/memlayers`).
  - `rolling_summary_plus_search`: `591` LOC ([rolling_summary_store.rs](src/rolling_summary_store.rs), implementing its own stream-scoped FTS5 search, sanitizer, excerpt hydrator, Forget suppression, and revision fencing) + `~65` LOC plain-text summarizer = **`~656` app LOC** with zero external memory crate dependency.
- **Adding one new event type + correction rule (`QuoteEventKind::ValidityNotice`):**
  - Shared [events.rs](src/events.rs): `+18` LOC.
  - `rolling_summary_plus_search`: `0` storage LOC + 1 prompt bullet (non-deterministic LLM compliance).
  - `memlayers_plus_search`: `+25` LOC in `QuoteCachePolicy::evaluate_invalidation` + 1 prompt bullet (deterministic invalidation at `qt:7`, though still vulnerable to the 4B extractor re-inserting the key on a later inquiry as seen in `R05`).
