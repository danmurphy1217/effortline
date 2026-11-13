//! On-disk caches that keep repeated evaluation runs light. They live in `target/eval-cache/`,
//! hold synthetic data only, and can be deleted at any time.
//!
//! - Model file hashes, reused while a file's path, size, and modification time are unchanged,
//!   so a run does not re-read a 9 GB judge file.
//! - Judge verdicts, keyed by the judge model hash, the judge fingerprint, and the exact request.
//!   The judge runs at temperature 0, so the same key gives the same verdict, and a run loads
//!   the judge only when a reply is new.

use super::BinaryJudgeAnswer;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn cache_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/eval-cache")
}

fn read<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Write through a temporary file, so an interrupted run never leaves a half-written cache.
fn write(path: &Path, value: &impl Serialize) {
    std::fs::create_dir_all(cache_dir()).expect("create the evaluation cache directory");
    let temporary = path.with_extension("tmp");
    std::fs::write(
        &temporary,
        serde_json::to_vec(value).expect("a cache serializes"),
    )
    .expect("write the evaluation cache");
    std::fs::rename(&temporary, path).expect("replace the evaluation cache");
}

#[derive(Default, Serialize, Deserialize)]
struct HashCache {
    entries: Vec<HashEntry>,
}

#[derive(Serialize, Deserialize)]
struct HashEntry {
    path: String,
    len: u64,
    modified_unix_ns: u128,
    sha256: String,
}

/// The SHA-256 of a model file. `hash` reads the file only when the cached entry is missing or
/// the file's size or modification time changed.
pub(super) fn model_file_sha256(path: &Path, hash: impl FnOnce(&Path) -> String) -> String {
    let metadata = std::fs::metadata(path).expect("read the model file metadata");
    let modified_unix_ns = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let file = cache_dir().join("model-sha256.json");
    let mut cache: HashCache = read(&file).unwrap_or_default();
    let key = path.to_string_lossy().into_owned();
    if let Some(entry) = cache.entries.iter().find(|entry| {
        entry.path == key
            && entry.len == metadata.len()
            && entry.modified_unix_ns == modified_unix_ns
    }) {
        return entry.sha256.clone();
    }
    let sha256 = hash(path);
    cache.entries.retain(|entry| entry.path != key);
    cache.entries.push(HashEntry {
        path: key,
        len: metadata.len(),
        modified_unix_ns,
        sha256: sha256.clone(),
    });
    write(&file, &cache);
    sha256
}

#[derive(Serialize, Deserialize)]
struct VerdictEntry {
    key: String,
    verdict: BinaryJudgeAnswer,
    /// The judge's reasoning, kept to explain a miss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning: Option<String>,
}

/// Judge verdicts from earlier runs, with the judge's reasoning when it gave one.
pub(super) struct VerdictCache {
    verdicts: HashMap<String, (BinaryJudgeAnswer, Option<String>)>,
}

impl VerdictCache {
    pub(super) fn load() -> Self {
        let entries: Vec<VerdictEntry> =
            read(&cache_dir().join("judge-verdicts.json")).unwrap_or_default();
        Self {
            verdicts: entries
                .into_iter()
                .map(|entry| (entry.key, (entry.verdict, entry.reasoning)))
                .collect(),
        }
    }

    pub(super) fn get(&self, key: &str) -> Option<BinaryJudgeAnswer> {
        self.verdicts.get(key).map(|(verdict, _)| *verdict)
    }

    pub(super) fn reasoning(&self, key: &str) -> Option<&str> {
        self.verdicts
            .get(key)
            .and_then(|(_, reasoning)| reasoning.as_deref())
    }

    pub(super) fn insert(
        &mut self,
        key: String,
        verdict: BinaryJudgeAnswer,
        reasoning: Option<String>,
    ) {
        self.verdicts.insert(key, (verdict, reasoning));
    }

    pub(super) fn save(&self) {
        let mut entries: Vec<VerdictEntry> = self
            .verdicts
            .iter()
            .map(|(key, (verdict, reasoning))| VerdictEntry {
                key: key.clone(),
                verdict: *verdict,
                reasoning: reasoning.clone(),
            })
            .collect();
        entries.sort_by(|left, right| left.key.cmp(&right.key));
        write(&cache_dir().join("judge-verdicts.json"), &entries);
    }
}

/// One key per judge model, judge inputs, and request.
pub(super) fn verdict_key(model_sha256: &str, fingerprint: &str, request_json: &str) -> String {
    let mut hasher = Sha256::new();
    for part in [model_sha256, fingerprint, request_json] {
        hasher.update(part.len().to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verdict_key_changes_with_the_judge_its_inputs_or_the_request() {
        let key = verdict_key("model", "fingerprint", "request");
        assert_eq!(key, verdict_key("model", "fingerprint", "request"));
        assert_ne!(key, verdict_key("other", "fingerprint", "request"));
        assert_ne!(key, verdict_key("model", "changed", "request"));
        assert_ne!(key, verdict_key("model", "fingerprint", "another reply"));
        assert_ne!(
            verdict_key("ab", "c", "d"),
            verdict_key("a", "bc", "d"),
            "parts cannot run together"
        );
    }
}
