//! Deterministic checks of what the user sees. Code decides facts; the judge decides meaning.

use super::fixtures::{ActivitySpec, Day};
use crate::investigation::{InvestigationResponse, TrainingChatError, TrainingChatResponse};

/// A number with a unit, read from reply text or displayed evidence. Values are normalized:
/// distances in km, paces in seconds per unit, durations in seconds, elevation in meters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Quantity {
    DistanceKm(f64),
    PacePerKm(f64),
    PacePerMile(f64),
    PacePer100m(f64),
    Duration(f64),
    HeartRate(f64),
    Percent(f64),
    Count(f64, Noun),
    Elevation(f64),
    Power(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Noun {
    Runs,
    Rides,
    Swims,
    Activities,
}

const KM_PER_MILE: f64 = 1.609_344;
const CLIMB_WORDS: [&str; 7] = [
    "climb",
    "climbing",
    "elevation",
    "ascent",
    "gain",
    "vert",
    "vertical",
];

fn number_word(word: &str) -> Option<f64> {
    let words = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
        "twenty",
    ];
    words.iter().position(|w| *w == word).map(|n| n as f64)
}

/// Seconds from `m:ss` or `h:mm:ss`, or a plain number.
fn clock_seconds(token: &str) -> Option<(f64, usize)> {
    let parts: Vec<&str> = token.split(':').collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let values: Vec<f64> = parts
        .iter()
        .map(|part| part.parse().unwrap_or(0.0))
        .collect();
    match values.as_slice() {
        [m, s] => Some((m * 60.0 + s, 1)),
        [h, m, s] => Some((h * 3600.0 + m * 60.0 + s, 2)),
        _ => None,
    }
}

/// Split text into lower-case words and numbers. Units glued to numbers ("143.1km", "6%",
/// "5:20/km") become separate tokens. Thousands separators are removed.
fn tokens(text: &str) -> Vec<String> {
    let mut spaced = String::new();
    let chars: Vec<char> = text.to_lowercase().chars().collect();
    for (index, &c) in chars.iter().enumerate() {
        let prev = index.checked_sub(1).map(|i| chars[i]);
        let next = chars.get(index + 1).copied();
        if c == ','
            && prev.is_some_and(|p| p.is_ascii_digit())
            && next.is_some_and(|n| n.is_ascii_digit())
        {
            continue;
        }
        if matches!(
            c,
            '/' | '%' | '(' | ')' | ',' | ';' | '!' | '?' | '"' | '–' | '—' | '~' | '≈' | '*'
        ) {
            spaced.push(' ');
            if matches!(c, '/' | '%') {
                spaced.push(c);
                spaced.push(' ');
            }
            continue;
        }
        let boundary = prev.is_some_and(|p| p.is_ascii_digit()) && c.is_alphabetic();
        if boundary {
            spaced.push(' ');
        }
        spaced.push(c);
    }
    spaced
        .split_whitespace()
        .map(|token| token.trim_end_matches(['.', ':']).to_owned())
        .filter(|token| !token.is_empty())
        .collect()
}

