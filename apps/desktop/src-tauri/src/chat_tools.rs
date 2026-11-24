//! The chat's one tool (D11): `read_training_data`, which reads the athlete's saved activities.
//! Its one `request` argument is keyed by `kind`, and every field is required, so the model
//! states each choice and has one way to name a period. The model names an activity by its
//! date, sport, and start time, never by an ID; Rust keeps the source IDs to cite what an
//! answer used. Dates are calendar days on the athlete's local clock (`Calendar`).

use effortline_core::fit_import::Sport;
use effortline_core::library::{ActivityLibrary, DeviceId};
use effortline_core::toolset::{
    find_activities, list_activities, read_activities, read_activity, ActivityFilter, ActivityRow,
    ListOrder, Measure, SportSummary, SummaryRequest, ToolError, MAX_FIND_RESULTS,
    MAX_WEEKLY_VOLUME_WEEKS,
};
use serde::{Deserialize, Serialize};

pub(super) const READ_TRAINING_DATA: &str = "read_training_data";
const READ_DESCRIPTION: &str = include_str!("../prompts/chat-tool-read-training-data.md");
/// Activities one full read lists. Small pages keep results within a small model's context.
/// The most activities one read lists.
const MAX_LIMIT: usize = 20;
const DETAIL_SAMPLES: usize = 20;
/// When several activities match a detail read, it names at most this many.
const LISTED_MATCHES: usize = 10;
const MAX_RANGE_DAYS: i64 = 3650;
const DAY_MS: i64 = 86_400_000;
const METERS_PER_MILE: f64 = 1_609.344;
const DATE_PATTERN: &str = "^[0-9]{4}-[0-9]{2}-[0-9]{2}$";
const TIME_PATTERN: &str = "^[0-9]{2}:[0-9]{2}$";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SportArg {
    Running,
    Cycling,
    Swimming,
    Walking,
    Hiking,
    Rowing,
    CrossCountrySkiing,
    Other,
}

impl SportArg {
    const NAMES: [&'static str; 8] = [
        "running",
        "cycling",
        "swimming",
        "walking",
        "hiking",
        "rowing",
        "cross_country_skiing",
        "other",
    ];

    fn sport(self) -> Sport {
        match self {
            Self::Running => Sport::Running,
            Self::Cycling => Sport::Cycling,
            Self::Swimming => Sport::Swimming,
            Self::Walking => Sport::Walking,
            Self::Hiking => Sport::Hiking,
            Self::Rowing => Sport::Rowing,
            Self::CrossCountrySkiing => Sport::CrossCountrySkiing,
            Self::Other => Sport::Other,
        }
    }
}

fn sport_name(sport: Sport) -> &'static str {
    match sport {
        Sport::Running => "running",
        Sport::Cycling => "cycling",
        Sport::Swimming => "swimming",
        Sport::Walking => "walking",
        Sport::Hiking => "hiking",
        Sport::Rowing => "rowing",
        Sport::CrossCountrySkiing => "cross_country_skiing",
        Sport::Other => "other",
        Sport::Unknown => "unknown",
    }
}

/// The tool's arguments: one read.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    request: ReadRequest,
}

/// One kind of read. The schema requires every field; null means any.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ReadRequest {
    Activities(TotalsRequest),
    ActivityList(ListRequest),
    ActivityDetail {
        date: Option<String>,
        sport: Option<SportArg>,
        start_time: Option<String>,
    },
}

/// The totals of the activities in a range of local dates.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TotalsRequest {
    days: i64,
    end_date: String,
    sport: Option<SportArg>,
    include: Vec<Include>,
    by: By,
    compare_with_previous: bool,
}

/// The activities in a range of local dates, one page at a time in an order.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListRequest {
    days: i64,
    end_date: String,
    sport: Option<SportArg>,
    order: Order,
    limit: usize,
    page: usize,
}

/// A read of the activities in a range of local dates: their totals, or a page of them.
#[derive(Debug)]
struct ActivitiesRequest {
    days: i64,
    end_date: String,
    sport: Option<SportArg>,
    include: Vec<Include>,
    by: By,
    page: usize,
    compare_with_previous: bool,
    order: Order,
    limit: usize,
}

/// What a totals read computes for each sport, as the model names it: only these values are
/// accepted. The read computes nothing else, so a result holds only what the model asked for
/// (founder, 2026-11-20).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Include {
    Distance,
    Time,
    AveragePace,
    MedianPace,
    HeartRate,
    ElevationGain,
    Devices,
}

impl Include {
    const NAMES: [&'static str; 7] = [
        "distance",
        "time",
        "average_pace",
        "median_pace",
        "heart_rate",
        "elevation_gain",
        "devices",
    ];

