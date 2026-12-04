-- Written by Kone Tshivhinda & Claude
-- Row-level locking in erase_document and orphan-file sweep for failed deletions.
--
-- Fixes two races documented in docs/LAUNCH.md section 5:
-- 1. erase_document now takes the per-tenant advisory lock (matching add_document_within)
--    and locks the document row FOR UPDATE (serializing against enqueue_job's FK FOR KEY SHARE
--    lock on documents) before deleting any child rows.
-- 2. When erase_document removes the last document referencing a storage_key, it records
--    the key in orphan_files so a failed object-store deletion is retried by the orphan sweep,
--    and a concurrent identical-byte re-upload clears the orphan record.

-- ------------------------------------------------------------ orphan_files ----
create table orphan_files (
    tenant_id   uuid not null references tenants (id),
    storage_key text not null,
    attempts    integer not null default 0 check (attempts >= 0),
    last_error  text,
    created_at  timestamptz not null default now(),
    next_try_at timestamptz not null default now(),
    primary key (tenant_id, storage_key)
);

create index orphan_files_due on orphan_files (next_try_at, created_at);

alter table orphan_files enable row level security;

grant select, insert, update, delete on orphan_files to clearcut_app;
grant select, insert, update, delete on orphan_files to clearcut_eraser;

create policy app_read   on orphan_files for select to clearcut_app using (tenant_id = current_tenant());
create policy app_insert on orphan_files for insert to clearcut_app with check (tenant_id = current_tenant());
create policy app_update on orphan_files for update to clearcut_app
    using (tenant_id = current_tenant()) with check (tenant_id = current_tenant());
create policy app_delete on orphan_files for delete to clearcut_app using (tenant_id = current_tenant());

create policy eraser_read   on orphan_files for select to clearcut_eraser using (true);
create policy eraser_insert on orphan_files for insert to clearcut_eraser with check (true);
create policy eraser_update on orphan_files for update to clearcut_eraser using (true) with check (true);
create policy eraser_delete on orphan_files for delete to clearcut_eraser using (true);

-- -------------------------------------------------------- due_orphan_files ----
create function due_orphan_files(p_limit integer)
    returns table (tenant_id uuid, storage_key text)
    language plpgsql
    security definer
    set search_path = public, pg_temp
as $$
begin
    if p_limit is null or p_limit < 1 or p_limit > 1000 then
        raise exception 'due_orphan_files: the batch must be 1 to 1000' using errcode = '22023';
    end if;
    return query
        select o.tenant_id, o.storage_key
        from orphan_files o
        where o.next_try_at <= now()
          and not exists (
              select 1 from documents d
              where d.tenant_id = o.tenant_id
                and d.storage_key = o.storage_key
          )
        order by o.next_try_at, o.created_at
        limit p_limit;
end $$;

grant create on schema public to clearcut_eraser;
alter function due_orphan_files(integer) owner to clearcut_eraser;
revoke create on schema public from clearcut_eraser;

revoke all on function due_orphan_files(integer) from public;
grant execute on function due_orphan_files(integer) to clearcut_app;

-- Grant UPDATE on documents to clearcut_eraser because SELECT ... FOR UPDATE requires it.
grant update on documents to clearcut_eraser;
create policy eraser_update on documents for update to clearcut_eraser using (true) with check (true);

-- --------------------------------------------------------- erase_document ----
create or replace function erase_document(p_tenant uuid, p_document uuid) returns void
    language plpgsql
    security definer
    set search_path = public, pg_temp
as $$
declare
    v_storage_key text;
begin
    if p_tenant is null or p_tenant is distinct from current_tenant() then
        raise exception 'erase_document: tenant does not match the current tenant'
            using errcode = '42501';
    end if;

    -- Serialize against identical-byte re-upload (add_document_within) for this tenant.
    perform pg_advisory_xact_lock(hashtextextended(p_tenant::text, 0));

    -- Lock the document row FOR UPDATE so concurrent enqueue_job (whose FK check
    -- acquires FOR KEY SHARE on documents) serializes cleanly with erasure.
    select d.storage_key
      into v_storage_key
      from documents d
     where d.id = p_document and d.tenant_id = p_tenant
       for update;
    if not found then
        raise exception 'erase_document: document not found' using errcode = 'P0002';
    end if;

    if exists (
        select 1 from jobs
         where document_id = p_document
           and tenant_id = p_tenant
           and state in ('queued', 'running')
    ) then
        raise exception 'erase_document: a job is queued or running' using errcode = '55006';
    end if;

    delete from page_readings where document_id = p_document and tenant_id = p_tenant;
    delete from page_reads    where document_id = p_document and tenant_id = p_tenant;
    delete from jobs          where document_id = p_document and tenant_id = p_tenant
                                and state in ('succeeded', 'needs_review', 'cancelled');
    delete from events        where document_id = p_document and tenant_id = p_tenant;
    begin
        delete from documents where id = p_document and tenant_id = p_tenant;
    exception when foreign_key_violation then
        raise exception 'erase_document: a job is queued or running' using errcode = '55006';
    end;

    if not exists (
        select 1 from documents
         where tenant_id = p_tenant and storage_key = v_storage_key
    ) then
        insert into orphan_files (tenant_id, storage_key)
        values (p_tenant, v_storage_key)
        on conflict (tenant_id, storage_key) do update
            set created_at = now(),
                next_try_at = now(),
                attempts = 0,
                last_error = null;
    end if;

    insert into audit_log (tenant_id, actor, action, subject_type, subject_id, detail)
    values (p_tenant, '{"type":"system"}', 'document.erased', 'document', p_document::text, '{}');
end $$;
