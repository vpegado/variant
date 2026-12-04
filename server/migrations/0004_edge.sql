-- Delivery state of edge sources (the Cloudflare Durable Object in edge/, one
-- per service): the last record each one has delivered, so redelivered
-- batches are recorded once.
CREATE TABLE edge_sources (
    service_id     INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    source         TEXT    NOT NULL,
    last_seq       INTEGER NOT NULL,
    last_ingest_at INTEGER NOT NULL,
    PRIMARY KEY (service_id, source)
);
