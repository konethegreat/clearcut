-- Written by Kone Tshivhinda & Claude
-- Idempotency-Key support for mutating REST endpoints (P1-05).

create table idempotency_keys (
    tenant_id       uuid not null references tenants (id),
    idempotency_key text not null check (char_length(idempotency_key) between 1 and 255),
    request_hash    bytea not null check (octet_length(request_hash) = 32),
    state           text not null check (state in ('in_progress', 'completed')),
    status_code     smallint,
    content_type    text,
    response_body   bytea,
    created_at      timestamptz not null default now(),
    expires_at      timestamptz not null default now() + interval '24 hours',
    primary key (tenant_id, idempotency_key)
);

create index idx_idempotency_keys_expires_at on idempotency_keys (expires_at);

alter table idempotency_keys enable row level security;

grant select, insert, update, delete on idempotency_keys to clearcut_app;

create policy app_read   on idempotency_keys for select to clearcut_app using (tenant_id = current_tenant());
create policy app_insert on idempotency_keys for insert to clearcut_app with check (tenant_id = current_tenant());
create policy app_update on idempotency_keys for update to clearcut_app
    using (tenant_id = current_tenant()) with check (tenant_id = current_tenant());
create policy app_delete on idempotency_keys for delete to clearcut_app using (tenant_id = current_tenant());
