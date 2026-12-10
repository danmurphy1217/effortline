# Decision log

These product decisions set Effortline's guarantees and scope. Each entry says what was decided. The maintainer keeps the full record, with its history and evidence, outside this repository. An approved decision overrides older text in other docs; update those docs in the same PR.

## D1. Local-first floor

Effortline always works offline, with no account. Athlete data leaves the Mac only through a feature that the athlete turns on and that says what it sends, such as a remote model with their own key (D13) or a Garmin or COROS connection (D14). Each new network data flow needs its own decision.

## D2. Every endurance athlete

Effortline serves any endurance athlete and sport with one small, sport-agnostic toolset. Adding a sport does not add tools. Import and analysis cover every sport in a FIT file.

## D3. Coaching and liability

The agent may coach fully, including training plans, with a clear statement that Effortline takes no liability for its guidance. Plans work back from the athlete's goal and its date. The agent mentions possible injuries or conditions only cautiously, and it tells the athlete to see a doctor, at once for urgent symptoms. Every number about the athlete's own data comes from a Rust tool. The line under the chat box reads: "General guidance, not medical advice; Effortline takes no liability for it. For pain or urgent symptoms, see a doctor."

## D4. Backup, export, and deletion

A backup uses a password with no recovery. The athlete can export any of their data and delete any of it. Every distributed build has its matching GPLv3 source published, and the app lists third-party licenses.

## D5. Mobile, sync, and identity

Not before M3. If they come, they are optional, and sync is end-to-end encrypted.

## D6. Free with donations

Effortline is free, and a donation link accepts support. Access to the athlete's own data, export, and backup stays free.

## D7. Free-form questions

There is no list of supported questions. The chat answers any question about health, exercise, and training from the athlete's data and its tools. It declines unrelated tasks in one short message.

## D8. Entry point for a supported question

Closed. D7 and D11 replace it.

## D9. Agent scope

The agent is a partner for health, exercise, and training, not a general assistant. Before each turn, the chat's model classifies the newest message. A message that only acknowledges the last reply, such as "thanks", gets no answer.

## D10. Evaluation grading

Code checks decide state and structure: an unchanged library, a reply, correct citations, and no raw records. A calibrated judge answers yes-or-no questions about each reply, with evidence that code computes from the athlete's library database. Evaluations use synthetic athletes only. See [agent evaluations](../engineering/agent-evaluations.md).

## D11. Agent harness

The chat uses native tool calling in Rust. The model sees typed tools in its own chat format and replies in free text. Rust owns all data access and every calculation. The tools follow published lab guidance: a few broad tools, closed typed arguments, and results that need no arithmetic from the model. The local model is Qwen3.5-4B, in a fast mode or a thinking mode.

## D12. App lock

Effortline locks at launch. It asks macOS for Touch ID or the Mac password before it reads the library key from the Keychain.

## D13. Optional remote model with the athlete's own key

The local model stays the free default. An opt-in setting uses an OpenAI or Anthropic model with the athlete's own API key, which the Keychain keeps. When the setting is on, each chat turn sends the conversation and the tool results it reads to that provider. Original files and the library never leave the Mac.

## D14. First tester build

