-- The instance registry: the running siphon-sbc processes, each refreshing heartbeat_at while it runs.
--
-- A rolling upgrade runs the old and the new release side by side against one database. A migration
-- that the old release cannot run against waits until no such process is left (see migrate.rs), and
-- this table is how the new release finds out: `schema_version` is the schema each process was
-- built against, `heartbeat_at` says whether it is still running.
--
-- `node_id` names the node a process runs as. Two rows share one only while a node restarts or
-- upgrades in place.
CREATE TABLE instances (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    node_id text NOT NULL,
    release text NOT NULL,
    schema_version integer NOT NULL,
    started_at timestamptz NOT NULL DEFAULT now(),
    heartbeat_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX instances_heartbeat_at ON instances (heartbeat_at);
