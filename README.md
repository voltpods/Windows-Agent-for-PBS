# PBS Agent for Windows

**A Windows backup client for Proxmox Backup Server.** PBS Agent backs up Windows folders to a Proxmox Backup Server (PBS) on a schedule, and restores them from the same app. It's free and open source. It's an unofficial community project, not made or supported by Proxmox Server Solutions GmbH.

Website: **[backupagent.dev](https://backupagent.dev)**

- **Native PBS client.** A Rust implementation of the PBS backup protocol, so no Linux machine, WSL or `proxmox-backup-client` is needed.
- **Scheduled.** Daily, weekly or every few hours. It catches up after the PC was off, retries failed backups, and can wake the PC from sleep.
- **Open files included.** Uses a VSS shadow copy, so open files (Outlook PSTs, databases) are backed up consistently.
- **Deduplicated and incremental.** Unchanged chunks are referenced from the previous snapshot, not uploaded again.
- **Windows metadata kept.** Permissions, alternate data streams, attributes, creation times, symlinks and junctions.
- **Restore from the app.** Browse any backup and restore files and folders to their original location or another folder. Each folder is also a `.pxar` archive with a catalog, so files can be browsed and downloaded in the PBS web UI.
- **Runs as a Windows service** (LocalSystem), so it backs up even when nobody is signed in. A tray icon shows the last and next backup, history, settings and logs.
- **Least privilege.** The API token only needs the DatastoreBackup role, and the agent never deletes backups: retention stays with your PBS prune jobs.


![PBS Agent main window, backing up](.gitimages/status-running0.1.5.png)


## Download

**[Download the MSI installer (latest release)](https://github.com/voltpods/Windows-Agent-for-PBS/releases/latest)**

Requires 64-bit Windows 10 or 11 and administrator rights to install. The installer isn't code-signed yet, so Windows SmartScreen may warn; choose *More info*, then *Run anyway*. Each release lists the SHA-256 of its MSI.

All versions: [Releases](https://github.com/voltpods/Windows-Agent-for-PBS/releases)


## Or... Build

Requirements: Rust (stable, MSVC toolchain) and the Visual Studio C++ Build Tools.

```powershell
cargo build --release
# target\release\pbs-agent-service.exe   (service + CLI)
# target\release\pbs-agent-tray.exe      (tray app)
cargo test --workspace
```


![Server settings](.gitimages/server0.1.5.png)

## 1. Prepare the Proxmox Backup Server

1. **Configuration → Access Control → User Management → Add**: create a user, e.g. `winbackup@pbs`.
2. **API Token → Add**: user `winbackup@pbs`, token name e.g. `agent`. Untick *Privilege Separation* to make permissions simpler, or keep it and grant permissions to the token itself. Copy the **secret**; it is shown only once.
3. **Datastore → *your store* → Permissions → Add → API Token Permission**:
   - path `/datastore/<store>`, token `winbackup@pbs!agent`, role **DatastoreBackup**
   - Grant the same role to the **user** too, or turn off Privilege Separation on the token. A token's effective rights are its own **and** its user's.
4. **Dashboard → Show Fingerprint**: note the SHA-256 fingerprint (needed for the default self-signed certificate).

## 2. Build the installer

```powershell
.\installer\build-msi.ps1              # -> dist\PBS-Agent-<version>-x64.msi (+ .sha256)
.\installer\build-msi.ps1 -SkipTests   # faster rebuild
```

The script is repeatable. On every run it:

1. restores the pinned WiX 5.0.2 from `.config\dotnet-tools.json` (no global install needed)
2. takes the version from `[workspace.package] version` in `Cargo.toml`
3. runs `cargo test`, then `cargo build --release`
4. generates the icon and the license page
5. builds the MSI, runs Windows Installer validation (ICE checks), and writes a SHA-256 file

**Workflow after a code change:** run the script, then install the new MSI over the old one. The MSI upgrades in place even when the version is unchanged. The service is stopped, files are replaced, and the service starts again. Configuration is kept. Bump `version` in `Cargo.toml` when you release, so Add/Remove Programs shows the new number.

Requirements: Rust (MSVC), the Visual Studio C++ Build Tools, and the .NET SDK 8 or later (`winget install Microsoft.DotNet.SDK.8`). Optional: pass `-CertThumbprint <sha1>` to sign the exes and the MSI with a code-signing certificate from your certificate store.

Installer layout: `installer\Product.wxs` is the WiX source and `installer\build-msi.ps1` is the build script. Never change the `UpgradeCode` in `Product.wxs`; it is how new MSIs find and replace existing installs.

## 3. Install on Windows

Double-click the MSI. It requires an administrator (UAC prompt) and installs:

- `C:\Program Files\PBS Agent\` with both executables, LICENSE and README
- the **PBSAgent** service (LocalSystem, automatic with delayed start, restarts on failure), started immediately
- a **PBS Agent** Start menu entry
- On the **Options** page:
  - **Start PBS Agent when I sign in** (on by default): the tray icon starts hidden in the notification area for every user who signs in. Backups run on schedule either way, because the service always starts with Windows.
  - **Add a shortcut to the desktop** (off by default): adds a shortcut to the Public desktop, so every user sees it.
- On the last page, the "Launch PBS Agent" checkbox starts the tray right away.

An upgrade remembers both choices (they're recorded under `HKLM\Software\PBS Agent`).

Silent install: `msiexec /i PBS-Agent-0.1.0-x64.msi /qn /l*v install.log`. With a silent install the tray starts at the next logon. Add `START_AT_LOGON=0` to skip the logon entry, or `DESKTOP_SHORTCUT=1` to add the desktop shortcut.
Uninstall from Settings → Apps. `C:\ProgramData\PBSAgent` (configuration, history, logs) is kept; delete it by hand to remove everything.

The service restricts `C:\ProgramData\PBSAgent` to SYSTEM and Administrators when it starts.

*Development alternative without the MSI:* `pbs-agent-service.exe install` / `uninstall` from an elevated prompt. Don't mix this with the MSI on the same machine.

## 4. Configure

Click the tray icon, then **⚙**. Anyone can edit the fields. The first **Save changes** asks for administrator approval (UAC), unless the window already runs elevated. That approval covers saving and restoring in this window until you close it, or until it goes unused for 30 minutes. Approval works for an administrator's own window: if you're signed in as a standard user, an administrator can't approve your window by typing their password (it would give you their rights); sign in as an administrator to change settings or restore.

- **Connection**: server, port 8007, token ID (`winbackup@pbs!agent`), secret, and datastore. For the fingerprint, click *Fetch from server* and check that it matches the one on the PBS dashboard. Then click **Test connection**.
- **Backup**: the folders to back up (each one becomes one archive), exclusions (glob patterns such as `*\Downloads` or `*.iso`), and VSS on or off.
- **Schedule**: daily, weekly or every N hours, and whether to catch up a missed backup after the PC was off. A failed scheduled backup is retried, by default up to 3 times, first after 15 minutes, with each retry waiting twice as long. **Wake the computer from sleep to back up** (off by default) wakes the PC a minute before a scheduled backup or retry. Windows only does this if *Allow wake timers* is on in the power plan. The PC never goes to sleep in the middle of a backup.
- Retention is not set on the agent. Agents never delete snapshots; configure a **prune job** on the PBS datastore (Datastore → Prune & GC).

You can also configure it headless: edit `C:\ProgramData\PBSAgent\config.toml`, then run `pbs-agent-service set-secret` from an elevated prompt (it asks for the secret, so it stays out of your shell history) and restart the service.

```toml
[server]
host = "pbs.lan"
port = 8007
datastore = "backups"
namespace = ""
auth_id = "winbackup@pbs!agent"
fingerprint = "ab:cd:...:ef"

[backup]
sources = [{ path = 'C:\Users', archive = "users" }, { path = 'D:\Projects', archive = "" }]
exclude = ['*\Downloads', '*.iso']
preserve_acls = true           # owner + ACL of each file and folder
preserve_streams = true        # alternate data streams up to 64 KiB each
store_symlinks = true          # symlinks and junctions stored as links, never followed
download_online_only = false   # OneDrive "online-only" files: download, back up, free again
online_only_limit_mb = 10240   # per-backup cap for those downloads

[schedule]
kind = "daily"     # daily | weekly | interval
time = "02:00"
days = ["mon", "wed", "fri"]   # weekly
interval_hours = 6             # interval
run_missed = true
retry_failed = true            # try a failed scheduled backup again
retry_attempts = 3
retry_delay_minutes = 15       # first retry; each further one waits twice as long
wake_to_run = false            # wake the PC from sleep for backups and retries
```

## CLI

```text
pbs-agent-service install | uninstall     manage the Windows service (admin)
pbs-agent-service test                    test the configured server connection
pbs-agent-service backup                  run one backup now in this console (admin for VSS)
pbs-agent-service run                     run the full agent in the console (debugging)
pbs-agent-service fingerprint HOST [PORT] print a server's certificate fingerprint
pbs-agent-service set-secret [SECRET]     store the token secret (DPAPI-encrypted); asks for it if omitted
pbs-agent-service config                  show the config (secret redacted)
```

Set `PBS_AGENT_LOG=debug` for verbose logs, and `PBS_AGENT_DATA_DIR` to use a different data directory (for testing).

## Restore

Open the **Restore** page in the PBS Agent window. Restoring needs administrator rights, because backups hold every user's files. Click **Continue** and approve the UAC prompt (not needed if you already approved a settings change in this window); you can then restore in the same window until you close it, or until it goes unused for 30 minutes.

1. Pick a backup on the left. If several folders are backed up, pick the folder's archive at the top.
2. Browse into folders, by clicking a folder name or double-clicking its row, and tick the files and folders you want. With nothing ticked, the button restores the folder you are looking at, or everything at the top level.
3. Choose **Original location** (the folder the archive is backed up from) or **Another folder**.
4. **Replace existing files** is off by default: files that are already there are left alone, and only missing ones come back. Turn it on to get older versions back. At the original location you'll be asked to confirm. **Restore permissions** writes back owners and access lists. Links found in the way (symlinks, junctions) are replaced, never followed, and a destination folder that is itself reached through a link is refused: pick the real folder instead.
5. Click **Restore**. Progress shows on the page and in the status bar, and the restore can be cancelled.

The restore writes back contents, modification and creation times, NTFS attributes, alternate data streams, permissions, and symlinks and junctions. It never writes through an existing link.

Other ways:
- **Single files or folders from a browser**: in the PBS web UI, go to **Datastore → Content → host/*computer* → snapshot → *archive*.pxar.didx → File Restore**. Browse, then download a file or a folder as a zip.
- **Whole archive on Linux**: `proxmox-backup-client restore host/<id>/<time> <archive>.pxar /target --repository …`.

## Files

| Path | Contents |
|---|---|
| `C:\ProgramData\PBSAgent\config.toml` | configuration (the token secret is DPAPI-encrypted) |
| `C:\ProgramData\PBSAgent\state.json` | run history, last schedule slot, pending retry |
| `C:\ProgramData\PBSAgent\logs\agent.YYYY-MM-DD.log` | daily logs, kept for 14 days (also viewable in the UI) |

## FAQ

### Is there a Proxmox Backup Server client for Windows?

Proxmox doesn't make one offically,  PBS Agent is a Windows client: it backs up Windows folders to PBS on a schedule and restores them, with a normal Windows installer.

### Can I back up Windows to PBS without WSL or a Linux VM?

Yes. PBS Agent speaks the PBS protocol itself, so it needs nothing besides Windows and your Proxmox Backup Server.

### Does it back up open files?

Yes. Each backup reads from a VSS shadow copy, so files that are open, such as Outlook PSTs and databases, are captured in a consistent state.

### Is it incremental?

Yes. Data is split into chunks, and only chunks that weren't in the previous backup are uploaded; the server also stores each chunk only once. A backup where little has changed uploads very little.

### How do I restore files?

From the Restore page in the app, to the original location or another folder. You can also download files from the PBS web UI (Datastore → Content → snapshot → File Restore), or restore whole archives with `proxmox-backup-client` on Linux.

### Does it delete old backups?

No. Retention lives on the server: set up a prune job on the datastore.

### Is my data encrypted?

In transit, yes: TLS, with the server's certificate fingerprint pinned. Client-side encryption of the backup data isn't available yet. The token secret is stored encrypted with DPAPI.

### Can it back up a whole disk or make a bare-metal image?

Not yet. Backups are file level. This is on the plan!

### Is this an official Proxmox product?

No. It's an independent project. Report problems in this repo's [issues](https://github.com/voltpods/Windows-Agent-for-PBS/issues), not to Proxmox support.


## Current limitations

- File level only: no bare-metal or volume image backup yet.
- Windows metadata is backed up, and the in-app restore writes it back. That covers permissions (owner and DACL, not the audit SACL), NTFS attributes, creation time, alternate data streams and the link type of symlinks and junctions. They are stored as pxar extended attributes under the ntfs-3g names (`system.ntfs_acl`, `system.ntfs_attrib`, `system.ntfs_crtime`, `system.ntfs_reparse_data`, `user.<stream>`), so a Linux restore onto an ntfs-3g mount can apply them. Permissions refer to SIDs, which only resolve on the same machine or domain.
- Alternate data streams larger than 64 KiB are skipped, with a warning.
- OneDrive "online-only" files are left out by default (their data is in the cloud), and the run summary counts them. With `download_online_only` they are read from the live folder and freed again afterwards. That needs the user's OneDrive client to be running. They can't be read from a VSS snapshot, so they are not point-in-time consistent with the rest.
- No client-side encryption yet.
- In the restore browser, ticked items are per folder: switching folders clears the selection.

## License

AGPL-3.0-or-later. This project includes a vendored copy of the [pxar](https://git.proxmox.com/?p=pxar.git) crate and ports of format code from proxmox-backup, © Proxmox Server Solutions GmbH, AGPL-3.0. See `vendor/pxar/` and `LICENSE`.


## Screenshots

**Status**

![Status](.gitimages/status0.1.5.png)

*Status: the last backup, the next one, and recent runs.*

**Backing up**

![Backing up](.gitimages/status-running0.1.5.png)

*Status while a backup runs: progress, speed, changed data and the file being read.*

**History**

![History](.gitimages/history0.1.5.png)

*History: every recent backup with its result, files and upload size.*

**Restore**

![Restore](.gitimages/restore0.1.5.png)

*Restore: pick a backup and the files to get back, to their original location or another folder.*

**Server**

![Server](.gitimages/server0.1.5.png)

*Server: address, API token, datastore, namespace and the pinned certificate fingerprint.*

**Folders**

![Folders](.gitimages/folders0.1.5.png)

*Folders: what to back up, what to skip, and which Windows metadata to keep.*

**Schedule**

![Schedule](.gitimages/schedule0.1.5.png)

*Schedule: when to back up, catch-up after the PC was off, retries and wake from sleep.*

**Logs**

![Logs](.gitimages/logs0.1.5.png)

*Logs: the service log, newest at the bottom.*
