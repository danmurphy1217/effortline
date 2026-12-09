# Architecture and product boundaries

Effortline keeps an athlete's training history on their device. The desktop app imports source files, calculates measures, and lets a local model explain evidence. This document defines the boundaries, including some for features that are not built yet. The [roadmap](../product/roadmap.md) tracks which planned features exist.

## Ownership

| Owner | May do | Must not do |
| --- | --- | --- |
| Portable Rust core | Parse source files, own canonical activity identity, store derived facts, run deterministic analysis, validate model tool requests, record evidence | Depend on Tauri, Keychain, AppKit, React, or OS-specific paths |
| Tauri desktop shell | Select files, access the OS secret store, manage the local model runtime, expose typed commands, package the app | Recalculate domain measures or create a second import path |
| React interface | Show import state, chat, evidence, errors, and backup controls | Read raw activity files or the database directly; treat model text as trusted HTML |

The target flow is `source file → validated importer → encrypted original + canonical record → versioned measures → typed tool results with evidence IDs → local model answer → saved answer`. A later provider adapter must enter at the validated importer. It cannot bypass identity, provenance, or error handling.

## Data and evidence

- The imported file is a source fact. Keep it immutable. A later correction must be a separate, versioned overlay.
- Canonical records are the single read path for activities. Derived measures can be rebuilt from original files. Record the version of every derivation.
- Only deterministic tool output may support a numeric claim. A citation must resolve to a source revision or an explicit missing-source state.
- A saved answer is a snapshot. New data may mark it stale, but must not rewrite the old answer without the athlete asking.
- If data are thin, corrupt, or from mixed sensors, show that limit. Do not present an invented label or cause as a measured fact; coaching may suggest one as an interpretation.

## Local security and portability

The app uses SQLCipher Community Edition for searchable records, an encrypted object store for source files, and a random library secret held by the macOS Keychain. A portable backup will use a user-set password. The core must request secrets through an interface; it must not know which OS store supplies them. Windows and Linux can later add adapters without replacing the importer, data model, or backup format.

