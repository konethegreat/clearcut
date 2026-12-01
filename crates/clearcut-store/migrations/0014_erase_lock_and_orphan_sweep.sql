-- Written by Kone Tshivhinda & Claude
-- Row-level locking in erase_document and orphan-file tracking for failed deletions (LAUNCH.md section 5).

-- --------------------------------------------------------- orphan_objects ----
-- Records storage keys whose database rows were erased (or whose quota-refused
-- upload failed to remove the file) so a background sweep can retry deletion if
-- object storage was temporarily unavailable or the process crashed.
create table orphan_objects (
    id          uuid primary key default gen_random_uuid(),
    tenant_id   uuid not null references tenants (id),
    storage_key text not null,
    created_at  timestamptz not null default now(),
    attempts    integer not null default 0 check (attempts >= 0),
    last_error  text,
    unique (tenant_id, storage_key)
);

create index orphan_objects_by_age on orphan_objects (created_at);

alter table orphan_objects enable row level security;

grant select, insert, delete on orphan_objects to clearcut_app;
grant update (attempts, last_error) on orphan_objects to clearcut_app;

create policy app_read   on orphan_objects for select to clearcut_app using (tenant_id = current_tenant());
create policy app_insert on orphan_objects for insert to clearcut_app with check (tenant_id = current_tenant());
create policy app_update on orphan_objects for update to clearcut_app
    using (tenant_id = current_tenant()) with check (tenant_id = current_tenant());
create policy app_delete on orphan_objects for delete to clearcut_app using (tenant_id = current_tenant());

grant select, insert on orphan_objects to clearcut_eraser;
create policy eraser_read   on orphan_objects for select to clearcut_eraser using (true);
create policy eraser_insert on orphan_objects for insert to clearcut_eraser with check (true);

grant select on orphan_objects to clearcut_retention;
create policy retention_read on orphan_objects for select to clearcut_retention using (true);
grant select (storage_key) on documents to clearcut_retention;

-- -------------------------------------------------- pending_orphan_objects ----
-- Lists orphan storage keys across every tenant that are no longer referenced by
-- any document row, oldest first.
create function pending_orphan_objects(p_limit integer)
    returns table (id uuid, tenant_id uuid, storage_key text, attempts integer)
    language plpgsql
    security definer
    set search_path = public, pg_temp
as $$
begin
    if p_limit is null or p_limit < 1 or p_limit > 1000 then
        raise exception 'pending_orphan_objects: the batch must be 1 to 1000' using errcode = '22023';
    end if;
    return query
        select o.id, o.tenant_id, o.storage_key, o.attempts
        from orphan_objects o
        where not exists (
            select 1 from documents d
            where d.tenant_id = o.tenant_id
              and d.storage_key = o.storage_key
        )
        order by o.created_at, o.id
        limit p_limit;
end $$;

grant create on schema public to clearcut_retention;
alter function pending_orphan_objects(integer) owner to clearcut_retention;
revoke create on schema public from clearcut_retention;

revoke all on function pending_orphan_objects(integer) from public;
grant execute on function pending_orphan_objects(integer) to clearcut_app;

-- --------------------------------------------------------- erase_document ----
-- Adds tenant advisory lock (serializing with add_document_within re-uploads)
-- and FOR UPDATE row-level lock on documents (serializing with enqueue_job),
-- plus recording the storage key in orphan_objects so failed file deletions
-- are recovered by the orphan-file sweep.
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
    perform pg_advisory_xact_lock(hashtextextended(p_tenant::text, 0));
    select storage_key into v_storage_key
      from documents
     where id = p_document and tenant_id = p_tenant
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
    insert into orphan_objects (tenant_id, storage_key)
    values (p_tenant, v_storage_key)
    on conflict (tenant_id, storage_key) do nothing;
    insert into audit_log (tenant_id, actor, action, subject_type, subject_id, detail)
    values (p_tenant, '{"type":"system"}', 'document.erased', 'document', p_document::text, '{}');
end $$;
