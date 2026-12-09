//! The recent conversation window for the athlete's one long-running chat (D15, D17).
//!
//! The encrypted library (`conversation_turns`) keeps every turn verbatim as L2. Live chat gives
//! the model the newest eligible turns word for word (bounded by `VIEW_TURNS` and `VIEW_CHARS`),
//! while older history is searched on demand via `search_chat_history` (L1) and durable facts live
//! in `memlayers` L0. Rolling prose summaries are retired from live chat.

use crate::library_save::LibraryState;
use crate::library_secret::KeychainSecret;
use crate::local_model::{ModelChatMessage, ModelChatRole};
use effortline_core::conversation::{Conversation, TurnReply};
use effortline_core::library::{ActivityLibrary, LibraryError};
use tauri::Manager;

/// The most recent verbatim history the model reads. About 1,500 tokens, so the local model's
/// 6,144-token context keeps room for tool results and the reply.
const VIEW_TURNS: usize = 8;
const VIEW_CHARS: usize = 6_000;
/// The most of one reply the model reads again; a longer reply is cut.
const MAX_REPLY_CHARS: usize = 3_000;

/// Legacy rolling-summary marker retained strictly for `#[cfg(test)]` historical regression
/// comparisons (`A_current` vs live `memlayers` in `local_model_eval::memory_experiment`).
#[cfg(test)]
const LEGACY_SUMMARY_REQUEST: &str = "[App note: summarize our conversation so far.]";

fn cut(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn reply_text(reply: &TurnReply) -> String {
    match reply {
        // A quiet turn is an empty reply, as the model saw it.
        TurnReply::Quiet => String::new(),
        TurnReply::Text { text, .. } => cut(text, MAX_REPLY_CHARS),
    }
}

fn turn_chars(conversation: &Conversation, index: usize) -> usize {
    let turn = &conversation.turns[index];
    turn.user.chars().count() + reply_text(&turn.reply).chars().count()
}

/// The first of the newest turns (starting at or after `floor`) that fit `max_turns` and
/// `max_chars`. The newest turn always fits.
fn tail_start(
    conversation: &Conversation,
    floor: usize,
    max_turns: usize,
    max_chars: usize,
) -> usize {
    let mut start = conversation.turns.len();
    let mut chars = 0;
    while start > floor {
        let next = turn_chars(conversation, start - 1);
        let kept = conversation.turns.len() - start;
        if kept > 0 && (kept >= max_turns || chars + next > max_chars) {
            break;
        }
        chars += next;
        start -= 1;
    }
    start
}

/// The live chat tail as the model reads it before the newest message: ONLY the newest eligible
/// turns word for word, bounded by `VIEW_TURNS` and `VIEW_CHARS`. Older turns are accessed via
/// `search_chat_history` (L1) and `memlayers` L0 facts rather than a rolling summary.
pub(crate) fn history(conversation: &Conversation) -> Vec<ModelChatMessage> {
    #[cfg(test)]
    if let Some(summary) = &conversation.summary {
        return history_with_legacy_summary(conversation, summary);
    }
    let start = tail_start(conversation, 0, VIEW_TURNS, VIEW_CHARS);
    conversation.turns[start..]
        .iter()
        .flat_map(|turn| {
            [
                ModelChatMessage {
                    role: ModelChatRole::User,
                    text: turn.user.clone(),
                },
                ModelChatMessage {
                    role: ModelChatRole::Assistant,
                    text: reply_text(&turn.reply),
                },
            ]
        })
        .collect()
}

/// Historical rolling-summary view used ONLY by `#[cfg(test)]` `A_current` regression benchmarks.
#[cfg(test)]
fn history_with_legacy_summary(
    conversation: &Conversation,
    summary: &effortline_core::conversation::ConversationSummary,
) -> Vec<ModelChatMessage> {
    let summary_pair = [
        ModelChatMessage {
            role: ModelChatRole::User,
            text: LEGACY_SUMMARY_REQUEST.to_owned(),
        },
        ModelChatMessage {
            role: ModelChatRole::Assistant,
            text: summary.text.clone(),
        },
    ];
    let start = tail_start(conversation, summary.turns_covered, VIEW_TURNS, VIEW_CHARS);
    let turns = conversation.turns[start..].iter().flat_map(|turn| {
        [
            ModelChatMessage {
                role: ModelChatRole::User,
                text: turn.user.clone(),
            },
            ModelChatMessage {
                role: ModelChatRole::Assistant,
                text: reply_text(&turn.reply),
            },
        ]
    });
    summary_pair.into_iter().chain(turns).collect()
}

/// Use the library under its lock, opening it first. `create` makes a new library when none
/// exists; otherwise `Ok(None)` means there is none yet. A storage failure drops the session, so
/// the next use recovers first, as an import does.
pub(crate) fn with_library<T>(
    app: &tauri::AppHandle,
    create: bool,
    use_library: impl FnOnce(&mut ActivityLibrary) -> Result<T, LibraryError>,
) -> Result<Option<T>, ()> {
    let directory = app
        .path()
        .app_local_data_dir()
        .map_err(|_| ())?
        .join("library");
    let state = app.state::<LibraryState>();
    let mut session = state.0.lock().map_err(|_| ())?;
    if session.is_none() {
        if !create && !crate::investigation::library_exists(&directory).map_err(|_| ())? {
            return Ok(None);
        }
        let provider = KeychainSecret::library(&directory);
        *session = Some(ActivityLibrary::open(&directory, &provider).map_err(|_| ())?);
    }
    let library = session.as_mut().ok_or(())?;
    match use_library(library) {
        Ok(value) => Ok(Some(value)),
        Err(_) => {
            *session = None;
            Err(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use effortline_core::conversation::ConversationTurn;

    fn chat(turns: usize, reply_chars: usize) -> Conversation {
        Conversation {
            turns: (0..turns)
                .map(|index| ConversationTurn {
                    day: "2026-11-16".to_owned(),
                    user: format!("question {index}"),
                    reply: TurnReply::Text {
                        text: "x".repeat(reply_chars),
                        citations: Vec::new(),
                    },
                })
                .collect(),
            summary: None,
        }
    }

    #[test]
    fn a_short_chat_is_read_whole_without_any_rolling_summary() {
        let conversation = chat(VIEW_TURNS, 100);
        let read = history(&conversation);
        assert_eq!(read.len(), VIEW_TURNS * 2);
        assert_eq!(read[0].text, "question 0");
    }

    #[test]
    fn a_long_chat_keeps_only_the_bounded_verbatim_tail() {
        let conversation = chat(VIEW_TURNS + 4, 100);
        let read = history(&conversation);
        assert_eq!(read.len(), VIEW_TURNS * 2);
        assert_eq!(read[0].text, "question 4");
        assert_eq!(read[read.len() - 2].text, "question 11");
    }

    #[test]
    fn long_replies_stay_bounded_within_view_chars_and_max_reply_chars() {
        let conversation = chat(4, 2_500);
        let read = history(&conversation);
        let chars: usize = read
            .iter()
            .map(|message| message.text.chars().count())
            .sum();
        assert!(chars <= VIEW_CHARS, "{chars}");
        assert_eq!(read.last().unwrap().text.chars().count(), 2_500);

        let huge = chat(1, 50_000);
        assert_eq!(
            history(&huge)[1].text.chars().count(),
            MAX_REPLY_CHARS + 1,
            "cut, with an ellipsis"
        );
    }
}
