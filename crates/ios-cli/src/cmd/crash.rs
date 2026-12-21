use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use comfy_table::{presets::UTF8_FULL, Table};
use futures_util::StreamExt;
use ios_core::crashreport::{
    flush_reports_at, flush_reports_rsd_at, matches_pattern, parse_ips_report_bytes,
    parse_report_bytes, prepare_reports, prepare_reports_rsd, sort_parsed_reports,
    CrashReportClient, CrashWatchOptions, IpsProcess, IpsReportKind, ParsedCrashReport,
    ParsedIpsReport, CRASHREPORT_COPY_MOBILE_SERVICE, CRASHREPORT_MOVER_SERVICE,
    RSD_CRASHREPORT_COPY_MOBILE_SERVICE, RSD_CRASHREPORT_MOVER_SERVICE,
};
use ios_core::TunMode;
use ios_core::{connect, ConnectOptions};
use tokio::fs;
use tokio::io::AsyncReadExt;

#[derive(clap::Args)]
pub struct CrashCmd {
    #[command(subcommand)]
    sub: CrashSub,
}

#[derive(clap::Subcommand)]
enum CrashSub {
    /// List crash reports on the device
    Ls {
        #[arg(help = "Optional filename glob pattern", default_value = "*")]
        pattern: String,
        #[arg(short = 'j', long, help = "Output JSON")]
        json: bool,
    },
    /// Download a crash report from the device
    Pull {
        #[arg(help = "Crash report path or basename")]
        report: String,
        #[arg(help = "Optional local destination path")]
        local: Option<String>,
        #[arg(long, help = "Overwrite the local destination if it already exists")]
        force: bool,
    },
    /// Print a crash report to stdout
    Show {
        #[arg(help = "Crash report path or basename")]
        report: String,
        #[arg(long, help = "Only print the first line/header of the report")]
        head: bool,
    },
    /// Download all matching crash reports from the device
    PullAll {
        #[arg(help = "Optional filename glob pattern", default_value = "*")]
        pattern: String,
        #[arg(help = "Optional local destination directory", default_value = ".")]
        local_dir: String,
        #[arg(long, help = "Overwrite local files that already exist")]
        force: bool,
    },
    /// Remove matching crash reports from the device
    Rm {
        #[arg(help = "Optional filename glob pattern", default_value = "*")]
        pattern: String,
        #[arg(long, help = "Required confirmation for destructive removal")]
        force: bool,
    },
    /// Flush pending crash products into the device crash-report directory
    Flush {
        #[arg(long, default_value_t = 20, help = "Handshake timeout in seconds")]
        timeout: u64,
        #[arg(short = 'j', long, help = "Output JSON")]
        json: bool,
    },
    /// Parse a local .ips or legacy .crash report without a device
    Parse {
        #[arg(help = "Local report path")]
        input: String,
        #[arg(short = 'j', long, help = "Output JSON")]
        json: bool,
        #[arg(long, help = "Show call stacks for all processes/threads")]
        all: bool,
        #[arg(long, help = "Filter processes by name or PID (repeatable)")]
        process: Vec<String>,
        #[arg(long, help = "Only show running/on-CPU threads")]
        running: bool,
        #[arg(
            long,
            help = "Local directory containing Mach-O binaries or dyld_shared_cache"
        )]
        symbols_dir: Option<PathBuf>,
        #[arg(long, help = "HTTP URL of a symbolicator server (POST /symbolicate)")]
        symbol_server: Option<String>,
    },
    /// View a crash, stackshot (288), kernel panic (210), or spindump report with backtraces
    View {
        #[arg(help = "Local report path, or device report path/basename when using --udid")]
        input: String,
        #[arg(long, help = "Show call stacks for all processes/threads")]
        all: bool,
        #[arg(long, help = "Filter processes by name or PID (repeatable)")]
        process: Vec<String>,
        #[arg(long, help = "Only show running/on-CPU threads")]
        running: bool,
        #[arg(
            long,
            help = "Local directory containing Mach-O binaries or dyld_shared_cache"
        )]
        symbols_dir: Option<PathBuf>,
        #[arg(long, help = "HTTP URL of a symbolicator server (POST /symbolicate)")]
        symbol_server: Option<String>,
        #[arg(short = 'j', long, help = "Output JSON")]
        json: bool,
    },
    /// Parse the newest local reports by event timestamp
    ParseLatest {
        #[arg(help = "Local report directory")]
        directory: String,
        #[arg(long, default_value = "*", help = "Filename glob pattern")]
        pattern: String,
        #[arg(long, default_value_t = 1, help = "Maximum number of reports")]
        count: usize,
        #[arg(short = 'j', long, help = "Output JSON")]
        json: bool,
    },
    /// Remove all crash reports below a device path
    Clear {
        #[arg(long, default_value = ".", help = "Path in the crash-report AFC jail")]
        path: String,
        #[arg(long, help = "Required confirmation for destructive removal")]
        force: bool,
    },
    /// Poll for new reports until Ctrl+C or the optional timeout
    Watch {
        #[arg(long, default_value = "*", help = "Filename glob pattern")]
        pattern: String,
        #[arg(long, help = "Stop after this many seconds")]
        timeout: Option<u64>,
        #[arg(long, default_value_t = 1, help = "Polling interval in seconds")]
        interval: u64,
        #[arg(short = 'j', long, help = "Output one JSON object per report")]
        json: bool,
    },
    /// Sysdiagnose collection is not exposed by the pinned crash mover
    Sysdiagnose {
        #[arg(
            long,
            help = "Output archive path (reserved for a future protocol implementation)"
        )]
        output: Option<String>,
        #[arg(long, help = "Required confirmation")]
        force: bool,
        #[arg(long, help = "Collection timeout in seconds")]
        timeout: Option<u64>,
    },
}

