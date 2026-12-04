# Changelog

## 3.3.2

- Import YAML rules on one LAN computer or apply one file to all devices, with individual results and merge or replacement options.
- Manage subscriptions in a dedicated dialog and add or remove rules from the selected computer’s settings. Remote writes require permission on that computer.

## 3.3.1

- Bind installation, update health checks and settings snapshots to the interactive desktop user when UAC uses another administrator's credentials.
- Reduce elevated Explorer tokens before starting Atlas; retain Windows-session and privilege checks.
- Wait for a bounded startup/service hand-off before update, repair or uninstall instead of falsely reporting an update already in progress.
- Resolve the existing installation from the correct 64-bit registry view when updating without an explicit directory; retain explicit /D and legacy registry fallback.
- Add a directly downloadable `Install Atlas.exe` in the repository root, backed by the existing signed transactional release verifier.
- Exercise real 3.2.3 upgrades, reinstall and clean install with another administrator; preserve the original user's settings and credentials.
- Align download documentation and version manifests with 3.3.1.
- Keep fresh server checks visible across slow status reads; cancel orphaned probe jobs and recover polling after stalled IPC without restarting Atlas.

## 3.2.3 (local, unpublished)

- Run up to 32 server checks concurrently, with a two-second discovery pass and full ten-second retries for nodes that need more time.
- Prioritize requested, selected, favorite and visible nodes; refresh healthy results without waiting for the entire catalogue.
- Preserve still-fresh measurements during refresh without extending their age. Keep existing visible status labels.
- Verify slow healthy nodes, bounded concurrency, service admission and background refresh without an open server page.

## 3.2.2 (local, unpublished)

- Continue initial AUTO searches across connection attempts instead of repeating the same failed subset.
- Preserve complete LAN incident evidence and subscription refresh outcomes; collect and save finished reports to Downloads.
- View and manage rules and subscriptions on LAN peers with explicit write permission and revision checks.
- Support deferred local activation and replacement of a matching, unactivated prepared update without stopping the current session.

## 3.0.4 (unpublished)

- Preserve controller HTTP timeout evidence while allowing bounded aggregation time for group health checks.
- Include certified health checks, Windows single-instance activation and stable shortcut identity from PR #65.
- Require installed upgrade acceptance from 3.0.1, 3.0.2 and 3.0.3 in addition to legacy baselines; reject reused release versions before building.

## 3.0.3

- App-owned, bounded ping refresh continues across navigation and tray use; manual checks share the same queue. Old configuration/network replies cannot replace current measurements.
- Server cards show only fresh numeric HTTP delay, including values above the AUTO threshold; missing/failed/expired measurements leave the numeric area empty.
- Subscription due checks run at startup, on server-page entry and in the existing background worker. Conditional HTTPS requests, Retry-After, atomic refresh rejection and explicit empty Clash lists preserve valid data.
- Added scheduler, HTTPS, identity, rendered-card and packaged CEF acceptance coverage. See `docs/ATLAS-3.0.3-VALIDATION.md` for measured results and remaining limits.

## 3.0.1 (unpublished)

- Monitor the active connection every second with bounded probes, fresh latency state and one recovery coordinator.
- Verify replacements against the configured latency limit and live listener traffic; roll back failed switches before retrying.
- Refresh URL subscriptions after exhausting candidates, preserve source-scoped node references, then rescan and notify Windows on failure.
- Retain the 2.5.1 startup, transactional updater, node repository, HTTPS confirmation and auto-optimization preference.
- Improve dark native select options and expose recovery/freshness state in the interface.
- Record local checks, the scaled scheduler benchmark and remaining installed-network acceptance in [the recovery report](docs/RECOVERY-REFACTOR-2026-10.md).

## 2.5.1 (unpublished)

- Combine URL subscriptions and manual VLESS sources in one repository, Add source dialog and server list; preserve source-scoped identity and selection across migration and refresh.
- Persist connection intent before starting VPN, keep visibility independent, and re-arm bounded retries after a confirmed network change. Source refresh no longer owns a reconnect loop.
- Schedule fair bounded reserve probes without requiring a manual ping. Keep healthy connections stable; latency optimization requires explicit opt-in.
- Reject unauthorized IPC clients without tearing down a surviving session, retain a bounded owner admission deadline and record queue/reply/core timings.
- Journal Windows credential compensation, retain configuration checkpoints on source errors, expose startup registration failures and inspect registered offline user hives during uninstall.
- Coalesce repeated incident failures, record build/session identity and avoid serializing the whole history on every append.
- Produce one full offline installer, `Atlas-Setup-2.5.1.exe`, distributed only as a GitHub Releases asset. Replace tracked legacy installer parts with signed CI acceptance; require separate manual authorization for publication.

Actual evidence and remaining release gates: [2.5.1 readiness](docs/releases/2.5.1/10-RELEASE-READINESS.md).

## 2.4.3 (candidate)

- Unify URL subscriptions and VLESS keys into one source repository and server pool, preserving source identity, selection and favorites during migration and refresh.
- Coordinate Windows startup, cancellable auto-connect, hidden tray startup and restoration of connection intent; give user-requested restarts fresh launch arguments.
- Reject stale settings saves, keep window visibility out of configuration backup history, and refuse rollback when a required source credential is unavailable.
- Remove only installation-owned user autostart entries during uninstall and discover NSIS without a machine-specific path.
- Confirm process exit during concurrent cleanup before reporting a termination error; make isolated CEF smoke shutdown complete once.
- Highlight only the Updates navigation button and apply the source-map-js 1.2.2 security patch.
- Add installed upgrade, startup, recovery and uninstall acceptance with synthetic encrypted mixed-source data on disposable Windows runners.

Acceptance requirements and limitations: [candidate notes](docs/RELEASE-2.4.3.md).

## 2.4.2

- Reconcile Atlas-TUN/Wintun recovery with current Windows state; preserve working network cleanup and IPC reconnect behavior.
- Import VLESS, TLS/REALITY, XHTTP and other supported transports through the existing subscription pipeline, including plain/Base64 variants and bounded gzip responses.
- Preserve provider transport parameters, server identity, selection and credentials across refresh; skip malformed nodes with diagnostics.
- Add the URL/VLESS source switch and align diagnostic status controls.
- Use transactional upgrade, immutable version directories, original-user activation, stable launcher, authenticated service/UI health and SQLite rollback snapshots.
- Connect native signed download/install handoff and interrupted-update recovery to the existing supervisor.
- Unify local/CI transactional packaging and keep the stable product version at 2.4.2.

Validation evidence and host limitations: [release notes](docs/RELEASE-2.4.2.md).
