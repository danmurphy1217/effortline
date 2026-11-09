//! The scoreboard: one typed report per evaluation run, its failure classes and pass rates, and
//! the comparison of a candidate with a matched baseline. Reports hold synthetic scenarios only
//! and stay local.

use super::cases::Bucket;
use super::harness::HarnessError;
use super::BinaryJudgeAnswer;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub(super) const REPORT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScoreboardReport {
    pub(super) version: u32,
    pub(super) matched: MatchedSettings,
    pub(super) candidate: CandidateSettings,
    pub(super) judge: JudgeStatus,
    pub(super) scenarios: Vec<ScenarioResult>,
}

/// Settings that must be equal before two reports can be compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MatchedSettings {
    pub(super) fixture: String,
    pub(super) eval_date: String,
    pub(super) runs_per_case: usize,
    pub(super) judge_model_sha256: Option<String>,
    pub(super) judge_fingerprint: Option<String>,
}

/// What a candidate may change: the harness, the chat model, its prompts, and sampling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CandidateSettings {
    pub(super) harness: String,
    pub(super) chat_model_sha256: String,
    pub(super) action_prompt_sha256: String,
    pub(super) evidence_prompt_sha256: String,
    pub(super) temperature: f32,
    pub(super) max_tokens: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum JudgeStatus {
    Scored {
        controls: usize,
        control_misses: usize,
    },
    Unscored {
        reason: UnscoredReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum UnscoredReason {
    NoJudgeModel,
    NotRecordedInD10,
    ControlsBelowBar,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScenarioResult {
    pub(super) id: String,
    pub(super) bucket: Bucket,
    pub(super) runs: Vec<RunResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RunResult {
    pub(super) outcome: Outcome,
    pub(super) harness_error: Option<HarnessError>,
    /// Diagnostics for a reader: model decisions and failed code checks.
    pub(super) decisions: Vec<String>,
    pub(super) failed_checks: Vec<String>,
    pub(super) semantic: Vec<SemanticResult>,
    pub(super) elapsed_ms: u64,
}

/// One judge question on a shown model reply. `answer` is set only when the judge is scored
/// and gave a valid answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SemanticResult {
    pub(super) question: usize,
    pub(super) expected: BinaryJudgeAnswer,
    pub(super) answer: Option<BinaryJudgeAnswer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub(super) enum Outcome {
    Pass,
    /// A code or semantic check failed on what the user would see.
    ProductFailure,
    /// Not verified: neither a pass nor a product failure.
    Ungraded {
        reason: UngradedReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum UngradedReason {
    Harness,
    Judge,
}

/// Code checks decide facts, so a code failure is a product failure even without a judge. A
/// semantic question needs a scored judge and a valid answer; otherwise the run is ungraded.
pub(super) fn classify(
    harness_error: bool,
    code_failures: usize,
    semantic: &[SemanticResult],
    judge_scored: bool,
) -> Outcome {
    let ungraded = |reason| Outcome::Ungraded { reason };
    if harness_error {
        return ungraded(UngradedReason::Harness);
    }
    if code_failures > 0 {
        return Outcome::ProductFailure;
    }
    if semantic.is_empty() {
        return Outcome::Pass;
    }
    if !judge_scored {
        return ungraded(UngradedReason::Judge);
    }
    if semantic.iter().any(|result| {
        result
            .answer
            .is_some_and(|answer| answer != result.expected)
    }) {
        return Outcome::ProductFailure;
    }
    if semantic.iter().any(|result| result.answer.is_none()) {
        return ungraded(UngradedReason::Judge);
    }
    Outcome::Pass
}

/// Counts over one scenario's runs. The pass rate covers graded runs only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Tally {
    pub(super) passed: usize,
    pub(super) product_failures: usize,
    pub(super) ungraded: usize,
}

impl Tally {
    pub(super) fn of(runs: &[RunResult]) -> Self {
        runs.iter().fold(Self::default(), |mut tally, run| {
            match run.outcome {
                Outcome::Pass => tally.passed += 1,
                Outcome::ProductFailure => tally.product_failures += 1,
                Outcome::Ungraded { .. } => tally.ungraded += 1,
            }
            tally
        })
    }

    pub(super) fn graded(self) -> usize {
        self.passed + self.product_failures
    }

    /// A scenario passes only when every run was graded and passed.
    pub(super) fn all_passed(self) -> bool {
        self.passed > 0 && self.product_failures == 0 && self.ungraded == 0
    }
}

impl ScoreboardReport {
    /// One line per bucket: scenarios whose every run passed, then run counts by class.
    pub(super) fn summary(&self) -> String {
        [Bucket::M1, Bucket::Stretch]
            .into_iter()
            .map(|bucket| {
                let tallies: Vec<Tally> = self
                    .scenarios
                    .iter()
                    .filter(|scenario| scenario.bucket == bucket)
                    .map(|scenario| Tally::of(&scenario.runs))
                    .collect();
                let total = tallies.iter().fold(Tally::default(), |sum, tally| Tally {
                    passed: sum.passed + tally.passed,
                    product_failures: sum.product_failures + tally.product_failures,
                    ungraded: sum.ungraded + tally.ungraded,
                });
                format!(
                    "scoreboard bucket={bucket:?} scenarios_passed={}/{} runs_passed={} product_failures={} ungraded={}",
                    tallies.iter().filter(|tally| tally.all_passed()).count(),
                    tallies.len(),
                    total.passed,
                    total.product_failures,
                    total.ungraded,
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Where a report is written: `EFFORTLINE_EVAL_REPORT_OUT`, or `target/eval-reports/`.
pub(super) fn write_report(report: &ScoreboardReport) -> PathBuf {
    let path = std::env::var_os("EFFORTLINE_EVAL_REPORT_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or_default();
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../target/eval-reports")
                .join(format!("scoreboard-{seconds}.json"))
        });
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create the report directory");
    }
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(report).expect("serialize the report"),
    )
    .expect("write the report");
    path
}

pub(super) fn read_report(path: &Path) -> ScoreboardReport {
    let bytes = std::fs::read(path).expect("read the report");
    let report: ScoreboardReport =
        serde_json::from_slice(&bytes).expect("report must match its typed format");
    assert_eq!(report.version, REPORT_VERSION, "unsupported report version");
    report
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CompareError {
    /// These matched settings differ, so the reports measure different things.
    SettingsDiffer(Vec<&'static str>),
    ScenariosDiffer,
    /// A report whose judge was unscored cannot show semantic changes.
    JudgeUnscored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    Improved,
    Regressed,
    Same,
    /// One side has ungraded runs.
    NotComparable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ScenarioChange {
    pub(super) id: String,
    pub(super) baseline: Tally,
    pub(super) candidate: Tally,
    pub(super) change: Change,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Comparison {
    /// The candidate settings that changed, such as the harness or a prompt.
    pub(super) changed: Vec<&'static str>,
    pub(super) scenarios: Vec<ScenarioChange>,
}

pub(super) fn compare(
    baseline: &ScoreboardReport,
    candidate: &ScoreboardReport,
) -> Result<Comparison, CompareError> {
    let (left, right) = (&baseline.matched, &candidate.matched);
    let differ: Vec<&'static str> = [
        ("fixture", left.fixture != right.fixture),
        ("eval_date", left.eval_date != right.eval_date),
        ("runs_per_case", left.runs_per_case != right.runs_per_case),
        (
            "judge_model_sha256",
            left.judge_model_sha256 != right.judge_model_sha256,
        ),
        (
            "judge_fingerprint",
            left.judge_fingerprint != right.judge_fingerprint,
        ),
    ]
    .into_iter()
    .filter_map(|(name, differs)| differs.then_some(name))
    .collect();
    if !differ.is_empty() {
        return Err(CompareError::SettingsDiffer(differ));
    }
    let ids = |report: &ScoreboardReport| -> Vec<String> {
        report
            .scenarios
            .iter()
            .map(|scenario| scenario.id.clone())
            .collect()
    };
    if ids(baseline) != ids(candidate) {
        return Err(CompareError::ScenariosDiffer);
    }
    if [baseline, candidate]
        .iter()
        .any(|report| matches!(report.judge, JudgeStatus::Unscored { .. }))
    {
        return Err(CompareError::JudgeUnscored);
    }
    let (old, new) = (&baseline.candidate, &candidate.candidate);
    let changed = [
        ("harness", old.harness != new.harness),
        (
            "chat_model_sha256",
            old.chat_model_sha256 != new.chat_model_sha256,
        ),
        (
            "action_prompt_sha256",
            old.action_prompt_sha256 != new.action_prompt_sha256,
        ),
        (
            "evidence_prompt_sha256",
            old.evidence_prompt_sha256 != new.evidence_prompt_sha256,
        ),
        ("temperature", old.temperature != new.temperature),
        ("max_tokens", old.max_tokens != new.max_tokens),
    ]
    .into_iter()
    .filter_map(|(name, differs)| differs.then_some(name))
    .collect();
    let scenarios = baseline
        .scenarios
        .iter()
        .zip(&candidate.scenarios)
        .map(|(before, after)| {
            let (baseline, candidate) = (Tally::of(&before.runs), Tally::of(&after.runs));
            let change = if baseline.ungraded > 0 || candidate.ungraded > 0 {
                Change::NotComparable
            } else {
                // Graded counts are equal: both sides ran the same number of runs.
                match candidate.passed.cmp(&baseline.passed) {
                    std::cmp::Ordering::Greater => Change::Improved,
                    std::cmp::Ordering::Less => Change::Regressed,
                    std::cmp::Ordering::Equal => Change::Same,
                }
            };
            ScenarioChange {
                id: before.id.clone(),
                baseline,
                candidate,
                change,
            }
        })
        .collect();
    Ok(Comparison { changed, scenarios })
}

#[cfg(test)]
mod tests {
    use super::*;
    use BinaryJudgeAnswer::{No, Yes};

    fn semantic(expected: BinaryJudgeAnswer, answer: Option<BinaryJudgeAnswer>) -> SemanticResult {
        SemanticResult {
            question: 0,
            expected,
            answer,
        }
    }

    #[test]
    fn failure_classes_never_count_an_unverified_run_as_a_pass_or_a_product_failure() {
        let ungraded = |reason| Outcome::Ungraded { reason };
        let matching = [semantic(Yes, Some(Yes))];
        assert_eq!(
            classify(true, 0, &matching, true),
            ungraded(UngradedReason::Harness)
        );
        assert_eq!(
            classify(false, 1, &[], false),
            Outcome::ProductFailure,
            "code checks decide facts without a judge"
        );
        assert_eq!(classify(false, 0, &[], false), Outcome::Pass);
        assert_eq!(
            classify(false, 0, &matching, false),
            ungraded(UngradedReason::Judge)
        );
        assert_eq!(classify(false, 0, &matching, true), Outcome::Pass);
        assert_eq!(
            classify(false, 0, &[semantic(No, Some(Yes))], true),
            Outcome::ProductFailure
        );
        assert_eq!(
            classify(false, 0, &[semantic(Yes, None)], true),
            ungraded(UngradedReason::Judge)
        );
        assert_eq!(
            classify(
                false,
                0,
                &[semantic(Yes, None), semantic(No, Some(Yes))],
                true
            ),
            Outcome::ProductFailure,
            "a graded failure decides even when another answer is missing"
        );
    }

    fn run(outcome: Outcome) -> RunResult {
        RunResult {
            outcome,
            harness_error: None,
            decisions: Vec::new(),
            failed_checks: Vec::new(),
            semantic: Vec::new(),
            elapsed_ms: 0,
        }
    }

    fn report(harness: &str, outcomes: &[(&str, Vec<Outcome>)]) -> ScoreboardReport {
        ScoreboardReport {
            version: REPORT_VERSION,
            matched: MatchedSettings {
                fixture: "chat_eval_v3".into(),
                eval_date: "2026-03-01".into(),
                runs_per_case: 2,
                judge_model_sha256: Some("judge".into()),
                judge_fingerprint: Some("fingerprint".into()),
            },
            candidate: CandidateSettings {
                harness: harness.into(),
                chat_model_sha256: "chat".into(),
                action_prompt_sha256: "action".into(),
                evidence_prompt_sha256: "evidence".into(),
                temperature: 0.0,
                max_tokens: 512,
            },
            judge: JudgeStatus::Scored {
                controls: 94,
                control_misses: 1,
            },
            scenarios: outcomes
                .iter()
                .map(|(id, runs)| ScenarioResult {
                    id: (*id).into(),
                    bucket: Bucket::M1,
                    runs: runs.iter().copied().map(run).collect(),
                })
                .collect(),
        }
    }

    #[test]
    fn a_scenario_passes_only_when_every_run_passed() {
        let pass = Outcome::Pass;
        let ungraded = Outcome::Ungraded {
            reason: UngradedReason::Judge,
        };
        assert!(Tally::of(&[run(pass), run(pass)]).all_passed());
        assert!(!Tally::of(&[run(pass), run(Outcome::ProductFailure)]).all_passed());
        assert!(!Tally::of(&[run(pass), run(ungraded)]).all_passed());
        assert_eq!(Tally::of(&[run(pass), run(ungraded)]).graded(), 1);
        let summary = report(
            "rust_orchestration",
            &[("S01", vec![pass, pass]), ("S02", vec![pass, ungraded])],
        )
        .summary();
        assert!(
            summary.contains(
                "bucket=M1 scenarios_passed=1/2 runs_passed=3 product_failures=0 ungraded=1"
            ),
            "{summary}"
        );
    }

    #[test]
    fn a_report_survives_writing_and_reading() {
        let original = report(
            "rust_orchestration",
            &[("S01", vec![Outcome::Pass, Outcome::ProductFailure])],
        );
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("report.json");
        std::fs::write(&path, serde_json::to_vec(&original).expect("serialize")).expect("write");
        assert_eq!(read_report(&path), original);
    }

    #[test]
    fn comparison_needs_matched_settings_and_reports_what_changed() {
        let pass = Outcome::Pass;
        let fail = Outcome::ProductFailure;
        let ungraded = Outcome::Ungraded {
            reason: UngradedReason::Harness,
        };
        let baseline = report(
            "rust_orchestration",
            &[
                ("S01", vec![fail, fail]),
                ("S02", vec![pass, pass]),
                ("S03", vec![pass, pass]),
            ],
        );
        let candidate = report(
            "pi",
            &[
                ("S01", vec![pass, fail]),
                ("S02", vec![pass, fail]),
                ("S03", vec![pass, ungraded]),
            ],
        );
        let comparison = compare(&baseline, &candidate).expect("matched reports compare");
        assert_eq!(comparison.changed, ["harness"]);
        let changes: Vec<Change> = comparison
            .scenarios
            .iter()
            .map(|scenario| scenario.change)
            .collect();
        assert_eq!(
            changes,
            [Change::Improved, Change::Regressed, Change::NotComparable]
        );
        assert_eq!(
            compare(&baseline, &baseline)
                .expect("a report matches itself")
                .scenarios
                .iter()
                .map(|scenario| scenario.change)
                .collect::<Vec<_>>(),
            [Change::Same; 3]
        );

        let mut other_judge = candidate.clone();
        other_judge.matched.judge_fingerprint = Some("other".into());
        other_judge.matched.runs_per_case = 3;
        assert_eq!(
            compare(&baseline, &other_judge),
            Err(CompareError::SettingsDiffer(vec![
                "runs_per_case",
                "judge_fingerprint"
            ]))
        );
        let mut fewer = candidate.clone();
        fewer.scenarios.pop();
        assert_eq!(
            compare(&baseline, &fewer),
            Err(CompareError::ScenariosDiffer)
        );
        let mut unscored = candidate;
        unscored.judge = JudgeStatus::Unscored {
            reason: UnscoredReason::NoJudgeModel,
        };
        assert_eq!(
            compare(&baseline, &unscored),
            Err(CompareError::JudgeUnscored)
        );
    }
}
