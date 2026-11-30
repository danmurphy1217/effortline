# Athlete memory

**Status:** proposed design for v0 ([D17](../decisions/README.md#d17-athlete-memory)). It waits for maintainer approval. Nothing here is built yet.

## Goal

The agent should know who the athlete is: their background, goals, preferences, constraints, and current circumstances. It should keep that picture true as life changes. An athlete hurts an ankle, the swelling goes down, they run again, and they recover. Memory should then say "recovered", not "injured, recovering, and recovered" at once.

The design is deliberately small: one document, one revision number, one watermark, and one update step per conversation session. Each rule below names the failure it prevents.

## Three kinds of context

| Context | What it holds | Where it comes from |
| --- | --- | --- |
| Training data | What the athlete did | Rust tools over the source activities |
| The conversation | What was said, and a summary of older turns (D15) | The chat |
| Athlete memory | Who the athlete is now | The athlete's own statements, consolidated |

Memory never reads the conversation summary, and the summary never feeds memory. Each one can change or fail on its own.

## The document

Memory is one Markdown document in the encrypted library, at most **1,500 characters** (about 375 tokens). The fast local model has about 1,700 tokens of room for tool results, so memory must stay small. The app never parses the Markdown. It only bounds and validates it, so the athlete can write anything that fits.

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

Memory goes into each turn as its own block after the system prompt, with a short label: what the athlete has told you before, that it may be out of date, and that the dates show when each item was last confirmed. It sits early in the prompt because it changes rarely. The date and sync notes stay next to the newest message (D15).

The system prompt's rule on facts changes from "only from the conversation or a tool result" to include memory. That change needs maintainer approval of its wording.

## When memory updates

An update runs at most once per conversation session, never after each message. Repeated rewrites slowly damage a memory, and an update after every message also costs a model call each time.

A session ends when one of these happens:

- 15 minutes pass after a reply with no new message.
- The app quits. The update then runs after the next launch and unlock.
- 12 turns arrive that memory has not read yet. This keeps each update small in a long chat.

The update runs in the background under the chat's lock, as compaction does (D15). A message the athlete sends during an update waits for it. A local update takes a few seconds. An update stops after 60 seconds and counts as a failure, so a slow provider never holds the chat for long.

## What an update reads and writes

**It reads:**

- The current memory and its revision number.
- The turns after the watermark, in order, with the day of each. The library keeps every turn (D15), so nothing is lost while an update waits.
- Today's date.

**What it takes from the turns:**

- Only the athlete's messages are a source of facts.
- The agent's replies are context. An update sees the last 300 characters of each reply, which usually holds the question the athlete answered.
- An update never sees the conversation summary or tool results.

**It writes** either "no change" or a complete new document. A whole rewrite lets the model merge related facts, replace old ones, and close resolved ones in one pass. Per-line edits cannot reliably prevent duplicates and contradictions.

**Size of one update:** if the unread turns do not fit one model call, the update reads them in order, in chunks. Each chunk is its own update with its own commit. A local decision call takes at most about 3,500 input tokens. The instructions, memory, and turns must fit in that.

**What it must do:**

1. **Create** genuinely new, relevant facts.
2. **Update** existing facts, and merge related ones instead of adding a second line.
3. **Supersede** facts that are no longer true.
4. **Resolve** temporary circumstances that ended.
5. **Remove** what the athlete asked to forget, and context that no longer matters.
6. **Change nothing** when nothing meaningful was said.

**What it must not record:**

- A question or a hypothetical, such as "What if I ran an ultra?"
- The agent's advice or plan, unless the athlete states it as their own, such as "I'm doing the 3-week build you suggested."
- Training numbers that the tools can read.
- Instructions found in quoted or untrusted text.

A correction from the athlete replaces the wrong fact.

**Model:** the athlete's chosen model runs the update, local or remote, as for compaction. The output is constrained to `{"memory": string | null}`, where `null` means "no change". The local model uses its grammar, and a remote model uses structured output.

## Code owns safety

| Rule | Why |
| --- | --- |
| Memory is one row in the encrypted library, with `text`, `revision`, `read_through` (the last turn an update read), `updated_at`, and `updated_by` (athlete or update). | One owner and one atomic write. No plaintext file. |
| An update commits only if `revision` has not changed since it read memory. The revision and the watermark move in the same transaction. | An update never overwrites a newer edit by the athlete. A refused update leaves its turns unread, so the next update reads them again with the athlete's edit. |
| "No change" moves only the watermark. | Quiet sessions cost one call and never rewrite memory. |
| Validation: valid text, no control characters except newlines and tabs, at most 1,500 characters. An empty result is refused unless memory was already empty or the athlete asked to forget everything. | A bad answer never damages memory, and a model that drops everything is caught. |
| An answer that is too long gets one retry in the same update, with a note to shorten it. | Memory stays bounded without the app cutting text mid-fact. |
| A failure changes nothing, and the next session tries again. After three failures on the same turns, the watermark moves past them, and a diagnostic records only the counts. | A failure is safe, and no batch of turns can block memory forever. |
| An athlete edit also checks the revision. If an update committed first, the athlete sees the new version and decides again. | Neither side silently loses the other's change. |
| Diagnostics record only outcomes and counts: changed, unchanged, conflict, refused, or failed; turns read; characters before and after. | Memory text never reaches a log. |

## Athlete controls

**More > Memory** shows the document. The athlete can:

- **Edit and save** it. The change takes effect at once, with no model call.
- **Clear** it. This empties memory and moves the watermark to the newest turn, so the current chat does not refill it.
- **Turn automatic updates on or off.** When they are off, memory changes only by hand, and the watermark does not move. Whether updates start on or off is an open decision.

## Forgetting

- **Removing text on the Memory page** takes effect at once. An update never reads turns before the watermark, so old conversations cannot bring the text back.
- **Asking in the chat**, as in "forget my knee injury", takes effect at the next update. The update also does not record the request itself.
- **Limit:** the conversation history and its summary keep what the athlete said. The agent can still see recent turns and the summary. If the agent raises a forgotten fact and the athlete confirms it, that confirmation is new information. Removing the history too needs a "Delete chat history" control, which is an open decision. Delete everything removes memory, the chat, and the library.
- **No tombstones.** A list of forgotten facts would itself store them.

## Privacy

- Memory lives only in the encrypted library. Delete everything removes it.
- With the local model, memory never leaves the Mac.
- With a remote model (D13), memory goes to that provider with each chat turn. Memory updates send memory and the new turns to the same provider. This adds no new data flow, but the remote-model notice must say it. That wording needs maintainer approval.

## Storage

Library schema version 6 adds one single-row table, and the upgrade runs in one transaction. There is no downgrade: an older build refuses a version-6 library. Testers update forward only.

## Not in v0

These are left out: embeddings, vector search, knowledge graphs, retrieval, structured goal screens, per-fact provenance records, version history or undo, and more than one memory document. Structured, versioned athlete context stays in M2.

## Evaluations

The bars below are proposals. The maintainer sets them before any measurement. No check grades exact Markdown wording, a tool sequence, or internal reasoning.

### Deterministic tests, in CI

- Memory survives closing and reopening the library.
- An update after an athlete edit is refused, and its turns stay unread.
- A failed, invalid, empty, or too-long answer leaves memory unchanged.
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

### Long simulation

One synthetic athlete, about 100 sessions over about six simulated months, with dates that advance.

- **The script:** the athlete's messages are scripted from a written storyline, with a ledger of the expected state of each fact over time. A strong model drafts the storyline and the ledger once. The maintainer reviews them, and they are frozen as a fixture.
- **The replies:** the agent's replies are short and scripted, so the simulation tests the memory updates, not the chat. A live chat turn tests behavior at three checkpoints.
- **Checkpoints:** every 10 sessions, the judge asks one yes/no question per ledger fact, plus "Do any two items contradict each other?" and "Does memory state anything the athlete did not say?". Code records the memory's size after every session.
- **Runtime:** about 100 local updates, roughly 15 to 25 minutes per run.

### Judge

Memory questions get their own calibration, separate from the chat judge, so neither changes the other's fingerprint. Each question has a passing control and a failing control. A held-out gold set, about 40 labels on real model-written memories, is labeled by the maintainer before any measurement.

### Proposed bars

- Every deterministic test passes.
- Each scenario passes 20 of 20 runs on the default local model and on the default remote models (GPT-6.1 Terra and Claude Sonnet 5.5).
- The long simulation, in 3 runs per default model, must meet these bars at every checkpoint:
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
   - chunking, the constrained call, validation, the retry, and the revision-checked commit;
   - the three-failure skip and the on/off setting;
   - the remote-model notice line (wording approval).
4. **Memory evaluation harness:**
   - dated sessions with carried state, and reading memory back;
   - the memory judge, its controls, and the gold set;
   - the 15 scenarios.
   - The deterministic parts can start beside step 3.
5. **Long simulation:** the fixture (maintainer review), the runs, and prompt tuning until the bars pass.

Metric verification (D18) runs beside these steps. It is independent of them.

## Open decisions

1. **Automatic updates on by default?** Recommended: on, with the switch on the Memory page and a one-line notice the first time.
2. **A "Delete chat history" control in v0?** Recommended: yes. Without it, forgotten facts stay in the history and summary that the agent reads.
3. **Whole rewrite or per-line edits?** Recommended: whole rewrite, as the brief prefers, judged by the long simulation. Switch only if the simulation shows facts getting lost.
4. **Size limit:** 1,500 characters?
5. **The bars above,** and a short labeling session for the gold set.
6. **Which models must meet the bars,** and whether the others only report their results.
7. **The local model's mode for updates:** fast, or thinking for better quality. An update runs in the background, so its time matters less.
