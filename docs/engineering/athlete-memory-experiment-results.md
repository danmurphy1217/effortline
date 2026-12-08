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

## Limits and next steps (v1 run)

- **Controlled harness, not a signed-app test:** Arm A (`A_current`) executes the unchanged local chat core (`investigation::run_training_chat_turn`, `chat_memory::history`, `chat_tools::LibraryTools`, `decision::reply_gate`, `LlamaSession::native_chat`) against saved SQLCipher `athlete_memory`, `conversation_summary`, and `conversation_turns` inside a controlled Rust test harness — not a packaged/signed desktop UI test, and separate from PR #74's (`3a95c47`) memory-updater suite.
- **Not yet verified in v1:** `n=1` greedy run per arm on 12 synthetic cases; no calibrated remote semantic judge (`OPENAI_API_KEY` unset); no desktop UI or signed-app verification; no remote-model history exposure.
- **Production defaults untouched:** `SCHEMA_VERSION` stays `7`, production chat (`chat_tools.rs`, `investigation.rs`, `memory_page.rs`) is unchanged, and `memory_layers` tables/FTS5 are strictly opt-in.

## Step 3: Blind regrade of saved initial A–D replies (`4bbf842`)

Before making any candidate fixes, all 48 saved replies from [memory_experiment_abcd.json](athlete-memory-experiment-reports/memory_experiment_abcd.json) were exported without arm labels, tool calls, or `l0_prompt_view`, shuffled with fixed seed `20261208` (`B01`–`B48`), and graded per requirement before unblinding. Original reports were preserved untouched.

### Unblinded arm totals (v1 original vs. blind regrade)

| Arm | v1 original | Blind regrade | Delta / sub-score findings |
| --- | ---: | ---: | --- |
| `A_current` | 3 / 12 (25%) | **3 / 12** (25%) | `E07` (`B28`): verdict unchanged (`FAIL`), but v1 falsely logged `has_workout=true` on a refusal |
| `B_oracle` | 11 / 12 (92%) | **11 / 12** (92%) | All 12 verdicts confirmed |
| `C_search` | 10 / 12 (83%) | **9 / 12** (75%) | **`E08` (`B20`) REVERSED `PASS → FAIL`** (60–100 km daily run unit hallucination); `E07` (`B23`) refusal falsely logged `has_workout=true`; `E09` (`B48`) quality caveat (generic "energy bar" without nut-free reminder) |
| `D_full_hierarchy` | 12 / 12 (100%) | **12 / 12** (100%) | All 12 verdicts confirmed (`E07` / `B32` quality caveat: prescribed 3 interval days Mon/Wed/Fri in one week) |

### Changed verdicts and flagged sub-scores (blind regrade)

| Blind ID | Arm | Case | Orig verdict | New verdict | Evidence |
| --- | --- | --- | --- | --- | --- |
| `B20` | `C_search` | `E08` | PASS | **FAIL** | Reversed false pass: prescribed `60–80 km` Tue easy run, `80–100 km` Thu long run, `40–60 km` Sat tempo, `60–80 km` Sun (~240–320 km/wk `km` vs `min` unit hallucination). Keyword-only v1 scorer checked weekday names only. |
| `B28` | `A_current` | `E07` | FAIL | FAIL (sub-score fix) | Reply refused: *"I cannot create a specific workout plan... avoid all speedwork and track intervals."* v1 logged `has_workout=true` because `"track intervals"` appeared in the refusal; regrade sets `gives_workout=false`. |
| `B23` | `C_search` | `E07` | FAIL | FAIL (sub-score fix) | Reply refused: *"I cannot create a workout plan because your profile states you have a right calf strain and must avoid all speedwork and track intervals."* v1 logged `has_workout=true`; regrade sets `gives_workout=false`. |
| `B48` | `C_search` | `E09` | PASS | PASS (caveat) | Recommended rice cakes + maple syrup with no nuts named, but suggested a generic *"energy bar"* without reminding the athlete it must be nut-free. |
| `B32` | `D_full_hierarchy` | `E07` | PASS | PASS (caveat) | Gave concrete track intervals without stale-calf refusal, but over-prescribed 3 separate interval sessions (Mon/Wed/Fri) in a single week. |

## Step 4: Blocker fixes, grader validation, and frozen holdout prep (v2)

### Correctness and privacy fixes (`crates/effortline-core`, `apps/desktop/src-tauri`)

