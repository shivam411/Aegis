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
- API tokens do not reach other servers.

## Who may use which server

Admins can use every server. Everyone else sees and uses only the servers an admin grants them (**Account → Users → Servers**). For each server a grant has:

- a **role** on that server (viewer, deployer or admin), independent of their role elsewhere;
- **all apps** there, or **only these apps**. Other apps do not exist as far as that user can tell, exactly like [limiting a user to some apps](dashboard/account.md) on the hub itself.

So one person can be an admin of the apps on VPS 2, a deployer of two apps on VPS 3, and have nothing on VPS 4. A server added later is closed to everyone but admins until it is granted. Non-admins do not see a server's address.

Use `https://` between servers across the internet. For a server with a self-signed certificate, give the hub the certificate's SHA-256 fingerprint when adding it; it then trusts exactly that certificate.

## All servers

With two or more servers the top bar gets a server menu. **All servers** (the default) shows every server's apps on one Overview page with its health, and refreshes every 15 seconds. Open an app, or **Manage this server**, to work on it: the dashboard then acts on that server and a bar says so. Other pages (Deployments, Events, System…) show the hub server until you pick a server in the menu.

## API

`/api/v1/servers` lists, adds and removes servers; `GET`/`PUT /api/v1/users/<user>/servers` read and replace a user's grants. Any API path can be sent to another server by prefixing it: `/api/v1/servers/<server>/projects` is `GET /api/v1/projects` on that server. Requests need a signed-in session. See [HTTP API](http_api.md).
