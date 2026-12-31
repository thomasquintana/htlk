CREATE TABLE htlk_catalog_progress (
    singleton BOOLEAN PRIMARY KEY CHECK (singleton),
    namespace VARCHAR(128) NOT NULL,
    version TEXT NOT NULL CHECK (version='0.1'),
    serial BIGINT NOT NULL CHECK (serial >= 0),
    position BIGINT NOT NULL CHECK (position BETWEEN 0 AND serial),
    time_ms BIGINT NOT NULL CHECK (time_ms >= 0)
);

CREATE DOMAIN htlk_catalog_digest AS TEXT
    CHECK (VALUE ~ '^sha256:[0-9a-f]{64}$');

CREATE TABLE htlk_catalog_registrations (
    fingerprint htlk_catalog_digest PRIMARY KEY,
    inventory htlk_catalog_digest NOT NULL,
    sources BIGINT NOT NULL CHECK (sources > 0),
    serial BIGINT NOT NULL CHECK (serial > 0)
);

CREATE TABLE htlk_catalog_runs (
    run_key htlk_catalog_digest PRIMARY KEY,
    fingerprint htlk_catalog_digest NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('running','succeeded','failed','cancelled')),
    sequence BIGINT NOT NULL CHECK (sequence > 0),
    generation BIGINT NOT NULL CHECK (generation BETWEEN 1 AND sequence),
    manifest htlk_catalog_digest NOT NULL,
    checkpoint htlk_catalog_digest,
    serial BIGINT NOT NULL CHECK (serial > 0),
    position BIGINT NOT NULL CHECK (position > 0),
    time_ms BIGINT NOT NULL CHECK (time_ms >= 0)
);
CREATE INDEX htlk_catalog_discovery ON htlk_catalog_runs(fingerprint,status,serial);
CREATE VIEW htlk_catalog_totals AS
    SELECT fingerprint, status, count(*) AS runs, sum(sequence) AS decisions,
           sum(generation) AS publications
    FROM htlk_catalog_runs GROUP BY fingerprint,status;