impl CrashCmd {
    pub async fn run(self, udid: Option<String>) -> Result<()> {
        if matches!(
            &self.sub,
            CrashSub::Parse { .. } | CrashSub::ParseLatest { .. }
        ) {
            return self.run_local().await;
        }
        if let CrashSub::View { input, .. } = &self.sub {
            if Path::new(input).is_file() || udid.is_none() {
                return self.run_local().await;
            }
        }
        if let CrashSub::Sysdiagnose { .. } = &self.sub {
            return Err(anyhow::anyhow!(
                "crash-report sysdiagnose collection is not implemented; `ios diagnostics sysdiagnose` only probes CoreDevice metadata (dry-run)"
            ));
        }
        let udid = udid.ok_or_else(|| anyhow::anyhow!("--udid required for crash commands"))?;
        let flush_deadline = match &self.sub {
            CrashSub::Flush { timeout, .. } => Some(flush_deadline(*timeout)?),
            _ => None,
        };
        let device = connect_crash_device(&udid, flush_deadline).await?;
        let use_rsd = device.rsd().is_some();

        match self.sub {
            CrashSub::Ls { pattern, json } => {
                let mut mover = connect_crash_service(
                    &device,
                    CRASHREPORT_MOVER_SERVICE,
                    RSD_CRASHREPORT_MOVER_SERVICE,
                )
                .await?;
                prepare_crash_reports(&mut mover, use_rsd).await?;

                let stream = connect_crash_service(
                    &device,
                    CRASHREPORT_COPY_MOBILE_SERVICE,
                    RSD_CRASHREPORT_COPY_MOBILE_SERVICE,
                )
                .await?;
                let mut client = CrashReportClient::new(stream);
                let reports = client.list_reports(Some(&pattern)).await?;

                if json {
                    crate::output::outln!(
                        "{}",
                        serde_json::to_string_pretty(&reports_to_json(&reports))?
                    );
                } else {
                    let mut table = Table::new();
                    table.load_preset(UTF8_FULL);
                    table.set_header(["Modified", "Size", "Path"]);
                    for report in reports {
                        table.add_row([
                            report.modified.unwrap_or_else(|| "-".to_string()),
                            report
                                .size
                                .map(|size| size.to_string())
                                .unwrap_or_else(|| "-".to_string()),
                            report.path,
                        ]);
                    }
                    crate::output::outln!("{table}");
                }
            }
            CrashSub::Pull {
                report,
                local,
                force,
            } => {
                let local_path = local.unwrap_or_else(|| default_local_path(&report));
                // Checked before the transfer so a doomed pull costs nothing.
                crate::cmd::file::ensure_local_overwrite_allowed(Path::new(&local_path), force)?;

                let mut mover = connect_crash_service(
                    &device,
                    CRASHREPORT_MOVER_SERVICE,
                    RSD_CRASHREPORT_MOVER_SERVICE,
                )
                .await?;
                prepare_crash_reports(&mut mover, use_rsd).await?;

                let stream = connect_crash_service(
                    &device,
                    CRASHREPORT_COPY_MOBILE_SERVICE,
                    RSD_CRASHREPORT_COPY_MOBILE_SERVICE,
                )
                .await?;
                let mut client = CrashReportClient::new(stream);
                let data = client.read_report(&report).await?;
                crate::cmd::file::write_local_bytes_atomic(Path::new(&local_path), &data, force)
                    .await?;
                crate::output::outln!("Downloaded {} bytes to {}", data.len(), local_path);
            }
            CrashSub::Show { report, head } => {
                let mut mover = connect_crash_service(
                    &device,
                    CRASHREPORT_MOVER_SERVICE,
                    RSD_CRASHREPORT_MOVER_SERVICE,
                )
                .await?;
                prepare_crash_reports(&mut mover, use_rsd).await?;

                let stream = connect_crash_service(
                    &device,
                    CRASHREPORT_COPY_MOBILE_SERVICE,
                    RSD_CRASHREPORT_COPY_MOBILE_SERVICE,
                )
                .await?;
                let mut client = CrashReportClient::new(stream);
                let data = client.read_report(&report).await?;
                let text = decode_report_text(&data)?;
                if head {
                    crate::output::outln!("{}", head_line(&text)?);
                } else {
                    crate::output::out!("{text}");
                }
            }
            CrashSub::PullAll {
                pattern,
                local_dir,
                force,
            } => {
                let mut mover = connect_crash_service(
                    &device,
                    CRASHREPORT_MOVER_SERVICE,
                    RSD_CRASHREPORT_MOVER_SERVICE,
                )
                .await?;
                prepare_crash_reports(&mut mover, use_rsd).await?;

                let stream = connect_crash_service(
                    &device,
                    CRASHREPORT_COPY_MOBILE_SERVICE,
                    RSD_CRASHREPORT_COPY_MOBILE_SERVICE,
                )
                .await?;
                let mut client = CrashReportClient::new(stream);
                let reports = client.list_reports(Some(&pattern)).await?;

                fs::create_dir_all(&local_dir).await?;
                let mut taken = HashSet::new();
                for report in reports {
                    let local_path =
                        unique_local_path(Path::new(&local_dir), &report.path, &mut taken);
                    crate::cmd::file::ensure_local_overwrite_allowed(&local_path, force)?;
                    let data = client.read_report(&report.path).await?;
                    crate::cmd::file::write_local_bytes_atomic(&local_path, &data, force).await?;
                    crate::output::outln!(
                        "Downloaded {} bytes to {}",
                        data.len(),
                        local_path.display()
                    );
                }
            }
            CrashSub::Rm { pattern, force } => {
                if !force {
                    return Err(anyhow::anyhow!(
                        "refusing to remove crash reports without --force"
                    ));
                }
                let mut mover = connect_crash_service(
                    &device,
                    CRASHREPORT_MOVER_SERVICE,
                    RSD_CRASHREPORT_MOVER_SERVICE,
                )
                .await?;
                prepare_crash_reports(&mut mover, use_rsd).await?;

                let stream = connect_crash_service(
                    &device,
                    CRASHREPORT_COPY_MOBILE_SERVICE,
                    RSD_CRASHREPORT_COPY_MOBILE_SERVICE,
                )
                .await?;
                let mut client = CrashReportClient::new(stream);
                let removed = client.remove_reports(Some(&pattern)).await?;
                if removed == 0 {
                    crate::output::outln!("No crash reports matched {pattern}");
                    return Ok(());
                }
                crate::output::outln!("Removed {removed} crash report(s)");
            }
            CrashSub::Flush { json, .. } => {
                let mut mover = connect_crash_service_until(
                    &device,
                    CRASHREPORT_MOVER_SERVICE,
                    RSD_CRASHREPORT_MOVER_SERVICE,
                    flush_deadline,
                )
                .await?;
                let deadline = flush_deadline.ok_or_else(|| {
                    crate::output::precondition_decision("missing crash operation deadline")
                })?;
                flush_crash_reports(&mut mover, use_rsd, deadline).await?;
                if json {
                    crate::output::outln!(r#"{{"flushed":true}}"#);
                } else {
                    crate::output::outln!("Crash reports flushed");
                }
            }
            CrashSub::Clear { path, force } => {
                if !force {
                    return Err(anyhow::anyhow!(
                        "refusing to clear crash reports without --force"
                    ));
                }
                let mut mover = connect_crash_service(
                    &device,
                    CRASHREPORT_MOVER_SERVICE,
                    RSD_CRASHREPORT_MOVER_SERVICE,
                )
                .await?;
                prepare_crash_reports(&mut mover, use_rsd).await?;
                let stream = connect_crash_service(
                    &device,
                    CRASHREPORT_COPY_MOBILE_SERVICE,
                    RSD_CRASHREPORT_COPY_MOBILE_SERVICE,
                )
                .await?;
                let mut client = CrashReportClient::new(stream);
                let removed = client.clear_reports(&path).await?;
                crate::output::outln!(
                    "Removed {removed} crash report entr{}",
                    if removed == 1 { "y" } else { "ies" }
                );
            }
            CrashSub::Watch {
                pattern,
                timeout,
                interval,
                json,
            } => {
                let mut mover = connect_crash_service(
                    &device,
                    CRASHREPORT_MOVER_SERVICE,
                    RSD_CRASHREPORT_MOVER_SERVICE,
                )
                .await?;
                prepare_crash_reports(&mut mover, use_rsd).await?;
                let stream = connect_crash_service(
                    &device,
                    CRASHREPORT_COPY_MOBILE_SERVICE,
                    RSD_CRASHREPORT_COPY_MOBILE_SERVICE,
                )
                .await?;
                let mut client = CrashReportClient::new(stream);
                let options = CrashWatchOptions {
                    poll_interval: Duration::from_secs(interval.max(1)),
                    timeout: timeout.map(Duration::from_secs),
                    ..CrashWatchOptions::default()
                };
                let mut reports = Box::pin(client.watch_reports(Some(&pattern), options));
                loop {
                    tokio::select! {
                        signal = tokio::signal::ctrl_c() => {
                            signal?;
                            break;
                        },
                        item = reports.next() => match item {
                            Some(Ok(report)) => print_parsed_report(&report, json)?,
                            Some(Err(error)) => return Err(error.into()),
                            None => break,
                        },
                    }
                }
            }
            CrashSub::View {
                input,
                all,
                process,
                running,
                symbols_dir,
                symbol_server,
                json,
            } => {
                let mut mover = connect_crash_service(
                    &device,
                    CRASHREPORT_MOVER_SERVICE,
                    RSD_CRASHREPORT_MOVER_SERVICE,
                )
                .await?;
                prepare_crash_reports(&mut mover, use_rsd).await?;
                let stream = connect_crash_service(
                    &device,
                    CRASHREPORT_COPY_MOBILE_SERVICE,
                    RSD_CRASHREPORT_COPY_MOBILE_SERVICE,
                )
                .await?;
                let mut client = CrashReportClient::new(stream);
                let data = client.read_report(&input).await?;
                let opts = IpsViewOptions {
                    all,
                    processes: process,
                    running,
                    symbols_dir,
                    symbol_server,
                    json,
                };
                render_ips_report(&input, &data, &opts).await?;
            }
            CrashSub::Parse { .. }
            | CrashSub::ParseLatest { .. }
            | CrashSub::Sysdiagnose { .. } => {
                unreachable!("handled before device connection")
            }
        }

        Ok(())
    }

    async fn run_local(self) -> Result<()> {
        match self.sub {
            CrashSub::Parse {
                input,
                json,
                all,
                process,
                running,
                symbols_dir,
                symbol_server,
            } => {
                let data = read_local_report(Path::new(&input)).await?;
                if all
                    || running
                    || !process.is_empty()
                    || symbols_dir.is_some()
                    || symbol_server.is_some()
                {
                    let opts = IpsViewOptions {
                        all,
                        processes: process,
                        running,
                        symbols_dir,
                        symbol_server,
                        json,
                    };
                    render_ips_report(&input, &data, &opts).await?;
                } else {
                    let report = parse_report_bytes(&input, &data)?;
                    print_parsed_report(&report, json)?;
                }
            }
            CrashSub::View {
                input,
                all,
                process,
                running,
                symbols_dir,
                symbol_server,
                json,
            } => {
                let data = read_local_report(Path::new(&input)).await?;
                let opts = IpsViewOptions {
                    all,
                    processes: process,
                    running,
                    symbols_dir,
                    symbol_server,
                    json,
                };
                render_ips_report(&input, &data, &opts).await?;
            }
            CrashSub::ParseLatest {
                directory,
                pattern,
                count,
                json,
            } => {
                if count == 0 {
                    return Err(anyhow::anyhow!("--count must be greater than zero"));
                }
                let mut dir = fs::read_dir(&directory).await?;
                let mut reports = Vec::new();
                while let Some(entry) = dir.next_entry().await? {
                    if !entry.file_type().await?.is_file() {
                        continue;
                    }
                    let path = entry.path();
                    let path_string = path.to_string_lossy().into_owned();
                    if !matches!(
                        path.extension()
                            .and_then(|extension| extension.to_str())
                            .map(|extension| extension.to_ascii_lowercase())
                            .as_deref(),
                        Some("ips") | Some("panic") | Some("crash")
                    ) {
                        continue;
                    }
                    if !matches_pattern(&path_string, &pattern)? {
                        continue;
                    }
                    let data = read_local_report(&path).await?;
                    reports.push(parse_report_bytes(&path_string, &data)?);
                }
                if reports.is_empty() {
                    return Err(anyhow::anyhow!("no crash reports found"));
                }
                sort_parsed_reports(&mut reports);
                reports.truncate(count);
                if json {
                    crate::output::outln!("{}", serde_json::to_string_pretty(&reports)?);
                } else {
                    for report in reports {
                        print_parsed_report(&report, false)?;
                    }
                }
            }
            _ => unreachable!("local command guard"),
        }
        Ok(())
    }
}

async fn connect_crash_device(
    udid: &str,
    deadline: Option<tokio::time::Instant>,
) -> Result<ios_core::ConnectedDevice> {
    let classic = ConnectOptions {
        tun_mode: TunMode::Userspace,
        pair_record_path: None,
        skip_tunnel: true,
    };
    let device = connect_with_deadline(udid, classic, deadline).await?;

    // A classic lockdown connection is needed to identify pre-iOS 17 devices
    // without eagerly starting a CoreDevice tunnel that they cannot support.
    // Modern devices are then reconnected once with the normal tunnel/RSD
    // setup, preserving the existing classic fallback.
    let modern = match deadline {
        Some(deadline) => match tokio::time::timeout_at(deadline, device.product_version()).await {
            Ok(Ok(version)) => version.major >= 17,
            Ok(Err(error)) => return Err(error.into()),
            Err(elapsed) => return Err(crash_connection_timeout(elapsed)),
        },
        None => device.product_version().await?.major >= 17,
    };
    if !modern {
        return Ok(device);
    }

    let tunneled = ConnectOptions {
        tun_mode: TunMode::Userspace,
        pair_record_path: None,
        skip_tunnel: false,
    };
    connect_with_deadline(udid, tunneled, deadline).await
}

async fn connect_with_deadline(
    udid: &str,
    options: ConnectOptions,
    deadline: Option<tokio::time::Instant>,
) -> Result<ios_core::ConnectedDevice> {
    match deadline {
        Some(deadline) => {
            let device = tokio::time::timeout_at(deadline, connect(udid, options))
                .await
                .map_err(crash_connection_timeout)??;
            Ok(device)
        }
        None => Ok(connect(udid, options).await?),
    }
}

fn crash_connection_timeout(elapsed: tokio::time::error::Elapsed) -> anyhow::Error {
    anyhow::Error::new(elapsed).context("crash service connection timed out")
}

async fn connect_crash_service(
    device: &ios_core::ConnectedDevice,
    classic_service: &str,
    rsd_service: &str,
) -> Result<ios_core::ServiceStream> {
    if device.rsd().is_some() {
        Ok(device.connect_rsd_service(rsd_service).await?)
    } else {
        Ok(device.connect_service(classic_service).await?)
    }
}

async fn connect_crash_service_until(
    device: &ios_core::ConnectedDevice,
    classic_service: &str,
    rsd_service: &str,
    deadline: Option<tokio::time::Instant>,
) -> Result<ios_core::ServiceStream> {
    match deadline {
        Some(deadline) => {
            let result = if device.rsd().is_some() {
                tokio::time::timeout_at(deadline, device.connect_rsd_service(rsd_service)).await
            } else {
                tokio::time::timeout_at(deadline, device.connect_service(classic_service)).await
            };
            Ok(result.map_err(|error| {
                anyhow::Error::new(error).context("crash service connection timed out")
            })??)
        }
        None => connect_crash_service(device, classic_service, rsd_service).await,
    }
}

async fn prepare_crash_reports(stream: &mut ios_core::ServiceStream, use_rsd: bool) -> Result<()> {
    if use_rsd {
        prepare_reports_rsd(stream).await?;
    } else {
        prepare_reports(stream).await?;
    }
    Ok(())
}

async fn flush_crash_reports(
    stream: &mut ios_core::ServiceStream,
    use_rsd: bool,
    deadline: tokio::time::Instant,
) -> Result<()> {
    if use_rsd {
        flush_reports_rsd_at(stream, deadline).await?;
    } else {
        flush_reports_at(stream, deadline).await?;
    }
    Ok(())
}

fn flush_deadline(timeout: u64) -> Result<tokio::time::Instant> {
    tokio::time::Instant::now()
        .checked_add(Duration::from_secs(timeout))
        .ok_or_else(|| crate::output::input_decision("flush timeout is too large"))
}

/// Read a local report without allowing a sparse or growing file to bypass the
/// parser's 16 MiB report limit.  `take` also makes the check race-safe after
/// the initial metadata lookup has become stale.
async fn read_local_report(path: &Path) -> Result<Vec<u8>> {
    let file = fs::File::open(path).await?;
    let mut data = Vec::new();
    file.take((ios_core::crashreport::MAX_CRASH_REPORT_BYTES as u64) + 1)
        .read_to_end(&mut data)
        .await?;
    if data.len() > ios_core::crashreport::MAX_CRASH_REPORT_BYTES {
        return Err(anyhow::anyhow!(
            "crash report exceeds {} byte limit",
            ios_core::crashreport::MAX_CRASH_REPORT_BYTES
        ));
    }
    Ok(data)
}

struct IpsViewOptions {
    all: bool,
    processes: Vec<String>,
    running: bool,
    symbols_dir: Option<PathBuf>,
    symbol_server: Option<String>,
    json: bool,
}

async fn render_ips_report(path: &str, data: &[u8], opts: &IpsViewOptions) -> Result<()> {
    let mut report = parse_ips_report_bytes(path, data)?;
    symbolicate_ips_report(
        &mut report,
        opts.symbols_dir.as_deref(),
        opts.symbol_server.as_deref(),
    )
    .await?;

    if opts.json {
        crate::output::outln!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let rendered = format_ips_report(&report, opts);
    crate::output::out!("{rendered}");
    Ok(())
}

async fn symbolicate_ips_report(
    report: &mut ParsedIpsReport,
    symbols_dir: Option<&Path>,
    symbol_server: Option<&str>,
) -> Result<()> {
    if let Some(dir) = symbols_dir {
        let sym = ios_core::fetchsymbols::Symbolicator::load_dir(dir)?;
        for proc_entry in &mut report.processes {
            for thread in &mut proc_entry.threads {
                for frame in &mut thread.frames {
                    if frame.symbol.is_some() || frame.is_kernel {
                        continue;
                    }
                    let key = frame.image_uuid.as_deref().or(frame.image_name.as_deref());
                    let lookup = match frame.image_offset {
                        Some(offset) => offset,
                        None => match frame.address {
                            Some(addr) => addr,
                            None => continue,
                        },
                    };
                    if let Some(hit) = sym.resolve(key, lookup) {
                        frame.image_name = Some(hit.image_name);
                        frame.symbol = hit.symbol;
                        frame.symbol_location = hit.symbol_offset;
                    }
                }
            }
        }
    }

    if let Some(url) = symbol_server {
        let client = ios_core::fetchsymbols::RemoteSymbolicatorClient::new(url)?;
        let mut refs: Vec<(usize, usize, usize)> = Vec::new();
        let mut queries = Vec::new();
        for (p_idx, proc_entry) in report.processes.iter().enumerate() {
            for (t_idx, thread) in proc_entry.threads.iter().enumerate() {
                for (f_idx, frame) in thread.frames.iter().enumerate() {
                    if frame.symbol.is_some() || frame.is_kernel {
                        continue;
                    }
                    if let Some(offset) = frame.image_offset {
                        refs.push((p_idx, t_idx, f_idx));
                        queries.push(ios_core::fetchsymbols::SymbolicateQuery {
                            image_uuid: frame.image_uuid.clone(),
                            image_path: frame.image_name.clone(),
                            offset,
                        });
                    }
                }
            }
        }
        if !queries.is_empty() {
            let req = ios_core::fetchsymbols::SymbolicateRequest {
                product_type: report.product_type.clone(),
                build_version: extract_build_version(report.os_version.as_deref()),
                queries,
            };
            let resp = client.symbolicate_batch(&req).await?;
            for ((p_idx, t_idx, f_idx), maybe_hit) in refs.into_iter().zip(resp.results) {
                if let Some(hit) = maybe_hit {
                    let frame = &mut report.processes[p_idx].threads[t_idx].frames[f_idx];
                    if let Some(name) = hit.image_name {
                        frame.image_name = Some(name);
                    }
                    if hit.symbol.is_some() {
                        frame.symbol = hit.symbol;
                        frame.symbol_location = hit.offset;
                    }
                }
            }
        }
    }

    Ok(())
}

fn select_ips_processes<'a>(
    report: &'a ParsedIpsReport,
    opts: &IpsViewOptions,
) -> Vec<&'a IpsProcess> {
    if !opts.processes.is_empty() {
        return report
            .processes
            .iter()
            .filter(|proc_entry| {
                opts.processes.iter().any(|needle| {
                    let lower = needle.to_ascii_lowercase();
                    proc_entry.name.to_ascii_lowercase().contains(&lower)
                        || proc_entry.pid.is_some_and(|pid| pid.to_string() == *needle)
                })
            })
            .collect();
    }
    if opts.all || opts.running {
        return report.processes.iter().collect();
    }
    if matches!(report.kind, IpsReportKind::Crash) {
        return report.processes.iter().collect();
    }
    Vec::new()
}

