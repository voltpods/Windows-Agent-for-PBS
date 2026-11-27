# PBS Agent — Windows backup to Proxmox Backup Server

A Windows background agent that backs up selected folders on a schedule to a
Proxmox Backup Server (PBS) datastore, with a tray icon showing status.

## Decisions

| Topic | Decision |
|---|---|
| Backup scope (v1) | File-level: selected folders, VSS-consistent, stored as `.pxar.didx` archives so the PBS web UI can browse and restore individual files. Volume images (`.img.fidx`) may come later. |
| Process model | **Windows Service** (LocalSystem) runs the scheduling, VSS and uploads. The **tray app** (per user, unprivileged) is UI only and talks to the service over a named pipe. |
| UI | `egui`/`eframe` + `tray-icon`. Pure Rust, single exe. |
| pxar | The official `pxar` crate (AGPL-3), vendored with a small Windows compatibility patch (`vendor/pxar`). As a result **this project is AGPL-3.0**. |
| PBS protocol | Implemented natively: HTTP/1.1 upgrade to `proxmox-backup-protocol-v1`, then HTTP/2 (`h2` crate) over rustls. |
| Auth | PBS API token (`user@realm!token` + secret) in the `Authorization: PBSAPIToken …` header. TLS is verified either by system roots or by a pinned SHA-256 certificate fingerprint (the same value the PBS dashboard shows). |
| Secrets | The token secret is encrypted with DPAPI (machine scope) inside `config.toml`, which lives in `C:\ProgramData\PBSAgent` with an admin/SYSTEM-only ACL. The service never sends the secret back to the tray. |
| Security | The named-pipe ACL allows SYSTEM, Administrators and Interactive Users. Read-only and "back up now" commands are open to interactive users. **Changing the configuration requires an elevated admin client**, checked by impersonating the pipe client. Otherwise a local user could make SYSTEM copy protected files, such as registry hives, to a server they control. When needed, the tray relaunches itself elevated. |

## Layout

```
Cargo.toml              workspace
vendor/pxar/            pxar 1.0.1 + Windows OsStr shim (AGPL-3)
crates/common/          config, paths, schedule math, IPC protocol, DPAPI
crates/pbs-client/      blob encode, buzhash chunker, TLS/fingerprint,
                        REST client, backup-protocol session (h2)
crates/backup-core/     VSS snapshots, file walker, pxar encode, catalog,
                        backup orchestration, progress reporting
service/                pbs-agent-service.exe: Windows service + CLI
                        (install / uninstall / run / backup / test)
tray/                   pbs-agent-tray.exe: tray icon, status window,
                        settings, logs
```

