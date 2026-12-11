//! PBS Agent service executable.
//!
//! ```text
//! pbs-agent-service install            register + start the Windows service (admin)
//! pbs-agent-service uninstall          stop + remove the service (admin)
//! pbs-agent-service run                run the agent in the console (Ctrl+C stops)
//! pbs-agent-service backup             run one backup now, in this process
//! pbs-agent-service test               test the configured server connection
//! pbs-agent-service fingerprint HOST [PORT]   show a server's certificate fingerprint
//! pbs-agent-service set-secret [SECRET]  store the API token secret (DPAPI; read from stdin if omitted)
//! pbs-agent-service config             print the config file path and contents (secret redacted)
//! ```

mod agent;
mod grants;
mod ipc_server;
mod logging;
mod security;
mod svc;
mod wake;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use agent_common::config::Config;
use agent_common::paths;
use agent_common::state::Progress;
use agent_common::util::format_bytes;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let result = match cmd {
        "service" => svc::run_dispatcher(),
        "install" => svc::install(),
        "uninstall" => svc::uninstall(),
        "run" => console_run(),
        "backup" => console_backup(),
        "test" => console_test(),
        "fingerprint" => console_fingerprint(&args[1..]),
        "set-secret" => set_secret(&args[1..]),
        "config" => show_config(),
        "write-icon" => write_icon(&args[1..]),
        "" | "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        other => {
            print_help();
            Err(anyhow::anyhow!("unknown command '{other}'"))
        }
    };
    if let Err(err) = result {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn print_help() {
    println!(
        "{} {}\n\nUSAGE: pbs-agent-service <command>\n\n\
         COMMANDS:\n  \
         install              Register and start the Windows service (run as administrator)\n  \
         uninstall            Stop and remove the service\n  \
         run                  Run the agent in this console (Ctrl+C to stop)\n  \
         backup               Run one backup now in this process (administrator for VSS)\n  \
         test                 Test the connection to the configured server\n  \
         fingerprint HOST [PORT]  Show the server certificate fingerprint\n  \
         set-secret [SECRET]  Store the API token secret (DPAPI); read from input if omitted\n  \
         config               Show the configuration file\n\n\
         Configuration: {}",
        agent_common::APP_NAME,
        agent_common::VERSION,
        paths::config_path().display()
    );
}

fn console_run() -> Result<()> {
    let data_dir = svc::prepare_data_dir();
    let _guard = logging::init(true);
    if !data_dir.log() {
        bail!("not starting: the data directory can't be trusted");
    }
    let (tx, rx) = tokio::sync::watch::channel(false);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    std::thread::spawn(move || {
        rt.block_on(async {
            let _ = tokio::signal::ctrl_c().await;
        });
        let _ = tx.send(true);
    });
    svc::run_agent(rx)
}

fn load_config() -> Result<Config> {
    Config::load(&paths::config_path())
}

fn console_backup() -> Result<()> {
    let _guard = logging::init(true);
    let cfg = load_config()?;
    let progress = Arc::new(Mutex::new(Progress::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let cancel = cancel.clone();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        std::thread::spawn(move || {
            rt.block_on(async {
                let _ = tokio::signal::ctrl_c().await;
            });
            eprintln!("cancelling...");
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    if !backup_core::win::is_elevated() {
        eprintln!("note: not running as administrator - VSS snapshots will not be available");
    }
    let p = progress.clone();
    let done = Arc::new(AtomicBool::new(false));
    let d = done.clone();
    let reporter = std::thread::spawn(move || {
        while !d.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(5));
            let p = p.lock().unwrap();
            if p.stats.total_bytes > 0 {
                eprintln!(
                    "  {} files | {} processed | {} uploaded | {}",
                    p.stats.files,
                    format_bytes(p.stats.total_bytes),
                    format_bytes(p.stats.uploaded_bytes),
                    p.current_path
                );
            }
        }
    });
    let result = backup_core::run_backup(&cfg, progress, cancel);
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = reporter.join();
    let outcome = result?;
    println!("\nSnapshot:  {}", outcome.snapshot);
    println!(
        "Files:     {} ({} dirs, {} links, {} skipped, {} errors)",
        outcome.stats.files, outcome.stats.dirs, outcome.stats.links, outcome.stats.skipped, outcome.stats.errors
    );
    if outcome.stats.online_only > 0 {
        println!("Online:    {} online-only files not backed up (stored in the cloud)", outcome.stats.online_only);
    }
    println!("Size:      {}", format_bytes(outcome.stats.total_bytes));
    println!("New data:  {} ({} after compression)", format_bytes(outcome.stats.new_bytes), format_bytes(outcome.stats.uploaded_bytes));
    println!("Reused:    {}", format_bytes(outcome.stats.reused_bytes));
    println!("VSS:       {}", if outcome.used_vss { "yes" } else { "no" });
    for w in outcome.warnings.iter().take(20) {
        println!("warning:   {w}");
    }
    Ok(())
}

fn console_test() -> Result<()> {
    let cfg = load_config()?;
    if cfg.server.host.is_empty() {
        bail!("no server configured in {}", paths::config_path().display());
    }
    let secret = cfg.server.secret()?;
    let client = pbs_client::PbsClient::new(pbs_client::ServerParams::from_config(&cfg.server, secret)?)?;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let version = client.version().await?;
        println!("Connected: Proxmox Backup Server {version}");
        let stores = client.list_datastores().await?;
        println!("Datastores visible to this token: {}", if stores.is_empty() { "(none)".into() } else { stores.join(", ") });
        if !cfg.server.datastore.is_empty() {
            if stores.iter().any(|s| s == &cfg.server.datastore) {
                let id = cfg.backup.effective_backup_id();
                let snaps = client.list_snapshots(backup_core::BACKUP_TYPE, &id).await.unwrap_or_default();
                println!("Datastore '{}' OK - {} snapshot(s) for host/{id}", cfg.server.datastore, snaps.len());
            } else {
                println!("WARNING: datastore '{}' is not visible to this token", cfg.server.datastore);
            }
        }
        anyhow::Ok(())
    })
}

fn console_fingerprint(args: &[String]) -> Result<()> {
    let host = args.first().context("usage: fingerprint HOST [PORT]")?;
    let port: u16 = args.get(1).map(|p| p.parse()).transpose()?.unwrap_or(8007);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let (fp, subject) = rt.block_on(pbs_client::fetch_fingerprint(host, port))?;
    println!("{subject}\n{fp}");
    Ok(())
}

fn set_secret(args: &[String]) -> Result<()> {
    // Read from standard input by default, so the secret doesn't end up in
    // the shell history or in other users' view of the command line.
    let secret = match args.first().map(String::as_str) {
        None | Some("-") => {
            use std::io::IsTerminal;
            if std::io::stdin().is_terminal() {
                eprint!("Token secret (then Enter): ");
            }
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).context("unable to read the secret")?;
            line
        }
        Some(s) => s.to_string(),
    };
    if secret.trim().is_empty() {
        bail!("no secret given");
    }
    let path = paths::config_path();
    let mut cfg = load_config()?;
    cfg.server.set_secret(secret.trim())?;
    cfg.save(&path).with_context(|| format!("unable to write {} (run as administrator)", path.display()))?;
    println!("Secret stored in {}. Restart the service to pick it up: sc stop PBSAgent && sc start PBSAgent", path.display());
    Ok(())
}

/// Used by the MSI build to obtain the app icon (`write-icon PATH`).
fn write_icon(args: &[String]) -> Result<()> {
    let path = args.first().context("usage: write-icon PATH")?;
    let data = agent_common::icon::ico(agent_common::icon::BRAND_RGB, &[16, 24, 32, 48, 64, 256]);
    std::fs::write(path, data).with_context(|| format!("unable to write {path}"))?;
    Ok(())
}

fn show_config() -> Result<()> {
    let path = paths::config_path();
    let cfg = load_config()?;
    println!("# {}\n{}", path.display(), toml_string(&cfg.redacted())?);
    Ok(())
}

fn toml_string(cfg: &Config) -> Result<String> {
    // Config implements Serialize; reuse the save format.
    let tmp = std::env::temp_dir().join(format!("pbs-agent-cfg-{}.toml", std::process::id()));
    cfg.save(&tmp)?;
    let s = std::fs::read_to_string(&tmp)?;
    let _ = std::fs::remove_file(&tmp);
    Ok(s)
}
