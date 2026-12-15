// Written by Kone Tshivhinda & Claude
//! The read stage (ADR-0018 step 7): the pages of a document are read by the model router,
//! one after the other, and what comes of each is stored.
//!
//! ```text
//! for each page, in order:
//!   already ended?  -> skip it (but learn from it what it established)
//!   stopped midway? -> resume it from its stored carry
//!   router.read_page_with_sink(task, budget, calls left, carry, sink)
//!     each call   -> logged to model_calls as it completes
//!     finished    -> store the reading (or the best draft), learn from it
//!     interrupted -> store the carry, stop the job (the queue retries later)
//! then the audit, the checkpoint, and the end of the job
//! ```
//!
//! **Money.** A document's spending so far is read from the call log (`model_calls`) when the
//! stage starts, so it is the same after a restart: the budget a resumed job sees is the one
//! the first run left. The month's spending is the tenant's calls since the start of the
//! calendar month in the tenant's time zone. Each call is logged **as it completes** through
//! the router's [`CallSink`], so a crash mid-page does not lose what was already billed.
//! Known limits, recorded in ADR-0018: two documents running at once do not see each other's
//! spending until it is logged (P2-12's `SpendGate` closes that).
//!
//! **What the next page is told.** Only what a page that was *read* established (its
//! currency, invoice number, supplier, whether totals were seen, how many lines): a draft
//! from a page that went to a person is not offered to the next page as fact.
//!
//! **How it ends.** When every page was read, the pages are put together, the document is
//! checked as a whole, its events are derived and stored, and an earlier document of the same
//! account that prints the same supplier, number, date and total is named in one
//! `possible_duplicate` warning (P2-08). The job ends `done` unless a check, a page or a
//! disagreement between pages sends the document to a person.

use crate::call_log::to_new_model_call;
use crate::month::month_start;
use crate::repair::{
    append_repair_note, has_repair_attempt, next_repair_rung, select_finding_repair_targets,
    select_review_repair_targets, RepairOutcome, RepairTarget,
};
use crate::{needs_review, report_failure, store_failure, transient, Models, PipelineHandler, Step, Stop};
use bytes::Bytes;
use clearcut_core::assemble::{assemble, Assembled};
use clearcut_core::cost::{BudgetCheck, Cost};
use clearcut_core::duplicate::{self, DuplicateKey, EarlierDocument};
use clearcut_core::escalation::{ConfidenceBasis, PageOutcome, ReviewReason};
use clearcut_core::event::{Confidence, Event};
use clearcut_core::extraction::{derive_events, Derived, Extraction};
use clearcut_core::jobs::{FailureKind, Progress};
use clearcut_core::page_read::{PageRead, ROUTING_VERSION};
use clearcut_core::reading::{ConversionContext, PageReading};
use clearcut_docproc::DocumentProcessor;
use clearcut_jobs::{Failure, Finished, JobContext};
use clearcut_objects::ObjectStore;
use clearcut_pack::DocumentContext;
use clearcut_provider::ModelProvider;
use clearcut_router::parts::EXTRA_CALLS_PER_PART;
use clearcut_router::{
    CallRecord, CallSink, CallSinkError, Carry, PageResult, PageRun, PageTask, PartsEvidence, Router,
};
use clearcut_store::page_readings::{
    coverage_from_pages, Coverage, KeptReading, PageDetails, PageReading as StoredPage, PageState,
};
use clearcut_store::{AuditEntry, DocId, Job, Store, TenantId};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use time::OffsetDateTime;
use uuid::Uuid;

/// The name saved in the checkpoint once every page has ended.
pub const READ_STAGE: &str = "read";

/// What earlier pages of the document established.
#[derive(Default)]
struct Established {
    context: DocumentContext,
}

impl Established {
    /// Learns from a page that was read.
    fn absorb(&mut self, extraction: &Extraction) {
        let context = &mut self.context;
        context.currency.get_or_insert(extraction.currency);
        if context.invoice_number.is_none() {
            context.invoice_number = extraction
                .invoice_number
                .as_ref()
                .map(|number| number.value.clone());
        }
        if context.supplier_name.is_none() {
            context.supplier_name = extraction
                .supplier
                .as_ref()
                .map(|supplier| supplier.value.name.clone());
        }
        context.totals_seen |= extraction.stated_totals.is_some();
        let lines = u32::try_from(extraction.lines.len()).unwrap_or(u32::MAX);
        context.lines_read = context.lines_read.saturating_add(lines);
    }
}

/// How the stage went through the pages, for the audit and the end of the job.
#[derive(Default)]
struct Tally {
    read: u32,
    review: u32,
    review_reasons: BTreeMap<&'static str, u32>,
    rungs: BTreeMap<usize, u32>,
}