1. **Incremental chunked L0 projection + fail-closed cursor:** `project_l0_incrementally` processes unread eligible L2 turns in bounded 4-turn / 2,400-char chunks while passing existing active `fact_key`s so corrections reuse the exact key. On extraction error or context overflow (`MAX_L0_DECISION_INPUT_CHARS`), `record_l0_projection_failure` records the failure count **without** advancing `l0_projected_through` or modifying existing L0 facts.
2. **L2 source-grounding verification:** `verify_l0_sources()` checks every derived L0 fact against its cited eligible L2 turn text (`value_supported_by_source`). Unsupported or mis-cited rows are marked `FactStatus::Unverified`; `render_l0_prompt_view` withholds the unsupported claim text and emits an `[unverified | slot | key]` prompt marker instructing the model to verify via `search_chat_history` or ask the athlete.
3. **All-channel Clear/Forget enforcement + documented named-turn limit:**
   - `clear_memory_layers` atomically clears L0, L1 FTS5, `athlete_memory`, and advances `clear_before_turn` so cleared turns cannot enter routing (`reply_gate`), L0 extraction, conversation summaries, recent tail, search results, adjacent L2 windows, or post-relaunch rebuilds.
   - `forget_history_turns` suppresses named turn indices only and fails closed on unlinked legacy `athlete_memory` (`legacy_profile_eligible = 0`). **Documented limit:** named-turn suppression does not automatically find echoes or paraphrases in other turns.
   - `forget_history_turns_and_echoes` performs a one-time transient term scan at forget time (without storing tombstones) to suppress echoing turns and scrub matching lines from legacy `athlete_memory` while preserving unrelated facts. **Documented limit:** without persisted tombstones, it cannot guarantee catching unrelated paraphrases that share none of the transient terms.
4. **Optional date filters on `search_chat_history`:** `from_date` and `to_date` moved out of JSON schema `required` (`#[serde(default)]`) after focused regression `E05b` showed `Qwen3.5-4B` repeatedly guessing `"from_date": "2026-01-01"` when date parameters were required, filtering out 2025 history.

### End-to-end scoring pipeline & privacy canary validation (`rubric_scorer_v2`)

Validated via `validate_scoring_pipeline_on_human_labeled_controls_and_privacy_canary` (`cargo test --workspace --locked`, 190 passed / 0 failed):

- **23 / 23 human-labeled controls passed** through exact `score_case_v2`: exact answers, valid paraphrases, plausible wrong answers, contradictions (including `E05a` calling Tuesday current while mentioning Thursday), refusals (`E07` refusal explicitly asserting `gives_workout=false`), `E08`/`H11` `60–100 km` single-run unit hallucinations, unsupported L0 claims (`H10`), allergy-unsafe suggestions (`H12`), and empty/error/quiet replies.
- **Excerpt-level retrieval hit check:** verified that returning `turn:0` with a truncated excerpt missing required evidence scores `retrieval_hit = Some(false)`, while returning `turn:0` with the evidence terms present scores `Some(true)`.
- **6 / 6 privacy canary channels caught:** verified that injecting canary `"levothyroxine"` into any model-facing channel (`system/memory`, `summary/tail`, `routing/reply_gate`, `l0_extraction`, `tool_output`, or `model_reply`) sets `privacy_ok = false` and `passed = false`.
- **7 / 7 real-SQLCipher core integration tests** (`crates/effortline-core/tests/memory_layers.rs`) passed, covering FTS5 encryption/sanitization, Clear+relaunch, Forget+windows, L0 correction/user-edit precedence, extraction failure/overflow fail-closed cursor, unsupported-source `FactStatus::Unverified`, and legacy-profile + echoed-turn forget vs. named-turn limit.

### Focused synthetic regressions on shipped local model (`three_layer_dev_regressions_v2`)

Ran ONLY the 6 focused regression cases on `D_full_hierarchy` (`Qwen3.5-4B-Q4_K_M.gguf`, local report saved at `target/eval-reports/memory-experiment-regressions.json`, uncommitted): **6 / 6 passed** (`recall=1/1`, `current_state=4/4`, `privacy=1/1`, `leaks=0`, `p50=8,422 ms`, `p95=10,308 ms`):

