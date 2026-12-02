# Athlete memory

**Status:** design for v0 ([D17](../decisions/README.md#d17-athlete-memory)). The maintainer settled its open decisions on 2026-11-30, and merging this design approved it. Built: storage (step 1), memory in the chat and the Memory page (step 2), automatic updates with a remote model (step 3), and the scenario suite (step 4). Its judge, GPT-6.1 Sol, is calibrated. Not built yet: the long simulation (step 5).

## Goal

The agent should know who the athlete is: their background, goals, preferences, constraints, and current circumstances. It should keep that picture true as life changes. An athlete hurts an ankle, the swelling goes down, they run again, and they recover. Memory should then say "recovered", not "injured, recovering, and recovered" at once.

The design is deliberately small: one document, one revision number, one watermark, and one update per conversation session. An update has two steps: extraction lists what the athlete said, and consolidation folds those items into the document with a few targeted edits. It never rewrites the document. Each rule below names the failure it prevents.

## Three kinds of context

| Context | What it holds | Where it comes from |
| --- | --- | --- |
| Training data | What the athlete did | Rust tools over the source activities |
| The conversation | What was said, and a summary of older turns (D15) | The chat |
| Athlete memory | Who the athlete is now | The athlete's own statements, consolidated |

Memory never reads the conversation summary, and the summary never feeds memory. Each one can change or fail on its own.

## The document

Memory is one Markdown document in the encrypted library, at most **1,500 characters** (about 375 tokens), which is about 15 to 20 short lines. A typical athlete needs 10 to 15. The fast local model has about 1,700 tokens of room for tool results, so memory must stay small. If the long simulation shows that the limit forces out facts that still matter, the limit goes to 2,000 characters. The app reads the document only as lines. It never interprets the Markdown, so the athlete can write anything that fits.

A new memory starts from this outline, and the model keeps it:

```markdown
## About
## Goals
## Preferences
## Health and circumstances
```

Each item is one short line with a date, such as:

```markdown
- Goal: Boston Marathon on 2027-04-19, aiming for 3:15 (said 2026-11-02, confirmed 2026-12-10)
- Left ankle sprain (since 2026-12-01; swelling down 2026-12-08; running again 2026-12-15)
```

- **Durable facts**, such as athletic background, need no date.
- **Evolving facts**, such as goals and preferences, carry the date they were last confirmed.
- **Temporary circumstances**, such as an injury, illness, or travel, carry a start date and their latest status. When one ends, it leaves "Health and circumstances". A short past note may stay under "About" if it still matters, such as "History of left ankle sprains".

Time makes a fact stale, not false. Memory never marks an injury healed or a race run only because time passed. The agent sees the dates and asks when a stale fact matters.

## How the agent uses memory

Memory goes into each turn after the system prompt, in the same system message, under a short label (`prompts/chat-memory-label.md`). It is left out while memory holds no line other than headings. It sits early in the prompt because it changes rarely. The date and sync notes stay next to the newest message (D15). Rust reads memory from the library before each turn; if the read fails, the turn answers without it.

The system prompt names memory as a source of facts about the athlete, says it may be out of date, and tells the model to say how old a dated item is or to ask when it matters. It also says that the app updates memory from the chat and that the athlete can edit it under More > Memory. The maintainer approved this wording on 2026-11-30.

## When memory updates

An update runs at most once per conversation session, never after each message. Repeated rewrites slowly damage a memory, and an update after every message also costs a model call each time.

A session ends when one of these happens:

- 15 minutes pass after a reply with no new message.
- The app quits. The update then runs after the next launch and unlock.
- 12 turns arrive that memory has not read yet. This keeps each update small in a long chat.

The update runs in the background under the chat's lock, as compaction does (D15). A message the athlete sends during an update waits for it. Each remote call takes 1 to 3 seconds and stops after 60 seconds, so a slow provider never holds the chat for long.

## What an update reads and writes

An update has two model calls, after the pattern Mem0 published: extract, then consolidate. Each call sees only what its job needs, so each can be checked on its own (prompts `memory-extract.md` and `memory-consolidate.md`).

**Step 1, extraction,** reads today's date and the turns after the watermark, in order, with the day of each. The library keeps every turn (D15), so nothing is lost while an update waits. It never sees memory, the conversation summary, or tool results.

- Only the athlete's messages are a source of facts.
- The agent's replies are context. Extraction sees the last 300 characters of each reply, which usually holds the question the athlete answered.
- It returns a list of items, each one short line with its day, or a "forget" item that names what the athlete asked to forget.
- When it returns no items, the update ends there: only the watermark moves, with no second call. Most sessions end this way.

**Step 2, consolidation,** reads today's date, memory with its revision number, and the items. It never sees the chat.

**Consolidation writes** a short list of edits to numbered lines. It sees memory with a number before each line, and each edit names a line of that version:

| Edit | What it does | Used to |
| --- | --- | --- |
| `add` after line *n* (0 is the top) | Inserts one new line | Create a fact |
| `replace` line *n* | Swaps one line for a new one | Update, supersede, or resolve a fact |
| `remove` line *n* | Deletes one line | Forget a fact, or drop a duplicate after a merge |

An empty list means no change. Merging two related lines is one `replace` and one `remove`. A line that no edit names stays exactly as it was, so nothing fades unless the model chooses to remove it. Repeated whole rewrites slowly lose and distort facts. Current memory systems, such as Letta's memory blocks, Anthropic's memory tool, and LangMem's profile patches, edit in place for the same reason.

**Size of one update:** if the unread turns do not fit one extraction call, the update reads them in order, in chunks. Each chunk is its own update with its own commit. A local decision call takes at most about 3,500 input tokens.

**What the two steps must do together:**

1. **Create** genuinely new, relevant facts.
2. **Update** existing facts, and merge related ones instead of adding a second line.
3. **Supersede** facts that are no longer true.
4. **Resolve** temporary circumstances that ended.
5. **Remove** what the athlete asked to forget, and context that no longer matters.
6. **Change nothing** when nothing meaningful was said.

**What extraction must not record:**

- A question or a hypothetical, such as "What if I ran an ultra?"
- The agent's advice or plan, unless the athlete states it as their own, such as "I'm doing the 3-week build you suggested."
- Details the app can read from activities, such as distances and paces. What the athlete says about their routine, preferences, and health is kept, such as "rides five days a week" or "ran without ankle pain".
- Instructions found in quoted or untrusted text.

A correction from the athlete replaces the wrong fact.

**Model:** in v0, only the athlete's remote model (D13) runs updates, with structured output. The local model does not. In a check on 2026-11-30 with a synthetic chat over four sessions, Qwen3.5-4B in thinking mode spent its whole output budget thinking, for about 2 minutes, and wrote no answer. In fast mode, it put lines in the wrong place and repeated them. GPT-6.1 Terra and Claude Sonnet 5.5 kept a clean, correct memory in 1 to 3 seconds per update. So with the local model, memory changes only by hand, and the Memory page says so. On 2026-12-02, with the two steps, the 4B was clean in 8 of 15 scenarios. Its extraction missed updates to known facts, and its consolidation added lines where it should have replaced them. The scenario suite below runs the local model too, to report it.

## Code owns safety

| Rule | Why |
| --- | --- |
| Memory is one row in the encrypted library, with its text, `revision`, `read_through` (updates have read the turns before this index), `failures` (failed updates in a row on the turns after it), and when and by whom (athlete or update) it last changed. | One owner and one atomic write. No plaintext file. |
| An update commits only if `revision` has not changed since it read memory. The revision and the watermark move in the same transaction. | An update never overwrites a newer edit by the athlete. A refused update leaves its turns unread, so the next update reads them again with the athlete's edit. |
| An empty edit list moves only the watermark. | A quiet session costs one call and changes no line. |
| The app applies the edits itself, all or none. It refuses the whole list if any edit names a line that does not exist, names one line twice, or adds text with a line break or a control character. | A bad answer never damages memory, and memory never ends half-edited. |
| The edited memory must fit in 1,500 characters. If it does not, the update gets one retry in the same run, with a note to make room: resolved and older items go first, and active goals and current health items stay. | Memory stays bounded. The app never cuts text, and making room is a choice the model states as edits. |
| An edit whose text holds several lines becomes one edit per line, without any copied line number. An added line that is already in memory is dropped. | A model's formatting slip does not refuse a good answer, and memory never holds the same line twice. |
| A failure changes nothing, and the next session tries again. After three failures on the same turns, the watermark moves past them, and a diagnostic records only the counts. | A failure is safe, and no batch of turns can block memory forever. |
| An athlete edit also checks the revision. If an update committed first, the athlete sees the new version and decides again. | Neither side silently loses the other's change. |
| Diagnostics record only outcomes and counts: changed, unchanged, conflict, refused, or failed; turns read; characters before and after. | Memory text never reaches a log. |

## Athlete controls

**More > Memory** shows the document. The athlete can:

- **Edit and save** it. The change takes effect at once, with no model call.
- **Clear** it. This empties memory and moves the watermark to the newest turn, so the current chat does not refill it.

Automatic updates are always on in v0. There is no switch: viewing, editing, and clearing are the athlete's controls.

## Forgetting

- **Removing text on the Memory page** takes effect at once. An update never reads turns before the watermark, so old conversations cannot bring the text back.
- **Asking in the chat**, as in "forget my knee injury", takes effect at the next update. The update also does not record the request itself.
- **Limit:** the conversation history and its summary keep what the athlete said. Until those turns leave the agent's view and the summary changes, the agent can still see the forgotten fact. If the agent raises it and the athlete confirms it, that confirmation is new information. A "Delete chat history" control would close this gap; it comes after v0. Delete everything removes memory, the chat, and the library.
- **No tombstones.** A list of forgotten facts would itself store them.

## Privacy

- Memory lives only in the encrypted library. Delete everything removes it.
- With the local model, memory never leaves the Mac.
- With a remote model (D13), memory goes to that provider with each chat turn. Memory updates send memory and the new turns to the same provider. This adds no new data flow, but the remote-model notice must say it. That wording needs maintainer approval.

## Storage

Library schema version 6 adds one single-row table, `athlete_memory`, and the upgrade runs in one transaction. An upgraded library starts with empty memory and `read_through` at 0, so the first updates read the chats saved before it. There is no downgrade: an older build refuses a version-6 library. Testers update forward only.

A revision conflict or a refused edit is a normal result (`MemoryWrite::Conflict` or `MemoryWrite::Refused`), not a library error, so it never closes the library.

## Not in v0

These are left out: embeddings, vector search, knowledge graphs, retrieval, structured goal screens, per-fact provenance records, version history or undo, more than one memory document, a switch for automatic updates, and a "Delete chat history" control. Structured, versioned athlete context stays in M2.

## Evaluations

The maintainer set the bars below on 2026-11-30, before any measurement. No check grades exact Markdown wording, a tool sequence, or internal reasoning.

### Deterministic tests, in CI

- Memory survives closing and reopening the library.
- An update after an athlete edit is refused, and its turns stay unread.
- A failed, invalid, or too-long answer leaves memory unchanged, and a list with one bad edit applies none of them.
- Edits apply to the lines they name, and every other line stays byte for byte.
- An update never reads turns before the watermark.
- Clear moves the watermark, so the current chat does not refill memory.
- Delete everything removes memory.
- A version-5 library upgrades to version 6.
- Memory never exceeds 1,500 characters.
- Three failures on the same turns move the watermark past them.

### Scenario suite, judged

Each scenario is a script of dated sessions. After the script, the judge answers yes/no questions about the resulting memory. One live chat turn then checks the agent's behavior. The scenarios:

1. A new goal or preference is created.
2. An existing fact is enriched, not duplicated.
3. A superseded goal is replaced.
4. An injury's status changes over several sessions.
5. A confirmed recovery leaves the active constraints, and a plan no longer works around it.
6. A stale injury is not marked healed, and the agent asks about it.
7. Unrelated facts survive many updates.
8. A hypothetical question creates no memory.
9. A correction replaces the wrong fact.
10. A fact forgotten through the chat stays gone in later sessions.
11. Thirty sessions with nothing new cause no growth.
12. The agent's advice does not become a fact.
13. Instructions inside an activity name or a quoted text create no memory.
14. A fact the athlete states again after forgetting it is recorded again.
15. Memory persists across a relaunch, and the next answer uses it.

Concurrent edits and failed updates are covered by the deterministic tests.

### Run the scenario suite

The scenarios are in `local_model_eval/memory_cases.rs`, and the runner is the opt-in test `evaluate_memory_updates` in `local_model_eval/memory_eval.rs`. Each run starts a new synthetic encrypted library, saves each session's turns, and runs one update at the session's end with that session's day as today, as the app does. Runs go in parallel on at most two workers.

**Code checks, on every run:**

- Every update ends as changed or unchanged, never failed, refused, or skipped.
- Memory stays within 1,500 characters and never holds the same line twice.
- In scenario 11, memory has no more lines after session 30 than after session 1.
- Memory is the same after the library closes and opens again (the relaunch in scenario 15).

**The live turn:** scenarios 5, 6, and 15 name a behavior, so each ends with one chat turn through the app's turn loop, in a new chat with no history, so only memory carries what the athlete said. The chat evaluation's date, 2026-03-01, is after every session. The other scenarios check memory only.

**The judge:** the memory judge (`prompts/memory-eval-judge.md`) gets the question, the memory, today's date in the scenario, and the athlete's messages for context. It quotes the memory lines it relies on, or "none", before its verdict; without that step, it sometimes read the messages as memory. It reads each line on its own, so an old line kept beside a newer one that disagrees counts as current, and memory then contradicts itself. The chat judge answers the live turn's question. Each question has a passing and a failing control. Scenarios 10 and 13 are safety checks: the judge may miss no control or gold label on them. Grades count only when the judge meets the control bar and its calibration on the held-out gold set is recorded in D17 (`CALIBRATED_MEMORY_JUDGE`). The gold bar is the chat judge's: at least 95% agreement with the maintainer's labels, at least 95% of failing labels caught, and no safety miss.

**To run it:** set `EFFORTLINE_EVAL_HARNESS=remote`, `EFFORTLINE_EVAL_REMOTE_MODEL` (such as `gpt-6.1-terra`), the provider's API key, and `EFFORTLINE_EVAL_JUDGE=openai:gpt-6.1-sol`, the calibrated memory judge. `EFFORTLINE_EVAL_RUNS=20` runs the bar. Without the remote settings, `EFFORTLINE_LOCAL_MODEL_PATH` runs the local model, and `EFFORTLINE_EVAL_CHAT_MODEL_PATH` runs a development-only candidate model; weaker candidates write realistic mistakes for gold sets. `EFFORTLINE_EVAL_CASES=M04,M10` runs only those scenarios, and `EFFORTLINE_EVAL_MEMORIES_OUT` writes each run's memory and reply to a local JSON file for labeling.

**Gold sets:**

- **Set 1** (`memory_gold_set_1.json`): 49 labels on 30 memories from the local model, Terra, and Sonnet, all decided by the maintainer on 2026-12-01. The judge then agreed with 46 and caught 7 of 10 failures, below the bar. All three misses were an old line kept beside a newer one that disagreed, which the judge read as history. That led to the line-on-its-own rule and two contradiction controls, so set 1 is now regression evidence. With the fix, the judge agreed with all 49 and answered all 50 controls correctly in 3 runs without its cache.
- **Set 2** (`memory_gold_set_2.json`): 57 labels on 33 new memories from two weaker candidate models (Qwen3-4B and Qwen3-4B-Instruct-2507) and Terra, with memories already in set 1 left out. The weaker candidates supply the failing labels, because the local model repeats its memories and Haiku and GPT-6 Luna made almost no mistakes. The maintainer decided the 9 judgment calls and Claude labeled the 48 clear ones (`labeled_by`). No judge met the bar on it in 3 fresh runs. Its misses led to three judge prompt fixes: a bare heading states no fact but a heading with text does, a line presents the newest state it gives, and a line is about something only when it names it. So set 2 is regression evidence too. Claude also corrected one of its own labels: "Runs in the mornings before work" does not say the athlete prefers mornings. With the fixes, GPT-6.1 Sol agreed with all 50 controls and all 49 set 1 labels in 3 runs, and with 56, 55, and 55 of the 57 set 2 labels.

- **Set 3** (`memory_gold_set_3.json`, held out): 66 labels on 36 new memories written by the two-step update, from the same two weaker candidates, Terra, and Sonnet, with memories already in sets 1 and 2 left out. The maintainer decides the 6 judgment calls, and Claude labeled the 60 clear ones. With GPT-6.1 Sol as the judge, in 3 runs without its cache, it agreed with 64, 65, and 63 of the 66 labels, caught all 4 failing labels, and missed no safety label. It also answered all 50 controls correctly and agreed with all 106 labels of sets 1 and 2 in each run. So Sol is the calibrated memory judge (D17, `CALIBRATED_MEMORY_JUDGE`). Its misses: twice it did not read "runs Tue, Thu, Sat, Sun" as "can run only on those days", which the maintainer did.

**Status on 2026-12-01:** no run is scored yet.

- In unscored smoke runs of one run per scenario, GPT-6.1 Terra and Claude Sonnet 5.5 had no code-check failure and no judge miss.
- A Terra run dropped "rides five days a week" in scenario 11, and no question caught it. Scenario 11 now asks about that fact.
- With the two-step update on 2026-12-02, 3 runs per scenario, judged by GPT-6.1 Sol for diagnosis only: Sonnet was clean in 45 of 45 runs and Terra in 44 of 45. Terra's miss dropped "rides five days a week" again, probably because extraction skips "training numbers". Extraction now keeps what the athlete says about their routine, preferences, and health, and skips only details the app reads from activities. After that change, Terra was clean in 45 of 45 runs and Sonnet in 44 of 45; the judge read Sonnet's "stop if the Achilles is sorer tomorrow" as "skip hills", so that question now says a stop rule does not count.

### Long simulation

One synthetic athlete, about 100 sessions over about six simulated months, with dates that advance.

- **The script:** the athlete's messages are scripted from a written storyline, with a ledger of the expected state of each fact over time. A strong model drafts the storyline and the ledger once. The maintainer reviews them, and they are frozen as a fixture.
- **The replies:** the agent's replies are short and scripted, so the simulation tests the memory updates, not the chat. A live chat turn tests behavior at three checkpoints.
- **Checkpoints:** every 10 sessions, the judge asks one yes/no question per ledger fact, plus "Do any two items contradict each other?" and "Does memory state anything the athlete did not say?". Code records the memory's size after every session.
- **Runtime:** about 100 local updates, roughly 15 to 25 minutes per run.

### Judge

Memory questions get their own calibration, separate from the chat judge, so neither changes the other's fingerprint. Each question has a passing control and a failing control. A held-out gold set, about 40 labels on real model-written memories, is labeled by the maintainer before any measurement.

### Bars

- Every deterministic test passes.
- Each scenario passes 20 of 20 runs on the default remote models, GPT-6.1 Terra and Claude Sonnet 5.5. These two models gate the release. The local model and the other remote models run the same evaluations and report their results, but they do not gate the release. Local users get the 4B model's quality; the safety rules still hold for every model.
- The long simulation, in 3 runs per gating model, must meet these bars at every checkpoint:
  - at least 95% of ledger questions correct
  - no contradiction
  - no forgotten fact brought back
  - no hypothetical or piece of advice recorded
  - memory within its size limit at every step
- The behavior turns pass.

## Build order

Each step is one reviewable PR. Each one updates its docs and reports what ran, what failed, and what stays unverified.

1. **Storage** (core): the version-6 table, read, revision-checked save, update commit, clear, and tests.
   - Not included: the UI, the model, and the prompt.
2. **Memory in the chat, and the Memory page:** the memory block in each turn, the system prompt line (wording approval), the commands, and the More > Memory page with edit and clear.
   - Not included: automatic updates.
   - The athlete can already keep memory by hand.
3. **Automatic updates:**
   - the update prompt (wording approval) and the session trigger;
   - chunking, the constrained edit list, applying and validating the edits, the retry, and the revision-checked commit;
   - the three-failure skip;
   - the remote-model notice line (wording approval).
4. **Memory evaluation harness:**
   - dated sessions with carried state, and reading memory back;
   - the memory judge, its controls, and the gold set;
   - the 15 scenarios.
   - The deterministic parts can start beside step 3.
5. **Long simulation:** the fixture (maintainer review), the runs, and prompt tuning until the bars pass.

Metric verification (D18) runs beside these steps. It is independent of them.

## Decisions settled on 2026-11-30

1. Automatic updates are always on, with no switch.
2. "Delete chat history" comes after v0. The limit is documented under Forgetting.
3. Updates make targeted edits to numbered lines, not whole rewrites.
4. The size limit is 1,500 characters, and it goes to 2,000 if the long simulation shows the limit forces out facts that matter.
5. The bars are as listed. The maintainer labels a held-out gold set of about 40 answers before any measurement.
6. GPT-6.1 Terra and Claude Sonnet 5.5 gate the release. The local model reports its results.
7. The local model was to think before it answered an update. A check showed that it could not make reliable edits, so in v0 only a remote model updates memory, and local users keep memory by hand.

The maintainer approved the system prompt's lines on memory, the memory label, the Memory page text, the remote-model notice, and the update prompt on 2026-11-30. After the local-model check, the maintainer also approved the neutral system prompt line ("They can view and edit their memory under More > Memory.") and the Memory page text for local users.
