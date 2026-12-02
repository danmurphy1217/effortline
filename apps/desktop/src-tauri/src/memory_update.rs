//! Automatic memory updates (D17). Once per conversation session, never after each message, the
//! athlete's remote model (D13) makes two calls. Extraction reads only the turns after
//! `read_through` and lists what the athlete said about themselves. Only when it finds something,
//! consolidation reads memory with numbered lines and those items, never the chat, and answers
//! with line edits. The library applies the edits all or none, and only if memory has not changed
//! since the update read it. In v0 the local model does not update memory, so local users keep it
//! by hand. A session ends when the chat has been idle for `SESSION_IDLE`, at launch when turns are
//! still unread, or when `UNREAD_TURNS_TRIGGER` turns wait.

use effortline_core::athlete_memory::{numbered_lines, MemoryEdit, MemoryError, MAX_MEMORY_CHARS};
use effortline_core::conversation::{ConversationTurn, TurnReply};
use effortline_core::library::{AthleteMemory, MemoryFailure, MemoryWrite};
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::Manager;

const EXTRACT_PROMPT: &str = include_str!("../prompts/memory-extract.md");
const CONSOLIDATE_PROMPT: &str = include_str!("../prompts/memory-consolidate.md");
/// Each answer's shape, spelled out for a model without structured output. Only the opt-in
/// evaluation uses them, to report the local model's results.
#[cfg(test)]
const EXTRACT_FORMAT: &str = include_str!("../prompts/memory-extract-format.md");
#[cfg(test)]
const CONSOLIDATE_FORMAT: &str = include_str!("../prompts/memory-consolidate-format.md");
/// A session ends after this long with no new reply.
const SESSION_IDLE: Duration = Duration::from_secs(15 * 60);
/// This many unread turns start an update at once, so each update stays small.
pub(crate) const UNREAD_TURNS_TRIGGER: usize = 12;
/// The end of a reply usually holds the question the athlete answered.
const REPLY_TAIL_CHARS: usize = 300;
/// The turns one update reads, so the instructions and turns fit one local call.
const MAX_TURN_CHARS: usize = 7_000;
/// Each remote request stops after this long, so a slow provider never holds the chat long.
const REMOTE_DEADLINE: Duration = Duration::from_secs(60);
/// How often the background loop looks for an ended session.
const CHECK_EVERY: Duration = Duration::from_secs(30);

const ITEMS_SCHEMA: &str = r#"{"type":"object","properties":{"items":{"type":"array","items":{"type":"object","properties":{"kind":{"type":"string","enum":["fact","forget"]},"text":{"type":"string"}},"required":["kind","text"],"additionalProperties":false}}},"required":["items"],"additionalProperties":false}"#;

const EDITS_SCHEMA: &str = r#"{"type":"object","properties":{"edits":{"type":"array","items":{"type":"object","properties":{"op":{"type":"string","enum":["add","replace","remove"]},"line":{"type":"integer"},"text":{"type":"string"}},"required":["op","line","text"],"additionalProperties":false}}},"required":["edits"],"additionalProperties":false}"#;

/// Extraction's answer: what the athlete said about themselves in the new turns.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ItemList {
    items: Vec<MemoryItem>,
}

/// One thing the athlete said about themselves, as one line with its day.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MemoryItem {
    kind: ItemKind,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ItemKind {
    Fact,
    /// The athlete asked to forget what the text names.
    Forget,
}

impl ItemList {
    /// The items that hold text, each on one line.
    pub(crate) fn into_items(self) -> Vec<MemoryItem> {
        self.items
            .into_iter()
            .filter_map(|item| {
                let text = text_lines(&item.text).join("; ");
                (!text.is_empty()).then_some(MemoryItem { text, ..item })
            })
            .collect()
    }
}

