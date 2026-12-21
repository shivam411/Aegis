# Servers

Admins only. **Servers** in the top bar (<kbd>g</kbd> then the menu). Concepts and security are in [Managing several servers](../servers.md).

## All servers

The default view with two or more servers: one page with every server's apps (status, live release, memory and CPU, domains), refreshed every 15 seconds. **Manage this server** or an app's name opens it on that server.

## The server menu

When a second server exists, a menu appears next to the logo. Choose a server and every page (apps, deployments, events, logs, settings, System) shows and changes **that** server. A yellow bar under the top bar says which server you are on, so you do not change the wrong one by mistake. The choice is remembered in this browser.

## Your servers

A table of this server and the others: address, **status** (online, offline or error with the reason), Aegis version. It refreshes every 15 seconds.

- **Manage** switches to that server.
- **Remove** forgets the server on this hub. Its apps keep running and its own dashboard still works.

## Add a server

1. Install Aegis on the other VPS ([install](../install.md)) and sign in there as the **owner**.
2. **Account → API tokens**: create a token with scope **hub**. Copy it; it is shown once.
3. Here, give the server a name, its **address** (`https://aegis.vps2.example.com`; plain `http://` only on a private network), the key, and, for an https server with a self-signed certificate, the **certificate fingerprint** (SHA-256, hex).

Aegis checks the key before saving it. The key is stored encrypted on the hub.

Only the owner of the hub can add or remove servers.

## Who may use a server

Admins can use every server. For other users, choose **Servers** beside their name in **Account → Users**: pick a role per server (or no access) and all its apps or only some. A server added later is closed to non-admins until granted.
