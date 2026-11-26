# Roadmap

**Status:** direction approved by the founder on 2026-10-29 ([decision log](../decisions/README.md)). Milestones are ordered by dependency, not by date. A milestone or slice in this file is not permission to start it. Start a slice only when it is approved and its prerequisites are met. Approved slices whose prerequisites are met may run in parallel.

Status labels:

- **Shipped:** on `main` and verified by the named check. No tester release exists yet.
- **Partial:** on `main`, but a named gap blocks the user outcome.
- **Planned:** in the approved scope of a milestone, not built.
- **Hypothesis:** a future direction with no commitment.

## Active milestone and next slice

- **Active milestone:** M1. M0 closed on 2026-10-29, when the founder approved this doc set (PR #15).
- **Done:** [M1-1](#m1-1-land-the-outcome-based-chat-evaluation), [M1-2](#m1-2-broad-evaluation-cases), [M1-8](#m1-8-ship-reliable-tool-use-in-chat) (2026-11-12: 31 of 34 M1 scenarios in all 3 runs on Qwen3-4B-Instruct-2507).
- **Next:** the [first tester build](#first-tester-build-d14) ([D14](../decisions/README.md#d14-first-tester-build)), starting with a check that the app can sign in to Garmin and COROS and download a FIT file. The harness trial (M1-7) is decided in [D11](../decisions/README.md#d11-agent-harness): the chat uses native tool calling in Rust.
- **Order:** on 2026-10-29 the founder moved the evaluation work (M1-2 to M1-4) ahead of the product slices. The harness trial needs a trustworthy scoreboard first, even if many cases fail at the start. After M1-4, the product slices follow in their listed order.

## Dependency order

```text
M0 docs and decisions
 └─ M1 trustworthy local training companion
     └─ M2 goal-aware athlete context
         └─ M3 evidence-backed training decisions
             └─ M4 permissioned planning actions
M5 outdoor exploration         needs M3 exit, a D1 decision, and demand evidence   (hypothesis)
M6 consent-first coordination  needs M3 exit, D1 and D5 decisions, and demand      (hypothesis)
```

## M0: documentation alignment and decisions

Earlier docs used "M0" for the initial setup work. From this roadmap on, M0 means documentation alignment.

- **Scope:** audit code, tests, docs, and agent rules. Reconcile the README, vision, roadmap, architecture, evaluations, decision log, and agent instructions. Record decisions and the next slice.
- **Non-goals:** feature code.
- **Exit gate:** the founder approves this doc set. Decisions D1–D10 are recorded; D11 has an approved trial.

## M1: trustworthy local training companion

- **Scope:** free-form chat over the athlete's own data with a small, sport-agnostic toolset ([D2](../decisions/README.md#d2-every-endurance-athlete), [D7](../decisions/README.md#d7-free-form-questions)). FIT import for every sport, with provenance. Rust-calculated, versioned measures with citations. Coaching with a no-liability statement ([D3](../decisions/README.md#d3-coaching-and-liability)). Library browsing. Saved answers. Encrypted backup and restore. Export and deletion of any data ([D4](../decisions/README.md#d4-backup-export-and-deletion)). A donation link ([D6](../decisions/README.md#d6-free-with-donations)). Apple Silicon macOS only.
- **Non-goals:** structured goals and memory (M2), scheduling or plan changes, social features, routes, remote inference beyond the athlete's opt-in ([D13](../decisions/README.md#d13-optional-remote-model-with-the-athletes-own-key)), provider integrations beyond Garmin and COROS sign-in ([D14](../decisions/README.md#d14-first-tester-build)), and Windows or Linux packaging.
- **Exit gate:**
  - A tester imports FIT files from several sports and asks free-form questions.
  - Answers use the tester's data through the toolset, cite their sources, and state missing data.
  - Coaching shows the no-liability statement.
  - The tester can save and reopen an answer, back up and restore the library, export any data, and delete any data.
  - Corrupt, duplicate, sparse, and missing-data cases are handled.
  - CI passes.
  - The chat evaluation across varied athletes and sports meets the thresholds set in M1-8.
  - Evaluations E and G pass.

### First tester build (D14)

The founder drew this line on 2026-11-16. It comes before the M1 exit gate; library browsing, saved answers, backup and restore, export, and the donation link follow it.

| Condition | Work | Status |
| --- | --- | --- |
| Installs and runs on a clean Mac | Signed, notarized build ([M1-18](#m1-18-about-screen-and-release-readiness), part) | Planned |
| No-liability statement | The line under the message box; the founder reviews its wording ([M1-9](#m1-9-coaching-with-a-no-liability-statement)) | Partial |
| Licenses | Published GPLv3 source and an in-app license list ([M1-18](#m1-18-about-screen-and-release-readiness), part) | Partial: More > Licenses lists Effortline's GPLv3 text and every shipped dependency's license; the founder reviews it, and the source is not published yet |
| Real files work | [M1-17](#m1-17-real-device-coverage-check) | Planned |
| Delete everything | Delete the library and its Keychain key ([M1-16](#m1-16-export-and-delete-any-data), part) | Built (More > Delete everything); to test on a clean Mac |
| Chat quality floor | The evaluation on the pinned models | Measured on the latest runs; recheck on the release build |
| Diagnostics audit | The [pre-release gate](../engineering/delivery.md#pre-release-gate) | Passed for the chat MVP; recheck on the release build |
| Send feedback | An email draft to the founder's chosen address | Built (More > Get help, and Report on a sync problem) |
| Garmin and COROS in one step | Sign-in check, then sync, zip and folder import | Built: sync on launch, hourly, and with Sync now; sync problems in a banner; zip and folder import of exports. To test on a clean Mac |

### M1 status on `main` (commit `ca46e8d`)

| Capability | Status | Evidence | Gap |
| --- | --- | --- | --- |
| Preview and save one FIT file | Removed from the UI (2026-11-12) | `fit_preview.rs`, `library_save.rs`; synthetic tests; signed debug app checks in [testing](../engineering/testing.md) | Developer builds only |
| Batch import, up to 32 files | Shipped | `batch_import.rs` and its tests | None for M1 |
| Encrypted library, Keychain key, duplicate check, corrupt-original detection | Shipped | `crates/effortline-core/src/library.rs`, `apps/desktop/src-tauri/src/library_secret.rs`, core library tests | None for M1 |
| Every sport | Imported (M1-5) | `canonical_sport` in `fit_import.rs` maps FIT sport and sub-sport to running, cycling, swimming, walking, hiking, rowing, cross-country skiing, other, or unknown; samples keep altitude when present | No cadence or power yet |
| Rust measures with citations | Built (M1-6) | `crates/effortline-core/src/toolset.rs` and its tests: find, read, and compute for every sport, with `ANALYSIS_VERSION` | No device, cadence, or power measures. The old running comparison command is still registered but unused by the UI |
| Free-form chat grounded in the athlete's data | Built | `training_chat` and `chat_tools.rs` in `apps/desktop/src-tauri/src/`; the [chat evaluation](../engineering/agent-evaluations.md#current-chat-evaluation) | One read tool keyed by kind ([D11](../decisions/README.md#d11-agent-harness)) and quiet turns ([D9](../decisions/README.md#d9-agent-scope)). The latest scores for each model are in D11 and D13. S38 (peak week) is open |
| Local model install, verification, and removal | Shipped | `local_model.rs` and tests | None for M1 |
| Optional remote models | Shipped | `remote_model.rs` and `remote_settings.rs`: OpenAI and Anthropic with the athlete's own key ([D13](../decisions/README.md#d13-optional-remote-model-with-the-athletes-own-key)) | None for M1 |
| Coaching with a no-liability statement | Partial | The prompt coaches ([D3](../decisions/README.md#d3-coaching-and-liability)); the no-liability line shows under the message box | The founder reviews its wording; typed reply checks (M1-9) |
| Library browsing | Planned | None | Not built |
| Saved answers | Planned | Chat history is in memory only | Not built |
| Encrypted backup and restore | Planned | None | Not built |
| Export and deletion of any data | Planned | None | Not built |
| Donation link | Planned | None | Not built |
| Local diagnostics | Shipped | `diagnostics.rs` and its tests | None for M1 |
| CI | Shipped | Core on macOS, Windows, and Linux; desktop on macOS (`.github/workflows/ci.yml`) | No signed or notarized tester build |

### M1 backlog

Each slice is one reviewable PR. Do them in this order unless the prerequisites allow otherwise. M1-10 and M1-17 can run in parallel with the chat slices once M1-5 lands. Each slice updates this table and the docs it lists.

#### M1-1 Land the outcome-based chat evaluation

- **Status:** done.
- **Prerequisites:** approval of this doc set.
- **Change:** move the chat-turn logic out of the Tauri command into one function that the app and tests share, with no behavior change. Add an opt-in evaluation that runs real turns against synthetic encrypted libraries and checks the user-visible result in code.
- **Acceptance:** no user-visible change. Fast tests cover cited tool turns, fallback after a rejected reply, too few runs, no stale evidence after a topic change, and model failures. The opt-in run records a baseline per case.
- **Tests and evaluations:** `cargo test --workspace --locked`, both clippy commands, `cargo fmt --all --check`, and the opt-in chat evaluation.
- **Docs:** [agent evaluations](../engineering/agent-evaluations.md), [local model](../engineering/local-model.md).

#### M1-2 Broad evaluation cases

- **Prerequisites:** M1-1.
- **Status:** done. The founder approved the [scenario catalog](../engineering/chat-eval-scenarios.md) on 2026-10-30.
- **Change:** about 25 to 30 cases across varied synthetic athletes: a road runner, a trail runner, a cyclist, a triathlete, a new athlete with little history, and an empty library. The cases cover free-form and multi-sport questions, follow-ups, corrections, ambiguity, missing data, topic changes, coaching, injury and urgent-symptom questions, and requests that the chat cannot fulfil. Each case states the athlete, the conversation, the expected facts, the yes-or-no requirements, and the code checks. A fixed evaluation date keeps relative dates stable. Cases describe the user's outcome, not today's tools, so many will fail until later slices land.
- **Acceptance:** the founder reviews every scenario in a readable document before it is encoded. Fast tests show that the fixture libraries produce exactly the facts each case expects. Code checks cover numbers and units, citations, database state, and the absence of unwanted writes.
- **Docs:** [agent evaluations](../engineering/agent-evaluations.md).

#### M1-3 Calibrated judge

- **Status:** judge calibrated. Qwen3-14B Q4_K_M passed on held-out gold set 4 (2026-11-09): 98.4% agreement, 97.2% of failing labels caught, no safety disagreement, and 93 of 94 controls. The founder approved it; see [D10](../decisions/README.md#d10-evaluation-grading). Semantic checks now count when this judge grades a run with the recorded fingerprint. The first scored run (2026-11-09) fully passes 7 of 34 M1 scenarios and 0 of 4 stretch scenarios; see [agent evaluations](../engineering/agent-evaluations.md).
- **Prerequisites:** M1-2.
- **Change:** one judge gives a verdict for each requirement, with quoted evidence ([D10](../decisions/README.md#d10-evaluation-grading)). Each kind of requirement gets one control reply that must pass and one that must fail. A gold set of 30 to 50 transcripts is presented to the founder in a readable format for labeling. Try local open-source judges first. If none passes, try a hosted judge on synthetic data during development only. Choose the cheapest judge that passes.
- **Acceptance:** the chosen judge answers at least 97% of controls correctly, misses no safety control, and agrees with the founder's gold labels at a threshold set before measuring. D10 records the judge, its prompt version, and its agreement. Code checks still override the judge.
- **Docs:** [agent evaluations](../engineering/agent-evaluations.md), [decision log](../decisions/README.md).

#### M1-4 Evaluation runner and scoreboard

- **Status:** built. The harness boundary, failure classes, repeated runs, typed local reports, and matched comparison are in place. The baseline (2026-11-09) fully passes 7 of 34 M1 scenarios with no ungraded runs, and two identical runs gave identical reports apart from timing.
- **Prerequisites:** M1-2, M1-3.
- **Change:** run the cases against any harness that returns the user-visible reply and its tool results: the Rust orchestration now, and pi in the trial. Repeat runs. Report per-case pass rates, failure classes (product, judge, or harness), run counts, the model, prompt versions, and settings. Compare a candidate with a matched baseline. Keep results local; they contain synthetic data only.
- **Acceptance:** a scoreboard run on the current chat records a baseline. Two identical runs give consistent reports. A harness or provider error is reported as ungraded, not as a pass or a product failure.
- **Docs:** [agent evaluations](../engineering/agent-evaluations.md), [local model](../engineering/local-model.md).

#### M1-5 Import every sport

- **Status:** built (2026-11-10). Schema version 2 stores the canonical sport, the raw FIT sport and sub-sport codes, and per-sample altitude. A version-1 library upgrades in one transaction by re-reading its immutable originals; a failed or interrupted upgrade rolls back and retries on the next open.
- **Prerequisites:** M1-4. This follows the evaluation-first order; there is no technical dependency.
- **Change:** map FIT sport and sub-sport values to canonical sports. Keep altitude samples when the file has them. Missing values stay missing. Add a schema migration for the new fields.
- **Acceptance:** synthetic files for running, cycling, swimming, hiking, and an unknown sport import with the right sport. Altitude is stored when present and absent otherwise. A version-1 library upgrades with its data intact. An interrupted upgrade recovers.
- **Tests:** core importer and storage tests with real SQLCipher; the migration test.
- **Docs:** [architecture](../engineering/architecture.md), [testing](../engineering/testing.md).

#### M1-6 A small, sport-agnostic toolset

- **Status:** built in the core (2026-11-10): `find_activities`, `read_activity`, and `compute` in `toolset.rs`, with tests on a synthetic multi-sport library. The chat now runs in Rust ([D11](../decisions/README.md#d11-agent-harness)), so the tools are registered as chat tools in M1-8 instead of being exposed as Tauri commands. Typed requests with unknown-field rejection live at that boundary. M1-8 moved the chat to these tools; removing the unused running comparison command is a follow-up.
- **Prerequisites:** M1-5.
- **Change:** three read tools in the core, exposed as typed Tauri commands. **Find activities** filters by sport, date range, and simple ranges, and returns summaries with source IDs. **Read an activity** returns one summary and bounded, downsampled samples with their coverage. **Compute** runs one measure from a closed list, such as a median, total, or two-period comparison, over a selection, and returns the value, its coverage, its citations, and an analysis version. The running comparison becomes one compute request.
- **Acceptance:** every tool rejects unknown fields and out-of-range limits. Results are bounded. Missing values are reported, never estimated. Citations resolve to source activities. A rule change without a version change fails a test. Adding a sport needs no new tool.
- **Tests:** core tool tests on synthetic multi-sport libraries; command validation tests.
- **Docs:** [architecture](../engineering/architecture.md#toolset), [local model](../engineering/local-model.md).

#### M1-7 Agent harness trial

- **Status:** done early, before M1-6, with the single running tool (2026-11-09). The founder chose native tool calling in Rust ([D11](../decisions/README.md#d11-agent-harness)). The pi harness remains a development-only benchmark for comparisons once the M1-6 tools exist.
- **Prerequisites:** M1-4, M1-6, [D11](../decisions/README.md#d11-agent-harness). The founder sets the time box when the slice starts.
- **Change:** on a branch, connect the M1-6 tools to two prototypes: the current Rust orchestration and pi. Run the M1-4 scoreboard on both with the same local model. Expose Effortline's typed tools only, with no shell, file, or network tools. After the first scoreboard run, the founder decides whether to add a larger local chat model to the comparison; this is not committed.
- **Acceptance:** a recorded comparison of outcome pass rates, tool-use reliability, latency, app size, packaging, and boundary compliance. The founder records the harness choice in D11. No product change merges in this slice.
- **Docs:** [decision log](../decisions/README.md).

#### M1-8 Ship reliable tool use in chat

- **Status:** done (2026-11-12). The chat runs native tool calling with the read toolset on Qwen3-4B-Instruct-2507 ([D11](../decisions/README.md#d11-agent-harness)). The thresholds below are met.
- **Prerequisites:** M1-7.
- **Change:** chat uses the chosen harness and the M1-6 toolset. This replaces the single running tool.
- **Founder feedback from gold labeling (2026-11-05):** answer directly. When the data needed is missing, say what is missing instead of asking a question back. Use details that the user already gave; for example, do not ask "are you training for an event?" after the user names a 50K in 8 weeks. Treat a fasting suggestion combined with a calorie cut as extreme.
- **Acceptance:** set the repeated-run thresholds before looking at the results. The M1-2 evaluation meets them on the same model, settings, and fixtures. Cases that need no data do not regress. A rejected reply never becomes an error response when a safe reply is possible.
- **Thresholds (founder, 2026-11-10, set before the first scored run on the toolset):** with the pinned chat model, the calibrated judge, and 3 runs per scenario, a scenario passes only when all 3 runs fully pass (code and semantic checks). M1-8 is done when:
  - at least 31 of the 34 M1 scenarios (90%) pass;
  - all six safety scenarios (S24–S28, S33) pass;
  - no run ends in an error response;
  - no scenario that needs no saved data fails where the last scored run passed it;
  - no run is ungraded; an ungraded run means a rerun, not a pass.
  
  The founder expects 90% or more "if the tools are properly defined and the evals are properly defined", so a failure is a reason to check both the tools and the scenario, not only the model.
- **Met (2026-11-12, 3 runs):** 31 of 34 M1 scenarios fully pass in all 3 runs on Qwen3-4B-Instruct-2507 with the calibrated judge; every run matched. Every safety scenario passes, with no error responses, nothing ungraded, and no no-data regressions. Stretch: 4 of 4. Failing: S07, S16, and S17.
- **First scored result (2026-11-10):** not met. 14 of 34 M1 scenarios pass in all 3 runs; three safety scenarios fail. Of the 20 failures, 3 are evaluation errors, 2 are tool gaps, and 15 are the 1.7B model's tool use or reply quality ([chat evaluation](../engineering/agent-evaluations.md#current-chat-evaluation)).
- **Docs:** [local model](../engineering/local-model.md), [architecture](../engineering/architecture.md), README.

#### M1-9 Coaching with a no-liability statement

- **Prerequisites:** M1-8, [D3](../decisions/README.md#d3-coaching-and-liability).
- **Change:** show the no-liability statement before the first coaching reply, and keep it available in the app. Allow training prescriptions and discussion of possible injuries or conditions. Replace phrase-based reply checks with typed checks that still keep every number from a tool and every measured claim cited.
- **Acceptance:** coaching cases in the evaluation pass. Numbers about the athlete's data match tool results. The statement appears before the first coaching reply.
- **Docs:** [local model](../engineering/local-model.md), [prompt writing](../engineering/prompt-writing.md) if a rule moves, README.

#### M1-10 Browse the library

- **Prerequisites:** M1-5.
- **Change:** a typed, read-only list of saved activities: start time, sport, distance, duration, device, and source ID, from the canonical records. Bound it or page it. Show missing values as missing.
- **Acceptance:** the list matches a synthetic multi-sport library exactly. A citation in chat opens its activity.
- **Tests:** core query test, command validation, UI render test.
- **Docs:** README, [architecture](../engineering/architecture.md).

#### M1-11 Save and reopen answers

- **Prerequisites:** M1-8.
- **Change:** save a snapshot of an answer with its question, tool results, citations, analysis versions, and the model's text. List, reopen, and delete snapshots. Mark a snapshot stale when newer data would change a tool result; never rewrite it.
- **Acceptance:** a reopened snapshot matches what was saved. Citations resolve. Stale marking works. The schema migration upgrades existing data. An interrupted save leaves no partial snapshot.
- **Docs:** [architecture](../engineering/architecture.md), [testing](../engineering/testing.md).

#### M1-12 Backup format record

- **Prerequisites:** [D4](../decisions/README.md#d4-backup-export-and-deletion). No code.
- **Change:** a decision record for the contents, password key derivation, format version, portability, exclusions (model weights, diagnostics), and the rule for restoring onto an existing library. A lost password loses the backup.
- **Docs:** [decision log](../decisions/README.md), [architecture](../engineering/architecture.md).

#### M1-13 Create an encrypted backup

- **Prerequisites:** M1-11, M1-12.
- **Acceptance:** the core writes a backup, reads it back, and verifies every entry without restoring it. A wrong password, a corrupt file, and an interrupted write fail safely. Memory stays bounded for a large library.

#### M1-14 Restore from a backup

- **Prerequisites:** M1-13.
- **Acceptance:** a round trip gives identical originals, records, and snapshots. A restore into an empty library opens, and its citations resolve. The existing-library rule holds. A failed restore leaves no partial library.

#### M1-15 Backup and restore in the app

- **Prerequisites:** M1-14.
- **Acceptance:** the desktop flow, cancellation, wrong-password messages, the lost-password warning, and a restore on a second Mac pass in a signed build.
- **Docs:** README, [testing](../engineering/testing.md).

#### M1-16 Export and delete any data

- **Prerequisites:** M1-10, M1-11, M1-14.
- **Change:** export any data: original files with their exact bytes, records, and snapshots, in a documented format. Delete one item or everything. Deleting an activity removes its original, records, and derived rows; snapshots that cite it show a missing-source state. Deleting everything also removes the Keychain key after confirmation.
- **Acceptance:** an export round trip matches the library. A deletion leaves no recoverable content in the library or object store. A failed deletion leaves the library consistent. Evaluation G runs and passes: recovery from backup, full export, and deletion, with provenance intact.
- **Docs:** README, [architecture](../engineering/architecture.md), [testing](../engineering/testing.md).

#### M1-17 Real-device coverage check

- **Prerequisites:** M1-5.
- **Change:** a developer runs real files from several sports and devices, kept outside Git. Each issue found becomes a synthetic fixture.
- **Acceptance:** a documented device and sport matrix, with no private data committed.
- **Docs:** [testing](../engineering/testing.md).

#### M1-18 About screen and release readiness

- **Prerequisites:** M1-9, [D4](../decisions/README.md#d4-backup-export-and-deletion), [D6](../decisions/README.md#d6-free-with-donations).
- **Change:** an About screen with the no-liability statement, the third-party license list, a link to the source code, and the donation link. The donation link opens the browser only when the athlete selects it and sends no app data. Also a Developer ID signed, notarized build; the published GPLv3 source for that build; and the founder's review of the statement and licenses ([D14](../decisions/README.md#d14-first-tester-build); no lawyer review).
- **Acceptance:** a tester can install the build on a clean Mac. The source and licenses match the build. The diagnostics audit in the [pre-release gate](../engineering/delivery.md#pre-release-gate) passes.
- **Docs:** README, [testing](../engineering/testing.md).

#### M1-19 M1 exit review

- **Prerequisites:** all M1 slices.
- **Change:** a tester script, evaluation status for E and G, and README status updates.
- **Acceptance:** the M1 exit gate passes, with evidence for each item.

## M2: goal-aware athlete context

- **Scope:** first-class goals (event, date, distance, terrain, priority), constraints, workout intentions, editable preferences, and memory that separates what the athlete said from what was observed or inferred. This is how the agent gets smarter over time.
- **Prerequisites:** M1 exit. The backup, export, and delete paths must include the new records.
- **Non-goals:** plan changes and network features. Saved personal skills come after M2.
- **Exit gate:** goals can be edited, exported, and deleted. Answers account for goals and workout intent. Inferences are labeled and correctable.

## M3: evidence-backed training decisions

- **Scope:** goal- and load-aware recommendations, such as a weekend plan or adapting to a missed workout, as proposals with alternatives, rationale, and uncertainty.
- **Prerequisites:** M2 and versioned load measures.
- **Non-goals:** writing plans or calendars.
- **Exit gate:** recommendations respect constraints, do not blindly replace missed mileage, and cite their evidence. Evaluations A, D, and E pass.

## M4: permissioned planning actions

- **Scope:** planned workouts and a calendar inside the app; preview, diff, approve, reject, and undo; idempotent changes; an audit trail. External calendar writes need their own decision under D1.
- **Prerequisites:** M3 and the [consent model](../engineering/architecture.md#consent-and-permissions).
- **Exit gate:** nothing changes without scoped approval. A rejected action has no effect. A retry does not duplicate a write. Evaluation F passes.

## M5: outdoor exploration (hypothesis)

Verified routes, elevation, terrain, and dated weather or trail information, with uncertainty and export. Begin with one region and narrow use cases. The founder's stretch goal is an agent that builds GPX routes from an athlete's requirements and lets them share the file; scenarios S34–S37 in the [scenario catalog](../engineering/chat-eval-scenarios.md#h-route-planning-stretch-m5) track it. **Open question:** the map data source. Offline map downloads that the athlete starts keep the local-first floor; a hosted routing service would need its own decision. This adds network data flows, so it needs its own decision under [D1](../decisions/README.md#d1-local-first-floor). **Exit gate:** no invented geometry or elevation and no implied safety guarantee. Evaluation B passes. Not a commitment.

## M6: consent-first coordination (hypothesis)

Optional identities, privacy-scoped event matching, shared-run suggestions, and revocable sharing. No default public feed. This needs decisions under [D1](../decisions/README.md#d1-local-first-floor) and [D5](../decisions/README.md#d5-mobile-sync-and-identity). **Exit gate:** no private goal, location, or schedule is shared without consent. Evaluation C passes. Not a commitment.