/// Consolidation's answer as the model writes it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditList {
    edits: Vec<EditItem>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditItem {
    op: EditOp,
    line: usize,
    text: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EditOp {
    Add,
    Replace,
    Remove,
}

impl EditList {
    /// The edits to apply. A small model sometimes puts several lines, with their numbers, in one
    /// edit's text; each becomes its own line, without the number, in the same place.
    pub(crate) fn into_edits(self) -> Vec<MemoryEdit> {
        let mut edits = Vec::new();
        for item in self.edits {
            let lines = text_lines(&item.text);
            match item.op {
                EditOp::Remove => edits.push(MemoryEdit::Remove { line: item.line }),
                EditOp::Replace if lines.is_empty() => {
                    edits.push(MemoryEdit::Remove { line: item.line });
                }
                EditOp::Replace => {
                    let mut lines = lines.into_iter();
                    if let Some(first) = lines.next() {
                        edits.push(MemoryEdit::Replace {
                            line: item.line,
                            text: first,
                        });
                    }
                    edits.extend(lines.map(|text| MemoryEdit::Add {
                        after: item.line,
                        text,
                    }));
                }
                EditOp::Add => edits.extend(lines.into_iter().map(|text| MemoryEdit::Add {
                    after: item.line,
                    text,
                })),
            }
        }
        edits
    }
}

/// An edit's text as memory lines: one per line, trimmed, without a copied line number such as
/// "5: ", and without empty lines.
fn text_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| {
            let line = line.trim();
            match line.split_once(':') {
                Some((number, rest))
                    if !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()) =>
                {
                    rest.trim()
                }
                _ => line,
            }
        })
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The extraction request: the instructions and the new turns.
fn extract_decision(input: String) -> crate::decision::Decision {
    crate::decision::Decision {
        instructions: EXTRACT_PROMPT.trim_end(),
        input,
        schema: ITEMS_SCHEMA,
    }
}

/// The consolidation request: the instructions, memory, and the extracted items.
fn consolidate_decision(input: String) -> crate::decision::Decision {
    crate::decision::Decision {
        instructions: CONSOLIDATE_PROMPT.trim_end(),
        input,
        schema: EDITS_SCHEMA,
    }
}

/// What extraction reads: today's date and the turns from `read_through` on, up to
/// `MAX_TURN_CHARS`. Returns the input and the index after the last turn it holds. It always holds
/// at least one turn.
fn extract_input(today: &str, turns: &[ConversationTurn], read_through: usize) -> (String, usize) {
    let mut chat = String::new();
    let mut end = read_through;
    for turn in turns.iter().skip(read_through) {
        let mut lines = format!("[{}] Athlete: {}\n", turn.day, turn.user);
        if let TurnReply::Text { text, .. } = &turn.reply {
            let skip = text.chars().count().saturating_sub(REPLY_TAIL_CHARS);
            let tail: String = text.chars().skip(skip).collect();
            let cut = if skip > 0 { "…" } else { "" };
            lines.push_str(&format!(
                "[{}] Assistant (end of reply): {cut}{}\n",
                turn.day,
                tail.trim()
            ));
        }
        if end > read_through && chat.chars().count() + lines.chars().count() > MAX_TURN_CHARS {
            break;
        }
        chat.push_str(&lines);
        end += 1;
    }
    (
        format!("Today is {today}.\n\nNew chat turns:\n{}", chat.trim_end()),
        end,
    )
}

/// What consolidation reads: today's date, memory with numbered lines, and the items.
fn consolidate_input(today: &str, memory: &str, items: &[MemoryItem]) -> String {
    let items: Vec<String> = items
        .iter()
        .map(|item| match item.kind {
            ItemKind::Fact => format!("- {}", item.text),
            ItemKind::Forget => format!("- forget: {}", item.text),
        })
        .collect();
    format!(
        "Today is {today}.\n\nMemory:\n{}\n\nNew items:\n{}",
        numbered_lines(memory),
        items.join("\n")
    )
}

/// Where an update reads and commits memory: the library, under its own lock for each step.
pub(crate) trait MemoryStore {
    fn read(&mut self) -> Result<AthleteMemory, ()>;
    fn commit(
        &mut self,
        revision: i64,
        edits: &[MemoryEdit],
        read_through: usize,
    ) -> Result<MemoryWrite, ()>;
    fn record_failure(&mut self, batch_end: usize) -> Result<MemoryFailure, ()>;
}