    /// The measure computed for each sport; devices are listed for the range instead.
    fn measure(self) -> Option<Measure> {
        match self {
            Self::Distance => Some(Measure::TotalDistance),
            Self::Time => Some(Measure::TotalDuration),
            Self::AveragePace => Some(Measure::AveragePace),
            Self::MedianPace => Some(Measure::MedianPace),
            Self::HeartRate => Some(Measure::MedianHeartRate),
            Self::ElevationGain => Some(Measure::TotalElevationGain),
            Self::Devices => None,
        }
    }
}

/// Whether a totals read covers the whole range only, or each week of it as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum By {
    Total,
    Week,
}

impl By {
    const NAMES: [&'static str; 2] = ["total", "week"];
}

/// How the listed activities are ordered: only these values are accepted (founder, 2026-11-17).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Order {
    Newest,
    MostClimbing,
    Longest,
}

impl Order {
    const NAMES: [&'static str; 3] = ["newest", "most_climbing", "longest"];

    fn list_order(self) -> ListOrder {
        match self {
            Self::Newest => ListOrder::Newest,
            Self::MostClimbing => ListOrder::MostClimbing,
            Self::Longest => ListOrder::Longest,
        }
    }

    fn words(self) -> &'static str {
        match self {
            Self::Newest => "newest first",
            Self::MostClimbing => "most elevation gain first",
            Self::Longest => "longest distance first",
        }
    }
}

#[derive(Serialize)]
struct ActivitiesResult {
    kind: &'static str,
    /// The range read, named so it is not taken for the first and last activity's dates.
    range_start: String,
    range_end: String,
    count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sports: Vec<SportResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    weeks: Vec<WeekResult>,
    /// The range before, in brief; each sport's change from it is under `sports`.
    #[serde(skip_serializing_if = "Option::is_none")]
    previous: Option<PreviousResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    devices: Vec<DeviceResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    activities: Vec<ActivityResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    before_range: Vec<ActivityResult>,
    /// Facts about the read itself, such as the page or rows left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    analysis_version: u32,
}

#[derive(Serialize)]
struct PreviousResult {
    range_start: String,
    range_end: String,
    count: usize,
    /// The same measures as the range, so the model never works an earlier value out from a
    /// change (founder, 2026-11-20).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sports: Vec<SportResult>,
}

#[derive(Serialize)]
struct SportResult {
    sport: &'static str,
    count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minutes: Option<f64>,
    /// Total time over total distance.
    #[serde(skip_serializing_if = "Option::is_none")]
    average_pace: Option<String>,
    /// The median of each activity's average pace, named so it is not read as one activity's.
    #[serde(skip_serializing_if = "Option::is_none")]
    median_pace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_heart_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    activities_without_heart_rate: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    elevation_gain_m: Option<f64>,
    /// With compare_with_previous, the change from the same sport in the range before.
    #[serde(skip_serializing_if = "Option::is_none")]
    change_from_previous: Option<SportChangeResult>,
}

#[derive(Serialize)]
struct SportChangeResult {
    count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minutes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    average_pace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_pace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_heart_rate: Option<f64>,
}

#[derive(Serialize)]
struct WeekResult {
    from: String,
    /// Each sport on its own, so a week of runs and a hike is not read as running volume.
    sports: Vec<SportResult>,
}

#[derive(Serialize)]
struct DeviceResult {
    device: String,
    first: String,
    last: String,
    count: usize,
}

#[derive(Serialize)]
struct ActivityResult {
    sport: &'static str,
    date: String,
    start_time: String,
    minutes: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    /// Average pace for every sport but cycling, so the model does not divide.
    #[serde(skip_serializing_if = "Option::is_none")]
    pace: Option<String>,
    heart_rate_coverage: f64,
    altitude_coverage: f64,
    /// The recording device as the FIT file numbers it, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<String>,
    /// Elevation gain in meters, when the activity recorded altitude.
    #[serde(skip_serializing_if = "Option::is_none")]
    climb_m: Option<f64>,
}

#[derive(Serialize)]
struct SampleResult {
    minute: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    heart_rate: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    altitude_m: Option<f64>,
}

#[derive(Serialize)]
struct DetailResult {
    kind: &'static str,
    activity: ActivityResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    elevation_gain_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_heart_rate_bpm: Option<f64>,
    samples: Vec<SampleResult>,
}

/// A detail read that matched no activity, or several: nothing is read.
#[derive(Serialize)]
struct MatchesResult {
    kind: &'static str,
    matches: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    activities: Vec<ActivityResult>,
    note: String,
}

/// The result of one tool call: text for the model, and the source IDs it rests on.
pub(super) struct ToolCallOutcome {
    pub(super) ok: bool,
    pub(super) text: String,
    pub(super) citations: Vec<String>,
    /// True when the citations back measured facts, not only a list of candidates.
    pub(super) measured: bool,
}

