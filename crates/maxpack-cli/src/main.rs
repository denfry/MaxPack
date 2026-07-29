use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{ArgAction, Args, Parser, Subcommand};
use indicatif::{ProgressBar, ProgressStyle};
use maxpack_core::{
    Archive, CancellationToken, PackOptions, Phase, Progress, ProgressCallback, UnpackOptions,
};
use maxpack_format::EntryKind;

#[derive(Parser, Debug)]
#[command(
    name = "maxpack",
    version,
    about = "MaxPack lossless archive tool",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Pack files and directories into an MXP archive.
    Pack(PackArgs),
    /// Extract an MXP archive.
    Unpack(UnpackArgs),
    /// List archive contents without decompressing data blocks.
    List {
        /// MXP archive to inspect.
        archive: PathBuf,
    },
    /// Fully decode and verify an MXP archive without writing files.
    Test {
        /// MXP archive to verify.
        archive: PathBuf,
    },
}

#[derive(Args, Debug)]
struct PackArgs {
    /// Input files or directories.
    #[arg(required = true)]
    input: Vec<PathBuf>,

    /// Output MXP archive.
    #[arg(short, long)]
    output: PathBuf,

    /// Use zstd level 19 (phase-1 fast profile).
    #[arg(long, action = ArgAction::SetTrue, conflicts_with = "max")]
    fast: bool,

    /// Use the strongest phase-1 zstd profile. This is the default.
    #[arg(long, action = ArgAction::SetTrue, conflicts_with = "fast")]
    max: bool,

    /// Decode the temporary archive and compare all hashes before commit.
    #[arg(long)]
    verify: bool,

    /// Maximum worker count. Phase 1 writes one block at a time.
    #[arg(long, default_value_t = default_threads(), value_parser = parse_threads)]
    threads: usize,

    /// Memory budget, such as 8G or 512M.
    #[arg(long, default_value = "8G", value_parser = parse_bytes)]
    memory: u64,
}

#[derive(Args, Debug)]
struct UnpackArgs {
    /// MXP archive to extract.
    archive: PathBuf,

    /// Destination directory.
    #[arg(short = 'd', long)]
    directory: PathBuf,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("maxpack: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> maxpack_core::Result<()> {
    let cancellation = CancellationToken::default();
    let signal_token = cancellation.clone();
    ctrlc::set_handler(move || signal_token.cancel()).map_err(|error| {
        maxpack_core::Error::InvalidInput(format!("failed to install Ctrl+C handler: {error}"))
    })?;

    match cli.command {
        Command::Pack(args) => {
            let progress_bar = progress_bar();
            let reporter = reporter(progress_bar.clone());
            let level = if args.fast { 19 } else { 22 };
            let summary = maxpack_core::pack(
                &args.input,
                &args.output,
                &PackOptions {
                    zstd_level: level,
                    verify: args.verify,
                    threads: args.threads,
                    memory_limit: args.memory,
                },
                &cancellation,
                reporter.as_ref(),
            )?;
            progress_bar.finish_and_clear();
            println!(
                "packed {} entries: {} -> {} bytes ({:.3}%), verified={}",
                summary.entries,
                summary.logical_bytes,
                summary.archive_bytes,
                ratio(summary.archive_bytes, summary.logical_bytes),
                summary.verified
            );
            println!(
                "effective profile: zstd level {}, 1 streaming worker ({} requested)",
                summary.effective_zstd_level, args.threads
            );
            let _ = args.max;
        }
        Command::Unpack(args) => {
            let archive = Archive::open(&args.archive)?;
            let progress_bar = progress_bar();
            let reporter = reporter(progress_bar.clone());
            let summary = archive.unpack(
                &args.directory,
                &UnpackOptions,
                &cancellation,
                reporter.as_ref(),
            )?;
            progress_bar.finish_and_clear();
            println!(
                "unpacked {} entries ({} bytes) to {}",
                summary.entries,
                summary.logical_bytes,
                summary.destination.display()
            );
        }
        Command::List { archive } => {
            let archive = Archive::open(&archive)?;
            let info = archive.info();
            for entry in info.entries {
                let kind = match entry.kind {
                    EntryKind::File => "file",
                    EntryKind::Directory => "dir ",
                    EntryKind::Symlink => "link",
                };
                println!("{kind} {:>12}  {}", entry.size, entry.path);
            }
            println!(
                "{} logical bytes, {} archive bytes; {} zstd blocks, {} stored blocks",
                info.logical_bytes, info.archive_bytes, info.zstd_blocks, info.store_blocks
            );
        }
        Command::Test { archive } => {
            let archive = Archive::open(&archive)?;
            let progress_bar = progress_bar();
            let reporter = reporter(progress_bar.clone());
            let summary = archive.test(&cancellation, reporter.as_ref())?;
            progress_bar.finish_and_clear();
            println!(
                "archive is healthy: {} files, {} bytes verified",
                summary.files, summary.logical_bytes
            );
        }
    }
    Ok(())
}

fn reporter(progress_bar: ProgressBar) -> Arc<ProgressCallback> {
    Arc::new(move |event: Progress| {
        progress_bar.set_length(event.total);
        progress_bar.set_position(event.processed.min(event.total));
        let stage = match event.phase {
            Phase::Scan => "scan",
            Phase::Pack => "pack",
            Phase::Verify => "verify",
            Phase::Unpack => "unpack",
            Phase::Test => "test",
        };
        let ratio_text = if event.processed == 0 || event.stored == 0 {
            String::from("--")
        } else {
            format!("{:.2}%", ratio(event.stored, event.processed))
        };
        progress_bar.set_message(format!("{stage} ratio={ratio_text}"));
    })
}

fn progress_bar() -> ProgressBar {
    let bar = ProgressBar::new(0);
    bar.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} {msg:20} [{bar:36.cyan/blue}] {bytes}/{total_bytes} \
             {bytes_per_sec} ETA {eta}",
        )
        .expect("static progress template is valid")
        .progress_chars("=>-"),
    );
    bar
}

