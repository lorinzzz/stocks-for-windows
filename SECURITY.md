# Security Policy

## Reporting a vulnerability

Please **do not open a public issue** for security problems. Instead, use
GitHub's private vulnerability reporting: open the repository's **Security**
tab and choose **Report a vulnerability**. This opens a private advisory
visible only to the maintainers.

Include:

- A description of the issue and its impact.
- Steps to reproduce, or a proof of concept.
- Affected version or commit, and your Windows version.

We'll acknowledge the report as soon as we can and keep you updated while it is
investigated and fixed.

## Scope

Stocks for Windows is a local desktop app:

- It stores data only under `%APPDATA%\stocks\` (no accounts, no telemetry, no
  auto-updates).
- It fetches quotes, charts and news over HTTPS from third-party public feeds
  (Yahoo Finance, CNBC).
- It embeds a local Slint MCP debugging server only when the app is built with
  debug metadata and `SLINT_MCP_PORT` is set; release builds do not open it.

Issues in third-party services or in those external feeds should be reported
to the respective service.
