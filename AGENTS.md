# AGENTS.md

Notes for coding agents (and humans) working on this repository. Read this first; [PLAN.md](PLAN.md) has the design rationale and the PBS protocol details, and [README.md](README.md) has the user-facing install guide.

## What this is

**PBS Agent** backs up Windows folders on a schedule to a **Proxmox Backup Server** (PBS). It is written in Rust, and there is no official Windows client: the PBS backup protocol is implemented natively.

- `pbs-agent-service.exe`: a Windows service running as LocalSystem. It does the scheduling, VSS snapshots, pxar encoding, chunking and uploads. It is also a CLI.
- `pbs-agent-tray.exe`: a per-user tray icon with an egui window showing status and settings. It is UI only, and talks to the service over a named pipe.
- License: **AGPL-3.0-or-later**. That is forced by the vendored `pxar` crate and by code ported from proxmox-backup. Keep the attribution comments.

## Layout

```
Cargo.toml                workspace (edition 2024, resolver 3); version lives here only
crates/common/            agent-common: config, state, schedule math, IPC types + blocking client,
                          DPAPI, paths, icon renderer (icon.rs is dependency-free; build.rs files
                          include it via #[path])
crates/pbs-client/        PBS protocol: blob.rs (DataBlob), chunker.rs (buzhash), index.rs (.didx),
                          manifest.rs, tls.rs (fingerprint pinning), http.rs (REST),
                          backup.rs (HTTP/1.1 upgrade -> h2 session, pipelined chunk upload)
crates/backup-core/       vss.rs (hand-written IVssBackupComponents vtable), encode.rs (walker -> pxar),
                          catalog.rs, exclude.rs (globset), win.rs (privileges, long paths), job.rs
service/                  main.rs (CLI), svc.rs (SCM, install/uninstall), agent.rs (state, scheduler,
                          job thread), ipc_server.rs (named pipe + admin check), security.rs (ACLs),
                          logging.rs
tray/                     main.rs (flags), app.rs (all views), theme.rs (design tokens + widgets),
                          shared.rs (poller, demo generator, status level), tray.rs (tray thread),
                          icons.rs, timefmt.rs, winutil.rs
vendor/pxar/              pxar 1.0.1 + Windows shim (src/osext.rs). Upstream commit: UPSTREAM_COMMIT
installer/                Product.wxs (WiX 5) + build-msi.ps1
.config/dotnet-tools.json pins WiX 5.0.2
```

## Toolchain

- Rust stable, with the MSVC target and the VS 2022 C++ Build Tools. The Windows SDK 10.0.26100 provides `rc.exe` (used by `winresource` in build.rs), `vssapi.lib`, and the `vsbackup.h` the VSS vtable was taken from.
- .NET SDK 8 or newer, only for building the MSI.
- Cargo may not be on PATH in a fresh shell. Prepend `$env:USERPROFILE\.cargo\bin` (PowerShell) or `$HOME/.cargo/bin` (bash).

## Commands

```powershell
cargo build --workspace                 # debug
cargo test --workspace                  # ~30 unit tests; all must pass
cargo build --release --workspace
.\installer\build-msi.ps1 [-SkipTests]  # -> dist\PBS-Agent-<ver>-x64.msi (+ .sha256)
```

**Run without installing.** Use a scratch data directory so nothing touches `C:\ProgramData`:

```powershell
$env:PBS_AGENT_DATA_DIR = "<scratch dir>"      # config.toml, state.json, logs\
.\target\debug\pbs-agent-service.exe run       # full agent in a console (IPC + scheduler)
.\target\debug\pbs-agent-tray.exe              # connects to it over \\.\pipe\pbs-agent-dev
```

With `PBS_AGENT_DATA_DIR` set, both the agent and the tray use `\\.\pipe\pbs-agent-dev` (`ipc::pipe_name`), so a console agent can't take the installed service's pipe. Leave the variable unset to talk to the installed service.

