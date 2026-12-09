//! Automatic `memlayers` L0 athlete-fact updates (D17).
//!
//! Production update policy (D17):
//! - Automatic background L0 writes run only when the athlete has enabled their own remote model
//!   (D13), at most once per conversation session (after `SESSION_IDLE`, at launch/unlock with
//!   unread eligible turns, or when `UNREAD_TURNS_TRIGGER` turns wait).
//! - With the free local model (Qwen3.5-4B), automatic background L0 writes stay off in v0; the
//!   athlete views, edits, and clears saved memory by hand under More > Memory while bounded L1
//!   `search_chat_history` and L0 reads run on both local and remote models. Enabling automatic
//!   local L0 writes is a separate policy decision from replacing the storage system.
//! - Rust owns all event IDs (`turn:{index}`), source-date derivation from `conversation_turns`,
//!   slot/action validation, lexical source support, `Authority::PINNED` user-edit precedence, and
//!   revision-fenced atomic commits.

use effortline_core::conversation::{ConversationTurn, TurnReply};
use effortline_core::library::{AthleteMemory, MemoryFailure, MemoryWrite};
use effortline_core::memory_layers::{
    FactDelta, FactDeltaAction, FactSlot, FactStatus, MaterializedFact,
};
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::Manager;

const EXTRACT_PROMPT: &str = include_str!("../prompts/l0-fact-extract.md");
/// A session ends after this long with no new reply.
const SESSION_IDLE: Duration = Duration::from_secs(15 * 60);
/// This many unread turns start an update at once, so each update stays small.
pub(crate) const UNREAD_TURNS_TRIGGER: usize = 12;
/// Bounded extraction chunk size (matches the verified Effortline L0 projector).
const MAX_CHUNK_TURNS: usize = 4;
const MAX_CHUNK_CHARS: usize = 2_400;
/// The end of a reply usually holds the question the athlete answered.
const REPLY_TAIL_CHARS: usize = 300;
/// A remote update request stops after this long, so a slow provider never holds the chat long.
const REMOTE_DEADLINE: Duration = Duration::from_secs(60);
/// How often the background loop looks for an ended session.
const CHECK_EVERY: Duration = Duration::from_secs(30);

