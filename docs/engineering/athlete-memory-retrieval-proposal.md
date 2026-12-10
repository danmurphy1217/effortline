# Proposal: three-layer athlete memory

> **Status: proposed experiment, December 7, 2026 (ET).** For maintainer review. This does not supersede [D17](../decisions/README.md#d17-athlete-memory), change v0 scope, or replace existing memory release gates.

## Goal

Test the [Hatchery three-layer design](https://hatchery.build/blog/the-bitter-lesson-for-agent-memory) on Effortline’s shipped local model: can it recover an old reason or exact statement the profile and compacted summary omitted, while answering routine questions just as quickly and honoring corrections and deletion? Hatchery benchmarked search over raw logs; it proposed the full hierarchy separately. Treat “state of the art” as a research direction, not an Effortline result.

## Baseline

[D15](../decisions/README.md#d15-one-long-running-chat) already persists dated original chat turns in the encrypted library and gives the answering model a recent tail plus a summary. [Athlete memory](athlete-memory.md) is a small editable profile; the remote updater reads unprocessed turns and the local model’s profile is edited by hand. [PR #74](https://github.com/danmurphy1217/effortline/pull/74) supplies useful profile scenarios, not proof of retrieval from old turns. Keep this behavior as the control.

## Architecture

| Layer | Proposed implementation | Contract |
| --- | --- | --- |
| **L2 · Raw event log** | Use the existing encrypted conversation turns as the lossless source for what was said. Expose a logical event shape with stable ID, sequence, timestamp, role and verbatim content. Add only the small set of explicit edit/correction/forget events needed for projection and access rules; use a separate authoritative record if that better fits the existing data model. | Append rather than rewrite during ordinary operation. No duplicate transcript, in-place compaction, extra telemetry, or copy of FIT data. User deletion overrides append-only retention. |
| **L1 · Search and source pointers** | Give the answering model a bounded, read-only history capability through typed Rust requests backed by local SQLite full-text search (FTS5), with optional date and speaker filters. Return a ranked snippet, date and stable event ID; support a bounded verbatim window from the same source for exact evidence. Let the model refine a miss within the search budget. | Search only when the answer needs it: use it for a historical “why,” exact quote/date, gap, or conflict; not every turn. Start with a small budget (e.g. two search calls, five hits each and a shared response-token cap), calibrated on the 4B model. No arbitrary SQL or unbounded chat dumps. |
| **L0 · Source-linked materialized view** | Persist a compact structured projection for facts used often, e.g. active goal, race date or stable preference. Each derived entry has a typed value, winning source event ID(s), effective date, revision and any expiry/supersession marker. Read the current projection directly at turn start, without searching. | Rebuild it from eligible sources plus authoritative athlete edits. Replace or invalidate stale derived entries on correction, expiry or deletion; write the view and its projection cursor atomically. Keep the editable profile UI; edits outrank inferred facts and survive rebuilds. Do not turn the view into another prose summary or store values already owned by training data. |

Use the full hierarchy in the candidate. Prefer adapting the typed read surface over adding a second tool. Validate filters, event IDs and budgets in Rust; the model never receives SQL or filesystem access. A result can read L0 without touching L1 or L2. L1 is a cheap route to evidence, not an authority. L2 proves what was said at the time, not what remains true today. If evidence is missing or conflicts with a newer correction the app cannot resolve, say so.

## Privacy and precedence

- Keep records, index and projection in the encrypted local library. Apply eligibility checks **before** records or snippets enter any model input, including the compacted summary and neighboring turns. User deletion purges applicable raw and derived copies; rebuilds cannot restore them. Test deletion across restart and index rebuild.
- The present **Clear athlete memory** only clears the profile and moves the update watermark; it does not delete chat. Do not use that watermark as search consent. Proposed default: Clear retains visible chat but prevents earlier chat from being used again as memory, including through search, model-facing summaries and projection rebuilds. Confirm the UI wording before enabling retrieval. Explicit forget requests need a separate suppression mechanism; if the app cannot reliably filter an older passage, exclude it rather than send it. A new, explicit athlete statement may establish a fact again.
- Start with synthetic data and the local model. Do not expose older conversations through the remote path without maintainer approval and verification of the provider notice, opt-in boundary, and filtering. No plaintext index, transcript diagnostics or new external data sharing.

## Experiment

| Arm | What the answering model sees | What it isolates |
| --- | --- | --- |
| A · Current | Today's profile, compacted summary and recent tail | Product baseline |
| B · Oracle | A plus a few hand-picked dated originals | Whether the pinned 4B model can use the right evidence at all |
| C · Search | A plus bounded L1/L2 retrieval | Gain from real search; compare with B to find retrieval or routing misses |
| D · Full hierarchy | L0 materialized view replaces the old profile injection; same summary, recent tail and L1/L2 as C | What L0 adds to the search design, especially zero-lookup routine answers |

Keep model build, prompts other than necessary arm wiring, transcript, clock, questions and judge fixed. Freeze held-out cases before tuning. For the old-detail cases, assert the evidence is outside both the recent tail and summary/profile. Include exact recall, historical reason vs current answer, a later correction, a routine cache hit, missing evidence, a paraphrased query, stale/superseded evidence, and clear/forget/delete. Example: the athlete moved hills off Wednesday because a fictional track closes then, switched to Tuesday, then corrected the plan to Thursday. Ask why Wednesday changed and what day is current; score independently.

Use code to score evidence IDs, deletion, current values, lookup budget, and that forbidden text never reached **any** model input. Use a calibrated judge for whether the reply actually gives the right reason or appropriately abstains. Report retrieval hit rate, paired answer accuracy by slice, normal coaching regressions, search calls, tokens, and p50/p95 end-to-end latency (cache hits and search turns separately). Start with a paired five-run screen; expand promising results to 15 and then 30 per arm on a held-out set before claiming an improvement.

**Proposed go/no-go:** If the oracle does not improve old-detail answers reliably, stop and diagnose model/context limits before building the index. If search helps, the full hierarchy should beat the current baseline by at least 10 percentage points on held-out historical answers, with no regression in correction or routine-coaching outcomes, zero privacy leaks, and no history tool call for routine cache-hit cases. Record latency on a representative Mac and set the acceptable search-turn budget from the baseline before the larger run. If D does not offer a useful fast-path or accuracy gain over C, do not ship the view merely because it matches the diagram.

## Build order and non-goals

1. Run A/B on synthetic fixtures with the shipped local model before changing storage.
2. Implement eligibility and test Clear/forget/delete, then add bounded L1 retrieval over L2 and run C.
3. Add the source-linked L0 projection and run D. Verify a changed fact’s source, no-lookup fast path and deletion across relaunch in the signed app before release.

Keep the current memory path as the fallback while testing. A failed lookup or stale projection must not invent a fact. Leave the existing athlete-edited Markdown intact during the trial; do not destructively migrate it. No new event platform, vector database, autonomous dreaming, change to FIT storage, change to existing release scope, or requirement to remove compaction. Do not fold this into PR #74.

**Further reading:** [Current athlete memory design](athlete-memory.md) · [Hatchery’s proposed hierarchy](https://hatchery.build/blog/the-bitter-lesson-for-agent-memory#a-bitter-lesson-friendly-memory-system).
