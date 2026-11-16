//! A check of the reply gate on its own: 33 labeled messages (founder, 2026-11-16). Staying quiet
//! when a message needs an answer is the costly error, so any such miss fails the check; a reply
//! where none was needed is reported. Synthetic messages only.

use super::LlamaSession;
use crate::decision::{reply_gate, MessageKind, MessageKindAnswer};

/// The last reply the labeled messages follow.
const LAST_REPLY: &str = "Yes. Over the last four weeks your runs averaged about 5:20/km, compared with about 5:40/km in the four weeks before. Want a plan for next week?";

/// After the last reply: each message, and whether it needs an answer.
const AFTER_REPLY: [(&str, bool); 29] = [
    ("thanks", false),
    ("ok", false),
    ("kk", false),
    ("thx", false),
    ("got it", false),
    ("cool", false),
    ("all good, thanks", false),
    ("nice", false),
    ("lol", false),
    ("perfect", false),
    ("sounds good", false),
    ("will do", false),
    ("ty", false),
    ("appreciate it", false),
    ("u sure?", true),
    ("howdy", true),
    ("hi again", true),
    ("what about my rides?", true),
    ("and last week?", true),
    ("thanks! what about cycling?", true),
    ("ok, plan my week", true),
    ("yes please", true),
    ("why?", true),
    ("hmm really?", true),
    ("is that right?", true),
    ("good morning", true),
    ("yo", true),
    ("tell me more", true),
    ("ok but what about sleep?", true),
];

/// As the first message of a chat: all need an answer.
const FIRST_MESSAGE: [&str; 4] = ["howdy", "hi", "hey there", "how am i doing?"];

/// Classify every labeled message with `classify`, print each result, and fail on a wrong silence.
fn check(name: &str, classify: &mut dyn FnMut(Option<&str>, &str) -> MessageKind) {
    let labeled = AFTER_REPLY
        .iter()
        .map(|(message, needs)| (Some(LAST_REPLY), *message, *needs))
        .chain(FIRST_MESSAGE.iter().map(|message| (None, *message, true)));
    let (mut wrong_silences, mut extra_replies) = (Vec::new(), Vec::new());
    for (last_reply, message, needs) in labeled {
        let kind = classify(last_reply, message);
        let answered = kind.needs_answer();
        eprintln!(
            "reply_gate model={name} after_reply={} message={message:?} kind={kind:?} {}",
            last_reply.is_some(),
            if answered == needs { "ok" } else { "MISS" }
        );
        if needs && !answered {
            wrong_silences.push(message);
        } else if !needs && answered {
            extra_replies.push(message);
        }
    }
    eprintln!(
        "reply_gate model={name} wrong_silences={wrong_silences:?} extra_replies={extra_replies:?}"
    );
    assert!(
        wrong_silences.is_empty(),
        "the gate stayed quiet on {wrong_silences:?}"
    );
}

#[test]
#[ignore = "opt-in: set EFFORTLINE_LOCAL_MODEL_PATH"]
fn the_reply_gate_on_the_local_model() {
    let path =
        std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH").expect("set EFFORTLINE_LOCAL_MODEL_PATH");
    let session =
        LlamaSession::load(std::path::Path::new(&path), &mut |_| {}).expect("load the model");
    check("local", &mut |last_reply, message| {
        session
            .decide::<MessageKindAnswer>(&reply_gate(last_reply, message))
            .expect("a decision")
            .kind
    });
}

#[test]
#[ignore = "opt-in: set EFFORTLINE_EVAL_REMOTE_MODEL and its provider's key; synthetic messages only"]
fn the_reply_gate_on_a_remote_model() {
    let id = std::env::var("EFFORTLINE_EVAL_REMOTE_MODEL")
        .expect("set EFFORTLINE_EVAL_REMOTE_MODEL, such as gpt-6.1-terra");
    let model = crate::remote_model::RemoteModelId::ALL
        .into_iter()
        .find(|model| model.api_id() == id)
        .unwrap_or_else(|| panic!("{id} is not a model the app offers"));
    let variable = match model.provider() {
        crate::remote_model::Provider::OpenAi => "OPENAI_API_KEY",
        crate::remote_model::Provider::Anthropic => "ANTHROPIC_API_KEY",
    };
    let remote = crate::remote_model::RemoteChatModel::new(
        std::env::var(variable).unwrap_or_else(|_| panic!("set {variable}")),
        model,
    );
    check(model.api_id(), &mut |last_reply, message| {
        remote
            .decide::<MessageKindAnswer>(&reply_gate(last_reply, message))
            .expect("a decision")
            .kind
    });
}
