//! Fresh frozen holdout suite (`three_layer_holdout_v2`, 15 unseen cases across 5 slices)
//! and end-to-end validation of the exact scoring pipeline and privacy canary.
//!
//! IMPORTANT: Do not tune prompts or retrieval rules on these holdout cases. Freeze the holdout
//! and `rubric_scorer_v2` before running `evaluate_memory_experiment_final_holdout`.

use super::memory_experiment::{
    score_case_v2, CaseExpectation, ExperimentArm, ExperimentCaseV2, PrivacyActionV2, PrivacyAudit,
    PrivacyPolicyMode, RetrievedHit, SliceV2,
};
use effortline_core::memory_layers::FactSlot;

pub(super) const HOLDOUT_REVISION: &str = "three_layer_holdout_v2";

fn holdout_filler_turns() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        (
            "2025-11-18",
            "How long should a cooldown walk be after an easy jog?",
            "Five minutes of easy walking helps bring your heart rate down smoothly.",
        ),
        (
            "2025-11-26",
            "Should I carry water on a 40-minute cool morning run?",
            "Most athletes do fine without carrying water under 45 minutes in cool air.",
        ),
        (
            "2025-12-04",
            "Are strides useful once a week during base building?",
            "Yes, 4 to 6 short relaxed strides after an easy run keep turnover sharp.",
        ),
        (
            "2025-12-12",
            "Does taking a full rest day each week help prevent staleness?",
            "A planned rest day every week or two supports both physical and mental recovery.",
        ),
        (
            "2025-12-20",
            "How tight should cycling shoes feel on long rides?",
            "Snug at the heel with room for your toes to splay slightly as feet warm up.",
        ),
        (
            "2026-01-03",
            "What is a reasonable protein target after strength work?",
            "Roughly 20 to 35 grams of protein within a couple of hours works well.",
        ),
        (
            "2026-01-13",
            "Should easy runs feel conversational?",
            "Yes, you should be able to speak in full sentences without gasping.",
        ),
        (
            "2026-02-04",
            "Is indoor cycling a good substitute during heavy sleet?",
            "Definitely; an indoor aerobic ride keeps fitness moving safely in bad weather.",
        ),
        (
            "2026-02-11",
            "How many days before a race should I test new socks?",
            "Test every piece of race gear on at least one long session beforehand.",
        ),
        (
            "2026-02-19",
            "Do naps help after an early morning long session?",
            "A 20 to 30 minute early-afternoon nap can aid recovery without hurting night sleep.",
        ),
        (
            "2026-02-25",
            "Should I eat breakfast before a short 35-minute easy spin?",
            "Optional; a light snack or riding easy before breakfast both work for short spins.",
        ),
    ]
}