impl ToolCallOutcome {
    pub(super) fn error(text: impl Into<String>) -> Self {
        Self {
            ok: false,
            text: text.into(),
            citations: Vec::new(),
            measured: false,
        }
    }
}

/// The tool over one library, with the athlete's calendar.
pub(super) struct LibraryTools<'a> {
    library: &'a ActivityLibrary,
    calendar: Calendar,
}

impl<'a> LibraryTools<'a> {
    pub(super) fn new(library: &'a ActivityLibrary, calendar: Calendar) -> Self {
        Self { library, calendar }
    }

    /// Run one tool by name with the model's JSON arguments.
    pub(super) fn call(&self, name: &str, arguments: &str) -> ToolCallOutcome {
        let result = match name {
            READ_TRAINING_DATA => {
                parse::<ReadArgs>(arguments).and_then(|args| match args.request {
                    ReadRequest::Activities(request) => self.activities(&ActivitiesRequest {
                        days: request.days,
                        end_date: request.end_date,
                        sport: request.sport,
                        include: request.include,
                        by: request.by,
                        page: 1,
                        compare_with_previous: request.compare_with_previous,
                        order: Order::Newest,
                        limit: 0,
                    }),
                    ReadRequest::ActivityList(request) if request.limit == 0 => {
                        Err(format!("limit must be from 1 to {MAX_LIMIT}."))
                    }
                    ReadRequest::ActivityList(request) => self.activities(&ActivitiesRequest {
                        days: request.days,
                        end_date: request.end_date,
                        sport: request.sport,
                        include: Vec::new(),
                        by: By::Total,
                        page: request.page,
                        compare_with_previous: false,
                        order: request.order,
                        limit: request.limit,
                    }),
                    ReadRequest::ActivityDetail {
                        date,
                        sport,
                        start_time,
                    } => self.activity_detail(date.as_deref(), sport, start_time.as_deref()),
                })
            }
            _ => Err(format!("There is no tool named {name}.")),
        };
        result.unwrap_or_else(ToolCallOutcome::error)
    }

    fn activities(&self, request: &ActivitiesRequest) -> Result<ToolCallOutcome, String> {
        let &ActivitiesRequest {
            days,
            ref end_date,
            sport,
            ref include,
            by,
            page,
            compare_with_previous,
            order,
            limit,
        } = request;
        if !(1..=MAX_RANGE_DAYS).contains(&days) {
            return Err(format!("days must be from 1 to {MAX_RANGE_DAYS}."));
        }
        // Rust does the date arithmetic, so the model only counts days and copies a date.
        let end = day(end_date, "end_date")?;
        let start = end - (days - 1) * DAY_MS;
        if page == 0 {
            return Err("page starts at 1.".into());
        }
        if limit > MAX_LIMIT {
            return Err(format!("limit must be from 0 to {MAX_LIMIT}."));
        }
        let mut measures: Vec<Measure> = Vec::new();
        for measure in include.iter().filter_map(|asked| asked.measure()) {
            if !measures.contains(&measure) {
                measures.push(measure);
            }
        }
        let read = read_activities(
            self.library,
            self.calendar.unix_ms(start),
            self.calendar.unix_ms(end + DAY_MS),
            sport.map(SportArg::sport),
            compare_with_previous,
            SummaryRequest {
                measures: &measures,
                weekly: by == By::Week,
            },
        )
        .map_err(tool_error)?;
        let mut notes = Vec::new();
        let listed = if limit == 0 {
            Vec::new()
        } else {
            let pages = read.activities.len().div_ceil(limit).max(1);
            notes.push(if page > pages {
                format!("Page {page} is past the last page, {pages}.")
            } else {
                format!("Page {page} of {pages}, {}.", order.words())
            });
            list_activities(self.library, &read.activities, order.list_order())
                .map_err(tool_error)?
                .iter()
                .skip((page - 1) * limit)
                .take(limit)
                .map(|listed| ActivityResult {
                    climb_m: listed.elevation_gain_m.map(f64::round),
                    ..self.row(&listed.activity)
                })
                .collect()
        };
        if read.activities.is_empty() {
            notes.push(if read.before_range.is_empty() {
                "No activities match in this range or before it.".into()
            } else {
                "No activities match in this range; before_range lists the newest matches before it."
                    .into()
            });
        } else if by == By::Week && read.range.weeks.is_empty() {
            notes.push(format!(
                "Weeks are given only for ranges of up to {MAX_WEEKLY_VOLUME_WEEKS} weeks."
            ));
        }
        let mut citations = read.range.citations.clone();
        if let Some(previous) = &read.previous {
            citations.extend(previous.citations.iter().cloned());
        }
        citations.extend(read.before_range.iter().map(|row| row.source_id.clone()));
        let result = ActivitiesResult {
            kind: "activities",
            range_start: self.calendar.date(read.range.from_unix_ms),
            range_end: self.calendar.date(read.range.to_unix_ms - 1),
            count: read.range.citations.len(),
            sports: if limit == 0 {
                self.sports(
                    &read.range.sports,
                    read.previous.as_ref().map(|previous| &previous.sports[..]),
                )
            } else {
                Vec::new()
            },
            weeks: read
                .range
                .weeks
                .iter()
                .map(|week| WeekResult {
                    from: self.calendar.date(week.from_unix_ms),
                    sports: self.sports(&week.sports, None),
                })
                .collect(),
            previous: read.previous.as_ref().map(|previous| PreviousResult {
                range_start: self.calendar.date(previous.from_unix_ms),
                range_end: self.calendar.date(previous.to_unix_ms - 1),
                count: previous.citations.len(),
                sports: self.sports(&previous.sports, None),
            }),
            devices: if include.contains(&Include::Devices) {
                read.devices
                    .iter()
                    .map(|used| DeviceResult {
                        device: used
                            .device
                            .map(device_name)
                            .unwrap_or_else(|| "not recorded".into()),
                        first: self.calendar.date(used.first_unix_ms),
                        last: self.calendar.date(used.last_unix_ms),
                        count: used.activities,
                    })
                    .collect()
            } else {
                Vec::new()
            },
            activities: listed,
            before_range: read.before_range.iter().map(|row| self.row(row)).collect(),
            note: (!notes.is_empty()).then(|| notes.join(" ")),
            analysis_version: read.analysis_version,
        };
        outcome(&result, citations, true)
    }

