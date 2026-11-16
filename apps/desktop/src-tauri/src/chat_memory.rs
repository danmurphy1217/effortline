//! The memory of the athlete's one long-running chat (founder, 2026-11-16). The encrypted library
//! keeps every turn. The model reads a running summary of the older turns and the newest turns
//! word for word. After a reply, when the unsummarized turns no longer fit `VIEW_TURNS` and
//! `VIEW_CHARS`, the same model folds the older ones into the summary and keeps the newest
//! `KEEP_TURNS` and `KEEP_CHARS` word for word. This follows the common pattern: summarize after a
//! reply, not before the next one, and keep a short tail verbatim.

use crate::library_save::LibraryState;
use crate::library_secret::KeychainSecret;
use crate::local_model::{ModelChatMessage, ModelChatRole, NativeChatMessage};
use effortline_core::conversation::{Conversation, ConversationSummary, TurnReply};
use effortline_core::library::{ActivityLibrary, LibraryError};
use tauri::Manager;

const COMPACTION_PROMPT: &str = include_str!("../prompts/chat-compaction.md");
/// The most unsummarized history the model reads. About 1,500 tokens, so the local model's
/// 6,144-token context keeps room for tool results and the reply.
const VIEW_TURNS: usize = 8;
const VIEW_CHARS: usize = 6_000;
/// What a compaction keeps word for word.
const KEEP_TURNS: usize = 3;
const KEEP_CHARS: usize = 3_000;
/// The most of one reply the model reads again; a longer reply is cut.
const MAX_REPLY_CHARS: usize = 3_000;
/// The most new text one compaction reads, so the local model can always fold it.
const MAX_FOLD_CHARS: usize = 8_000;
const MAX_SUMMARY_CHARS: usize = 2_000;
/// What the model reads in place of the turns the summary covers.
const SUMMARY_REQUEST: &str = "[App note: summarize our conversation so far.]";

fn covered(conversation: &Conversation) -> usize {
    conversation
        .summary
        .as_ref()
        .map_or(0, |summary| summary.turns_covered)
}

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