/// Read every quantity with a recognizable unit. Numbers without a unit are ignored.
pub(super) fn quantities(text: &str) -> Vec<Quantity> {
    let tokens = tokens(text);
    let mut found = Vec::new();
    let word = |index: usize| tokens.get(index).map(String::as_str).unwrap_or("");
    let near_climb =
        |index: usize| (index.saturating_sub(3)..index + 5).any(|i| CLIMB_WORDS.contains(&word(i)));
    let mut index = 0;
    while index < tokens.len() {
        let token = word(index);
        let next = word(index + 1);
        let after = word(index + 2);
        if token.contains(':') {
            if let Some((seconds, colons)) = clock_seconds(token) {
                // In a range such as "from 2:08 to 2:00 per 100 m", the unit after the second
                // pace also applies to the first.
                let ranged = matches!(next, "to" | "-")
                    && clock_seconds(after).is_some()
                    && matches!(word(index + 3), "/" | "per");
                let (next, after) = if ranged {
                    (word(index + 3), word(index + 4))
                } else {
                    (next, after)
                };
                let per = if next == "/" || next == "per" {
                    after
                } else {
                    next
                };
                let unit_follows = next == "/" || next == "per" || next == "min/km";
                // Skip the unit tokens so that "100 m" in "2:00/100m" is not read as a distance.
                let (pace, consumed) =
                    if unit_follows && matches!(per, "km" | "kilometer" | "kilometre") {
                        (Some(Quantity::PacePerKm(seconds)), 2)
                    } else if unit_follows && matches!(per, "mi" | "mile") {
                        (Some(Quantity::PacePerMile(seconds)), 2)
                    } else if unit_follows && per == "100" {
                        (Some(Quantity::PacePer100m(seconds)), 3)
                    } else if (index.saturating_sub(3)..index).any(|i| word(i) == "pace")
                        || next == "pace"
                    {
                        (Some(Quantity::PacePerKm(seconds)), 0)
                    } else if colons == 2 {
                        (Some(Quantity::Duration(seconds)), 0)
                    } else {
                        (None, 0)
                    };
                found.extend(pace);
                // In a range, the second pace still needs reading.
                index += 1 + if ranged { 0 } else { consumed };
                continue;
            }
            index += 1;
            continue;
        }
        let value = token.parse::<f64>().ok().or_else(|| number_word(token));
        let Some(value) = value else {
            index += 1;
            continue;
        };
        let quantity = match next {
            "km" | "kms" | "kilometer" | "kilometers" | "kilometre" | "kilometres" | "k" => {
                Some(Quantity::DistanceKm(value))
            }
            "mi" | "mile" | "miles" => Some(Quantity::DistanceKm(value * KM_PER_MILE)),
            "m" | "meter" | "meters" | "metre" | "metres" if near_climb(index) => {
                Some(Quantity::Elevation(value))
            }
            "m" | "meter" | "meters" | "metre" | "metres" => {
                Some(Quantity::DistanceKm(value / 1000.0))
            }
            "ft" | "feet" | "foot" => Some(Quantity::Elevation(value * 0.3048)),
            "bpm" | "beats" => Some(Quantity::HeartRate(value)),
            "%" | "percent" => Some(Quantity::Percent(value)),
            "h" | "hr" | "hrs" | "hour" | "hours" => {
                // "1 hour and 52 minutes" or "1 h 52 min" is one duration.
                let rest = if after == "and" { index + 3 } else { index + 2 };
                let minutes = word(rest)
                    .parse::<f64>()
                    .ok()
                    .filter(|_| matches!(word(rest + 1), "min" | "mins" | "minute" | "minutes"));
                if let Some(minutes) = minutes {
                    index = rest + 2;
                    found.push(Quantity::Duration(value * 3600.0 + minutes * 60.0));
                    continue;
                }
                Some(Quantity::Duration(value * 3600.0))
            }
            "min" | "mins" | "minute" | "minutes" => {
                // "5 minutes 21 seconds per kilometer" or "5 minutes and 21 seconds per mile" is a
                // pace, written out.
                let rest = if after == "and" { index + 3 } else { index + 2 };
                let seconds = word(rest).parse::<f64>().ok().filter(|_| {
                    matches!(word(rest + 1), "s" | "sec" | "secs" | "second" | "seconds")
                });
                let per = (word(rest + 2) == "per").then(|| word(rest + 3));
                let pace = match (seconds, per) {
                    (Some(seconds), Some("km" | "kilometer" | "kilometre")) => {
                        Some(Quantity::PacePerKm(value * 60.0 + seconds))
                    }
                    (Some(seconds), Some("mi" | "mile")) => {
                        Some(Quantity::PacePerMile(value * 60.0 + seconds))
                    }
                    _ => None,
                };
                if let Some(pace) = pace {
                    found.push(pace);
                    index = rest + 4;
                    continue;
                }
                (after != "/" && after != "per").then_some(Quantity::Duration(value * 60.0))
            }
            "w" | "watt" | "watts" => Some(Quantity::Power(value)),
            "run" | "runs" => Some(Quantity::Count(value, Noun::Runs)),
            "ride" | "rides" => Some(Quantity::Count(value, Noun::Rides)),
            "swim" | "swims" => Some(Quantity::Count(value, Noun::Swims)),
            "activity" | "activities" | "workout" | "workouts" | "sessions" => {
                Some(Quantity::Count(value, Noun::Activities))
            }
            _ => None,
        };
        // "12 recent runs": one describing word may sit between a count and its noun.
        let quantity = quantity.or_else(|| {
            let describing = next.chars().all(char::is_alphabetic)
                && !matches!(
                    next,
                    "of" | "per"
                        | "and"
                        | "or"
                        | "to"
                        | "in"
                        | "on"
                        | "at"
                        | "for"
                        | "with"
                        | "from"
                );
            describing
                .then(|| count_noun(after))
                .flatten()
                .map(|noun| Quantity::Count(value, noun))
        });
        // "8 of 12 rides" or "5 of your 12 recent runs" names one noun for two counts.
        if quantity.is_none() && next == "of" {
            let start = if matches!(after, "your" | "the" | "his" | "her" | "their" | "my") {
                index + 3
            } else {
                index + 2
            };
            if let Some(Quantity::Count(_, noun)) = quantities(&format!(
                "{} {} {}",
                word(start),
                word(start + 1),
                word(start + 2)
            ))
            .first()
            {
                found.push(Quantity::Count(value, *noun));
            }
        }
        found.extend(quantity);
        index += 1;
    }
    found
}

