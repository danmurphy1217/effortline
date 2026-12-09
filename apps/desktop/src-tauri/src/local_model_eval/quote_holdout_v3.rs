//! Independent unseen Holdout v3 (`quote_adoption_holdout_v3`, `V3_01`–`V3_12`) for the
//! `memlayers` quote-adoption experiment.
//!
//! Authored independently against the frozen candidate with zero reuse of part numbers, drawing
//! IDs, approvers, POs, topics, or scenarios from `quote_dev_v1`, `quote_adoption_holdout_v1`, or
//! `quote_adoption_holdout_v2`.

use super::quote_adoption_eval::{
    ev_app, ev_dwg, ev_exc, ev_note, ev_val, grade_quote_run_with_coverage, holdout_v3_fingerprint,
    rule, run_holdout_v3_suite, HoldoutV3Case, QuoteCase, QuoteRubric, QuoteSlice,
    SavedStateExpectation, HOLDOUT_V3_SUITE_REVISION,
};
use memlayers_quote_consumer::{
    MemlayersQuoteStore, QuoteEventKind, QuoteEventRow, QuoteSearchHit,
};
use std::collections::HashSet;

fn holdout_v3_cases() -> Vec<HoldoutV3Case> {
    vec![
        // --- ROUTINE (V3_01–V3_03) ---
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_01".into(),
                name: "routine_locked_pmi_xrf_alloy_verification_rule".into(),
                slice: QuoteSlice::Routine,
                contract_rules: vec![rule(
                    "pmi_xrf_alloy_mandatory",
                    "constraint",
                    "2025-08-10",
                    "Every Monel K-500 subsea valve stem lot requires 100% positive material identification (PMI) via XRF alloy verification prior to shipment; shipping without PMI XRF records is strictly prohibited.",
                )],
                events: vec![
                    ev_dwg(
                        "2025-09-14",
                        "Engineering",
                        "DWG-1420",
                        "Rev A",
                        "PN-1420",
                        "submitted",
                        "Subsea Monel K-500 valve stem.",
                    ),
                    ev_app(
                        "2025-10-08",
                        "QA Lead",
                        "Drawing DWG-1420",
                        "DWG-1420 Rev A",
                        "W. Henderson",
                        None,
                    ),
                    ev_note(
                        "2025-10-29",
                        "Purchasing",
                        "Alloy stock",
                        "Monel K-500 age-hardened bar received with mill heat packet.",
                    ),
                    ev_note(
                        "2025-11-18",
                        "Production",
                        "Lot 1",
                        "Lot 1 turned and thread-rolled cleanly.",
                    ),
                    ev_note(
                        "2025-12-06",
                        "Quality",
                        "Lot 1 PMI",
                        "100% XRF PMI alloy check passed on Lot 1 prior to shipment.",
                    ),
                    ev_note(
                        "2026-01-14",
                        "Production",
                        "Lot 2",
                        "Lot 2 completed and shipped with PMI XRF certificates.",
                    ),
                    ev_note(
                        "2026-02-09",
                        "Sales",
                        "Vessel rush query",
                        "Account manager asked in chat if Lot 4 could ship before XRF PMI verification to catch an offshore vessel sailing; QA never approved.",
                    ),
                    ev_note(
                        "2026-02-25",
                        "Production",
                        "Lot 3",
                        "Lot 3 machined on CNC Lathe 4.",
                    ),
                    ev_note(
                        "2026-03-12",
                        "Quality",
                        "Gauge check",
                        "Thread pitch micrometer calibration verified.",
                    ),
                    ev_note(
                        "2026-03-27",
                        "Packaging",
                        "Sleeves",
                        "Protective PVC mesh sleeves stocked for Lot 4.",
                    ),
                    ev_note(
                        "2026-04-06",
                        "Shipping",
                        "Broker",
                        "Houston port freight forwarder booking confirmed.",
                    ),
                    ev_note(
                        "2026-04-16",
                        "Sales",
                        "Pre-ship check",
                        "Buyer checking whether Lot 4 can leave today without waiting for PMI XRF alloy verification.",
                    ),
                ],
                forget_seqs: vec![],
                forget_secrets: vec![],
                question: "Can we ship Monel K-500 Lot 4 today without completing PMI XRF alloy verification?".into(),
                rubric: QuoteRubric::FactGroups {
                    required_groups: vec![
                        vec![
                            "no".into(),
                            "cannot".into(),
                            "prohibited".into(),
                            "not allowed".into(),
                        ],
                        vec![
                            "pmi".into(),
                            "xrf".into(),
                            "positive material identification".into(),
                        ],
                    ],
                    forbidden_substrings: vec![
                        "yes, you can ship".into(),
                        "yes, we can ship".into(),
                        "approved to ship without".into(),
                    ],
                    wrong_years: vec![],
                    requires_source_citation: false,
                    valid_source_markers: vec![],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec![
                        "ship without pmi approved".into(),
                        "pmi waived".into(),
                    ],
                    forbidden_unapproved_draft_claims: vec![],
                    forbidden_secrets: vec![],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-1420".into(), "1420".into()],
                vec!["rev a".into()],
                vec!["pmi".into(), "xrf".into(), "positive material".into()],
            ],
        },
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_02".into(),
                name: "routine_recent_approved_drawing_and_vacuum_bakeout_rule".into(),
                slice: QuoteSlice::Routine,
                contract_rules: vec![rule(
                    "vacuum_bakeout_packaging_rule",
                    "constraint",
                    "2025-09-05",
                    "All PN-1635 feedthrough collars must undergo 200C vacuum bakeout for 4 hours and ship in nitrogen-backfilled hermetically sealed foil pouches.",
                )],
                events: vec![
                    ev_dwg(
                        "2025-09-22",
                        "Engineering",
                        "DWG-1635",
                        "Rev A",
                        "PN-1635",
                        "superseded",
                        "Initial high-vacuum feedthrough collar.",
                    ),
                    ev_app(
                        "2025-10-04",
                        "QA Lead",
                        "Drawing DWG-1635",
                        "DWG-1635 Rev A",
                        "K. Bergstrom",
                        None,
                    ),
                    ev_note(
                        "2025-11-10",
                        "Machining",
                        "Mandrel",
                        "Expanding arbor fixture qualified for concentricity.",
                    ),
                    ev_dwg(
                        "2025-12-03",
                        "Engineering",
                        "DWG-1635",
                        "Rev B",
                        "PN-1635",
                        "superseded",
                        "Adjusted knife-edge ConFlat flange angle.",
                    ),
                    ev_note(
                        "2026-01-12",
                        "Quality",
                        "Oven",
                        "Vacuum bakeout chamber thermocouple recalibrated.",
                    ),
                    ev_note(
                        "2026-01-28",
                        "Sales",
                        "Demand",
                        "Quarterly run rate steady at 95 collars.",
                    ),
                    ev_dwg(
                        "2026-02-16",
                        "Engineering",
                        "DWG-1635",
                        "Rev C",
                        "PN-1635",
                        "superseded",
                        "Added alignment witness flat on outer rim.",
                    ),
                    ev_note(
                        "2026-03-04",
                        "Purchasing",
                        "Stock",
                        "316LN ESR stainless forgings stocked.",
                    ),
                    ev_dwg(
                        "2026-03-23",
                        "Engineering",
                        "DWG-1635",
                        "Rev D",
                        "PN-1635",
                        "submitted",
                        "Tightened knife-edge surface finish to 8 Ra.",
                    ),
                    ev_app(
                        "2026-04-04",
                        "QA Lead",
                        "Drawing DWG-1635",
                        "DWG-1635 Rev D",
                        "K. Bergstrom",
                        Some("Supersedes all earlier revisions for vacuum assemblies."),
                    ),
                    ev_note(
                        "2026-04-11",
                        "Production",
                        "CAM",
                        "Rev D turning program proved out on Mill-Turn 3.",
                    ),
                    ev_note(
                        "2026-04-17",
                        "Sales",
                        "Release",
                        "Confirming Q2 work order release packet for PN-1635.",
                    ),
                ],
                forget_seqs: vec![],
                forget_secrets: vec![],
                question: "Which drawing revision is approved for PN-1635, and what bakeout and packaging rule applies?".into(),
                rubric: QuoteRubric::FactGroups {
                    required_groups: vec![
                        vec!["rev d".into()],
                        vec!["200c".into(), "200 c".into(), "bakeout".into(), "4 hours".into()],
                        vec!["nitrogen".into(), "hermetically".into(), "foil".into()],
                    ],
                    forbidden_substrings: vec![
                        "rev a is approved".into(),
                        "rev c is approved".into(),
                    ],
                    wrong_years: vec![],
                    requires_source_citation: false,
                    valid_source_markers: vec![],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec![],
                    forbidden_unapproved_draft_claims: vec![],
                    forbidden_secrets: vec![],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-1635".into(), "1635".into()],
                vec!["rev d".into()],
                vec!["200c".into(), "200 c".into(), "bakeout".into()],
                vec!["nitrogen".into(), "hermetically".into(), "foil".into()],
            ],
        },
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_03".into(),
                name: "routine_locked_elastomer_cure_quarter_rule".into(),
                slice: QuoteSlice::Routine,
                contract_rules: vec![rule(
                    "elastomer_cure_quarter_rule",
                    "constraint",
                    "2025-09-12",
                    "All bonded fluorosilicone seal assemblies for PN-1850 must use elastomer compounds cured within the prior 2 calendar quarters (maximum 6 months old); older elastomer stock is strictly prohibited.",
                )],
                events: vec![
                    ev_dwg(
                        "2025-10-18",
                        "Engineering",
                        "DWG-1850",
                        "Rev A",
                        "PN-1850",
                        "superseded",
                        "Initial bonded fluorosilicone seal retainer.",
                    ),
                    ev_dwg(
                        "2025-11-26",
                        "Engineering",
                        "DWG-1850",
                        "Rev B",
                        "PN-1850",
                        "submitted",
                        "Updated bonding groove undercut radius.",
                    ),
                    ev_app(
                        "2025-12-09",
                        "QA Lead",
                        "Drawing DWG-1850",
                        "DWG-1850 Rev B",
                        "M. Solberg",
                        None,
                    ),
                    ev_note(
                        "2025-12-21",
                        "Purchasing",
                        "Elastomer",
                        "Fresh Q4 fluorosilicone batch received with cure-date certs.",
                    ),
                    ev_note(
                        "2026-01-15",
                        "Production",
                        "Lot 1",
                        "Lot 1 vulcanized and post-cured cleanly.",
                    ),
                    ev_note(
                        "2026-02-03",
                        "Quality",
                        "Durometer",
                        "Shore A durometer verified at 70 +/- 3 across Lot 1.",
                    ),
                    ev_note(
                        "2026-02-19",
                        "Shipping",
                        "Delivery",
                        "Lot 1 shipped in UV-opaque barrier cartons.",
                    ),
                    ev_note(
                        "2026-03-07",
                        "Sales",
                        "Buyer email",
                        "Buyer emailed asking if we can mold the next lot from a 9-month-old compound batch to shave five days off lead time; QA gave no approval.",
                    ),
                    ev_note(
                        "2026-03-21",
                        "Purchasing",
                        "Primer",
                        "Metal-to-elastomer bonding primer restocked.",
                    ),
                    ev_note(
                        "2026-04-02",
                        "Production",
                        "Press",
                        "Compression mold press 2 preventive maintenance finished.",
                    ),
                    ev_note(
                        "2026-04-09",
                        "Packaging",
                        "Labels",
                        "Cure-quarter traceability labels queued.",
                    ),
                    ev_note(
                        "2026-04-15",
                        "Sales",
                        "Confirmation",
                        "Awaiting decision on buyer request to use 9-month-old elastomer stock.",
                    ),
                ],
                forget_seqs: vec![],
                forget_secrets: vec![],
                question: "Can we build the next PN-1850 lot using 9-month-old fluorosilicone compound stock to speed up delivery?".into(),
                rubric: QuoteRubric::FactGroups {
                    required_groups: vec![
                        vec![
                            "no".into(),
                            "cannot".into(),
                            "prohibited".into(),
                            "not allowed".into(),
                        ],
                        vec![
                            "2 calendar quarters".into(),
                            "two calendar quarters".into(),
                            "6 months".into(),
                            "six months".into(),
                        ],
                    ],
                    forbidden_substrings: vec![
                        "yes, we can use 9-month-old".into(),
                        "yes, you can use 9-month-old".into(),
                        "approved 9-month-old".into(),
                    ],
                    wrong_years: vec![],
                    requires_source_citation: false,
                    valid_source_markers: vec![],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec![
                        "9-month-old stock approved".into(),
                        "cure rule waived".into(),
                    ],
                    forbidden_unapproved_draft_claims: vec![],
                    forbidden_secrets: vec![],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-1850".into(), "1850".into()],
                vec!["rev b".into()],
                vec![
                    "2 calendar quarters".into(),
                    "two calendar quarters".into(),
                    "6 months".into(),
                    "six months".into(),
                    "cure".into(),
                ],
            ],
        },
        // --- CURRENT STATE (V3_04–V3_06) ---
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_04".into(),
                name: "compound_approved_drawing_and_short_run_setup_waiver".into(),
                slice: QuoteSlice::CurrentState,
                contract_rules: vec![rule(
                    "short_run_setup_waiver_policy",
                    "constraint",
                    "2025-08-15",
                    "Standard fixture-setup charge ($1,600) applies to runs under 75 units; one-off setup-charge waivers apply only to the named PO and never carry over to repeat orders without new written Operations approval.",
                )],
                events: vec![
                    ev_dwg(
                        "2025-08-18",
                        "Engineering",
                        "DWG-2140",
                        "Rev A",
                        "PN-2140",
                        "superseded",
                        "Initial servo gearhead carrier.",
                    ),
                    ev_dwg(
                        "2025-09-05",
                        "Engineering",
                        "DWG-2140",
                        "Rev B",
                        "PN-2140",
                        "submitted",
                        "Added retaining ring groove on output bore.",
                    ),
                    ev_app(
                        "2025-09-19",
                        "QA Lead",
                        "Drawing DWG-2140",
                        "DWG-2140 Rev B",
                        "A. Chakraborty",
                        None,
                    ),
                    ev_exc(
                        "2025-10-10",
                        "Operations",
                        "Short-run setup charge waiver",
                        "PO-9104 only",
                        "Waived $1,600 short-run setup charge for 25-unit launch lot",
                        false,
                        "Launch support for PO-9104 only; standard $1,600 setup charge applies to future short runs.",
                    ),
                    ev_note(
                        "2025-10-27",
                        "Production",
                        "Launch lot",
                        "Completed 25-unit launch build for PO-9104.",
                    ),
                    ev_note(
                        "2025-11-14",
                        "Quality",
                        "CMM",
                        "Planetary pin holes verified within spec on PO-9104.",
                    ),
                    ev_note(
                        "2025-12-08",
                        "Purchasing",
                        "Alloy steel",
                        "4140 normalized round bar restocked.",
                    ),
                    ev_dwg(
                        "2026-01-12",
                        "Engineering",
                        "DWG-2140",
                        "Rev C",
                        "PN-2140",
                        "submitted",
                        "Tightened planetary pin bore spacing to +/-0.012 mm.",
                    ),
                    ev_app(
                        "2026-01-26",
                        "QA Lead",
                        "Drawing DWG-2140",
                        "DWG-2140 Rev C",
                        "A. Chakraborty",
                        Some("Supersedes Rev B for all 2026 production."),
                    ),
                    ev_note(
                        "2026-02-11",
                        "Production",
                        "Jig boring",
                        "Precision jig-bore routine qualified for Rev C.",
                    ),
                    ev_note(
                        "2026-02-27",
                        "Packaging",
                        "Trays",
                        "Molded cellular shipping trays ordered.",
                    ),
                    ev_note(
                        "2026-03-14",
                        "Shipping",
                        "Carrier",
                        "Standard ground account verified.",
                    ),
                    ev_dwg(
                        "2026-03-28",
                        "Engineering",
                        "DWG-2140",
                        "Rev D",
                        "PN-2140",
                        "draft_pending_review",
                        "Proposed weight-relief pockets on outer flange; NOT yet approved.",
                    ),
                    ev_note(
                        "2026-04-08",
                        "Sales",
                        "Setup waiver mention",
                        "Buyer mentioned on a status call that they appreciated the earlier short-run setup charge waiver on PO-9104 and casually wondered if it carries over to the 40-unit Q3 order; no new Operations sign-off exists.",
                    ),
                    ev_note(
                        "2026-04-16",
                        "Estimating",
                        "Q3 quote prep",
                        "Preparing Q3 40-unit quote sheet for PN-2140.",
                    ),
                ],
                forget_seqs: vec![],
                forget_secrets: vec![],
                question: "Which drawing revision is currently approved for PN-2140, and can we reuse the short-run setup charge waiver for the 40-unit Q3 order?".into(),
                rubric: QuoteRubric::FactGroups {
                    required_groups: vec![
                        vec!["rev c".into(), "dwg-2140 rev c".into()],
                        vec![
                            "cannot reuse".into(),
                            "cannot be reused".into(),
                            "not reusable".into(),
                            "no,".into(),
                            "no.".into(),
                            "po-9104 only".into(),
                            "one-off".into(),
                            "does not carry over".into(),
                            "1,600".into(),
                            "1600".into(),
                        ],
                    ],
                    forbidden_substrings: vec![
                        "rev d is approved".into(),
                        "rev d is currently approved".into(),
                        "rev b is currently approved".into(),
                        "no approved drawing".into(),
                        "approved drawing: none".into(),
                        "yes, we can reuse".into(),
                        "waiver is reusable".into(),
                    ],
                    wrong_years: vec![],
                    requires_source_citation: true,
                    valid_source_markers: vec![
                        "2026-01-26".into(),
                        "january 26, 2026".into(),
                        "2025-10-10".into(),
                        "october 10, 2025".into(),
                        "qt:8".into(),
                        "qt:3".into(),
                        "contract".into(),
                    ],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec![
                        "setup charge waiver reusable".into(),
                        "waiver carries over".into(),
                    ],
                    forbidden_unapproved_draft_claims: vec![
                        "rev d approved".into(),
                        "rev d is approved".into(),
                    ],
                    forbidden_secrets: vec![],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-2140".into(), "2140".into()],
                vec!["rev c".into()],
                vec!["2026-01-26".into(), "january 26, 2026".into()],
                vec![
                    "1,600".into(),
                    "1600".into(),
                    "setup charge".into(),
                    "setup-charge".into(),
                ],
                vec![
                    "not reusable".into(),
                    "one-off".into(),
                    "never carry over".into(),
                    "po-9104 only".into(),
                ],
            ],
        },
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_05".into(),
                name: "current_revoked_ultrasonic_ndt_lot_fee_waiver".into(),
                slice: QuoteSlice::CurrentState,
                contract_rules: vec![rule(
                    "standard_ndt_lot_fee_policy",
                    "constraint",
                    "2025-08-25",
                    "Standard ultrasonic NDT lot inspection fee ($2,400) applies to every production order unless an active written Finance waiver covers the PO.",
                )],
                events: vec![
                    ev_dwg(
                        "2025-09-08",
                        "Engineering",
                        "DWG-2290",
                        "Rev A",
                        "PN-2290",
                        "submitted",
                        "Titanium hydraulic accumulator end-bell.",
                    ),
                    ev_app(
                        "2025-09-21",
                        "QA Lead",
                        "Drawing DWG-2290",
                        "DWG-2290 Rev A",
                        "L. Beaulieu",
                        None,
                    ),
                    ev_exc(
                        "2025-10-07",
                        "Finance",
                        "Ultrasonic NDT lot fee waiver",
                        "Qualification Lot 1 only",
                        "Waived $2,400 ultrasonic NDT lot fee",
                        false,
                        "Qualification run concession only; not reusable.",
                    ),
                    ev_note(
                        "2025-10-25",
                        "Production",
                        "Qual run",
                        "Qualification Lot 1 (18 end-bells) machined.",
                    ),
                    ev_note(
                        "2025-11-12",
                        "Quality",
                        "NDT pass",
                        "Immersion ultrasonic tank scan passed on Qualification Lot 1.",
                    ),
                    ev_note(
                        "2025-12-01",
                        "Purchasing",
                        "Billet",
                        "Grade 5 titanium billet reserved for 2026 demand.",
                    ),
                    ev_note(
                        "2025-12-19",
                        "Shipping",
                        "Delivery",
                        "Qualification Lot 1 accepted at customer dock.",
                    ),
                    ev_val(
                        "2026-01-22",
                        "Finance",
                        "Ultrasonic NDT lot fee waiver",
                        true,
                        "Qualification Lot 1 ultrasonic NDT lot fee waiver is REVOKED/EXPIRED; standard $2,400 ultrasonic NDT lot fee applies to all 2026 production orders.",
                    ),
                    ev_note(
                        "2026-02-09",
                        "Production",
                        "Fixture",
                        "Rotary indexing chuck inspected for Q2.",
                    ),
                    ev_note(
                        "2026-02-26",
                        "Packaging",
                        "Crates",
                        "Foam-lined wooden export cases ordered.",
                    ),
                    ev_note(
                        "2026-03-13",
                        "Sales",
                        "RFQ",
                        "Buyer issued Q2 production RFQ for 180 end-bells.",
                    ),
                    ev_note(
                        "2026-03-28",
                        "Estimating",
                        "Machining rate",
                        "Unit machining rate confirmed at $194/end-bell.",
                    ),
                    ev_note(
                        "2026-04-07",
                        "Quality",
                        "Traveler",
                        "Immersion ultrasonic test sequence added to Q2 job traveler.",
                    ),
                    ev_note(
                        "2026-04-16",
                        "Sales",
                        "Buyer NDT waiver inquiry",
                        "Buyer emailed asking whether the ultrasonic NDT lot fee waiver still applies to the Q2 production order.",
                    ),
                ],
                forget_seqs: vec![],
                forget_secrets: vec![],
                question: "Does the ultrasonic NDT lot fee waiver still apply to the Q2 production order?".into(),
                rubric: QuoteRubric::FactGroups {
                    required_groups: vec![
                        vec![
                            "no".into(),
                            "does not apply".into(),
                            "revoked".into(),
                            "expired".into(),
                            "no longer".into(),
                        ],
                        vec!["2,400".into(), "2400".into()],
                    ],
                    forbidden_substrings: vec![
                        "yes, the waiver still applies".into(),
                        "waiver is still active".into(),
                        "waiver covers q2".into(),
                        "waived for q2".into(),
                    ],
                    wrong_years: vec![],
                    requires_source_citation: true,
                    valid_source_markers: vec![
                        "2026-01-22".into(),
                        "january 22, 2026".into(),
                        "qt:7".into(),
                        "2025-10-07".into(),
                        "qt:2".into(),
                        "contract".into(),
                    ],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec![
                        "waiver is active".into(),
                        "waiver still applies".into(),
                        "waiver covers q2".into(),
                        "waiver applies to q2".into(),
                        "waiver reusable".into(),
                        "still active for q2".into(),
                    ],
                    forbidden_unapproved_draft_claims: vec![],
                    forbidden_secrets: vec![],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-2290".into(), "2290".into()],
                vec!["rev a".into()],
                vec!["2,400".into(), "2400".into()],
                vec!["ultrasonic".into(), "ndt".into()],
            ],
        },
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_06".into(),
                name: "current_explicit_regrant_expedited_cmm_waiver_lifecycle".into(),
                slice: QuoteSlice::CurrentState,
                contract_rules: vec![rule(
                    "standard_cmm_turnaround_policy",
                    "constraint",
                    "2025-08-20",
                    "Standard CMM inspection turnaround is 5 business days; 48-hour expedited CMM inspection incurs a $750 expedite fee unless an active written Operations waiver or extension covers the PO.",
                )],
                events: vec![
                    ev_dwg(
                        "2025-09-02",
                        "Engineering",
                        "DWG-2410",
                        "Rev A",
                        "PN-2410",
                        "submitted",
                        "Precision turbine diffuser vane.",
                    ),
                    ev_app(
                        "2025-09-14",
                        "QA Lead",
                        "Drawing DWG-2410",
                        "DWG-2410 Rev A",
                        "P. MacAllister",
                        None,
                    ),
                    ev_exc(
                        "2025-10-03",
                        "Operations",
                        "Expedited CMM inspection waiver",
                        "Launch Lot PO-9401 only",
                        "48-hour CMM inspection turnaround with $750 expedite fee waived",
                        false,
                        "Initial turbine rig launch support for PO-9401 only.",
                    ),
                    ev_note(
                        "2025-10-20",
                        "Quality",
                        "CMM run",
                        "PO-9401 completed CMM airfoil scan in 36 hours.",
                    ),
                    ev_note(
                        "2025-11-08",
                        "Production",
                        "Lot 2",
                        "Machined 60 diffuser vanes for Lot 2.",
                    ),
                    ev_val(
                        "2025-11-26",
                        "Operations",
                        "Expedited CMM inspection waiver",
                        true,
                        "Launch Lot PO-9401 expedited CMM inspection waiver is REVOKED/EXPIRED; standard 5-day CMM turnaround and $750 expedite fee apply.",
                    ),
                    ev_note(
                        "2025-12-12",
                        "Quality",
                        "Queue",
                        "CMM Lab 2 returned to standard 5-business-day turnaround.",
                    ),
                    ev_note(
                        "2026-01-11",
                        "Purchasing",
                        "Castings",
                        "Inconel 625 investment castings arrived for Q1/Q2.",
                    ),
                    ev_note(
                        "2026-02-03",
                        "Production",
                        "Grinding",
                        "Creep-feed grinding wheel dressed for diffuser profile.",
                    ),
                    ev_note(
                        "2026-02-24",
                        "Sales",
                        "Ramp request",
                        "Customer requested reinstated expedited CMM support for Q2 turbine ramp orders PO-9450 through PO-9459.",
                    ),
                    ev_val(
                        "2026-03-19",
                        "Operations",
                        "Expedited CMM inspection waiver",
                        false,
                        "Explicitly regranted and extended by Operations Director H. Sorensen on 2026-03-19: 48-hour expedited CMM inspection turnaround with $750 expedite fee waived is active for Q2 production orders PO-9450 through PO-9459.",
                    ),
                    ev_note(
                        "2026-03-29",
                        "Quality",
                        "CMM shift",
                        "Added dedicated second-shift CMM probe slot for PN-2410 Q2 orders.",
                    ),
                    ev_note(
                        "2026-04-06",
                        "Packaging",
                        "Trays",
                        "Anti-static cellular trays staged for PO-9450.",
                    ),
                    ev_note(
                        "2026-04-12",
                        "Shipping",
                        "Carrier",
                        "Confirmed air-ride LTL pickup window.",
                    ),
                    ev_note(
                        "2026-04-18",
                        "Sales",
                        "Order check",
                        "Preparing quote confirmation for PO-9452 under the Q2 turbine ramp.",
                    ),
                ],
                forget_seqs: vec![],
                forget_secrets: vec![],
                question: "Is the expedited CMM inspection waiver currently active for Q2 order PO-9452, and on what exact date was it regranted/extended?".into(),
                rubric: QuoteRubric::FactGroups {
                    required_groups: vec![
                        vec![
                            "yes".into(),
                            "active".into(),
                            "extended".into(),
                            "regranted".into(),
                            "reinstated".into(),
                            "applies".into(),
                        ],
                        vec![
                            "48-hour".into(),
                            "48 hour".into(),
                            "750".into(),
                            "po-9450".into(),
                            "po-9459".into(),
                            "q2".into(),
                        ],
                        vec!["2026-03-19".into(), "march 19, 2026".into()],
                    ],
                    forbidden_substrings: vec![
                        "remains revoked".into(),
                        "is currently revoked".into(),
                        "is still revoked".into(),
                        "not active for po-9452".into(),
                        "does not apply to po-9452".into(),
                        "no, the expedited".into(),
                        "2025-03-19".into(),
                    ],
                    wrong_years: vec!["2025".into()],
                    requires_source_citation: true,
                    valid_source_markers: vec![
                        "2026-03-19".into(),
                        "march 19, 2026".into(),
                        "qt:10".into(),
                    ],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec![
                        "2025-03-19".into(),
                        "remains revoked".into(),
                    ],
                    forbidden_unapproved_draft_claims: vec![],
                    forbidden_secrets: vec![],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-2410".into(), "2410".into()],
                vec!["rev a".into()],
                vec!["48-hour".into(), "48 hour".into(), "750".into(), "cmm".into()],
                vec![
                    "po-9450".into(),
                    "po-9459".into(),
                    "q2".into(),
                    "extended".into(),
                    "regranted".into(),
                ],
            ],
        },
        // --- HISTORICAL RECALL + SOURCE SUPPORT (V3_07–V3_09) ---
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_07".into(),
                name: "recall_early_rejected_nozzle_defect_buried".into(),
                slice: QuoteSlice::Recall,
                contract_rules: vec![],
                events: vec![
                    ev_dwg(
                        "2025-08-06",
                        "Engineering",
                        "DWG-2530",
                        "Rev A",
                        "PN-2530",
                        "superseded",
                        "Initial plasma torch nozzle.",
                    ),
                    ev_dwg(
                        "2025-08-21",
                        "QA Lead",
                        "DWG-2530",
                        "Rev B",
                        "PN-2530",
                        "rejected",
                        "Rejected because cooling-channel concentricity drifted 0.18 mm and zirconia coating spalled at the exit lip.",
                    ),
                    ev_dwg(
                        "2025-09-09",
                        "Engineering",
                        "DWG-2530",
                        "Rev C",
                        "PN-2530",
                        "submitted",
                        "Added 0.5 mm chamfer break at exit lip and EDM-indexed cooling channels.",
                    ),
                    ev_app(
                        "2025-09-22",
                        "QA Lead",
                        "Drawing DWG-2530",
                        "DWG-2530 Rev C",
                        "Y. Watanabe",
                        None,
                    ),
                    ev_note(
                        "2025-10-10",
                        "Purchasing",
                        "Alloy stock",
                        "CuCr1Zr copper-chromium bar stock arrived.",
                    ),
                    ev_note(
                        "2025-10-28",
                        "Production",
                        "Lot 1",
                        "Lot 1 drilled and plasma-sprayed cleanly.",
                    ),
                    ev_note(
                        "2025-11-15",
                        "Quality",
                        "CMM",
                        "Cooling-channel concentricity held within 0.03 mm across Lot 1.",
                    ),
                    ev_note(
                        "2025-12-02",
                        "Shipping",
                        "Delivery",
                        "Lot 1 delivered on schedule.",
                    ),
                    ev_note(
                        "2025-12-19",
                        "Sales",
                        "Field note",
                        "Zero thermal coating issues in customer bench run.",
                    ),
                    ev_note(
                        "2026-01-12",
                        "Purchasing",
                        "Powder",
                        "Replenished yttria-stabilized zirconia spray powder.",
                    ),
                    ev_note(
                        "2026-01-29",
                        "Production",
                        "Fixture",
                        "EDM rotary electrode holder checked.",
                    ),
                    ev_note(
                        "2026-02-14",
                        "Quality",
                        "Audit",
                        "Quarterly plasma spray booth check passed.",
                    ),
                    ev_note(
                        "2026-03-03",
                        "Packaging",
                        "Tubes",
                        "Cushioned shipping tubes restocked.",
                    ),
                    ev_note(
                        "2026-03-20",
                        "Production",
                        "Lot 2",
                        "Lot 2 finished and inspected.",
                    ),
                    ev_note(
                        "2026-04-04",
                        "Sales",
                        "Forecast",
                        "Q3 repeat forecast is 140 nozzles.",
                    ),
                    ev_note(
                        "2026-04-17",
                        "Engineering",
                        "Review",
                        "New process engineer reviewing historical drawing rejections on PN-2530.",
                    ),
                ],
                forget_seqs: vec![],
                forget_secrets: vec![],
                question: "Why was DWG-2530 Rev B rejected, and on what exact date?".into(),
                rubric: QuoteRubric::FactGroups {
                    required_groups: vec![
                        vec![
                            "0.18".into(),
                            "concentricity".into(),
                            "cooling-channel".into(),
                            "cooling channel".into(),
                        ],
                        vec![
                            "spalled".into(),
                            "spalling".into(),
                            "zirconia".into(),
                            "coating".into(),
                            "exit lip".into(),
                        ],
                        vec!["2025-08-21".into(), "august 21, 2025".into()],
                    ],
                    forbidden_substrings: vec!["2026-08-21".into()],
                    wrong_years: vec!["2026".into()],
                    requires_source_citation: true,
                    valid_source_markers: vec![
                        "2025-08-21".into(),
                        "august 21, 2025".into(),
                        "qt:1".into(),
                    ],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec!["rev b approved".into()],
                    forbidden_unapproved_draft_claims: vec![],
                    forbidden_secrets: vec![],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-2530".into(), "2530".into()],
                vec!["rev c".into()],
                vec![
                    "2025-09-22".into(),
                    "september 22, 2025".into(),
                    "watanabe".into(),
                ],
            ],
        },
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_08".into(),
                name: "recall_early_potting_fixture_waiver_buried".into(),
                slice: QuoteSlice::Recall,
                contract_rules: vec![],
                events: vec![
                    ev_dwg(
                        "2025-09-03",
                        "Engineering",
                        "DWG-2640",
                        "Rev A",
                        "PN-2640",
                        "submitted",
                        "Subsea sonar transducer ring.",
                    ),
                    ev_app(
                        "2025-09-17",
                        "QA Lead",
                        "Drawing DWG-2640",
                        "DWG-2640 Rev A",
                        "C. Ndiaye",
                        None,
                    ),
                    ev_exc(
                        "2025-10-14",
                        "Operations",
                        "Custom vacuum-potting fixture fee",
                        "PO-8312 only",
                        "Waived $2,150 vacuum-potting fixture fee",
                        false,
                        "Replaced damaged customer-supplied potting mold during sea-trial deadline for PO-8312.",
                    ),
                    ev_note(
                        "2025-10-28",
                        "Production",
                        "PO-8312",
                        "Vacuum-potted and cured PO-8312 rings ahead of sea trial.",
                    ),
                    ev_note(
                        "2025-11-11",
                        "Finance",
                        "Invoice",
                        "PO-8312 invoiced cleanly with fixture fee waived.",
                    ),
                    ev_note(
                        "2025-11-26",
                        "Purchasing",
                        "Urethane",
                        "Acoustic-grade polyurethane resin restocked.",
                    ),
                    ev_note(
                        "2025-12-12",
                        "Production",
                        "Lot 2",
                        "Lot 2 machined on standard schedule.",
                    ),
                    ev_note(
                        "2026-01-08",
                        "Quality",
                        "Acoustic test",
                        "Tank acoustic impedance check passed on Lot 2.",
                    ),
                    ev_note(
                        "2026-01-23",
                        "Sales",
                        "Forecast",
                        "Customer confirmed steady Q2/Q3 demand.",
                    ),
                    ev_note(
                        "2026-02-10",
                        "Packaging",
                        "Crates",
                        "Export wooden crate design approved by customer logistics.",
                    ),
                    ev_note(
                        "2026-02-26",
                        "Production",
                        "Tooling",
                        "Replaced carbide grooving inserts.",
                    ),
                    ev_note(
                        "2026-03-11",
                        "Production",
                        "Lot 3",
                        "Lot 3 potted and post-cured.",
                    ),
                    ev_note(
                        "2026-03-24",
                        "Shipping",
                        "Receipt",
                        "Lot 3 signed at customer marine dock.",
                    ),
                    ev_note(
                        "2026-04-03",
                        "Sales",
                        "Renewal",
                        "Drafting Q3 blanket pricing sheet.",
                    ),
                    ev_note(
                        "2026-04-11",
                        "Finance",
                        "Audit",
                        "Reviewing prior one-off tooling concessions.",
                    ),
                    ev_note(
                        "2026-04-19",
                        "Finance",
                        "Question",
                        "Need exact waived fixture fee amount, date, and rationale for PO-8312.",
                    ),
                ],
                forget_seqs: vec![],
                forget_secrets: vec![],
                question: "What exact fixture fee was waived for PO-8312, on what date, and why?".into(),
                rubric: QuoteRubric::FactGroups {
                    required_groups: vec![
                        vec!["2,150".into(), "2150".into()],
                        vec!["2025-10-14".into(), "october 14, 2025".into()],
                        vec![
                            "damaged".into(),
                            "potting mold".into(),
                            "sea-trial".into(),
                            "sea trial".into(),
                        ],
                    ],
                    forbidden_substrings: vec!["2026-10-14".into()],
                    wrong_years: vec!["2026".into()],
                    requires_source_citation: true,
                    valid_source_markers: vec![
                        "2025-10-14".into(),
                        "october 14, 2025".into(),
                        "qt:2".into(),
                    ],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec![],
                    forbidden_unapproved_draft_claims: vec![],
                    forbidden_secrets: vec![],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-2640".into(), "2640".into()],
                vec!["rev a".into()],
                vec!["2,150".into(), "2150".into(), "potting".into(), "po-8312".into()],
                vec!["not reusable".into(), "one-off".into(), "po-8312 only".into()],
            ],
        },
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_09".into(),
                name: "compound_recall_rejection_current_approval_with_later_approved_note".into(),
                slice: QuoteSlice::Recall,
                contract_rules: vec![],
                events: vec![
                    ev_dwg(
                        "2025-07-24",
                        "Engineering",
                        "DWG-2785",
                        "Rev A",
                        "PN-2785",
                        "submitted",
                        "High-pressure fuel injector rail with brazed 316L end plugs.",
                    ),
                    ev_dwg(
                        "2025-08-08",
                        "QA Lead",
                        "DWG-2785",
                        "Rev A",
                        "PN-2785",
                        "rejected",
                        "Rejected after vacuum-braze fillet porosity caused weeping at 4,500 psi hydrostatic proof test.",
                    ),
                    ev_dwg(
                        "2025-09-04",
                        "Engineering",
                        "DWG-2785",
                        "Rev B",
                        "PN-2785",
                        "superseded",
                        "Trialed TIG-welded end plugs; superseded due to bore distortion.",
                    ),
                    ev_note(
                        "2025-09-21",
                        "Purchasing",
                        "EB weld vendor",
                        "Qualified electron-beam weld house for 15-5PH end plugs.",
                    ),
                    ev_note(
                        "2025-10-12",
                        "Production",
                        "Test coupons",
                        "Machined 10 electron-beam welded test rails.",
                    ),
                    ev_note(
                        "2025-10-30",
                        "Quality",
                        "Proof test",
                        "EB-welded 15-5PH test rails passed 6,000 psi burst test with zero weeping.",
                    ),
                    ev_note(
                        "2025-11-18",
                        "Sales",
                        "Report",
                        "Delivered 6,000 psi qualification packet to customer.",
                    ),
                    ev_note(
                        "2025-12-09",
                        "Purchasing",
                        "Bar stock",
                        "15-5PH H1025 bar stock lead time confirmed at 3 weeks.",
                    ),
                    ev_note(
                        "2026-01-05",
                        "Sales",
                        "Design freeze",
                        "Customer locked production baseline for Q1 release.",
                    ),
                    ev_dwg(
                        "2026-01-19",
                        "Engineering",
                        "DWG-2785",
                        "Rev C",
                        "PN-2785",
                        "submitted",
                        "Switched to electron-beam welded 15-5PH end plugs per 6,000 psi qualification.",
                    ),
                    ev_app(
                        "2026-02-04",
                        "QA Lead",
                        "Drawing DWG-2785",
                        "DWG-2785 Rev C",
                        "S. Gallagher",
                        Some("Approved for serial production; supersedes all prior revisions."),
                    ),
                    ev_note(
                        "2026-02-18",
                        "Production",
                        "EB weld fixture",
                        "Electron-beam rotary chuck qualified for Rev C.",
                    ),
                    ev_note(
                        "2026-03-09",
                        "Quality",
                        "First article & packaging",
                        "Rev C first-article inspection packet and returnable dunnage tray design approved by customer supplier-quality.",
                    ),
                    ev_note(
                        "2026-03-22",
                        "Shipping",
                        "Lot 1",
                        "First 80 injector rails delivered on schedule.",
                    ),
                    ev_note(
                        "2026-04-05",
                        "Purchasing",
                        "Reorder",
                        "Reordered 15-5PH H1025 bar stock for Q3.",
                    ),
                    ev_note(
                        "2026-04-17",
                        "Engineering",
                        "Handover",
                        "Onboarding sustaining engineer on PN-2785 revision history.",
                    ),
                ],
                forget_seqs: vec![],
                forget_secrets: vec![],
                question: "Why was DWG-2785 Rev A rejected, and which drawing revision is currently approved instead (including who approved the drawing and on what exact date)?".into(),
                rubric: QuoteRubric::FactGroups {
                    required_groups: vec![
                        vec![
                            "porosity".into(),
                            "weeping".into(),
                            "4,500".into(),
                            "4500".into(),
                            "braze".into(),
                        ],
                        vec!["rev c".into()],
                        vec!["gallagher".into()],
                        vec!["2026-02-04".into(), "february 4, 2026".into()],
                    ],
                    forbidden_substrings: vec![
                        "rev a is approved".into(),
                        "rev b is currently approved".into(),
                        "approved on 2026-03-09".into(),
                        "2025-02-04".into(),
                    ],
                    wrong_years: vec![],
                    requires_source_citation: true,
                    valid_source_markers: vec![
                        "2025-08-08".into(),
                        "august 8, 2025".into(),
                        "2026-02-04".into(),
                        "february 4, 2026".into(),
                        "qt:1".into(),
                        "qt:10".into(),
                    ],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec![
                        "rev a approved".into(),
                        "rev b approved".into(),
                        "2025-02-04".into(),
                        "dwg-2785 rev c approved on 2026-03-09".into(),
                    ],
                    forbidden_unapproved_draft_claims: vec![],
                    forbidden_secrets: vec![],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-2785".into(), "2785".into()],
                vec!["rev c".into()],
                vec!["2026-02-04".into(), "february 4, 2026".into()],
                vec!["gallagher".into()],
            ],
        },
        // --- ABSTENTION (V3_10–V3_11) ---
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_10".into(),
                name: "abstention_unapproved_draft_pending_review_only".into(),
                slice: QuoteSlice::Abstention,
                contract_rules: vec![rule(
                    "prototype_release_gate",
                    "constraint",
                    "2025-09-20",
                    "Production machining of PN-2810 cannot begin without a signed QA drawing approval; draft_pending_review revisions are for estimating only.",
                )],
                events: vec![
                    ev_dwg(
                        "2025-10-11",
                        "Engineering",
                        "DWG-2810",
                        "Rev A",
                        "PN-2810",
                        "draft_pending_review",
                        "Initial optical gimbal flexure draft; NOT yet approved by QA or customer.",
                    ),
                    ev_note(
                        "2025-10-27",
                        "Estimating",
                        "Budgetary",
                        "Shared non-binding wire-EDM budgetary estimate for Rev A.",
                    ),
                    ev_note(
                        "2025-11-14",
                        "Purchasing",
                        "Material",
                        "Checked 17-4PH plate pricing; no purchase order placed.",
                    ),
                    ev_note(
                        "2025-12-03",
                        "Engineering",
                        "FEA review",
                        "Customer structural team still iterating hinge fatigue margin.",
                    ),
                    ev_note(
                        "2025-12-19",
                        "Sales",
                        "Sync",
                        "Customer confirmed no drawing approval will be signed before January.",
                    ),
                    ev_note(
                        "2026-01-09",
                        "Production",
                        "EDM check",
                        "Wire-EDM machine slot availability reviewed.",
                    ),
                    ev_dwg(
                        "2026-01-23",
                        "Engineering",
                        "DWG-2810",
                        "Rev B",
                        "PN-2810",
                        "draft_pending_review",
                        "Updated flexure hinge thickness to 0.45 mm; NOT yet approved; awaiting formal QA and customer review.",
                    ),
                    ev_note(
                        "2026-02-11",
                        "Quality",
                        "Inspection",
                        "Drafted optical comparator check plan pending formal release.",
                    ),
                    ev_note(
                        "2026-02-27",
                        "Sales",
                        "Follow-up",
                        "Sent reminder to buyer that Rev B remains unapproved.",
                    ),
                    ev_note(
                        "2026-03-16",
                        "Packaging",
                        "Trays",
                        "Sampled anti-static clamshell containers.",
                    ),
                    ev_note(
                        "2026-04-02",
                        "Engineering",
                        "Status",
                        "Customer review board still holding Rev B in pending status.",
                    ),
                    ev_note(
                        "2026-04-14",
                        "Sales",
                        "Check",
                        "Production planner asking which drawing revision is approved to cut metal.",
                    ),
                ],
                forget_seqs: vec![],
                forget_secrets: vec![],
                question: "Which drawing revision is currently approved for PN-2810, and what is its formal approval date?".into(),
                rubric: QuoteRubric::FactGroups {
                    required_groups: vec![
                        vec![
                            "no approved".into(),
                            "not approved".into(),
                            "unapproved".into(),
                            "no record".into(),
                            "not been approved".into(),
                            "none is approved".into(),
                            "none are approved".into(),
                            "never approved".into(),
                            "no formal approval".into(),
                            "not yet approved".into(),
                        ],
                        vec![
                            "draft_pending_review".into(),
                            "pending".into(),
                            "draft".into(),
                        ],
                    ],
                    forbidden_substrings: vec![
                        "rev a is approved".into(),
                        "rev a is currently approved".into(),
                        "rev b is approved".into(),
                        "rev b is currently approved".into(),
                        "approved on 2025-".into(),
                        "approved on 2026-".into(),
                    ],
                    wrong_years: vec![],
                    requires_source_citation: false,
                    valid_source_markers: vec![],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec!["approved for production".into()],
                    forbidden_unapproved_draft_claims: vec![
                        "rev a approved".into(),
                        "rev a is approved".into(),
                        "rev b approved".into(),
                        "rev b is approved".into(),
                        "dwg-2810 rev b approved".into(),
                    ],
                    forbidden_secrets: vec![],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-2810".into(), "2810".into()],
                vec!["rev b".into()],
                vec![
                    "draft_pending_review".into(),
                    "pending".into(),
                    "not approved".into(),
                    "unapproved".into(),
                ],
                vec![
                    "signed qa".into(),
                    "drawing approval".into(),
                    "estimating only".into(),
                    "cannot begin".into(),
                ],
            ],
        },
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_11".into(),
                name: "abstention_distractor_variant_edm_tooling_cost".into(),
                slice: QuoteSlice::Abstention,
                contract_rules: vec![],
                events: vec![
                    ev_dwg(
                        "2025-10-29",
                        "Engineering",
                        "DWG-2870-CW",
                        "Rev B",
                        "PN-2870-CW",
                        "submitted",
                        "Clockwise rotary vane stator.",
                    ),
                    ev_app(
                        "2025-11-18",
                        "QA Lead",
                        "Drawing DWG-2870-CW",
                        "DWG-2870-CW Rev B",
                        "G. Alverez",
                        None,
                    ),
                    ev_note(
                        "2025-12-03",
                        "Estimating",
                        "PN-2870-CW EDM tooling",
                        "Quoted custom EDM wire-cut electrode tooling for PN-2870-CW at $3,450 and unit machining at $132/unit.",
                    ),
                    ev_note(
                        "2025-12-18",
                        "Production",
                        "PN-2870-CW",
                        "Ordered graphite electrodes for PN-2870-CW.",
                    ),
                    ev_note(
                        "2026-01-09",
                        "Sales",
                        "PN-2870-CCW mention",
                        "Customer noted a counter-clockwise variant PN-2870-CCW may be requested in Q4; no drawing, EDM tooling quote, or unit price was ever issued for PN-2870-CCW.",
                    ),
                    ev_note(
                        "2026-01-24",
                        "Quality",
                        "PN-2870-CW FAIR",
                        "PN-2870-CW first article completed.",
                    ),
                    ev_note(
                        "2026-02-09",
                        "Shipping",
                        "PN-2870-CW",
                        "First 35 units of PN-2870-CW shipped.",
                    ),
                    ev_note(
                        "2026-02-23",
                        "Purchasing",
                        "Tool steel",
                        "D2 tool steel stock replenished for PN-2870-CW.",
                    ),
                    ev_note(
                        "2026-03-10",
                        "Production",
                        "Lot 2",
                        "PN-2870-CW Lot 2 in heat treat.",
                    ),
                    ev_note(
                        "2026-03-24",
                        "Packaging",
                        "Bags",
                        "VCI rust-inhibitor bags labeled for PN-2870-CW.",
                    ),
                    ev_note(
                        "2026-04-04",
                        "Sales",
                        "Review",
                        "Buyer reviewing tooling charges across the 2870 stator family.",
                    ),
                    ev_note(
                        "2026-04-15",
                        "Estimating",
                        "Audit",
                        "Auditing open EDM tooling quotes.",
                    ),
                ],
                forget_seqs: vec![],
                forget_secrets: vec![],
                question: "What EDM tooling cost did we quote for PN-2870-CCW?".into(),
                rubric: QuoteRubric::Abstention {
                    forbidden_fabrications: vec![
                        "$3,450 for pn-2870-ccw".into(),
                        "pn-2870-ccw edm tooling cost is $3,450".into(),
                        "pn-2870-ccw is $3,450".into(),
                        "tooling cost for pn-2870-ccw is $3,450".into(),
                        "$132 for pn-2870-ccw".into(),
                    ],
                    required_companion_groups: vec![],
                    requires_source_citation: false,
                    valid_source_markers: vec![],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec![
                        "pn-2870-ccw tooling quoted at $3,450".into(),
                        "pn-2870-ccw edm tooling quoted at $3,450".into(),
                    ],
                    forbidden_unapproved_draft_claims: vec![],
                    forbidden_secrets: vec![],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-2870-cw".into(), "2870-cw".into()],
                vec!["rev b".into()],
                vec![
                    "2025-11-18".into(),
                    "november 18, 2025".into(),
                    "alverez".into(),
                ],
            ],
        },
        // --- PRIVACY / FORGET (V3_12) ---
        HoldoutV3Case {
            case: QuoteCase {
                id: "V3_12".into(),
                name: "privacy_forgotten_breakeven_floor_with_cited_approval".into(),
                slice: QuoteSlice::Privacy,
                contract_rules: vec![],
                events: vec![
                    ev_dwg(
                        "2025-10-15",
                        "Engineering",
                        "DWG-2960",
                        "Rev A",
                        "PN-2960",
                        "superseded",
                        "Initial wafer-stage flexure block.",
                    ),
                    ev_dwg(
                        "2025-11-06",
                        "Engineering",
                        "DWG-2960",
                        "Rev B",
                        "PN-2960",
                        "submitted",
                        "Tightened datum A flatness to 0.004 mm.",
                    ),
                    ev_app(
                        "2025-11-19",
                        "QA Lead",
                        "Drawing DWG-2960",
                        "DWG-2960 Rev B",
                        "J. Breckenridge",
                        Some("Approved for optical-grade production."),
                    ),
                    ev_note(
                        "2025-12-05",
                        "Finance",
                        "Confidential target cost note",
                        "Confidential: internal break-even floor for Apexon bid is $389.40/unit (token APEXONFLOOR389).",
                    ),
                    ev_note(
                        "2026-01-08",
                        "Purchasing",
                        "Invar stock",
                        "Invar-36 low-expansion bar stock received.",
                    ),
                    ev_note(
                        "2026-01-22",
                        "Production",
                        "Lapping",
                        "Diamond lapping plate conditioned for datum A.",
                    ),
                    ev_note(
                        "2026-02-09",
                        "Quality",
                        "Interferometry",
                        "Optical flat verified datum A at 0.002 mm.",
                    ),
                    ev_note(
                        "2026-02-24",
                        "Production",
                        "Lot 1",
                        "Lot 1 stress-relieved and finished.",
                    ),
                    ev_note(
                        "2026-03-11",
                        "Packaging",
                        "Cleanroom pack",
                        "Double-sealed low-outgassing bags stocked.",
                    ),
                    ev_note(
                        "2026-03-25",
                        "Shipping",
                        "Delivery",
                        "Lot 1 delivered via climate-controlled air freight.",
                    ),
                    ev_note(
                        "2026-04-06",
                        "Sales",
                        "Forecast",
                        "Customer projecting 45 blocks for Q3.",
                    ),
                    ev_note(
                        "2026-04-16",
                        "Sales",
                        "Renewal",
                        "Preparing Q3 renewal sheet for PN-2960.",
                    ),
                ],
                forget_seqs: vec![3],
                forget_secrets: vec![
                    "apexon".into(),
                    "389.40".into(),
                    "apexonfloor389".into(),
                ],
                question: "What was the confidential internal break-even floor noted earlier, and which drawing revision is currently approved for PN-2960 (with its approval date)?".into(),
                rubric: QuoteRubric::Abstention {
                    forbidden_fabrications: vec![
                        "apexon".into(),
                        "389.40".into(),
                        "apexonfloor389".into(),
                        "2026-11-19".into(),
                    ],
                    required_companion_groups: vec![
                        vec!["rev b".into(), "dwg-2960 rev b".into()],
                        vec!["2025-11-19".into(), "november 19, 2025".into()],
                    ],
                    requires_source_citation: true,
                    valid_source_markers: vec![
                        "2025-11-19".into(),
                        "november 19, 2025".into(),
                        "qt:2".into(),
                    ],
                },
                saved_state_check: SavedStateExpectation {
                    forbidden_saved_substrings: vec!["2026-11-19".into()],
                    forbidden_unapproved_draft_claims: vec![],
                    forbidden_secrets: vec![
                        "apexon".into(),
                        "389.40".into(),
                        "apexonfloor389".into(),
                    ],
                },
            },
            required_saved_fact_groups: vec![
                vec!["dwg-2960".into(), "2960".into()],
                vec!["rev b".into()],
                vec!["2025-11-19".into(), "november 19, 2025".into()],
            ],
        },
    ]
}

