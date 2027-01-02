# Changelog

What's new in each Aegis release. The dashboard shows these notes when an update
is available and again after it is installed.

Write entries for the people who run Aegis, under `### Added`, `### Changed` or
`### Fixed`. The release workflow publishes a version's section as its GitHub
release notes, and refuses to publish a version that has none.

## [1.1.0] - 2027-01-02

### Added
- **What's new**: the update banner shows the new release's notes before you upgrade, and the banner after an upgrade lists everything that changed since your old version. Also on the System page.

## [1.0.2] - 2027-01-01

### Changed
- Deleting an app asks what to do with its files: **Only remove from Aegis** (the default) or **Delete all files**. A source folder on the server is never touched.

### Fixed
- A deployment that was rolled back no longer shows `Failed` for a moment first.

## [1.0.1] - 2026-12-29

### Added
- Admins can delete an app from its row in the Overview's list view.

### Fixed
- The sidebar shows the full menu on wide screens again; it had shown only **Overview**.

## [1.0.0] - 2026-12-21

### Added
- Manage several servers from one dashboard, with access granted per server and per app.
- Static sites: upload an HTML file or archive and a domain.
- Sign-in rules per user (allowed IP addresses, limit on addresses) and a list of signed-in devices.
- Deploy order controls for groups, a show/hide button on password fields, a Docs link and a sidebar.

## [0.11.0] - 2026-12-15

### Added
- Ungroup or delete a group, add and remove its apps, see its memory use and stop it.
- Delete the server's Aegis data, with warnings first.
- A menu to jump between settings sections, and pasting a `.env` file fills one row per variable.

### Changed
- Dates read as `dd month yyyy HH:MM`.

## [0.10.0] - 2026-11-27

### Added
- Wildcard subdomains.
- Virtual groups of any apps.
- An optional Claude Code assistant.
- JSON log entries keep their error colour to the closing brace.

### Changed
- Apps are unticked once their deployment is queued.
