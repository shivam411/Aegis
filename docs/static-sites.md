# Static sites

Serve plain HTML, CSS, JavaScript and images on a domain without writing or running a server. You upload the files; Aegis serves them.

## Create one

In the dashboard choose **+ Static site** on the Overview (admins), give it a name, optionally a domain, and pick the files:

- a single **`.html`** page (it becomes `index.html`), or
- a **`.zip`** or **`.tar.gz`** of the whole site, with `index.html` at the top. One wrapping folder is fine, and is removed.

Point the domain's DNS at the server; HTTPS is set up automatically once it resolves (see [domains](dashboard/settings.md)). Wildcard domains work like they do for any app.

Limits: 50 MB as uploaded, 200 MB unpacked, 10,000 files. Archives with links, devices or paths that climb out of the site folder are refused, and a bad upload never replaces a working site.

## Update it

Open the site and use **Upload a new version** on the Deploy tab. The new files go live once they pass a health check, exactly like an app deployment, so the Releases tab can roll back, and a failed upload leaves the old version running.

From a script or CI, use a deploy-scoped API token:

```bash
curl -X PUT -H "Authorization: Bearer $AEGIS_TOKEN" \
  -H "Content-Type: application/octet-stream" --data-binary @site.zip \
  "https://aegis.example.com/api/v1/sites/landing?filename=site.zip"
```

Creating a site (`POST /api/v1/sites?name=&domain=&filename=`) needs a signed-in admin because it maps a domain.

## How it works

A site is an ordinary app whose process is `aegis-daemon static-serve`, a small file server bound to the app's private port. So everything an app has applies: domains and TLS, releases and rollback, logs, resource limits, groups and per-user app access. Nothing outside the uploaded files is served: not the release's own `aegis.toml`, and never dotfiles such as `.env` or `.git`. `/about` serves `about.html`, a folder serves its `index.html`, and a `404.html` is used for missing pages. Responses carry `X-Content-Type-Options: nosniff`; pages revalidate on every visit.