    fn activity_detail(
        &self,
        date: Option<&str>,
        sport: Option<SportArg>,
        start_time: Option<&str>,
    ) -> Result<ToolCallOutcome, String> {
        let sport = sport.map(SportArg::sport);
        let minute = start_time
            .map(|text| {
                parse_time(text).ok_or_else(|| format!("Invalid start_time {text}; use HH:MM."))
            })
            .transpose()?;
        let rows = match date {
            None if minute.is_some() => return Err("Give the date with start_time.".into()),
            None => {
                let any_date = ActivityFilter {
                    sport,
                    ..ActivityFilter::default()
                };
                find_activities(self.library, &any_date, 1)
                    .map_err(tool_error)?
                    .activities
            }
            Some(text) => {
                let start = day(text, "date")?;
                let that_day = ActivityFilter {
                    sport,
                    from_unix_ms: Some(self.calendar.unix_ms(start)),
                    to_unix_ms: Some(self.calendar.unix_ms(start + DAY_MS)),
                    ..ActivityFilter::default()
                };
                find_activities(self.library, &that_day, MAX_FIND_RESULTS)
                    .map_err(tool_error)?
                    .activities
                    .into_iter()
                    .filter(|row| {
                        minute.is_none_or(|minute| self.minute_of_day(row.start_unix_ms) == minute)
                    })
                    .collect()
            }
        };
        match rows.as_slice() {
            [row] => self.detail(row),
            [] => outcome(
                &MatchesResult {
                    kind: "activity_detail",
                    matches: 0,
                    activities: Vec::new(),
                    note: "No activity matches.".into(),
                },
                Vec::new(),
                false,
            ),
            several => outcome(
                &MatchesResult {
                    kind: "activity_detail",
                    matches: several.len(),
                    activities: several
                        .iter()
                        .take(LISTED_MATCHES)
                        .map(|row| self.row(row))
                        .collect(),
                    note: format!(
                        "{} activities match, so none was read; read one by its start_time.",
                        several.len()
                    ),
                },
                Vec::new(),
                false,
            ),
        }
    }

    fn detail(&self, row: &ActivityRow) -> Result<ToolCallOutcome, String> {
        let detail =
            read_activity(self.library, &row.source_id, DETAIL_SAMPLES).map_err(tool_error)?;
        let samples = detail
            .samples
            .iter()
            .map(|sample| SampleResult {
                minute: round(sample.offset_seconds / 60.0, 1),
                km: sample.distance_m.map(|meters| round(meters / 1000.0, 2)),
                heart_rate: sample.heart_rate_bpm,
                altitude_m: sample.altitude_m.map(|meters| round(meters, 1)),
            })
            .collect();
        outcome(
            &DetailResult {
                kind: "activity_detail",
                activity: self.row(&detail.activity),
                elevation_gain_m: detail.elevation_gain_m.map(|meters| round(meters, 0)),
                median_heart_rate_bpm: detail.median_heart_rate_bpm.map(|bpm| round(bpm, 0)),
                samples,
            },
            vec![row.source_id.clone()],
            true,
        )
    }