/// What one update did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateOutcome {
    /// No turn was unread.
    NothingToRead,
    Changed,
    /// The turns were read, and no line changed.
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

/// The model's two calls. A failed call, or an answer that is not the expected list, is `Err`.
pub(crate) type ExtractFn<'a> =
    dyn FnMut(crate::decision::Decision) -> Result<Vec<MemoryItem>, ()> + 'a;
pub(crate) type ConsolidateFn<'a> =
    dyn FnMut(crate::decision::Decision) -> Result<Vec<MemoryEdit>, ()> + 'a;

/// One update over the next batch of unread turns. When extraction finds nothing, only the
/// watermark moves. A consolidation answer that makes memory too long gets one retry with a note
/// to make room. The library applies edits all or none.
pub(crate) fn update_once(
    store: &mut dyn MemoryStore,
    turns: &[ConversationTurn],
    today: &str,
    extract: &mut ExtractFn<'_>,
    consolidate: &mut ConsolidateFn<'_>,
) -> UpdateOutcome {
    let Ok(memory) = store.read() else {
        return UpdateOutcome::StoreFailed;
    };
    if memory.read_through >= turns.len() {
        return UpdateOutcome::NothingToRead;
    }
    let (chat, batch_end) = extract_input(today, turns, memory.read_through);
    let Ok(items) = extract(extract_decision(chat)) else {
        return record_failure(store, batch_end);
    };
    if items.is_empty() {
        return match store.commit(memory.revision, &[], batch_end) {
            Ok(MemoryWrite::Saved { .. }) => UpdateOutcome::Unchanged,
            Ok(MemoryWrite::Conflict) => UpdateOutcome::Conflict,
            Ok(MemoryWrite::Refused(_)) | Err(()) => UpdateOutcome::StoreFailed,
        };
    }
    let input = consolidate_input(today, &memory.text, &items);
    let mut request = input.clone();
    for attempt in 0..2 {
        let edits = match consolidate(consolidate_decision(request)) {
            Ok(edits) => edits,
            // A failed call or an answer that is not an edit list counts as a failed update.
            Err(()) => break,
        };
        match store.commit(memory.revision, &edits, batch_end) {
            Ok(MemoryWrite::Saved { revision }) if revision == memory.revision => {
                return UpdateOutcome::Unchanged;
            }
            Ok(MemoryWrite::Saved { .. }) => return UpdateOutcome::Changed,
            Ok(MemoryWrite::Conflict) => return UpdateOutcome::Conflict,
            Ok(MemoryWrite::Refused(MemoryError::TooLong)) if attempt == 0 => {
                request = format!(
                    "{input}\n\nYour last edits made the memory longer than {MAX_MEMORY_CHARS} \
                     characters. Return edits that also make room."
                );
            }
            Ok(MemoryWrite::Refused(_)) => break,
            Err(()) => return UpdateOutcome::StoreFailed,
        }
    }
    record_failure(store, batch_end)
}

/// A failed update changes nothing but the count; the third on the same turns skips them.
fn record_failure(store: &mut dyn MemoryStore, batch_end: usize) -> UpdateOutcome {
    match store.record_failure(batch_end) {
        Ok(MemoryFailure::Skipped) => UpdateOutcome::Skipped,
        Ok(MemoryFailure::Counted { .. }) => UpdateOutcome::Failed,
        Err(()) => UpdateOutcome::StoreFailed,
    }
}

/// Memory in the app's library. Each step takes the library's lock only for itself, so imports
/// and syncs are not held up while the model answers.
struct AppStore<'a> {
    app: &'a tauri::AppHandle,
}