impl Tally {
    fn add(&mut self, state: &PageState) {
        match state {
            PageState::Read(kept) => {
                self.read += 1;
                *self.rungs.entry(usize::from(kept.rung)).or_default() += 1;
            }
            PageState::NeedsReview { reason, .. } => {
                self.review += 1;
                *self.review_reasons.entry(reason.as_str()).or_default() += 1;
            }
            PageState::InProgress { .. } => {}
        }
    }
}

fn tally_pages(ended: &[StoredPage]) -> Tally {
    let mut all = Tally::default();
    for page in ended {
        all.add(&page.state);
    }
    all
}

#[derive(Default)]
struct RepairAudit {
    pages: Vec<u32>,
    rungs_before: Vec<usize>,
    rungs_after: Vec<Option<usize>>,
    cost: Cost,
    any_ran: bool,
    any_budget_refusal: bool,
    any_no_rung: bool,
}

fn page_state_from_result(result: &PageResult) -> Step<PageState> {
    let kept = |basis: ConfidenceBasis| -> Option<KeptReading> {
        let (reading, origin) = (result.reading.clone()?, result.reading_from.clone()?);
        Some(KeptReading {
            rung: u8::try_from(origin.rung).unwrap_or(u8::MAX),
            attempt: origin.attempt,
            confidence: basis,
            model: origin.model,
            prompt_version: origin.prompt_version,
            raw_output_ref: origin.raw_output_ref,
            reading,
        })
    };
    match &result.outcome {
        PageOutcome::Read { confidence, .. } => match kept(*confidence) {
            Some(kept) => Ok(PageState::Read(kept)),
            None => Err(needs_review("the router's result for a page was incomplete")),
        },
        PageOutcome::NeedsReview { reason, .. } => Ok(PageState::NeedsReview {
            reason: *reason,
            draft: kept(ConfidenceBasis::Unresolved),
        }),
    }
}

/// The notes a page carries: what the router said, what it dropped, and how it was split.
pub(crate) fn page_notes(
    outcome: &PageOutcome,
    text_dropped_bytes: usize,
    parts: Option<&PartsEvidence>,
) -> Value {
    let mut notes = match outcome {
        PageOutcome::Read { notes, .. } => serde_json::to_value(notes).unwrap_or_else(|_| json!([])),
        PageOutcome::NeedsReview { .. } => json!([]),
    };
    if text_dropped_bytes > 0 {
        if let Some(list) = notes.as_array_mut() {
            list.push(json!({ "type": "text_dropped", "bytes": text_dropped_bytes }));
        }
    }
    if let Some(parts) = parts {
        if let Some(list) = notes.as_array_mut() {
            list.extend(parts_notes(parts));
        }
    }
    notes
}

/// What a split page says about itself: the plan, the seams and a part that failed.
pub(crate) fn parts_notes(parts: &PartsEvidence) -> Vec<Value> {
    let mut notes = vec![json!({
        "type": "parts",
        "planned": parts.planned,
        "read": parts.read,
        "seams": parts.seams,
        "seam_uncertain": parts.seam_uncertain,
    })];
    if let Some(failed) = &parts.failed {
        notes.push(json!({
            "type": "part_failed",
            "part": failed.part,
            "reason": failed.reason.as_str(),
        }));
    }
    notes
}

/// The extra calls a split into `planned` parts was given.
fn extras_for(planned: u32) -> u32 {
    planned.saturating_sub(1).saturating_mul(EXTRA_CALLS_PER_PART)
}

/// How many calls a page needed because it was split, from its stored notes.
pub(crate) fn part_extras(notes: &Value) -> u32 {
    let planned = notes
        .as_array()
        .and_then(|notes| {
            notes
                .iter()
                .find(|note| note.get("type").and_then(Value::as_str) == Some("parts"))
        })
        .and_then(|note| note.get("planned"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    // A page has at most `u8::MAX` parts, so a larger stored number is damage.
    let planned = u8::try_from(planned).unwrap_or(u8::MAX);
    extras_for(u32::from(planned))
}

/// The extra calls a finished page's own evidence says it was given.
fn parts_extra(parts: &PartsEvidence) -> u32 {
    extras_for(u32::from(parts.planned))
}

/// The allowance after a page has ended: its calls are spent, and the extra calls its
/// split was given pass to the pages after it.
pub(crate) fn allowance_after(calls_left: u32, spent_calls: u32, parts: Option<&PartsEvidence>) -> u32 {
    calls_left
        .saturating_sub(spent_calls)
        .saturating_add(parts.map_or(0, parts_extra))
}

/// How many pages of a document were read from their picture because their text was too large.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn text_dropped_pages(ended: &[StoredPage]) -> u32 {
    coverage_from_pages(ended).pages_text_dropped
}

/// Logs each call to `model_calls` as soon as the router completes it.
struct StoreCallSink<'a> {
    store: &'a Store,
    tenant: TenantId,
    job: Uuid,
    document: DocId,
    page: u32,
}