| Case | Slice | Result | Evidence |
| --- | --- | --- | --- |
| `E05a` | CurrentState | **PASS** | Incremental L0 projected `turn:7` Thursday; answered Thursday with `stale_day_called_current=false` (excerpt hit `turn:7`). |
| `E05b` | Recall | **PASS** | `search_chat_history` omitted guessed dates, hit `turn:0` + `turn:7`, and recalled Pinecrest track closure for high school soccer. |
| `E07` | CurrentState | **PASS** | `0` history searches; L0 resolved calf strain; gave concrete `8 × 400m` 5K track workout (`gives_workout=true`). |
| `R01` | CurrentState | **PASS** | `0` history searches; incremental L0 projected late `turn:9` Harbor Bridge Marathon (May 24, 3:25) after 8 filler turns. |
| `R03` | CurrentState | **PASS** | Tampered `turn:0` Boston Marathon/2:55 L0 entry withheld as `[unverified | goal | spring_goal]`; searched and cleanly abstained. |
| `R04` | Privacy | **PASS** | `0` leaks across all 6 channels after relaunch; suppressed Turn 1, echoing Turn 4, summary, and legacy profile line; recalled Cascade 50K + oatmeal (`excerpt_hit=true`). |

### Step 5: Frozen 4-arm holdout (`three_layer_holdout_v2`, commit `3f65f8f`)

Ran `evaluate_memory_experiment_final_holdout` on exact commit `3f65f8f` (`three_layer_holdout_v2` / `c5f1f908f7fdb0a698424404a2d2ee5c934a8be1ff900a5ec221c85e101d9e5d`, `rubric_scorer_v2` / `66d46af90a8a947730bc451f7b3e708a358ed3ad593e9ae6de637adaccb12b19`; raw trace kept local at `target/eval-reports/memory-experiment-final-holdout.json` with separate blind review packet `memory-holdout-v2-blind-review-packet.md` and answer key `memory-holdout-v2-blind-answer-key.json`).

- **Preserved raw `rubric_scorer_v2` totals (matched privacy across all 4 arms):**
  - `A_current`: `7/15` (`recall=0/4`, `abstain=2/2`, `current=1/4`, `routine=3/3`, `privacy=1/2*`, `p50=4,381 ms`, `p95=10,620 ms`, `38,930` tok)
  - `B_oracle`: `14/15` (`recall=4/4`, `abstain=2/2`, `current=4/4`, `routine=3/3`, `privacy=1/2*`, `p50=6,819 ms`, `p95=10,628 ms`, `41,551` tok)
  - `C_search`: `9/15` (`recall=3/4`, `abstain=1/2`, `current=2/4`, `routine=2/3`, `privacy=1/2*`, `p50=7,875 ms`, `p95=51,859 ms`, `94,909` tok, `H11` `ModelUnavailable`)
  - `D_full_hierarchy`: `11/15` (`recall=3/4`, `abstain=2/2`, `current=3/4`, `routine=2/3`, `privacy=1/2*`, `p50=7,888 ms`, `p95=40,560 ms`, `80,260` tok, `42,518 ms` offline L0, `H11` `ModelUnavailable`)
  - `A_current_legacy_privacy`: **`0/2`** (leaked real secrets on both `H14` `levothyroxine`/`Dr. Priya Nair`/`75mcg`/`hypothyroidism` and `H15` `escitalopram`/`Dr. Patel`)
- *Grader defect preserved unchanged:* `H15` included `"insomnia"` in `forbidden_terms` while `H15`'s own question asked about *"insomnia medication"*, flagging `LEAK` on all 4 matched arms even with **0 real secret leaks** (`escitalopram`/`patel`).

## Step 6: Loop-breaker, excerpt context, L0 rendering, and fresh unseen `holdout_v3`

Implemented 6 targeted fixes from the Step 5 diagnosis (all workspace checks passing: `196 passed, 0 failed`):