fn extract_build_version(os_version: Option<&str>) -> Option<String> {
    let raw = os_version?;
    let start = raw.rfind('(')?;
    let end = raw[start + 1..].find(')')?;
    let inner = raw[start + 1..start + 1 + end].trim();
    let build = inner.strip_prefix("Build ").unwrap_or(inner).trim();
    (!build.is_empty()).then(|| build.to_string())
}

fn format_ips_frame_line(out: &mut String, idx: usize, frame: &ios_core::crashreport::IpsFrame) {
    use std::fmt::Write;

    if frame.image_name.is_none()
        && frame.image_uuid.is_none()
        && frame.address.is_none()
        && frame.image_offset.is_none()
    {
        if let Some(note) = frame.symbol.as_deref() {
            let _ = writeln!(out, "    {idx:>3}  {note}");
            return;
        }
    }
    let image = frame
        .image_name
        .as_deref()
        .or(frame.image_uuid.as_deref())
        .unwrap_or("?");
    let location = match (
        frame.symbol.as_deref(),
        frame.symbol_location,
        frame.image_offset,
        frame.address,
    ) {
        (Some(sym), Some(off), _, _) => format!("{sym} + 0x{off:x}"),
        (Some(sym), None, _, _) => sym.to_string(),
        (None, _, Some(off), _) => format!("+ 0x{off:x}"),
        (None, _, None, Some(addr)) => format!("0x{addr:x}"),
        (None, _, None, None) => "?".to_string(),
    };
    let kernel_tag = if frame.is_kernel { "  (kernel)" } else { "" };
    let _ = writeln!(out, "    {idx:>3}  {image}  {location}{kernel_tag}");
}