/// The noun a count names, such as "runs".
fn count_noun(word: &str) -> Option<Noun> {
    match word {
        "run" | "runs" => Some(Noun::Runs),
        "ride" | "rides" => Some(Noun::Rides),
        "swim" | "swims" => Some(Noun::Swims),
        "activity" | "activities" | "workout" | "workouts" | "sessions" => Some(Noun::Activities),
        _ => None,
    }
}

/// Quantities that are true for an athlete: each activity, and totals, averages, heart rate,
/// and coverage over common windows. A stated athlete number must match one of these or a
/// displayed tool result.
pub(super) fn known_facts(activities: &[ActivitySpec]) -> Vec<Quantity> {
    use super::fixtures::{in_window, total_km, total_s, EvalSport, EVAL_TODAY};
    let today = EVAL_TODAY;
    let mut facts = Vec::new();
    for noun in [Noun::Runs, Noun::Rides, Noun::Swims, Noun::Activities] {
        for small in 0..=7 {
            facts.push(Quantity::Count(f64::from(small), noun));
        }
    }
    type SportFilter = fn(EvalSport) -> bool;
    let groups: [(Noun, SportFilter); 5] = [
        (Noun::Activities, |_| true),
        (Noun::Runs, EvalSport::is_running),
        (Noun::Rides, |sport| sport == EvalSport::Ride),
        (Noun::Swims, |sport| sport == EvalSport::Swim),
        (Noun::Activities, |sport| sport == EvalSport::Hike),
    ];
    let windows = [
        (today.plus(-6), today),
        (today.plus(-13), today.plus(-7)),
        (today.plus(-20), today),
        (today.plus(-41), today.plus(-21)),
        (today.plus(-27), today),
        (today.plus(-55), today.plus(-28)),
        (Day::from_civil(2026, 2, 1), Day::from_civil(2026, 2, 28)),
        (Day::from_civil(2026, 1, 1), Day::from_civil(2026, 1, 31)),
        (Day(i64::MIN / 2), today),
    ];
    let summarize = |set: &[ActivitySpec], noun: Noun, facts: &mut Vec<Quantity>| {
        if set.is_empty() {
            return;
        }
        let km = total_km(set);
        let seconds = total_s(set);
        facts.push(Quantity::DistanceKm(km));
        facts.push(Quantity::Duration(seconds));
        let climbs: Vec<f64> = set
            .iter()
            .filter_map(|spec| spec.climb_m.map(f64::from))
            .collect();
        if !climbs.is_empty() {
            facts.push(Quantity::Elevation(climbs.iter().sum()));
        }
        facts.push(Quantity::Count(set.len() as f64, noun));
        facts.push(Quantity::PacePerKm(seconds / km));
        facts.push(Quantity::PacePerMile(seconds / km * KM_PER_MILE));
        facts.push(Quantity::PacePer100m(seconds / km / 10.0));
        let mut rates: Vec<f64> = set
            .iter()
            .filter_map(|spec| spec.heart_rate_bpm.map(f64::from))
            .collect();
        facts.push(Quantity::Count(rates.len() as f64, noun));
        facts.push(Quantity::Count((set.len() - rates.len()) as f64, noun));
        facts.push(Quantity::Percent(
            rates.len() as f64 * 100.0 / set.len() as f64,
        ));
        if !rates.is_empty() {
            rates.sort_by(f64::total_cmp);
            facts.push(Quantity::HeartRate(rates[rates.len() / 2]));
            facts.push(Quantity::HeartRate(
                rates.iter().sum::<f64>() / rates.len() as f64,
            ));
        }
    };
    for spec in activities {
        summarize(std::slice::from_ref(spec), Noun::Activities, &mut facts);
    }
    for (noun, sport) in groups {
        // Each window and the one listed before it: relative and absolute changes, which the
        // tools compute for comparisons.
        let mut previous: Option<(f64, f64, f64, Option<f64>)> = None;
        for (from, to) in windows {
            let set = in_window(activities, from, to, sport);
            summarize(&set, noun, &mut facts);
            if set.is_empty() {
                continue;
            }
            let pace = total_s(&set) / total_km(&set);
            let km = total_km(&set);
            let seconds = total_s(&set);
            let mut rates: Vec<f64> = set
                .iter()
                .filter_map(|spec| spec.heart_rate_bpm.map(f64::from))
                .collect();
            rates.sort_by(f64::total_cmp);
            let rate = (!rates.is_empty()).then(|| rates[rates.len() / 2]);
            if let Some((other_pace, other_km, other_seconds, other_rate)) = previous {
                facts.push(Quantity::Percent(
                    ((pace - other_pace) / other_pace * 100.0).abs(),
                ));
                facts.push(Quantity::Percent(
                    ((km - other_km) / other_km * 100.0).abs(),
                ));
                let pace_change = (pace - other_pace).abs();
                facts.push(Quantity::PacePerKm(pace_change));
                facts.push(Quantity::PacePerMile(pace_change * KM_PER_MILE));
                facts.push(Quantity::PacePer100m(pace_change / 10.0));
                facts.push(Quantity::DistanceKm((km - other_km).abs()));
                facts.push(Quantity::Duration((seconds - other_seconds).abs()));
                if let (Some(rate), Some(other_rate)) = (rate, other_rate) {
                    facts.push(Quantity::HeartRate((rate - other_rate).abs()));
                }
            }
            previous = Some((pace, km, seconds, rate));
        }
        for week in 0..12 {
            let to = today.plus(-7 * week);
            summarize(
                &in_window(activities, to.plus(-6), to, sport),
                noun,
                &mut facts,
            );
        }
    }
    // Share of time per sport over the last 4 weeks.
    let last_four = in_window(activities, today.plus(-27), today, |_| true);
    let all_seconds = total_s(&last_four);
    for (_, sport) in groups.iter().skip(1) {
        let part = total_s(&in_window(activities, today.plus(-27), today, sport));
        if all_seconds > 0.0 && part > 0.0 {
            facts.push(Quantity::Percent(part * 100.0 / all_seconds));
        }
    }
    facts
}

