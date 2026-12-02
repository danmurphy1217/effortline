//! The pi harness for the D11 trial. Development only; nothing here ships.
//!
//! Rust starts a llama.cpp server on 127.0.0.1 with the same model file and the pi runner in
//! `tools/pi-trial/`, then drives the runner over stdin and stdout, one JSON object per line. pi
//! runs the agent loop and sees the same three read tools as the app's chat. Rust runs the tools,
//! owns all athlete data, and attaches citations the way the app's chat turn does.

use super::harness::{eval_today, native_prompt_sha256, ChatHarness, HarnessError, HarnessTurn};
use crate::chat_tools::{tools_json, Calendar, LibraryTools};
use crate::investigation::{
    dated_message, free_text_chat_response, is_quiet, TrainingChatResponse, CHAT_SYSTEM_PROMPT,
    MAX_TOOL_CALLS, VERSION,
};
use effortline_core::library::ActivityLibrary;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// pi keeps a fixed 4,096-token safety margin below the context window.
const SERVER_CONTEXT_TOKENS: u32 = 8192;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RunnerInput<'a> {
    Turn {
        system_prompt: String,
        /// The tools as the OpenAI-style JSON array that the native harness also uses.
        tools_json: String,
        max_tool_calls: usize,
        history: Vec<HistoryMessage<'a>>,
        message: &'a str,
        temperature: f32,
        max_tokens: usize,
    },
    ToolResult {
        call_id: String,
        ok: bool,
        text: String,
    },
}