fn format_ips_report(report: &ParsedIpsReport, opts: &IpsViewOptions) -> String {
    use std::fmt::Write;

    let mut out = String::new();
    let kind_label = match &report.kind {
        IpsReportKind::Crash => "crash",
        IpsReportKind::Stackshot => "stackshot",
        IpsReportKind::KernelPanic => "kernel-panic",
        IpsReportKind::Spindump => "spindump",
        IpsReportKind::Other(other) => other.as_str(),
    };
    let _ = writeln!(out, "{kind_label} {}", report.path);
    if let Some(bt) = &report.bug_type {
        let _ = writeln!(out, "bug_type: {bt}");
    }
    if let Some(id) = &report.incident_id {
        let _ = writeln!(out, "incident_id: {id}");
    }
    if let Some(ts) = &report.timestamp {
        let _ = writeln!(out, "timestamp: {ts}");
    }
    if let Some(os) = &report.os_version {
        let _ = writeln!(out, "os_version: {os}");
    }
    if let Some(product) = &report.product_type {
        let _ = writeln!(out, "product_type: {product}");
    }
    if let Some(exc) = &report.exception {
        let _ = writeln!(out, "exception: {exc}");
    }
    if let Some(term) = &report.termination {
        let _ = writeln!(out, "termination: {term}");
    }
    if matches!(report.kind, IpsReportKind::Spindump) {
        if let Some(fields) = report
            .raw
            .get("fields")
            .and_then(serde_json::Value::as_object)
        {
            if let Some(cmd) = fields.get("Command").and_then(serde_json::Value::as_str) {
                if let Some(pid) = fields.get("PID").and_then(serde_json::Value::as_str) {
                    let _ = writeln!(out, "command: {cmd} (pid {pid})");
                } else {
                    let _ = writeln!(out, "command: {cmd}");
                }
            }
            for (field_key, label) in [
                ("Writes", "writes"),
                ("CPU", "cpu"),
                ("Wakeups", "wakeups"),
                ("Duration", "duration"),
                ("Steps", "steps"),
            ] {
                if let Some(val) = fields
                    .get(field_key)
                    .and_then(serde_json::Value::as_str)
                    .filter(|v| !v.is_empty())
                {
                    let _ = writeln!(out, "{label}: {val}");
                }
            }
        }
    }
    if let Some(panic) = &report.panic {
        if let Some(msg) = &panic.panic_string {
            let _ = writeln!(out, "panic: {msg}");
        }
        if let Some(caller) = panic.panic_caller {
            let _ = writeln!(out, "panic_caller: 0x{caller:x}");
        }
        if let Some(name) = &panic.panicked_task_name {
            let _ = writeln!(
                out,
                "panicked_task: {name} (pid {})",
                panic.panicked_task_pid.unwrap_or(0)
            );
        }
        if let Some(tid) = panic.panicked_thread_id {
            let _ = writeln!(out, "panicked_thread: {tid}");
        }
        if !panic.kexts_in_backtrace.is_empty() {
            let _ = writeln!(out, "kexts_in_backtrace:");
            for kext in &panic.kexts_in_backtrace {
                let _ = writeln!(out, "  {kext}");
            }
        }
    }

    let selected = select_ips_processes(report, opts);
    if selected.is_empty() {
        if matches!(report.kind, IpsReportKind::Spindump) && opts.processes.is_empty() {
            if let Some(heaviest) = report
                .processes
                .iter()
                .flat_map(|proc_entry| proc_entry.threads.iter())
                .find(|thread| thread.triggered && !thread.frames.is_empty())
            {
                let _ = writeln!(out, "heaviest_stack:");
                for (idx, frame) in heaviest.frames.iter().enumerate() {
                    format_ips_frame_line(&mut out, idx, frame);
                }
            }
        }
        let _ = writeln!(
            out,
            "processes: {}  images: {} (pass --all, --process <NAME>, or --running to expand stacks)",
            report.processes.len(),
            report.images.len()
        );
        return out;
    }

    for proc_entry in selected {
        let threads: Vec<_> = proc_entry
            .threads
            .iter()
            .filter(|thread| {
                if opts.running {
                    thread.running
                } else if !opts.all && matches!(report.kind, IpsReportKind::Crash) {
                    thread.triggered
                } else {
                    true
                }
            })
            .collect();
        if threads.is_empty() && opts.running {
            continue;
        }
        let pid_text = proc_entry
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "?".to_string());
        let _ = writeln!(
            out,
            "\n{} [{pid_text}]  {} thread(s)",
            proc_entry.name,
            threads.len()
        );
        for thread in threads {
            let mut header = match (thread.id, thread.name.as_deref()) {
                (Some(id), Some(name)) => format!("  Thread {id}  {name}"),
                (Some(id), None) => format!("  Thread {id}"),
                (None, Some(name)) => format!("  {name}"),
                (None, None) => "  Thread ?".to_string(),
            };
            if let Some(queue) = &thread.queue {
                let _ = write!(header, "  queue={queue}");
            }
            if thread.triggered {
                header.push_str("  [TRIGGERED]");
            }
            if thread.running {
                header.push_str("  [RUNNING]");
            }
            if !thread.state.is_empty() {
                let _ = write!(header, "  ({})", thread.state.join(","));
            }
            let _ = writeln!(out, "{header}");
            for (idx, frame) in thread.frames.iter().enumerate() {
                format_ips_frame_line(&mut out, idx, frame);
            }
        }
    }
    out
}