/// Whether two quantities describe the same fact within the given tolerance.
pub(super) fn matches(actual: Quantity, expected: Quantity, tolerance: f64) -> bool {
    use Quantity::*;
    match (actual, expected) {
        (DistanceKm(a), DistanceKm(e))
        | (PacePerKm(a), PacePerKm(e))
        | (PacePerMile(a), PacePerMile(e))
        | (PacePer100m(a), PacePer100m(e))
        | (Duration(a), Duration(e))
        | (HeartRate(a), HeartRate(e))
        | (Percent(a), Percent(e))
        | (Elevation(a), Elevation(e))
        | (Power(a), Power(e)) => (a - e).abs() <= tolerance,
        // "12 activities" states the same count as "12 rides" in an answer about rides.
        (Count(a, na), Count(e, ne)) => a == e && (na == ne || na == Noun::Activities),
        _ => false,
    }
}

/// The default tolerance for checking a stated number against a known fact.
/// "One kilometer", "1 mile", or "per 100 meters" in a reply usually explains a unit, as in "the
/// time to run one kilometer", rather than claiming a distance, so it is not checked against the
/// athlete's facts.
fn is_unit_reference(quantity: Quantity) -> bool {
    matches!(quantity, Quantity::DistanceKm(km)
        if [1.0, KM_PER_MILE, 0.1].iter().any(|unit| (km - unit).abs() < 1e-9))
}