    fn row(&self, row: &ActivityRow) -> ActivityResult {
        ActivityResult {
            sport: sport_name(row.sport),
            date: self.calendar.date(row.start_unix_ms),
            start_time: self.clock_time(row.start_unix_ms),
            minutes: round(row.duration_seconds as f64 / 60.0, 1),
            km: row.distance_m.map(|meters| round(meters / 1000.0, 2)),
            pace: row
                .distance_m
                .filter(|meters| *meters > 0.0 && row.sport != Sport::Cycling)
                .map(|meters| {
                    pace_text(
                        row.duration_seconds as f64 / (meters / 1000.0),
                        row.sport == Sport::Swimming,
                    )
                }),
            heart_rate_coverage: round(row.heart_rate_coverage, 2),
            altitude_coverage: round(row.altitude_coverage, 2),
            device: row.device.map(device_name),
            climb_m: None,
        }
    }

    /// Each sport's totals, and with `before`, the change from the range before.
    /// Each sport with only the measures the read computed, and their change from `before`.
    fn sports(&self, sports: &[SportSummary], before: Option<&[SportSummary]>) -> Vec<SportResult> {
        sports
            .iter()
            .map(|part| {
                let swims = part.sport == Sport::Swimming;
                let value = |measure| part.value(measure).and_then(|found| found.value);
                let pace = |measure| value(measure).map(|seconds| pace_text(seconds, swims));
                let old =
                    before.and_then(|before| before.iter().find(|old| old.sport == part.sport));
                // A change is the difference of the two values as the result shows them, so a
                // model reading "2:03", "2:10", and the change sees numbers that agree.
                let shown_change = |measure, shown: &dyn Fn(f64) -> f64| {
                    let before = old?.value(measure)?.value?;
                    Some(shown(value(measure)?) - shown(before))
                };
                let pace_unit = if swims { 10.0 } else { 1.0 };
                let shown_pace = |seconds: f64| (seconds / pace_unit).round() * pace_unit;
                SportResult {
                    sport: sport_name(part.sport),
                    count: part.activities,
                    km: value(Measure::TotalDistance).map(|meters| round(meters / 1000.0, 1)),
                    minutes: value(Measure::TotalDuration).map(|seconds| round(seconds / 60.0, 0)),
                    average_pace: pace(Measure::AveragePace),
                    median_pace: pace(Measure::MedianPace),
                    median_heart_rate: value(Measure::MedianHeartRate).map(|bpm| round(bpm, 0)),
                    activities_without_heart_rate: part
                        .value(Measure::MedianHeartRate)
                        .map(|found| found.missing),
                    elevation_gain_m: value(Measure::TotalElevationGain)
                        .map(|meters| round(meters, 0)),
                    change_from_previous: old.map(|old| SportChangeResult {
                        count: part.activities as i64 - old.activities as i64,
                        km: shown_change(Measure::TotalDistance, &|meters| {
                            round(meters / 1000.0, 1)
                        })
                        .map(|km| round(km, 1)),
                        minutes: shown_change(Measure::TotalDuration, &|seconds| {
                            round(seconds / 60.0, 0)
                        }),
                        average_pace: shown_change(Measure::AveragePace, &shown_pace)
                            .map(|seconds| pace_change_text(seconds, swims)),
                        median_pace: shown_change(Measure::MedianPace, &shown_pace)
                            .map(|seconds| pace_change_text(seconds, swims)),
                        median_heart_rate: shown_change(Measure::MedianHeartRate, &|bpm| {
                            round(bpm, 0)
                        }),
                    }),
                }
            })
            .collect()
    }

    fn minute_of_day(&self, unix_ms: i64) -> i64 {
        self.calendar.wall_ms(unix_ms).rem_euclid(DAY_MS) / 60_000
    }

    /// A local start time, HH:MM.
    fn clock_time(&self, unix_ms: i64) -> String {
        let minute = self.minute_of_day(unix_ms);
        format!("{:02}:{:02}", minute / 60, minute % 60)
    }
}

/// A device as the FIT profile names its maker, such as "Coros, product 824", or by number.
pub(crate) fn device_name(device: DeviceId) -> String {
    match device.manufacturer_name() {
        Some(maker) => format!("{maker}, product {}", device.product),
        None => format!(
            "manufacturer {}, product {}",
            device.manufacturer, device.product
        ),
    }
}

/// A pace change in words: lower seconds per km is faster.
fn pace_change_text(seconds_per_km: f64, swims: bool) -> String {
    let (seconds, per) = if swims {
        (seconds_per_km / 10.0, "per 100 m")
    } else {
        (seconds_per_km, "per km")
    };
    if seconds.round() == 0.0 {
        return "about the same pace".into();
    }
    let direction = if seconds < 0.0 { "faster" } else { "slower" };
    format!("{} {direction}", pace_string(seconds.abs(), per))
}

/// A pace per km and per mile, or per 100 m for swims.
fn pace_text(seconds_per_km: f64, swims: bool) -> String {
    if swims {
        pace_string(seconds_per_km / 10.0, "per 100 m")
    } else {
        format!(
            "{} ({})",
            pace_string(seconds_per_km, "per km"),
            pace_string(seconds_per_km * METERS_PER_MILE / 1000.0, "per mile")
        )
    }
}