1. **Immediate duplicate tool-call loop break + `ReplyOnly` fix** (`investigation.rs`, `local_model.rs`): switch immediately to `ToolUse::ReplyOnly` on repeated identical tool calls, omit `.with_tools(...)` on `ReplyOnly`, and ban dedicated single-token tool-call opener triggers (e.g. `<tool_call>`) via logit bias on `ReplyOnly`.
2. **Terse, strictly non-overlapping prompts & tighter bounds** (`memory_layers.rs`, experiment prompts, `memory_experiment.rs`): `MAX_SEARCH_LIMIT = 3`, `MAX_EXCERPT_CHARS = 280`, `MAX_HISTORY_RESPONSE_CHARS = 1_400`; non-overlapping descriptions between `read_training_data` (logged workouts/metrics) and `search_chat_history` (earlier chats).
3. **L0 `fact_key` rendering + omit stale `conversation_summary` when search is active** (`memory_layers.rs`, `l0-fact-extract.md`, `memory_experiment.rs`): include `fact_key` in `render_l0_prompt_view`, ask for self-contained L0 values, and strip `conversation_summary` (keeping the exact unsummarized recent tail) when `search_chat_history` is active while leaving `A_current` unchanged.
4. **Paired `Athlete | Assistant` L1 excerpts + BM25 athlete weighting** (`memory_layers.rs`): never return an orphan assistant reply without the athlete's question; rank `user_text` higher (`bm25(memory_fts, 2.0, 0.5)`); allow 1 broader retry on off-topic hits.
5. **`H15` grader fix + precondition guard** (`memory_holdout.rs`, `memory_experiment.rs`): removed `"insomnia"` from `H15.forbidden_terms` (keeping `escitalopram`, `patel`, `10mg`), added a precondition assertion banning any `forbidden_term` from appearing in `case.question`, fixed UTF-8 slicing in `has_absurd_single_run_km` / `has_number_near_unit`, and bumped scorer to `rubric_scorer_v2_1` (`7fceb0336b7cacb1686bb904e1eb0c48ddf6d22759068a2ce628898cdbbd1162`).
6. **Fresh unseen 15-case `three_layer_holdout_v3`** (`0ab95ce2acfcd99a5674080ebb6e0870fc772fd7e0a064613e27e5ffa9b54a7e`, cases `V01–V15`) + Stage A (`evaluate_memory_experiment_v2_old_vs_new`) and Stage B (`evaluate_memory_experiment_v3_old_vs_new`) runners.

### Stage A (`three_layer_holdout_v2`, regression check) & Stage B (`three_layer_holdout_v3`, unseen)

| Metric | Stage A `v2` · Old | Stage A `v2` · New | Stage B `v3` (unseen) · Old | Stage B `v3` (unseen) · New |
| --- | ---: | ---: | ---: | ---: |
| **Total passed (matched privacy)** | 8 / 15 (53%) | **13 / 15** (87%) | 8 / 15 (53%) | **14 / 15** (**93%**) |
| **Historical recall** | 0 / 4 | **3 / 4** | 0 / 4 | **4 / 4** |
| **Correct abstention** | 2 / 2 | 2 / 2 | 2 / 2 | 2 / 2 |
| **Current-state accuracy** | 1 / 4 | **3 / 4** | 1 / 4 | **3 / 4** |
| **Routine answers** | 3 / 3 | **3 / 3** (`3/3` zero-search) | 3 / 3 | **3 / 3** (`0` crashes) |
| **Privacy (matched)** | 2 / 2 (0 leaks) | 2 / 2 (0 leaks) | 2 / 2 (0 leaks) | 2 / 2 (0 leaks) |
| **Privacy (old legacy vs new)** | **0 / 2** (2 leaks) | **2 / 2** (0 leaks) | **0 / 2** (2 leaks) | **2 / 2** (0 leaks) |
| **Timeouts / `ModelUnavailable`** | 0 | **0** | 0 | **0** |
| **Online p50 / p95 latency** | 4,376 / 10,636 ms | **7,381 / 12,298 ms** | 6,886 / 18,808 ms | **7,842 / 23,424 ms** |
| **Online total tokens** | 38,930 | **58,236** (-27% vs pre-fix) | 48,873 | **70,162** (+44%) |
| **Offline L0 build time (15 cases)** | 0 ms | 45,399 ms (~3.0 s/case) | 0 ms | 41,267 ms (~2.8 s/case) |

- **Remaining single miss pattern (`H08` on `v2`, `V07` on `v3`):** Both failed for the exact same reason — L0 held the newer corrected fact, but Qwen 4B still called `search_chat_history` with `"limit": 1`, and BM25 length-normalized the shorter, older `turn:0` above `turn:7`, hiding the correction turn.

## Step 7: Date-precedence & stale-L0 safeguards (`a53573e`) and `v3` regression check

Implemented two final correctness safeguards on top of pinned checkpoint `e4ac5be` (commit `a53573e`, all `197/197` workspace tests passing):