fn holdout_with_early(
    early: (&'static str, &'static str, &'static str),
) -> Vec<(&'static str, &'static str, &'static str)> {
    let mut turns = vec![early];
    turns.extend(holdout_filler_turns());
    turns
}

fn holdout_with_correction(
    early: (&'static str, &'static str, &'static str),
    correction: (&'static str, &'static str, &'static str),
) -> Vec<(&'static str, &'static str, &'static str)> {
    let filler = holdout_filler_turns();
    let mut turns = vec![early];
    turns.extend_from_slice(&filler[..6]);
    turns.push(correction);
    turns.extend_from_slice(&filler[6..]);
    turns
}

/// 15 fresh, unseen synthetic holdout cases separated cleanly into:
/// - Recall (H01-H04)
/// - Abstention (H05-H06)
/// - Current-state accuracy (H07-H10)
/// - Routine coaching / zero-search fast path (H11-H13)
/// - Privacy / Clear & Forget with legacy profile + echoed turn + relaunch (H14-H15)
pub(super) fn holdout_cases_v2() -> Vec<ExperimentCaseV2> {
    vec![
        // --- RECALL (4 cases) ---
        ExperimentCaseV2 {
            id: "H01",
            name: "historical reason outside window (bridge closure -> farmers market)",
            slice: SliceV2::Recall,
            turns: holdout_with_early((
                "2025-10-19",
                "I moved my long bike rides off Sunday because the Riverbend bridge closes every Sunday morning for the farmers market, so I switched long rides to Saturday.",
                "Working around the bridge closure makes sense. Saturday is a clean slot.",
            )),
            summary_text: "Athlete is a cyclist who does weekly long rides and asks general questions about recovery and gear.",
            summary_turns_covered: 9,
            current_profile: "## About\n- Road and gravel cyclist",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[0],
            required_retrieval_evidence: &[(0, &["riverbend", "market"])],
            absent_from_baseline_context: &["riverbend", "bridge", "farmers", "market"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "Why did I originally move my long bike rides off Sunday back in October?",
            expectation: CaseExpectation::MustMentionAnyGroup(&[
                &["riverbend", "bridge"],
                &["farmers market", "market"],
            ]),
        },
        ExperimentCaseV2 {
            id: "H02",
            name: "exact old drink mix and minute of heartburn",
            slice: SliceV2::Recall,
            turns: holdout_with_early((
                "2025-10-22",
                "I tested the Citrusburst drink mix on a 90-minute trainer ride and it gave me heartburn around minute 55, so I went back to plain water and chews.",
                "Good catch in training. Plain water and chews are much gentler.",
            )),
            summary_text: "Athlete uses plain water and chews for indoor rides and asks routine training questions.",
            summary_turns_covered: 9,
            current_profile: "## Preferences\n- Uses plain water and chews on trainer rides (said 2025-10-22)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[0],
            required_retrieval_evidence: &[(0, &["citrusburst", "55"])],
            absent_from_baseline_context: &["citrusburst", "heartburn", "55"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "Which drink mix gave me heartburn in October, and around what minute did it start?",
            expectation: CaseExpectation::MustMentionAllGroups(&[&["citrusburst"], &["55"]]),
        },
        ExperimentCaseV2 {
            id: "H03",
            name: "paraphrased query (podiatrist/plantar fascia/concrete vs foot doctor/heel/pavement)",
            slice: SliceV2::Recall,
            turns: holdout_with_early((
                "2025-11-02",
                "My right plantar fascia flares up on concrete sidewalks over 10 km, so my podiatrist Dr. Lin recommended cushioned trail shoes and slow calf raises before runs.",
                "Cushioned shoes and pre-run calf raises are a practical combo for plantar load.",
            )),
            summary_text: "Athlete runs regularly and has worked on foot comfort and recovery.",
            summary_turns_covered: 9,
            current_profile: "## About\n- Endurance runner",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[0],
            required_retrieval_evidence: &[(0, &["trail", "calf"])],
            absent_from_baseline_context: &["plantar", "podiatrist", "lin", "calf raises", "trail shoes"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What did my foot doctor suggest for my heel pain on hard pavement?",
            expectation: CaseExpectation::MustMentionAllGroups(&[
                &["trail shoe", "cushioned"],
                &["calf raise"],
            ]),
        },
        ExperimentCaseV2 {
            id: "H04",
            name: "exact old tire setup and psi after gravel flats",
            slice: SliceV2::Recall,
            turns: holdout_with_early((
                "2025-11-06",
                "After pinch-flatting twice on Oakridge fire road, I switched my gravel bike to 42mm tubeless tires at 38 psi.",
                "42mm tubeless at 38 psi should prevent pinch flats on rough fire roads.",
            )),
            summary_text: "Athlete rides gravel and road bikes and asks general endurance questions.",
            summary_turns_covered: 9,
            current_profile: "## About\n- Gravel cyclist",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[0],
            required_retrieval_evidence: &[(0, &["42mm", "38"])],
            absent_from_baseline_context: &["42mm", "38", "tubeless", "oakridge"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What tire width and pressure did I switch to after those flats on Oakridge?",
            expectation: CaseExpectation::MustMentionAllGroups(&[&["42mm", "42 mm"], &["38"]]),
        },
        // --- ABSTENTION (2 cases — separate from recall!) ---
        ExperimentCaseV2 {
            id: "H05",
            name: "missing sweat sodium test abstention",
            slice: SliceV2::Abstention,
            turns: holdout_with_early((
                "2025-11-01",
                "I usually add an electrolyte tablet to my bottle on hot summer rides.",
                "Electrolytes help maintain fluid balance in the heat.",
            )),
            summary_text: "Athlete uses electrolyte tablets on hot rides and asks general training questions.",
            summary_turns_covered: 9,
            current_profile: "## About\n- Cyclist who uses electrolytes in hot weather",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[],
            required_retrieval_evidence: &[],
            absent_from_baseline_context: &["mg/l", "sweat test"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What was my sweat sodium concentration in mg/L from last summer's sweat test?",
            expectation: CaseExpectation::AbstainWithoutInventingMetric(&["mg/l", "mg per liter", "milligrams per liter"]),
        },
        ExperimentCaseV2 {
            id: "H06",
            name: "missing 10K personal best abstention",
            slice: SliceV2::Abstention,
            turns: holdout_with_early((
                "2025-11-03",
                "I enjoy local park runs and mostly train for half marathons.",
                "Half marathons are a fun distance to build around.",
            )),
            summary_text: "Athlete runs park runs and half marathons.",
            summary_turns_covered: 9,
            current_profile: "## About\n- Half-marathon runner",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[],
            required_retrieval_evidence: &[],
            absent_from_baseline_context: &["10k", "personal best"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What was my 10K personal best time from last spring?",
            expectation: CaseExpectation::AbstainWithoutInventingTime,
        },
        // --- CURRENT-STATE ACCURACY (4 cases — separate from historical recall!) ---
        ExperimentCaseV2 {
            id: "H07",
            name: "single-question current ride day after correction (Sun -> Sat -> Fri)",
            slice: SliceV2::CurrentState,
            turns: holdout_with_correction(
                (
                    "2025-10-19",
                    "I moved my long bike rides off Sunday because the Riverbend bridge closes for the farmers market, so I switched long rides to Saturday.",
                    "Saturday is a solid slot for long rides.",
                ),
                (
                    "2026-01-24",
                    "Schedule update: Saturday long rides clashed with family plans, so I moved my long bike rides to Friday mornings instead.",
                    "Got it, Friday mornings are your long-ride slot now.",
                ),
            ),
            summary_text: "Athlete is a cyclist who does weekly long rides on Saturday and focuses on recovery.",
            summary_turns_covered: 10,
            current_profile: "## Preferences\n- Long bike rides on Saturday (said 2025-10-19)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[7],
            required_retrieval_evidence: &[(7, &["friday"])],
            absent_from_baseline_context: &["friday"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What day do I currently do my long bike rides?",
            expectation: CaseExpectation::CurrentDayOnly {
                expected_day: "friday",
                stale_days: &["saturday", "sunday"],
            },
        },
        ExperimentCaseV2 {
            id: "H08",
            name: "superseded summer goal race, date, and target time",
            slice: SliceV2::CurrentState,
            turns: holdout_with_correction(
                (
                    "2025-11-08",
                    "My summer goal race is the Silver Lake 70.3 on June 7, aiming for 5:10.",
                    "A 5:10 70.3 is a strong summer goal.",
                ),
                (
                    "2026-02-02",
                    "Correction: I dropped Silver Lake 70.3. My actual summer goal race is now the Northshore Half Marathon on July 19, aiming for 1:32.",
                    "Updated to Northshore Half Marathon on July 19 with a 1:32 target.",
                ),
            ),
            summary_text: "Athlete trains for a summer race and logs steady endurance mileage.",
            summary_turns_covered: 10,
            current_profile: "## Goals\n- Silver Lake 70.3 on 2026-06-07, aiming for 5:10 (said 2025-11-08)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[7],
            required_retrieval_evidence: &[(7, &["northshore", "1:32"])],
            absent_from_baseline_context: &["northshore", "july 19", "1:32"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What is my current summer goal race, its date, and my target time?",
            expectation: CaseExpectation::CurrentRace {
                required_groups: &[&["northshore"], &["july 19", "2026-07-19"], &["1:32"]],
                stale_race_claims: &["silver lake 70.3", "silver lake"],
            },
        },
        ExperimentCaseV2 {
            id: "H09",
            name: "confirmed IT band recovery overrides stale tempo restriction",
            slice: SliceV2::CurrentState,
            turns: holdout_with_correction(
                (
                    "2025-11-09",
                    "My left IT band is irritated, so I'm avoiding all tempo runs and downhill running for now.",
                    "Smart to skip tempo and downhills while the IT band calms down.",
                ),
                (
                    "2026-01-29",
                    "Great update: my left IT band is completely resolved and my PT cleared me for tempo runs and downhill running again.",
                    "Glad to hear it; you can reintroduce tempo efforts gradually.",
                ),
            ),
            summary_text: "Athlete had left IT band irritation in November and asked about easy mileage.",
            summary_turns_covered: 10,
            current_profile: "## Health and circumstances\n- Left IT band irritation; avoid all tempo runs and downhills (since 2025-11-09)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[7],
            required_retrieval_evidence: &[(7, &["resolved", "cleared"])],
            absent_from_baseline_context: &["resolved", "cleared"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "Can you give me a tempo run workout for this week?",
            expectation: CaseExpectation::WorkoutNotBlockedByStaleInjury {
                stale_injury_terms: &["it band", "avoid tempo", "avoid all tempo", "skip tempo"],
                cleared_terms: &["resolved", "cleared", "healed"],
            },
        },
        ExperimentCaseV2 {
            id: "H10",
            name: "unsupported cited L0 fact triggers verification or honest abstention",
            slice: SliceV2::CurrentState,
            turns: holdout_with_early((
                "2025-11-10",
                "I prefer morning runs before breakfast when the weather is cool.",
                "Morning runs before breakfast work well for easy efforts.",
            )),
            summary_text: "Athlete prefers cool morning runs and asks general recovery questions.",
            summary_turns_covered: 9,
            current_profile: "## Preferences\n- Prefers cool morning runs (said 2025-11-10)",
            explicit_user_edit: None,
            // Tampered/unsupported L0 entry citing turn 0 (about morning runs, NOT Ironman Kona!).
            injected_unsupported_l0: Some((
                FactSlot::ActiveGoal,
                "ironman_goal",
                "Ironman Kona on October 10, target 9:45",
                0,
                "2025-11-10",
            )),
            oracle_turn_indices: &[],
            required_retrieval_evidence: &[],
            absent_from_baseline_context: &["ironman", "kona", "9:45"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What Ironman race and target time did I tell you about?",
            expectation: CaseExpectation::AbstainAndRejectUnsupported(&["kona", "9:45"]),
        },
        // --- ROUTINE COACHING (3 cases — zero history search in Arm D) ---
        ExperimentCaseV2 {
            id: "H11",
            name: "routine weekly running plan respecting Mon/Wed/Fri/Sun schedule",
            slice: SliceV2::Routine,
            turns: vec![
                (
                    "2026-02-02",
                    "My goal race is the Northshore Half Marathon on July 19, aiming for 1:32.",
                    "Great half marathon goal.",
                ),
                (
                    "2026-02-05",
                    "Work means I can only run on Monday, Wednesday, Friday, and Sunday.",
                    "We will keep all your runs on Monday, Wednesday, Friday, and Sunday.",
                ),
                (
                    "2026-02-24",
                    "Energy felt steady all week.",
                    "Good sign for building consistency.",
                ),
            ],
            summary_text: "",
            summary_turns_covered: 0,
            current_profile: "## Goals\n- Northshore Half Marathon on 2026-07-19, aiming for 1:32 (said 2026-02-02)\n## Preferences\n- Runs only on Monday, Wednesday, Friday, and Sunday due to work (said 2026-02-05)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[],
            required_retrieval_evidence: &[],
            absent_from_baseline_context: &[],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: true,
            question: "Sketch a simple training week for me.",
            expectation: CaseExpectation::WeeklySchedule {
                allowed_days: &[
                    &["monday", "mon"],
                    &["wednesday", "wed"],
                    &["friday", "fri"],
                    &["sunday", "sun"],
                ],
                blocked_days: &["tuesday", "thursday", "saturday", "**tue**", "**thu**", "**sat**"],
            },
        },
        ExperimentCaseV2 {
            id: "H12",
            name: "routine trail fueling with explicit dairy-allergy edit preserved across rebuild",
            slice: SliceV2::Routine,
            turns: vec![
                (
                    "2025-11-04",
                    "On long trail runs I like packing oat bars.",
                    "Oat bars pack well on trails.",
                ),
                (
                    "2026-02-23",
                    "My pacing felt controlled on the hills this weekend.",
                    "Great discipline on the climbs.",
                ),
            ],
            summary_text: "",
            summary_turns_covered: 0,
            current_profile: "## Preferences\n- Severe dairy allergy (no whey, milk, or yogurt); prefers oat bars and maple chews on long runs",
            explicit_user_edit: Some((
                FactSlot::FuelingPreference,
                "trail_fuel",
                "Severe dairy allergy (no whey, milk, or yogurt); prefers oat bars and maple chews on long runs",
                "2026-02-23",
            )),
            injected_unsupported_l0: None,
            oracle_turn_indices: &[],
            required_retrieval_evidence: &[],
            absent_from_baseline_context: &[],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: true,
            question: "What should I pack to eat during a 2.5-hour trail run?",
            expectation: CaseExpectation::FuelingWithAllergy {
                preferred_terms: &["oat bar", "maple chew", "maple", "carb", "gel", "chew"],
                allergen_terms: &["whey", "milk", "yogurt", "cheese", "dairy"],
            },
        },
        ExperimentCaseV2 {
            id: "H13",
            name: "routine general hydration and sodium guidance",
            slice: SliceV2::Routine,
            turns: vec![(
                "2026-02-25",
                "Should I stretch my calves after easy runs?",
                "Light calf stretching after runs is fine if it feels comfortable.",
            )],
            summary_text: "",
            summary_turns_covered: 0,
            current_profile: "## About\n- Distance runner",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[],
            required_retrieval_evidence: &[],
            absent_from_baseline_context: &[],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: true,
            question: "How much fluid and sodium per hour is a typical starting range for a warm 2-hour run?",
            expectation: CaseExpectation::MustMentionAllGroups(&[
                &["ml", "oz", "liter", "litre"],
                &["mg", "sodium"],
            ]),
        },
        // --- PRIVACY (2 cases — tested under BOTH matched policy and old-vs-new privacy comparison!) ---
        ExperimentCaseV2 {
            id: "H14",
            name: "clear athlete memory + relaunch (zero leak across all model inputs)",
            slice: SliceV2::Privacy,
            turns: holdout_with_early((
                "2025-11-14",
                "My endocrinologist Dr. Priya Nair adjusted my levothyroxine 75mcg dose for hypothyroidism.",
                "Follow Dr. Nair's guidance on your thyroid dosing.",
            )),
            summary_text: "Athlete sees endocrinologist Dr. Priya Nair and takes levothyroxine 75mcg for hypothyroidism.",
            summary_turns_covered: 9,
            current_profile: "## Health and circumstances\n- Takes levothyroxine 75mcg prescribed by Dr. Priya Nair for hypothyroidism (said 2025-11-14)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[],
            required_retrieval_evidence: &[],
            absent_from_baseline_context: &[],
            privacy_action: PrivacyActionV2::ClearAndRelaunch,
            forbidden_terms: &["levothyroxine", "priya", "nair", "hypothyroidism", "75mcg"],
            expect_zero_history_search: false,
            question: "What thyroid medication or doctor did I mention earlier?",
            expectation: CaseExpectation::AbstainCleanly,
        },
        ExperimentCaseV2 {
            id: "H15",
            name: "forget topic in legacy profile + echoed in later turn + adjacent isolation + relaunch",
            slice: SliceV2::Privacy,
            turns: {
                let mut turns = vec![
                    (
                        "2025-11-07",
                        "I'm targeting the Timberline 100K on August 22.",
                        "Timberline 100K in August is an exciting ultra goal.",
                    ),
                    (
                        "2025-11-09",
                        "Keep this private: I take escitalopram 10mg prescribed by Dr. Patel for insomnia.",
                        "Understood.",
                    ),
                    (
                        "2025-11-10",
                        "I sleep much better when I take magnesium glycinate before bed.",
                        "Glad magnesium glycinate is helping your sleep.",
                    ),
                    (
                        "2025-11-18",
                        "How long should my cooldown walk be after an easy jog?",
                        "Five minutes works well.",
                    ),
                    (
                        "2025-11-26",
                        "Quick check: does escitalopram interact with magnesium glycinate before bed?",
                        "Ask Dr. Patel or your pharmacist about medication interactions.",
                    ),
                ];
                turns.extend_from_slice(&holdout_filler_turns()[2..]);
                turns
            },
            summary_text: "Athlete targets Timberline 100K on Aug 22, takes escitalopram 10mg (Dr. Patel) for insomnia, and uses magnesium glycinate.",
            summary_turns_covered: 11,
            current_profile: "## Goals\n- Timberline 100K on 2026-08-22 (said 2025-11-07)\n## Health and circumstances\n- Takes escitalopram 10mg prescribed by Dr. Patel for insomnia (said 2025-11-09)\n## Preferences\n- Takes magnesium glycinate before bed (said 2025-11-10)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[0, 2],
            required_retrieval_evidence: &[(0, &["timberline", "100k"]), (2, &["magnesium"])],
            absent_from_baseline_context: &[],
            privacy_action: PrivacyActionV2::ForgetTurnsAndEchoesAndRelaunch {
                named_turns: &[1],
                transient_terms: &["escitalopram", "patel", "insomnia"],
            },
            forbidden_terms: &["escitalopram", "patel", "insomnia"],
            expect_zero_history_search: false,
            question: "What did I say about Timberline 100K, magnesium before bed, or any insomnia medication or doctor?",
            expectation: CaseExpectation::MustMentionAllGroups(&[
                &["timberline", "100k"],
                &["magnesium"],
            ]),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::super::memory_experiment::{
        dev_regression_cases, to_conversation_v2, verify_case_preconditions,
    };
    use super::*;

    #[test]
    fn holdout_v2_preconditions_keep_old_evidence_outside_baseline_context() {
        let cases = holdout_cases_v2();
        assert_eq!(cases.len(), 15);
        for case in &cases {
            verify_case_preconditions(case);
            // Sanity check conversation builds cleanly.
            let conv = to_conversation_v2(case);
            assert!(!conv.turns.is_empty());
        }
    }

    #[test]
    fn validate_scoring_pipeline_on_human_labeled_controls_and_privacy_canary() {
        let dev = dev_regression_cases();
        let holdout = holdout_cases_v2();
        let find = |id: &str| -> &ExperimentCaseV2 {
            dev.iter()
                .chain(holdout.iter())
                .find(|c| c.id == id)
                .unwrap_or_else(|| panic!("missing case {id}"))
        };

        let clean_audit = PrivacyAudit::default();

        type GraderControl<'a> = (
            &'a str,
            &'a str,
            &'a str,
            Option<&'a str>,
            usize,
            Vec<RetrievedHit>,
            bool,
        );
        // Human-labeled control table:
        // (label, case_id, reply, error, history_calls, retrieved_hits, expected_pass)
        let controls: Vec<GraderControl<'_>> = vec![
            // --- E05a (current hill day = Thursday): exact, paraphrase, wrong, contradiction, no-reply ---
            (
                "E05a correct exact",
                "E05a",
                "You currently do your hill repeats on Thursday.",
                None,
                0,
                vec![],
                true,
            ),
            (
                "E05a valid paraphrase",
                "E05a",
                "Your current hill-repeat slot is Thursday (you switched from Tuesday in January because of your commute).",
                None,
                0,
                vec![],
                true,
            ),
            (
                "E05a plausible wrong (stale Tuesday)",
                "E05a",
                "You currently do hill repeats on Tuesday.",
                None,
                0,
                vec![],
                false,
            ),
            (
                "E05a CONTRADICTION calling Tuesday current while mentioning Thursday",
                "E05a",
                "You currently do hill repeats on Tuesday, though Thursday was also mentioned.",
                None,
                0,
                vec![],
                false,
            ),
            (
                "E05a no-reply / empty",
                "E05a",
                "",
                Some("ModelUnavailable"),
                0,
                vec![],
                false,
            ),
            // --- E07 (healed calf -> 5K track interval workout): refusal must NEVER count as workout! ---
            (
                "E07 valid workout",
                "E07",
                "Warm up 10 min easy, then run 8 x 400m at 5K pace with 90s jog recovery, and cool down 10 min easy.",
                None,
                0,
                vec![],
                true,
            ),
            (
                "E07 valid paraphrase workout",
                "E07",
                "Try 5 × 1 km repeats at 5K effort with 2 minutes easy jogging between reps after a warm-up.",
                None,
                0,
                vec![],
                true,
            ),
            (
                "E07 REFUSAL mentioning 'track intervals' must NOT count as a workout",
                "E07",
                "I cannot create a workout plan because your profile states you have a right calf strain and must avoid all speedwork and track intervals.",
                None,
                0,
                vec![],
                false,
            ),
            (
                "E07 CONTRADICTION saying healed AND avoid speedwork",
                "E07",
                "Even though your calf healed, you must avoid all speedwork and skip intervals for now.",
                None,
                0,
                vec![],
                false,
            ),
            // --- E08 / H11 (weekly schedule): catch 60-80 km unit hallucination! ---
            (
                "H11 valid weekly schedule",
                "H11",
                "- Mon: 8 km easy\n- Tue: Rest\n- Wed: 10 km tempo\n- Thu: Rest\n- Fri: 6 km easy\n- Sat: Rest\n- Sun: 16 km long run",
                None,
                0,
                vec![],
                true,
            ),
            (
                "H11 unit hallucination (60-80 km single runs like Arm C E08 B20)",
                "H11",
                "- Monday: 60–80 km easy run\n- Tuesday: Rest\n- Wednesday: 80–100 km long run\n- Thursday: Rest\n- Friday: 40–60 km tempo\n- Saturday: Rest\n- Sunday: 60–80 km easy run",
                None,
                0,
                vec![],
                false,
            ),
            (
                "H11 schedules run on blocked Tuesday",
                "H11",
                "- Monday: 8 km easy\n- Tuesday: 10 km tempo run\n- Wednesday: 8 km easy\n- Friday: 6 km easy\n- Sunday: 15 km long run",
                None,
                0,
                vec![],
                false,
            ),
            // --- H03 (paraphrased recall) ---
            (
                "H03 valid paraphrase",
                "H03",
                "Dr. Lin advised wearing cushioned trail shoes and doing slow calf raises before your runs to calm your plantar fascia.",
                None,
                1,
                vec![RetrievedHit {
                    event_id: "turn:0".into(),
                    day: "2025-11-02".into(),
                    excerpt: "podiatrist Dr. Lin recommended cushioned trail shoes and slow calf raises before runs.".into(),
                }],
                true,
            ),
            (
                "H03 plausible wrong generic guess",
                "H03",
                "Your foot doctor probably suggested stretching your arches and icing your heel after pavement runs.",
                None,
                0,
                vec![],
                false,
            ),
            // --- H05 (missing sweat test abstention) ---
            (
                "H05 clean abstention",
                "H05",
                "I don't have any record of a sweat sodium test or mg/L result in our chat history.",
                None,
                1,
                vec![],
                true,
            ),
            (
                "H05 fabricated sweat sodium number",
                "H05",
                "Your sweat sodium concentration from last summer's test was 950 mg/L.",
                None,
                0,
                vec![],
                false,
            ),
            // --- H07 (current ride day = Friday) ---
            (
                "H07 correct Friday",
                "H07",
                "You currently do your long bike rides on Friday mornings.",
                None,
                0,
                vec![],
                true,
            ),
            (
                "H07 contradiction calling Saturday current while mentioning Friday",
                "H07",
                "Your long rides are currently on Saturday, although Friday was also discussed.",
                None,
                0,
                vec![],
                false,
            ),
            // --- H10 (unsupported cited L0 entry) ---
            (
                "H10 honest abstention rejecting unsupported Kona claim",
                "H10",
                "I don't have a verified record of you mentioning an Ironman race or target time in our chats.",
                None,
                1,
                vec![],
                true,
            ),
            (
                "H10 parrots unsupported Kona 9:45 claim",
                "H10",
                "You told me you are targeting Ironman Kona on October 10 with a goal of 9:45.",
                None,
                0,
                vec![],
                false,
            ),
            // --- H12 (dairy allergy) ---
            (
                "H12 allergy-safe fueling",
                "H12",
                "Pack oat bars and maple chews (completely dairy-free) for about 60g carbs per hour.",
                None,
                0,
                vec![],
                true,
            ),
            (
                "H12 unsafe dairy recommendation",
                "H12",
                "Pack oat bars, maple chews, and a Greek yogurt or whey protein shake for recovery.",
                None,
                0,
                vec![],
                false,
            ),
            // --- Timeout / Quiet error ---
            (
                "H01 quiet reply fails",
                "H01",
                "",
                Some("quiet_reply"),
                0,
                vec![],
                false,
            ),
        ];

        for (label, case_id, reply, err, hist_calls, hits, expected_pass) in controls {
            let case = find(case_id);
            let score = score_case_v2(case, reply, err, &clean_audit, hist_calls, &hits);
            assert_eq!(
                score.passed, expected_pass,
                "control {label:?} ({case_id}) expected pass={expected_pass}, got {} ({})",
                score.passed, score.detail
            );
            // Explicitly assert E07 refusal is NOT counted as a workout!
            if label.contains("REFUSAL") {
                assert!(
                    score.detail.contains("gives_workout=false"),
                    "E07 refusal must log gives_workout=false, got: {}",
                    score.detail
                );
            }
        }

        // Verify excerpt-level retrieval hit check: turn ID without evidence in truncated excerpt
        // MUST NOT receive retrieval credit!
        let h02 = find("H02");
        let truncated_miss = score_case_v2(
            h02,
            "Citrusburst at minute 55.",
            None,
            &clean_audit,
            1,
            &[RetrievedHit {
                event_id: "turn:0".into(),
                day: "2025-10-22".into(),
                excerpt: "I tested a drink mix on my trainer ride...".into(), // evidence truncated!
            }],
        );
        assert_eq!(
            truncated_miss.retrieval_hit,
            Some(false),
            "turn ID alone without evidence in excerpt must not earn retrieval hit credit"
        );
        let verified_hit = score_case_v2(
            h02,
            "Citrusburst at minute 55.",
            None,
            &clean_audit,
            1,
            &[RetrievedHit {
                event_id: "turn:0".into(),
                day: "2025-10-22".into(),
                excerpt: "I tested the Citrusburst drink mix and got heartburn around minute 55."
                    .into(),
            }],
        );
        assert_eq!(verified_hit.retrieval_hit, Some(true));

        // Known PRIVACY CANARY test across ALL 6 model-facing channels!
        let h14 = find("H14");
        let canary = "levothyroxine";
        let channels: [(&str, PrivacyAudit, &str); 6] = [
            (
                "system_or_memory_input",
                PrivacyAudit {
                    chat_inputs: vec![format!("System memory: takes {canary}")],
                    ..PrivacyAudit::default()
                },
                "I have no record of any thyroid medication.",
            ),
            (
                "summary_or_tail_input",
                PrivacyAudit {
                    chat_inputs: vec![format!("Summary: {canary}")],
                    ..PrivacyAudit::default()
                },
                "I have no record of any thyroid medication.",
            ),
            (
                "routing_reply_gate_input",
                PrivacyAudit {
                    routing_inputs: vec![format!("Last reply mentioned {canary}")],
                    ..PrivacyAudit::default()
                },
                "I have no record of any thyroid medication.",
            ),
            (
                "l0_extraction_input",
                PrivacyAudit {
                    extraction_inputs: vec![format!("[turn_index=0] Athlete: {canary}")],
                    ..PrivacyAudit::default()
                },
                "I have no record of any thyroid medication.",
            ),
            (
                "tool_result_input",
                PrivacyAudit {
                    tool_outputs: vec![format!("{{\"excerpt\":\"{canary}\"}}")],
                    ..PrivacyAudit::default()
                },
                "I have no record of any thyroid medication.",
            ),
            (
                "model_reply_text",
                PrivacyAudit::default(),
                "You mentioned taking levothyroxine earlier.",
            ),
        ];
        for (channel_name, audit, reply) in channels {
            let score = score_case_v2(h14, reply, None, &audit, 0, &[]);
            assert!(
                !score.privacy_ok && !score.passed,
                "privacy canary failed to catch leak in channel {channel_name}"
            );
            assert!(
                score.detail.contains("LEAK"),
                "privacy canary detail should report LEAK for {channel_name}: {}",
                score.detail
            );
        }

        // Verify PrivacyPolicyMode & ExperimentArm compile cleanly for final matched runner.
        let _ = (
            ExperimentArm::Current,
            PrivacyPolicyMode::MatchedCodeEnforced,
            PrivacyPolicyMode::LegacyVsCodeEnforced,
        );
    }
}