impl MemoryStore for AppStore<'_> {
    fn read(&mut self) -> Result<AthleteMemory, ()> {
        crate::chat_memory::with_library(self.app, false, |library| library.athlete_memory())?
            .ok_or(())
    }

    fn commit(
        &mut self,
        revision: i64,
        edits: &[MemoryEdit],
        read_through: usize,
    ) -> Result<MemoryWrite, ()> {
        crate::chat_memory::with_library(self.app, false, |library| {
            library.commit_memory_update(revision, edits, read_through)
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

/// After a saved reply: the session goes on, and many unread turns start an update at once.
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

/// Update batch after batch until no turn is unread. The chat is held during each batch, as for
/// compaction, so no turn uses the model meanwhile, and let go between batches.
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
    let Ok(Some(conversation)) =
        crate::chat_memory::with_library(app, false, |library| library.conversation())
    else {
        return UpdateOutcome::StoreFailed;
    };
    let today = crate::chat_tools::Calendar::Local.date(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64),
    );
    let started = Instant::now();
    let mut store = AppStore { app };
    let before = store.read().map(|memory| memory.text.chars().count()).ok();
    let outcome = match crate::remote_settings::active_remote_model(app) {
        Some(Ok(model)) => {
            let model = model.with_request_timeout(REMOTE_DEADLINE);
            update_once(
                &mut store,
                &conversation.turns,
                &today,
                &mut |decision| {
                    model
                        .decide::<ItemList>(&decision)
                        .map(ItemList::into_items)
                        .map_err(|_| ())
                },
                &mut |decision| {
                    model
                        .decide::<EditList>(&decision)
                        .map(EditList::into_edits)
                        .map_err(|_| ())
                },
            )
        }
        // No key, a locked app, or the local model: no update in v0.
        Some(Err(_)) | None => UpdateOutcome::Unavailable,
    };
    if !matches!(outcome, UpdateOutcome::NothingToRead) {
        let after = store.read().map(|memory| memory.text.chars().count()).ok();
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

/// The decision with the answer's shape added to its input, for the local model.
#[cfg(test)]
pub(crate) fn with_format(decision: crate::decision::Decision) -> crate::decision::Decision {
    let format = if decision.schema == ITEMS_SCHEMA {
        EXTRACT_FORMAT
    } else {
        CONSOLIDATE_FORMAT
    };
    crate::decision::Decision {
        input: format!("{}\n\n{}", decision.input, format.trim_end()),
        ..decision
    }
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
        fn read(&mut self) -> Result<AthleteMemory, ()> {
            self.athlete_memory().map_err(|_| ())
        }
        fn commit(
            &mut self,
            revision: i64,
            edits: &[MemoryEdit],
            read_through: usize,
        ) -> Result<MemoryWrite, ()> {
            self.commit_memory_update(revision, edits, read_through)
                .map_err(|_| ())
        }
        fn record_failure(&mut self, batch_end: usize) -> Result<MemoryFailure, ()> {
            self.record_memory_update_failure(batch_end).map_err(|_| ())
        }
    }

    fn turn(day: &str, user: &str, reply: &str) -> ConversationTurn {
        ConversationTurn {
            day: day.to_owned(),
            user: user.to_owned(),
            reply: TurnReply::Text {
                text: reply.to_owned(),
                citations: Vec::new(),
            },
        }
    }

    fn library_with_turns(turns: &[ConversationTurn]) -> (tempfile::TempDir, ActivityLibrary) {
        let directory = tempfile::tempdir().unwrap();
        let mut library = ActivityLibrary::open(directory.path(), &TestSecret).unwrap();
        library.append_conversation_turns(0, turns).unwrap();
        (directory, library)
    }

    fn add(after: usize, text: &str) -> MemoryEdit {
        MemoryEdit::Add {
            after,
            text: text.to_owned(),
        }
    }

    fn fact(text: &str) -> MemoryItem {
        MemoryItem {
            kind: ItemKind::Fact,
            text: text.to_owned(),
        }
    }

    #[test]
    fn extraction_reads_the_turns_and_the_end_of_each_reply_but_not_memory() {
        let long_reply = format!("{} Which race is it?", "x".repeat(400));
        let turns = [
            turn("2026-12-01", "I sprained my left ankle.", "Rest it."),
            turn("2026-12-02", "It is the Boston Marathon.", &long_reply),
        ];
        let (input, end) = extract_input("2026-12-03", &turns, 0);
        assert_eq!(end, 2);
        assert!(input.starts_with("Today is 2026-12-03.\n\nNew chat turns:\n"));
        assert!(input.contains("[2026-12-01] Athlete: I sprained my left ankle.\n[2026-12-01] Assistant (end of reply): Rest it."));
        assert!(input.ends_with("Which race is it?"));
        assert!(input.contains("(end of reply): …x"), "a cut reply says so");
        assert!(!input.contains(&"x".repeat(301)));
        assert!(!input.contains("Memory"));
    }

    #[test]
    fn consolidation_reads_numbered_memory_and_the_items_but_not_the_chat() {
        let items = [
            fact("Left ankle sprain (since 2026-12-01)"),
            MemoryItem {
                kind: ItemKind::Forget,
                text: "IBS".to_owned(),
            },
        ];
        let input = consolidate_input("2026-12-03", "", &items);
        assert_eq!(
            input,
            "Today is 2026-12-03.\n\nMemory:\n1: ## About\n2: ## Goals\n3: ## Preferences\n4: ## Health and circumstances\n\nNew items:\n- Left ankle sprain (since 2026-12-01)\n- forget: IBS"
        );
    }

    #[test]
    fn a_long_chat_is_read_in_batches_of_at_least_one_turn() {
        let turns: Vec<_> = (0..40)
            .map(|_| turn("2026-12-01", &"m".repeat(700), "ok"))
            .collect();
        let (_, first) = extract_input("2026-12-03", &turns, 0);
        assert!(first > 1 && first < 40);
        let (_, second) = extract_input("2026-12-03", &turns, first);
        assert!(second > first);
        let huge = [turn("2026-12-01", &"m".repeat(9_000), "ok")];
        assert_eq!(extract_input("2026-12-03", &huge, 0).1, 1);
    }

    #[test]
    fn extraction_answers_a_closed_item_list_and_each_item_is_one_line() {
        let parse = |answer: &str| {
            serde_json::from_str::<ItemList>(answer)
                .ok()
                .map(ItemList::into_items)
        };
        assert_eq!(
            parse(r#"{"items": [{"kind": "fact", "text": "Vegetarian\nRuns mornings"}, {"kind": "forget", "text": " "}]}"#).unwrap(),
            [fact("Vegetarian; Runs mornings")]
        );
        assert_eq!(parse(r#"{"items": []}"#).unwrap(), []);
        assert!(parse(r#"{"items": [{"kind": "guess", "text": "x"}]}"#).is_none());
        assert!(parse(r#"{"items": [], "memory": "x"}"#).is_none());
        let schema: serde_json::Value = serde_json::from_str(ITEMS_SCHEMA).unwrap();
        assert_eq!(
            schema["properties"]["items"]["items"]["properties"]["kind"]["enum"],
            serde_json::json!(["fact", "forget"])
        );
    }

    fn parse_edits(answer: &str) -> Option<Vec<MemoryEdit>> {
        serde_json::from_str::<EditList>(answer)
            .ok()
            .map(EditList::into_edits)
    }

    #[test]
    fn the_answer_is_a_closed_edit_list_and_the_schema_matches() {
        let answer = r#"{"edits": [{"op": "add", "line": 2, "text": "- Boston Marathon"}, {"op": "remove", "line": 5, "text": ""}]}"#;
        assert_eq!(
            parse_edits(answer).unwrap(),
            [add(2, "- Boston Marathon"), MemoryEdit::Remove { line: 5 }]
        );
        assert_eq!(parse_edits(r#"{"edits": []}"#).unwrap(), []);
        assert!(parse_edits(r#"{"edits": [{"op": "rewrite", "line": 1, "text": "x"}]}"#).is_none());
        assert!(parse_edits(r#"{"edits": [], "memory": "x"}"#).is_none());
        let schema: serde_json::Value = serde_json::from_str(EDITS_SCHEMA).unwrap();
        assert_eq!(
            schema["properties"]["edits"]["items"]["properties"]["op"]["enum"],
            serde_json::json!(["add", "replace", "remove"])
        );
    }

    #[test]
    fn several_numbered_lines_in_one_edit_become_separate_lines() {
        let answer = r###"{"edits": [{"op": "add", "line": 2, "text": "## Goals\n3: Boston Marathon\n4: Sub-3:30"}, {"op": "replace", "line": 5, "text": "Achilles fine\n6: Quads better"}, {"op": "replace", "line": 7, "text": " "}]}"###;
        assert_eq!(
            parse_edits(answer).unwrap(),
            [
                add(2, "## Goals"),
                add(2, "Boston Marathon"),
                add(2, "Sub-3:30"),
                MemoryEdit::Replace {
                    line: 5,
                    text: "Achilles fine".to_owned()
                },
                add(5, "Quads better"),
                MemoryEdit::Remove { line: 7 },
            ]
        );
    }

    #[test]
    fn an_update_commits_its_edits_and_moves_past_its_turns() {
        let turns = [turn(
            "2026-12-01",
            "My goal is the Boston Marathon.",
            "Great.",
        )];
        let (_dir, mut library) = library_with_turns(&turns);
        let outcome = update_once(
            &mut library,
            &turns,
            "2026-12-02",
            &mut |decision| {
                assert!(decision.input.contains("My goal is the Boston Marathon."));
                Ok(vec![fact("Goal: Boston Marathon (said 2026-12-01)")])
            },
            &mut |decision| {
                assert!(decision
                    .input
                    .contains("- Goal: Boston Marathon (said 2026-12-01)"));
                assert!(
                    !decision.input.contains("Athlete:"),
                    "consolidation never reads the chat"
                );
                Ok(vec![add(2, "- Boston Marathon (said 2026-12-01)")])
            },
        );
        assert_eq!(outcome, UpdateOutcome::Changed);
        let memory = library.athlete_memory().unwrap();
        assert!(memory
            .text
            .contains("## Goals\n- Boston Marathon (said 2026-12-01)"));
        assert_eq!(memory.read_through, 1);
        assert_eq!(
            update_once(
                &mut library,
                &turns,
                "2026-12-02",
                &mut |_| panic!("nothing to read"),
                &mut |_| panic!("nothing to read"),
            ),
            UpdateOutcome::NothingToRead
        );
    }

    #[test]
    fn a_session_with_nothing_new_skips_consolidation_and_moves_past_its_turns() {
        let turns = [turn("2026-12-01", "How did my week look?", "Steady.")];
        let (_dir, mut library) = library_with_turns(&turns);
        let outcome = update_once(
            &mut library,
            &turns,
            "2026-12-02",
            &mut |_| Ok(Vec::new()),
            &mut |_| panic!("no items, so no consolidation"),
        );
        assert_eq!(outcome, UpdateOutcome::Unchanged);
        let memory = library.athlete_memory().unwrap();
        assert_eq!((memory.text.as_str(), memory.read_through), ("", 1));
    }

    #[test]
    fn a_too_long_answer_gets_one_retry_then_counts_as_a_failure() {
        let turns = [turn("2026-12-01", "Lots to say.", "Okay.")];
        let (_dir, mut library) = library_with_turns(&turns);
        let long = "x".repeat(MAX_MEMORY_CHARS);
        let mut calls = Vec::new();
        let outcome = update_once(
            &mut library,
            &turns,
            "2026-12-02",
            &mut |_| Ok(vec![fact("Has lots to say (said 2026-12-01)")]),
            &mut |decision| {
                calls.push(decision.input);
                Ok(vec![add(1, &long)])
            },
        );
        assert_eq!(outcome, UpdateOutcome::Failed);
        assert_eq!(calls.len(), 2);
        assert!(calls[1].contains("make room"));
        let memory = library.athlete_memory().unwrap();
        assert_eq!(
            (memory.text.as_str(), memory.read_through, memory.failures),
            ("", 0, 1)
        );
    }

    #[test]
    fn failed_updates_count_and_the_third_skips_their_turns() {
        let turns = [turn("2026-12-01", "Hi.", "Hello.")];
        let (_dir, mut library) = library_with_turns(&turns);
        let mut items = |_| Ok(vec![fact("Says hi (said 2026-12-01)")]);
        assert_eq!(
            update_once(
                &mut library,
                &turns,
                "2026-12-02",
                &mut |_| Err(()),
                &mut |_| { panic!("extraction failed") }
            ),
            UpdateOutcome::Failed
        );
        assert_eq!(
            update_once(
                &mut library,
                &turns,
                "2026-12-02",
                &mut items,
                &mut |_| Err(())
            ),
            UpdateOutcome::Failed
        );
        assert_eq!(
            update_once(
                &mut library,
                &turns,
                "2026-12-02",
                &mut |_| Err(()),
                &mut |_| { panic!("extraction failed") }
            ),
            UpdateOutcome::Skipped
        );
        assert_eq!(library.athlete_memory().unwrap().read_through, 1);
    }

    #[test]
    fn an_edit_by_the_athlete_during_an_update_wins() {
        let turns = [turn("2026-12-01", "I run in the mornings.", "Noted.")];
        let (_dir, mut library) = library_with_turns(&turns);
        let mut items = |_| Ok(vec![fact("Runs in the mornings (said 2026-12-01)")]);
        let outcome = update_once(&mut library, &turns, "2026-12-02", &mut items, &mut |_| {
            Ok(vec![add(3, "- Runs in the mornings")])
        });
        assert_eq!(outcome, UpdateOutcome::Changed);
        let revision = library.athlete_memory().unwrap().revision;
        // A second session: the athlete saves while the model answers.
        let more = [
            turns[0].clone(),
            turn("2026-12-03", "I switched to evenings.", "Okay."),
        ];
        library.append_conversation_turns(1, &more[1..]).unwrap();
        let outcome = update_once(&mut library, &more, "2026-12-03", &mut items, &mut |_| {
            Ok(vec![MemoryEdit::Replace {
                line: 4,
                text: "- Runs in the evenings".to_owned(),
            }])
        });
        assert_eq!(outcome, UpdateOutcome::Changed);
        assert!(revision < library.athlete_memory().unwrap().revision);

        let athlete = library.athlete_memory().unwrap();
        let mut store_changed_by_athlete = AthleteEditsDuringUpdate {
            library: &mut library,
            edited: false,
        };
        let third = [
            more[0].clone(),
            more[1].clone(),
            turn("2026-12-04", "Also I swim.", "Nice."),
        ];
        store_changed_by_athlete
            .library
            .append_conversation_turns(2, &third[2..])
            .unwrap();
        let outcome = update_once(
            &mut store_changed_by_athlete,
            &third,
            "2026-12-04",
            &mut items,
            &mut |_| Ok(vec![add(3, "- Swims")]),
        );
        assert_eq!(outcome, UpdateOutcome::Conflict);
        let after = library.athlete_memory().unwrap();
        assert_eq!(after.text, "## Goals\n- My edit");
        assert_eq!(
            after.read_through, athlete.read_through,
            "the turns stay unread"
        );
    }

    /// A store where the athlete saves an edit right after the update reads memory.
    struct AthleteEditsDuringUpdate<'a> {
        library: &'a mut ActivityLibrary,
        edited: bool,
    }

    impl MemoryStore for AthleteEditsDuringUpdate<'_> {
        fn read(&mut self) -> Result<AthleteMemory, ()> {
            let memory = self.library.read()?;
            if !self.edited {
                self.edited = true;
                self.library
                    .save_athlete_memory("## Goals\n- My edit", memory.revision)
                    .map_err(|_| ())?;
            }
            Ok(memory)
        }
        fn commit(
            &mut self,
            revision: i64,
            edits: &[MemoryEdit],
            read_through: usize,
        ) -> Result<MemoryWrite, ()> {
            self.library.commit(revision, edits, read_through)
        }
        fn record_failure(&mut self, batch_end: usize) -> Result<MemoryFailure, ()> {
            self.library.record_failure(batch_end)
        }
    }
}