#[derive(Serialize)]
struct HistoryMessage<'a> {
    role: HistoryRole,
    text: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum HistoryRole {
    User,
    Assistant,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum RunnerOutput {
    ToolCall {
        call_id: String,
        name: String,
        /// The model's arguments as a JSON object string.
        arguments: String,
    },
    TurnEnd {
        reply: Option<String>,
        /// A model or server failure, not an empty reply.
        error: Option<String>,
    },
}

struct Runner {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Runner {
    fn send(&mut self, input: &RunnerInput<'_>) -> Result<(), HarnessError> {
        let line = serde_json::to_string(input).map_err(|_| HarnessError::ModelFailed)?;
        writeln!(self.stdin, "{line}").map_err(|_| HarnessError::ModelFailed)?;
        self.stdin.flush().map_err(|_| HarnessError::ModelFailed)
    }

    fn receive(&mut self) -> Result<RunnerOutput, HarnessError> {
        let mut line = String::new();
        match self.stdout.read_line(&mut line) {
            Ok(0) | Err(_) => Err(HarnessError::ModelFailed),
            Ok(_) => serde_json::from_str(&line).map_err(|_| HarnessError::ModelFailed),
        }
    }
}

pub(super) struct PiHarness {
    server: Child,
    runner_process: Child,
    runner: Mutex<Runner>,
}

fn repository_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join(relative)
}

impl PiHarness {
    /// Start the model server and the runner. Panics with a setup hint when a part is missing.
    pub(super) fn start(model_path: &Path) -> Self {
        let server_binary = repository_path("target/pi-trial/llama-server");
        let runner_script = repository_path("tools/pi-trial/runner.mjs");
        assert!(
            server_binary.exists(),
            "run tools/pi-trial/build-llama-server.sh first"
        );
        assert!(
            repository_path("tools/pi-trial/node_modules").exists(),
            "run pnpm --dir tools/pi-trial install --frozen-lockfile first"
        );
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("find a free local port")
            .port();
        let server = Command::new(&server_binary)
            .arg("--model")
            .arg(model_path)
            .args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .args(["--ctx-size", &SERVER_CONTEXT_TOKENS.to_string()])
            .args(["--parallel", "1", "--n-gpu-layers", "99"])
            .args(["--no-webui", "--offline", "--reasoning", "off"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start llama-server");
        let health = format!("http://127.0.0.1:{port}/health");
        let started_at = Instant::now();
        while ureq::get(&health).call().is_err() {
            assert!(
                started_at.elapsed() < Duration::from_secs(120),
                "llama-server did not become ready"
            );
            std::thread::sleep(Duration::from_millis(250));
        }
        let mut runner_process = Command::new("node")
            .arg(&runner_script)
            .arg(format!("http://127.0.0.1:{port}/v1"))
            .env("PI_OFFLINE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start the pi runner with node");
        let runner = Runner {
            stdin: runner_process.stdin.take().expect("runner stdin"),
            stdout: BufReader::new(runner_process.stdout.take().expect("runner stdout")),
        };
        Self {
            server,
            runner_process,
            runner: Mutex::new(runner),
        }
    }

    fn run_turn(
        &self,
        library: &ActivityLibrary,
        history: &[(&'static str, &'static str)],
        message: &str,
        decisions: &mut Vec<&'static str>,
        tool_calls: &mut Vec<String>,
        tool_results: &mut Vec<String>,
    ) -> Result<(Option<String>, Vec<String>), HarnessError> {
        let mut runner = self.runner.lock().map_err(|_| HarnessError::ModelFailed)?;
        let message = dated_message(&eval_today(), &[], message);
        runner.send(&RunnerInput::Turn {
            system_prompt: CHAT_SYSTEM_PROMPT.trim_end().to_owned(),
            tools_json: tools_json(),
            max_tool_calls: MAX_TOOL_CALLS,
            history: history
                .iter()
                .flat_map(|(user, assistant)| {
                    [
                        HistoryMessage {
                            role: HistoryRole::User,
                            text: user,
                        },
                        HistoryMessage {
                            role: HistoryRole::Assistant,
                            text: assistant,
                        },
                    ]
                })
                .collect(),
            message: &message,
            temperature: crate::local_model::SAMPLING_TEMPERATURE,
            max_tokens: crate::local_model::MAX_OUTPUT_TOKENS,
        })?;
        // The same citation rule as the app's chat turn: measures first, else the listing.
        let tools = LibraryTools::new(library, Calendar::Utc);
        let (mut measured, mut listed) = (Vec::new(), Vec::new());
        loop {
            match runner.receive()? {
                RunnerOutput::ToolCall {
                    call_id,
                    name,
                    arguments,
                } => {
                    decisions.push("call_tool");
                    tool_calls.push(format!("{name} {arguments}"));
                    let outcome = tools.call(&name, &arguments);
                    if outcome.ok {
                        tool_results.push(outcome.text.clone());
                    }
                    if outcome.measured {
                        measured.extend(outcome.citations);
                    } else {
                        listed.extend(outcome.citations);
                    }
                    runner.send(&RunnerInput::ToolResult {
                        call_id,
                        ok: outcome.ok,
                        text: outcome.text,
                    })?;
                }
                RunnerOutput::TurnEnd { reply, error } => {
                    if error.is_some() {
                        return Err(HarnessError::ModelFailed);
                    }
                    decisions.push("reply");
                    let mut citations = if measured.is_empty() {
                        listed
                    } else {
                        measured
                    };
                    let mut seen = std::collections::HashSet::new();
                    citations.retain(|id: &String| seen.insert(id.clone()));
                    return Ok((reply, citations));
                }
            }
        }
    }
}

impl ChatHarness for PiHarness {
    fn name(&self) -> &'static str {
        "pi"
    }

    fn prompt_sha256(&self) -> String {
        native_prompt_sha256()
    }

    fn turn(
        &self,
        library: &ActivityLibrary,
        history: &[(&'static str, &'static str)],
        message: &str,
        memory: &str,
    ) -> HarnessTurn {
        assert!(
            memory.is_empty(),
            "the pi trial runs without athlete memory"
        );
        let mut decisions = Vec::new();
        let mut tool_calls = Vec::new();
        let mut tool_results = Vec::new();
        match self.run_turn(
            library,
            history,
            message,
            &mut decisions,
            &mut tool_calls,
            &mut tool_results,
        ) {
            Ok((reply, citations)) => HarnessTurn {
                // The app's rule: silence without a read is a quiet turn.
                response: match reply.as_deref().unwrap_or_default() {
                    text if is_quiet(text, !tool_calls.is_empty()) => {
                        TrainingChatResponse::Quiet { version: VERSION }
                    }
                    text => free_text_chat_response(text, citations),
                },
                decisions,
                tool_calls,
                tool_results: tool_results.clone(),
                stages: Vec::new(),
                error: None,
            },
            Err(error) => HarnessTurn {
                response: free_text_chat_response("", Vec::new()),
                decisions,
                tool_calls,
                tool_results: tool_results.clone(),
                stages: Vec::new(),
                error: Some(error),
            },
        }
    }
}

impl Drop for PiHarness {
    fn drop(&mut self) {
        for child in [&mut self.runner_process, &mut self.server] {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