/// Closed JSON schema for structured L0 fact deltas.
const L0_EXTRACT_SCHEMA: &str = r#"{"type":"object","properties":{"facts":{"type":"array","items":{"type":"object","properties":{"slot":{"type":"string","enum":["background","goal","schedule","fueling","health"]},"fact_key":{"type":"string"},"action":{"type":"string","enum":["set","resolve"]},"value":{"type":"string"},"turn_index":{"type":"integer","minimum":0}},"required":["slot","fact_key","action","value","turn_index"],"additionalProperties":false}}},"required":["facts"],"additionalProperties":false}"#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExtractedFactBatch {
    facts: Vec<ExtractedFactItem>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtractedFactItem {
    slot: String,
    fact_key: String,
    action: ExtractedAction,
    value: String,
    turn_index: usize,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExtractedAction {
    Set,
    Resolve,
}

impl ExtractedFactBatch {
    /// Convert validated model output into Rust-owned [`FactDelta`]s grounded strictly in the
    /// numbered eligible turns from the extraction chunk.
    ///
    /// Rust rejects unknown/non-model-writable slots (including `athlete_notes`), out-of-chunk
    /// `turn_index` values, and empty keys/values, and derives `effective_date` strictly from the
    /// cited turn's stored `day`.
    pub(crate) fn into_deltas(self, chunk: &[(usize, ConversationTurn)]) -> Vec<FactDelta> {
        let mut deltas = Vec::new();
        for item in self.facts {
            let Some(slot) = FactSlot::parse(&item.slot).filter(|s| s.is_model_writable()) else {
                continue;
            };
            let Some((_, source_turn)) = chunk.iter().find(|(idx, _)| *idx == item.turn_index)
            else {
                continue;
            };
            let key = item.fact_key.trim();
            let value = item.value.trim();
            if key.is_empty() || (matches!(item.action, ExtractedAction::Set) && value.is_empty()) {
                continue;
            }
            let action = match item.action {
                ExtractedAction::Set => FactDeltaAction::Set,
                ExtractedAction::Resolve => FactDeltaAction::Resolve,
            };
            deltas.push(FactDelta {
                slot,
                fact_key: key.to_owned(),
                action,
                value: value.to_owned(),
                source_turn_index: item.turn_index,
                effective_date: source_turn.day.clone(),
            });
        }
        deltas
    }
}

/// The update request for one model call: the instructions, bounded input, and strict JSON schema.
pub(crate) fn update_decision(input: String) -> crate::decision::Decision {
    crate::decision::Decision {
        instructions: EXTRACT_PROMPT.trim_end(),
        input,
        schema: L0_EXTRACT_SCHEMA,
    }
}

pub(crate) struct UpdateChunk {
    pub(crate) input: String,
    pub(crate) batch_end: usize,
    pub(crate) turns: Vec<(usize, ConversationTurn)>,
}

/// Select the next bounded chunk of eligible unread turns starting at or after `read_through`,
/// formatting existing structured L0 keys + numbered eligible turns.
///
/// Returns `None` when no eligible unread turn remains.
pub(crate) fn build_update_chunk(
    today: &str,
    existing_facts: &[MaterializedFact],
    eligible_unread: &[(usize, ConversationTurn)],
) -> Option<UpdateChunk> {
    if eligible_unread.is_empty() {
        return None;
    }

    let mut chunk = Vec::new();
    let mut turns_text = String::new();
    for (idx, turn) in eligible_unread {
        let mut entry = format!(
            "[turn_index={idx}, day={}] Athlete: {}\n",
            turn.day, turn.user
        );
        if let TurnReply::Text { text, .. } = &turn.reply {
            let skip = text.chars().count().saturating_sub(REPLY_TAIL_CHARS);
            let tail: String = text.chars().skip(skip).collect();
            let cut = if skip > 0 { "…" } else { "" };
            entry.push_str(&format!(
                "[turn_index={idx}, day={}] Assistant (end of reply): {cut}{}\n",
                turn.day,
                tail.trim()
            ));
        }
        if !chunk.is_empty()
            && (chunk.len() >= MAX_CHUNK_TURNS
                || turns_text.chars().count() + entry.chars().count() > MAX_CHUNK_CHARS)
        {
            break;
        }
        turns_text.push_str(&entry);
        chunk.push((*idx, turn.clone()));
    }

    let batch_end = chunk.last().map_or(0, |(idx, _)| idx + 1);
    let mut existing_keys = String::new();
    for fact in existing_facts
        .iter()
        .filter(|f| f.status == FactStatus::Active && f.slot.is_model_writable())
    {
        existing_keys.push_str(&format!(
            "- slot={} fact_key={} value=\"{}\" (date={})\n",
            fact.slot.as_str(),
            fact.fact_key,
            fact.value,
            fact.effective_date
        ));
    }

    let input = if existing_keys.is_empty() {
        format!(
            "Today is {today}.\n\nExisting cached keys: (none)\n\nNew chat turns:\n{}",
            turns_text.trim_end()
        )
    } else {
        format!(
            "Today is {today}.\n\nExisting cached keys:\n{}\nNew chat turns:\n{}",
            existing_keys,
            turns_text.trim_end()
        )
    };

    Some(UpdateChunk {
        input,
        batch_end,
        turns: chunk,
    })
}

/// Where an update reads and commits memory: the library, under its own lock for each step.
pub(crate) trait MemoryStore {
    fn read(&mut self) -> Result<(AthleteMemory, Vec<MaterializedFact>), ()>;
    fn eligible_unread(&mut self, from_turn: usize) -> Result<Vec<(usize, ConversationTurn)>, ()>;
    fn commit(
        &mut self,
        revision: i64,
        deltas: &[FactDelta],
        read_through: usize,
    ) -> Result<MemoryWrite, ()>;
    fn record_failure(&mut self, batch_end: usize) -> Result<MemoryFailure, ()>;
}

/// What one update did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateOutcome {
    /// No eligible turn was unread.
    NothingToRead,
    Changed,
    /// The turns were read, and no fact changed.
    Unchanged,
    /// The athlete changed memory while the update ran; the turns stay unread.
    Conflict,
    /// The model was not available; nothing was counted.
    Unavailable,
    Failed,
    /// The third failure on the same turns skipped them.
    Skipped,
    /// Memory could not be read or written.
    StoreFailed,
}