fn ratio(stored: u64, logical: u64) -> f64 {
    if logical == 0 {
        if stored == 0 { 0.0 } else { 100.0 }
    } else {
        stored as f64 * 100.0 / logical as f64
    }
}

fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
}

fn parse_threads(value: &str) -> Result<usize, String> {
    let value: usize = value
        .parse()
        .map_err(|_| "threads must be a positive integer".to_owned())?;
    if value == 0 {
        Err("threads must be at least 1".to_owned())
    } else {
        Ok(value)
    }
}

fn parse_bytes(value: &str) -> Result<u64, String> {
    let normalized = value.trim().to_ascii_uppercase();
    let (number, multiplier) = if let Some(number) = normalized.strip_suffix("GIB") {
        (number, 1024_u64.pow(3))
    } else if let Some(number) = normalized.strip_suffix("GB") {
        (number, 1000_u64.pow(3))
    } else if let Some(number) = normalized.strip_suffix('G') {
        (number, 1024_u64.pow(3))
    } else if let Some(number) = normalized.strip_suffix("MIB") {
        (number, 1024_u64.pow(2))
    } else if let Some(number) = normalized.strip_suffix("MB") {
        (number, 1000_u64.pow(2))
    } else if let Some(number) = normalized.strip_suffix('M') {
        (number, 1024_u64.pow(2))
    } else if let Some(number) = normalized.strip_suffix("KIB") {
        (number, 1024)
    } else if let Some(number) = normalized.strip_suffix("KB") {
        (number, 1000)
    } else if let Some(number) = normalized.strip_suffix('K') {
        (number, 1024)
    } else {
        (normalized.as_str(), 1)
    };
    let number: u64 = number
        .trim()
        .parse()
        .map_err(|_| format!("invalid memory size: {value}"))?;
    number
        .checked_mul(multiplier)
        .ok_or_else(|| "memory size is too large".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_memory_sizes() {
        assert_eq!(parse_bytes("8G").unwrap(), 8 * 1024_u64.pow(3));
        assert_eq!(parse_bytes("512 MiB").unwrap(), 512 * 1024_u64.pow(2));
        assert!(parse_bytes("lots").is_err());
    }
}
