//! The pi harness for the D11 trial. Development only; nothing here ships.
//!
//! Rust starts a llama.cpp server on 127.0.0.1 with the same model file and the pi runner in
//! `tools/pi-trial/`, then drives the runner over stdin and stdout, one JSON object per line. pi
//! runs the agent loop and sees one tool, the running comparison. Rust runs that tool, owns all
//! athlete data, and shows its evidence the way the Rust orchestration does.

use super::harness::{native_prompt_sha256, ChatHarness, HarnessError, HarnessTurn};
use crate::investigation::{
    free_text_chat_response, run_chat_tool, ChatEvidence, TrainingChatError, CHAT_SYSTEM_PROMPT,
    COMPARE_RUNNING_DESCRIPTION, COMPARE_RUNNING_TOOL,
};
use effortline_core::investigation::investigate_recent_running;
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
        system_prompt: &'static str,
        tool: ToolSpec,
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
struct ToolSpec {
    name: &'static str,
    description: &'static str,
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
    ) -> Result<(Option<String>, Option<ChatEvidence>), HarnessError> {
        let mut runner = self.runner.lock().map_err(|_| HarnessError::ModelFailed)?;
        runner.send(&RunnerInput::Turn {
            system_prompt: CHAT_SYSTEM_PROMPT,
            tool: ToolSpec {
                name: COMPARE_RUNNING_TOOL,
                description: COMPARE_RUNNING_DESCRIPTION,
            },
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
            message,
            temperature: crate::local_model::SAMPLING_TEMPERATURE,
            max_tokens: crate::local_model::MAX_OUTPUT_TOKENS,
        })?;
        let mut evidence = None;
        loop {
            match runner.receive()? {
                RunnerOutput::ToolCall { call_id, name } => {
                    decisions.push("call_tool");
                    let outcome = run_chat_tool(&name, &mut || {
                        investigate_recent_running(library)
                            .map_err(|failure| TrainingChatError::Library(failure.into()))
                    });
                    if outcome.evidence.is_some() {
                        evidence = outcome.evidence;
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
                    return Ok((reply, evidence));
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
    ) -> HarnessTurn {
        let mut decisions = Vec::new();
        match self.run_turn(library, history, message, &mut decisions) {
            Ok((reply, evidence)) => HarnessTurn {
                response: free_text_chat_response(
                    reply.as_deref().unwrap_or_default(),
                    evidence.as_ref(),
                ),
                decisions,
                stages: Vec::new(),
                error: None,
            },
            Err(error) => HarnessTurn {
                response: free_text_chat_response("", None),
                decisions,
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
