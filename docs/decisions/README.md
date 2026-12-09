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

The app has one chat that continues across launches, saved in the encrypted library. When the history grows long, the model folds older turns into a running summary and keeps the newest turns word for word. Athlete memory ([D17](#d17-athlete-memory)) is separate from this summary.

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

- **Training data:** what the athlete did, from Rust tools and source activities.
- **The conversation:** what the athlete and the agent said, with its summary (D15).
- **Athlete memory:** a maintained picture of who the athlete is: background, goals, preferences, constraints, and current circumstances.

Requirements for v0:

- Memory is one short Markdown document in the encrypted library. The agent reads it with each turn. The athlete can view, edit, and clear it.
- With a remote model (D13), a model keeps memory up to date on its own, at most once per conversation session, never after every message. This is always on. With the free local model, memory changes only by hand in v0, because that model could not make reliable edits. The athlete's controls are viewing, editing, and clearing memory.
- An update makes targeted edits to lines of the document. It does not rewrite the whole document, because repeated rewrites slowly lose and distort facts.
- Memory is a consolidated picture, not a log. An update can add, refine, replace, resolve, or remove information, or change nothing. Related facts merge. A replaced or resolved fact does not stay active, so memory never says that the athlete is injured and recovered at the same time.
- Facts that change carry dates. Time makes a fact stale, not false: an injury is not healed and a race is not run only because time passed.
- Only the athlete's own statements become memory. Questions, hypotheticals, the agent's advice, and text inside activity files do not. Measured training data stays with the tools.
- Code owns storage, revisions, size limits, validation, and recovery. A failed update never damages memory. An update never overwrites a newer edit by the athlete. Old conversations never bring back what the athlete removed.
- Memory does not depend on the conversation summary.
- With a remote model (D13), memory goes to the same provider with each chat turn, and memory updates run there too. The app says so before the athlete turns a remote model on. There is no new data flow.
- Not in v0: embeddings, vector search, knowledge graphs, or screens for structured goals. Structured, versioned athlete context stays in M2.
- Longitudinal evaluations are a release requirement. They include a long simulation over months of conversations, with bars set before any measurement.

The design and its evaluation plan are in [athlete memory](../engineering/athlete-memory.md).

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
