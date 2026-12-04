-- Written by Kone Tshivhinda & Claude
-- Slice C: bounded document-level repair calls are logged with `call_kind = 'repair'`.
-- This only widens the check constraint; no data changes. Run as the owner role.

alter table model_calls drop constraint model_calls_call_kind_check;
alter table model_calls add constraint model_calls_call_kind_check
    check (call_kind in ('first', 'escalation', 'retry_truncated', 'retry_invalid', 'repair'));
