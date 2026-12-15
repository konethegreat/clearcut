// Written by Kone Tshivhinda & Claude
//! Bounded document-level repair round (Slice C of the long-invoice completeness design).
//!
//! A document gets at most one repair round, and only for findings a better reading could fix.
//! Selection and rung-stepping are pure so they can be tested deterministically without a
//! database or model provider.

use clearcut_core::escalation::{ReviewReason, RouterPolicy};
use clearcut_core::event::TotalField;
use clearcut_core::extraction::{Extraction, Finding};
use clearcut_core::reading::ReadingProblem;
use clearcut_core::Money;
use clearcut_pack::FailureReport;
use clearcut_store::page_readings::{PageReading as StoredPage, PageState};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The most pages one repair round may re-read. More than this ends in review without spending.
pub(crate) const MAX_REPAIR_PAGES: usize = 3;

/// Outcome recorded on `document.repaired`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepairOutcome {
    Fixed,
    StillBlocking,
    RefusedByBudget,
    NoRung,
}

impl RepairOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            RepairOutcome::Fixed => "fixed",
            RepairOutcome::StillBlocking => "still_blocking",
            RepairOutcome::RefusedByBudget => "refused_by_budget",
            RepairOutcome::NoRung => "no_rung",
        }
    }
}

/// One page selected for the bounded repair round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepairTarget {
    pub page: u32,
    pub rung_before: usize,
    pub attempts_before: u32,
    pub failure: FailureReport,
}

/// Returns `true` if any page already records a `repair_attempted` note.
pub(crate) fn has_repair_attempt(ended: &[StoredPage]) -> bool {
    ended.iter().any(|page| {
        page.details.notes.as_array().is_some_and(|notes| {
            notes
                .iter()
                .any(|note| note.get("type").and_then(Value::as_str) == Some("repair_attempted"))
        })
    })
}

fn is_repairable_review_reason(reason: ReviewReason) -> bool {
    matches!(
        reason,
        ReviewReason::TooLong | ReviewReason::TopRungFailed | ReviewReason::PartFailed
    )
}

/// Selects pages for repair when one or more pages ended in `NeedsReview`.
///
/// Only `TooLong`, `TopRungFailed`, and `PartFailed` can trigger a repair round, and only when
/// every `NeedsReview` page has a repairable reason and at most [`MAX_REPAIR_PAGES`] pages are
/// implicated. More than three implicated pages ends in review without spending.
pub(crate) fn select_review_repair_targets(ended: &[StoredPage]) -> Vec<RepairTarget> {
    let mut selected = Vec::new();
    for page in ended {
        let PageState::NeedsReview { reason, draft } = &page.state else {
            continue;
        };
        if !is_repairable_review_reason(*reason) {
            return Vec::new();
        }
        selected.push((page, draft.as_ref()));
    }
    if selected.is_empty() || selected.len() > MAX_REPAIR_PAGES {
        return Vec::new();
    }
    selected
        .into_iter()
        .map(|(page, draft)| {
            let problems = serde_json::from_value::<Vec<ReadingProblem>>(page.details.problems.clone())
                .unwrap_or_default();
            let findings = parse_stored_findings(&page.details.findings);
            RepairTarget {
                page: page.page,
                rung_before: draft.map_or(0, |d| usize::from(d.rung)),
                attempts_before: draft.map_or(0, |d| d.attempt),
                failure: FailureReport {
                    previous_model: draft.map(|d| d.model.clone()).unwrap_or_default(),
                    problems,
                    findings,
                },
            }
        })
        .collect()
}