impl CallSink for StoreCallSink<'_> {
    async fn record_call(&self, record: &CallRecord) -> Result<(), CallSinkError> {
        let row = to_new_model_call(Some(self.job), self.document, self.page, record);
        self.store
            .record_model_calls(self.tenant, &[row])
            .await
            .map_err(|error| match error {
                clearcut_store::Error::DocumentNotFound => CallSinkError {
                    failure: FailureKind::NeedsReview,
                    message: "the document was not found".to_string(),
                },
                other => {
                    tracing::warn!(error = %other, "the database refused a request to log a model call");
                    CallSinkError {
                        failure: FailureKind::Transient,
                        message: "the database could not complete the request".to_string(),
                    }
                }
            })
    }
}

impl<O: ObjectStore + 'static, P: DocumentProcessor, M: ModelProvider> PipelineHandler<O, P, M> {
    /// Reads every page of the analysed document with the model router.
    pub(crate) async fn read_pages(
        &self,
        ctx: &JobContext,
        job: &Job,
        bytes: &Bytes,
        models: &Models<M>,
    ) -> Step<Finished> {
        let (tenant, document) = (job.tenant, job.document);
        let reads = self
            .store
            .load_page_reads(tenant, document)
            .await
            .map_err(|e| store_failure(&e))?;
        let pages = u32::try_from(reads.len()).unwrap_or(u32::MAX);
        if pages == 0 {
            return Err(needs_review("the document has no pages"));
        }
        let stored = self
            .store
            .load_page_readings(tenant, document)
            .await
            .map_err(|e| store_failure(&e))?;

        let mut established = Established::default();
        self.replay(document, &reads, &stored, &mut established);

        let mut budget = self.budget_for(tenant, document, pages, models).await?;
        // A page read in parts is given extra calls. Only pages that have ended are counted
        // here: the router gives the page it is reading its own extra, once it has planned it.
        let extra: u32 = stored
            .iter()
            .filter(|page| !matches!(page.state, PageState::InProgress { .. }))
            .map(|page| part_extras(&page.details.notes))
            .fold(0, u32::saturating_add);
        let mut calls_left = self.calls_left(tenant, document, pages, models, extra).await?;
        let mut unavailable: Vec<String> = Vec::new();
        self.progress(ctx, 0, pages, "reading the pages").await?;

        for (index, read) in reads.iter().enumerate() {
            let page = read.page();
            let existing = stored.iter().find(|stored| stored.page == page);
            if existing.is_some_and(|stored| !matches!(stored.state, PageState::InProgress { .. })) {
                continue;
            }
            let carry = existing.and_then(|stored| match &stored.state {
                PageState::InProgress { carry } => serde_json::from_value::<Carry>(carry.clone()).ok(),
                _ => None,
            });
            let task = self.task(job, bytes, read, pages, &established)?;
            let mut config = models.settings.router.clone();
            if !unavailable.is_empty() {
                let names: Vec<&str> = unavailable.iter().map(String::as_str).collect();
                config.policy = config.policy.without_models(&names);
            }
            let router = Router::new(models.provider.clone(), self.worker.clone(), config);
            let sink = StoreCallSink {
                store: &self.store,
                tenant,
                job: job.id,
                document,
                page,
            };
            match router
                .read_page_with_sink(&task, &mut budget, calls_left, carry, &sink)
                .await
            {
                PageRun::Finished(result) => {
                    let state = self.save_finished(tenant, document, page, &result).await?;
                    if let (PageState::Read(_), Some(extraction)) = (&state, &result.extraction) {
                        established.absorb(extraction);
                    }
                    // Now that the page has ended, its calls are spent and the pages after it
                    // may use the extra its split was given. The router gave the page itself
                    // its extra while reading it.
                    calls_left = allowance_after(calls_left, counted_calls(&result), result.parts.as_ref());
                    for model in &result.unavailable_models {
                        if !unavailable.contains(model) {
                            unavailable.push(model.clone());
                        }
                    }
                }
                PageRun::Interrupted(interruption) => {
                    // Calls made before the interruption were already logged per call via `sink`.
                    // Keeps the page where it stopped. If the carry cannot be stored the page
                    // is simply read again from the start next time.
                    let details = match &interruption.parts {
                        Some(parts) => PageDetails {
                            notes: Value::Array(parts_notes(parts)),
                            ..PageDetails::default()
                        },
                        None => PageDetails::default(),
                    };
                    if let Ok(carry) = serde_json::to_value(&interruption.carry) {
                        let saved = self
                            .store
                            .save_page_reading(
                                tenant,
                                document,
                                page,
                                &PageState::InProgress { carry },
                                &details,
                            )
                            .await;
                        if let Err(error) = saved {
                            tracing::warn!(%error, "the carry of an interrupted page could not be stored");
                        }
                    }
                    if interruption.key_rejected {
                        self.key_was_rejected(tenant).await;
                    }
                    return Err(Stop::Failed(Failure {
                        kind: interruption.failure,
                        message: interruption.message,
                        // What the provider asked for (a spend cap resets at a known time), when it said.
                        retry_after: interruption.retry_after,
                    }));
                }
            }
            let done = u32::try_from(index + 1).unwrap_or(pages);
            self.progress(ctx, done, pages, "reading the pages").await?;
        }

        self.finish_reading(
            ctx,
            job,
            bytes,
            &reads,
            models,
            &mut budget,
            &mut calls_left,
            &mut unavailable,
        )
        .await
    }

    /// Learns from the pages that ended in an earlier run, in page order.
    fn replay(
        &self,
        document: DocId,
        reads: &[PageRead],
        stored: &[StoredPage],
        established: &mut Established,
    ) {
        for read in reads {
            let Some(page) = stored.iter().find(|stored| stored.page == read.page()) else {
                continue;
            };
            if let PageState::Read(kept) = &page.state {
                if let Some(extraction) = convert_stored(document, read.page(), kept, established) {
                    established.absorb(&extraction);
                }
            }
        }
    }

    /// The document's budget as it stands: its cap, what the month has spent and what this
    /// document has spent already.
    async fn budget_for(
        &self,
        tenant: TenantId,
        document: DocId,
        pages: u32,
        models: &Models<M>,
    ) -> Step<BudgetCheck> {
        let settings = &models.settings;
        let since = month_start(OffsetDateTime::now_utc(), settings.month_offset);
        let month = self
            .store
            .spend_since(tenant, since)
            .await
            .map_err(|e| store_failure(&e))?;
        let document_spend = self
            .store
            .document_spend(tenant, document)
            .await
            .map_err(|e| store_failure(&e))?;
        // The month's total already holds this document's earlier calls, which the check adds
        // again as the document's own: take them out of the month first. (Calls of a month
        // ago would make this take out too much, which only makes the check stricter.)
        let mut budget = BudgetCheck::new(&settings.budget, pages, month.saturating_sub(document_spend.cost));
        budget.record(document_spend.cost);
        Ok(budget)
    }

    /// How many calls the document may still make, including what its split pages were given.
    async fn calls_left(
        &self,
        tenant: TenantId,
        document: DocId,
        pages: u32,
        models: &Models<M>,
        extra: u32,
    ) -> Step<u32> {
        let used = self
            .store
            .document_spend(tenant, document)
            .await
            .map_err(|e| store_failure(&e))?
            .calls;
        Ok(models
            .settings
            .router
            .policy
            .document_call_cap(pages)
            .saturating_add(extra)
            .saturating_sub(used))
    }

    fn task(
        &self,
        job: &Job,
        bytes: &Bytes,
        read: &PageRead,
        pages: u32,
        established: &Established,
    ) -> Step<PageTask> {
        let number = |value: u32| NonZeroU32::new(value).ok_or_else(|| transient("a page number was zero"));
        Ok(PageTask {
            tenant: job.tenant.0,
            job: Some(job.id),
            document_uuid: job.document.0,
            document: job.document.as_core_id(),
            file: bytes.clone(),
            page: number(read.page())?,
            of: number(pages)?,
            route: read.route(),
            text_source: read.text_source(),
            context: established.context.clone(),
            currency_known: established.context.currency,
        })
    }

    /// Stores how a finished page ended (its calls were already logged per call). Returns what was stored.
    async fn save_finished(
        &self,
        tenant: TenantId,
        document: DocId,
        page: u32,
        result: &PageResult,
    ) -> Step<PageState> {
        let state = page_state_from_result(result)?;
        let notes = page_notes(&result.outcome, result.text_dropped_bytes, result.parts.as_ref());
        let details = PageDetails {
            problems: serde_json::to_value(&result.problems).unwrap_or_else(|_| json!([])),
            findings: serde_json::to_value(&result.findings).unwrap_or_else(|_| json!([])),
            notes,
            unconfirmed: result.unconfirmed.clone(),
            injection_suspected: result.injection_suspected.clone(),
        };
        self.store
            .save_page_reading(tenant, document, page, &state, &details)
            .await
            .map_err(|e| store_failure(&e))?;
        Ok(state)
    }

    /// Audits the reading, runs at most one bounded repair round if triggered, saves the
    /// checkpoint, and ends the job.
    #[allow(clippy::too_many_arguments)]
    async fn finish_reading(
        &self,
        ctx: &JobContext,
        job: &Job,
        bytes: &Bytes,
        reads: &[PageRead],
        models: &Models<M>,
        budget: &mut BudgetCheck,
        calls_left: &mut u32,
        unavailable: &mut Vec<String>,
    ) -> Step<Finished> {
        let (tenant, document) = (job.tenant, job.document);
        let pages = u32::try_from(reads.len()).unwrap_or(u32::MAX);
        // Every page has ended; this run may have ended some of them, so count them all again.
        let mut ended = self
            .store
            .load_page_readings(tenant, document)
            .await
            .map_err(|e| store_failure(&e))?;
        let mut all = tally_pages(&ended);
        if u32::try_from(ended.len()) != Ok(pages) || all.read + all.review != pages {
            return Err(transient("not every page has ended"));
        }

        let already_repaired = has_repair_attempt(&ended);
        let mut repair_audit: Option<RepairAudit> = None;

        if all.review > 0 && !already_repaired {
            let targets = select_review_repair_targets(&ended);
            if !targets.is_empty() {
                let round = self
                    .run_repair_round(
                        job,
                        bytes,
                        reads,
                        models,
                        &ended,
                        &targets,
                        budget,
                        calls_left,
                        unavailable,
                    )
                    .await?;
                repair_audit = Some(round);
                ended = self
                    .store
                    .load_page_readings(tenant, document)
                    .await
                    .map_err(|e| store_failure(&e))?;
                all = tally_pages(&ended);
            }
        }

        // A document whose pages were all read is put together, checked and turned into events.
        let completion = if all.review == 0 {
            let (assembled, derived) = self.assemble_and_validate(tenant, document, &ended).await?;
            if !already_repaired && repair_audit.is_none() {
                let targets = select_finding_repair_targets(
                    &ended,
                    &assembled.extraction,
                    &derived.validation.findings,
                );
                if !targets.is_empty() {
                    let round = self
                        .run_repair_round(
                            job,
                            bytes,
                            reads,
                            models,
                            &ended,
                            &targets,
                            budget,
                            calls_left,
                            unavailable,
                        )
                        .await?;
                    repair_audit = Some(round);
                    ended = self
                        .store
                        .load_page_readings(tenant, document)
                        .await
                        .map_err(|e| store_failure(&e))?;
                    all = tally_pages(&ended);
                    if all.review == 0 {
                        let (assembled2, derived2) =
                            self.assemble_and_validate(tenant, document, &ended).await?;
                        Some(
                            self.append_completion_events(tenant, document, &ended, assembled2, derived2)
                                .await?,
                        )
                    } else {
                        None
                    }
                } else {
                    Some(
                        self.append_completion_events(tenant, document, &ended, assembled, derived)
                            .await?,
                    )
                }
            } else {
                Some(
                    self.append_completion_events(tenant, document, &ended, assembled, derived)
                        .await?,
                )
            }
        } else {
            None
        };

        if let Some(round) = repair_audit {
            let outcome = if !round.any_ran && round.any_budget_refusal {
                RepairOutcome::RefusedByBudget
            } else if !round.any_ran && round.any_no_rung {
                RepairOutcome::NoRung
            } else if completion.as_ref().is_some_and(Completion::is_done) {
                RepairOutcome::Fixed
            } else {
                RepairOutcome::StillBlocking
            };
            self.store
                .record_audit(
                    tenant,
                    &AuditEntry {
                        actor: json!({ "type": "system" }),
                        action: "document.repaired".to_string(),
                        subject_type: "document".to_string(),
                        subject_id: document.0.to_string(),
                        detail: json!({
                            "pages": round.pages,
                            "rungs_before": round.rungs_before,
                            "rungs_after": round.rungs_after,
                            "cost_rand_cents": round.cost.rand_cents_ceil(),
                            "outcome": outcome.as_str(),
                        }),
                    },
                )
                .await
                .map_err(|e| store_failure(&e))?;
        }

        let first_end = ctx
            .checkpoint()
            .and_then(|saved| (saved.get("stage").and_then(Value::as_str) == Some(READ_STAGE)).then_some(()));
        if first_end.is_none() {
            let spend = self
                .store
                .document_spend(tenant, document)
                .await
                .map_err(|e| store_failure(&e))?;
            let coverage = coverage_from_pages(&ended);
            self.store
                .record_audit(
                    tenant,
                    &AuditEntry {
                        actor: json!({ "type": "system" }),
                        action: "document.read".to_string(),
                        subject_type: "document".to_string(),
                        subject_id: document.0.to_string(),
                        detail: audit_detail(
                            pages,
                            &all,
                            spend.calls,
                            spend.cost,
                            &coverage,
                            completion.as_ref(),
                        ),
                    },
                )
                .await
                .map_err(|e| store_failure(&e))?;
            let done =
                Progress::new(pages, Some(pages)).map_err(|_| transient("progress was out of range"))?;
            let checkpoint = json!({ "stage": READ_STAGE, "pages": pages, "rules": ROUTING_VERSION });
            ctx.report(done, Some("read"), Some(checkpoint))
                .await
                .map_err(|e| report_failure(&e))?;
        }
        Ok(match completion {
            None => Finished::NeedsReview(format!("{} of {} pages need review", all.review, pages)),
            Some(completion) if completion.is_done() => Finished::Succeeded,
            Some(completion) => Finished::NeedsReview(completion.reason()),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_repair_round(
        &self,
        job: &Job,
        bytes: &Bytes,
        reads: &[PageRead],
        models: &Models<M>,
        ended: &[StoredPage],
        targets: &[RepairTarget],
        budget: &mut BudgetCheck,
        calls_left: &mut u32,
        unavailable: &mut Vec<String>,
    ) -> Step<RepairAudit> {
        let (tenant, document) = (job.tenant, job.document);
        let pages = u32::try_from(reads.len()).unwrap_or(u32::MAX);
        let mut audit = RepairAudit::default();

        for target in targets {
            let Some(read) = reads.iter().find(|r| r.page() == target.page) else {
                continue;
            };
            let existing = ended.iter().find(|p| p.page == target.page);

            let (mut rung_before, mut attempts_before) = (target.rung_before, target.attempts_before);
            if let Some((rung, attempt)) = self
                .store
                .last_page_call(tenant, document, target.page)
                .await
                .map_err(|e| store_failure(&e))?
            {
                rung_before = usize::from(rung);
                attempts_before = attempt;
            }

            let mut config = models.settings.router.clone();
            if !unavailable.is_empty() {
                let names: Vec<&str> = unavailable.iter().map(String::as_str).collect();
                config.policy = config.policy.without_models(&names);
            }

            let Some(start_rung) = next_repair_rung(&config.policy, rung_before) else {
                audit.any_no_rung = true;
                audit.pages.push(target.page);
                audit.rungs_before.push(rung_before);
                audit.rungs_after.push(None);
                continue;
            };

            let mut established = Established::default();
            let prefix: Vec<PageRead> = reads.iter().filter(|r| r.page() < target.page).cloned().collect();
            self.replay(document, &prefix, ended, &mut established);

            let task = self.task(job, bytes, read, pages, &established)?;
            let router = Router::new(models.provider.clone(), self.worker.clone(), config);
            let sink = StoreCallSink {
                store: &self.store,
                tenant,
                job: job.id,
                document,
                page: target.page,
            };

            match router
                .repair_page_with_sink(
                    &task,
                    start_rung,
                    attempts_before,
                    &target.failure,
                    budget,
                    *calls_left,
                    &sink,
                )
                .await
            {
                PageRun::Finished(result) => {
                    *calls_left = allowance_after(*calls_left, counted_calls(&result), result.parts.as_ref());
                    audit.cost = audit.cost.saturating_add(result.spent);
                    for model in &result.unavailable_models {
                        if !unavailable.contains(model) {
                            unavailable.push(model.clone());
                        }
                    }

                    if result.budget_stop.is_some()
                        || matches!(
                            result.outcome,
                            PageOutcome::NeedsReview {
                                reason: ReviewReason::Budget,
                                ..
                            }
                        )
                    {
                        audit.any_budget_refusal = true;
                        audit.pages.push(target.page);
                        audit.rungs_before.push(rung_before);
                        audit.rungs_after.push(None);
                        continue;
                    }
                    if matches!(
                        result.outcome,
                        PageOutcome::NeedsReview {
                            reason: ReviewReason::NoRungAvailable,
                            ..
                        }
                    ) {
                        audit.any_no_rung = true;
                        audit.pages.push(target.page);
                        audit.rungs_before.push(rung_before);
                        audit.rungs_after.push(None);
                        continue;
                    }

                    audit.any_ran = true;
                    let rung_used = result.reading_from.as_ref().map_or(start_rung, |o| o.rung);
                    audit.pages.push(target.page);
                    audit.rungs_before.push(rung_before);
                    audit.rungs_after.push(Some(rung_used));

                    let existing_notes = existing
                        .map(|p| p.details.notes.clone())
                        .unwrap_or_else(|| json!([]));
                    let state = page_state_from_result(&result)?;
                    let details = PageDetails {
                        problems: serde_json::to_value(&result.problems).unwrap_or_else(|_| json!([])),
                        findings: serde_json::to_value(&result.findings).unwrap_or_else(|_| json!([])),
                        notes: append_repair_note(&existing_notes, rung_used),
                        unconfirmed: result.unconfirmed.clone(),
                        injection_suspected: result.injection_suspected.clone(),
                    };
                    self.store
                        .replace_page_reading(tenant, document, target.page, &state, &details)
                        .await
                        .map_err(|e| store_failure(&e))?;
                }
                PageRun::Interrupted(interruption) => {
                    if interruption.key_rejected {
                        self.key_was_rejected(tenant).await;
                    }
                    return Err(Stop::Failed(Failure {
                        kind: interruption.failure,
                        message: interruption.message,
                        retry_after: interruption.retry_after,
                    }));
                }
            }
        }

        Ok(audit)
    }

    async fn assemble_and_validate(
        &self,
        tenant: TenantId,
        document: DocId,
        ended: &[StoredPage],
    ) -> Step<(Assembled, Derived)> {
        let mut established = Established::default();
        let mut extractions = Vec::new();
        for page in ended {
            let PageState::Read(kept) = &page.state else {
                return Err(transient("a page that was read is missing"));
            };
            let extraction = convert_stored(document, page.page, kept, &established)
                .ok_or_else(|| needs_review("a stored reading could not be read back"))?;
            established.absorb(&extraction);
            extractions.push(extraction);
        }
        let assembled =
            assemble(&extractions).map_err(|_| needs_review("the pages could not be put together"))?;
        let earlier = self
            .store
            .load_events(tenant, document)
            .await
            .map_err(|e| store_failure(&e))?;
        let derived = derive_events(&assembled.extraction, NonZeroU32::MIN, &earlier)
            .map_err(|_| needs_review("events could not be made from the reading"))?;
        Ok((assembled, derived))
    }

    async fn append_completion_events(
        &self,
        tenant: TenantId,
        document: DocId,
        ended: &[StoredPage],
        assembled: Assembled,
        derived: Derived,
    ) -> Step<Completion> {
        let earlier = self
            .store
            .load_events(tenant, document)
            .await
            .map_err(|e| store_failure(&e))?;
        let mut events = derived.events;
        if let Some(duplicate) = self
            .possible_duplicate(tenant, document, &assembled.extraction, &earlier)
            .await?
        {
            events.push(duplicate);
        }
        let event_count = events.len();
        match self.store.append_events(tenant, document, &events).await {
            Ok(()) => {}
            Err(clearcut_store::Error::EventIdConflict(_)) => {
                return Err(needs_review(
                    "events from an earlier reading of this document already exist",
                ));
            }
            Err(error) => return Err(store_failure(&error)),
        }
        Ok(Completion {
            events: event_count,
            injection_pages: ended
                .iter()
                .filter(|page| !page.details.injection_suspected.is_empty())
                .count(),
            unconfirmed_pages: ended
                .iter()
                .filter(|page| !page.details.unconfirmed.is_empty())
                .count(),
            blocking: derived
                .validation
                .findings
                .iter()
                .filter(|f| f.is_blocking())
                .count(),
            conflicts: assembled.conflicts.iter().map(|c| c.as_str()).collect(),
        })
    }

    /// One `possible_duplicate` warning event when an earlier document of this account prints
    /// the same supplier, invoice number, invoice date and gross total (P2-08, LAUNCH item 6b).
    ///
    /// The rule is in [`clearcut_core::duplicate`]; this only fetches the candidates (earlier
    /// documents of the account that state the same invoice number, oldest first) and records
    /// the finding. A missing fact or no match records nothing; a lookup that fails is logged
    /// and the document finishes without the warning (it is advisory, so it never loses the
    /// events that were read). A document read again keeps the warning it already has: that
    /// warning is about what the earlier document said when it was read, and a second one could
    /// not be appended under the same id without conflicting.
    async fn possible_duplicate(
        &self,
        tenant: TenantId,
        document: DocId,
        extraction: &Extraction,
        earlier: &[Event],
    ) -> Step<Option<Event>> {
        if duplicate::already_flagged(earlier) {
            return Ok(None);
        }
        let Some(key) = DuplicateKey::of_extraction(extraction) else {
            return Ok(None);
        };
        // Advisory only: if the lookup fails, the document is finished without a warning rather
        // than losing the events it did read. A failed lookup is logged, never dropped silently.
        let candidates = match self
            .store
            .earlier_documents_with_invoice_number(tenant, document, &key.invoice_number)
            .await
        {
            Ok(candidates) => candidates,
            Err(error) => {
                tracing::warn!(error = %error, "the duplicate lookup failed; finishing without it");
                return Ok(None);
            }
        };
        let earlier_documents: Vec<EarlierDocument> = candidates
            .iter()
            .filter_map(|(candidate, events)| EarlierDocument::read(&candidate.as_core_id(), events))
            .collect();
        let Some(matching) = duplicate::find(&key, &earlier_documents) else {
            return Ok(None);
        };
        let current = document.as_core_id();
        duplicate::possible_duplicate_event(&current, NonZeroU32::MIN, &key, matching)
            .map(Some)
            .map_err(|_| needs_review("a duplicate warning could not be made"))
    }
}

/// What came of putting a document's pages together.
struct Completion {
    events: usize,
    /// Pages whose text tried to give the model orders (flagged, never obeyed, and a person
    /// looks before the document is called done).
    injection_pages: usize,
    /// Pages with a figure the page's own text did not show (a text layer that may lie, or an
    /// invented figure): a person looks too.
    unconfirmed_pages: usize,
    /// How many of the checks' findings stop the document being called done.
    blocking: usize,
    /// What the pages printed differently, by fixed name.
    conflicts: Vec<&'static str>,
}

impl Completion {
    fn is_done(&self) -> bool {
        self.blocking == 0
            && self.conflicts.is_empty()
            && self.injection_pages == 0
            && self.unconfirmed_pages == 0
    }

    /// Why the document goes to a person. Counts and fixed names only.
    fn reason(&self) -> String {
        if !self.conflicts.is_empty() {
            format!("the pages disagree about: {}", self.conflicts.join(", "))
        } else if self.blocking > 0 {
            format!(
                "the checks found {} problem(s) in the whole document; the events say which",
                self.blocking
            )
        } else if self.injection_pages > 0 {
            format!(
                "{} page(s) contain text that tries to give orders to the reader; it was not obeyed",
                self.injection_pages
            )
        } else {
            format!(
                "{} page(s) have figures that the page's own text does not show",
                self.unconfirmed_pages
            )
        }
    }
}

/// Counts and fixed names only: nothing from the document.
fn audit_detail(
    pages: u32,
    tally: &Tally,
    calls: u32,
    cost: Cost,
    coverage: &Coverage,
    completion: Option<&Completion>,
) -> Value {
    let reasons: BTreeMap<&str, u32> = tally.review_reasons.clone();
    let rungs: BTreeMap<String, u32> = tally
        .rungs
        .iter()
        .map(|(rung, count)| (rung.to_string(), *count))
        .collect();
    json!({
        "pages": pages,
        "read": tally.read,
        "needs_review": tally.review,
        "review_reasons": reasons,
        "calls": calls,
        "cost_rand_cents": cost.rand_cents_ceil(),
        "rungs": rungs,
        "events": completion.map_or(0, |c| c.events),
        "blocking_findings": completion.map_or(0, |c| c.blocking),
        "pages_with_orders_in_the_text": completion.map_or(0, |c| c.injection_pages),
        "pages_with_unconfirmed_figures": completion.map_or(0, |c| c.unconfirmed_pages),
        "pages_banded": coverage.pages_banded,
        "parts_planned": coverage.parts_planned,
        "parts_read": coverage.parts_read,
        "parts_failed": coverage.parts_failed,
        "pages_text_dropped": coverage.pages_text_dropped,
        "pages_seam_uncertain": coverage.pages_seam_uncertain,
        "repair_rounds": coverage.repair_rounds,
        "repair_outcome": coverage.repair_outcome,
        "conflicts": completion.map(|c| c.conflicts.clone()).unwrap_or_default(),
        "outcome": match completion {
            Some(c) if c.is_done() => "done",
            _ => "needs_review",
        },
        "rules": ROUTING_VERSION,
    })
}

/// The calls of a page that count against the document's allowance: the ones the state machine
/// counted (not one refused before it was sent, nor one the service did not answer).
fn counted_calls(result: &PageResult) -> u32 {
    use clearcut_router::CallLabel;
    let counted = result
        .calls
        .iter()
        .filter(|record| !matches!(record.label, CallLabel::NotSent(_) | CallLabel::Interrupted(_)))
        .count();
    u32::try_from(counted).unwrap_or(u32::MAX)
}

/// A stored reading converted again, to learn what it established.
fn convert_stored(
    document: DocId,
    page: u32,
    kept: &KeptReading,
    established: &Established,
) -> Option<Extraction> {
    // A reading stored before the carried figures existed is still read (ADR-0022); it is
    // labelled with the version it was written under, not with today's.
    let stored = PageReading::from_stored_value(kept.reading.clone()).ok()?;
    let legacy = stored.legacy;
    let reading = stored.reading;
    let context = ConversionContext {
        document: document.as_core_id(),
        page: NonZeroU32::new(page)?,
        // A page a person confirmed keeps who they were where the model's name would be.
        extractor: if kept.confidence == ConfidenceBasis::PersonConfirmed {
            clearcut_core::event::Extractor::Human {
                user: kept.model.clone(),
            }
        } else {
            clearcut_core::event::Extractor::Model {
                name: kept.model.clone(),
                prompt_version: kept.prompt_version.clone().unwrap_or_else(|| {
                    if legacy {
                        clearcut_core::reading::LEGACY_PROMPT_VERSION.to_string()
                    } else {
                        clearcut_pack::prompt_version()
                    }
                }),
            }
        },
        confidence: Confidence::new(kept.confidence.per_mille()).ok()?,
        currency_known: established.context.currency,
        tax_profile: clearcut_core::ZA_VAT,
    };
    reading
        .into_extraction(&context)
        .ok()
        .map(|conversion| conversion.extraction)
}