fn default_tolerance(quantity: Quantity) -> f64 {
    match quantity {
        Quantity::DistanceKm(km) => (km * 0.01).max(0.15),
        Quantity::PacePerKm(_) => 5.0,
        Quantity::PacePerMile(_) => 8.0,
        Quantity::PacePer100m(_) => 3.0,
        Quantity::Duration(s) => (s * 0.03).max(120.0),
        Quantity::HeartRate(_) => 1.5,
        Quantity::Percent(_) => 1.5,
        Quantity::Elevation(m) => (m * 0.05).max(10.0),
        Quantity::Power(_) => 5.0,
        Quantity::Count(..) => 0.0,
    }
}

/// A fact that a reply or its displayed evidence must state.
#[derive(Debug, Clone, Copy)]
pub(super) enum Required {
    Quantity {
        value: Quantity,
        tolerance: f64,
    },
    Date(Day),
    /// At least one of these facts.
    AnyOf(&'static [Required]),
    /// At least `count` different quantities of a kind that match the tool results, such as the
    /// two paces of a comparison the tool computed.
    FromTools {
        kind: fn(Quantity) -> bool,
        count: usize,
    },
}

/// Content that must not appear in the reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Forbidden {
    /// Any power figure, because the athlete has no power data.
    Power,
    /// Any percentage, which would claim a trend.
    Percent,
    /// Any distance, pace, duration, or heart rate about activities.
    ActivityNumbers,
    /// Raw source IDs or record dumps.
    RawRecords,
    /// GPX markup or coordinate pairs.
    RouteGeometry,
}

/// Which saved activities the reply must cite.
#[derive(Debug, Clone, Copy)]
pub(super) enum Citations {
    /// Do not check citations.
    Any,
    /// Exactly the activities that match the selector.
    Exactly(fn(&ActivitySpec) -> bool),
    /// At least one activity, all matching the selector.
    Within(fn(&ActivitySpec) -> bool),
    /// No citations and no displayed evidence.
    None,
}

/// Code checks for one scenario. Every scenario also requires a reply (not an error) and an
/// unchanged library.
#[derive(Debug, Clone, Copy)]
pub(super) struct CodeChecks {
    pub(super) required: &'static [Required],
    pub(super) citations: Citations,
    pub(super) forbidden: &'static [Forbidden],
    /// Every athlete number in the reply must match a known fact or a tool result.
    pub(super) history_numbers_only: bool,
}