Service CLI commands: `install`, `uninstall`, `run`, `backup`, `test`, `fingerprint HOST [PORT]`, `set-secret SECRET`, `config`, `write-icon PATH` (used by the MSI build). Set `PBS_AGENT_LOG=debug` for verbose logs.

**Tray development flags:**
- `--demo`: feeds the UI a simulated running backup and doesn't need the service. This is the way to work on the live or progress view.
- `--page server|folders|schedule|history|logs`: opens straight onto that settings page.
- `--background`: starts hidden (used by the logon Run key).
- `--apply-config <file> [--dev-pipe]`: elevated, windowless helper. When the window isn't elevated, "Save changes" writes the `SetConfig` request to a temp file and starts this via UAC (`ShellExecuteExW` runas, then waits). The helper deletes the file, forwards **only** `SetConfig` to the service, and writes `<file>.result` (`ok`, or `error` followed by a newline and the message). Elevated processes don't inherit the caller's environment, so a dev window passes `--dev-pipe`. See `tray/src/elevate.rs`.
- `--settings`: legacy settings-only window. The UI no longer opens it.

`--demo` skips the single-instance check, so a demo window and a real window can coexist. Both are titled "PBS Agent".

## Verifying UI changes visually

Take screenshots and look at them. Don't guess from the code.

- Capture with **`PrintWindow(hwnd, hdc, PW_RENDERFULLCONTENT=2)`**. That works even when the window is behind the user's editor; Windows blocks focus stealing, so `CopyFromScreen` grabs whatever is in front. Call `SetProcessDPIAware()` first, because the display is scaled 125%. A 780×420 logical window is about 993×572 physical pixels.
- Use `Start-Process ... -WindowStyle Minimized` plus `--page`/`--demo` to capture each screen without disturbing the user. Avoid synthesising mouse clicks: it was unreliable, and it moves the user's cursor.
- PowerShell's execution policy blocks `powershell -File script.ps1` from bash. Run helper `.ps1` files from the PowerShell tool with `& "path\script.ps1"`.

## Windows and PowerShell 5.1 gotchas (all of these bit us)