impl UpdateOutcome {
    fn code(self) -> &'static str {
        match self {
            Self::NothingToRead => "nothing_to_read",
            Self::Changed => "changed",
            Self::Unchanged => "unchanged",
            Self::Conflict => "conflict",
            Self::Unavailable => "unavailable",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::StoreFailed => "store_failed",
        }
    }
}

/// One update over the next bounded chunk of eligible unread turns.
pub(crate) fn update_once(
    store: &mut dyn MemoryStore,
    today: &str,
    model: &mut dyn FnMut(crate::decision::Decision) -> Result<ExtractedFactBatch, ()>,
) -> UpdateOutcome {
    let Ok((memory, existing_facts)) = store.read() else {
        return UpdateOutcome::StoreFailed;
    };
    let Ok(eligible_unread) = store.eligible_unread(memory.read_through) else {
        return UpdateOutcome::StoreFailed;
    };
    let Some(UpdateChunk {
        input,
        batch_end,
        turns: chunk,
    }) = build_update_chunk(today, &existing_facts, &eligible_unread)
    else {
        return UpdateOutcome::NothingToRead;
    };

    match model(update_decision(input)) {
        Ok(batch) => {
            let deltas = batch.into_deltas(&chunk);
            match store.commit(memory.revision, &deltas, batch_end) {
                Ok(MemoryWrite::Saved { revision }) if revision == memory.revision => {
                    UpdateOutcome::Unchanged
                }
                Ok(MemoryWrite::Saved { .. }) => UpdateOutcome::Changed,
                Ok(MemoryWrite::Conflict) => UpdateOutcome::Conflict,
                Ok(MemoryWrite::Refused(_)) => match store.record_failure(batch_end) {
                    Ok(MemoryFailure::Skipped) => UpdateOutcome::Skipped,
                    Ok(MemoryFailure::Counted { .. }) => UpdateOutcome::Failed,
                    Err(()) => UpdateOutcome::StoreFailed,
                },
                Err(()) => UpdateOutcome::StoreFailed,
            }
        }
        Err(()) => match store.record_failure(batch_end) {
            Ok(MemoryFailure::Skipped) => UpdateOutcome::Skipped,
            Ok(MemoryFailure::Counted { .. }) => UpdateOutcome::Failed,
            Err(()) => UpdateOutcome::StoreFailed,
        },
    }
}

/// Memory in the app's library. Each step takes the library's lock only for itself, so imports
/// and syncs are not held up while the model answers.
struct AppStore<'a> {
    app: &'a tauri::AppHandle,
}

impl MemoryStore for AppStore<'_> {
    fn read(&mut self) -> Result<(AthleteMemory, Vec<MaterializedFact>), ()> {
        crate::chat_memory::with_library(self.app, false, |library| {
            Ok((library.athlete_memory()?, library.l0_facts()?))
        })?
        .ok_or(())
    }

    fn eligible_unread(&mut self, from_turn: usize) -> Result<Vec<(usize, ConversationTurn)>, ()> {
        crate::chat_memory::with_library(self.app, false, |library| {
            library.eligible_history_turns_from(from_turn)
        })?
        .ok_or(())
    }

    fn commit(
        &mut self,
        revision: i64,
        deltas: &[FactDelta],
        read_through: usize,
    ) -> Result<MemoryWrite, ()> {
        crate::chat_memory::with_library(self.app, false, |library| {
            library.commit_l0_memory_update(revision, deltas, read_through)
        })?
        .ok_or(())
    }

    fn record_failure(&mut self, batch_end: usize) -> Result<MemoryFailure, ()> {
        crate::chat_memory::with_library(self.app, false, |library| {
            library.record_memory_update_failure(batch_end)
        })?
        .ok_or(())
    }
}

/// Bumped on each reply. An idle session is updated once per value.
static GENERATION: AtomicU64 = AtomicU64::new(1);
/// The generation that was last updated; 0 means none since launch.
static UPDATED_GENERATION: AtomicU64 = AtomicU64::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);
static LAST_REPLY: Mutex<Option<Instant>> = Mutex::new(None);

