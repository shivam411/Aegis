# Managing several servers

Run Aegis on each VPS. Pick one as the **hub**: its dashboard lists the others and switches between them, so you sign in once.

```
browser --> hub (accounts, server list) --hub key--> VPS 2 (apps, releases, secrets, domains)
                                         \--hub key--> VPS 3
```

## What lives where

| On the hub | On each server |
| :--- | :--- |
| Accounts, roles, sessions, the server list | Apps, releases, secrets, domains and TLS certificates, logs, metrics, backups |

Nothing is copied between servers. Each server stays in charge of its own apps: if the hub goes down, every app keeps running and every server's own dashboard still works.

## How the hub reaches a server

The server's owner creates an API token with scope **hub** there. The hub sends it with every request, together with the signed-in user's name and role. The server accepts that role, records the action as `name@hub` in its own events, and answers as it would to that user. So:

- Your roles on the hub apply on every server (a viewer cannot change anything anywhere).
- A hub key can act as any role, so keep it secret and give it only to a hub you trust. Revoke the token on the server to cut the hub off.
- Owner-only features of a server (deleting the server, the assistant, hub keys) can never be used through a hub.
- API tokens, and accounts limited to some apps, do not reach other servers yet.

Use `https://` between servers across the internet. For a server with a self-signed certificate, give the hub the certificate's SHA-256 fingerprint when adding it; it then trusts exactly that certificate.

## API

`/api/v1/servers` lists, adds and removes servers. Any API path can be sent to another server by prefixing it: `/api/v1/servers/<server>/projects` is `GET /api/v1/projects` on that server. Requests need a signed-in session. See [HTTP API](http_api.md).