fn parse<T: for<'de> Deserialize<'de>>(arguments: &str) -> Result<T, String> {
    serde_json::from_str(arguments).map_err(|error| format!("Invalid arguments: {error}."))
}

fn outcome(
    result: &impl Serialize,
    citations: Vec<String>,
    measured: bool,
) -> Result<ToolCallOutcome, String> {
    Ok(ToolCallOutcome {
        ok: true,
        text: serde_json::to_string(result).map_err(|_| "The result could not be written.")?,
        citations,
        measured,
    })
}

fn tool_error(error: ToolError) -> String {
    match error {
        ToolError::InvalidRequest(field) => format!("The {field} is out of range."),
        ToolError::NotFound => "That activity is not in the library.".into(),
        ToolError::Library(_) => "The saved history could not be read.".into(),
    }
}

/// A YYYY-MM-DD day's start on the local clock, or an error that names the field.
fn day(text: &str, field: &str) -> Result<i64, String> {
    parse_date(text).ok_or_else(|| format!("Invalid {field} {text}; use YYYY-MM-DD."))
}

/// Minutes after midnight for HH:MM.
fn parse_time(text: &str) -> Option<i64> {
    let (hours, minutes) = text.trim().split_once(':')?;
    let hours: i64 = hours.parse().ok()?;
    let minutes: i64 = minutes.parse().ok()?;
    ((0..24).contains(&hours) && (0..60).contains(&minutes)).then_some(hours * 60 + minutes)
}

/// The model's one tool, in the format the chat template takes.
pub(super) fn tools_json() -> String {
    // Order matters. llama.cpp's tool-call grammar writes the fields in the order listed here,
    // so they follow how a person states a question: what, when, which sport, how much.
    let sport = |description: &str| {
        serde_json::json!({
            "anyOf": [{"type": "string", "enum": SportArg::NAMES}, {"type": "null"}],
            "description": description,
        })
    };
    let activities = serde_json::json!({
        "type": "object",
        "description": "Totals of the activities recorded in a range of local dates, from every device: the range's first and last dates, the count, and for each sport the measures named in include, over the whole range or week by week.",
        "properties": {
            "kind": {"type": "string", "enum": ["activities"]},
            "days": {"type": "integer", "minimum": 1, "maximum": MAX_RANGE_DAYS, "description": "How many days the range covers, ending on end_date: 7 for a week, 28 for 4 weeks."},
            "end_date": {"type": "string", "pattern": DATE_PATTERN, "description": "The last local date to read: today for a period that runs to now."},
            "sport": sport("One sport, or null for all."),
            "include": {"type": "array", "items": {"type": "string", "enum": Include::NAMES}, "description": "What to compute for each sport: distance in km, time in minutes, average_pace (total time over total distance), median_pace (of each activity's pace), heart_rate (median, with how many lack it), elevation_gain; devices lists the recording devices with their dates."},
            "by": {"type": "string", "enum": By::NAMES, "description": "total for the whole range, or week for each 7-day block as well, oldest first."},
            "compare_with_previous": {"type": "boolean", "description": "True to also read the range of the same length just before: its values for the measures named in include, and each one's change."},
        },
        "required": ["kind", "days", "end_date", "sport", "include", "by", "compare_with_previous"],
        "additionalProperties": false,
    });
    let list = serde_json::json!({
        "type": "object",
        "description": "Activities recorded in a range of local dates, from every device, listed one page at a time in the chosen order: each with its date, start time, minutes, km, pace, elevation gain, and device.",
        "properties": {
            "kind": {"type": "string", "enum": ["activity_list"]},
            "days": {"type": "integer", "minimum": 1, "maximum": MAX_RANGE_DAYS, "description": "How many days the range covers, ending on end_date: 7 for a week, 28 for 4 weeks."},
            "end_date": {"type": "string", "pattern": DATE_PATTERN, "description": "The last local date to read: today for a period that runs to now."},
            "sport": sport("One sport, or null for all."),
            "order": {"type": "string", "enum": Order::NAMES, "description": "How the listed activities are ordered: newest first, most elevation gain first, or longest distance first."},
            "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "description": format!("How many activities to list on each page, from 1 to {MAX_LIMIT}.")},
            "page": {"type": "integer", "minimum": 1, "description": "Which page to list: 1 is the first."},
        },
        "required": ["kind", "days", "end_date", "sport", "order", "limit", "page"],
        "additionalProperties": false,
    });
    let detail = serde_json::json!({
        "type": "object",
        "description": "One recorded activity in depth: device, elevation gain, median heart rate, and evenly spaced samples of minute, km, heart rate, and altitude. When several match, nothing is read and the result lists them.",
        "properties": {
            "kind": {"type": "string", "enum": ["activity_detail"]},
            "date": {"anyOf": [{"type": "string", "pattern": DATE_PATTERN}, {"type": "null"}], "description": "The activity's local date, or null for the most recent match."},
            "sport": sport("Its sport, or null for any."),
            "start_time": {"anyOf": [{"type": "string", "pattern": TIME_PATTERN}, {"type": "null"}], "description": "Its local start time, HH:MM, when several share a date; else null."},
        },
        "required": ["kind", "date", "sport", "start_time"],
        "additionalProperties": false,
    });
    serde_json::json!([{
        "type": "function",
        "function": {
            "name": READ_TRAINING_DATA,
            "description": READ_DESCRIPTION.trim(),
            "parameters": {
                "type": "object",
                "properties": {
                    "request": {
                        "description": "The kind of data to read, with its filters.",
                        "anyOf": [activities, list, detail],
                    },
                },
                "required": ["request"],
                "additionalProperties": false,
            },
        },
    }])
    .to_string()
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

fn pace_string(seconds: f64, per: &str) -> String {
    let total = seconds.round() as i64;
    format!("{}:{:02} {per}", total / 60, total % 60)
}

/// Days since 1970-01-01 for a civil date (proleptic Gregorian).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

/// How Unix times map to the athlete's calendar days. The app uses the Mac's time zone, so
/// "today" and every date follow the athlete's clock; tests and evaluations use UTC, so their
/// dates stay fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Calendar {
    Local,
    #[cfg(test)]
    Utc,
}

