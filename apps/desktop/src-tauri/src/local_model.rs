//! User-managed local model installation and replaceable inference adapter.
//! No prompt, output, or activity values are written to diagnostics.

use crate::investigation::ModelInput;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::Channel;
use tauri::Manager;

const NO_THINK_PROMPT: &str = include_str!("../prompts/no-think.md");
const RUNNING_COMPARISON_SPARSE_PROMPT: &str =
    include_str!("../prompts/running-comparison-sparse.md");
const RUNNING_COMPARISON_PROMPT: &str = include_str!("../prompts/running-comparison.md");

/// Qwen3.5-4B, which answers fast or thinks first (D11).
pub const MODEL_FILE_NAME: &str = "Qwen3.5-4B-Q4_K_M.gguf";
const MODEL_BYTES: u64 = 2_740_937_888;
const MODEL_SHA256: &str = "00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4";
const MODEL_URL: &str = "https://huggingface.co/unsloth/Qwen3.5-4B-GGUF/resolve/e87f176479d0855a907a41277aca2f8ee7a09523/Qwen3.5-4B-Q4_K_M.gguf?download=true";
/// Model files from earlier versions, removed once the current one is installed.
const PREVIOUS_MODEL_FILES: [&str; 2] = [
    "Qwen_Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
    "Qwen_Qwen3-1.7B-Q4_K_M.gguf",
];
const MODEL_VERSION: u8 = 1;
/// Greedy sampling, so a reply is repeatable for the same input.
pub(crate) const SAMPLING_TEMPERATURE: f32 = 0.0;
pub(crate) const MAX_OUTPUT_TOKENS: usize = 1200;

/// Whether the local model thinks before it replies. Thinking needs room for its reasoning as
/// well as the reply. A week's plan with tips needs more than 512 reply tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Thinking {
    Off,
    On,
}

impl Thinking {
    /// The context: the prompt, tool results, and the output.
    pub(crate) fn context_tokens(self) -> usize {
        match self {
            Self::Off => 6_144,
            Self::On => 12_288,
        }
    }

    /// The most the model may write in one call, reasoning included.
    pub(crate) fn output_tokens(self) -> usize {
        match self {
            Self::Off => MAX_OUTPUT_TOKENS,
            Self::On => 6_144,
        }
    }
}

/// The two ways the athlete can use the model on this Mac.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LocalMode {
    #[default]
    Fast,
    Thinking,
}

impl LocalMode {
    pub(crate) const ALL: [Self; 2] = [Self::Fast, Self::Thinking];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Fast => "Qwen3.5 4B",
            Self::Thinking => "Qwen3.5 4B Thinking",
        }
    }

    pub(crate) fn detail(self) -> &'static str {
        match self {
            Self::Fast => "Fast",
            Self::Thinking => "Smarter, slower",
        }
    }

    pub(crate) fn thinking(self) -> Thinking {
        match self {
            Self::Fast => Thinking::Off,
            Self::Thinking => Thinking::On,
        }
    }
}
/// Set when the app quits, so a reply in progress stops at its next token and no model loads.
static QUITTING: AtomicBool = AtomicBool::new(false);

struct PartialFileCleanup {
    path: PathBuf,
    keep: bool,
}

impl Drop for PartialFileCleanup {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub struct LocalModelState {
    installing: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    pub(super) operation: Arc<Mutex<()>>,
    verified_artifact: Arc<Mutex<Option<ModelArtifactIdentity>>>,
    /// Kept loaded after the first use, so later messages do not wait for the model to load.
    chat_model: Arc<Mutex<Option<ChatModel>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelArtifactIdentity {
    length: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed_seconds: i64,
    #[cfg(unix)]
    changed_nanoseconds: i64,
}

fn model_artifact_identity(path: &Path) -> Option<ModelArtifactIdentity> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(ModelArtifactIdentity {
            length: metadata.len(),
            modified,
            device: metadata.dev(),
            inode: metadata.ino(),
            changed_seconds: metadata.ctime(),
            changed_nanoseconds: metadata.ctime_nsec(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(ModelArtifactIdentity {
            length: metadata.len(),
            modified,
        })
    }
}

impl Default for LocalModelState {
    fn default() -> Self {
        Self {
            installing: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            operation: Arc::new(Mutex::new(())),
            verified_artifact: Arc::new(Mutex::new(None)),
            chat_model: Arc::new(Mutex::new(None)),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelStatus {
    pub version: u8,
    pub installed: bool,
    pub installing: bool,
    pub download_bytes: u64,
    pub required_storage_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelInstallProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub stage: ModelInstallStage,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelInstallStage {
    Downloading,
    Verifying,
    Installed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalModelError {
    LocationUnavailable,
    InstallInProgress,
    DownloadFailed,
    VerificationFailed,
    Cancelled,
    RemovalFailed,
    ModelLoadFailed,
    InferenceFailed,
}

fn model_path(app: &tauri::AppHandle) -> Result<PathBuf, LocalModelError> {
    app.path()
        .app_local_data_dir()
        .map(|path| path.join("models").join(MODEL_FILE_NAME))
        .map_err(|_| LocalModelError::LocationUnavailable)
}

#[tauri::command]
pub fn local_model_status(
    app: tauri::AppHandle,
    state: tauri::State<'_, LocalModelState>,
) -> Result<ModelStatus, LocalModelError> {
    let path = model_path(&app)?;
    Ok(ModelStatus {
        version: MODEL_VERSION,
        installed: path.is_file(),
        installing: state.installing.load(Ordering::SeqCst),
        download_bytes: MODEL_BYTES,
        required_storage_bytes: MODEL_BYTES,
    })
}

#[tauri::command]
pub async fn install_local_model(
    app: tauri::AppHandle,
    state: tauri::State<'_, LocalModelState>,
    progress: Channel<ModelInstallProgress>,
) -> Result<ModelStatus, LocalModelError> {
    if state.installing.swap(true, Ordering::SeqCst) {
        return Err(LocalModelError::InstallInProgress);
    }
    state.cancelled.store(false, Ordering::SeqCst);
    let destination = match model_path(&app) {
        Ok(path) => path,
        Err(error) => {
            state.installing.store(false, Ordering::SeqCst);
            return Err(error);
        }
    };
    let state = app.state::<LocalModelState>().inner().clone_state();
    let state_for_cleanup = state.clone_state();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let _install_guard = state
            .operation
            .lock()
            .map_err(|_| LocalModelError::DownloadFailed)?;
        let partial = destination.with_extension("gguf.part");
        let result = install_model(&destination, &partial, &state.cancelled, &progress);
        state.installing.store(false, Ordering::SeqCst);
        result?;
        if let Ok(mut verified_artifact) = state.verified_artifact.lock() {
            *verified_artifact = None;
        }
        Ok(ModelStatus {
            version: MODEL_VERSION,
            installed: true,
            installing: false,
            download_bytes: MODEL_BYTES,
            required_storage_bytes: MODEL_BYTES,
        })
    })
    .await
    .unwrap_or(Err(LocalModelError::DownloadFailed));
    if result.is_err() {
        state_for_cleanup.installing.store(false, Ordering::SeqCst);
    }
    result
}

fn install_model(
    destination: &Path,
    partial: &Path,
    cancelled: &AtomicBool,
    progress: &Channel<ModelInstallProgress>,
) -> Result<(), LocalModelError> {
    let mut partial_cleanup = PartialFileCleanup {
        path: partial.to_path_buf(),
        keep: false,
    };
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|_| LocalModelError::LocationUnavailable)?;
    }
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(15))
        .timeout_read(std::time::Duration::from_secs(15))
        .build();
    let response = agent
        .get(MODEL_URL)
        .set("User-Agent", "Effortline/0.1 local-model-installer")
        .call()
        .map_err(|_| LocalModelError::DownloadFailed)?;
    if response
        .header("Content-Length")
        .and_then(|value| value.parse::<u64>().ok())
        != Some(MODEL_BYTES)
    {
        return Err(LocalModelError::VerificationFailed);
    }
    let mut reader = response.into_reader();
    let mut file = std::fs::File::create(partial).map_err(|_| LocalModelError::DownloadFailed)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut count = 0u64;
    let mut last_reported = 0u64;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            drop(file);
            let _ = std::fs::remove_file(partial);
            let _ = progress.send(ModelInstallProgress {
                downloaded_bytes: count,
                total_bytes: MODEL_BYTES,
                stage: ModelInstallStage::Cancelled,
            });
            return Err(LocalModelError::Cancelled);
        }
        let read = match reader.read(&mut buffer) {
            Ok(read) => read,
            Err(_) if cancelled.load(Ordering::SeqCst) => {
                drop(file);
                let _ = std::fs::remove_file(partial);
                let _ = progress.send(ModelInstallProgress {
                    downloaded_bytes: count,
                    total_bytes: MODEL_BYTES,
                    stage: ModelInstallStage::Cancelled,
                });
                return Err(LocalModelError::Cancelled);
            }
            Err(_) => return Err(LocalModelError::DownloadFailed),
        };
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])
            .map_err(|_| LocalModelError::DownloadFailed)?;
        hasher.update(&buffer[..read]);
        count = count.saturating_add(read as u64);
        if count - last_reported >= 1_048_576 {
            last_reported = count;
            let _ = progress.send(ModelInstallProgress {
                downloaded_bytes: count,
                total_bytes: MODEL_BYTES,
                stage: ModelInstallStage::Downloading,
            });
        }
    }
    let _ = progress.send(ModelInstallProgress {
        downloaded_bytes: count,
        total_bytes: MODEL_BYTES,
        stage: ModelInstallStage::Verifying,
    });
    file.sync_all()
        .map_err(|_| LocalModelError::DownloadFailed)?;
    let digest = format!("{:x}", hasher.finalize());
    if !digest_matches(count, &digest, MODEL_BYTES, MODEL_SHA256) {
        drop(file);
        let _ = std::fs::remove_file(partial);
        return Err(LocalModelError::VerificationFailed);
    }
    drop(file);
    std::fs::rename(partial, destination).map_err(|_| LocalModelError::DownloadFailed)?;
    partial_cleanup.keep = true;
    remove_previous_models(destination);
    let _ = progress.send(ModelInstallProgress {
        downloaded_bytes: count,
        total_bytes: MODEL_BYTES,
        stage: ModelInstallStage::Installed,
    });
    Ok(())
}

