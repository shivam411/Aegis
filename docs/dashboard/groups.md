# Groups

Apps from the same repository and branch can form a **group**: one commit, one clone, deployed in order. "Deploy changed only" (and the group webhook) deploys just apps whose files changed. Details and example: [App groups](../groups.md).

## On the Overview

A group is one card with its apps, each showing status, live version and new commits concerning it. Buttons (deployers and admins):

- **Start group**, **Restart group**, **Stop group**: the apps one after another (Stop and Restart show while any app runs; Start while one is stopped). A confirmation lists the apps.
- **Deploy group**: every app at the branch's latest commit.
- **Deploy changed only**: apps whose watch paths changed since their live commit (never-deployed apps go too).
- **Roll back group**: apps switched by the latest group deployment return to their previous release.

Each card shows how many apps run and their **RAM and CPU together**; the group page adds each app's own usage and refreshes it every few seconds.

**Order of deployment:** apps deploy first to last. When you create a group (including a virtual group from the Overview) use the ↑ and ↓ arrows to choose the order. Later, use **Move up** / **Move down** on the group page, or type a **Position** when you add an app.

**Adding apps:** the add list on the group page shows every app that isn't a member. Apps that can't join are greyed out with the reason (already in another group, a different repository or branch, or deployed from a folder). Repository addresses are compared the same way however they are written (`https://github.com/me/repo`, `git@github.com:me/repo.git`).

Admins also get **Ungroup** on the card (deletes the group, apps keep running and deploy on their own again) and **Remove** beside each app. To add apps, tick them on the Overview and choose **Add to group** (a repository group only takes apps from its repository and branch; a virtual group takes any app), or use **Add app** on the group page.

During a run the card shows each app's progress (deploying, deployed, skipped, failed, rolled back). Ungrouped apps appear below.

**+ New group** (admins): name, repository URL, branch, roll back on failure, and the apps to include.

## The group page

Click the group's name.

- **Apps**: deploy order (↑ ↓), live release and commit, last outcome, and **watch paths** (comma-separated globs, e.g. `frontend_v2/**, shared/**`; **Save**). **Add app** (same repository and branch). **Remove** deploys it on its own again.
- **Group deployments**: recent runs and what each app did.
- **GitHub webhook** (admins): generate secret, copy payload URL, send test, see deliveries. Grouped apps' own webhooks ignore pushes.
- **Group settings** (admins): name, repository, branch, roll back on failure, **Delete group** (apps stay).

An app's page shows a **Group** link next to its status.

## Virtual groups

Tick two or more apps on the Overview and choose **Group** to group apps from different sources. A virtual group deploys in order and rolls back like any group, but each app deploys from its own source: no shared commit, watch paths or group webhook. See [Virtual groups](../groups.md#virtual-groups).