Runtime data (`C:\ProgramData\PBSAgent\`):

- `config.toml`: server, datastore, namespace, token, schedule, sources, exclusions (no retention: agents never prune)
- `state.json`: last and next run, plus the history of recent runs
- `logs\agent.log.YYYY-MM-DD`: daily rolling log, keeping 14 days

## PBS backup protocol (as implemented)

1. `GET /api2/json/backup?backup-type=host&backup-id=<hostname>&backup-time=<epoch>&store=<ds>[&ns=<ns>]&debug=false&benchmark=false`
   with the headers `Connection: upgrade` and `Upgrade: proxmox-backup-protocol-v1` → `101`. Then HTTP/2 runs on the same TLS stream.
   All parameters go in the URL query string. Responses are `{"data": …}`.
2. `GET previous?archive-name=index.json.blob` fetches the previous manifest (a blob). `GET previous?archive-name=<x>.didx` fetches the previous index; the server then treats its chunks as "known", so they can be referenced without being uploaded again.
3. Per archive:
   - `POST dynamic_index?archive-name=<x>.pxar.didx` → `wid`
   - `POST dynamic_chunk?wid&digest&size&encoded-size`, with a DataBlob as the body. Each chunk is at most 16 MiB raw.
   - `PUT dynamic_index`, with JSON body `{wid, "digest-list":[hex], "offset-list":[end offsets]}`
   - `POST dynamic_close?wid&chunk-count&size&csum`. Here `csum = SHA256(Σ end_offset_le64 ‖ digest)`.
4. Catalog `catalog.pcat1.didx` (a dynamic index, same flow), for browsing in the PBS UI.
5. `POST blob?file-name=index.json.blob&encoded-size=N`. The manifest JSON:
   `{"backup-type","backup-id","backup-time","files":[{"filename","crypt-mode":"none","size","csum"}],"unprotected":{},"signature":null}`
6. `POST finish`.

DataBlob: `magic[8] ‖ crc32_le[4] ‖ payload`. The CRC is computed over the payload only. Compression is zstd level 1, used only when the result is not larger than the input. Chunk digest = `SHA256(uncompressed plaintext)`.
Chunker: buzhash with a 64-byte window, 4 MiB average, 1–16 MiB range. The catalog uses a 512 KiB average.

## Windows specifics

- **VSS**: one snapshot set per backup, covering every volume the sources touch. Files are read through `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN\…`. If VSS isn't available (not running as admin), the agent falls back to live files and logs a warning.
- **Skipped**: reparse points (junctions and symlinks; they are not followed), cloud placeholders (`RECALL_ON_DATA_ACCESS`/`OFFLINE`, so OneDrive downloads aren't triggered), and the default exclusions: `pagefile.sys`, `hiberfil.sys`, `swapfile.sys`, `System Volume Information`, `$Recycle.Bin`, `*\AppData\Local\Temp`, plus user-defined glob patterns.
- **Metadata**: name, size, mtime, and a read-only bit mapped to a Unix mode. Windows ACLs and ADS are *not* preserved in v1.
- If a file's size changes during read (only possible without VSS), the agent pads or truncates it to the declared size and logs a warning.

## Phases

| # | Phase | Status |
|---|---|---|
| 1 | **Scaffold**: workspace, vendored pxar compiling on Windows, config/state/paths, logging | done |
| 2 | **PBS connection**: TLS and fingerprint, token auth, list datastores, test connection | done (built; not yet run against a real PBS) |
| 3 | **Backup engine**: walker → pxar → chunker → upload pipeline, catalog, manifest, incremental reuse via `previous` | done (pxar round-trip verified with the pxar decoder; upload not yet run against a real PBS) |
| 4 | **Service**: SCM integration, scheduler (daily / weekly / interval, catch-up), run history, named-pipe IPC with an admin check | done (IPC stress-tested in console mode) |
| 5 | **Tray**: status-coloured icon, status window, ⚙ settings / history / logs, elevated settings editor | done |
| 6a | **MSI installer**: `installer/build-msi.ps1` + `installer/Product.wxs` (WiX 5, pinned) | done (built and ICE-validated; install not yet tested elevated) |
| 6b | **Hardening**: client-side encryption, in-app restore, wake timers, retry after failure, code signing | next |

### Verification still needed (needs a PBS server and an elevated shell)

- [x] Connection to a real PBS (3.4.9): auth header, TLS pinning and datastore list. Verified 2026-11-27.
- [x] Full backup to a real PBS, plus a VSS snapshot (elevated agent). Verified 2026-11-27: `host/mj_desktop/2026-11-27T09:25:18Z`.
- [x] Incremental reuse: the second run uploaded 0 B. Verified 2026-11-27.
- [x] Browse and restore files in the PBS web UI (catalog format). Verified 2026-11-27.
- [ ] `pbs-agent-service install`: service start, tray autostart, data-directory ACL
- [x] Saving settings from the unelevated window via UAC (`--apply-config` helper). Verified 2026-11-27.
- Pruning is out of scope by decision (2026-11-27): agents never delete snapshots; retention is a PBS prune job.

## PBS-side setup (for the user)

1. Create a user, e.g. `winbackup@pbs`, and an API token, e.g. `winbackup@pbs!agent`.
2. Give `DatastoreBackup` on `/datastore/<store>` to **both** the user and the token (or turn off Privilege Separation). Agents never prune: set up a PBS prune job for retention.
3. Copy the server fingerprint from Dashboard → "Show Fingerprint".