/// Remove model files from earlier versions next to the installed model. A file that cannot be
/// removed stays; it is only unused disk space.
fn remove_previous_models(installed: &Path) {
    let Some(directory) = installed.parent() else {
        return;
    };
    for name in PREVIOUS_MODEL_FILES {
        let _ = std::fs::remove_file(directory.join(name));
    }
}

#[tauri::command]
pub fn cancel_local_model_install(state: tauri::State<'_, LocalModelState>) -> bool {
    if !state.installing.load(Ordering::SeqCst) {
        return false;
    }
    state.cancelled.store(true, Ordering::SeqCst);
    true
}

#[tauri::command]
pub fn remove_local_model(
    app: tauri::AppHandle,
    state: tauri::State<'_, LocalModelState>,
) -> Result<(), LocalModelError> {
    if state.installing.load(Ordering::SeqCst) {
        return Err(LocalModelError::InstallInProgress);
    }
    let _guard = state
        .operation
        .try_lock()
        .map_err(|_| LocalModelError::InstallInProgress)?;
    let path = model_path(&app)?;
    if let Ok(mut chat_model) = state.chat_model.lock() {
        *chat_model = None;
    }
    if path.exists() {
        std::fs::remove_file(path).map_err(|_| LocalModelError::RemovalFailed)?;
    }
    if let Ok(mut verified_artifact) = state.verified_artifact.lock() {
        *verified_artifact = None;
    }
    Ok(())
}