/// After a saved reply: the session goes on, and many unread turns start an update at once (under
/// the remote-only automatic-write policy in D17).
pub(crate) fn after_reply(app: &tauri::AppHandle, turns: usize, read_through: Option<usize>) {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut last) = LAST_REPLY.lock() {
        *last = Some(Instant::now());
    }
    if crate::remote_settings::remote_model_selected(app)
        && read_through.is_some_and(|read| turns.saturating_sub(read) >= UNREAD_TURNS_TRIGGER)
    {
        spawn_update(app.clone());
    }
}

/// Look every `CHECK_EVERY` for an ended session: the chat idle for `SESSION_IDLE`, or a launch
/// with turns still unread. Each session is updated once; a failure waits for the next session.
pub(crate) fn start_session_updates(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(CHECK_EVERY);
        let generation = GENERATION.load(Ordering::SeqCst);
        if UPDATED_GENERATION.load(Ordering::SeqCst) == generation
            || !crate::app_lock::is_unlocked()
            || !crate::remote_settings::remote_model_selected(&app)
        {
            continue;
        }
        let idle = LAST_REPLY
            .lock()
            .map(|last| last.is_none_or(|at| at.elapsed() >= SESSION_IDLE))
            .unwrap_or(false);
        if idle {
            spawn_update(app.clone());
        }
    });
}

fn spawn_update(app: tauri::AppHandle) {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    UPDATED_GENERATION.store(GENERATION.load(Ordering::SeqCst), Ordering::SeqCst);
    tauri::async_runtime::spawn_blocking(move || {
        run_updates(&app);
        RUNNING.store(false, Ordering::SeqCst);
    });
}

/// Update batch after batch until no eligible turn is unread. The chat is held during each batch,
/// so no turn uses the model meanwhile, and let go between batches.
fn run_updates(app: &tauri::AppHandle) {
    loop {
        let state = app.state::<crate::investigation::TrainingChatState>();
        let Some(outcome) = state.hold(|| update_batch(app)) else {
            return;
        };
        if !matches!(outcome, UpdateOutcome::Changed | UpdateOutcome::Unchanged) {
            return;
        }
    }
}

