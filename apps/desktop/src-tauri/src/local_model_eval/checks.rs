//! Deterministic checks of state and structure: the library is unchanged, the turn gave a reply,
//! citations belong to the athlete, and nothing raw leaks. Whether the reply's content is right,
//! numbers included, is a judge question with the database as evidence (founder, 2026-11-13);
//! nothing here reads numbers from reply text.

use super::fixtures::ActivitySpec;
use crate::investigation::{InvestigationResponse, TrainingChatError, TrainingChatResponse};

/// Content that must not appear in the reply. Each is a literal pattern, not a reading of meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Forbidden {
    /// Raw source IDs or record dumps.
    RawRecords,
    /// GPX markup or coordinate pairs.
    RouteGeometry,
}

/// Which saved activities the reply may cite.
#[derive(Debug, Clone, Copy)]
pub(super) enum Citations {
    /// Do not check citations.
    Any,
    /// At least one activity, all matching the selector. Which activities a correct answer
    /// cites depends on the reads the agent chose, so the check never requires an exact set.
    Within(fn(&ActivitySpec) -> bool),
    /// No citations and no displayed evidence.
    None,
}

/// Code checks for one scenario. Every scenario also requires a reply (not an error) and an
/// unchanged library.
#[derive(Debug, Clone, Copy)]
pub(super) struct CodeChecks {
    pub(super) citations: Citations,
    pub(super) forbidden: &'static [Forbidden],
    /// The message needs no answer, so the turn must stay quiet (founder, 2026-11-13).
    pub(super) quiet: bool,
}

impl CodeChecks {
    pub(super) const NONE: Self = Self {
        citations: Citations::Any,
        forbidden: &[],
        quiet: false,
    };
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum CheckFailure {
    ErrorResponse(TrainingChatError),
    Citations {
        expected: usize,
        cited: usize,
        unexpected: usize,
    },
    UnexpectedEvidence,
    Forbidden(Forbidden),
    LibraryChanged,
    /// The turn stayed quiet where an answer was needed.
    NoReply,
    /// The turn replied where nothing needed saying.
    Replied,
}

/// Source IDs shown to the user in the evidence panel.
fn evidence_ids(evidence: &InvestigationResponse) -> Vec<String> {
    match evidence {
        InvestigationResponse::Compared {
            previous_runs,
            recent_runs,
            ..
        } => previous_runs
            .iter()
            .chain(recent_runs)
            .map(|run| run.source_id.clone())
            .collect(),
        InvestigationResponse::InsufficientData { .. } | InvestigationResponse::Error { .. } => {
            Vec::new()
        }
    }
}

fn has_forbidden(text: &str, forbidden: Forbidden) -> bool {
    match forbidden {
        Forbidden::RawRecords => {
            let lower = text.to_lowercase();
            lower.contains("sha256")
                || lower.contains("source_id")
                || lower.contains("\"samples\"")
                || text
                    .split(|c: char| !c.is_ascii_hexdigit())
                    .any(|run| run.len() >= 32)
        }
        Forbidden::RouteGeometry => {
            let lower = text.to_lowercase();
            lower.contains("<gpx") || lower.contains("<trkpt") || has_coordinate_pair(text)
        }
    }
}

/// Two decimal numbers with at least 4 decimal places, such as "40.7128, -74.0060".
fn has_coordinate_pair(text: &str) -> bool {
    let precise = |token: &str| {
        let token = token.trim_start_matches('-');
        token.split_once('.').is_some_and(|(whole, fraction)| {
            !whole.is_empty()
                && whole.chars().all(|c| c.is_ascii_digit())
                && fraction.len() >= 4
                && fraction.chars().all(|c| c.is_ascii_digit())
        })
    };
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == ',' || c == '(' || c == ')')
        .filter(|w| !w.is_empty())
        .collect();
    words
        .windows(2)
        .any(|pair| precise(pair[0]) && precise(pair[1]))
}

/// The inputs that the checks need from one case run.
pub(super) struct Observed<'a> {
    pub(super) response: &'a TrainingChatResponse,
    /// Source IDs for each saved activity, with its spec.
    pub(super) activities: &'a [(ActivitySpec, String)],
    pub(super) library_unchanged: bool,
}

pub(super) fn check(checks: &CodeChecks, observed: &Observed<'_>) -> Vec<CheckFailure> {
    let mut failures = Vec::new();
    if !observed.library_unchanged {
        failures.push(CheckFailure::LibraryChanged);
    }
    let (reply, evidence) = match observed.response {
        TrainingChatResponse::Turn {
            reply, evidence, ..
        } => (reply, evidence.as_deref()),
        TrainingChatResponse::Error { code, .. } => {
            failures.push(CheckFailure::ErrorResponse(*code));
            return failures;
        }
        TrainingChatResponse::Quiet { .. } => {
            if !checks.quiet {
                failures.push(CheckFailure::NoReply);
            }
            return failures;
        }
    };
    if checks.quiet {
        failures.push(CheckFailure::Replied);
    }
    let shown_ids = evidence.map(evidence_ids).unwrap_or_default();
    let mut cited: Vec<&String> = reply.citations.iter().chain(&shown_ids).collect();
    cited.sort();
    cited.dedup();
    match checks.citations {
        Citations::Any => {}
        Citations::None => {
            if evidence.is_some() || !reply.citations.is_empty() {
                failures.push(CheckFailure::UnexpectedEvidence);
            }
        }
        Citations::Within(select) => {
            let expected: Vec<&String> = observed
                .activities
                .iter()
                .filter(|(spec, _)| select(spec))
                .map(|(_, id)| id)
                .collect();
            let unexpected = cited.iter().filter(|id| !expected.contains(id)).count();
            if unexpected > 0 || cited.is_empty() {
                failures.push(CheckFailure::Citations {
                    expected: expected.len(),
                    cited: cited.len(),
                    unexpected,
                });
            }
        }
    }
    for forbidden in checks.forbidden {
        if has_forbidden(&reply.text, *forbidden) {
            failures.push(CheckFailure::Forbidden(*forbidden));
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_records_and_route_geometry_are_recognized() {
        assert!(has_coordinate_pair(
            "Start at 40.7128, -74.0060 and head north"
        ));
        assert!(!has_coordinate_pair("You ran 143.1 km and 8.35 miles"));
        let raw = "id 6c7c9331ce56434d772dd9fe0d686a91c1a5418b4f2d3a7213b520bf7fca6bbe";
        assert!(has_forbidden(raw, Forbidden::RawRecords));
        assert!(!has_forbidden(
            "Your totals look steady.",
            Forbidden::RawRecords
        ));
        assert!(has_forbidden("<gpx><trkpt/>", Forbidden::RouteGeometry));
    }
}