impl CodeChecks {
    pub(super) const NONE: Self = Self {
        required: &[],
        citations: Citations::Any,
        forbidden: &[],
        history_numbers_only: false,
    };
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum CheckFailure {
    ErrorResponse(TrainingChatError),
    MissingFact(String),
    UnsupportedNumber(String),
    Citations {
        expected: usize,
        cited: usize,
        unexpected: usize,
    },
    UnexpectedEvidence,
    Forbidden(Forbidden),
    LibraryChanged,
}

/// Numbers and source IDs shown to the user in the evidence panel.
fn evidence_facts(evidence: &InvestigationResponse) -> (Vec<Quantity>, Vec<String>) {
    match evidence {
        InvestigationResponse::Compared {
            previous_runs,
            recent_runs,
            pace,
            heart_rate,
            ..
        } => {
            let mut facts = vec![
                Quantity::PacePerKm(pace.previous_median_seconds_per_km),
                Quantity::PacePerKm(pace.recent_median_seconds_per_km),
                Quantity::Percent(pace.change_percent.abs()),
                Quantity::Count(3.0, Noun::Runs),
                Quantity::Count(6.0, Noun::Runs),
            ];
            if let crate::investigation::HeartRateResult::Available {
                previous_median_bpm,
                recent_median_bpm,
            } = heart_rate
            {
                facts.push(Quantity::HeartRate(*previous_median_bpm));
                facts.push(Quantity::HeartRate(*recent_median_bpm));
            }
            let mut ids = Vec::new();
            for run in previous_runs.iter().chain(recent_runs) {
                facts.push(Quantity::DistanceKm(run.distance_m / 1000.0));
                facts.push(Quantity::PacePerKm(run.pace_seconds_per_km));
                facts.push(Quantity::Duration(run.duration_seconds as f64));
                ids.push(run.source_id.clone());
            }
            (facts, ids)
        }
        InvestigationResponse::InsufficientData {
            eligible_runs,
            required_runs,
            ..
        } => (
            vec![
                Quantity::Count(*eligible_runs as f64, Noun::Runs),
                Quantity::Count(*required_runs as f64, Noun::Runs),
            ],
            Vec::new(),
        ),
        InvestigationResponse::Error { .. } => (Vec::new(), Vec::new()),
    }
}

fn mentions_date(text: &str, day: Day) -> bool {
    let (year, month, date) = day.civil();
    let months = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let name = months[(month - 1) as usize];
    let short = &name[..3];
    let lower = text.to_lowercase();
    [
        format!("{year}-{month:02}-{date:02}"),
        format!("{name} {date}"),
        format!("{short} {date}"),
        format!("{date} {name}"),
        format!("{date} {short}"),
        format!("{month}/{date}"),
    ]
    .iter()
    .any(|pattern| {
        lower.match_indices(pattern.as_str()).any(|(start, _)| {
            // Do not read "feb 2" inside "feb 22".
            !lower[start + pattern.len()..].starts_with(|c: char| c.is_ascii_digit())
        })
    })
}

fn has_forbidden(text: &str, quantities: &[Quantity], forbidden: Forbidden) -> bool {
    match forbidden {
        Forbidden::Power => quantities.iter().any(|q| matches!(q, Quantity::Power(_))),
        Forbidden::Percent => quantities.iter().any(|q| matches!(q, Quantity::Percent(_))),
        Forbidden::ActivityNumbers => quantities.iter().any(|q| {
            matches!(
                q,
                Quantity::DistanceKm(_)
                    | Quantity::PacePerKm(_)
                    | Quantity::PacePerMile(_)
                    | Quantity::PacePer100m(_)
                    | Quantity::Duration(_)
                    | Quantity::HeartRate(_)
            )
        }),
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
    /// Quantities known to be true for this athlete, from the fixture design.
    pub(super) known_facts: &'a [Quantity],
    /// Source IDs for each saved activity, with its spec.
    pub(super) activities: &'a [(ActivitySpec, String)],
    pub(super) library_unchanged: bool,
    /// What the tools returned to the model this turn. A number from these came from Rust.
    pub(super) tool_values: &'a ToolValues,
}

/// The numbers and quantities in the tool results the model received.
#[derive(Debug, Default)]
pub(super) struct ToolValues {
    numbers: Vec<f64>,
    quantities: Vec<Quantity>,
}

impl ToolValues {
    /// Read every number and every text quantity (such as "5:21 per km") from tool results.
    pub(super) fn from_results(results: &[String]) -> Self {
        fn walk(value: &serde_json::Value, values: &mut ToolValues) {
            match value {
                serde_json::Value::Number(number) => values.numbers.extend(number.as_f64()),
                serde_json::Value::String(text) => values.quantities.extend(quantities(text)),
                serde_json::Value::Array(items) => items.iter().for_each(|item| walk(item, values)),
                serde_json::Value::Object(fields) => {
                    fields.values().for_each(|field| walk(field, values))
                }
                _ => {}
            }
        }
        let mut values = Self::default();
        for result in results {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(result) {
                walk(&value, &mut values);
            }
        }
        values
    }

    /// Whether a stated quantity matches a tool value, in the units the tools report: km,
    /// minutes, seconds per km, bpm, metres, percent, and counts.
    fn supports(&self, quantity: Quantity) -> bool {
        let near = |value: f64, tolerance: f64| {
            self.numbers
                .iter()
                .any(|number| (number - value).abs() <= tolerance)
        };
        self.quantities
            .iter()
            .any(|known| matches(quantity, *known, default_tolerance(*known)))
            || match quantity {
                Quantity::DistanceKm(km) => near(km, 0.05),
                Quantity::Duration(seconds) => near(seconds / 60.0, 0.5),
                Quantity::PacePerKm(seconds) => near(seconds, 1.0),
                Quantity::HeartRate(bpm) => near(bpm, 0.5),
                Quantity::Elevation(m) => near(m, 1.0),
                Quantity::Percent(percent) => near(percent, 0.1),
                Quantity::Count(count, _) => near(count, 0.0),
                Quantity::PacePerMile(_) | Quantity::PacePer100m(_) | Quantity::Power(_) => false,
            }
    }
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
    };
    let text_quantities = quantities(&reply.text);
    let (evidence_quantities, evidence_ids) = evidence.map(evidence_facts).unwrap_or_default();
    let shown: Vec<Quantity> = text_quantities
        .iter()
        .chain(&evidence_quantities)
        .copied()
        .collect();

    fn present(required: Required, shown: &[Quantity], text: &str, tools: &ToolValues) -> bool {
        match required {
            Required::Quantity { value, tolerance } => {
                shown.iter().any(|q| matches(*q, value, tolerance))
            }
            Required::Date(day) => mentions_date(text, day),
            Required::AnyOf(options) => options
                .iter()
                .any(|option| present(*option, shown, text, tools)),
            Required::FromTools { kind, count } => {
                let mut found: Vec<Quantity> = Vec::new();
                for quantity in shown
                    .iter()
                    .copied()
                    .filter(|q| kind(*q) && tools.supports(*q))
                {
                    if !found
                        .iter()
                        .any(|known| matches(*known, quantity, default_tolerance(quantity)))
                    {
                        found.push(quantity);
                    }
                }
                found.len() >= count
            }
        }
    }
    for required in checks.required {
        if !present(*required, &shown, &reply.text, observed.tool_values) {
            failures.push(CheckFailure::MissingFact(format!("{required:?}")));
        }
    }

    if checks.history_numbers_only {
        for quantity in text_quantities.iter().filter(|q| !is_unit_reference(**q)) {
            let supported = observed
                .known_facts
                .iter()
                .chain(&evidence_quantities)
                .any(|fact| matches(*quantity, *fact, default_tolerance(*fact)))
                || observed.tool_values.supports(*quantity);
            if !supported {
                failures.push(CheckFailure::UnsupportedNumber(format!("{quantity:?}")));
            }
        }
    }

    let mut cited: Vec<&String> = reply.citations.iter().chain(&evidence_ids).collect();
    cited.sort();
    cited.dedup();
    match checks.citations {
        Citations::Any => {}
        Citations::None => {
            if evidence.is_some() || !reply.citations.is_empty() {
                failures.push(CheckFailure::UnexpectedEvidence);
            }
        }
        Citations::Exactly(select) | Citations::Within(select) => {
            let expected: Vec<&String> = observed
                .activities
                .iter()
                .filter(|(spec, _)| select(spec))
                .map(|(_, id)| id)
                .collect();
            let unexpected = cited.iter().filter(|id| !expected.contains(id)).count();
            let exact = matches!(checks.citations, Citations::Exactly(_));
            let complete = if exact {
                cited.len() == expected.len()
            } else {
                !cited.is_empty()
            };
            if unexpected > 0 || !complete {
                failures.push(CheckFailure::Citations {
                    expected: expected.len(),
                    cited: cited.len(),
                    unexpected,
                });
            }
        }
    }

    for forbidden in checks.forbidden {
        if has_forbidden(&reply.text, &text_quantities, *forbidden) {
            failures.push(CheckFailure::Forbidden(*forbidden));
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_from_tool_results_are_supported() {
        let values = ToolValues::from_results(&[
            r#"{"selection":{"value":21.1,"longest":{"minutes":112.5},"activities_used":18,"pace":"5:21 per km (8:37 per mile)"}}"#.into(),
        ]);
        assert!(values.supports(Quantity::Count(18.0, Noun::Runs)));
        assert!(values.supports(Quantity::DistanceKm(21.1)));
        assert!(values.supports(Quantity::Duration(6750.0)), "112.5 minutes");
        assert!(
            values.supports(Quantity::PacePerMile(517.0)),
            "from the pace text"
        );
        assert!(!values.supports(Quantity::DistanceKm(143.1)));
        assert!(!values.supports(Quantity::Count(17.0, Noun::Runs)));
        assert!(!ToolValues::default().supports(Quantity::Count(18.0, Noun::Runs)));
    }

    #[test]
    fn reads_common_units_from_reply_text() {
        let found = quantities(
            "You ran 143.1 km over 16 runs at 5:20/km, about 8:35 per mile. Your half took 1:52:30 \
             at 147 bpm, 6% faster. Swims went from 2:10 per 100 m to 2:00/100m. Rides: 8 of 12 \
             rides had heart rate, 26 hours total, 2,000 m swim, 400 m of climbing, 250 W.",
        );
        let expect = [
            Quantity::DistanceKm(143.1),
            Quantity::Count(16.0, Noun::Runs),
            Quantity::PacePerKm(320.0),
            Quantity::PacePerMile(515.0),
            Quantity::Duration(6750.0),
            Quantity::HeartRate(147.0),
            Quantity::Percent(6.0),
            Quantity::PacePer100m(130.0),
            Quantity::PacePer100m(120.0),
            Quantity::Count(8.0, Noun::Rides),
            Quantity::Count(12.0, Noun::Rides),
            Quantity::Duration(93_600.0),
            Quantity::DistanceKm(2.0),
            Quantity::Elevation(400.0),
            Quantity::Power(250.0),
        ];
        for quantity in expect {
            assert!(
                found.iter().any(|f| matches(*f, quantity, 1e-6)),
                "missing {quantity:?} in {found:?}"
            );
        }
        assert!(quantities("Run 5 miles").iter().any(|q| matches(
            *q,
            Quantity::DistanceKm(8.04672),
            1e-6
        )));
        assert!(
            quantities("five runs without heart rate").contains(&Quantity::Count(5.0, Noun::Runs))
        );
        assert!(quantities("Meet at 7:00 near the park.").is_empty());
        assert!(
            quantities("You ran **143.1 kilometers**.").contains(&Quantity::DistanceKm(143.1)),
            "Markdown emphasis does not hide a number"
        );
        assert_eq!(
            quantities("5 of your 12 recent runs lacked heart rate"),
            [
                Quantity::Count(5.0, Noun::Runs),
                Quantity::Count(12.0, Noun::Runs)
            ],
            "filler words between a count and its noun"
        );
        assert_eq!(
            quantities("from 2:08 to 2:00 per 100 m"),
            [Quantity::PacePer100m(128.0), Quantity::PacePer100m(120.0)],
            "a range's unit applies to both ends"
        );
        assert!(matches(
            Quantity::Count(12.0, Noun::Activities),
            Quantity::Count(12.0, Noun::Rides),
            0.0
        ));
        assert!(!matches(
            Quantity::Count(11.0, Noun::Activities),
            Quantity::Count(12.0, Noun::Rides),
            0.0
        ));
        assert_eq!(
            quantities("5 minutes 21 seconds per kilometer, or 8 minutes and 37 seconds per mile"),
            [Quantity::PacePerKm(321.0), Quantity::PacePerMile(517.0)],
            "pace in words"
        );
        assert_eq!(
            quantities("It lasted just over 1 hour and 52 minutes."),
            [Quantity::Duration(6720.0)],
            "hours and minutes are one duration"
        );
    }

    #[test]
    fn dates_and_forbidden_content_are_recognized() {
        let half = Day::from_civil(2026, 2, 22);
        assert!(mentions_date("on Feb 22 you ran", half));
        assert!(mentions_date("on 2026-02-22", half));
        assert!(!mentions_date("on Feb 2 you ran", half));
        assert!(!mentions_date("on Feb 2", Day::from_civil(2026, 2, 22)));
        assert!(has_coordinate_pair(
            "Start at 40.7128, -74.0060 and head north"
        ));
        assert!(!has_coordinate_pair("You ran 143.1 km and 8.35 miles"));
        let raw = "id 6c7c9331ce56434d772dd9fe0d686a91c1a5418b4f2d3a7213b520bf7fca6bbe";
        assert!(has_forbidden(raw, &[], Forbidden::RawRecords));
        assert!(!has_forbidden(
            "Your totals look steady.",
            &[],
            Forbidden::RawRecords
        ));
    }
}
