//! Logging to daily rolling files (and optionally the console).

use agent_common::paths;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::fmt::time::ChronoLocal;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

pub fn init(console: bool) -> Option<WorkerGuard> {
    let filter = EnvFilter::try_from_env("PBS_AGENT_LOG").unwrap_or_else(|_| EnvFilter::new("info,h2=warn,hyper=warn,rustls=warn"));
    let timer = ChronoLocal::new("%Y-%m-%d %H:%M:%S".to_string());

    let _ = std::fs::create_dir_all(paths::logs_dir());
    let file = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(paths::LOG_FILE_PREFIX)
        .filename_suffix(paths::LOG_FILE_SUFFIX)
        .max_log_files(14)
        .build(paths::logs_dir());

    let (file_layer, guard) = match file {
        Ok(appender) => {
            let (nb, guard) = tracing_appender::non_blocking(appender);
            (Some(fmt::layer().with_writer(nb).with_ansi(false).with_target(false).with_timer(timer.clone())), Some(guard))
        }
        Err(err) => {
            eprintln!("unable to open log directory: {err}");
            (None, None)
        }
    };
    let console_layer = console.then(|| fmt::layer().with_target(false).with_timer(timer));

    let _ = tracing_subscriber::registry().with(filter).with(file_layer).with(console_layer).try_init();
    guard
}

/// The last `n` lines of the newest log files.
pub fn tail(n: usize) -> Vec<String> {
    let n = n.clamp(1, 5000);
    let mut lines: Vec<String> = Vec::new();
    for file in paths::log_files().into_iter().take(3) {
        let Ok(data) = read_tail(&file, 2 * 1024 * 1024) else { continue };
        let mut chunk: Vec<String> = String::from_utf8_lossy(&data).lines().map(String::from).collect();
        chunk.append(&mut lines);
        lines = chunk;
        if lines.len() >= n {
            break;
        }
    }
    let skip = lines.len().saturating_sub(n);
    lines.split_off(skip)
}

fn read_tail(path: &std::path::Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    if len > max {
        f.seek(SeekFrom::Start(len - max))?;
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    if len > max {
        // drop the partial first line
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            buf.drain(..=pos);
        }
    }
    Ok(buf)
}
