-- The audit log: every change to how the platform or a tenant is set up, who made it and when. An
-- entry is written in the same transaction as its change, so a refused change leaves no entry and every
-- entry describes a change that happened.
--
-- Expanding: it only adds a table, a function and triggers, so the release before it keeps working.
CREATE TABLE audit_log (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    occurred_at timestamptz NOT NULL DEFAULT now(),
    -- The tenant the change belongs to; NULL for a platform-level action.
    tenant_id uuid REFERENCES tenants (id),
    actor_kind text NOT NULL,
    -- Not a foreign key: an entry outlives the account, token or process that made it.
    actor_id text NOT NULL,
    -- A dotted verb: tenant.create, tenant.suspend.
    action text NOT NULL,
    target_kind text NOT NULL,
    target_id text NOT NULL,
    detail jsonb NOT NULL DEFAULT '{}'::jsonb,
    CONSTRAINT audit_log_actor_kind_known CHECK (
        actor_kind IN ('platform_operator', 'tenant_user', 'api_token', 'system', 'cli')
    ),
    CONSTRAINT audit_log_action_form CHECK (action ~ '^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+$')
);
CREATE INDEX audit_log_tenant ON audit_log (tenant_id, id DESC);
CREATE INDEX audit_log_occurred_at ON audit_log (occurred_at);

-- Append-only, enforced here and not by convention: no role of the application, and no bug in it, can
-- rewrite or remove an entry. Retention purges come later, through a dedicated function that is the one
-- place allowed to remove old rows (it will lift this refusal for its own transaction only); until it
-- exists nothing is ever deleted.
CREATE FUNCTION audit_log_refuse_change() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'audit_log is append-only: % is refused', TG_OP
        USING ERRCODE = 'restrict_violation';
END;
$$;

CREATE TRIGGER audit_log_append_only
    BEFORE UPDATE OR DELETE ON audit_log
    FOR EACH ROW EXECUTE FUNCTION audit_log_refuse_change();

CREATE TRIGGER audit_log_no_truncate
    BEFORE TRUNCATE ON audit_log
    FOR EACH STATEMENT EXECUTE FUNCTION audit_log_refuse_change();