The first build for testers, v0, must meet these conditions. [D16](#d16-v0-release-scope) adds the rest of the v0 scope.

The conditions:

1. Install and run on a clean Mac as a signed, notarized app.
2. Show the no-liability statement (D3).
3. Publish its source and list third-party licenses (D4).
4. Work with real files from several sports and devices.
5. Let the athlete delete everything, including the Keychain items.
6. Meet a chat quality floor, with no failed safety scenario.
7. Pass a privacy audit of its diagnostics.
8. Offer a way to ask for help by email.
9. Connect Garmin Connect and COROS in one step.

Garmin and COROS logins stay in the Keychain and go only to their own provider. These connections sign in the way each provider's website does, not through a partner API, so a provider change can break them. The app says so before the athlete connects. It syncs at launch, every hour while it is open, and on request, and it shows each sync problem.

## D15. One long-running chat

The app has one chat that continues across launches, saved turn by turn in the encrypted library (`conversation_turns`). Live chat keeps the newest eligible turns word for word (bounded by turn count and characters) and searches older eligible turns on demand through a bounded, read-only history search tool (`search_chat_history`) backed by `memlayers` L1 contentless FTS5 over the encrypted transcript. Rolling prose summaries are retired from live chat; legacy `conversation_summary` rows are dropped during the schema v7 -> v8 upgrade. Athlete memory ([D17](#d17-athlete-memory)) shares the `memlayers` storage and suppression boundary while keeping saved facts separate from raw transcript turns.

## D16. v0 release scope

The first tester release is v0. It needs:

1. The conditions in D14.
2. A minimal athlete memory, with longitudinal evaluations (D17).
3. Real-world metric verification (D18).
4. Docs that agree with the code and with each other.
5. A verified release build, a privacy audit, and a test on a clean Mac.

Nothing else joins v0 without maintainer approval. After v0, the order of work follows tester feedback. That work includes the data-ownership features (library browsing, saved answers, backup and restore, export, and a donation link), generated artifacts (D19), structured goals and athlete context (M2), evidence-backed recommendations (M3), and planning with approval and undo (M4). Routes and coordination stay hypotheses.

## D17. Athlete memory

Effortline keeps three kinds of context apart:

- **Training data:** what the athlete did, from Rust tools (`read_training_data`) and encrypted source activities.
- **The conversation (L2 + L1):** what the athlete and the agent said verbatim in `conversation_turns`, searched on demand via bounded `search_chat_history` (L1 contentless FTS5 over eligible encrypted turns, D15).
- **Athlete memory (L0):** a small, source-linked set of saved athlete facts and athlete-authored notes (`memlayers`), kept in the encrypted library (schema version 8).

Live architecture and package boundary:

- **`memlayers` is Effortline's sole live memory system** (replacing the retired rolling-summary and Markdown-memory paths). The `memlayers` crate stays inside the Effortline repository; the standalone public repository proposal is **closed** (in the cross-domain quote-history adoption evaluation `quote_adoption_holdout_v3`, neither `memlayers_llm_guarded` nor `memlayers_typed_projector` cleared the pre-frozen general-adoption bar over `rolling_summary + bounded_search`, whereas on Effortline's long athlete chats `memlayers` raised accuracy from `8/15` to `15/15` with zero privacy leaks).
- Existing schema v6/v7 libraries migrate atomically to schema v8 in one SQLite transaction: existing athlete memory wording is preserved verbatim as a pinned `athlete_notes` entry (`Authority::PINNED`), existing watermarks and metadata carry forward, existing turns are indexed in L1 FTS5, and the retired `conversation_summary` and `athlete_memory` tables are dropped. An interrupted migration rolls back cleanly to version 7.
- **Production update policy:** Automatic background L0 fact updates run **only** when the athlete has enabled an opt-in remote model (D13), at most once per conversation session (15 minutes idle, at launch/unlock with unread eligible turns, or every 12 unread turns), extracting structured fact deltas (`background`, `goal`, `schedule`, `fueling`, `health`) via closed JSON schema. With the free local model (Qwen3.5-4B), automatic background L0 writes remain **off** in v0: the athlete views, edits, and clears saved memory by hand under More > Memory, while bounded L1 `search_chat_history` and L0 reads run on both local and remote models. Enabling automatic local L0 writes is a separate policy decision from replacing the storage system.
- **Rust owns safety and provenance:** Rust owns event IDs (`turn:{index}`), source-date derivation from `conversation_turns`, lexical source verification, authority precedence (`Authority::PINNED` athlete edits and migrated wording cannot be overwritten by derived updates), revision-fenced optimistic commits (`Conflict` leaves unread turns untouched when the athlete edits concurrently), 3-failure batch skipping with explicit STALE cache signaling, and code-enforced Clear/Forget suppression (using `PRAGMA secure_delete = ON` with zero persisted tombstones).
- **Athlete controls:** Under More > Memory, the athlete can view, edit and save (up to 1,500 characters, pinned authority), and clear memory. Clearing memory purges all L0 facts, clears L1 FTS5, and suppresses pre-clear turns from model context across reopens and rebuilds while keeping the visible chat transcript intact.
- With a remote model (D13), L0 memory and any bounded `search_chat_history` excerpts read during a turn go to that provider as part of the conversation and tool results, and automatic L0 updates run there too. There is no new network data flow.
- Not in v0: embeddings, vector search, knowledge graphs, screens for structured goals, or automatic local background L0 writes. Structured goal screens stay in M2.
- Longitudinal evaluations remain a release requirement before v0 ships.

The design and evaluation plan are in [athlete memory](../engineering/athlete-memory.md) and [agent evaluations](../engineering/agent-evaluations.md).

## D18. Real-world metric verification

v0 must show that Effortline understands real activities, not only that it can read them. With real files from the supported devices and sports, the check compares Effortline's values with the file's own values, and with the provider's values where they are available. It covers distance, timer and elapsed time, average pace, heart rate and its coverage, elevation gain, sport and sub-sport, dates and time zones, and duplicate identity across import paths.

Effortline need not match a provider's own method exactly. Each difference is investigated, and an intended difference is documented. Private files stay outside Git. Each defect found gets a synthetic fixture and a test.

## D19. Generated artifacts

This is a direction for v1 and later, not v0. Chat stays the main way in, but replies may also make lasting, exportable artifacts: charts, tables, reports, training plans, and dashboards. Routes and GPX files come only if exploration is approved.

- The model chooses what to show. Rust tools supply the measured data. The app renders and exports a typed artifact specification. Model-written executable code is not the default.
- An artifact keeps its evidence, analysis versions, and the context that made it.
- Artifacts extend saved answers and investigations; they are not a second, overlapping system.
- Artifacts that refresh as activities sync are a hypothesis.

## D20. Harness structure follows the model

Harness structure has a goldilocks zone that moves as models improve. A rule that patched a gap in an older model becomes cost without benefit in a newer one. When the model changes, re-audit prompts, tool descriptions, and harness rules, and remove what no longer earns its place. Verification rituals, redundant intermediate review, reasoning scaffolds, fixed process steps, narrow overlapping tools, mandatory delegation, boosters, and hidden resource limits are out unless an evaluation on the current model shows they help. Measure a harness change with evaluations before and after, and compare score and cost, not score alone. Frontier-model lab guidance does not transfer to the local model by itself: a pattern that is dead weight on a frontier model may still be load-bearing on Qwen3.5-4B. Remove a rule only when the local evaluation shows no loss.