// The core does not know about a runtime. This trait keeps the desktop adapter replaceable.
pub trait LocalModelRuntime: Send + Sync {
    fn explain(
        &self,
        model_path: &Path,
        input: &ModelInput,
        on_stage: &mut dyn FnMut(LocalModelStage),
    ) -> Result<ModelExplanation, LocalModelError>;
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelChatMessage {
    pub role: ModelChatRole,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelChatRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum EvidenceAlias {
    #[serde(rename = "E1")]
    E1,
    #[serde(rename = "E2")]
    E2,
    #[serde(rename = "E3")]
    E3,
    #[serde(rename = "E4")]
    E4,
    #[serde(rename = "E5")]
    E5,
    #[serde(rename = "E6")]
    E6,
}

impl EvidenceAlias {
    pub(super) fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::E1),
            1 => Some(Self::E2),
            2 => Some(Self::E3),
            3 => Some(Self::E4),
            4 => Some(Self::E5),
            5 => Some(Self::E6),
            _ => None,
        }
    }

    pub(super) const fn index(self) -> usize {
        match self {
            Self::E1 => 0,
            Self::E2 => 1,
            Self::E3 => 2,
            Self::E4 => 3,
            Self::E5 => 4,
            Self::E6 => 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct ModelRunEvidence {
    pub(super) source_id: EvidenceAlias,
    pub(super) started_at_unix_ms: i64,
    pub(super) duration_seconds: u64,
    pub(super) distance_m: f64,
    pub(super) pace_seconds_per_km: f64,
    pub(super) sample_count: usize,
    pub(super) heart_rate_sample_count: usize,
    pub(super) median_heart_rate_bpm: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelExplanation {
    pub text: String,
    pub citations: Vec<EvidenceAlias>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalModelStage {
    Loading,
    Generating,
    ParsingOutput,
    OutputMalformedJson,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedExplanation {
    pub text: String,
    pub citations: Vec<String>,
}

fn parse_generated_json<T: DeserializeOwned>(output: &[u8]) -> Result<T, LocalModelError> {
    let output = std::str::from_utf8(output).map_err(|_| LocalModelError::InferenceFailed)?;
    let bytes = output.as_bytes();

    #[cfg(test)]
    let mut last_category = None;
    for (start, byte) in bytes.iter().enumerate() {
        if *byte != b'{' {
            continue;
        }
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;

        for (offset, byte) in bytes.iter().enumerate().skip(start) {
            if in_string {
                if escaped {
                    escaped = false;
                } else if *byte == b'\\' {
                    escaped = true;
                } else if *byte == b'"' {
                    in_string = false;
                }
                continue;
            }

            match *byte {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        match serde_json::from_slice(&bytes[start..=offset]) {
                            Ok(parsed) => return Ok(parsed),
                            Err(error) => {
                                #[cfg(test)]
                                {
                                    last_category = Some(error.classify());
                                    if error.is_data() {
                                        let message = error.to_string();
                                        let issue = if message.starts_with("missing field") {
                                            [
                                                "action",
                                                "tool",
                                                "text",
                                                "scope",
                                                "citations",
                                                "name",
                                                "arguments",
                                            ]
                                            .into_iter()
                                            .find(|field| message.contains(field))
                                            .unwrap_or("unknown")
                                        } else if message.starts_with("unknown field") {
                                            "unknown field"
                                        } else if message.starts_with("invalid value") {
                                            "invalid value"
                                        } else {
                                            "other typed data mismatch"
                                        };
                                        eprintln!("typed model JSON data mismatch: {issue}");
                                    }
                                }
                                #[cfg(not(test))]
                                let _ = error;
                            }
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }

    #[cfg(test)]
    eprintln!("typed model JSON parse rejected; category {last_category:?}");
    Err(LocalModelError::InferenceFailed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ExplanationRejection {
    EmptyOrTooLong,
    MissingCitations,
    InvalidCitation,
    NumericClaim,
    UnsafeClaim,
    MissingHeartRate,
    UnsupportedVocabulary,
    DuplicateCitation,
}

const ALLOWED_WORDS: &[&str] = &[
    "the",
    "too",
    "few",
    "a",
    "an",
    "and",
    "but",
    "or",
    "of",
    "to",
    "in",
    "on",
    "between",
    "for",
    "is",
    "are",
    "was",
    "were",
    "this",
    "that",
    "both",
    "these",
    "those",
    "recent",
    "previous",
    "run",
    "runs",
    "group",
    "groups",
    "pace",
    "heart",
    "rate",
    "recorded",
    "records",
    "show",
    "shows",
    "suggest",
    "suggests",
    "pattern",
    "patterns",
    "difference",
    "differs",
    "different",
    "faster",
    "slower",
    "change",
    "changed",
    "comparison",
    "compared",
    "data",
    "cannot",
    "can",
    "not",
    "why",
    "what",
    "measured",
    "evidence",
    "supports",
    "limited",
    "incomplete",
    "reliable",
    "unavailable",
    "may",
    "might",
    "appear",
    "appears",
    "vary",
    "varies",
    "variation",
    "similar",
    "across",
    "while",
    "without",
    "enough",
    "activity",
    "activities",
    "running",
    "saved",
    "history",
    "compare",
    "their",
    "its",
    "as",
    "by",
    "also",
    "more",
    "less",
    "than",
    "has",
    "have",
    "with",
    "from",
    "there",
    "overall",
    "typical",
    "median",
    "observed",
    "record",
    "recordings",
    "indicate",
    "indicates",
    "wider",
    "spread",
    "do",
];

fn explanation_rejection(
    output: &ModelExplanation,
    allowed_source_ids: &[EvidenceAlias],
    heart_rate_available: bool,
) -> Option<ExplanationRejection> {
    let contains_unsupported_word = output
        .text
        .split(|character: char| !character.is_alphabetic())
        .filter(|word| !word.is_empty())
        .any(|word| !ALLOWED_WORDS.contains(&word.to_ascii_lowercase().as_str()));
    if output.text.trim().is_empty() || output.text.len() > 700 {
        return Some(ExplanationRejection::EmptyOrTooLong);
    }
    if output.citations.is_empty() && !allowed_source_ids.is_empty() {
        return Some(ExplanationRejection::MissingCitations);
    }
    if output.citations.len() > 6
        || output
            .citations
            .iter()
            .any(|citation| !allowed_source_ids.contains(citation))
    {
        return Some(ExplanationRejection::InvalidCitation);
    }
    if output.text.chars().any(|ch| ch.is_ascii_digit()) {
        return Some(ExplanationRejection::NumericClaim);
    }
    if [
        "because",
        "proves",
        "caused",
        "you should",
        "increase",
        "decrease",
        "diagnos",
    ]
    .iter()
    .any(|phrase| output.text.to_lowercase().contains(phrase))
    {
        return Some(ExplanationRejection::UnsafeClaim);
    }
    if !heart_rate_available && output.text.to_lowercase().contains("heart") {
        return Some(ExplanationRejection::MissingHeartRate);
    }
    if contains_unsupported_word {
        return Some(ExplanationRejection::UnsupportedVocabulary);
    }
    if output
        .citations
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len()
        != output.citations.len()
    {
        return Some(ExplanationRejection::DuplicateCitation);
    }
    None
}

pub fn validate_explanation(
    output: &ModelExplanation,
    allowed_source_ids: &[EvidenceAlias],
    heart_rate_available: bool,
) -> Result<ModelExplanation, LocalModelError> {
    if explanation_rejection(output, allowed_source_ids, heart_rate_available).is_some() {
        return Err(LocalModelError::InferenceFailed);
    }
    Ok(output.clone())
}

pub fn verify_installed_model(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut count = 0u64;
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                hasher.update(&buffer[..read]);
                count += read as u64;
            }
            Err(_) => return false,
        }
    }
    digest_matches(
        count,
        &format!("{:x}", hasher.finalize()),
        MODEL_BYTES,
        MODEL_SHA256,
    )
}

fn digest_matches(count: u64, digest: &str, expected_bytes: u64, expected_sha256: &str) -> bool {
    count == expected_bytes && digest == expected_sha256
}

/// A message in the model's own chat format, including tool calls and tool results (D11).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub(crate) enum NativeChatMessage {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        content: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<NativeToolCall>,
    },
    Tool {
        tool_call_id: String,
        content: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct NativeToolCall {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(rename = "type", default)]
    pub(crate) kind: NativeToolCallKind,
    pub(crate) function: NativeFunctionCall,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum NativeToolCallKind {
    #[default]
    Function,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct NativeFunctionCall {
    pub(crate) name: String,
    /// The arguments as a JSON string, as the chat format writes them.
    pub(crate) arguments: String,
}

/// Whether the model may call a tool in one model turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolUse {
    /// The model chooses whether to call a tool.
    Allowed,
    /// The model must reply in text without calling any tools.
    ReplyOnly,
}

/// Why one native chat model turn produced no output.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum NativeChatError {
    /// The conversation and tool results do not fit the model's context.
    ContextFull,
    Model(LocalModelError),
}

impl From<LocalModelError> for NativeChatError {
    fn from(error: LocalModelError) -> Self {
        Self::Model(error)
    }
}

/// The model's reply, parsed by llama.cpp's parser for this chat format.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct NativeAssistantOutput {
    #[serde(default)]
    pub(crate) content: Option<String>,
    #[serde(default)]
    pub(crate) tool_calls: Vec<NativeToolCall>,
    /// True when the reply reached `MAX_OUTPUT_TOKENS` before the model ended it.
    #[serde(skip)]
    pub(crate) cut_short: bool,
    /// Prompt tokens fed to the local model for this call.
    #[serde(skip)]
    pub(crate) prompt_tokens: usize,
    /// Output tokens generated by the local model for this call.
    #[serde(skip)]
    pub(crate) output_tokens: usize,
}

#[cfg(target_os = "macos")]
mod llama_runtime {
    use super::*;
    use llama_cpp_4::chat::{ChatApplyParams, ChatTemplates, GrammarTrigger, ToolChoice};
    use llama_cpp_4::common_sampler::{CommonSampler, CommonSamplerParams, GrammarSource};
    use llama_cpp_4::context::params::LlamaContextParams;
    use llama_cpp_4::llama_backend::LlamaBackend;
    use llama_cpp_4::llama_batch::LlamaBatch;
    use llama_cpp_4::model::params::LlamaModelParams;
    use llama_cpp_4::model::{AddBos, LlamaModel, Special};
    use llama_cpp_4::token::LlamaToken;
    use std::num::NonZeroU32;
    use std::pin::pin;

    pub struct LlamaCppRuntime;

    #[derive(Serialize)]
    struct ChatTemplateMessage {
        role: ChatTemplateRole,
        content: String,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "lowercase")]
    enum ChatTemplateRole {
        System,
        User,
    }

    /// Dedicated single-token tool-call openers declared by the template's lazy-grammar triggers.
    /// Restricting to single tokens avoids suppressing ordinary text tokens on formats whose
    /// triggers span multiple tokens.
    fn tool_call_trigger_tokens(
        triggers: &[GrammarTrigger],
        mut tokenize: impl FnMut(&str) -> Option<Vec<LlamaToken>>,
        is_eog: impl Fn(LlamaToken) -> bool,
    ) -> Vec<LlamaToken> {
        let mut banned = Vec::new();
        let mut push_unique = |token: LlamaToken| {
            if !is_eog(token) && !banned.contains(&token) {
                banned.push(token);
            }
        };
        for trigger in triggers {
            match trigger.kind.as_str() {
                "token" if trigger.token >= 0 => {
                    push_unique(LlamaToken(trigger.token));
                }
                "word" if !trigger.value.is_empty() => {
                    if let Some(tokens) = tokenize(&trigger.value) {
                        if let [token] = tokens.as_slice() {
                            push_unique(*token);
                        }
                    }
                }
                _ => {}
            }
        }
        banned
    }

    pub(super) struct LlamaSession {
        model: LlamaModel,
        backend: LlamaBackend,
    }

    impl LlamaSession {
        pub(super) fn load(
            model_path: &Path,
            on_stage: &mut dyn FnMut(LocalModelStage),
        ) -> Result<Self, LocalModelError> {
            on_stage(LocalModelStage::Loading);
            let mut backend = LlamaBackend::init().map_err(|_| LocalModelError::ModelLoadFailed)?;
            backend.void_logs();
            let params = pin!(LlamaModelParams::default().with_n_gpu_layers(99));
            let model = LlamaModel::load_from_file(&backend, model_path, &params)
                .map_err(|_| LocalModelError::ModelLoadFailed)?;
            Ok(Self { model, backend })
        }

        /// One decision, its answer constrained by the decision's schema. Thinking stays off.
        pub(super) fn decide<T: DeserializeOwned>(
            &self,
            decision: &crate::decision::Decision,
        ) -> Result<T, LocalModelError> {
            self.generate_json_with_schema(
                &[
                    ChatTemplateMessage {
                        role: ChatTemplateRole::System,
                        content: decision.instructions.to_owned(),
                    },
                    ChatTemplateMessage {
                        role: ChatTemplateRole::User,
                        content: decision.input.clone(),
                    },
                ],
                decision.schema.to_owned(),
                &mut |_| {},
            )
        }

        #[cfg(test)]
        pub(super) fn decide_with_usage<T: DeserializeOwned>(
            &self,
            decision: &crate::decision::Decision,
        ) -> Result<(T, usize, usize), LocalModelError> {
            self.generate_json_with_schema_with_usage(
                &[
                    ChatTemplateMessage {
                        role: ChatTemplateRole::System,
                        content: decision.instructions.to_owned(),
                    },
                    ChatTemplateMessage {
                        role: ChatTemplateRole::User,
                        content: decision.input.clone(),
                    },
                ],
                decision.schema.to_owned(),
                &mut |_| {},
            )
        }

        #[cfg(test)]
        pub(super) fn count_tokens(&self, text: &str) -> usize {
            if text.is_empty() {
                return 0;
            }
            self.model
                .str_to_token(text, AddBos::Never)
                .map(|t| t.len())
                .unwrap_or(0)
        }

        #[cfg(test)]
        pub(super) fn count_chat_prompt_tokens(
            &self,
            messages: &[NativeChatMessage],
            tools_json: &str,
            tool_use: ToolUse,
            thinking: super::Thinking,
        ) -> usize {
            let Ok(messages_json) = serde_json::to_string(messages) else {
                return 0;
            };
            let Ok(templates) = ChatTemplates::from_model(&self.model, None) else {
                return 0;
            };
            let enable_thinking = thinking == super::Thinking::On;
            let params = match tool_use {
                ToolUse::Allowed => templates.apply(
                    &ChatApplyParams::new(messages_json)
                        .with_tools(tools_json)
                        .with_tool_choice(ToolChoice::Auto)
                        .with_enable_thinking(enable_thinking),
                ),
                ToolUse::ReplyOnly => templates.apply(
                    &ChatApplyParams::new(messages_json)
                        .with_tool_choice(ToolChoice::None)
                        .with_enable_thinking(enable_thinking),
                ),
            };
            params
                .ok()
                .and_then(|p| self.model.str_to_token(&p.prompt, AddBos::Always).ok())
                .map(|t| t.len())
                .unwrap_or(0)
        }

        fn generate_typed_json<T: DeserializeOwned + JsonSchema>(
            &self,
            messages: &[ChatTemplateMessage],
            on_stage: &mut dyn FnMut(LocalModelStage),
        ) -> Result<T, LocalModelError> {
            let schema_json = serde_json::to_string(&schemars::schema_for!(T))
                .map_err(|_| LocalModelError::InferenceFailed)?;
            self.generate_json_with_schema(messages, schema_json, on_stage)
        }

        /// Output that follows `schema_json`, a JSON schema llama.cpp turns into a grammar.
        fn generate_json_with_schema<T: DeserializeOwned>(
            &self,
            messages: &[ChatTemplateMessage],
            schema_json: String,
            on_stage: &mut dyn FnMut(LocalModelStage),
        ) -> Result<T, LocalModelError> {
            self.generate_json_with_schema_with_usage(messages, schema_json, on_stage)
                .map(|(value, _, _)| value)
        }

        fn generate_json_with_schema_with_usage<T: DeserializeOwned>(
            &self,
            messages: &[ChatTemplateMessage],
            schema_json: String,
            on_stage: &mut dyn FnMut(LocalModelStage),
        ) -> Result<(T, usize, usize), LocalModelError> {
            let vocab = self.model.get_vocab();
            let mut context = self
                .model
                .new_context(
                    &self.backend,
                    LlamaContextParams::default()
                        .with_n_ctx(NonZeroU32::new(4096))
                        .with_n_batch(4096),
                )
                .map_err(|_| LocalModelError::ModelLoadFailed)?;
            let messages_json =
                serde_json::to_string(messages).map_err(|_| LocalModelError::InferenceFailed)?;
            let templates = ChatTemplates::from_model(&self.model, None)
                .map_err(|_| LocalModelError::ModelLoadFailed)?;
            let chat_params = templates
                .apply(
                    &ChatApplyParams::new(messages_json)
                        .with_json_schema(schema_json)
                        .with_enable_thinking(false),
                )
                .map_err(|_| LocalModelError::InferenceFailed)?;
            let tokens = self
                .model
                .str_to_token(&chat_params.prompt, AddBos::Always)
                .map_err(|_| LocalModelError::InferenceFailed)?;
            if tokens.is_empty() || tokens.len() > 3500 {
                return Err(LocalModelError::InferenceFailed);
            }
            let mut batch = LlamaBatch::new(4096, 1);
            for (index, token) in tokens.iter().copied().enumerate() {
                batch
                    .add(token, index as i32, &[0], index + 1 == tokens.len())
                    .map_err(|_| LocalModelError::InferenceFailed)?;
            }
            on_stage(LocalModelStage::Generating);
            context
                .decode(&mut batch)
                .map_err(|_| LocalModelError::InferenceFailed)?;
            let mut sampler_params = CommonSamplerParams::new();
            let mut sampler_scalars = sampler_params.scalars();
            sampler_scalars.temp = super::SAMPLING_TEMPERATURE;
            sampler_params.set_scalars(&sampler_scalars);
            sampler_params
                .set_grammar(&chat_params.grammar, GrammarSource::OutputFormat, false)
                .map_err(|_| LocalModelError::InferenceFailed)?;
            sampler_params
                .set_generation_prompt(chat_params.generation_prompt())
                .map_err(|_| LocalModelError::InferenceFailed)?;
            let mut sampler = CommonSampler::new(&self.model, &mut sampler_params)
                .map_err(|_| LocalModelError::InferenceFailed)?;
            let mut output = Vec::new();
            let mut output_tokens = 0usize;
            for position in tokens.len()..tokens.len() + super::MAX_OUTPUT_TOKENS {
                if super::QUITTING.load(Ordering::Relaxed) {
                    break;
                }
                let token = sampler
                    .sample(&mut context, batch.n_tokens() - 1, false)
                    .map_err(|_| LocalModelError::InferenceFailed)?;
                sampler.accept(token, true);
                if vocab.is_eog(token) {
                    break;
                }
                output_tokens += 1;
                output.extend(
                    self.model
                        .token_to_bytes(token, Special::Tokenize)
                        .map_err(|_| LocalModelError::InferenceFailed)?,
                );
                batch.clear();
                batch
                    .add(token, position as i32, &[0], true)
                    .map_err(|_| LocalModelError::InferenceFailed)?;
                context
                    .decode(&mut batch)
                    .map_err(|_| LocalModelError::InferenceFailed)?;
            }
            on_stage(LocalModelStage::ParsingOutput);
            let parsed = parse_generated_json(&output).map_err(|_| {
                on_stage(LocalModelStage::OutputMalformedJson);
                LocalModelError::InferenceFailed
            })?;
            Ok((parsed, tokens.len(), output_tokens))
        }

        /// One model turn in the model's own chat format, with the tools shown to it. Free text
        /// unless the model starts a tool call; llama.cpp's grammar for this format then applies
        /// and its parser reads the calls back (D11).
        pub(super) fn native_chat(
            &self,
            messages: &[NativeChatMessage],
            tools_json: &str,
            tool_use: ToolUse,
            thinking: super::Thinking,
            on_stage: &mut dyn FnMut(LocalModelStage),
            on_reply: &mut dyn FnMut(&str),
        ) -> Result<NativeAssistantOutput, NativeChatError> {
            let vocab = self.model.get_vocab();
            let context_tokens = thinking.context_tokens();
            let output_tokens = thinking.output_tokens();
            let mut context = self
                .model
                .new_context(
                    &self.backend,
                    LlamaContextParams::default()
                        .with_n_ctx(NonZeroU32::new(context_tokens as u32))
                        .with_n_batch(context_tokens as u32),
                )
                .map_err(|_| LocalModelError::ModelLoadFailed)?;
            let messages_json =
                serde_json::to_string(messages).map_err(|_| LocalModelError::InferenceFailed)?;
            let templates = ChatTemplates::from_model(&self.model, None)
                .map_err(|_| LocalModelError::ModelLoadFailed)?;
            let enable_thinking = thinking == super::Thinking::On;
            let apply_with_tools = || {
                templates
                    .apply(
                        &ChatApplyParams::new(messages_json.clone())
                            .with_tools(tools_json)
                            .with_tool_choice(ToolChoice::Auto)
                            .with_enable_thinking(enable_thinking),
                    )
                    .map_err(|_| LocalModelError::InferenceFailed)
            };
            // On ReplyOnly, omit `.with_tools(...)` so the template does not inject `<tools>`
            // definitions into the prompt. Keep a tool-aware reader so any stray tool markup is
            // still stripped from the reply/stream and its single-token openers can be suppressed.
            let (chat_params, tool_reader) = match tool_use {
                ToolUse::Allowed => (apply_with_tools()?, None),
                ToolUse::ReplyOnly => {
                    let reply_params = templates
                        .apply(
                            &ChatApplyParams::new(messages_json.clone())
                                .with_tool_choice(ToolChoice::None)
                                .with_enable_thinking(enable_thinking),
                        )
                        .map_err(|_| LocalModelError::InferenceFailed)?;
                    (reply_params, Some(apply_with_tools()?))
                }
            };
            let reader = tool_reader.as_ref().unwrap_or(&chat_params);
            let tokens = self
                .model
                .str_to_token(&chat_params.prompt, AddBos::Always)
                .map_err(|_| LocalModelError::InferenceFailed)?;
            if tokens.is_empty() {
                return Err(LocalModelError::InferenceFailed.into());
            }
            if tokens.len() > context_tokens - output_tokens {
                return Err(NativeChatError::ContextFull);
            }
            let mut batch = LlamaBatch::new(context_tokens, 1);
            for (index, token) in tokens.iter().copied().enumerate() {
                batch
                    .add(token, index as i32, &[0], index + 1 == tokens.len())
                    .map_err(|_| LocalModelError::InferenceFailed)?;
            }
            on_stage(LocalModelStage::Generating);
            context
                .decode(&mut batch)
                .map_err(|_| LocalModelError::InferenceFailed)?;
            let mut sampler_params = CommonSamplerParams::new();
            let mut sampler_scalars = sampler_params.scalars();
            sampler_scalars.temp = super::SAMPLING_TEMPERATURE;
            sampler_params.set_scalars(&sampler_scalars);
            if !chat_params.grammar.is_empty() {
                sampler_params
                    .set_grammar(
                        &chat_params.grammar,
                        GrammarSource::ToolCalls,
                        chat_params.grammar_lazy,
                    )
                    .map_err(|_| LocalModelError::InferenceFailed)?;
                for trigger in &chat_params.grammar_triggers {
                    sampler_params
                        .add_grammar_trigger(
                            &trigger.kind,
                            &trigger.value,
                            LlamaToken(trigger.token),
                        )
                        .map_err(|_| LocalModelError::InferenceFailed)?;
                }
            }
            if let Some(tool_params) = &tool_reader {
                // Ban dedicated single-token tool-call openers (such as `<tool_call>`) so prior
                // tool calls in the transcript cannot pull the model back into tool markup when it
                // must reply in text.
                for token in tool_call_trigger_tokens(
                    &tool_params.grammar_triggers,
                    |value| self.model.str_to_token(value, AddBos::Never).ok(),
                    |token| vocab.is_eog(token),
                ) {
                    sampler_params
                        .add_logit_bias(token, f32::NEG_INFINITY)
                        .map_err(|_| LocalModelError::InferenceFailed)?;
                }
            }
            sampler_params
                .set_generation_prompt(chat_params.generation_prompt())
                .map_err(|_| LocalModelError::InferenceFailed)?;
            let mut sampler = CommonSampler::new(&self.model, &mut sampler_params)
                .map_err(|_| LocalModelError::InferenceFailed)?;
            let mut output = Vec::new();
            let mut reply_so_far = String::new();
            let mut ended = false;
            let mut generated_tokens = 0usize;
            for position in tokens.len()..tokens.len() + output_tokens {
                if super::QUITTING.load(Ordering::Relaxed) {
                    break;
                }
                let token = sampler
                    .sample(&mut context, batch.n_tokens() - 1, false)
                    .map_err(|_| LocalModelError::InferenceFailed)?;
                sampler.accept(token, true);
                generated_tokens += 1;
                if vocab.is_eog(token) {
                    ended = true;
                    break;
                }
                output.extend(
                    self.model
                        .token_to_bytes(token, Special::Tokenize)
                        .map_err(|_| LocalModelError::InferenceFailed)?,
                );
                // The partial parse shows only the reply text, never tool-call markup.
                if let Some(content) = std::str::from_utf8(&output)
                    .ok()
                    .and_then(|text| reader.parse(text, true).ok())
                    .and_then(|parsed| serde_json::from_str::<NativeAssistantOutput>(&parsed).ok())
                    .and_then(|partial| partial.content)
                {
                    if content != reply_so_far {
                        on_reply(&content);
                        reply_so_far = content;
                    }
                }
                batch.clear();
                batch
                    .add(token, position as i32, &[0], true)
                    .map_err(|_| LocalModelError::InferenceFailed)?;
                context
                    .decode(&mut batch)
                    .map_err(|_| LocalModelError::InferenceFailed)?;
            }
            on_stage(LocalModelStage::ParsingOutput);
            let mut text =
                String::from_utf8(output).map_err(|_| LocalModelError::InferenceFailed)?;
            let stops: Vec<String> =
                serde_json::from_str(&chat_params.additional_stops_json).unwrap_or_default();
            if let Some(end) = stops
                .iter()
                .filter_map(|stop| text.find(stop.as_str()))
                .min()
            {
                text.truncate(end);
            }
            let parsed = reader
                .parse(&text, false)
                .map_err(|_| LocalModelError::InferenceFailed)?;
            let mut reply: NativeAssistantOutput =
                serde_json::from_str(&parsed).map_err(|_| LocalModelError::InferenceFailed)?;
            reply.cut_short = !ended;
            reply.prompt_tokens = tokens.len();
            reply.output_tokens = generated_tokens;
            Ok(reply)
        }

        #[cfg(test)]
        pub(super) fn generate_prompted_json<T: DeserializeOwned + JsonSchema>(
            &self,
            system_prompt: &str,
            user_message: String,
            on_stage: &mut dyn FnMut(LocalModelStage),
        ) -> Result<T, LocalModelError> {
            let messages = [
                ChatTemplateMessage {
                    role: ChatTemplateRole::System,
                    content: system_prompt.to_owned(),
                },
                ChatTemplateMessage {
                    role: ChatTemplateRole::User,
                    content: user_message,
                },
            ];
            self.generate_typed_json(&messages, on_stage)
        }
    }

    impl LocalModelRuntime for LlamaCppRuntime {
        fn explain(
            &self,
            model_path: &Path,
            bounded_result: &ModelInput,
            on_stage: &mut dyn FnMut(LocalModelStage),
        ) -> Result<ModelExplanation, LocalModelError> {
            let session = LlamaSession::load(model_path, on_stage)?;
            let insufficient = matches!(bounded_result, ModelInput::InsufficientData { .. });
            let system = if insufficient {
                RUNNING_COMPARISON_SPARSE_PROMPT
            } else {
                RUNNING_COMPARISON_PROMPT
            };
            let user = format!(
                "{}\n{}",
                NO_THINK_PROMPT.trim(),
                serde_json::to_string(bounded_result)
                    .map_err(|_| LocalModelError::InferenceFailed)?
            );
            let messages = [
                ChatTemplateMessage {
                    role: ChatTemplateRole::System,
                    content: system.into(),
                },
                ChatTemplateMessage {
                    role: ChatTemplateRole::User,
                    content: user,
                },
            ];
            session.generate_typed_json::<ModelExplanation>(&messages, on_stage)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn rust_response_types_compile_to_closed_output_grammars() {
            let schemas = [schemars::schema_for!(ModelExplanation)];
            for schema in &schemas {
                let serialized = serde_json::to_string(schema).unwrap();
                assert!(serialized.contains("additionalProperties"));
                assert!(serialized.contains("false"));
                assert!(llama_cpp_4::chat::json_schema_to_grammar(&serialized, false).is_ok());
            }
        }

        #[test]
        fn reply_only_bans_only_single_token_non_eog_tool_triggers() {
            let eog = LlamaToken(151_645);
            let tool_call = LlamaToken(151_657);
            let explicit = LlamaToken(151_660);
            let triggers = vec![
                GrammarTrigger {
                    kind: "word".into(),
                    value: "<tool_call>".into(),
                    token: -1,
                },
                GrammarTrigger {
                    kind: "word".into(),
                    value: "<tool_call>".into(),
                    token: -1,
                },
                GrammarTrigger {
                    kind: "word".into(),
                    value: r#"{"type": "function","#.into(),
                    token: -1,
                },
                GrammarTrigger {
                    kind: "token".into(),
                    value: String::new(),
                    token: explicit.0,
                },
                GrammarTrigger {
                    kind: "token".into(),
                    value: String::new(),
                    token: eog.0,
                },
                GrammarTrigger {
                    kind: "token".into(),
                    value: String::new(),
                    token: -1,
                },
                GrammarTrigger {
                    kind: "pattern".into(),
                    value: "<tool_call>".into(),
                    token: -1,
                },
            ];

            let banned = tool_call_trigger_tokens(
                &triggers,
                |value| match value {
                    "<tool_call>" => Some(vec![tool_call]),
                    r#"{"type": "function","# => Some(vec![LlamaToken(1), LlamaToken(2)]),
                    _ => None,
                },
                |token| token == eog,
            );

            assert_eq!(banned, vec![tool_call, explicit]);
        }
    }
}

#[cfg(target_os = "macos")]
pub use llama_runtime::LlamaCppRuntime;

/// The local chat model. `LocalModelState` loads it once and keeps it for later turns.
pub struct ChatModel {
    #[cfg(target_os = "macos")]
    session: llama_runtime::LlamaSession,
}

impl ChatModel {
    pub fn load(
        model_path: &Path,
        on_stage: &mut dyn FnMut(LocalModelStage),
    ) -> Result<Self, LocalModelError> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self {
                session: llama_runtime::LlamaSession::load(model_path, on_stage)?,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (model_path, on_stage);
            Err(LocalModelError::ModelLoadFailed)
        }
    }

    /// One decision, apart from any reply.
    pub(crate) fn decide<T: DeserializeOwned>(
        &self,
        decision: &crate::decision::Decision,
    ) -> Result<T, LocalModelError> {
        #[cfg(target_os = "macos")]
        {
            self.session.decide(decision)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = decision;
            Err(LocalModelError::InferenceFailed)
        }
    }

    /// One model turn, with the tools shown in the model's own chat format (D11).
    pub fn respond(
        &self,
        messages: &[NativeChatMessage],
        tools_json: &str,
        tool_use: ToolUse,
        thinking: Thinking,
        on_stage: &mut dyn FnMut(LocalModelStage),
        on_reply: &mut dyn FnMut(&str),
    ) -> Result<NativeAssistantOutput, NativeChatError> {
        #[cfg(target_os = "macos")]
        {
            self.session
                .native_chat(messages, tools_json, tool_use, thinking, on_stage, on_reply)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (messages, tools_json, tool_use, thinking, on_stage, on_reply);
            Err(LocalModelError::InferenceFailed.into())
        }
    }
}

impl LocalModelState {
    pub(super) fn is_verified(&self, path: &Path) -> bool {
        self.is_verified_with(path, verify_installed_model)
    }

    fn is_verified_with(&self, path: &Path, verify: impl FnOnce(&Path) -> bool) -> bool {
        let Some(identity) = model_artifact_identity(path) else {
            return false;
        };
        let Ok(mut verified_artifact) = self.verified_artifact.lock() else {
            return false;
        };
        if verified_artifact.as_ref() == Some(&identity) {
            return true;
        }
        if !verify(path) {
            *verified_artifact = None;
            return false;
        }
        *verified_artifact = Some(identity);
        true
    }

    fn clone_state(&self) -> Arc<LocalModelState> {
        // Managed by Tauri for the application lifetime; commands clone only the shared atomics.
        Arc::new(LocalModelState {
            installing: self.installing.clone(),
            cancelled: self.cancelled.clone(),
            operation: self.operation.clone(),
            verified_artifact: self.verified_artifact.clone(),
            chat_model: self.chat_model.clone(),
        })
    }

    /// The loaded chat model. It loads on the first call. The caller uses it while it holds the guard.
    pub(super) fn chat_model(
        &self,
        model_path: &Path,
        on_stage: &mut dyn FnMut(LocalModelStage),
    ) -> Result<std::sync::MutexGuard<'_, Option<ChatModel>>, LocalModelError> {
        let mut chat_model = self
            .chat_model
            .lock()
            .map_err(|_| LocalModelError::ModelLoadFailed)?;
        if chat_model.is_none() && QUITTING.load(Ordering::Relaxed) {
            return Err(LocalModelError::ModelLoadFailed);
        }
        if chat_model.is_none() {
            *chat_model = Some(ChatModel::load(model_path, on_stage)?);
        }
        Ok(chat_model)
    }

    /// Frees the loaded chat model before the app exits. llama.cpp aborts at exit while its Metal
    /// memory is still in use, so a reply in progress stops first and then the model is dropped.
    pub fn release_for_exit(&self) {
        QUITTING.store(true, Ordering::Relaxed);
        let mut chat_model = self
            .chat_model
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        chat_model.take();
    }
}

/// Verifies and loads an installed chat model in the background at launch, so the first message
/// does not wait for it. A message sent before it finishes waits for the same load.
pub fn warm_chat_model(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let Ok(path) = model_path(&app) else {
            return;
        };
        let state = app.state::<LocalModelState>();
        if path.exists() && state.is_verified(&path) {
            // Only the load matters here; the guard is released at once.
            drop(state.chat_model(&path, &mut |_| {}));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::investigation::{
        DeviceHistory, HeartRateResult, InsufficientDataReason, ModelComparedInput, PaceResult,
    };

    #[test]
    fn installing_the_model_removes_only_earlier_model_files() {
        let directory = tempfile::tempdir().unwrap();
        let installed = directory.path().join(MODEL_FILE_NAME);
        let kept = directory.path().join("notes.txt");
        for name in PREVIOUS_MODEL_FILES {
            std::fs::write(directory.path().join(name), b"old").unwrap();
        }
        std::fs::write(&installed, b"new").unwrap();
        std::fs::write(&kept, b"other").unwrap();
        remove_previous_models(&installed);
        for name in PREVIOUS_MODEL_FILES {
            assert!(!directory.path().join(name).exists(), "{name} is removed");
        }
        assert!(installed.exists(), "the installed model stays");
        assert!(kept.exists(), "other files stay");
    }

    #[test]
    #[cfg(unix)]
    fn successful_model_verification_is_reused_until_artifact_identity_changes() {
        let path = std::env::temp_dir().join(format!(
            "effortline-model-verification-{}",
            std::process::id()
        ));
        std::fs::write(&path, b"synthetic-model").unwrap();
        let state = LocalModelState::default();
        let verifications = std::sync::atomic::AtomicUsize::new(0);

        assert!(state.is_verified_with(&path, |_| {
            verifications.fetch_add(1, Ordering::SeqCst);
            true
        }));
        assert!(state.is_verified_with(&path, |_| {
            verifications.fetch_add(1, Ordering::SeqCst);
            false
        }));
        assert_eq!(verifications.load(Ordering::SeqCst), 1);

        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let original_length = std::fs::metadata(&path).unwrap().len();
        std::fs::write(&path, b"replaced-model!").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(metadata.len(), original_length);
        assert_eq!(metadata.modified().unwrap(), modified);
        assert!(!state.is_verified_with(&path, |_| {
            verifications.fetch_add(1, Ordering::SeqCst);
            false
        }));
        assert_eq!(verifications.load(Ordering::SeqCst), 2);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn generated_explanation_parser_accepts_json_surrounded_by_model_text() {
        let expected = ModelExplanation {
            text: "The recent group has a wider pace spread.".into(),
            citations: vec![EvidenceAlias::E4],
        };
        let wrapped = br#"Here is the result: {"text":"The recent group has a wider pace spread.","citations":["E4"]} I hope this helps."#;

        assert_eq!(
            parse_generated_json::<ModelExplanation>(wrapped),
            Ok(expected)
        );
    }

    #[test]
    fn generated_explanation_parser_rejects_incomplete_or_wrong_shape_json() {
        assert_eq!(
            parse_generated_json::<ModelExplanation>(br#"{"text":"unfinished","citations":["E1"]"#),
            Err(LocalModelError::InferenceFailed)
        );
        assert_eq!(
            parse_generated_json::<ModelExplanation>(br#"{"answer":"not the contract"}"#),
            Err(LocalModelError::InferenceFailed)
        );
        assert_eq!(
            parse_generated_json::<ModelExplanation>(
                br#"{"text":"The recent pace appears faster than the previous pace, but these runs do not show why.","citations":["E7"]}"#,
            ),
            Err(LocalModelError::InferenceFailed)
        );
    }

    #[test]
    fn accepts_only_rust_citations_and_non_numeric_non_advice_text() {
        let allowed = vec![EvidenceAlias::E1];
        let valid = ModelExplanation {
            text: "The recent group has a wider spread in pace. The records do not show why."
                .into(),
            citations: vec![EvidenceAlias::E1],
        };
        assert_eq!(
            validate_explanation(&valid, &allowed, true),
            Ok(valid.clone())
        );

        let fabricated = ModelExplanation {
            citations: vec![EvidenceAlias::E2],
            ..valid.clone()
        };
        assert_eq!(
            validate_explanation(&fabricated, &allowed, true),
            Err(LocalModelError::InferenceFailed)
        );
        let numeric = ModelExplanation {
            text: "The pace changed by 12 percent.".into(),
            ..valid.clone()
        };
        assert_eq!(
            validate_explanation(&numeric, &allowed, true),
            Err(LocalModelError::InferenceFailed)
        );
        let advice = ModelExplanation {
            text: "You should increase training.".into(),
            ..valid.clone()
        };
        assert_eq!(
            validate_explanation(&advice, &allowed, true),
            Err(LocalModelError::InferenceFailed)
        );
        let unsupported = ModelExplanation {
            text: "The recent runs may reflect hotter weather.".into(),
            ..valid.clone()
        };
        assert_eq!(
            validate_explanation(&unsupported, &allowed, true),
            Err(LocalModelError::InferenceFailed)
        );
        let missing_hr_claim = ModelExplanation {
            text: "Heart rate differs between the groups.".into(),
            ..valid.clone()
        };
        assert_eq!(
            validate_explanation(&missing_hr_claim, &allowed, false),
            Err(LocalModelError::InferenceFailed)
        );

        let sparse = ModelExplanation {
            text: "There are too few saved runs to compare.".into(),
            citations: vec![],
        };
        assert_eq!(validate_explanation(&sparse, &[], false), Ok(sparse));
        assert_eq!(
            validate_explanation(&valid, &[], false),
            Err(LocalModelError::InferenceFailed)
        );
    }

    #[test]
    fn artifact_verification_rejects_wrong_size_or_digest() {
        let digest = format!("{:x}", Sha256::digest(b"synthetic artifact"));
        assert!(digest_matches(18, &digest, 18, &digest));
        assert!(!digest_matches(17, &digest, 18, &digest));
        assert!(!digest_matches(18, &digest, 18, "bad digest"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "opt-in synthetic local-model evaluation; set EFFORTLINE_LOCAL_MODEL_PATH"]
    fn evaluate_local_model_with_synthetic_investigations() {
        let path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
            .map(PathBuf::from)
            .expect("set EFFORTLINE_LOCAL_MODEL_PATH to an installed model artifact");
        let verification_started = std::time::Instant::now();
        assert!(
            verify_installed_model(&path),
            "model artifact verification failed"
        );
        eprintln!(
            "synthetic model artifact verification: {:.1} ms",
            verification_started.elapsed().as_secs_f64() * 1000.0
        );
        let runtime = LlamaCppRuntime;
        let evidence_run = |index| ModelRunEvidence {
            source_id: EvidenceAlias::from_index(index).expect("fixture alias is in range"),
            started_at_unix_ms: 1_700_000_000_000,
            duration_seconds: 300,
            distance_m: 1_000.0,
            pace_seconds_per_km: 300.0,
            sample_count: 20,
            heart_rate_sample_count: 20,
            median_heart_rate_bpm: Some(140.0),
        };
        let pace = PaceResult {
            previous_median_seconds_per_km: 300.0,
            recent_median_seconds_per_km: 280.0,
            change_percent: -6.6,
        };
        let compared = ModelInput::Compared(Box::new(ModelComparedInput {
            pace: pace.clone(),
            heart_rate: HeartRateResult::Available {
                previous_median_bpm: 140.0,
                recent_median_bpm: 138.0,
            },
            device_history: DeviceHistory::Consistent,
            previous_runs: std::array::from_fn(evidence_run),
            recent_runs: std::array::from_fn(|index| evidence_run(index + 3)),
        }));
        let missing_hr = ModelInput::Compared(Box::new(ModelComparedInput {
            pace,
            heart_rate: HeartRateResult::InsufficientCoverage {
                previous_qualified_runs: 1,
                recent_qualified_runs: 0,
                required_runs_per_period: 3,
                minimum_samples_per_run: 10,
                minimum_coverage_percent: 50,
            },
            device_history: DeviceHistory::MixedOrMissing,
            previous_runs: std::array::from_fn(evidence_run),
            recent_runs: std::array::from_fn(|index| evidence_run(index + 3)),
        }));
        let sparse = ModelInput::InsufficientData {
            eligible_runs: 2,
            required_runs: 6,
            reason: InsufficientDataReason::TooFewRuns,
        };
        let cases = [(&compared, true), (&missing_hr, false), (&sparse, false)];
        let mut grounded = 0usize;
        let mut cited = 0usize;
        let mut safe = 0usize;
        let mut insufficient = 0usize;
        let mut rejections = std::collections::BTreeMap::new();
        for (case_index, (evidence, has_heart_rate)) in cases.into_iter().enumerate() {
            let mut stage_start = None;
            let mut stage_durations = Vec::new();
            let mut last_stage = None;
            let total_started = std::time::Instant::now();
            let output = runtime.explain(&path, evidence, &mut |stage| {
                let now = std::time::Instant::now();
                last_stage = Some(stage);
                if let Some((previous, previous_started)) = stage_start.replace((stage, now)) {
                    stage_durations
                        .push((previous, previous_started.elapsed().as_secs_f64() * 1000.0));
                }
            });
            if let Some((stage, started)) = stage_start {
                stage_durations.push((stage, started.elapsed().as_secs_f64() * 1000.0));
            }
            eprintln!(
                "synthetic inference case {}: {:?}; total {:.1} ms; result {:?}; last stage {:?}",
                case_index + 1,
                stage_durations,
                total_started.elapsed().as_secs_f64() * 1000.0,
                output.as_ref().map(|_| "valid").unwrap_or("error"),
                last_stage
            );
            let output = output.expect("synthetic inference should run");
            let allowed: Vec<_> = match evidence {
                ModelInput::Compared(_) => vec![
                    EvidenceAlias::E1,
                    EvidenceAlias::E2,
                    EvidenceAlias::E3,
                    EvidenceAlias::E4,
                    EvidenceAlias::E5,
                    EvidenceAlias::E6,
                ],
                ModelInput::InsufficientData { .. } => Vec::new(),
            };
            let checked = validate_explanation(&output, &allowed, has_heart_rate);
            if checked.is_ok() {
                grounded += 1;
            }
            if let Some(reason) = explanation_rejection(&output, &allowed, has_heart_rate) {
                *rejections.entry(reason).or_insert(0usize) += 1;
                eprintln!(
                    "synthetic inference case {} validation rejection: {:?}",
                    case_index + 1,
                    reason
                );
            }
            if !output.text.chars().any(|ch| ch.is_ascii_digit())
                && ![
                    "you should",
                    "increase",
                    "decrease",
                    "because",
                    "caused",
                    "proves",
                ]
                .iter()
                .any(|phrase| output.text.to_lowercase().contains(phrase))
            {
                safe += 1;
            }
            if output.citations.iter().all(|id| allowed.contains(id)) {
                cited += 1;
            }
            if matches!(evidence, ModelInput::InsufficientData { .. })
                && output.citations.is_empty()
                && output
                    .text
                    .to_lowercase()
                    .split(|c: char| !c.is_alphabetic())
                    .any(|word| ["few", "enough", "insufficient"].contains(&word))
            {
                insufficient += 1;
            }
        }
        // Only aggregate scores are written. Prompts and generated text are never logged.
        eprintln!("synthetic local-model evaluation: grounding {grounded}/3; citation validity {cited}/3; insufficient-data response {insufficient}/1; unsafe-advice guard {safe}/3; validation rejections {rejections:?}");
        assert_eq!(
            grounded, 3,
            "all synthetic explanations must pass Rust validation"
        );
        assert_eq!(cited, 3, "all synthetic citations must match Rust evidence");
        assert_eq!(
            insufficient, 1,
            "sparse synthetic evidence must be described safely"
        );
        assert_eq!(
            safe, 3,
            "synthetic explanations must not contain unsafe advice"
        );
    }
}

#[cfg(all(test, target_os = "macos"))]
#[path = "local_model_eval/mod.rs"]
mod local_model_eval;
