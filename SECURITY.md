# Security policy

## Reporting a vulnerability

Please report security problems privately. Do not open a public issue.

Use GitHub private vulnerability reporting: go to the repository's **Security** tab and choose **Report a vulnerability**.

This is a one-maintainer project, so replies are best effort; we aim for a first reply within a week. Once a fix is released, we credit the reporter in the release notes (tell us if you would rather stay anonymous).

## What counts

- A way to get a write, file access or other side effect through read-only mode.
- Later, once those features exist: a way around masking or limits.

## What does not count

- Anything a read-only database role already prevents. If you run with `--allow-writes`, QueryWise lets writes through by design, and the database role is the guard.

## Known dependency advisories

`cargo deny check advisories` currently reports advisories in dependencies, including the TLS stack. They are tracked in #36 and that CI check does not block until they are fixed.

## Supported versions

Only the latest release gets security fixes.