The app may download the chosen model only after a clear user action. After installation, analysis runs locally. Do not add remote telemetry, silent update checks, or a remote inference fallback. Local diagnostic logs must pass the [pre-release gate](delivery.md#pre-release-gate).

## Trade-offs

The first app runs only on Apple Silicon macOS. This keeps packaging and quality checks small. The core stays platform-neutral, and CI builds and tests it on macOS, Windows, and Linux. Index only the fields that the toolset needs. Keeping encrypted original FIT files lets later tools replay them without a risky early schema expansion.

## Local agent boundaries

The agent is a useful, lively partner for questions about health, exercise, and training. It is not a general personal assistant ([D9](../decisions/README.md#d9-agent-scope)). Write prompts that are short, direct, and lively.

- **Free-form questions.** Users ask anything ([D7](../decisions/README.md#d7-free-form-questions)). Do not add a supported-question list, exact-phrase routing, or canned question flows. Make the model safe through its tools and evaluations, not by restricting what users ask.
- **A small toolset.** Capabilities are typed, reviewed, and registered in code. Prefer a new parameter to a new tool. Add a tool only when no existing tool can express the need. A new sport must not need a new tool ([D2](../decisions/README.md#d2-every-endurance-athlete)).
- **Coaching.** The model may coach and prescribe training. Plans work backwards from the athlete's goal and its date, starting from recent training. It may mention possible injuries or conditions, very cautiously and only as possibilities, and it encourages seeing a doctor. The app shows a clear no-liability statement before the first coaching reply ([D3](../decisions/README.md#d3-coaching-and-liability)). Every number about the athlete's data still comes from a tool, and every measured claim cites its source. Guidance numbers, such as a prescribed distance or grams of carbohydrate per hour, are allowed when framed as guidance.
- **No direct access.** The model must not write or run arbitrary code, read the database or filesystem directly, use the network, or silently change its own rules. This holds whichever harness runs the model ([D11](../decisions/README.md#d11-agent-harness)).
- **Later stages.** Saved personal skills may only combine approved tools, and they stay local, visible, and easy to edit or remove. User-created tools would need narrow capability grants, resource limits, data limits, and review and revocation by the athlete.

Local privacy, consent, and evidence provenance are implementation requirements; do not turn them into a long list of refusals in every prompt. Today, the agent has two typed read tools — `read_training_data` (D11) and bounded `search_chat_history` (D15, D17) — and cannot create or save skills. See the [local model guide](local-model.md) for the current runtime and its limits.

## Planned layers and boundaries

The [roadmap](../product/roadmap.md) tracks which parts of this section exist.

| Layer | Responsibility | Owner | Milestone |
| --- | --- | --- | --- |
| Ingestion | FIT for every sport (canonical sport from the FIT sport and sub-sport, raw codes, altitude, and the device's total ascent kept), Garmin or COROS export archives and folders, and Garmin Connect and COROS sync; later GPX; immutable originals, canonical IDs, duplicate checks, provenance; schema upgrades re-read the originals in one transaction | Core | v0 |
| Training engine | The toolset; versioned measures, comparability, load, evidence, uncertainty | Core | v0–M3 |
| Agent runtime | Local inference, harness, typed tool calls, action proposals, approvals, audit | Desktop runtime; core tool contracts | v0–M4 |
| Athlete model | v0: three-layer `memlayers` memory inside Effortline's encrypted library (schema 8, [D17](../decisions/README.md#d17-athlete-memory)): L2 encrypted transcript, L1 bounded contentless FTS5 search, and L0 source-linked facts + pinned athlete edits. M2: structured goal screens and observed-pattern overlays | Core (`memlayers` + `effortline-core`) | v0–M2 |
| Geospatial engine | Verified route geometry, elevation, terrain, conditions, source dates | Not assigned | M5 hypothesis |
| Social engine | Permissioned shared goals and coordination | Not assigned | M6 hypothesis |

These rules extend [Data and evidence](#data-and-evidence) to the later layers:

- Keep observations, interpretations, recommendations, proposed actions, and approved actions as distinct types. Label every inference as an inference.
- A model must not write training state, share private data, or supply elevation, weather, training measures, or safety guarantees.

### Toolset

The core's read functions live in `crates/effortline-core/src/toolset.rs` and `crates/effortline-core/src/memory_layers.rs`. The chat exposes them to the model as two small tools with closed, typed arguments in `apps/desktop/src-tauri/src/chat_tools.rs` (D11, D15, D17). The desktop layer turns dates into time bounds on the athlete's local calendar (the Mac's time zone; UTC in tests and evaluations), passes the core a local-clock function for month and day groups, maps source IDs to short aliases for the model, and formats results; the core owns every rule:

The model sees two tools: `read_training_data` (D11) and `search_chat_history` (D15, D17). On `read_training_data`, an `activities` read calls `read_activities`, which gives totals over every match, weekly volume, devices, and rows; each read also lists up to `limit` activities (0 to 20) through `list_activities`, each with its elevation gain, in the closed `order` the model chose (newest, most climbing, or longest), page by page. An `activity_detail` read calls `read_activity`. On `search_chat_history`, the model runs bounded read-only FTS5 searches over eligible earlier chat turns (max 2 calls per turn, 1,400-character response cap, newest-first excerpts with `turn:{index}` IDs and zero activity citations). The core functions below remain the building blocks.

- **Read activities:** every activity in a time range, of one sport when given, with each sport's totals, longest effort, medians, and elevation gain, the period of the same length before when asked for, and, for an empty range, the newest matches before it.
- **List activities:** order a read's activities newest first, by most climbing, or by longest distance, each with its elevation gain.
- **Read an activity:** find the activity that the model named by its date, sport, and start time (`find_activities`), then return one summary and bounded, downsampled samples with their coverage (`read_activity`).
- **Measures:** a read's totals for each sport come from one closed list (`Measure`): count, total distance, total duration, longest distance, longest duration, median pace, median heart rate (activities with at least 10 heart-rate samples), and total elevation gain (sum of rises between samples, no smoothing). Each value reports its coverage and cites the activities it used. A longest measure cites only the activity that set it. `change` gives the difference and percent change from the period before. A test pins every measure to `ANALYSIS_VERSION`, so a rule change must bump it.

Each tool rejects unknown fields and out-of-range limits, bounds its result, and reports missing values without estimating them. In M2 the athlete edits goals directly. Tools that let the model propose writes arrive in M4, with the consent model.

### Athlete context and memory

In v0, Effortline uses `memlayers` (kept inside this repository; standalone public repo proposal closed) as its sole live memory system inside the encrypted library (schema version 8, [D15](../decisions/README.md#d15-one-long-running-chat), [D17](../decisions/README.md#d17-athlete-memory)):

- **L2 (source of truth):** encrypted `conversation_turns` read zero-copy through `SqlEventLog`.
- **L1 (bounded search):** per-stream encrypted contentless FTS5 updated incrementally in the same transaction as `append_conversation_turns`, exposed to live chat through `search_chat_history` (closed typed arguments, no `limit` param, max 2 calls/turn, max 1,400 chars/response, newest-first excerpts).
- **L0 (saved athlete facts):** source-linked structured facts (`background`, `goal`, `schedule`, `fueling`, `health`) plus pinned `athlete_notes` (`Authority::PINNED`) preserving migrated v6/v7 wording and athlete edits from More > Memory.

Live chat keeps the newest eligible turns verbatim (no rolling summary) and injects L0 with explicit staleness banners when a refresh fails or derived facts lag. Under the v0 production update policy (D17), automatic background L0 updates run with an opt-in remote model (D13) once per conversation session; with the free local model, memory changes only by hand while bounded L1 search and L0 reads are always active. Clear/Forget is enforced in code across L0, L1, and model-facing L2 (`PRAGMA secure_delete = ON`, zero tombstones) while keeping visible chat turns intact.

The M2 direction: goals are structured, versioned records, not chat messages. Store explicit athlete statements apart from observed patterns and model inferences. Record the provenance, date, and confidence of each item. The athlete can correct or delete any item. These records must be part of backup, export, and deletion.

### Consent and permissions

The default is local and read-only. Five kinds of action need separate permission: local analysis, local writes, external lookups, provider writes, and sharing. A proposed action shows a diff, its evidence, and its trade-offs. The athlete approves it before anything changes. A rejection leaves state unchanged. A retry must not repeat a write. Each approved change is recorded in an audit trail. A write that the athlete starts directly, such as saving an answer or deleting data, needs no proposal step. Writes that the model proposes arrive in M4. External lookups, provider writes, and sharing each need a decision under [D1](../decisions/README.md#d1-local-first-floor).

### Local-first floor

Local-first is permanent ([D1](../decisions/README.md#d1-local-first-floor)): the app works offline and needs no account. Athlete data leaves the Mac only through a feature that the athlete turns on and that says what it sends. Today, the network transfers are the model download that the athlete starts; the opt-in remote model with the athlete's own key ([D13](../decisions/README.md#d13-optional-remote-model-with-the-athletes-own-key)), which sends each chat turn's conversation and tool results to that provider; and Garmin Connect and COROS sync ([D14](../decisions/README.md#d14-first-tester-build)), which sends each login only to its own service. **Get help** opens an email draft in the athlete's own mail app; Effortline sends nothing itself. A later donation link will open the browser only when the athlete selects it ([D6](../decisions/README.md#d6-free-with-donations)). Each new network data flow needs its own decision. Development-only evaluation judges may receive synthetic data ([D10](../decisions/README.md#d10-evaluation-grading)); athlete data never leaves the device for evaluation.

## Related

- [Product vision](../product/vision.md), [roadmap](../product/roadmap.md), and [decision log](../decisions/README.md)
- [Testing strategy](testing.md)
- [How to make a safe change](delivery.md)
- [Project status and setup](../../README.md)
- [Local model choice and safety boundary](local-model.md)

## Current desktop save boundary

The desktop shell retains at most one FIT preview, bounded by the core file-size limit. It keeps the validated source bytes in memory and returns a random preview ID with the summary. The version-1 save command accepts that ID and a request version. It cannot accept a filesystem path, file contents, or a secret. Choosing another file or cancelling clears the previous preview. The shell serializes preview and save operations; blocking file, Keychain, and database work runs outside the UI thread.

The library lives in the app's local data directory under `library/`. The macOS adapter uses the default Keychain with service `com.danmurphy.effortline.library.v1` and account `primary`. It adds a random 32-byte key only if no key or library exists. A duplicate Keychain insertion retrieves the existing key. Denied access, malformed keys, and missing keys for existing libraries fail without replacing the secret. The core receives it through `LibrarySecretProvider`. The adapter refuses to read the key until the person unlocks the app with Touch ID or the Mac password, once per launch ([D12](../decisions/README.md#d12-app-lock)).

The macOS-only [`security-framework`](https://docs.rs/security-framework/3.7.0/security_framework/) dependency provides native Keychain calls under MIT or Apache-2.0. Default features are disabled. This avoids custom unsafe OS bindings and adds no network access. Keychain reads and writes are confined to the desktop adapter. The athlete's optional OpenAI and Anthropic API keys (D13) are Keychain items (services `com.danmurphy.effortline.openai.v1` and `com.danmurphy.effortline.anthropic.v1`), read only after unlock; the non-secret choice of model is `remote-model.json` in the app's local data directory. The macOS-only `objc2-local-authentication` bindings (with `objc2`, `objc2-foundation`, and `block2`, already in the tree through Tauri; MIT, Zlib, or Apache-2.0) show the system Touch ID sheet for the app lock; they add no network access. The linked system framework adds no separately bundled runtime. Core encryption and SQLCipher dependencies remain platform-neutral; cross-platform storage and signed-app Keychain behavior still require release validation.

Save progress uses a versioned Tauri channel. The core reports fixed storage stages and elapsed durations through a callback; it has no UI or OS dependency. Tauri maps secret access to the Keychain stage. Progress carries no activity bytes, paths, or secret values. A closed progress channel does not abort an in-flight durable save. The single-preview flow marks the activity saved only after its command response; batch mode reports each file outcome only after that file's save result returns.

### Batch FIT import

The desktop shell offers a separate native multi-file picker for up to 32 FIT files per batch. It reads and imports files serially, with one source byte buffer and one canonical importer operation at a time. Each file is capped by the core 16 MiB limit. The source path is opened read-only, and the exact bytes read are encrypted as the immutable original. No source file is moved, changed, or removed. Progress reports the current filename in the UI, save stages and sample counts, and one outcome per selection. The UI shows a batch bar from completed file outcomes and a sample bar from the core's actual row count; other stages use an indeterminate activity bar because they do not report fractional progress. Local diagnostics record only batch counts, fixed save stages, result states, and stable error codes; they do not record filenames or paths.

Batch cancel is cooperative between files. The active file completes its durable save or failure result; the remaining selected files are marked not imported. Cancel in the native picker selects no files and makes no changes. A retry can select the same files: source identity and the library's verified duplicate check return **Already in your library** for prior successes. A batch-level Keychain or library failure stops further storage attempts to avoid repeated prompts or scans; each unprocessed item receives a not-imported result with the stopping error.

This batch adapter accepts local paths and shows basenames. A basename does not identify a folder or provider source. Export import (`export_import.rs`: a Garmin or COROS zip archive or the folder it unzips to, walked by `effortline_core::bulk_export`) and provider sync (`service_sync.rs`) save each FIT file through the same `save_bytes_in_session` path, so there is still one canonical importer. An export can hold thousands of files, so its progress and result are counts.

### Secure storage and service sync

Secure storage (`secure_storage.rs`; the onboarding in `Onboarding.tsx` and the Sources menu in `Sources.tsx`) keeps the athlete's Garmin Connect and COROS logins in the macOS Keychain, one item per service. A login goes to Rust once, when it is saved, and is sent only to its own service; it never reaches the model or crosses IPC again. COROS (`coros.rs`) signs in through Training Hub's private web API, lists activities since the last sync, and downloads each original FIT file. `service_sync.rs` imports each file through `save_bytes_in_session`, the same path as batch import, so a file already saved is skipped; it holds the library only while one file saves, so the chat can read it during a sync, and it records only the last synced day. Garmin Connect signs in through its website, so `garmin.rs` opens Garmin Connect in its own window with a separate cookie store and no access to app commands, fills in the saved login on Garmin's sign-in page only, and keeps the window on Garmin's domains; it shows the window only when Garmin asks for more, such as a two-factor code. To sync, a script in a hidden Garmin window calls the endpoints Garmin Connect's own pages call (`/gc-api/activitylist-service/...` and `/gc-api/download-service/files/activity/{id}`, with the page's CSRF token) and hands each original zip back as a browser download. The app accepts only downloads from Garmin Connect named with that sync's random tag, so the window still cannot call the app. `effortline_core::fit_archive` reads the FIT files out of each zip, with every offset and size checked, and each goes through the same import. See [D14](../decisions/README.md#d14-first-tester-build).

### Library session and recovery

Tauri retains one `ActivityLibrary` behind a mutex after the first successful lookup of an existing library or successful save. It holds the core's exclusive library lock for that session. Subsequent saves reuse the connection and derived encryption keys; they do not reload Keychain or repeat the full object recovery scan. The core still owns recovery. A storage failure drops the connection and lock, so the next attempt opens and recovers again. A FIT parse failure happens before mutation and keeps a healthy session for the next batch member. Every new app process also opens and recovers before writing. There is no persistent flag that skips recovery after a crash. File sync and database commit ordering are unchanged.

The library remains unlocked until the app fully quits or a storage operation fails. Locking Keychain after the first unlock does not revoke this in-memory library session. Quit the app before testing Keychain denial, moving the library, or changing its key. A second app process cannot open the same locked library.

### Local diagnostics

The desktop shell owns device-local diagnostics. Startup, preview results, save stages, sample counts, elapsed durations, library reuse, investigation stage markers, and stable error codes use a typed allowlist. Investigation markers cover library open/recovery, activity analysis, model verification, model load, and local inference. Logs never accept arbitrary strings from imported files or raw error messages. They exclude activity contents, filenames, paths, source hashes, notes, routes, prompts, model output, and secrets. The portable core only emits progress through its callback.

Logs stay on the device. There is no telemetry SDK, upload, remote endpoint, or stable user identifier. Sharing a log is an explicit user action. A bounded background queue decouples log writes from the UI and storage. Rotation retains two files up to 1 MiB each; a separate lock serializes log writes across processes. On macOS, the log directory is mode 0700 and files are mode 0600. These are plaintext diagnostics, not encrypted activity records. Queue drops are counted in the next record. Disk errors stop the logger and emit a fixed stderr message without failing a save. Abrupt process exit can lose queued records; this is a diagnostic aid, not an audit journal.

### Saved status in the preview

The UI no longer offers the single-file preview (2026-11-12). Its commands remain registered until a follow-up removes them; this section describes them until then.

Once the summary is ready, the UI calls `check_preview_in_library` with the retained preview ID and version. The shell uses the canonical source identity retained with those exact bytes. The core performs an indexed lookup and authenticates only the matched original, without loading sample rows. A missing library returns not-present without creating storage or accessing Keychain. An existing library may need a Keychain prompt during preview; a successful check reuses the same locked session for later checks and saves.

While checking, the preview has no Save action. A confirmed match shows **Already in your library** immediately. Lookup errors leave the saved status unknown and offer **Check library again**. The UI offers Save only after a not-present result. The save command still deduplicates atomically for other clients or retries. Library-check start, progress, and result events use the same local diagnostic safeguards.

### Chat-led training investigation

This section describes the current chat. Its two read tools are `read_training_data` (see [Toolset](#toolset)) and `search_chat_history` (bounded L1 search over eligible earlier chat turns, D15/D17).

The chat accepts free-form messages. It does not route exact questions or use canned question flows. There is one long-running conversation, saved turn by turn in the encrypted library (`effortline_core::conversation`). `chat_memory.rs` gives the model the newest eligible turns verbatim (bounded by `VIEW_TURNS` and `VIEW_CHARS`), while `memlayers` provides bounded L1 search over older eligible turns and L0 saved athlete facts (D15, D17; rolling prose compaction is retired). The local model sees the registered Rust tools in its own chat format, may call them, and replies in free text ([D11](../decisions/README.md#d11-agent-harness)). The model cannot create tools or read storage. New tools require a code change and a typed contract.

The legacy `investigate_recent_running` command is still registered, but the UI no longer calls it and the chat does not offer it as a tool. It compares recent running. This version-1 Tauri command calls the Rust core; React does not read library files or calculate measures. The core selects at most the six newest records with running sport, positive recorded distance, and positive duration. Ordering is by activity start time, then source hash for stable ties. It compares the median per-run pace from the newest three with the median from the three before them. Pace uses recorded session distance and the session's timer time, which leaves out pauses as the watch does; a file without timer time uses elapsed time. Every tool times activities the same way (analysis version 2, library schema 8). A negative percentage means the recent median pace is faster.

Each run in both periods is cited by the SHA-256 identity of its exact source bytes. Before returning evidence, the core authenticates the encrypted original and loads the canonical samples. A comparison needs all six eligible runs; otherwise the tool returns the number found and the six-run minimum. If the two periods share the same start timestamp at their boundary, the tool returns an ambiguity result instead of assigning a tied run to either period. Heart-rate results are separate from pace: every run in both groups must have at least 10 heart-rate samples and at least 50% sample coverage. If any run misses that threshold, the result states the qualified-run counts and omits the heart-rate comparison. No missing value is estimated. The desktop passes only a closed, typed projection of tool results to the local model. Rust remains the owner of calculations, source aliases, citations, and claim checks. Insufficient-data results stay deterministic. Invalid model replies use a Rust summary of the measured result.
