-- Where a session was opened from, and per-user sign-in rules (both optional).
ALTER TABLE sessions ADD COLUMN ip TEXT NOT NULL DEFAULT '';
ALTER TABLE sessions ADD COLUMN user_agent TEXT NOT NULL DEFAULT '';

-- NULL: no limit. N: sessions from at most N different IP addresses at a time.
ALTER TABLE users ADD COLUMN max_ips INTEGER;

-- When a user has any row here they may only sign in, and keep using a
-- session, from an address in one of their ranges.
CREATE TABLE IF NOT EXISTS user_allowed_ips (
    username TEXT NOT NULL REFERENCES users(username) ON DELETE CASCADE,
    cidr TEXT NOT NULL,
    PRIMARY KEY (username, cidr)
);

-- Sessions ended because the user signed in from too many addresses, so the
-- browser can be told why instead of just being signed out.
CREATE TABLE IF NOT EXISTS replaced_sessions (
    id_hash TEXT PRIMARY KEY NOT NULL,
    at INTEGER NOT NULL
);