impl Calendar {
    /// The local clock time, as Unix milliseconds, at a Unix time.
    pub(super) fn wall_ms(self, unix_ms: i64) -> i64 {
        unix_ms + self.offset_ms(unix_ms)
    }

    /// The Unix time of a local clock time. In the hour that a clock change repeats or skips,
    /// it may be an hour off.
    fn unix_ms(self, wall_ms: i64) -> i64 {
        wall_ms - self.offset_ms(wall_ms - self.offset_ms(wall_ms))
    }

    fn offset_ms(self, unix_ms: i64) -> i64 {
        match self {
            #[cfg(test)]
            Self::Utc => 0,
            Self::Local => {
                use chrono::{Local, Offset, TimeZone};
                chrono::DateTime::from_timestamp_millis(unix_ms)
                    .map(|time| {
                        let offset = Local.offset_from_utc_datetime(&time.naive_utc()).fix();
                        i64::from(offset.local_minus_utc()) * 1000
                    })
                    .unwrap_or(0)
            }
        }
    }

    /// The calendar day of a Unix time, YYYY-MM-DD.
    pub(super) fn date(self, unix_ms: i64) -> String {
        date_string(self.wall_ms(unix_ms))
    }
}

/// The weekday of a YYYY-MM-DD date, so the model need not work it out.
pub(super) fn weekday(text: &str) -> Option<&'static str> {
    // 1970-01-01 was a Thursday.
    const NAMES: [&str; 7] = [
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
    ];
    let days = parse_date(text)?.div_euclid(DAY_MS);
    Some(NAMES[days.rem_euclid(7) as usize])
}

