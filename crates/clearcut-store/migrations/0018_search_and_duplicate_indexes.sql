-- Written by Kone Tshivhinda & Hermes
-- Indexes for GET /v1/search (pg_trgm + btree_gin on a stored generated search_text column)
-- and clearcut_core::duplicate invoice-number lookups (partial expression index on
-- invoice_number_stated events plus documents (tenant_id, created_at, id)).
--
-- Deploy note: `add column ... stored` rewrites `events` under an exclusive lock, and
-- index builds rewrite/lock writes. Apply this migration with the server stopped.

create extension if not exists pg_trgm;
create extension if not exists btree_gin;

alter table events
    add column search_text text generated always as (
        nullif(
            btrim(
                coalesce(body -> 'payload' ->> 'name', '') || chr(31) ||
                coalesce(body -> 'payload' ->> 'vat_number', '') || chr(31) ||
                coalesce(body -> 'payload' ->> 'number', '') || chr(31) ||
                coalesce(body -> 'payload' ->> 'description', '') || chr(31) ||
                coalesce(body -> 'payload' ->> 'terms', '') || chr(31) ||
                coalesce(body -> 'payload' ->> 'original_invoice_number', '') || chr(31) ||
                coalesce(body -> 'payload' ->> 'message', '') || chr(31) ||
                coalesce(body ->> 'date', ''),
                chr(31)
            ),
            ''
        )
    ) stored;

create index events_search_trgm
    on events using gin (tenant_id, search_text gin_trgm_ops)
    where search_text is not null;

create index events_invoice_number
    on events (tenant_id, (body -> 'payload' ->> 'number'), document_id)
    where event_type = 'invoice_number_stated';

create index documents_by_tenant_created_at
    on documents (tenant_id, created_at, id);