/// The first of the newest unsummarized turns that fit `max_turns` and `max_chars`. The newest
/// turn always fits.
fn tail_start(conversation: &Conversation, max_turns: usize, max_chars: usize) -> usize {
    let covered = covered(conversation);
    let mut start = conversation.turns.len();
    let mut chars = 0;
    while start > covered {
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

/// The chat as the model reads it before the newest message: the summary, then the newest turns.
/// When a compaction has not caught up, the oldest unsummarized turns are left out.
pub(crate) fn history(conversation: &Conversation) -> Vec<ModelChatMessage> {
    let summary = conversation.summary.iter().flat_map(|summary| {
        [
            ModelChatMessage {
                role: ModelChatRole::User,
                text: SUMMARY_REQUEST.to_owned(),
            },
            ModelChatMessage {
                role: ModelChatRole::Assistant,
                text: summary.text.clone(),
            },
        ]
    });
    let start = tail_start(conversation, VIEW_TURNS, VIEW_CHARS);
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
    summary.chain(turns).collect()
}

/// The end of the next batch of turns to fold into the summary, or `None` when the history fits.
pub(crate) fn next_fold(conversation: &Conversation) -> Option<usize> {
    let covered = covered(conversation);
    if tail_start(conversation, VIEW_TURNS, VIEW_CHARS) == covered {
        return None;
    }
    let keep = tail_start(conversation, KEEP_TURNS, KEEP_CHARS);
    let mut end = covered;
    let mut chars = 0;
    while end < keep {
        let next = turn_chars(conversation, end);
        if end > covered && chars + next > MAX_FOLD_CHARS {
            break;
        }
        chars += next;
        end += 1;
    }
    (end > covered).then_some(end)
}

/// The request that folds turns up to `end` into the summary. Each message shows its day, so a
/// date such as "this Saturday" keeps the day it was said. A weekday next to each day made the
/// local model miscount dates (2026-11-16), so it is left out.
pub(crate) fn fold_messages(conversation: &Conversation, end: usize) -> Vec<NativeChatMessage> {
    let mut text = String::new();
    if let Some(summary) = &conversation.summary {
        text.push_str("Summary so far:\n");
        text.push_str(&summary.text);
        text.push_str("\n\n");
    }
    text.push_str("New messages:\n");
    for turn in &conversation.turns[covered(conversation)..end] {
        let reply = match &turn.reply {
            TurnReply::Quiet => "(no reply)".to_owned(),
            TurnReply::Text { text, .. } => cut(text, MAX_REPLY_CHARS),
        };
        text.push_str(&format!(
            "[{day}] Athlete: {user}\n[{day}] Effortline: {reply}\n",
            day = turn.day,
            user = turn.user,
        ));
    }
    vec![
        NativeChatMessage::System {
            content: COMPACTION_PROMPT.trim_end().to_owned(),
        },
        NativeChatMessage::User { content: text },
    ]
}

/// The new summary, covering turns up to `end`, or `None` when the model wrote nothing.
pub(crate) fn summary(text: &str, end: usize) -> Option<ConversationSummary> {
    let text = text.trim();
    (!text.is_empty()).then(|| ConversationSummary {
        text: cut(text, MAX_SUMMARY_CHARS),
        turns_covered: end,
    })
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
        let provider = KeychainSecret {
            directory: &directory,
            service: "com.danmurphy.effortline.library.v1",
            account: "primary",
        };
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
    fn a_short_chat_is_read_whole_and_never_folded() {
        let conversation = chat(VIEW_TURNS, 100);
        assert_eq!(history(&conversation).len(), VIEW_TURNS * 2);
        assert_eq!(next_fold(&conversation), None);
    }

    #[test]
    fn a_chat_past_the_view_folds_all_but_the_newest_turns_and_reads_the_summary_first() {
        let mut conversation = chat(VIEW_TURNS + 1, 100);
        let end = next_fold(&conversation).unwrap();
        assert_eq!(end, VIEW_TURNS + 1 - KEEP_TURNS, "the newest turns stay");
        let request = fold_messages(&conversation, end);
        let NativeChatMessage::User { content } = &request[1] else {
            panic!("the turns go in one user message");
        };
        assert!(content.contains("[2026-11-16] Athlete: question 0"));
        assert!(!content.contains(&format!("question {end}")));

        conversation.summary = summary("  Racing 70 km on 2026-11-21.  ", end);
        assert_eq!(next_fold(&conversation), None);
        let read = history(&conversation);
        assert_eq!(read[0].text, SUMMARY_REQUEST);
        assert_eq!(read[1].text, "Racing 70 km on 2026-11-21.");
        assert_eq!(read.len(), 2 + KEEP_TURNS * 2);
        assert_eq!(read[2].text, format!("question {end}"));
    }

    #[test]
    fn long_replies_fold_by_size_and_the_view_stays_bounded_when_a_fold_has_not_run() {
        let conversation = chat(4, 2_500);
        assert_eq!(
            next_fold(&conversation),
            Some(3),
            "only the newest turn fits"
        );
        let read = history(&conversation);
        let chars: usize = read
            .iter()
            .map(|message| message.text.chars().count())
            .sum();
        assert!(chars <= VIEW_CHARS, "{chars}");
        assert_eq!(read.last().unwrap().text.chars().count(), 2_500);

        let huge = chat(1, 50_000);
        assert_eq!(next_fold(&huge), None, "a single turn is never folded");
        assert_eq!(
            history(&huge)[1].text.chars().count(),
            MAX_REPLY_CHARS + 1,
            "cut, with an ellipsis"
        );
    }

    #[test]
    fn a_fold_reads_a_bounded_batch_and_an_empty_summary_is_no_summary() {
        let conversation = chat(40, 1_000);
        let end = next_fold(&conversation).unwrap();
        assert!(
            end < 40 - KEEP_TURNS,
            "a long backlog folds over several runs"
        );
        let NativeChatMessage::User { content } = &fold_messages(&conversation, end)[1] else {
            panic!("the turns go in one user message");
        };
        assert!(content.chars().count() <= MAX_FOLD_CHARS + 1_000);
        assert_eq!(summary("  \n", 3), None);
        assert_eq!(
            summary(&"y".repeat(5_000), 3).unwrap().text.chars().count(),
            MAX_SUMMARY_CHARS + 1
        );
    }
}