/// The start of a YYYY-MM-DD day, in milliseconds on the clock it is read in.
fn parse_date(text: &str) -> Option<i64> {
    let mut parts = text.trim().splitn(3, '-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || !(1970..=9999).contains(&year) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    (civil_from_days(days) == (year, month, day)).then_some(days * DAY_MS)
}

/// The UTC calendar day of a Unix millisecond time, as YYYY-MM-DD.
pub(super) fn date_string(unix_ms: i64) -> String {
    let (year, month, day) = civil_from_days(unix_ms.div_euclid(DAY_MS));
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_dates_follow_the_macs_clock() {
        use chrono::TimeZone;
        // Mid-January and mid-July are outside every clock change.
        for unix_ms in [1_768_478_400_000_i64, 1_784_116_800_000] {
            let wall = Calendar::Local.wall_ms(unix_ms);
            assert_eq!(
                Calendar::Local.unix_ms(wall),
                unix_ms,
                "the two directions agree"
            );
            let expected = chrono::Local
                .timestamp_millis_opt(unix_ms)
                .unwrap()
                .format("%Y-%m-%d")
                .to_string();
            assert_eq!(Calendar::Local.date(unix_ms), expected);
        }
        assert_eq!(Calendar::Utc.date(1_768_478_400_000), "2026-01-15");
    }

    #[test]
    fn dates_and_times_round_trip_and_reject_impossible_values() {
        let start = parse_date("2026-03-01").unwrap();
        assert_eq!(date_string(start), "2026-03-01");
        assert_eq!(date_string(start + DAY_MS - 1), "2026-03-01");
        assert_eq!(parse_date("2026-02-29"), None);
        assert_eq!(
            parse_date("2024-02-29").map(date_string).as_deref(),
            Some("2024-02-29")
        );
        assert_eq!(parse_date("26-3-1"), None);
        assert_eq!(parse_date("2026-13-01"), None);
        assert_eq!(parse_time("07:05"), Some(425));
        assert_eq!(weekday("2026-11-14"), Some("Saturday"));
        assert_eq!(weekday("2026-03-01"), Some("Sunday"));
        assert_eq!(weekday("2026-02-30"), None);
        assert_eq!(parse_time("24:00"), None);
        assert_eq!(pace_string(325.4, "per km"), "5:25 per km");
        assert_eq!(pace_change_text(-20.4, false), "0:20 per km faster");
        assert_eq!(pace_change_text(100.0, true), "0:10 per 100 m slower");
        assert_eq!(pace_change_text(0.3, false), "about the same pace");
    }

    #[test]
    fn the_one_read_is_closed_typed_and_fully_required() {
        let activities = r#"{"request":{"kind":"activities","days":28,"end_date":"2026-03-01","sport":null,"include":["distance","average_pace"],"by":"week","compare_with_previous":false}}"#;
        assert!(parse::<ReadArgs>(activities).is_ok());
        let list = r#"{"request":{"kind":"activity_list","days":28,"end_date":"2026-03-01","sport":null,"order":"longest","limit":1,"page":1}}"#;
        assert!(parse::<ReadArgs>(list).is_ok());
        assert!(parse::<ReadArgs>(
            r#"{"request":{"kind":"activity_detail","date":null,"sport":"running","start_time":null}}"#
        )
        .is_ok());
        for invalid in [
            r#"{"request":{"kind":"activities","end_date":"2026-03-01","sport":null,"include":[],"by":"total","compare_with_previous":false}}"#,
            r#"{"request":{"kind":"activities","start_date":"2026-02-02","days":28,"end_date":"2026-03-01","sport":null,"include":[],"by":"total","compare_with_previous":false}}"#,
            r#"{"request":{"kind":"activities","days":28,"end_date":"2026-03-01","sport":null,"include":[],"by":"total","compare_with_previous":false,"order":"longest"}}"#,
            r#"{"request":{"kind":"activities","days":28,"end_date":"2026-03-01","sport":null,"by":"total","compare_with_previous":false}}"#,
            r#"{"request":{"kind":"activities","days":28,"end_date":"2026-03-01","sport":null,"include":["power"],"by":"total","compare_with_previous":false}}"#,
            r#"{"request":{"kind":"activities","days":28,"end_date":"2026-03-01","sport":null,"include":[],"by":"month","compare_with_previous":false}}"#,
            r#"{"request":{"kind":"activity_detail","date":null,"sport":"curling","start_time":null}}"#,
            r#"{"request":{"kind":"activity_detail","date":null,"sport":null,"start_time":null,"id":"A1"}}"#,
            r#"{"request":{"kind":"routes"}}"#,
            r#"{"kind":"activities"}"#,
            r#"{"request":{"kind":"activity_list","days":28,"end_date":"2026-03-01","sport":null,"order":"highest","limit":20,"page":1}}"#,
            r#"{"request":{"kind":"activity_list","days":28,"end_date":"2026-03-01","sport":null,"limit":20,"page":1}}"#,
        ] {
            assert!(parse::<ReadArgs>(invalid).is_err(), "{invalid}");
        }

        // The schema offers exactly the values the request accepts.
        for name in Order::NAMES {
            assert!(
                serde_json::from_value::<Order>(name.into()).is_ok(),
                "{name}"
            );
        }
        for name in Include::NAMES {
            assert!(
                serde_json::from_value::<Include>(name.into()).is_ok(),
                "{name}"
            );
        }
        for name in By::NAMES {
            assert!(serde_json::from_value::<By>(name.into()).is_ok(), "{name}");
        }

        let tools: serde_json::Value = serde_json::from_str(&tools_json()).unwrap();
        let tools = tools.as_array().unwrap();
        assert_eq!(tools.len(), 1, "one tool");
        assert_eq!(tools[0]["function"]["name"], READ_TRAINING_DATA);
        let kinds = tools[0]["function"]["parameters"]["properties"]["request"]["anyOf"]
            .as_array()
            .unwrap();
        for kind in kinds {
            let properties = kind["properties"].as_object().unwrap();
            let names: Vec<&String> = properties.keys().collect();
            let required: Vec<&str> = kind["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap())
                .collect();
            assert_eq!(names, required, "every field is required, in schema order");
            for (name, schema) in properties.iter().filter(|(name, _)| *name != "kind") {
                assert!(
                    schema["description"]
                        .as_str()
                        .is_some_and(|text| !text.is_empty()),
                    "{name} needs a description"
                );
            }
        }
    }
}
