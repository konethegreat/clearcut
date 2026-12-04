-- Written by Kone Tshivhinda & Claude
-- P1-05: Idempotency-Key storage for mutating REST endpoints.
--
-- Keys are scoped per tenant and protected by row-level security.
-- An in-flight row has status_code IS NULL until the handler completes (2xx-4xx)
-- or aborts (5xx / dropped request).

create table idempotency_keys (
    tenant_id     uuid not null references tenants (id),
    key           text not null check (btrim(key) <> '' and char_length(key) <= 255),
    request_hash  bytea not null check (octet_length(request_hash) = 32),
    status_code   smallint check (status_code is null or status_code between 100 and 599),
    content_type  text,
    response_body bytea,
    created_at    timestamptz not null default now(),
    expires_at    timestamptz not null default now() + interval '24 hours',
    primary key (tenant_id, key)
);

create index idempotency_keys_expires on idempotency_keys (expires_at);

alter table idempotency_keys enable row level security;

grant select, insert, update, delete on idempotency_keys to clearcut_app;

create policy app_read on idempotency_keys for select to clearcut_app
    using (tenant_id = current_tenant());
create policy app_insert on idempotency_keys for insert to clearcut_app
    with check (tenant_id = current_tenant());
create policy app_update on idempotency_keys for update to clearcut_app
    using (tenant_id = current_tenant()) with check (tenant_id = current_tenant());
create policy app_delete on idempotency_keys for delete to clearcut_app
    using (tenant_id = current_tenant());