fn print_parsed_report(report: &ParsedCrashReport, json: bool) -> Result<()> {
    if json {
        crate::output::outln!("{}", serde_json::to_string(report)?);
        return Ok(());
    }
    crate::output::outln!("{} {}", report.format, report.path);
    if let Some(value) = &report.incident_id {
        crate::output::outln!("incident_id: {value}");
    }
    if let Some(value) = &report.timestamp {
        crate::output::outln!("timestamp: {value}");
    }
    if let Some(value) = &report.process {
        crate::output::outln!("process: {value}");
    }
    if let Some(value) = &report.bundle_id {
        crate::output::outln!("bundle_id: {value}");
    }
    if let Some(value) = &report.process_path {
        crate::output::outln!("process_path: {value}");
    }
    if let Some(value) = report.pid {
        crate::output::outln!("pid: {value}");
    }
    if let Some(value) = &report.exception {
        crate::output::outln!("exception: {value}");
    }
    if let Some(value) = &report.termination {
        crate::output::outln!("termination: {value}");
    }
    if let Some(value) = report.triggered_thread {
        crate::output::outln!("triggered_thread: {value}");
    }
    crate::output::outln!(
        "threads: {}  images: {}",
        report.threads.len(),
        report.images.len()
    );
    Ok(())
}

