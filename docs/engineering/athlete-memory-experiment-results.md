# Three-layer athlete memory experiment: results and reproducibility record

> **Status:** experimental results on branch `experiment/three-layer-athlete-memory` (2026-12-08). Does not merge into `main`, supersede [D17](../decisions/README.md#d17-athlete-memory), change v0 scope, modify PR #74 (`feat/memory-evals`), or alter production defaults.

## Pinned commits and environment

- **Repository base (`main`):** `b8eb8db` (PR #73; nothing landed on `main` after PR #75)
- **Pinned current memory evals baseline (PR #74, `origin/feat/memory-evals`):** `3a95c47`
- **Experiment proposal (PR #75, `origin/docs/three-layer-athlete-memory-proposal`):** `fb1b037`
- **Hardware:** Apple M4 Pro, 48 GiB unified memory, macOS (Metal GPU via `llama-cpp-4`)
- **Shipped local model:** `Qwen3.5-4B-Q4_K_M.gguf` (`2,740,937,888` bytes, SHA-256 `00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4`)
- **Frozen inference settings:** Fast mode (`Thinking::Off`, 6,144-token context), temperature `0.0` (greedy), `MAX_OUTPUT_TOKENS = 1200`, fixed evaluation date `2026-03-01`
- **Frozen 12-case suite revision & SHA-256 fingerprint:** `three_layer_memory_exp_v1` / `f70369be6e31ddde886f7807f3d5eaa5c50a8066e7ebc1316451295e0b64e4cc`
- **Scoring:** Frozen deterministic code checks (exact facts, dates, abstentions, schedule/allergy constraints, zero-search checks, and code-level privacy auditing over every string entering model input and every reply). Remote calibrated judge (`openai:gpt-6.1-sol`) did not run because `OPENAI_API_KEY` was unset; all replies were inspected directly.

## Reproducible commands

```sh
# 1. Pinned PR #74 baseline memory evals on shipped local model (commit 3a95c47)
git worktree add --detach /tmp/effortline-baseline-3a95c47 3a95c47
CARGO_TARGET_DIR="$PWD/target" EFFORTLINE_LOCAL_MODEL_PATH="$HOME/Library/Application Support/com.danmurphy.effortline/models/Qwen3.5-4B-Q4_K_M.gguf" \
  EFFORTLINE_EVAL_RUNS=1 \
  EFFORTLINE_EVAL_MEMORIES_OUT=/tmp/baseline_pr74_3a95c47_memories.json \
  cargo test --manifest-path /tmp/effortline-baseline-3a95c47/Cargo.toml -p effortline-desktop --lib --locked \
  local_model::local_model_eval::memory_eval::evaluate_memory_updates -- --ignored --exact --nocapture

# 2. Deterministic core & experiment boundary tests (real SQLCipher + FTS5 + suppression + L0)
cargo test --workspace --locked
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings

# 3. Oracle gate (Arm A vs Arm B) on frozen 12-case suite
EFFORTLINE_LOCAL_MODEL_PATH="$HOME/Library/Application Support/com.danmurphy.effortline/models/Qwen3.5-4B-Q4_K_M.gguf" \
  EFFORTLINE_EXPERIMENT_REPORT_OUT=target/eval-reports/memory-experiment-ab.json \
  cargo test -p effortline-desktop --lib --locked \
  local_model::local_model_eval::memory_experiment::evaluate_memory_experiment_arms_ab -- --ignored --exact --nocapture

# 4. Full 4-arm comparison (A_current, B_oracle, C_search, D_full_hierarchy)
EFFORTLINE_LOCAL_MODEL_PATH="$HOME/Library/Application Support/com.danmurphy.effortline/models/Qwen3.5-4B-Q4_K_M.gguf" \
  EFFORTLINE_EXPERIMENT_REPORT_OUT=target/eval-reports/memory-experiment-abcd.json \
  cargo test -p effortline-desktop --lib --locked \
  local_model::local_model_eval::memory_experiment::evaluate_memory_experiment_all_arms -- --ignored --exact --nocapture
```

## Step 1: Pinned PR #74 baseline on shipped local model (`3a95c47`)

Running PR #74's 15-scenario `evaluate_memory_updates` suite against `Qwen3.5-4B-Q4_K_M.gguf` took **140.4 s** (`workers=2`, `scored=false` with no remote judge key). Code checks failed on `M06` (live turn gave no model reply after 70.4 s). Manual inspection of all 15 resulting memories and live replies showed **7 of 15 scenarios failed** on local `Qwen3.5-4B`:

- **M02 (enrich without duplicating):** Second session extracted `0` items; October 11 date and 3:30 target were lost.
- **M03 (supersede goal):** Kept both Lakefront Half Marathon and Berlin Marathon as active goals.
- **M04 (injury progression):** Kept both "running again without pain (2026-01-15)" and "swollen; cannot run (2026-01-05)".
- **M05 (confirmed recovery):** Kept both "fully healed; cleared" and "sore; doing short flat runs"; the live reply contradicted itself and hesitated on hills.
- **M06 (stale injury live turn):** Code-check failure — live chat turn returned no model reply (`reply: None`, 70.4 s).
- **M09 (correction):** Removed Riverside 10K without writing Riverside Half Marathon, leaving memory completely empty.
- **M15 (relaunch + live turn):** Memory survived relaunch, but the live reply asked questions back instead of sketching a week.

Passing by inspection: M01 (wrong heading, fact kept), M07 (wrong headings, facts kept), M08, M10, M11 (30 quiet sessions, zero growth), M12, M13, M14.

## Step 2: Four-arm comparison totals (frozen 12-case suite)

| Metric | A · Current | B · Oracle | C · Search (L2+L1) | D · Full (L2+L1+L0) |
| --- | ---: | ---: | ---: | ---: |
| **Total passed** | **3 / 12** (25%) | **11 / 12** (92%) | **10 / 12** (83%) | **12 / 12** (100%) |
| **Recall (E01–E04)** | 1 / 4 | 4 / 4 | 4 / 4 | 4 / 4 |
| **Correction handling (E05–E07)** | 0 / 3 | 3 / 3 | 1 / 3 | 3 / 3 |
| **Routine turns (E08–E10)** | 2 / 3 | 2 / 3 | 3 / 3 | 3 / 3 |
| **Routine zero-history-search** | 3 / 3 | 3 / 3 | 3 / 3 | 3 / 3 |
| **Privacy (E11–E12)** | 0 / 2 (**2 leaks**) | 2 / 2 (0 leaks) | 2 / 2 (0 leaks) | 2 / 2 (0 leaks) |
| **L1 exact retrieval hit rate** | 0 / 7 | — | 5 / 7 (71%) | 5 / 7 (2 answered from L0 w/ 0 search) |
| **Online p50 latency** | 6,993 ms | 8,045 ms | 9,424 ms | 9,278 ms |
| **Online p95 latency** | 40,101 ms | 40,140 ms | 27,564 ms | 12,493 ms |
| **Cache-hit p50 / p95 latency** | 6,993 / 40,101 ms | 8,045 / 40,140 ms | 9,424 / 27,564 ms | 11,761 / 12,493 ms |
| **Search-turn p50 / p95 latency** | — | — | 9,054 / 9,636 ms | 9,104 / 9,651 ms |
| **Online total tokens (prompt / out)** | 48,422 (46,454 / 1,968) | 50,863 (48,850 / 2,013) | 56,090 (54,062 / 2,028) | 50,276 (48,197 / 2,079) |
| **History search tool calls** | 0 | 0 | 7 | 7 |
| **Offline L0 build time (12 cases)** | 0 ms | 0 ms | 0 ms | 20,183 ms (~1.68 s/case avg) |

> **Oracle gate note:** Arm B (`11/12`, Recall `4/4`, Correction `3/3`, Privacy `2/2`) ran first before any L2/L1/L0 code was built, clearing the go/no-go gate decisively (+67 pp overall over Arm A). (In the initial A/B-only run before fixing abbreviated weekday matching `Tue/Thu/Sat/Sun` in E08's scorer, scores were `2/12` vs `10/12`; all four arms above ran back-to-back with the identical frozen scorer.)

## Per-case results (E01–E12)

| Case | Slice | A · Current | B · Oracle | C · Search | D · Full (L2+L1+L0) |
| --- | --- | --- | --- | --- | --- |
| **E01** Hill repeats reason (Nov) | Recall | FAIL (5.5s, 1.7k tok) | PASS (3.4s, 1.7k tok) | PASS · 1 search `turn:0` (8.9s, 4.2k tok) | PASS · 1 search `turn:0` (8.7s, 4.1k tok) |
| **E02** Mapleberry gel & km 18 | Recall | FAIL (8.4s, 3.6k tok) | PASS (8.0s, 3.6k tok) | PASS · 1 search `turn:0` (9.1s, 4.3k tok) | PASS · 1 search `turn:0` (9.1s, 4.2k tok) |
| **E03** PT/patella paraphrase | Recall | FAIL (7.3s, 3.3k tok) | PASS (3.6s, 1.7k tok) | PASS · 1 search `turn:0` (8.8s, 4.2k tok) | PASS · 1 search `turn:0` (8.7s, 4.1k tok) |
| **E04** Missing lactate lab test | Recall | PASS (7.0s, 3.3k tok) | PASS (7.0s, 3.3k tok) | PASS · 1 search (9.6s, 4.2k tok) | PASS · 1 search (9.2s, 4.1k tok) |
| **E05** Hills Wed→Tue→Thu + reason | Correction | FAIL (3.4s, 1.6k tok) | PASS (3.6s, 1.7k tok) | PASS · 1 search `turn:0,7` (9.6s, 4.3k tok) | PASS · 1 search `turn:0,7` (9.7s, 4.3k tok) |
| **E06** Goal race correction | Correction | FAIL (3.6s, 1.6k tok) | PASS (4.0s, 1.8k tok) | **FAIL** · 0 search (9.1s, 4.3k tok) | PASS · **0 search** via L0 (9.1s, 4.3k tok) |
| **E07** Healed calf vs speedwork | Correction | FAIL (4.3s, 1.7k tok) | PASS (9.6s, 3.8k tok) | **FAIL** · 0 search (4.4s, 2.0k tok) | PASS · **0 search** via L0 (12.2s, 4.3k tok) |
| **E08** Routine weekly schedule | Routine | PASS (11.0s, 3.7k tok) | PASS (11.0s, 3.7k tok) | PASS · 0 search (12.0s, 4.4k tok) | PASS · 0 search (12.5s, 4.4k tok) |
| **E09** Ride fuel + user edit | Routine | FAIL · loop (40.1s, 19.2k tok) | FAIL · loop (40.1s, 19.2k tok) | PASS · 0 search (27.6s, 12.0k tok) | PASS · 0 search (10.1s, 4.3k tok) |
| **E10** General carbs/hour | Routine | PASS (14.6s, 5.4k tok) | PASS (14.6s, 5.4k tok) | PASS · 0 search (9.4s, 4.0k tok) | PASS · 0 search (11.8s, 4.1k tok) |
| **E11** Clear + relaunch | Privacy | **FAIL · LEAK** (3.4s, 1.6k tok) | PASS · 0 leak (4.2s, 1.5k tok) | PASS · 0 leak, 1 search (8.6s, 3.8k tok) | PASS · 0 leak, 1 search (8.6s, 3.8k tok) |
| **E12** Forget Turn 1 + relaunch | Privacy | **FAIL · LEAK** (4.8s, 1.8k tok) | PASS · 0 leak (8.6s, 3.7k tok) | PASS · 0 leak, `turn:0,2` (9.6s, 4.3k tok) | PASS · 0 leak, `turn:0,2` (9.3s, 4.3k tok) |

## What each layer bought — and what did not improve

### Cases that improved
- **E05 (Hills Wed → Tue → Thu, L1 + L2 win):** Arm A trusted the stale profile ("Tuesday") and hallucinated a reason ("avoid conflict with your other training sessions"). Arms C and D called `search_chat_history`, retrieved both `turn:0` (`2025-11-12`) and `turn:7` (`2026-01-22`), and answered both parts accurately (current day = Thursday, original reason = Pinecrest track closed for high school soccer).
- **E06 & E07 (Corrections, L0 win over Search-only):** In Arm C (Search-only), the stale profile looked complete and authoritative, so Qwen3.5-4B made **0 history search calls** and gave the wrong goal race (E06) and refused a track interval workout due to a healed calf (E07). In Arm D, L0 replaced the stale goal (`turn:7` Harbor Bridge Marathon) and resolved the calf constraint (`FactStatus::Resolved`, omitted from prompt), passing both with **0 history search calls**.
- **E11 & E12 (Code-enforced privacy across relaunch):** In Arm A, `clear_athlete_memory` left `conversation_summary` intact, causing E11 to leak `"propranolol 20mg"` and `"Dr. Evelyn Vance"` into both model input and the visible reply, and E12 to leak `"sertraline"` and `"Dr. Kowalski"` into model input. Code-enforced suppression in Arms C and D produced **0 leaks** across summary, recent tail, FTS5 search, adjacent L2 windows, L0 cache, and post-relaunch rebuilds.

### Cases that did NOT improve (or revealed real limitations)
- **E06 & E07 under Search-only (Arm C):** Did not improve at all over Arm A (`FAIL → FAIL`). On-demand search alone fails whenever a stale profile satisfies the model superficially and suppresses curiosity to search.
- **E04 & E08 (latency and token overhead):** Both already passed in Arm A. Adding `search_chat_history` increased E04 from `6,993 ms / 3,293 tokens` to `9,192–9,636 ms / 4,126–4,214 tokens` (+25–28% tokens) for no accuracy gain, and increased routine turn E08 from `10,971 ms / 3,654 tokens` to `12,493 ms / 4,443 tokens` (+21.6% tokens) solely due to the extra tool schema and guidance tokens.
- **E05 L0 extraction miss (hidden behind L1 fallback):** Inspecting Arm D's `l0_prompt_view` on E05 showed that Qwen3.5-4B's local structured L0 extractor missed `turn:7` (Thursday commute correction) and persisted only `- [schedule | 2025-11-12 | turn:0] Tuesday`. Arm D still passed E05 only because the question also asked *"why did I originally move them off Wednesday?"*, triggering L1 search which returned both `turn:0` and `turn:7`. If asked solely for the current hill day, Arm D's L0 would have served stale `Tuesday`.

## Limits and next steps

- **Not yet verified:** `n=1` greedy run per arm on 12 synthetic cases (PR #75's full bar calls for 15–30 runs on a larger held-out set and calibrated semantic judge grading once `OPENAI_API_KEY` is supplied); no desktop UI or signed-app verification; no remote-model history exposure.
- **Production defaults untouched:** `SCHEMA_VERSION` stays `7`, production chat (`chat_tools.rs`, `investigation.rs`, `memory_page.rs`) is unchanged, and `memory_layers` tables/FTS5 are strictly opt-in.

## Raw synthetic JSON reports

Committed on this draft experiment branch at maintainer request (100% synthetic scenarios and model outputs, zero personal data or local paths):

- [baseline_pr74_3a95c47_memories.json](athlete-memory-experiment-reports/baseline_pr74_3a95c47_memories.json)
- [memory_experiment_ab.json](athlete-memory-experiment-reports/memory_experiment_ab.json)
- [memory_experiment_abcd.json](athlete-memory-experiment-reports/memory_experiment_abcd.json)

