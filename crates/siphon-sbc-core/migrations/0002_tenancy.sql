-- Tenancy: one installation serves several tenants, each an operator with its own carriers, rates,
-- customers and hostnames. A single-operator installation is one tenant.
--
-- Expanding: it only adds a table, so the release before it keeps working.
--
-- THE RULE FOR EVERY LATER TENANT TABLE (isolation holds in the schema, not only in the API):
--
--   1. The table has `tenant_id uuid NOT NULL REFERENCES tenants (id)`.
--   2. Any table another tenant row may point at declares `UNIQUE (tenant_id, id)`, beside its primary
--      key on `id`.
--   3. A reference to such a table is never a bare `x_id`. It is the pair:
--
--          FOREIGN KEY (tenant_id, x_id) REFERENCES x (tenant_id, id)
--
--      so a row can only point at a row of its own tenant. A bug (or a hostile request) that mixes two
--      tenants fails as a constraint violation instead of linking one tenant's data to another's.
--   4. Where the action must clear only the reference (ON DELETE SET NULL), name the column:
--      `ON DELETE SET NULL (x_id)`, so `tenant_id` is never nulled.
--
-- `tenants` is the root: it has no tenant of its own, and its `id` is what `tenant_id` columns
-- reference.
CREATE TABLE tenants (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    -- A lowercase DNS label: it is safe in a hostname, a URL path, a file name and a log line.
    slug text NOT NULL,
    name text NOT NULL,
    status text NOT NULL DEFAULT 'active',
    created_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT tenants_slug_key UNIQUE (slug),
    CONSTRAINT tenants_slug_form CHECK (slug ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'),
    CONSTRAINT tenants_name_form CHECK (name = btrim(name) AND char_length(name) BETWEEN 1 AND 200),
    CONSTRAINT tenants_status_known CHECK (status IN ('active', 'suspended'))
);
