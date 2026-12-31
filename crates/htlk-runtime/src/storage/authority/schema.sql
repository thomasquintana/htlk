CREATE TABLE htlk_authority (
    namespace TEXT PRIMARY KEY,
    version TEXT NOT NULL CHECK (version = '0.1'),
    serial BIGINT NOT NULL CHECK (serial >= 0),
    position BIGINT NOT NULL CHECK (position >= 0 AND position <= serial),
    time_ms BIGINT NOT NULL CHECK (time_ms >= 0)
);

CREATE TABLE htlk_authority_heads (
    namespace TEXT NOT NULL REFERENCES htlk_authority(namespace),
    identity TEXT NOT NULL,
    head BYTEA NOT NULL CHECK (octet_length(head) <= 256),
    eligible_ms BIGINT NOT NULL CHECK (eligible_ms >= 0),
    PRIMARY KEY(namespace, identity)
);
CREATE INDEX htlk_eligible ON htlk_authority_heads(namespace, eligible_ms, identity);

CREATE TABLE htlk_authority_commits (
    namespace TEXT NOT NULL REFERENCES htlk_authority(namespace),
    serial BIGINT NOT NULL CHECK (serial > 0),
    position BIGINT NOT NULL CHECK (position >= 0),
    request_id TEXT NOT NULL,
    control BYTEA NOT NULL CHECK (octet_length(control) <= 16777216),
    PRIMARY KEY(namespace, serial),
    UNIQUE(namespace, request_id)
);
CREATE INDEX htlk_positions ON htlk_authority_commits(namespace, position, serial);

CREATE TABLE htlk_authority_history (
    namespace TEXT NOT NULL REFERENCES htlk_authority(namespace),
    ordinal BIGINT GENERATED ALWAYS AS IDENTITY,
    position BIGINT NOT NULL CHECK (position > 0),
    identity TEXT NOT NULL,
    head BYTEA NOT NULL CHECK (octet_length(head) <= 256),
    created BOOLEAN NOT NULL,
    PRIMARY KEY(namespace,ordinal),
    UNIQUE(namespace,identity,position)
);
CREATE INDEX htlk_creations ON htlk_authority_history(namespace,ordinal) WHERE created;

CREATE TABLE htlk_authority_offsets (
    namespace TEXT NOT NULL REFERENCES htlk_authority(namespace),
    consumer TEXT NOT NULL,
    serial BIGINT NOT NULL CHECK (serial > 0),
    PRIMARY KEY(namespace,consumer),
    FOREIGN KEY(namespace,serial) REFERENCES htlk_authority_commits(namespace,serial)
);
