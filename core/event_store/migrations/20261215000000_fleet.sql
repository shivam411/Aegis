-- Servers this Aegis (the hub) manages besides itself. The key that lets the
-- hub act on a server is kept encrypted in the secrets store, not here.
CREATE TABLE IF NOT EXISTS servers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    url TEXT NOT NULL,
    -- Optional SHA-256 fingerprint (hex) of the server's TLS certificate.
    pin TEXT,
    created_at TEXT NOT NULL
);
