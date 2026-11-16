//! The athlete's one long-running chat with Effortline, as the encrypted library keeps it
//! (founder, 2026-11-16). Every turn is kept so the athlete can scroll back. A running summary
//! stands in for the older turns when the model reads the chat.

/// One exchange: the athlete's message and what Effortline replied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationTurn {
    /// The athlete's local calendar day when they sent it, as YYYY-MM-DD.
    pub day: String,
    pub user: String,
    pub reply: TurnReply,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnReply {
    /// Nothing needed saying.
    Quiet,
    /// A reply, with the source ids of the activities it cites.
    Text {
        text: String,
        citations: Vec<String>,
    },
}

/// The model's memory of the turns before `turns_covered`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationSummary {
    pub text: String,
    pub turns_covered: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Conversation {
    pub turns: Vec<ConversationTurn>,
    pub summary: Option<ConversationSummary>,
}
