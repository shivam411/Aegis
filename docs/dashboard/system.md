# System

Admins only. Reached from **System** in the top bar (<kbd>g</kbd> <kbd>s</kbd>).

## Updates

Shows the version you run, the latest release, and when Aegis last checked.

- **Check now** asks GitHub for the latest release.
- **Upgrade to …** appears when Aegis can update itself. It backs up, downloads, verifies the signature, swaps the binary and restarts. Apps stop for a few seconds.
- Where it can't (package-managed installs), the card shows the command to run on the server.

More in [Aegis updates](updates.md) and [upgrading](../upgrading.md).

## Storage

What Aegis keeps on disk, split into:

| Category | Cleaned? |
| :--- | :--- |
| Live and rollback releases | Never |
| Old builds (outside the rollback window, failed builds) | Yes |
| Logs | Files not written for N days (default 14) |
| Backups and database snapshots | Those beyond `[backup] keep` |
| Database | Never |
| Temporary files | Older than a day |

**Clean up** lets you pick what to remove and shows what it frees. The live release, rollback targets, the database and the secrets key are never touched.

**Automatic cleanup** does the same every hour. It is off until you tick it. Set how many days of logs to keep, then **Save**. Each cleanup is recorded as `StorageCleaned` in [Events](events.md).

The table lists disk use per app.

## Delete server

The **owner** (the first admin) only; API tokens can never do it. **Delete server** removes every app and group so the server starts empty. Before anything happens, a warning lists what will be lost: the apps by name, how many are running (they stop at once), groups, domains that stop being served, jobs and secrets. You must then type `delete server`.

- **Deleted:** every app (processes, releases, logs, secrets, domains, jobs, deploy keys, webhook secrets, schedules) and every group.
- **Kept:** users, API tokens, server settings, the audit log, backups and HTTPS certificates on disk. Restore a backup from Account if you change your mind; take one first.
- Not possible while a deployment is queued or running.
- Recorded as `ServerDeleted` in [Events](events.md).

Over the API: `GET /api/v1/system/server` (what would be deleted) and `POST /api/v1/system/server/delete` with `{"confirm": "delete server"}`, both for a signed-in owner.