- **Never round-trip source files through `Get-Content`/`Set-Content` in PowerShell 5.1.** It reads as ANSI and writes UTF-8 with a BOM, which double-encodes non-ASCII characters (`‹` became `â€¹`). Use the Edit tool, or `[IO.File]::WriteAllText(path, text, (New-Object Text.UTF8Encoding $false))`.
- `Set-Content -Encoding utf8` and `ConvertTo-Json | Set-Content` write a BOM. `serde_json` rejects a BOM, and **`AgentState::load` then silently falls back to empty history, which the agent saves over the file** (open bug, below). Write JSON without a BOM.
- Native stderr piped through `2>&1` in PS 5.1 turns into ErrorRecords (cargo's "Finished" looks like an error). It's cosmetic.
- Rebuilding fails with "failed to remove file …exe" while the tray or agent is running. Run `Get-Process pbs-agent-tray, pbs-agent-service | Stop-Process -Force` first.
- In bash heredocs and perl one-liners, backslashes in Rust strings (`'\\'`, `$(var.BinDir)\pbs…`) are easily eaten. Check the result, or use the Edit tool for anything with backslashes.
- `perl -CSD -pi -e` with **literal non-ASCII** in the expression (`→`, `—`) double-encodes it, because the script itself is read as Latin-1 without `use utf8`. Use the Edit tool for non-ASCII text, or `\x{2192}` escapes. Check with `grep -n "â" *.md`.
- The dev shell is **not elevated**, so VSS, `install`, and `secure_data_dir` can't be exercised here. The agent only enforces the data-dir ACL when it is elevated; otherwise it would lock the developer out of the scratch directory.

## PBS protocol: the facts that matter (verified against proxmox-backup source)

Full write-up in PLAN.md. In short:
- Upgrade: `GET /api2/json/backup?backup-type=host&backup-id=…&backup-time=…&store=…[&ns=…]` with `Connection: upgrade` and `Upgrade: proxmox-backup-protocol-v1` gives **101**, then HTTP/2 runs on the same TLS stream. In h2, **all parameters go in the query string** (limit 4096 bytes); the only JSON body is the `PUT dynamic_index` append.
- Auth header: `Authorization: PBSAPIToken user@realm!token:SECRET`.
- DataBlob: `magic[8] | crc32_le[4] | payload`. The CRC covers **only** the payload. Use zstd level 1, and only when it isn't larger than the input. The chunk digest is SHA-256 of the **uncompressed** data. Chunks are at most 16 MiB raw.
- `offset-list` in `PUT dynamic_index` holds chunk **start** offsets. Appends must be sequential, and a new chunk may be appended only **after its upload response arrived** (the server processes h2 streams concurrently). `ArchiveUpload::drain` enforces this ordering. Don't "optimise" it away.
- `dynamic_close` takes `csum = SHA256(Σ end_offset_le64 ‖ digest)`. The manifest is `index.json.blob`, its file entries are `{filename, crypt-mode:"none", size, csum}`, and `finish` checks every csum.
- Incremental: `GET previous?archive-name=index.json.blob`, then `GET previous?archive-name=<x>.didx`. Downloading the previous index registers its chunks as known on the server.
- The catalog is `catalog.pcat1.didx`, with one top-level directory per archive named `<archive>.pxar.didx`. It's needed for file browsing in the PBS web UI.
- Backup needs only DatastoreBackup. **Agents never prune or delete snapshots (product decision, 2026-11-27).** Retention is a PBS prune job on the datastore. Don't add prune or delete API calls.

## Invariants: don't break these

- **The MSI `UpgradeCode` (`5EBA5528-9109-4BFF-B899-222772180C62`) must never change.**
- The **VSS vtable** in `backup-core/src/vss.rs` mirrors the method order in `vsbackup.h`. Adding or removing a slot crashes. Re-check the header before touching it.
- The **pxar shim** (`vendor/pxar/src/osext.rs`) never does unchecked WTF-8 conversion; invalid names decode to a placeholder. Keep the vendored copy in sync deliberately and record the upstream commit.
- **IPC** is one JSON line per connection. The server must **not** call `DisconnectNamedPipe` straight after writing: that discards unread data, and it caused intermittent empty replies. Wait for the client to close (bounded) instead.
- **The IPC server never gives up.** If it can't create a pipe instance, it logs an error and retries with backoff. It insists on `first_pipe_instance` only while it owns no instance. A client has 10 s to send its request line. (One failed `CreateNamedPipe` used to leave the service running with no pipe, without a log line.)
- **Security model:** the pipe DACL allows SYSTEM, Administrators, the pipe owner (`OW`) and Interactive Users. Interactive Users get `ipc::PIPE_CLIENT_ACCESS` (0x12018B), never `GW`: on a pipe, GENERIC_WRITE includes FILE_CREATE_PIPE_INSTANCE, so any user could add server instances. The tray opens the pipe with exactly that mask, and on the production pipe it checks `GetNamedPipeServerProcessId` against the `PBSAgent` service PID before writing anything. `SetConfig` requires an elevated admin, checked by impersonating the pipe client. `TestConnection` with the *stored* secret only works against the stored server: same host, port, auth id **and pinned fingerprint** (otherwise a local user could exfiltrate the token). The token secret is DPAPI (machine scope) in `config.toml`, and is never sent to the tray (`Config::redacted`).
- The service never runs backups on a fresh install's current slot: schedule `due()` returns `Skip` when `last_handled_slot` is `None`.
- Version comes **only** from `[workspace.package] version`. The MSI and the exe resources read it from there.

## Installer (installer/)

- `build-msi.ps1` is idempotent: it restores the pinned WiX, takes the version from cargo metadata, runs the tests, builds release, generates the `.ico` (via `write-icon`) and the license RTF, runs `wix build`, then `wix msi validate`. ICE errors fail the build.
- ICE61 (same-version upgrades, intentional) and ICE69 (shortcut in a separate component) are suppressed on purpose.
- `MajorUpgrade AllowSameVersionUpgrades="yes" Schedule="afterInstallInitialize"`: rebuild and reinstall works without bumping the version.
- The MSI owns service install and removal. Delayed auto-start is set by the service itself (`ensure_delayed_auto_start`), because MSI's ServiceConfig table is unreliable. Don't mix the MSI with `pbs-agent-service install` on one machine.
- The Start-menu shortcut is non-advertised, with an HKCU key path (ICE43/57). An `.exe`-sourced `Icon` would embed a second copy of the exe.

## UI design system (tray/src/theme.rs)

The user asked for **clean, no outlines, Proxmox orange, dark, dense, horizontal, no page scrolling**.

- **Colours:** GROUND `#17181A` < SURFACE `#202124` < RAISED `#2A2B2F` (HOVER `#33343A`, PRESSED `#3D3E44`). Text `#ECECEE`, MUTED `#9B9CA3`, FAINT `#6B6C73`. ORANGE `#E57000` is used **only** for actions, the running state, focus and links. Status: GREEN `#4FB26E`, AMBER `#D09A3A` (warnings, deliberately not orange), RED `#E5544B`.
- Separation comes from tonal fills only. **No strokes or borders.** Focus is a 1.5 px orange ring.
- Type: Segoe UI and Segoe UI Semibold, loaded from `%WINDIR%\Fonts` with egui fonts as fallback. One semibold headline per screen (30 px main, 20 px settings), body text 13.5 px.
- Window: 780×420 (minimum 740×400), two columns (`theme::columns2`). Settings has a 150 px sidebar (`nav_item`, with an orange marker for the selected page). Content must fit: only the log viewer and the folder list scroll internally.
- Widgets: `primary_button` (orange, 34 px high), `secondary_button`, `text_button` (muted, turns orange on hover), `link` (orange), `tab` (underline), `panel`, `row` (label left, value right), `progress`, `dot`, `pulse_dot`.
- Motion: only the pulse while a backup is running. Repaint every 50 ms while running, and not otherwise.
- Copy: sentence case, plain verbs, no `A · B` separators, no ALL CAPS labels. Status words: Protected / Backing up / Backed up with warnings / Last backup failed / Backup overdue / Not set up / Service not running.
- The hidden-to-tray window doesn't get repaints on Windows. That's why the tray icon runs on its own thread with its own message pump, and shows or hides the window with `ShowWindow`.

## Known open issues and next steps

- **Bug:** `AgentState::load` (and, similarly, `Config::load` with a BOM) silently returns defaults on a parse error, and the agent then overwrites `state.json`. It should strip a BOM, keep a `.bak` copy of an unreadable file, and log a warning.
- Verified against a real PBS 3.4.9 (2026-11-27): connection, full backup, VSS, incremental (0 B re-uploaded), and saving settings through UAC. Also verified: browsing and restoring files in the PBS UI (catalog). Still unverified: a large dataset and service install via the MSI. Checklist in PLAN.md.
- PBS token gotcha: a token's effective rights are its own ACL **and** its user's. Grant the role to both, or turn off Privilege Separation. The datastore field takes the name (`BackupStore`); the ACL path `/datastore/BackupStore` is normalised away.
- Roadmap: client-side encryption, in-app restore, retry after failure, wake timers, code signing (`build-msi.ps1 -CertThumbprint`), and volume image backups (`.img.fidx`).
- The MSI in `dist\` is only as new as the last `build-msi.ps1` run.

## Working agreements with the user

- Plan first and build second. For UI work, take screenshots and critique them before reporting.
- Don't commit or push unless asked. The repo has no `git init` yet.
- Ask before installing system software. Rust, VS Build Tools and the .NET 8 SDK were installed via winget with approval.