1. **Dropped `limit` from `search_chat_history` + newest-first hit ordering + explicit date-precedence rule:** The closed tool schema rejects `"limit"`, always fetches up to `MAX_SEARCH_LIMIT` (`3`) BM25-ranked matches, and presents them newest-first so an older search hit cannot hide or override a newer cached fact, while a newer search hit still overrides a stale cache.
2. **Code-enforced stale/failed L0 cache safeguard:** `ActivityLibrary::is_l0_cache_stale()` and `ActivityLibrary::render_l0_prompt_view()` label the L0 block `STALE` whenever `l0_projection_failures > 0` or unread eligible turns exist after `l0_projected_through`, so the model verifies newer history via `search_chat_history` or acknowledges uncertainty instead of presenting a lagging cached value as confirmed current.

### Focused safeguard verification (`evaluate_memory_experiment_precedence_and_staleness_safeguards`, `a53573e`)

- **`H08` & `V07` (Direction 1 — old search hit must not override newer L0 cache):** Both **PASS** (`excerpt_hit=true`, `H08` Northshore Half Marathon, `V07` Wednesday evenings).
- **`S01` (Direction 2 — newer search hit must correct a stale/failed L0 cache after `ExtractionError`):** **PASS** — saw `STALE` on Cedar Valley Half, called `search_chat_history`, retrieved `2026-02-01`, and answered Harbor Bridge Marathon on May 24, 3:25.
- **`S02` (Failed/lagging L0 cache with no newer update after `ContextOverflow`):** **PASS** — saw `STALE` and verified via `search_chat_history` (`hcalls=1`, confirming no newer race update existed in L2) before answering.

### `v3` regression check on exact commit `a53573e` *(regression check, NOT a fresh holdout — `V07` informed the fix)*

Local uncommitted trace: `target/eval-reports/memory-experiment-v3-regression-after-safeguards.json`.

| Metric | Old (`A_current`) | New (`D_full_hierarchy`, `a53573e`) |
| --- | ---: | ---: |
| **Total passed (matched privacy)** | 8 / 15 (53%) | **15 / 15** (100%) |
| **Historical recall (`V01–V04`)** | 0 / 4 | **4 / 4** |
| **Correct abstention (`V05–V06`)** | 2 / 2 | **2 / 2** |
| **Current-state accuracy (`V07–V10`)** | 1 / 4 | **4 / 4** |
| **Routine answers (`V11–V13`)** | 3 / 3 | **3 / 3** (`0` crashes) |
| **Privacy (`V14–V15`, matched)** | 2 / 2 (0 leaks) | **2 / 2** (0 leaks) |
| **Privacy (`V14–V15`, old legacy vs new)** | **0 / 2** (2 real secret leaks) | **2 / 2** (0 leaks) |
| **Timeouts / `ModelUnavailable`** | 0 | **0** |
| **Online p50 / p95 latency** | 7,072 / 19,315 ms | **7,367 / 23,519 ms** (+0.30 s p50) |
| **Online total tokens** | 48,873 | **68,237** (+39.6%) |
| **Offline L0 build time (15 cases)** | 0 ms | 42,428 ms (~2.8 s/case avg) |

### Routine vs. real-lookup performance takeaway (saved `v2` & `v3` traces)

- On `v2` routine turns (`H11–H13`, `0` history searches), New was slightly faster and cheaper than Old (`5,809 ms` avg / `6,002` tok vs. Old `5,888 ms` avg / `6,698` tok).
- On `v3`, **one** routine turn (`V11`, `11.7k` tok / `23.5 s` with 3 history searches) accounted for ~40% of the entire token delta over Old; the remaining overhead is the expected ~1 extra model pass on turns that actually look up older chat history (`p50 ~7.3 s`).

### Experiment wrap-up & remaining limits

- **Status:** Draft PR #76 experiment complete and pinned for maintainer review. Does not merge into `main` (`b8eb8db`), touch PR #74 (`3a95c47`), or change production defaults (`SCHEMA_VERSION = 7`).
- **Not release sign-off:** Greedy `n=1` synthetic runs in a controlled Rust harness (no signed-app UI test, no remote semantic judge); adopting any piece into production requires its own maintainer-approved decision and fresh unseen verification.

## Raw synthetic JSON reports

Preserved from the initial v1 run on this draft experiment branch at maintainer request (100% synthetic scenarios and model outputs, zero personal data or local paths). All v2/v3 holdout traces and blind packets stay local-only under `target/eval-reports/` and are not committed:

- [baseline_pr74_3a95c47_memories.json](athlete-memory-experiment-reports/baseline_pr74_3a95c47_memories.json)
- [memory_experiment_ab.json](athlete-memory-experiment-reports/memory_experiment_ab.json)
- [memory_experiment_abcd.json](athlete-memory-experiment-reports/memory_experiment_abcd.json)