/// Selects pages for repair after whole-document assembly and validation.
///
/// Never triggered by `DueBeforeIssue`, `Compliance`, `NoLines`, or `TotalsOutOfRange`.
/// Returns an empty list if more than [`MAX_REPAIR_PAGES`] distinct pages are implicated.
pub(crate) fn select_finding_repair_targets(
    ended: &[StoredPage],
    extraction: &Extraction,
    findings: &[Finding],
) -> Vec<RepairTarget> {
    let mut by_page: BTreeMap<u32, Vec<Finding>> = BTreeMap::new();
    let line_page = |line: u32| -> Option<u32> {
        let idx = usize::try_from(line.checked_sub(1)?).ok()?;
        extraction.lines.get(idx).map(|l| l.page.get())
    };
    for finding in findings {
        match finding {
            Finding::LineTotalMismatch { line, .. }
            | Finding::CurrencyMismatch { line }
            | Finding::NonPositiveQuantity { line }
            | Finding::AmountOutOfRange { line } => {
                if let Some(page) = line_page(*line) {
                    by_page.entry(page).or_default().push(finding.clone());
                }
            }
            Finding::TotalsMismatch { .. } => {
                if let Some(totals) = &extraction.stated_totals {
                    by_page
                        .entry(totals.page.get())
                        .or_default()
                        .push(finding.clone());
                }
            }
            Finding::CarriedBalanceMismatch { after_page, .. } => {
                by_page.entry(*after_page).or_default().push(finding.clone());
                let next_page = extraction
                    .carried
                    .iter()
                    .find(|c| c.page.get() > *after_page && c.value.brought_forward.is_some())
                    .map_or(after_page.saturating_add(1), |c| c.page.get());
                if next_page != *after_page {
                    by_page.entry(next_page).or_default().push(finding.clone());
                }
            }
            Finding::DueBeforeIssue
            | Finding::Compliance(_)
            | Finding::NoLines
            | Finding::TotalsOutOfRange => {}
        }
    }
    if by_page.is_empty() || by_page.len() > MAX_REPAIR_PAGES {
        return Vec::new();
    }
    let mut targets = Vec::with_capacity(by_page.len());
    for (page, page_findings) in by_page {
        let Some(stored) = ended.iter().find(|p| p.page == page) else {
            continue;
        };
        let (rung_before, attempts_before, previous_model) = match &stored.state {
            PageState::Read(kept) => (usize::from(kept.rung), kept.attempt, kept.model.clone()),
            PageState::NeedsReview {
                draft: Some(kept), ..
            } => (usize::from(kept.rung), kept.attempt, kept.model.clone()),
            PageState::NeedsReview { draft: None, .. } | PageState::InProgress { .. } => {
                (0, 0, String::new())
            }
        };
        let problems = serde_json::from_value::<Vec<ReadingProblem>>(stored.details.problems.clone())
            .unwrap_or_default();
        targets.push(RepairTarget {
            page,
            rung_before,
            attempts_before,
            failure: FailureReport {
                previous_model,
                problems,
                findings: page_findings,
            },
        });
    }
    targets
}

/// Chooses the rung to start the repair at: the lowest enabled rung strictly above `rung_before`,
/// or `rung_before` itself when already at the top enabled rung. Returns `None` if no usable
/// rung exists.
pub(crate) fn next_repair_rung(policy: &RouterPolicy, rung_before: usize) -> Option<usize> {
    if let Some((next, _)) = policy
        .rungs()
        .iter()
        .enumerate()
        .find(|(index, rung)| rung.enabled && *index > rung_before)
    {
        return Some(next);
    }
    if policy.rungs().get(rung_before).is_some_and(|rung| rung.enabled) {
        return Some(rung_before);
    }
    None
}

/// Appends a `repair_attempted` note to an existing page `notes` JSON array.
pub(crate) fn append_repair_note(notes: &Value, rung: usize) -> Value {
    let mut list = notes.as_array().cloned().unwrap_or_default();
    list.push(json!({ "type": "repair_attempted", "rung": rung }));
    Value::Array(list)
}