fn update_batch(app: &tauri::AppHandle) -> UpdateOutcome {
    let today = crate::chat_tools::Calendar::Local.date(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64),
    );
    let started = Instant::now();
    let mut store = AppStore { app };
    let before = store
        .read()
        .map(|(memory, _)| memory.text.chars().count())
        .ok();
    let outcome = match crate::remote_settings::active_remote_model(app) {
        Some(Ok(model)) => {
            let model = model.with_request_timeout(REMOTE_DEADLINE);
            update_once(&mut store, &today, &mut |decision| {
                model
                    .decide::<ExtractedFactBatch>(&decision)
                    .map_err(|_| ())
            })
        }
        // No key, a locked app, or the free local model: no automatic background writes in v0.
        Some(Err(_)) | None => UpdateOutcome::Unavailable,
    };
    if !matches!(outcome, UpdateOutcome::NothingToRead) {
        let after = store
            .read()
            .map(|(memory, _)| memory.text.chars().count())
            .ok();
        app.state::<crate::diagnostics::Diagnostics>().record(
            0,
            crate::diagnostics::Event::MemoryUpdateFinished {
                outcome: outcome.code(),
                chars_before: before,
                chars_after: after,
                duration_ms: started.elapsed().as_millis(),
            },
        );
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use effortline_core::library::{
        ActivityLibrary, LibrarySecret, LibrarySecretProvider, SecretUnavailable,
    };

    struct TestSecret;

    impl LibrarySecretProvider for TestSecret {
        fn load_secret(&self) -> Result<LibrarySecret, SecretUnavailable> {
            Ok(LibrarySecret::from_bytes([7; 32]))
        }
    }

    impl MemoryStore for ActivityLibrary {
        fn read(&mut self) -> Result<(AthleteMemory, Vec<MaterializedFact>), ()> {
            Ok((
                self.athlete_memory().map_err(|_| ())?,
                self.l0_facts().map_err(|_| ())?,
            ))
        }

        fn eligible_unread(
            &mut self,
            from_turn: usize,
        ) -> Result<Vec<(usize, ConversationTurn)>, ()> {
            self.eligible_history_turns_from(from_turn).map_err(|_| ())
        }

        fn commit(
            &mut self,
            revision: i64,
            deltas: &[FactDelta],
            read_through: usize,
        ) -> Result<MemoryWrite, ()> {
            self.commit_l0_memory_update(revision, deltas, read_through)
                .map_err(|_| ())
        }

        fn record_failure(&mut self, batch_end: usize) -> Result<MemoryFailure, ()> {
            self.record_memory_update_failure(batch_end).map_err(|_| ())
        }
    }

    fn turn(day: &str, user: &str, reply: Option<&str>) -> ConversationTurn {
        ConversationTurn {
            day: day.to_owned(),
            user: user.to_owned(),
            reply: match reply {
                Some(text) => TurnReply::Text {
                    text: text.to_owned(),
                    citations: Vec::new(),
                },
                None => TurnReply::Quiet,
            },
        }
    }

    fn batch(json: &str) -> ExtractedFactBatch {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn extract_schema_is_valid_closed_json_and_dto_rejects_unknown_fields() {
        let parsed: serde_json::Value = serde_json::from_str(L0_EXTRACT_SCHEMA).unwrap();
        assert_eq!(parsed["additionalProperties"], false);
        assert!(serde_json::from_str::<ExtractedFactBatch>(
            r#"{"facts":[{"slot":"goal","fact_key":"goal_race","action":"set","value":"Boston Marathon","turn_index":0}]}"#
        )
        .is_ok());
        assert!(serde_json::from_str::<ExtractedFactBatch>(
            r#"{"facts":[{"slot":"goal","fact_key":"goal_race","action":"set","value":"Boston","turn_index":0,"extra":1}]}"#
        )
        .is_err());
    }

    #[test]
    fn rust_derives_dates_filters_out_of_chunk_turns_and_blocks_athlete_notes_writes() {
        let chunk = vec![(
            2,
            turn(
                "2026-03-14",
                "I am aiming for the Boston Marathon in April.",
                None,
            ),
        )];
        let parsed = batch(
            r#"{"facts":[
                {"slot":"goal","fact_key":"goal_race","action":"set","value":"Boston Marathon in April","turn_index":2},
                {"slot":"goal","fact_key":"bogus_turn","action":"set","value":"Fake","turn_index":9},
                {"slot":"athlete_notes","fact_key":"athlete_notes","action":"set","value":"Overwrite","turn_index":2}
            ]}"#,
        );
        let deltas = parsed.into_deltas(&chunk);
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].slot, FactSlot::ActiveGoal);
        assert_eq!(deltas[0].source_turn_index, 2);
        assert_eq!(deltas[0].effective_date, "2026-03-14");
    }

    #[test]
    fn chunking_includes_existing_keys_and_reply_tails_within_bounds() {
        let long_reply = format!("{}Do you have a race goal?", "x".repeat(500));
        let turns = vec![
            (0, turn("2026-11-16", "I ran 10 km.", Some(&long_reply))),
            (1, turn("2026-11-17", "Yes, Boston in April.", None)),
        ];
        let UpdateChunk {
            input,
            batch_end: end,
            turns: chunk,
        } = build_update_chunk("2026-11-18", &[], &turns).unwrap();
        assert_eq!(end, 2);
        assert_eq!(chunk.len(), 2);
        assert!(input.contains("Today is 2026-11-18."));
        assert!(input.contains("…"));
        assert!(input.contains("Do you have a race goal?"));
        assert!(input.contains("[turn_index=1, day=2026-11-17] Athlete: Yes, Boston in April."));
    }

    #[test]
    fn an_update_commits_structured_facts_skips_cleared_turns_and_respects_athlete_edits() {
        let directory = tempfile::tempdir().unwrap();
        let mut library = ActivityLibrary::open(directory.path(), &TestSecret).unwrap();
        library
            .append_conversation_turns(
                0,
                &[
                    turn("2026-11-10", "Private: taking secret medication.", None),
                    turn("2026-11-16", "My goal is Boston Marathon in April.", None),
                ],
            )
            .unwrap();
        // Suppress turn 0 via Forget: automatic updates must never see it.
        library.forget_history_turns(&[0]).unwrap();

        let outcome = update_once(&mut library, "2026-11-18", &mut |decision| {
            assert!(!decision.input.contains("secret medication"));
            assert!(decision.input.contains("turn_index=1"));
            Ok(batch(
                r#"{"facts":[{"slot":"goal","fact_key":"goal_race","action":"set","value":"Boston Marathon in April","turn_index":1}]}"#,
            ))
        });
        assert_eq!(outcome, UpdateOutcome::Changed);

        let memory = library.athlete_memory().unwrap();
        assert!(memory.text.contains("Boston Marathon in April"));
        assert_eq!(memory.read_through, 2);

        // Quiet update moves only read_through without bumping revision.
        library
            .append_conversation_turns(2, &[turn("2026-11-19", "Thanks!", None)])
            .unwrap();
        let rev_before = library.athlete_memory().unwrap().revision;
        let unchanged = update_once(&mut library, "2026-11-19", &mut |_| {
            Ok(batch(r#"{"facts":[]}"#))
        });
        assert_eq!(unchanged, UpdateOutcome::Unchanged);
        assert_eq!(library.athlete_memory().unwrap().revision, rev_before);
        assert_eq!(library.athlete_memory().unwrap().read_through, 3);
    }

    #[test]
    fn an_athlete_edit_wins_a_race_and_leaves_turns_unread() {
        let directory = tempfile::tempdir().unwrap();
        let mut library = ActivityLibrary::open(directory.path(), &TestSecret).unwrap();
        library
            .append_conversation_turns(0, &[turn("2026-11-16", "I hurt my knee.", None)])
            .unwrap();
        let dir = directory.path().to_path_buf();
        struct RaceStore {
            library: ActivityLibrary,
            dir: std::path::PathBuf,
            edited: bool,
        }
        impl MemoryStore for RaceStore {
            fn read(&mut self) -> Result<(AthleteMemory, Vec<MaterializedFact>), ()> {
                let res = self.library.read()?;
                if !self.edited {
                    self.edited = true;
                    let rev = res.0.revision;
                    self.library
                        .save_athlete_memory("## Goals\n- My edit", rev)
                        .unwrap();
                }
                let _ = &self.dir;
                Ok(res)
            }
            fn eligible_unread(
                &mut self,
                from_turn: usize,
            ) -> Result<Vec<(usize, ConversationTurn)>, ()> {
                self.library.eligible_unread(from_turn)
            }
            fn commit(
                &mut self,
                revision: i64,
                deltas: &[FactDelta],
                read_through: usize,
            ) -> Result<MemoryWrite, ()> {
                self.library.commit(revision, deltas, read_through)
            }
            fn record_failure(&mut self, batch_end: usize) -> Result<MemoryFailure, ()> {
                self.library.record_failure(batch_end)
            }
        }
        let mut store = RaceStore {
            library,
            dir,
            edited: false,
        };
        let outcome = update_once(&mut store, "2026-11-18", &mut |_| {
            Ok(batch(
                r#"{"facts":[{"slot":"health","fact_key":"knee","action":"set","value":"Hurt knee","turn_index":0}]}"#,
            ))
        });
        assert_eq!(outcome, UpdateOutcome::Conflict);
        let mem = store.library.athlete_memory().unwrap();
        assert_eq!(mem.text, "## Goals\n- My edit");
        assert_eq!(mem.read_through, 0);
    }

    #[test]
    fn three_failures_skip_the_batch_and_mark_stale_in_between() {
        let directory = tempfile::tempdir().unwrap();
        let mut library = ActivityLibrary::open(directory.path(), &TestSecret).unwrap();
        library
            .append_conversation_turns(0, &[turn("2026-11-16", "I hurt my knee.", None)])
            .unwrap();
        assert_eq!(
            update_once(&mut library, "2026-11-18", &mut |_| Err(())),
            UpdateOutcome::Failed
        );
        assert!(library.is_l0_cache_stale().unwrap());
        assert_eq!(
            update_once(&mut library, "2026-11-18", &mut |_| Err(())),
            UpdateOutcome::Failed
        );
        assert_eq!(
            update_once(&mut library, "2026-11-18", &mut |_| Err(())),
            UpdateOutcome::Skipped
        );
        assert_eq!(library.athlete_memory().unwrap().read_through, 1);
    }
}