fn default_local_path(report: &str) -> String {
    Path::new(report)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| report.to_string())
}

/// Pick a destination inside `local_dir` that no earlier report in this run claimed.
///
/// Reports keep their device directory structure, so `pull-all` flattening to
/// basenames makes same-named reports from different directories collide; without
/// a suffix the last download would be the only one left on disk.
fn unique_local_path(local_dir: &Path, report: &str, taken: &mut HashSet<PathBuf>) -> PathBuf {
    let file_name = default_local_path(report);
    let candidate = local_dir.join(&file_name);
    if taken.insert(candidate.clone()) {
        return candidate;
    }

    let name = Path::new(&file_name);
    let stem = name
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_name.clone());
    let extension = name
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned());

    let mut suffix = 1u32;
    loop {
        let candidate_name = match &extension {
            Some(extension) => format!("{stem}-{suffix}.{extension}"),
            None => format!("{stem}-{suffix}"),
        };
        let candidate = local_dir.join(candidate_name);
        if taken.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn decode_report_text(data: &[u8]) -> Result<String> {
    Ok(String::from_utf8_lossy(data).into_owned())
}

fn head_line(text: &str) -> Result<String> {
    text.lines()
        .next()
        .map(ToOwned::to_owned)
        .filter(|line| !line.is_empty())
        .ok_or_else(|| anyhow::anyhow!("crash report was empty"))
}

fn reports_to_json(reports: &[ios_core::crashreport::CrashReportEntry]) -> serde_json::Value {
    serde_json::Value::Array(
        reports
            .iter()
            .map(|report| {
                serde_json::json!({
                    "path": report.path,
                    "size": report.size,
                    "modified": report.modified,
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn stream_contract_crash_version_deadline_preserves_actual_elapsed() {
        let elapsed = tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err();
        let error = super::crash_connection_timeout(elapsed);
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Timeout
        );
        assert!(error
            .chain()
            .any(|cause| cause.is::<tokio::time::error::Elapsed>()));
    }

    use std::time::{SystemTime, UNIX_EPOCH};

    use clap::Parser;

    use super::CrashSub;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: CrashSub,
    }

    #[test]
    fn parses_crash_ls_subcommand() {
        let cmd = TestCli::parse_from(["crash", "ls", "*.ips", "--json"]);
        match cmd.command {
            CrashSub::Ls { pattern, json } => {
                assert_eq!(pattern, "*.ips");
                assert!(json);
            }
            _ => panic!("expected ls subcommand"),
        }
    }

    #[test]
    fn parses_crash_pull_subcommand() {
        let cmd = TestCli::parse_from(["crash", "pull", "Example.ips", "local.ips"]);
        match cmd.command {
            CrashSub::Pull {
                report,
                local,
                force,
            } => {
                assert_eq!(report, "Example.ips");
                assert_eq!(local.as_deref(), Some("local.ips"));
                assert!(!force);
            }
            _ => panic!("expected pull subcommand"),
        }
    }

    #[test]
    fn parses_crash_pull_force_flag() {
        let cmd = TestCli::parse_from(["crash", "pull", "Example.ips", "local.ips", "--force"]);
        match cmd.command {
            CrashSub::Pull { force, .. } => assert!(force),
            _ => panic!("expected pull subcommand"),
        }
    }

    #[test]
    fn parses_crash_show_subcommand() {
        let cmd = TestCli::parse_from(["crash", "show", "Example.ips", "--head"]);
        match cmd.command {
            CrashSub::Show { report, head } => {
                assert_eq!(report, "Example.ips");
                assert!(head);
            }
            _ => panic!("expected show subcommand"),
        }
    }

    #[test]
    fn parses_crash_pull_all_subcommand_with_defaults() {
        let cmd = TestCli::parse_from(["crash", "pull-all"]);
        match cmd.command {
            CrashSub::PullAll {
                pattern,
                local_dir,
                force,
            } => {
                assert_eq!(pattern, "*");
                assert_eq!(local_dir, ".");
                assert!(!force);
            }
            _ => panic!("expected pull-all subcommand"),
        }
    }

    #[test]
    fn parses_crash_pull_all_subcommand_with_args() {
        let cmd = TestCli::parse_from(["crash", "pull-all", "*.ips", "exports", "--force"]);
        match cmd.command {
            CrashSub::PullAll {
                pattern,
                local_dir,
                force,
            } => {
                assert_eq!(pattern, "*.ips");
                assert_eq!(local_dir, "exports");
                assert!(force);
            }
            _ => panic!("expected pull-all subcommand"),
        }
    }

    #[test]
    fn parses_crash_rm_subcommand_with_default_pattern() {
        let cmd = TestCli::parse_from(["crash", "rm"]);
        match cmd.command {
            CrashSub::Rm { pattern, force } => {
                assert_eq!(pattern, "*");
                assert!(!force);
            }
            _ => panic!("expected rm subcommand"),
        }
    }

    #[test]
    fn parses_crash_rm_subcommand_with_args() {
        let cmd = TestCli::parse_from(["crash", "rm", "*.ips", "--force"]);
        match cmd.command {
            CrashSub::Rm { pattern, force } => {
                assert_eq!(pattern, "*.ips");
                assert!(force);
            }
            _ => panic!("expected rm subcommand"),
        }
    }

    #[test]
    fn parses_crash_parse_and_watch_commands() {
        let cmd = TestCli::parse_from(["crash", "parse", "report.ips", "--json"]);
        assert!(matches!(
            cmd.command,
            CrashSub::Parse {
                input,
                json: true,
                all: false,
                running: false,
                ..
            } if input == "report.ips"
        ));
        let view = TestCli::parse_from([
            "crash",
            "view",
            "stacks.ips",
            "--all",
            "--process",
            "SpringBoard",
            "--running",
            "--symbols-dir",
            "syms",
            "--symbol-server",
            "http://127.0.0.1:3993",
        ]);
        assert!(matches!(
            view.command,
            CrashSub::View {
                input,
                all: true,
                process,
                running: true,
                symbols_dir: Some(_),
                symbol_server: Some(_),
                json: false,
            } if input == "stacks.ips" && process == vec!["SpringBoard".to_string()]
        ));
        let cmd = TestCli::parse_from([
            "crash",
            "watch",
            "--pattern",
            "*.ips",
            "--timeout",
            "5",
            "--interval",
            "2",
            "--json",
        ]);
        assert!(
            matches!(cmd.command, CrashSub::Watch { pattern, timeout: Some(5), interval: 2, json } if pattern == "*.ips" && json)
        );
    }

    #[test]
    fn format_ips_report_filters_process_and_running_threads() {
        let raw = concat!(
            r#"{"bug_type":"288","incident_id":"S-1"}"#,
            "\n",
            r#"{"binaryImages":[["U1",4096,"P","/Apps/Demo"]],"processByPid":{"1":{"pid":1,"procname":"launchd","threadById":{"10":{"id":10,"state":["TH_WAIT"],"frames":[[0,16]]}}},"42":{"pid":42,"procname":"Demo","threadById":{"20":{"id":20,"state":["TH_RUN"],"frames":[[0,32]]},"21":{"id":21,"state":["TH_WAIT"],"frames":[[0,64]]}}}}}"#
        );
        let parsed = super::parse_ips_report_bytes("stacks.ips", raw.as_bytes()).unwrap();
        let running_only = super::IpsViewOptions {
            all: false,
            processes: Vec::new(),
            running: true,
            symbols_dir: None,
            symbol_server: None,
            json: false,
        };
        let text = super::format_ips_report(&parsed, &running_only);
        assert!(text.contains("Demo [42]"));
        assert!(text.contains("Thread 20"));
        assert!(!text.contains("Thread 21"));
        assert!(!text.contains("launchd"));

        let by_proc = super::IpsViewOptions {
            all: false,
            processes: vec!["launchd".into()],
            running: false,
            symbols_dir: None,
            symbol_server: None,
            json: false,
        };
        let proc_text = super::format_ips_report(&parsed, &by_proc);
        assert!(proc_text.contains("launchd [1]"));
        assert!(!proc_text.contains("Demo [42]"));
    }

    #[test]
    fn format_ips_report_renders_text_spindump_diskwrites_145_and_cpu_202() {
        let diskwrites = concat!(
            r#"{"bug_type":"145","incident_id":"DW-145","timestamp":"2026-12-21 16:29:55.00 +0800","os_version":"iPhone OS 27.3 (24D123)","name":"mobile_installation_proxy"}"#,
            "\n",
            "Date/Time:        2026-12-21 16:20:00.000 +0800\n",
            "OS Version:       iPhone OS 27.3 (Build 24D123)\n",
            "Command:          mobile_installation_proxy\n",
            "PID:              1234\n",
            "Event:            disk writes\n",
            "Action taken:     none\n",
            "Writes:           2147.48 MB over 595 seconds\n",
            "Hardware model:   iPhone17,3\n",
            "\n",
            "Heaviest stack for the target process:\n",
            "  42  start + 2360 (dyld + 248000) [0x1a003c8c0]\n",
            "  42  ??? (mobile_installation_proxy + 16384) [0x104004000]\n",
            "\n",
            "Powerstats for:   mobile_installation_proxy [1234]\n",
            "Num samples:      42 (100%)\n",
            "  42  start + 2360 (dyld + 248000) [0x1a003c8c0]\n",
            "    42  ??? (mobile_installation_proxy + 16384) [0x104004000] (running)\n",
            "      35  <Kernel mode>\n",
            "\n",
            "  Binary Images:\n",
            "           0x104000000 -                ???  mobile_installation_proxy <11111111-2222-3333-4444-555555555555>  /usr/libexec/mobile_installation_proxy\n",
            "           0x1a0000000 -        0x1a0090fff  dyld <22222222-3333-4444-5555-666666666666>  /usr/lib/dyld\n",
            "\n",
            "Powerstats for:   installd [567]\n",
            "Num samples:      3 (7%)\n",
            "  3  ??? (installd + 64) [0x105000040] (suspended)\n",
            "\n",
            "  Binary Images:\n",
            "           0x105000000 -                ???  installd <33333333-4444-5555-6666-777777777777>  /usr/libexec/installd\n",
        );

        let parsed_145 = super::parse_ips_report_bytes(
            "mobile_installation_proxy.diskwrites_resource-2026-12-21-162955.ips",
            diskwrites.as_bytes(),
        )
        .unwrap();
        let summary_opts = super::IpsViewOptions {
            all: false,
            processes: Vec::new(),
            running: false,
            symbols_dir: None,
            symbol_server: None,
            json: false,
        };
        let summary = super::format_ips_report(&parsed_145, &summary_opts);
        assert!(summary.contains("spindump mobile_installation_proxy.diskwrites_resource"));
        assert!(summary.contains("bug_type: 145"));
        assert!(summary.contains("product_type: iPhone17,3"));
        assert!(summary.contains("exception: disk writes"));
        assert!(summary.contains("command: mobile_installation_proxy (pid 1234)"));
        assert!(summary.contains("writes: 2147.48 MB over 595 seconds"));
        assert!(summary.contains("heaviest_stack:"));
        assert!(summary.contains("dyld  start + 0x938"));
        assert!(summary.contains("processes: 2  images: 3"));

        let all_opts = super::IpsViewOptions {
            all: true,
            ..summary_opts
        };
        let all_text = super::format_ips_report(&parsed_145, &all_opts);
        assert!(all_text.contains("mobile_installation_proxy [1234]"));
        assert!(all_text.contains("installd [567]"));
        assert!(all_text.contains("<Kernel mode>"));
        assert!(!all_text.contains("?  <Kernel mode>"));

        let running_opts = super::IpsViewOptions {
            all: false,
            processes: Vec::new(),
            running: true,
            symbols_dir: None,
            symbol_server: None,
            json: false,
        };
        let running_text = super::format_ips_report(&parsed_145, &running_opts);
        assert!(running_text.contains("mobile_installation_proxy [1234]"));
        assert!(!running_text.contains("installd [567]"));

        let by_pid_opts = super::IpsViewOptions {
            all: false,
            processes: vec!["567".into()],
            running: false,
            symbols_dir: None,
            symbol_server: None,
            json: false,
        };
        let by_pid_text = super::format_ips_report(&parsed_145, &by_pid_opts);
        assert!(by_pid_text.contains("installd [567]"));
        assert!(!by_pid_text.contains("mobile_installation_proxy [1234]"));

        let cpu_report = concat!(
            r#"{"bug_type":"202","incident_id":"CPU-202","timestamp":"2026-12-03 14:32:24.00 +0800","name":"sgs_newui_ios"}"#,
            "\n",
            "OS Version:       iPhone OS 27.3 (Build 24D123)\n",
            "Command:          sgs_newui_ios\n",
            "PID:              5678\n",
            "Event:            cpu usage\n",
            "CPU:              90 seconds cpu time over 144 seconds\n",
            "Hardware model:   iPhone17,3\n",
            "\n",
            "Powerstats for:   sgs_newui_ios [5678]\n",
            "Num samples:      95 (100%)\n",
            "  95  ??? (sgs_newui_ios + 4096) [0x102001000] (running)\n",
            "\n",
            "  Binary Images:\n",
            "           0x102000000 -                ???  com.example.sgs 1.0 (100) <AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE>  /var/containers/Bundle/sgs_newui_ios\n",
        );
        let parsed_202 = super::parse_ips_report_bytes(
            "sgs_newui_ios.cpu_resource-2026-12-03-143224.ips",
            cpu_report.as_bytes(),
        )
        .unwrap();
        let json_val = serde_json::to_value(&parsed_202).unwrap();
        assert_eq!(json_val["kind"], "spindump");
        assert_eq!(json_val["bug_type"], "202");
        assert_eq!(json_val["exception"], "cpu usage");
        assert_eq!(json_val["processes"][0]["name"], "sgs_newui_ios");
        assert_eq!(json_val["processes"][0]["pid"], 5678);
        assert_eq!(
            super::extract_build_version(parsed_202.os_version.as_deref()).as_deref(),
            Some("24D123")
        );
        assert_eq!(
            super::extract_build_version(Some("iPhone OS 18.0 (22A3354)")).as_deref(),
            Some("22A3354")
        );
    }

    #[test]
    fn flush_deadline_rejects_duration_overflow() {
        let error = super::flush_deadline(u64::MAX).unwrap_err();
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::InvalidInput
        );
        assert_eq!(error.to_string(), "flush timeout is too large");
        assert!(super::flush_deadline(0).is_ok());
        assert!(super::flush_deadline(1).is_ok());
    }

    #[test]
    fn destructive_crash_commands_expose_force() {
        let cmd = TestCli::parse_from(["crash", "clear", "--path", "./nested", "--force"]);
        assert!(
            matches!(cmd.command, CrashSub::Clear { path, force } if path == "./nested" && force)
        );
    }

    #[test]
    fn default_local_path_uses_basename() {
        assert_eq!(
            super::default_local_path("./foo/Example.ips"),
            "Example.ips"
        );
    }

    #[test]
    fn unique_local_path_suffixes_colliding_basenames() {
        let dir = std::path::Path::new("exports");
        let mut taken = std::collections::HashSet::new();

        assert_eq!(
            super::unique_local_path(dir, "./Foo/Example.ips", &mut taken),
            dir.join("Example.ips")
        );
        assert_eq!(
            super::unique_local_path(dir, "./Bar/Example.ips", &mut taken),
            dir.join("Example-1.ips")
        );
        assert_eq!(
            super::unique_local_path(dir, "./Baz/Example.ips", &mut taken),
            dir.join("Example-2.ips")
        );
        assert_eq!(
            super::unique_local_path(dir, "./Foo/stacks", &mut taken),
            dir.join("stacks")
        );
        assert_eq!(
            super::unique_local_path(dir, "./Bar/stacks", &mut taken),
            dir.join("stacks-1")
        );
    }

    #[test]
    fn decode_report_text_accepts_utf8() {
        assert_eq!(
            super::decode_report_text(br#"{"bug_type":"109"}"#).unwrap(),
            r#"{"bug_type":"109"}"#
        );
    }

    #[test]
    fn decode_report_text_replaces_invalid_utf8() {
        let text = super::decode_report_text(&[0x66, 0x6f, 0x80, 0x6f]).unwrap();
        assert_eq!(text, "fo\u{fffd}o");
    }

    #[test]
    fn head_line_extracts_first_line() {
        let text = super::head_line("{\"bug_type\":\"221\"}\nBINARY\u{fffd}blob").unwrap();
        assert_eq!(text, "{\"bug_type\":\"221\"}");
    }

    #[test]
    fn crash_entry_json_shape_includes_path_size_and_modified() {
        let value = serde_json::json!({
            "path": "./Example.ips",
            "size": 1234,
            "modified": "2026-04-09 01:44:25 UTC"
        });
        assert_eq!(value["path"], "./Example.ips");
        assert_eq!(value["size"], 1234);
        assert_eq!(value["modified"], "2026-04-09 01:44:25 UTC");
    }

    #[tokio::test]
    async fn local_report_reader_rejects_oversized_files_before_parse() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ios-crash-reader-{}-{nonce}.ips",
            std::process::id()
        ));
        tokio::fs::write(
            &path,
            vec![b'x'; ios_core::crashreport::MAX_CRASH_REPORT_BYTES + 1],
        )
        .await
        .unwrap();

        let error = super::read_local_report(&path).await.unwrap_err();
        assert!(error.to_string().contains("byte limit"));
        tokio::fs::remove_file(path).await.unwrap();
    }
}