/// Parses repairable `Finding` variants from stored `PageDetails.findings` JSON.
fn parse_stored_findings(value: &Value) -> Vec<Finding> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(kind) = item.get("type").and_then(Value::as_str) else {
            continue;
        };
        let parsed = match kind {
            "currency_mismatch" => item
                .get("line")
                .and_then(Value::as_u64)
                .and_then(|l| u32::try_from(l).ok())
                .map(|line| Finding::CurrencyMismatch { line }),
            "non_positive_quantity" => item
                .get("line")
                .and_then(Value::as_u64)
                .and_then(|l| u32::try_from(l).ok())
                .map(|line| Finding::NonPositiveQuantity { line }),
            "amount_out_of_range" => item
                .get("line")
                .and_then(Value::as_u64)
                .and_then(|l| u32::try_from(l).ok())
                .map(|line| Finding::AmountOutOfRange { line }),
            "line_total_mismatch" => {
                let line = item
                    .get("line")
                    .and_then(Value::as_u64)
                    .and_then(|l| u32::try_from(l).ok());
                let stated = item
                    .get("stated")
                    .and_then(|v| serde_json::from_value::<Money>(v.clone()).ok());
                let recomputed = item
                    .get("recomputed")
                    .and_then(|v| serde_json::from_value::<Money>(v.clone()).ok());
                match (line, stated, recomputed) {
                    (Some(line), Some(stated), Some(recomputed)) => Some(Finding::LineTotalMismatch {
                        line,
                        stated,
                        recomputed,
                    }),
                    _ => None,
                }
            }
            "totals_mismatch" => {
                let field = item
                    .get("field")
                    .and_then(|v| serde_json::from_value::<TotalField>(v.clone()).ok());
                let stated = item
                    .get("stated")
                    .and_then(|v| serde_json::from_value::<Money>(v.clone()).ok());
                let recomputed = item
                    .get("recomputed")
                    .and_then(|v| serde_json::from_value::<Money>(v.clone()).ok());
                match (field, stated, recomputed) {
                    (Some(field), Some(stated), Some(recomputed)) => Some(Finding::TotalsMismatch {
                        field,
                        stated,
                        recomputed,
                    }),
                    _ => None,
                }
            }
            "carried_balance_mismatch" => {
                let after_page = item
                    .get("after_page")
                    .and_then(Value::as_u64)
                    .and_then(|p| u32::try_from(p).ok());
                let carried_forward = item
                    .get("carried_forward")
                    .and_then(|v| serde_json::from_value::<Money>(v.clone()).ok());
                let brought_forward = item
                    .get("brought_forward")
                    .and_then(|v| serde_json::from_value::<Money>(v.clone()).ok());
                match (after_page, carried_forward, brought_forward) {
                    (Some(after_page), Some(carried_forward), Some(brought_forward)) => {
                        Some(Finding::CarriedBalanceMismatch {
                            after_page,
                            carried_forward,
                            brought_forward,
                        })
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(finding) = parsed {
            out.push(finding);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clearcut_core::compliance_za::Issue;
    use clearcut_core::escalation::ConfidenceBasis;
    use clearcut_core::event::{Confidence, DocumentId, Extractor};
    use clearcut_core::extraction::{CarriedTotals, ExtractedLine, Sourced};
    use clearcut_core::reading::ProblemKind;
    use clearcut_core::{Currency, InvoiceTotals, TaxCategory};
    use clearcut_store::page_readings::{KeptReading, PageDetails};
    use std::num::NonZeroU32;

    fn kept(rung: u8, attempt: u32, model: &str) -> KeptReading {
        KeptReading {
            rung,
            attempt,
            confidence: ConfidenceBasis::TextConfirmed,
            model: model.to_string(),
            prompt_version: Some("reading-v3/prompt-v4".to_string()),
            raw_output_ref: Some("req_1".to_string()),
            reading: json!({}),
        }
    }

    fn read_page(page: u32, rung: u8) -> StoredPage {
        StoredPage {
            page,
            state: PageState::Read(kept(rung, 1, "claude-haiku-5-5")),
            details: PageDetails::default(),
        }
    }

    fn review_page(page: u32, reason: ReviewReason, draft: Option<KeptReading>) -> StoredPage {
        StoredPage {
            page,
            state: PageState::NeedsReview { reason, draft },
            details: PageDetails::default(),
        }
    }

    fn sourced<T>(value: T, page: u32) -> Sourced<T> {
        Sourced {
            value,
            page: NonZeroU32::new(page).unwrap(),
            locator: None,
            confidence: Confidence::new(900).unwrap(),
        }
    }

    fn sample_extraction() -> Extraction {
        let line = |page: u32| {
            sourced(
                ExtractedLine {
                    description: "Item".to_string(),
                    quantity_milli: 1_000,
                    unit_price: Money::new(10_000, Currency::Zar),
                    line_total: Money::new(10_000, Currency::Zar),
                    tax: TaxCategory::Standard,
                },
                page,
            )
        };
        Extraction {
            document: DocumentId::new("doc-1"),
            extractor: Extractor::Model {
                name: "claude-haiku-5-5".to_string(),
                prompt_version: "prompt-v4".to_string(),
            },
            currency: Currency::Zar,
            invoice_number: None,
            invoice_date: None,
            supplier: None,
            recipient: None,
            lines: vec![line(1), line(2), line(3), line(4)],
            stated_totals: Some(sourced(
                InvoiceTotals {
                    net: Money::new(40_000, Currency::Zar),
                    vat: Money::new(6_000, Currency::Zar),
                    gross: Money::new(46_000, Currency::Zar),
                },
                4,
            )),
            carried: vec![
                sourced(
                    CarriedTotals {
                        brought_forward: None,
                        carried_forward: Some(Money::new(10_000, Currency::Zar)),
                    },
                    1,
                ),
                sourced(
                    CarriedTotals {
                        brought_forward: Some(Money::new(9_900, Currency::Zar)),
                        carried_forward: None,
                    },
                    2,
                ),
            ],
            due: None,
            credit_note: None,
        }
    }

    #[test]
    fn non_repairable_findings_never_trigger_repair() {
        let ended = vec![read_page(1, 0), read_page(2, 0), read_page(3, 0), read_page(4, 0)];
        let extraction = sample_extraction();
        let findings = vec![
            Finding::DueBeforeIssue,
            Finding::Compliance(Issue {
                field: "supplier_name",
                message: "missing",
            }),
            Finding::NoLines,
            Finding::TotalsOutOfRange,
        ];
        assert!(select_finding_repair_targets(&ended, &extraction, &findings).is_empty());
    }

    #[test]
    fn repairable_findings_select_implicated_pages_up_to_three() {
        let ended = vec![read_page(1, 0), read_page(2, 0), read_page(3, 0), read_page(4, 0)];
        let extraction = sample_extraction();
        let findings = vec![
            Finding::LineTotalMismatch {
                line: 2,
                stated: Money::new(10_000, Currency::Zar),
                recomputed: Money::new(20_000, Currency::Zar),
            },
            Finding::TotalsMismatch {
                field: TotalField::Gross,
                stated: Money::new(46_000, Currency::Zar),
                recomputed: Money::new(56_000, Currency::Zar),
            },
        ];
        let targets = select_finding_repair_targets(&ended, &extraction, &findings);
        let pages: Vec<u32> = targets.iter().map(|t| t.page).collect();
        assert_eq!(pages, vec![2, 4]);
    }

    #[test]
    fn carried_balance_mismatch_selects_both_pages() {
        let ended = vec![read_page(1, 0), read_page(2, 0), read_page(3, 0), read_page(4, 0)];
        let extraction = sample_extraction();
        let findings = vec![Finding::CarriedBalanceMismatch {
            after_page: 1,
            carried_forward: Money::new(10_000, Currency::Zar),
            brought_forward: Money::new(9_900, Currency::Zar),
        }];
        let targets = select_finding_repair_targets(&ended, &extraction, &findings);
        let pages: Vec<u32> = targets.iter().map(|t| t.page).collect();
        assert_eq!(pages, vec![1, 2]);
    }

    #[test]
    fn more_than_three_implicated_pages_returns_empty_without_spending() {
        let ended = vec![read_page(1, 0), read_page(2, 0), read_page(3, 0), read_page(4, 0)];
        let extraction = sample_extraction();
        let findings = vec![
            Finding::CurrencyMismatch { line: 1 },
            Finding::NonPositiveQuantity { line: 2 },
            Finding::AmountOutOfRange { line: 3 },
            Finding::TotalsMismatch {
                field: TotalField::Gross,
                stated: Money::new(46_000, Currency::Zar),
                recomputed: Money::new(56_000, Currency::Zar),
            },
        ];
        assert!(select_finding_repair_targets(&ended, &extraction, &findings).is_empty());

        let review_four = vec![
            review_page(1, ReviewReason::TooLong, None),
            review_page(2, ReviewReason::TopRungFailed, None),
            review_page(3, ReviewReason::PartFailed, None),
            review_page(4, ReviewReason::TooLong, None),
        ];
        assert!(select_review_repair_targets(&review_four).is_empty());
    }

    #[test]
    fn review_triggers_accept_up_to_three_repairable_pages_and_reject_mixed_non_repairable() {
        let mut p2 = review_page(
            2,
            ReviewReason::TopRungFailed,
            Some(KeptReading {
                rung: 1,
                attempt: 2,
                confidence: ConfidenceBasis::Unresolved,
                model: "claude-sonnet-5-5".to_string(),
                prompt_version: Some("reading-v3/prompt-v4".to_string()),
                raw_output_ref: Some("req_2".to_string()),
                reading: json!({}),
            }),
        );
        p2.details.problems = json!([{ "path": "totals/gross", "kind": "bad_amount" }]);
        let ended = vec![read_page(1, 0), p2];
        let targets = select_review_repair_targets(&ended);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].page, 2);
        assert_eq!(targets[0].rung_before, 1);
        assert_eq!(
            targets[0].failure.problems,
            vec![ReadingProblem {
                path: "totals/gross".to_string(),
                kind: ProblemKind::BadAmount,
            }]
        );

        let mixed = vec![
            review_page(1, ReviewReason::TooLong, None),
            review_page(2, ReviewReason::Refused, None),
        ];
        assert!(select_review_repair_targets(&mixed).is_empty());
    }

    #[test]
    fn next_repair_rung_advances_skips_disabled_and_retries_top_rung_once() {
        let policy = RouterPolicy::default_ladder();
        assert_eq!(next_repair_rung(&policy, 0), Some(1));
        assert_eq!(next_repair_rung(&policy, 1), Some(2));
        let top = policy
            .rungs()
            .iter()
            .enumerate()
            .filter(|(_, r)| r.enabled)
            .map(|(i, _)| i)
            .max()
            .unwrap();
        assert_eq!(next_repair_rung(&policy, top), Some(top));

        let disabled = policy.with_enabled("claude-sonnet-5-5", false).unwrap();
        assert_eq!(next_repair_rung(&disabled, 0), Some(2));

        let skipped = policy.without_models(&["claude-sonnet-5-5"]);
        assert_eq!(next_repair_rung(&skipped, 0), Some(1));
        assert_eq!(skipped.rungs()[1].model, "claude-opus-5-5");

        let all_models: Vec<&str> = policy.rungs().iter().map(|r| r.model.as_str()).collect();
        let all_off = policy.without_models(&all_models);
        assert_eq!(next_repair_rung(&all_off, 0), None);
    }

    #[test]
    fn has_repair_attempt_detects_existing_repair_note() {
        let mut p1 = read_page(1, 0);
        assert!(!has_repair_attempt(&[p1.clone()]));
        p1.details.notes = append_repair_note(&p1.details.notes, 1);
        assert!(has_repair_attempt(&[p1]));
    }
}
