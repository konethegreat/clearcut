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

-- Runs as the table owner (bypassing RLS's security barrier so PostgreSQL can
-- push the non-leakproof ILIKE predicate into events_search_trgm), while
-- enforcing tenant isolation explicitly against current_tenant().
create function search_events(p_tenant uuid, p_pattern text, p_limit bigint)
    returns table (
        id                uuid,
        status            text,
        page_count        integer,
        original_filename text,
        created_at        timestamptz,
        body              jsonb
    )
    language plpgsql
    security definer
    set search_path = public, pg_temp
as $$
begin
    if p_tenant is null or p_tenant is distinct from current_tenant() then
        raise exception 'search_events: tenant does not match the current tenant'
            using errcode = '42501';
    end if;
    return query
        select d.id, d.status, d.page_count, d.original_filename, d.created_at, e.body
        from events e
        join documents d on d.tenant_id = e.tenant_id and d.id = e.document_id
        where e.tenant_id = p_tenant
          and not exists (select 1 from events s
                          where s.tenant_id = e.tenant_id and s.document_id = e.document_id
                            and s.supersedes = e.id)
          and e.search_text is not null
          and e.search_text ilike p_pattern escape '\'
          and (e.body -> 'payload' ->> 'name' ilike p_pattern escape '\'
            or e.body -> 'payload' ->> 'vat_number' ilike p_pattern escape '\'
            or e.body -> 'payload' ->> 'number' ilike p_pattern escape '\'
            or e.body -> 'payload' ->> 'description' ilike p_pattern escape '\'
            or e.body -> 'payload' ->> 'terms' ilike p_pattern escape '\'
            or e.body -> 'payload' ->> 'original_invoice_number' ilike p_pattern escape '\'
            or e.body -> 'payload' ->> 'message' ilike p_pattern escape '\'
            or e.body ->> 'date' ilike p_pattern escape '\')
        order by d.created_at desc, d.id, e.seq
        limit p_limit;
end $$;

revoke all on function search_events(uuid, text, bigint) from public;
grant execute on function search_events(uuid, text, bigint) to clearcut_app;
