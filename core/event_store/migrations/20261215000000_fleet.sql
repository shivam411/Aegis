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

-- What a user may do on a server other than the hub itself. `apps` is a JSON
-- array of project ids on that server, or NULL for every app there.
CREATE TABLE IF NOT EXISTS server_grants (
    username TEXT NOT NULL,
    server_id TEXT NOT NULL,
    role TEXT NOT NULL,
    apps TEXT,
    PRIMARY KEY (username, server_id)
);