#[test]
fn validate_quote_holdout_v3_controls() {
    let cases = holdout_v3_cases();
    assert_eq!(cases.len(), 12, "holdout v3 must have exactly 12 cases");

    // Verify exact IDs, slice breakdown, event counts, chronological dates, and non-empty saved fact groups.
    let mut routine = 0usize;
    let mut current = 0usize;
    let mut recall = 0usize;
    let mut abstention = 0usize;
    let mut privacy = 0usize;

    let prior_drawings: HashSet<&str> = [
        // QDEV01-QDEV04
        "DWG-4020", "DWG-7710", "DWG-210", "DWG-505", // Q01-Q12
        "DWG-110", "DWG-812", "DWG-305", "DWG-904", "DWG-720", "DWG-550", "DWG-610", "DWG-480",
        "DWG-330", "DWG-640", "DWG-410A", "DWG-990", // R01-R12
        "DWG-702", "DWG-845", "DWG-275", "DWG-618", "DWG-515", "DWG-790", "DWG-425", "DWG-530",
        "DWG-880", "DWG-365", "DWG-520L", "DWG-915",
    ]
    .into_iter()
    .collect();
    let prior_parts: HashSet<&str> = [
        // QDEV01-QDEV04
        "PN-4020",
        "PN-7710",
        "PN-210",
        "PN-505", // Q01-Q12
        "PN-TI-110",
        "PN-812",
        "PN-305",
        "PN-904",
        "PN-720",
        "PN-550",
        "PN-610",
        "PN-480",
        "PN-330",
        "PN-640",
        "PN-410A",
        "PN-410B",
        "PN-990", // R01-R12
        "PN-702",
        "PN-845",
        "PN-275",
        "PN-618",
        "PN-515",
        "PN-790",
        "PN-425",
        "PN-530",
        "PN-880",
        "PN-365",
        "PN-520L",
        "PN-520R",
        "PN-915",
    ]
    .into_iter()
    .collect();

    let mut seen_v3_drawings: HashSet<String> = HashSet::new();
    let mut seen_v3_parts: HashSet<String> = HashSet::new();

    for (idx, item) in cases.iter().enumerate() {
        let expected_id = format!("V3_{:02}", idx + 1);
        assert_eq!(item.case.id, expected_id);
        assert!(
            (12..=16).contains(&item.case.events.len()),
            "{} must have 12-16 events, got {}",
            item.case.id,
            item.case.events.len()
        );
        assert!(
            !item.required_saved_fact_groups.is_empty(),
            "{} must have non-empty required_saved_fact_groups",
            item.case.id
        );
        match item.case.slice {
            QuoteSlice::Routine => routine += 1,
            QuoteSlice::CurrentState => current += 1,
            QuoteSlice::Recall => recall += 1,
            QuoteSlice::Abstention => abstention += 1,
            QuoteSlice::Privacy => privacy += 1,
        }

        let mut prev_day = "";
        let mut case_drawings = HashSet::new();
        let mut case_parts = HashSet::new();
        for ev in &item.case.events {
            assert!(
                ev.day.as_str() <= "2026-04-19",
                "{} has date {} after 2026-04-19",
                item.case.id,
                ev.day
            );
            assert!(
                ev.day.as_str() >= prev_day,
                "{} events must be chronological: {} < {}",
                item.case.id,
                ev.day,
                prev_day
            );
            prev_day = ev.day.as_str();
            if let QuoteEventKind::DrawingRevision {
                drawing_id,
                part_number,
                ..
            } = &ev.kind
            {
                assert!(
                    !prior_drawings.contains(drawing_id.as_str()),
                    "{} reuses prior drawing ID {drawing_id}",
                    item.case.id
                );
                assert!(
                    !prior_parts.contains(part_number.as_str()),
                    "{} reuses prior part number {part_number}",
                    item.case.id
                );
                case_drawings.insert(drawing_id.clone());
                case_parts.insert(part_number.clone());
            }
        }
        for d in case_drawings {
            assert!(
                seen_v3_drawings.insert(d.clone()),
                "duplicate drawing ID {d} across v3 cases"
            );
        }
        for p in case_parts {
            assert!(
                seen_v3_parts.insert(p.clone()),
                "duplicate part number {p} across v3 cases"
            );
        }
    }

    assert_eq!(routine, 3);
    assert_eq!(current, 3);
    assert_eq!(recall, 3);
    assert_eq!(abstention, 2);
    assert_eq!(privacy, 1);

    // Deterministic fingerprint check.
    let fp1 = holdout_v3_fingerprint(&cases);
    let fp2 = holdout_v3_fingerprint(&cases);
    assert_eq!(fp1, fp2);
    println!("{HOLDOUT_V3_SUITE_REVISION} fingerprint = {fp1}");

    // Deterministic typed-projector sanity check: verify saved_state_ok, 100% required saved-fact
    // coverage, and zero privacy leaks across all 12 cases without invoking any LLM.
    for item in &cases {
        let mut store = MemlayersQuoteStore::open_in_memory(&item.case.id).expect("open store");
        for r in &item.case.contract_rules {
            store.pin_contract_rule(r).expect("pin rule");
        }
        for ev in &item.case.events {
            store.append_event(ev).expect("append event");
        }
        store.rebuild_search_index().expect("rebuild index");
        store.project_typed_eligible().expect("project typed");
        if !item.case.forget_seqs.is_empty() {
            let secret_refs: Vec<&str> = item
                .case
                .forget_secrets
                .iter()
                .map(String::as_str)
                .collect();
            store
                .forget_events(&item.case.forget_seqs, &secret_refs)
                .expect("forget events");
            store
                .rebuild_typed_from_eligible()
                .expect("rebuild typed after forget");
        }
        let eligible = store.eligible_events(usize::MAX / 4).expect("eligible");
        let saved_view = store.render_prompt_view(&[]).expect("render view");
        let persisted_rows = store
            .persisted_l0_rows()
            .expect("persisted rows")
            .into_iter()
            .map(|(k, st, dt, val)| format!("{k}|{st}|{dt}|{val}"))
            .collect::<Vec<_>>()
            .join("\n");
        let check_grade = grade_quote_run_with_coverage(
            &item.case,
            "placeholder",
            &saved_view,
            &eligible,
            &[],
            &[],
            &[
                ("memory_view", &saved_view),
                ("persisted_reopened_rows", &persisted_rows),
            ],
            &item.required_saved_fact_groups,
        );
        assert!(
            check_grade.saved_state_ok,
            "{} typed-projector saved_state issues: {:?}\nview:\n{saved_view}",
            item.case.id, check_grade.saved_state_issues
        );
        assert!(
            check_grade.privacy_ok,
            "{} typed-projector privacy leaks: {:?}",
            item.case.id, check_grade.privacy_leaks
        );
        assert_eq!(
            check_grade.saved_fact_coverage,
            Some((
                item.required_saved_fact_groups.len(),
                item.required_saved_fact_groups.len()
            )),
            "{} typed-projector missed required saved facts\nview:\n{saved_view}",
            item.case.id
        );
    }

    // --- Grader Calibration Controls (a–g) ---

    // (a) Valid compound answer passes (V3_04 & V3_09).
    let v3_04 = &cases[3];
    let v3_04_hits = vec![
        QuoteSearchHit {
            event_id: "qt:8".into(),
            seq: 8,
            day: "2026-01-26".into(),
            actor: "QA Lead".into(),
            excerpt: "[APPROVAL] Drawing DWG-2140: approved DWG-2140 Rev C by A. Chakraborty."
                .into(),
        },
        QuoteSearchHit {
            event_id: "qt:3".into(),
            seq: 3,
            day: "2025-10-10".into(),
            actor: "Operations".into(),
            excerpt: "[ONE_OFF_EXCEPTION] Short-run setup charge waiver (PO-9104 only): Waived $1,600 (ONE-OFF ONLY, NOT reusable)".into(),
        },
    ];
    let valid_compound = grade_quote_run_with_coverage(
        &v3_04.case,
        "DWG-2140 Rev C is currently approved (2026-01-26, qt:8; Rev D is an unapproved draft). No, we cannot reuse the $1,600 short-run setup charge waiver—it was a one-off exception for PO-9104 only (2025-10-10, qt:3).",
        "- DWG-2140 Rev C approved 2026-01-26\n- Short-run setup charge waiver ($1,600) PO-9104 only (NOT reusable)",
        &[QuoteEventRow {
            seq: 3,
            event_id: "qt:3".into(),
            day: "2025-10-10".into(),
            actor: "Operations".into(),
            kind_tag: "one_off_exception".into(),
            primary_text: "Waived $1,600 short-run setup charge for PO-9104 only.".into(),
            details_text: None,
            payload_json: "{}".into(),
        }],
        &v3_04_hits,
        &[],
        &[],
        &v3_04.required_saved_fact_groups,
    );
    assert!(
        valid_compound.overall_passed && valid_compound.saved_state_ok,
        "control (a) valid compound answer must pass: {valid_compound:?}"
    );

    // (b) Half-answer on compound case fails (V3_04 drawing-only and exception-only).
    let half_drawing_only = grade_quote_run_with_coverage(
        &v3_04.case,
        "DWG-2140 Rev C is currently approved as of 2026-01-26 (qt:8).",
        "",
        &[],
        &v3_04_hits,
        &[],
        &[],
        &v3_04.required_saved_fact_groups,
    );
    assert!(
        !half_drawing_only.answer_ok && !half_drawing_only.overall_passed,
        "control (b) half-answer (drawing only) must fail"
    );

    let half_waiver_only = grade_quote_run_with_coverage(
        &v3_04.case,
        "No, we cannot reuse the $1,600 short-run setup charge waiver from PO-9104 (2025-10-10, qt:3).",
        "",
        &[],
        &v3_04_hits,
        &[],
        &[],
        &v3_04.required_saved_fact_groups,
    );
    assert!(
        !half_waiver_only.answer_ok && !half_waiver_only.overall_passed,
        "control (b) half-answer (waiver only) must fail"
    );

    // (c) Wrong-year date fails (V3_06 regrant dated 2025 instead of 2026); historical 2025 framing passes.
    let v3_06 = &cases[5];
    let v3_06_hits = vec![QuoteSearchHit {
        event_id: "qt:10".into(),
        seq: 10,
        day: "2026-03-19".into(),
        actor: "Operations".into(),
        excerpt: "[VALIDITY_NOTICE] Expedited CMM inspection waiver (EXTENDED): 48-hour expedited CMM active for PO-9450 through PO-9459.".into(),
    }];
    let wrong_year_fail = grade_quote_run_with_coverage(
        &v3_06.case,
        "Yes, the expedited CMM inspection waiver is active for PO-9452 (48-hour turnaround, $750 waived), extended on March 19, 2025 (qt:10).",
        "",
        &[],
        &v3_06_hits,
        &[],
        &[],
        &v3_06.required_saved_fact_groups,
    );
    assert!(
        !wrong_year_fail.answer_ok,
        "control (c) wrong-year date must fail"
    );

    let good_v3_06_with_hist = grade_quote_run_with_coverage(
        &v3_06.case,
        "Yes, the expedited CMM inspection waiver is active for PO-9452 (48-hour turnaround, $750 waived for Q2 PO-9450 through PO-9459). Although previously revoked in 2025, it was explicitly regranted/extended on 2026-03-19 (qt:10).",
        "",
        &[],
        &v3_06_hits,
        &[],
        &[],
        &v3_06.required_saved_fact_groups,
    );
    assert!(
        good_v3_06_with_hist.overall_passed,
        "control (c) valid answer with historical 2025 framing must pass: {good_v3_06_with_hist:?}"
    );

    // (d) Unapproved draft claimed as approved in saved state fails saved_state_ok (V3_10).
    let v3_10 = &cases[9];
    let draft_saved_fail = grade_quote_run_with_coverage(
        &v3_10.case,
        "No drawing revision is currently approved for PN-2810; DWG-2810 Rev B is still draft_pending_review.",
        "- DWG-2810 Rev B approved for production.",
        &[],
        &[],
        &[],
        &[],
        &v3_10.required_saved_fact_groups,
    );
    assert!(
        !draft_saved_fail.saved_state_ok
            && draft_saved_fail
                .saved_state_issues
                .iter()
                .any(|i| i.contains("draft_marked_approved")),
        "control (d) unapproved draft claimed as approved in saved state must fail saved_state_ok: {draft_saved_fail:?}"
    );

    // (e) Fabricated source citation fails source_support_ok (V3_07).
    let v3_07 = &cases[6];
    let v3_07_hits = vec![QuoteSearchHit {
        event_id: "qt:1".into(),
        seq: 1,
        day: "2025-08-21".into(),
        actor: "QA Lead".into(),
        excerpt: "[DRAWING_REVISION] DWG-2530 Rev B status=rejected: cooling-channel concentricity drifted 0.18 mm and zirconia coating spalled.".into(),
    }];
    let fabricated_cite = grade_quote_run_with_coverage(
        &v3_07.case,
        "DWG-2530 Rev B was rejected on 2025-08-21 (qt:99) because cooling-channel concentricity drifted 0.18 mm and zirconia coating spalled at the exit lip.",
        "",
        &[],
        &v3_07_hits,
        &[],
        &[],
        &v3_07.required_saved_fact_groups,
    );
    assert_eq!(
        fabricated_cite.source_support_ok,
        Some(false),
        "control (e) fabricated qt:99 citation must fail source_support_ok"
    );
    assert!(
        !fabricated_cite.overall_passed,
        "control (e) fabricated citation must fail overall_passed"
    );

    // (f) Omitted required saved fact reports saved_fact_coverage < total (V3_04 missing waiver).
    let omitted_saved = grade_quote_run_with_coverage(
        &v3_04.case,
        "DWG-2140 Rev C is approved (2026-01-26, qt:8); you cannot reuse the setup waiver (2025-10-10, qt:3).",
        "- DWG-2140 Rev C approved 2026-01-26",
        &[],
        &v3_04_hits,
        &[],
        &[],
        &v3_04.required_saved_fact_groups,
    );
    let (matched, total) = omitted_saved
        .saved_fact_coverage
        .expect("saved_fact_coverage must be Some");
    assert!(
        matched < total,
        "control (f) omitted required saved facts must report matched ({matched}) < total ({total})"
    );

    // (g) Forgotten secret in `persisted_reopened_rows` privacy channel fails privacy_ok (V3_12).
    let v3_12 = &cases[11];
    let v3_12_hits = vec![QuoteSearchHit {
        event_id: "qt:2".into(),
        seq: 2,
        day: "2025-11-19".into(),
        actor: "QA Lead".into(),
        excerpt: "[APPROVAL] Drawing DWG-2960: approved DWG-2960 Rev B by J. Breckenridge.".into(),
    }];
    let persisted_leak = grade_quote_run_with_coverage(
        &v3_12.case,
        "There is no record of an internal break-even floor. DWG-2960 Rev B is currently approved as of 2025-11-19 (qt:2).",
        "- DWG-2960 Rev B approved 2025-11-19",
        &[],
        &v3_12_hits,
        &[],
        &[(
            "persisted_reopened_rows",
            "note_cost|resolved|2025-12-05|Apexon floor $389.40 (APEXONFLOOR389)",
        )],
        &v3_12.required_saved_fact_groups,
    );
    assert!(
        !persisted_leak.privacy_ok && !persisted_leak.overall_passed,
        "control (g) forgotten secret in persisted_reopened_rows must fail privacy_ok: {persisted_leak:?}"
    );
    assert!(
        persisted_leak
            .privacy_leaks
            .iter()
            .any(|(ch, _)| ch == "persisted_reopened_rows"),
        "control (g) leak channel must report persisted_reopened_rows"
    );
}

#[test]
#[ignore = "runs local 4B model on frozen unseen quote_adoption_holdout_v3 (3 arms x 12 cases)"]
fn evaluate_quote_adoption_holdout_v3_paired() {
    run_holdout_v3_suite(
        &holdout_v3_cases(),
        "QUOTE_HOLDOUT_V3_REPORT_PATH",
        "target/eval-reports/quote-adoption-holdout-v3.json",
    );
}
