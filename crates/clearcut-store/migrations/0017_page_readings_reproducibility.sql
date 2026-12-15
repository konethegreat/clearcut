-- Store prompt version and raw output reference per reading (P3-09) for audit
-- reproducibility. Both columns are nullable so pre-0017 rows and human confirmations
-- remain valid without backfilling synthetic values. Run as the owner role.

alter table page_readings
    add column prompt_version text check (char_length(prompt_version) between 1 and 64),
    add column raw_output_ref text check (char_length(raw_output_ref) between 1 and 255);

alter table page_readings drop constraint page_readings_check;
alter table page_readings add constraint page_readings_check check (
    (state = 'in_progress' and carry is not null and review_reason is null and reading is null
        and rung is null and attempt is null and confidence_basis is null and model is null
        and prompt_version is null and raw_output_ref is null)
    or (state = 'read' and carry is null and review_reason is null and reading is not null
        and rung is not null and attempt is not null and model is not null
        and confidence_basis in ('text_confirmed', 'arithmetic_only', 'person_confirmed'))
    or (state = 'needs_review' and carry is null and review_reason is not null
        and ((reading is null and rung is null and attempt is null and confidence_basis is null
              and model is null and prompt_version is null and raw_output_ref is null)
          or (reading is not null and rung is not null and attempt is not null and model is not null
              and confidence_basis = 'unresolved')))
);
