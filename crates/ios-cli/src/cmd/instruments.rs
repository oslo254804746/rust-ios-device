use anyhow::{Context, Result};
use ios_core::device::{ConnectedDevice, ServiceStream};
use ios_core::instruments::{SERVICE_IOS14, SERVICE_IOS17, SERVICE_LEGACY};

use crate::cmd::connect::connect_by_ios_major;

#[derive(clap::Args)]
pub struct InstrumentsCmd {
    #[command(subcommand)]
    sub: InstrumentsSub,
}

#[derive(clap::Subcommand)]
enum InstrumentsSub {
    /// Stream CPU usage
    Cpu {
        #[arg(
            short = 'n',
            long,
            default_value = "10",
            help = "Number of samples (0 = infinite)"
        )]
        count: u64,
        #[arg(
            short = 'r',
            long,
            default_value = "10",
            help = "Update rate (lower = faster, Xcode default = 10)"
        )]
        rate: i32,
        #[arg(long, help = "Overall timeout in seconds")]
        timeout: Option<u64>,
        #[arg(short = 'j', long, help = "Output JSON lines")]
        json: bool,
    },
    /// List running processes
    Ps {
        #[arg(long, help = "Only include processes marked by iOS as applications")]
        apps: bool,
        #[arg(
            long,
            help = "Only include processes whose name contains this substring"
        )]
        name: Option<String>,
        #[arg(short = 'j', long, help = "Output JSON")]
        json: bool,
    },
    /// List sysmontap system attributes exposed by DeviceInfo
    Sysattrs {
        #[arg(short = 'j', long, help = "Output JSON")]
        json: bool,
    },
    /// List sysmontap process attributes exposed by DeviceInfo
    Procattrs {
        #[arg(short = 'j', long, help = "Output JSON")]
        json: bool,
    },
    /// Launch an app by bundle ID
    Launch {
        bundle_id: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Kill a process by PID
    Kill { pid: u64 },
    /// Listen for application and memory notifications
    Notifications {
        #[arg(
            short = 'n',
            long,
            default_value = "0",
            help = "Number of notifications to print (0 = infinite)"
        )]
        count: u64,
        #[arg(
            long,
            default_value = "0",
            help = "Maximum time to wait for each notification in seconds (0 = no timeout)"
        )]
        timeout: u64,
    },
    /// List applications via the DTX applicationListing channel
    Apps {
        #[arg(short = 'j', long, help = "Output JSON")]
        json: bool,
    },
    /// Sample energy metrics for one or more processes
    Energy {
        #[arg(long = "pid", required = true, num_args = 1.., value_delimiter = ',')]
        pid: Vec<i32>,
        #[arg(
            short = 'n',
            long,
            default_value = "10",
            help = "Number of samples to print (0 = infinite)"
        )]
        count: u64,
        #[arg(short = 'j', long, help = "Output JSON lines")]
        json: bool,
    },
    /// Monitor network activity via the Instruments networking channel
    Network {
        #[arg(
            short = 'n',
            long,
            default_value = "0",
            help = "Number of events to print (0 = infinite)"
        )]
        count: u64,
        #[arg(short = 'j', long, help = "Output JSON lines")]
        json: bool,
    },
    /// Monitor GPU and renderer counters
    Gpu {
        #[arg(
            short = 'n',
            long,
            default_value = "10",
            help = "Number of samples to print (0 = infinite)"
        )]
        count: u64,
        #[arg(short = 'j', long, help = "Output JSON lines")]
        json: bool,
    },
    /// Stream activity trace / oslog entries
    Trace {
        #[arg(long, help = "Only include entries for this PID")]
        pid: Option<u32>,
        #[arg(
            short = 'n',
            long,
            default_value = "0",
            help = "Number of entries to print (0 = infinite)"
        )]
        count: u64,
        #[arg(short = 'j', long, help = "Output JSON lines")]
        json: bool,
    },
    /// Enable HAR (HTTP Archive) logging
    Har {
        #[arg(long, help = "Only include entries for this PID")]
        pid: Option<u32>,
        #[arg(
            short = 'n',
            long,
            default_value = "0",
            help = "Number of entries to print (0 = infinite)"
        )]
        count: u64,
        #[arg(short = 'j', long, help = "Output JSON lines")]
        json: bool,
    },
    /// Stream FPS/jank samples via coreprofilesessiontap
    Fps {
        #[arg(
            short = 'n',
            long,
            default_value = "10",
            help = "Number of samples to print (0 = infinite)"
        )]
        count: u64,
        #[arg(
            long,
            default_value = "1000",
            help = "Sampling window size in milliseconds"
        )]
        window_ms: u64,
        #[arg(short = 'j', long, help = "Output JSON lines")]
        json: bool,
    },
    /// Stream raw KDebug events from coreprofilesessiontap
    Kdebug {
        #[arg(
            short = 'n',
            long,
            default_value = "0",
            help = "Number of events to print (0 = infinite)"
        )]
        count: u64,
        #[arg(
            long,
            value_delimiter = ',',
            help = "Filter by KDebug class (decimal, e.g. 49 for QuartzCore)"
        )]
        class_filter: Vec<u32>,
        #[arg(
            long,
            value_delimiter = ',',
            help = "Filter by KDebug subclass (decimal, e.g. 128)"
        )]
        subclass_filter: Vec<u32>,
        #[arg(short = 'j', long, help = "Output JSON lines")]
        json: bool,
    },
    /// Sample live call stacks via coreprofilesessiontap (Time Profiler)
    CallstacksLive {
        #[arg(
            short = 'n',
            long,
            default_value_t = 0,
            help = "Number of samples to collect (0 = infinite)"
        )]
        count: u64,
        #[arg(long, help = "Filter by PID")]
        pid: Option<i32>,
        #[arg(long, help = "Filter by process name (substring match)")]
        process: Option<String>,
        #[arg(long, default_value_t = 10, help = "Sampling interval in milliseconds")]
        interval_ms: u64,
        #[arg(long, help = "Also sample waiting/blocked threads")]
        waiting_threads: bool,
        #[arg(long, help = "Print each unique call stack only once")]
        unique: bool,
        #[arg(
            long,
            help = "Aggregate samples and emit folded stacks (flamegraph format) on exit"
        )]
        folded: bool,
        #[arg(
            long,
            help = "Local directory containing Mach-O binaries or dyld_shared_cache"
        )]
        symbols_dir: Option<std::path::PathBuf>,
        #[arg(long, help = "HTTP URL of a symbolicator server (POST /symbolicate)")]
        symbol_server: Option<String>,
    },
    /// Monitor per-process stats (CPU, memory, etc.) via sysmontap
    SysmonProcess {
        #[arg(
            short = 'n',
            long,
            default_value = "0",
            help = "Number of snapshots (0 = infinite)"
        )]
        count: u64,
        #[arg(long, help = "Filter by process name (substring match)")]
        name: Option<String>,
        #[arg(long, help = "Filter by PID")]
        pid: Option<u64>,
        #[arg(short = 'j', long, help = "Output JSON lines")]
        json: bool,
    },
    /// Monitor processes exceeding a CPU usage threshold
    SysmonThreshold {
        /// CPU usage threshold percentage (0-100)
        threshold: f64,
        #[arg(
            short = 'n',
            long,
            default_value = "0",
            help = "Number of snapshots (0 = infinite)"
        )]
        count: u64,
        #[arg(short = 'j', long, help = "Output JSON lines")]
        json: bool,
    },
}

impl InstrumentsCmd {
    pub async fn run(self, udid: Option<String>) -> Result<()> {
        let udid = udid.ok_or_else(|| anyhow::anyhow!("--udid required for instruments"))?;

        match self.sub {
            InstrumentsSub::Cpu {
                count,
                rate,
                timeout,
                json,
            } => run_cpu(udid, rate, count, timeout, json).await,
            InstrumentsSub::Ps { apps, name, json } => run_ps(udid, apps, name, json).await,
            InstrumentsSub::Sysattrs { json } => run_device_info_attrs(udid, true, json).await,
            InstrumentsSub::Procattrs { json } => run_device_info_attrs(udid, false, json).await,
            InstrumentsSub::Launch { bundle_id, args } => run_launch(udid, bundle_id, args).await,
            InstrumentsSub::Kill { pid } => run_kill(udid, pid).await,
            InstrumentsSub::Notifications { count, timeout } => {
                run_notifications(udid, count, timeout).await
            }
            InstrumentsSub::Apps { json } => run_apps(udid, json).await,
            InstrumentsSub::Energy { pid, count, json } => run_energy(udid, pid, count, json).await,
            InstrumentsSub::Network { count, json } => run_network(udid, count, json).await,
            InstrumentsSub::Gpu { count, json } => run_gpu(udid, count, json).await,
            InstrumentsSub::Trace { pid, count, json } => {
                run_trace(udid, pid, count, json, false).await
            }
            InstrumentsSub::Har { pid, count, json } => {
                run_trace(udid, pid, count, json, true).await
            }
            InstrumentsSub::Fps {
                count,
                window_ms,
                json,
            } => run_fps(udid, count, window_ms, json).await,
            InstrumentsSub::Kdebug {
                count,
                class_filter,
                subclass_filter,
                json,
            } => run_kdebug(udid, count, class_filter, subclass_filter, json).await,
            InstrumentsSub::CallstacksLive {
                count,
                pid,
                process,
                interval_ms,
                waiting_threads,
                unique,
                folded,
                symbols_dir,
                symbol_server,
            } => {
                run_callstacks_live(
                    udid,
                    CallstacksLiveOptions {
                        count,
                        pid,
                        process,
                        interval_ms,
                        waiting_threads,
                        unique,
                        folded,
                        symbols_dir,
                        symbol_server,
                    },
                )
                .await
            }
            InstrumentsSub::SysmonProcess {
                count,
                name,
                pid,
                json,
            } => run_sysmon_process(udid, count, name, pid, json).await,
            InstrumentsSub::SysmonThreshold {
                threshold,
                count,
                json,
            } => run_sysmon_threshold(udid, threshold, count, json).await,
        }
    }
}

async fn run_notifications(_udid: String, _count: u64, _timeout_secs: u64) -> Result<()> {
    use ios_core::dtx::NSObject;
    use ios_core::instruments::NotificationClient;
    use serde_json::{Map, Number, Value};

    let (_device, stream) = connect_instruments(&_udid).await?;
    let mut client = NotificationClient::connect(stream)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    let mut received = 0u64;
    loop {
        if _count > 0 && received >= _count {
            break;
        }

        let event = if _timeout_secs > 0 {
            tokio::time::timeout(
                std::time::Duration::from_secs(_timeout_secs),
                client.next_notification(),
            )
            .await
            .map_err(|error| {
                anyhow::Error::new(error).context("timed out waiting for notification")
            })?
            .map_err(|e| anyhow::Error::new(e).context("DTX error"))?
        } else {
            client
                .next_notification()
                .await
                .map_err(|e| anyhow::Error::new(e).context("DTX error"))?
        };

        received += 1;
        let mut obj = Map::new();
        obj.insert("selector".to_string(), Value::String(event.selector));
        obj.insert("channel_code".to_string(), Value::from(event.channel_code));
        obj.insert("payload".to_string(), nsobject_to_json(&event.payload));
        crate::output::outln!("{}", serde_json::to_string_pretty(&Value::Object(obj))?);
    }

    fn nsobject_to_json(value: &NSObject) -> Value {
        match value {
            NSObject::Int(v) => Value::from(*v),
            NSObject::Uint(v) => Value::from(*v),
            NSObject::Double(v) => Number::from_f64(*v)
                .map(Value::Number)
                .unwrap_or(Value::Null),
            NSObject::Bool(v) => Value::Bool(*v),
            NSObject::String(v) => Value::String(v.clone()),
            NSObject::Data(bytes) => Value::String(hex::encode(bytes)),
            NSObject::Array(items) => Value::Array(items.iter().map(nsobject_to_json).collect()),
            NSObject::Dict(dict) => Value::Object(
                dict.iter()
                    .map(|(k, v)| (k.clone(), nsobject_to_json(v)))
                    .collect(),
            ),
            NSObject::Null => Value::Null,
        }
    }

    Ok(())
}

/// Connect to the instruments service, auto-detecting iOS version.
///
/// - iOS 17+: tunnel + RSD → `connect_rsd_service(dtservicehub)`
/// - iOS 14-16: lockdown → `DVTSecureSocketProxy`
/// - iOS ≤13: lockdown → `remoteserver`
pub async fn connect_instruments(udid: &str) -> Result<(ConnectedDevice, ServiceStream)> {
    let (device, version) = connect_by_ios_major(udid, |major| major >= 17).await?;

    if version.major >= 17 {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let stream = device.connect_rsd_service(SERVICE_IOS17).await?;
        Ok((device, stream))
    } else {
        let stream = match device.connect_service(SERVICE_IOS14).await {
            Ok(s) => s,
            Err(_) => device.connect_service(SERVICE_LEGACY).await?,
        };
        Ok((device, stream))
    }
}

async fn run_cpu(
    udid: String,
    rate: i32,
    count: u64,
    timeout_secs: Option<u64>,
    json_output: bool,
) -> Result<()> {
    use ios_core::instruments::{DeviceInfoClient, SysmontapConfig, SysmontapService};

    let (_device, stream) = connect_instruments(&udid).await?;

    // Get sysmon attributes via a second independent connection (matches go-ios behavior)
    let (sys_attrs, proc_attrs) = match connect_instruments(&udid).await {
        Ok((_dev2, stream2)) => match DeviceInfoClient::connect(stream2).await {
            Ok(mut di) => {
                let sys = di.system_attributes().await.unwrap_or_default();
                let proc = di.process_attributes().await.unwrap_or_default();
                (Some(sys), Some(proc))
            }
            Err(_) => (None, None),
        },
        Err(_) => (None, None),
    };

    let cfg = SysmontapConfig {
        update_rate: rate,
        ..Default::default()
    };

    crate::output::write_error_line(format_args!(
        "Starting sysmontap (rate={rate})... Ctrl+C to stop"
    ))?;

    let mut svc = SysmontapService::start(stream, &cfg, sys_attrs, proc_attrs)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    let deadline =
        timeout_secs.map(|secs| tokio::time::Instant::now() + std::time::Duration::from_secs(secs));
    consume_cpu_samples(
        &mut svc,
        count,
        deadline,
        |sample, received| {
            let stdout = std::io::stdout();
            write_cpu_sample_to(&mut stdout.lock(), sample, received, json_output)?;
            Ok(())
        },
        |error| {
            crate::output::write_error_line(format_args!(
                "sysmontap failed: {}",
                ios_core::redaction::diagnostic_error(error),
            ))
        },
    )
    .await
}

fn write_cpu_sample_to(
    writer: &mut impl std::io::Write,
    sample: &ios_core::instruments::CpuSample,
    received: u64,
    json_output: bool,
) -> std::io::Result<()> {
    if json_output {
        if !sample.cpu_total_load.is_finite() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "sysmontap received non-finite CPU load",
            ));
        }
        crate::output::write_line_to(
            writer,
            format_args!(
                "{{\"cpu_total_load\":{:.2},\"cpu_count\":{},\"enabled_cpus\":{}}}",
                sample.cpu_total_load, sample.cpu_count, sample.enabled_cpus,
            ),
        )
    } else {
        crate::output::write_line_to(
            writer,
            format_args!(
                "[{:>4}] CPU: {:>6.2}%  ({}/{} cores)",
                received, sample.cpu_total_load, sample.enabled_cpus, sample.cpu_count,
            ),
        )
    }
}

async fn consume_cpu_samples<S>(
    svc: &mut ios_core::instruments::SysmontapService<S>,
    count: u64,
    deadline: Option<tokio::time::Instant>,
    mut emit: impl FnMut(&ios_core::instruments::CpuSample, u64) -> Result<()>,
    mut report: impl FnMut(&ios_core::dtx::DtxError) -> std::io::Result<()>,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let mut received = 0u64;
    loop {
        if count > 0 && received >= count {
            break;
        }

        let sample = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match tokio::time::timeout(remaining, svc.next_cpu_sample()).await {
                    Ok(result) => result,
                    Err(_) => break,
                }
            }
            None => svc.next_cpu_sample().await,
        };

        match sample {
            Ok(Some(s)) => {
                received += 1;
                emit(&s, received)?;
            }
            Ok(None) => break,
            Err(e) => {
                let _ = report(&e);
                svc.stop().await.ok();
                return Err(e.into());
            }
        }
    }

    svc.stop().await.ok();
    Ok(())
}

async fn run_ps(
    udid: String,
    apps_only: bool,
    name_filter: Option<String>,
    json_output: bool,
) -> Result<()> {
    use ios_core::instruments::DeviceInfoClient;

    let (_device, stream) = connect_instruments(&udid).await?;
    let mut di = DeviceInfoClient::connect(stream)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    let procs = di
        .running_processes()
        .await
        .map_err(|e| anyhow::Error::new(e).context("runningProcesses error"))?;

    // Sort by pid
    let mut procs = procs;
    if apps_only {
        procs.retain(|p| p.is_application);
    }
    if let Some(name_filter) = name_filter {
        let needle = name_filter.to_ascii_lowercase();
        procs.retain(|p| p.name.to_ascii_lowercase().contains(&needle));
    }
    procs.sort_by_key(|p| p.pid);

    if json_output {
        let list: Vec<_> = procs
            .iter()
            .map(|p| {
                serde_json::json!({
                    "pid": p.pid,
                    "is_application": p.is_application,
                    "name": p.name,
                    "real_app_name": p.real_app_name,
                })
            })
            .collect();
        crate::output::outln!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }

    crate::output::outln!("{:<8} {:<6} NAME", "PID", "APP");
    crate::output::outln!("{}", "-".repeat(50));
    for p in &procs {
        crate::output::outln!(
            "{:<8} {:<6} {}",
            p.pid,
            if p.is_application { "yes" } else { "no" },
            p.name
        );
    }
    crate::output::write_error_line(format_args!("Total: {} processes", procs.len()))?;
    Ok(())
}

async fn run_device_info_attrs(udid: String, system: bool, json_output: bool) -> Result<()> {
    use ios_core::instruments::DeviceInfoClient;

    let (_device, stream) = connect_instruments(&udid).await?;
    let mut di = DeviceInfoClient::connect(stream)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    let attrs = if system {
        di.system_attributes()
            .await
            .map_err(|e| anyhow::Error::new(e).context("system_attributes error"))?
    } else {
        di.process_attributes()
            .await
            .map_err(|e| anyhow::Error::new(e).context("process_attributes error"))?
    };

    if json_output {
        crate::output::outln!("{}", serde_json::to_string_pretty(&attrs)?);
    } else {
        for attr in attrs {
            crate::output::outln!("{}", format_plist_value(&attr));
        }
    }
    Ok(())
}

fn format_plist_value(value: &plist::Value) -> String {
    match value {
        plist::Value::String(s) => s.clone(),
        plist::Value::Boolean(v) => v.to_string(),
        plist::Value::Integer(n) => n
            .as_signed()
            .map(|v| v.to_string())
            .or_else(|| n.as_unsigned().map(|v| v.to_string()))
            .unwrap_or_else(|| "0".to_string()),
        plist::Value::Real(v) => v.to_string(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

async fn run_launch(udid: String, bundle_id: String, args: Vec<String>) -> Result<()> {
    use std::collections::HashMap;

    use ios_core::instruments::process_control::ProcessControl;

    let (_device, stream) = connect_instruments(&udid).await?;
    let mut pc = ProcessControl::connect(stream)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let env = HashMap::new();
    let pid = pc
        .launch(&bundle_id, &args_ref, &env)
        .await
        .map_err(|e| anyhow::Error::new(e).context("launch error"))?;

    crate::output::outln!("Launched {bundle_id} with PID {pid}");
    Ok(())
}

async fn run_kill(udid: String, pid: u64) -> Result<()> {
    use ios_core::instruments::process_control::ProcessControl;

    let (_device, stream) = connect_instruments(&udid).await?;
    let mut pc = ProcessControl::connect(stream)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    pc.kill(pid)
        .await
        .map_err(|e| anyhow::Error::new(e).context("kill error"))?;

    crate::output::outln!("Sent SIGKILL to PID {pid}");
    Ok(())
}

async fn run_apps(udid: String, json_output: bool) -> Result<()> {
    use ios_core::instruments::ApplicationListingClient;

    let (_device, stream) = connect_instruments(&udid).await?;
    let mut client = ApplicationListingClient::connect(stream)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;
    let apps = client
        .installed_applications()
        .await
        .map_err(|e| anyhow::Error::new(e).context("application listing error"))?;

    if json_output {
        crate::output::outln!("{}", serde_json::to_string_pretty(&apps)?);
    } else {
        let mut table = comfy_table::Table::new();
        table.set_header(["BundleID", "Name", "Version", "Type"]);
        for app in apps {
            if let Some(dict) = app.as_dictionary() {
                table.add_row([
                    comfy_table::Cell::new(
                        dict.get("CFBundleIdentifier")
                            .and_then(plist::Value::as_string)
                            .unwrap_or(""),
                    ),
                    // The DTX applicationListing channel answers with DisplayName /
                    // Version / Type, not the Info.plist key names; keep those as
                    // fallbacks for anything that does report them.
                    comfy_table::Cell::new(
                        dict.get("DisplayName")
                            .or_else(|| dict.get("CFBundleDisplayName"))
                            .or_else(|| dict.get("CFBundleName"))
                            .and_then(plist::Value::as_string)
                            .unwrap_or(""),
                    ),
                    comfy_table::Cell::new(
                        dict.get("Version")
                            .or_else(|| dict.get("CFBundleShortVersionString"))
                            .and_then(plist::Value::as_string)
                            .unwrap_or(""),
                    ),
                    comfy_table::Cell::new(
                        dict.get("Type")
                            .or_else(|| dict.get("ApplicationType"))
                            .and_then(plist::Value::as_string)
                            .unwrap_or(""),
                    ),
                ]);
            }
        }
        crate::output::outln!("{table}");
    }

    Ok(())
}

async fn run_energy(udid: String, pids: Vec<i32>, count: u64, json_output: bool) -> Result<()> {
    use ios_core::instruments::EnergyMonitorClient;

    let (_device, stream) = connect_instruments(&udid).await?;
    let mut client = EnergyMonitorClient::connect(stream, &pids)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    let mut received = 0u64;
    loop {
        if count > 0 && received >= count {
            break;
        }

        let sample = client
            .sample()
            .await
            .map_err(|e| anyhow::Error::new(e).context("energy sample error"))?;
        received += 1;

        if json_output {
            crate::output::outln!("{}", serde_json::to_string(&sample)?);
        } else {
            crate::output::outln!(
                "[{:>4}] {}",
                received,
                serde_json::to_string_pretty(&sample.payload)?
            );
        }
    }

    client.stop_sampling().await.ok();
    Ok(())
}

async fn run_network(udid: String, count: u64, json_output: bool) -> Result<()> {
    use ios_core::instruments::{NetworkMonitorClient, NetworkMonitorEvent};

    let (_device, stream) = connect_instruments(&udid).await?;
    let mut client = NetworkMonitorClient::connect(stream)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    let mut received = 0u64;
    loop {
        if count > 0 && received >= count {
            break;
        }

        let event = client
            .next_event()
            .await
            .map_err(|e| anyhow::Error::new(e).context("network event error"))?;
        received += 1;

        if json_output {
            crate::output::outln!("{}", serde_json::to_string(&event)?);
            continue;
        }

        match event {
            NetworkMonitorEvent::InterfaceDetection(event) => {
                crate::output::outln!(
                    "[{:>4}] interface idx={} name={}",
                    received,
                    event.interface_index,
                    event.name
                );
            }
            NetworkMonitorEvent::ConnectionDetection(event) => {
                crate::output::outln!(
                    "[{:>4}] {}:{} -> {}:{} pid={} if={} serial={} kind={}",
                    received,
                    event.local_address.address,
                    event.local_address.port,
                    event.remote_address.address,
                    event.remote_address.port,
                    event.pid,
                    event.interface_index,
                    event.serial_number,
                    event.kind
                );
            }
            NetworkMonitorEvent::ConnectionUpdate(event) => {
                crate::output::outln!(
                    "[{:>4}] serial={} rx={}B/{}pkts tx={}B/{}pkts rtt(min/avg)={}/{}",
                    received,
                    event.connection_serial,
                    event.rx_bytes,
                    event.rx_packets,
                    event.tx_bytes,
                    event.tx_packets,
                    event.min_rtt,
                    event.avg_rtt
                );
            }
        }
    }

    client.stop().await.ok();
    Ok(())
}

async fn run_gpu(udid: String, count: u64, json_output: bool) -> Result<()> {
    use ios_core::instruments::GraphicsMonitorClient;

    let (_device, stream) = connect_instruments(&udid).await?;
    let mut client = GraphicsMonitorClient::connect(stream)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    let mut received = 0u64;
    loop {
        if count > 0 && received >= count {
            break;
        }

        let sample = client
            .next_sample()
            .await
            .map_err(|e| anyhow::Error::new(e).context("gpu sample error"))?;
        received += 1;

        if json_output {
            crate::output::outln!("{}", serde_json::to_string(&sample)?);
        } else {
            crate::output::outln!(
                "[{:>4}] {}",
                received,
                serde_json::to_string_pretty(&sample.payload)?
            );
        }
    }

    client.stop().await.ok();
    Ok(())
}

async fn run_trace(
    udid: String,
    pid: Option<u32>,
    count: u64,
    json_output: bool,
    enable_har: bool,
) -> Result<()> {
    use chrono::{Local, SecondsFormat};
    use ios_core::instruments::ActivityTraceClient;

    let (_device, stream) = connect_instruments(&udid).await?;
    let mut client = ActivityTraceClient::connect(stream, pid, enable_har)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    let mut received = 0u64;
    loop {
        if count > 0 && received >= count {
            break;
        }

        let entry = client
            .next_entry()
            .await
            .map_err(|e| anyhow::Error::new(e).context("activity trace error"))?;
        received += 1;

        if json_output {
            crate::output::outln!("{}", serde_json::to_string(&entry)?);
            continue;
        }

        let subsystem = if entry.subsystem.is_empty() {
            "-"
        } else {
            entry.subsystem.as_str()
        };
        let category = if entry.category.is_empty() {
            "-"
        } else {
            entry.category.as_str()
        };
        let message_type = if entry.message_type.is_empty() {
            entry.event_type.as_deref().unwrap_or("unknown")
        } else {
            entry.message_type.as_str()
        };
        let image_name = entry
            .sender_image_path
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("-");
        let rendered_message = if entry.rendered_message.is_empty() {
            entry.name.as_deref().unwrap_or("")
        } else {
            entry.rendered_message.as_str()
        };

        crate::output::outln!(
            "[{}][{}][{}][{}][{}] <{}>: {}",
            Local::now().to_rfc3339_opts(SecondsFormat::Millis, false),
            subsystem,
            category,
            entry.process,
            image_name,
            message_type,
            rendered_message
        );
    }

    client.stop().await.ok();
    Ok(())
}

async fn run_fps(udid: String, count: u64, window_ms: u64, json_output: bool) -> Result<()> {
    use ios_core::instruments::{CoreProfileConfig, CoreProfileSessionClient};
    let window = fps_window(window_ms)?;
    let (_device, session) = fps_setup(FPS_SETUP_BUDGET, async {
        let (device, stream) = connect_instruments(&udid).await?;
        let mut session = CoreProfileSessionClient::connect(stream)
            .await
            .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;
        session
            .start(&CoreProfileConfig::fps_defaults())
            .await
            .map_err(|e| anyhow::Error::new(e).context("core profile start error"))?;
        Ok((device, session))
    })
    .await?;
    capture_fps(
        session,
        count,
        window,
        |sample, index| {
            let stdout = std::io::stdout();
            write_fps_sample_to(&mut stdout.lock(), sample, index, json_output)
        },
        tokio::signal::ctrl_c(),
        FPS_CLEANUP_BUDGET,
    )
    .await
}

const FPS_SETUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);
// iOS 14 can keep delivering buffered trace data for more than five seconds
// after stop. Give that observed normal completion the same budget as setup.
const FPS_CLEANUP_BUDGET: std::time::Duration = FPS_SETUP_BUDGET;
const FPS_TIMESTAMP_LIMIT: usize = 262_144;

fn fps_window(window_ms: u64) -> Result<std::time::Duration> {
    let window = std::time::Duration::from_millis(window_ms);
    if window.is_zero() {
        return Err(crate::output::input_decision(
            "--window-ms must be greater than zero",
        ));
    }
    fps_deadline(tokio::time::Instant::now(), window)?;
    Ok(window)
}

fn fps_deadline(
    now: tokio::time::Instant,
    window: std::time::Duration,
) -> Result<tokio::time::Instant> {
    now.checked_add(window)
        .ok_or_else(|| crate::output::input_decision("FPS window deadline is too large"))
}

async fn fps_setup<T>(
    budget: std::time::Duration,
    setup: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(budget, setup)
        .await
        .context("core profile setup timed out")?
}

fn append_fps_timestamps(
    timestamps: &mut Vec<i64>,
    chunk: &[u8],
    info: &ios_core::instruments::MachTimeInfo,
) -> Result<()> {
    for timestamp in ios_core::instruments::iter_frame_commit_timestamps(chunk, info) {
        if timestamps.len() >= FPS_TIMESTAMP_LIMIT {
            return Err(crate::output::resource_decision(
                "FPS window timestamp limit exceeded",
            ));
        }
        timestamps.push(timestamp);
    }
    Ok(())
}

struct FpsCaptureOutcome {
    operation: Result<()>,
    drain: Result<()>,
    cleanup_deadline: tokio::time::Instant,
}

async fn consume_fps_events<S>(
    session: &mut ios_core::instruments::CoreProfileSessionClient<S>,
    count: u64,
    window: std::time::Duration,
    mut emit: impl FnMut(&ios_core::instruments::FpsSample, u64) -> Result<()>,
    stop: impl std::future::Future<Output = std::io::Result<()>>,
    cleanup_budget: std::time::Duration,
) -> FpsCaptureOutcome
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    use ios_core::instruments::{CoreProfileEvent, FpsSample, FpsWindowCalculator};
    let info = session.mach_time_info().clone();
    let progress = session.operation_progress();
    let window_ms = window.as_millis() as f64;
    let mut calculator = FpsWindowCalculator::new();
    let mut timestamps = Vec::new();
    let mut next_deadline = match fps_deadline(tokio::time::Instant::now(), window) {
        Ok(deadline) => deadline,
        Err(error) => {
            return FpsCaptureOutcome {
                operation: Err(error),
                drain: Ok(()),
                cleanup_deadline: tokio::time::Instant::now() + cleanup_budget,
            }
        }
    };
    let mut emitted = 0u64;
    tokio::pin!(stop);
    loop {
        // Keep the same read future across ticks and finish a partially read
        // operation before sending stop, within the shared cleanup deadline.
        let event = {
            let initial_progress = progress.sequence();
            let next_event = session.next_event_step();
            tokio::pin!(next_event);
            let (termination, completed_event) = loop {
                tokio::select! {
                    biased;
                    signal = &mut stop => {
                        break (Some(signal.context("failed to wait for Ctrl+C")), None);
                    }
                    _ = tokio::time::sleep_until(next_deadline) => {
                        let empty = FpsSample {
                            fps: 0.0,
                            jank: 0,
                            big_jank: 0,
                            stutter: 0.0,
                            frame_count: 0,
                            window_ms,
                            frame_times_ms: Vec::new(),
                            smooth: 0.0,
                        };
                        let sample = if timestamps.is_empty() {
                            empty
                        } else {
                            calculator.push_timestamps(&timestamps).unwrap_or(empty)
                        };
                        emitted += 1;
                        if let Err(error) = emit(&sample, emitted) {
                            break (Some(Err(error)), None);
                        }
                        timestamps.clear();
                        if count > 0 && emitted >= count {
                            break (Some(Ok(())), None);
                        }
                        match fps_deadline(next_deadline, window) {
                            Ok(deadline) => next_deadline = deadline,
                            Err(error) => break (Some(Err(error)), None),
                        }
                    }
                    event = &mut next_event => break (None, Some(event)),
                }
            };
            if let Some(operation) = termination {
                let cleanup_deadline = tokio::time::Instant::now() + cleanup_budget;
                let drain = if progress.sequence() != initial_progress {
                    match tokio::time::timeout_at(cleanup_deadline, &mut next_event).await {
                        Ok(Ok(_)) => Ok(()),
                        Ok(Err(error)) => Err(profile_event_failure(error)),
                        Err(elapsed) => Err(anyhow::Error::new(elapsed)
                            .context("core profile pending read cleanup timed out")),
                    }
                } else {
                    Ok(())
                };
                return FpsCaptureOutcome {
                    operation,
                    drain,
                    cleanup_deadline,
                };
            }
            completed_event.expect("event branch completed")
        };
        let operation = match event {
            Ok(None) | Ok(Some(CoreProfileEvent::Notice(_))) => Ok(()),
            Ok(Some(CoreProfileEvent::RawChunk(chunk))) => {
                append_fps_timestamps(&mut timestamps, &chunk, &info)
            }
            Err(error) => Err(profile_event_failure(error)),
        };
        if let Err(error) = operation {
            return FpsCaptureOutcome {
                operation: Err(error),
                drain: Ok(()),
                cleanup_deadline: tokio::time::Instant::now() + cleanup_budget,
            };
        }
    }
}

async fn capture_fps<S>(
    mut session: ios_core::instruments::CoreProfileSessionClient<S>,
    count: u64,
    window: std::time::Duration,
    emit: impl FnMut(&ios_core::instruments::FpsSample, u64) -> Result<()>,
    stop: impl std::future::Future<Output = std::io::Result<()>>,
    cleanup_budget: std::time::Duration,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let outcome = consume_fps_events(&mut session, count, window, emit, stop, cleanup_budget).await;
    let cleanup = match tokio::time::timeout_at(
        outcome.cleanup_deadline,
        session.stop_and_wait_for_end_notice(),
    )
    .await
    {
        Ok(result) => {
            result.map_err(|error| anyhow::Error::new(error).context("core profile cleanup failed"))
        }
        Err(elapsed) => Err(anyhow::Error::new(elapsed).context("core profile cleanup timed out")),
    };
    finish_fps_capture(
        outcome.operation,
        finish_fps_capture(outcome.drain, cleanup),
    )
}

struct FpsCleanupFailure {
    primary: anyhow::Error,
    cleanup: anyhow::Error,
}

impl std::fmt::Display for FpsCleanupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FPS capture failed; cleanup also failed")
    }
}

impl std::fmt::Debug for FpsCleanupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FpsCleanupFailure")
            .field(
                "primary_class",
                &ios_core::classify_error(self.primary.as_ref()),
            )
            .field(
                "cleanup_class",
                &ios_core::classify_error(self.cleanup.as_ref()),
            )
            .finish_non_exhaustive()
    }
}

impl std::error::Error for FpsCleanupFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.primary.as_ref())
    }
}

fn finish_fps_capture(operation: Result<()>, cleanup: Result<()>) -> Result<()> {
    match (operation, cleanup) {
        (Ok(()), cleanup) => cleanup,
        (Err(primary), Ok(())) => Err(primary),
        (Err(primary), Err(cleanup)) => Err(FpsCleanupFailure { primary, cleanup }.into()),
    }
}

fn write_fps_sample_to(
    writer: &mut impl std::io::Write,
    sample: &ios_core::instruments::FpsSample,
    index: u64,
    json: bool,
) -> Result<()> {
    if json {
        writeln!(writer, "{}", serde_json::to_string(sample)?)?;
    } else {
        writeln!(
            writer,
            "[{:>4}] FPS: {:>5.1} | Jank: {} | BigJank: {} | Stutter: {:>5.1}% | Frames: {} | Window: {:.0}ms",
            index, sample.fps, sample.jank, sample.big_jank, sample.stutter * 100.0, sample.frame_count, sample.window_ms
        )?;
    }
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
type ProfileEventResult =
    std::result::Result<ios_core::instruments::CoreProfileEvent, ios_core::dtx::DtxError>;

fn profile_event_failure(error: ios_core::dtx::DtxError) -> anyhow::Error {
    anyhow::Error::new(error).context("core profile event error")
}

const KDEBUG_STACKSHOT_HEADER: [u8; 4] = 0x59A2_5807u32.to_le_bytes();
const KDEBUG_RAW_VERSION2: [u8; 4] = 0x55AA_0200u32.to_le_bytes();
const KDEBUG_RAW_VERSION3: [u8; 4] = 0x55AA_0300u32.to_le_bytes();
const KDEBUG_RAW_VERSION_SIZE: usize = 4;
// Layout matches pykdebugparser KdHeaderV2 ("<I8x4xIQ256x", 284 bytes) and 64-bit kd_threadmap (32 bytes),
// aligned up to 4 KiB (V2_EVENTS_ALIGNMENT).
const KDEBUG_HEADER_V2_SIZE: usize = 284;
const KDEBUG_THREADMAP_ENTRY_SIZE: usize = 32;
const KDEBUG_V2_EVENTS_ALIGNMENT: usize = 4096;

fn kdebug_event_slice<'a>(chunk: &'a [u8], started: &mut bool) -> &'a [u8] {
    if chunk.starts_with(b"bplist") || chunk.starts_with(&KDEBUG_STACKSHOT_HEADER) {
        return &[];
    }
    let start = if !*started
        && (chunk.starts_with(&KDEBUG_RAW_VERSION2) || chunk.starts_with(&KDEBUG_RAW_VERSION3))
    {
        let header_end = KDEBUG_RAW_VERSION_SIZE + KDEBUG_HEADER_V2_SIZE;
        let Some(thread_count_bytes) =
            chunk.get(KDEBUG_RAW_VERSION_SIZE..KDEBUG_RAW_VERSION_SIZE + 4)
        else {
            *started = true;
            return &[];
        };
        let thread_count = u32::from_le_bytes([
            thread_count_bytes[0],
            thread_count_bytes[1],
            thread_count_bytes[2],
            thread_count_bytes[3],
        ]) as usize;
        let Some(threadmap_bytes) = thread_count.checked_mul(KDEBUG_THREADMAP_ENTRY_SIZE) else {
            *started = true;
            return &[];
        };
        let Some(unaligned_end) = header_end.checked_add(threadmap_bytes) else {
            *started = true;
            return &[];
        };
        let rem = unaligned_end % KDEBUG_V2_EVENTS_ALIGNMENT;
        if rem == 0 {
            unaligned_end
        } else {
            match unaligned_end.checked_add(KDEBUG_V2_EVENTS_ALIGNMENT - rem) {
                Some(end) => end,
                None => {
                    *started = true;
                    return &[];
                }
            }
        }
    } else {
        0
    };
    *started = true;
    chunk.get(start..).unwrap_or(&[])
}

fn build_kdebug_filters(class_filter: &[u32], subclass_filter: &[u32]) -> Vec<u32> {
    if class_filter.is_empty() {
        return vec![u32::MAX];
    }
    let mut filters = std::collections::BTreeSet::new();
    for &class in class_filter {
        if class > 0xFF {
            continue;
        }
        if subclass_filter.is_empty() {
            // Subclass 0xFF selects all subclasses within the class.
            filters.insert((class << 24) | 0x00FF_0000);
        } else {
            for &subclass in subclass_filter {
                if subclass > 0xFF {
                    continue;
                }
                filters.insert((class << 24) | (subclass << 16));
            }
        }
    }
    if filters.is_empty() {
        vec![u32::MAX]
    } else {
        filters.into_iter().collect()
    }
}

async fn run_kdebug(
    udid: String,
    count: u64,
    class_filter: Vec<u32>,
    subclass_filter: Vec<u32>,
    json_output: bool,
) -> Result<()> {
    use ios_core::instruments::{CoreProfileConfig, CoreProfileSessionClient};

    let (_device, stream) = connect_instruments(&udid).await?;
    let mut session = CoreProfileSessionClient::connect(stream)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    let mut config = CoreProfileConfig::fps_defaults();
    config.update_rate = 100;
    config.filters = build_kdebug_filters(&class_filter, &subclass_filter);

    session
        .start(&config)
        .await
        .map_err(|e| anyhow::Error::new(e).context("core profile start error"))?;

    consume_kdebug_events(
        &mut session,
        count,
        &class_filter,
        &subclass_filter,
        json_output,
        tokio::signal::ctrl_c(),
    )
    .await
}

async fn consume_kdebug_events<S>(
    session: &mut ios_core::instruments::CoreProfileSessionClient<S>,
    count: u64,
    class_filter: &[u32],
    subclass_filter: &[u32],
    json_output: bool,
    stop: impl std::future::Future<Output = std::io::Result<()>>,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    use ios_core::instruments::CoreProfileEvent;

    let mach_time_info = session.mach_time_info().clone();
    let has_class_filter = !class_filter.is_empty();
    let has_subclass_filter = !subclass_filter.is_empty();
    let mut emitted = 0u64;
    let mut started = false;
    let mut stop_error = None;

    if !json_output {
        crate::output::outln!(
            "{:<20} {:>5} {:>5} {:>6} {:>3} {:>16} {:>16} {:>16} {:>16} {:>10}",
            "TIMESTAMP_NS",
            "CLASS",
            "SUBCL",
            "CODE",
            "FQ",
            "ARG1",
            "ARG2",
            "ARG3",
            "ARG4",
            "TID"
        );
    }

    tokio::pin!(stop);
    let loop_result: Result<()> = async {
        loop {
            if count > 0 && emitted >= count {
                break;
            }

            let event = tokio::select! {
                biased;
                signal = &mut stop => {
                    if let Err(err) = signal {
                        stop_error = Some(err);
                    }
                    break;
                }
                event = session.next_event() => event.map_err(|e| anyhow::Error::new(e).context("core profile event error"))?,
            };

            match event {
                CoreProfileEvent::Notice(_) => continue,
                CoreProfileEvent::RawChunk(chunk) => {
                    const RECORD_SIZE: usize = 64;
                    let records = kdebug_event_slice(&chunk, &mut started);
                    for record in records.chunks_exact(RECORD_SIZE) {
                        let mach_time =
                            u64::from_le_bytes(record[0..8].try_into().unwrap_or_default());
                        let debug_id =
                            u32::from_le_bytes(record[48..52].try_into().unwrap_or_default());

                        let class = (debug_id >> 24) & 0xFF;
                        let subclass = (debug_id >> 16) & 0xFF;
                        let code = (debug_id >> 2) & 0x3FFF;
                        let func_qual = debug_id & 0x3;

                        if has_class_filter && !class_filter.contains(&class) {
                            continue;
                        }
                        if has_subclass_filter && !subclass_filter.contains(&subclass) {
                            continue;
                        }

                        let timestamp_ns = if mach_time_info.denom > 0 {
                            (mach_time as f64 * mach_time_info.numer as f64
                                / mach_time_info.denom as f64) as u64
                        } else {
                            mach_time
                        };

                        let arg1 = u64::from_le_bytes(record[8..16].try_into().unwrap_or_default());
                        let arg2 =
                            u64::from_le_bytes(record[16..24].try_into().unwrap_or_default());
                        let arg3 =
                            u64::from_le_bytes(record[24..32].try_into().unwrap_or_default());
                        let arg4 =
                            u64::from_le_bytes(record[32..40].try_into().unwrap_or_default());
                        let tid = u64::from_le_bytes(record[40..48].try_into().unwrap_or_default());

                        let fq_label = match func_qual {
                            0 => "NONE",
                            1 => "START",
                            2 => "END",
                            3 => "ALL",
                            _ => "?",
                        };

                        emitted += 1;
                        if json_output {
                            crate::output::outln!(
                                "{}",
                                serde_json::json!({
                                    "timestamp_ns": timestamp_ns,
                                    "event_id": format!("0x{:08x}", debug_id & 0xFFFF_FFFC),
                                    "class": class,
                                    "subclass": subclass,
                                    "code": code,
                                    "func_qualifier": fq_label,
                                    "arg1": format!("0x{:x}", arg1),
                                    "arg2": format!("0x{:x}", arg2),
                                    "arg3": format!("0x{:x}", arg3),
                                    "arg4": format!("0x{:x}", arg4),
                                    "tid": tid,
                                })
                            );
                        } else {
                            crate::output::outln!(
                                "{:<20} {:>5} {:>5} {:>6} {:>5} {:>16x} {:>16x} {:>16x} {:>16x} {:>10}",
                                timestamp_ns,
                                class,
                                subclass,
                                code,
                                fq_label,
                                arg1,
                                arg2,
                                arg3,
                                arg4,
                                tid,
                            );
                        }

                        if count > 0 && emitted >= count {
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    session.stop().await.ok();
    loop_result?;
    if let Some(err) = stop_error {
        return Err(anyhow::Error::new(err).context("failed to wait for Ctrl+C"));
    }
    Ok(())
}

const CALLSTACKS_CLEANUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

struct CallstacksLiveOptions {
    count: u64,
    pid: Option<i32>,
    process: Option<String>,
    interval_ms: u64,
    waiting_threads: bool,
    unique: bool,
    folded: bool,
    symbols_dir: Option<std::path::PathBuf>,
    symbol_server: Option<String>,
}

fn callstack_interval_ns(interval_ms: u64) -> Result<u64> {
    if interval_ms == 0 {
        return Err(crate::output::input_decision(
            "--interval-ms must be greater than zero",
        ));
    }
    interval_ms
        .checked_mul(1_000_000)
        .ok_or_else(|| crate::output::input_decision("--interval-ms overflows nanoseconds"))
}

async fn run_callstacks_live(udid: String, opts: CallstacksLiveOptions) -> Result<()> {
    use ios_core::instruments::{CoreProfileConfig, CoreProfileSessionClient};

    if opts.unique && opts.folded {
        return Err(crate::output::input_decision(
            "--unique cannot be combined with --folded",
        ));
    }
    let interval_ns = callstack_interval_ns(opts.interval_ms)?;

    let local_symbols = match opts.symbols_dir.as_deref() {
        Some(dir) => Some(
            ios_core::fetchsymbols::Symbolicator::load_dir(dir)
                .with_context(|| format!("failed to load symbols from {}", dir.display()))?,
        ),
        None => None,
    };
    let remote_symbols = match opts.symbol_server.as_deref() {
        Some(url) => Some(ios_core::fetchsymbols::RemoteSymbolicatorClient::new(url)?),
        None => None,
    };

    let (_device, stream) = connect_instruments(&udid).await?;
    let mut session = CoreProfileSessionClient::connect(stream)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    let config = CoreProfileConfig::time_profiler(interval_ns, opts.waiting_threads);
    session
        .start(&config)
        .await
        .map_err(|e| anyhow::Error::new(e).context("core profile start error"))?;

    consume_callstack_events(
        &mut session,
        &opts,
        local_symbols.as_ref(),
        remote_symbols.as_ref(),
        tokio::signal::ctrl_c(),
    )
    .await
}

async fn consume_callstack_events<S>(
    session: &mut ios_core::instruments::CoreProfileSessionClient<S>,
    opts: &CallstacksLiveOptions,
    local_symbols: Option<&ios_core::fetchsymbols::Symbolicator>,
    remote_symbols: Option<&ios_core::fetchsymbols::RemoteSymbolicatorClient>,
    stop: impl std::future::Future<Output = std::io::Result<()>>,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    consume_callstack_events_with(session, opts, local_symbols, remote_symbols, stop, |line| {
        crate::output::outln!("{line}");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        Ok(())
    })
    .await
}

async fn consume_callstack_events_with<S>(
    session: &mut ios_core::instruments::CoreProfileSessionClient<S>,
    opts: &CallstacksLiveOptions,
    local_symbols: Option<&ios_core::fetchsymbols::Symbolicator>,
    remote_symbols: Option<&ios_core::fetchsymbols::RemoteSymbolicatorClient>,
    stop: impl std::future::Future<Output = std::io::Result<()>>,
    mut emit: impl FnMut(&str) -> Result<()>,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    use std::collections::{BTreeMap, HashSet};

    use ios_core::instruments::{
        format_folded_callstack, format_live_callstack, CallstackStreamParser, CoreProfileEvent,
    };

    let mut parser = CallstackStreamParser::new();
    let mut seen = HashSet::<String>::new();
    let mut folded_counts = BTreeMap::<String, u64>::new();
    let process_needle = opts.process.as_deref().map(str::to_ascii_lowercase);
    let progress = session.operation_progress();
    let mut stop_error = None;
    let mut cleanup_deadline: Option<tokio::time::Instant> = None;
    let mut collected = 0u64;

    tokio::pin!(stop);
    let loop_result: Result<()> = async {
        loop {
            if opts.count > 0 && collected >= opts.count {
                break;
            }

            let event = {
                let initial_progress = progress.sequence();
                let next_event = session.next_event_step();
                tokio::pin!(next_event);
                let step = tokio::select! {
                    biased;
                    signal = &mut stop => {
                        if let Err(err) = signal {
                            stop_error = Some(err);
                        }
                        None
                    }
                    event = &mut next_event => Some(event),
                };
                match step {
                    None => {
                        let deadline = tokio::time::Instant::now() + CALLSTACKS_CLEANUP_BUDGET;
                        cleanup_deadline = Some(deadline);
                        if progress.sequence() != initial_progress {
                            let _ = tokio::time::timeout_at(deadline, &mut next_event).await;
                        }
                        break;
                    }
                    Some(event) => match event
                        .map_err(|e| anyhow::Error::new(e).context("core profile event error"))?
                    {
                        Some(event) => event,
                        None => continue,
                    },
                }
            };

            let CoreProfileEvent::RawChunk(chunk) = event else {
                continue;
            };
            let samples = parser.feed_chunk(&chunk);
            for sample in samples {
                if opts.count > 0 && collected >= opts.count {
                    break;
                }
                if !callstack_matches_filter(&sample, opts.pid, process_needle.as_deref()) {
                    continue;
                }
                let mut frames = parser.resolve_sample(&sample);
                symbolicate_live_frames(&mut frames, local_symbols, remote_symbols).await;
                let proc_label = sample
                    .process
                    .clone()
                    .or_else(|| sample.pid.map(|p| format!("pid {p}")))
                    .unwrap_or_else(|| "unknown".to_string());
                let folded_key = if opts.folded || opts.unique {
                    Some(format_folded_callstack(&proc_label, &frames))
                } else {
                    None
                };
                if opts.folded {
                    if let Some(key) = folded_key {
                        *folded_counts.entry(key).or_insert(0) += 1;
                    }
                    collected += 1;
                    continue;
                }
                if opts.unique {
                    if let Some(key) = folded_key {
                        if !seen.insert(key) {
                            continue;
                        }
                    }
                }
                emit(&format!("{}\n", format_live_callstack(&sample, &frames)))?;
                collected += 1;
            }
        }
        Ok(())
    }
    .await;

    let stop_deadline =
        cleanup_deadline.unwrap_or_else(|| tokio::time::Instant::now() + CALLSTACKS_CLEANUP_BUDGET);
    let _ = tokio::time::timeout_at(stop_deadline, session.stop_and_wait_for_end_notice()).await;

    let flush_result: Result<()> = async {
        if opts.count == 0 || collected < opts.count {
            for sample in parser.flush() {
                if opts.count > 0 && collected >= opts.count {
                    break;
                }
                if !callstack_matches_filter(&sample, opts.pid, process_needle.as_deref()) {
                    continue;
                }
                let mut frames = parser.resolve_sample(&sample);
                symbolicate_live_frames(&mut frames, local_symbols, remote_symbols).await;
                let proc_label = sample
                    .process
                    .clone()
                    .or_else(|| sample.pid.map(|p| format!("pid {p}")))
                    .unwrap_or_else(|| "unknown".to_string());
                if opts.folded {
                    let key = format_folded_callstack(&proc_label, &frames);
                    *folded_counts.entry(key).or_insert(0) += 1;
                    collected += 1;
                } else if !opts.unique {
                    emit(&format!("{}\n", format_live_callstack(&sample, &frames)))?;
                    collected += 1;
                } else {
                    let key = format_folded_callstack(&proc_label, &frames);
                    if seen.insert(key) {
                        emit(&format!("{}\n", format_live_callstack(&sample, &frames)))?;
                        collected += 1;
                    }
                }
            }
        }

        if opts.folded {
            let mut entries: Vec<(String, u64)> = folded_counts.into_iter().collect();
            entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            for (stack, count) in entries {
                emit(&format!("{stack} {count}"))?;
            }
        }
        Ok(())
    }
    .await;

    loop_result?;
    flush_result?;
    if let Some(err) = stop_error {
        return Err(anyhow::Error::new(err).context("failed to wait for Ctrl+C"));
    }
    Ok(())
}

fn callstack_matches_filter(
    sample: &ios_core::instruments::CallstackSample,
    pid_filter: Option<i32>,
    process_needle: Option<&str>,
) -> bool {
    if let Some(pid) = pid_filter {
        if sample.pid != Some(pid) {
            return false;
        }
    }
    if let Some(needle) = process_needle {
        let name = sample.process.as_deref().unwrap_or("");
        if !name.to_ascii_lowercase().contains(needle) {
            return false;
        }
    }
    true
}

async fn symbolicate_live_frames(
    frames: &mut [ios_core::instruments::ResolvedCallstackFrame],
    local_symbols: Option<&ios_core::fetchsymbols::Symbolicator>,
    remote_symbols: Option<&ios_core::fetchsymbols::RemoteSymbolicatorClient>,
) {
    if let Some(sym) = local_symbols {
        for frame in frames.iter_mut() {
            if frame.symbol.is_some() || frame.is_kernel {
                continue;
            }
            let key = frame.image_uuid.as_deref().or(frame.image_name.as_deref());
            let lookup = frame.image_offset.unwrap_or(frame.address);
            if let Some(hit) = sym.resolve(key, lookup) {
                frame.image_name = Some(hit.image_name);
                frame.image_offset = Some(hit.image_offset);
                frame.symbol = hit.symbol;
                frame.symbol_offset = hit.symbol_offset;
            }
        }
    }

    if let Some(remote) = remote_symbols {
        let mut pending_indices = Vec::new();
        let mut queries = Vec::new();
        for (idx, frame) in frames.iter().enumerate() {
            if frame.symbol.is_some() || frame.is_kernel {
                continue;
            }
            if let Some(offset) = frame.image_offset {
                pending_indices.push(idx);
                queries.push(ios_core::fetchsymbols::SymbolicateQuery {
                    image_uuid: frame.image_uuid.clone(),
                    image_path: frame.image_name.clone(),
                    offset,
                });
            }
        }
        if !queries.is_empty() {
            let req = ios_core::fetchsymbols::SymbolicateRequest {
                product_type: None,
                build_version: None,
                queries,
            };
            if let Ok(resp) = remote.symbolicate_batch(&req).await {
                for (frame_idx, maybe_hit) in pending_indices.into_iter().zip(resp.results) {
                    if let Some(hit) = maybe_hit {
                        if let Some(frame) = frames.get_mut(frame_idx) {
                            if let Some(name) = hit.image_name {
                                frame.image_name = Some(name);
                            }
                            if hit.symbol.is_some() {
                                frame.symbol = hit.symbol;
                                frame.symbol_offset = hit.offset;
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn sysmon_attributes(
    udid: &str,
) -> Result<(
    Option<Vec<plist::Value>>,
    Option<Vec<plist::Value>>,
    Vec<String>,
)> {
    let (_device, stream) = connect_instruments(udid).await?;
    let mut info = ios_core::instruments::DeviceInfoClient::connect(stream).await?;
    let system = info.system_attributes().await?;
    let process = info.process_attributes().await?;
    let names = process
        .iter()
        .map(|value| {
            value
                .as_string()
                .map(String::from)
                .ok_or_else(|| anyhow::anyhow!("sysmontap process attribute is not a string"))
        })
        .collect::<Result<Vec<_>>>()?;
    anyhow::ensure!(
        !names.is_empty(),
        "sysmontap returned no process attributes"
    );
    Ok((Some(system), Some(process), names))
}

async fn run_sysmon_process(
    udid: String,
    count: u64,
    name_filter: Option<String>,
    pid_filter: Option<u64>,
    json_output: bool,
) -> Result<()> {
    use ios_core::instruments::{SysmontapConfig, SysmontapService};

    let (_device, stream) = connect_instruments(&udid).await?;

    // Get proc attribute names for column mapping
    let (sys_attrs, proc_attrs, proc_attr_names) = sysmon_attributes(&udid).await?;

    let cfg = SysmontapConfig::default();
    let mut svc = SysmontapService::start(stream, &cfg, sys_attrs, proc_attrs)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    crate::output::write_error_line(format_args!(
        "Monitoring per-process stats... Ctrl+C to stop"
    ))?;

    let mut emitted = 0u64;
    let mut first = true;
    loop {
        if count > 0 && emitted >= count {
            break;
        }

        let snapshot = svc
            .next_process_snapshot(&proc_attr_names)
            .await
            .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

        let snapshot = match snapshot {
            Some(s) => s,
            None => break,
        };

        if snapshot.processes.is_empty() {
            continue;
        }

        // Skip first snapshot (cpuUsage not yet initialized)
        if first {
            first = false;
            continue;
        }

        let mut filtered: Vec<_> = snapshot
            .processes
            .into_iter()
            .filter(|p| {
                if let Some(ref name) = name_filter {
                    let needle = name.to_ascii_lowercase();
                    let proc_name = p.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    if !proc_name.to_ascii_lowercase().contains(&needle) {
                        return false;
                    }
                }
                if let Some(pid) = pid_filter {
                    let proc_pid = p.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
                    if proc_pid != pid {
                        return false;
                    }
                }
                true
            })
            .collect();

        // Sort by CPU usage descending
        filtered.sort_by(|a, b| {
            let cpu_a = a.get("cpuUsage").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let cpu_b = b.get("cpuUsage").and_then(|v| v.as_f64()).unwrap_or(0.0);
            cpu_b
                .partial_cmp(&cpu_a)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        emitted += 1;

        if json_output {
            crate::output::outln!("{}", serde_json::to_string(&filtered)?);
        } else {
            crate::output::outln!("--- Snapshot #{emitted} ({} processes) ---", filtered.len());
            crate::output::outln!("{:<8} {:<6.1} {:<12} NAME", "PID", "CPU%", "MEM");
            for p in &filtered {
                let pid = p.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
                let cpu = p.get("cpuUsage").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let mem = p.get("physFootprint").and_then(|v| v.as_u64()).unwrap_or(0);
                let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                crate::output::outln!("{:<8} {:<6.1} {:<12} {}", pid, cpu, format_bytes(mem), name);
            }
        }
    }

    svc.stop().await?;
    Ok(())
}

async fn run_sysmon_threshold(
    udid: String,
    threshold: f64,
    count: u64,
    json_output: bool,
) -> Result<()> {
    use ios_core::instruments::{SysmontapConfig, SysmontapService};

    let (_device, stream) = connect_instruments(&udid).await?;

    let (sys_attrs, proc_attrs, proc_attr_names) = sysmon_attributes(&udid).await?;

    let cfg = SysmontapConfig::default();
    let mut svc = SysmontapService::start(stream, &cfg, sys_attrs, proc_attrs)
        .await
        .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

    crate::output::write_error_line(format_args!(
        "Monitoring processes with CPU > {threshold:.1}%... Ctrl+C to stop"
    ))?;

    let mut emitted = 0u64;
    let mut first = true;
    loop {
        if count > 0 && emitted >= count {
            break;
        }

        let snapshot = svc
            .next_process_snapshot(&proc_attr_names)
            .await
            .map_err(|e| anyhow::Error::new(e).context("DTX error"))?;

        let snapshot = match snapshot {
            Some(s) => s,
            None => break,
        };

        if snapshot.processes.is_empty() {
            continue;
        }

        if first {
            first = false;
            continue;
        }

        let above_threshold: Vec<_> = snapshot
            .processes
            .into_iter()
            .filter(|p| p.get("cpuUsage").and_then(|v| v.as_f64()).unwrap_or(0.0) >= threshold)
            .collect();

        if above_threshold.is_empty() {
            continue;
        }

        emitted += 1;

        if json_output {
            for p in &above_threshold {
                crate::output::outln!("{}", serde_json::to_string(p)?);
            }
        } else {
            for p in &above_threshold {
                let pid = p.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
                let cpu = p.get("cpuUsage").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let mem = p.get("physFootprint").and_then(|v| v.as_u64()).unwrap_or(0);
                let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                crate::output::outln!(
                    "PID={:<8} CPU={:.1}% MEM={} NAME={}",
                    pid,
                    cpu,
                    format_bytes(mem),
                    name
                );
            }
        }
    }

    svc.stop().await?;
    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1}GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1}MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    async fn fps_fixture<S>(
        stream: S,
        mut peer: tokio::io::DuplexStream,
    ) -> (
        ios_core::instruments::CoreProfileSessionClient<S>,
        tokio::io::DuplexStream,
    )
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
    {
        use ios_core::dtx::{encode_dtx, read_dtx_frame, DtxPayload};
        use ios_core::instruments::{CoreProfileConfig, CoreProfileSessionClient};
        use tokio::io::AsyncWriteExt;
        let caller = async {
            let mut session = CoreProfileSessionClient::connect(stream).await.unwrap();
            assert_eq!(session.mach_time_info().numer, 1);
            assert_eq!(session.mach_time_info().denom, 1);
            session
                .start(&CoreProfileConfig::fps_defaults())
                .await
                .unwrap();
            session
        };
        let server = async {
            for (channel, service) in [
                (1, ios_core::instruments::DEVICE_INFO_SVC),
                (2, ios_core::instruments::CORE_PROFILE_SESSION_SVC),
            ] {
                let request = read_dtx_frame(&mut peer).await.unwrap();
                let DtxPayload::MethodInvocation { selector, args } = request.payload else {
                    panic!("expected channel request")
                };
                assert_eq!(selector, "_requestChannelWithCode:identifier:");
                assert_eq!(args[0], ios_core::dtx::NSObject::Int(channel));
                assert_eq!(args[1], ios_core::dtx::NSObject::String(service.into()));
                peer.write_all(&encode_dtx(request.identifier, 1, 0, false, 0, &[], &[]))
                    .await
                    .unwrap();
            }
            let request = read_dtx_frame(&mut peer).await.unwrap();
            assert!(
                matches!(request.payload, DtxPayload::MethodInvocation { selector, .. } if selector == "machTimeInfo")
            );
            let payload = ios_core::archive_array(vec![
                plist::Value::Integer(0.into()),
                plist::Value::Integer(1.into()),
                plist::Value::Integer(1.into()),
            ]);
            peer.write_all(&encode_dtx(
                request.identifier,
                1,
                1,
                false,
                3,
                &payload,
                &[],
            ))
            .await
            .unwrap();
            for selector in ["setConfig:", "start"] {
                let request = read_dtx_frame(&mut peer).await.unwrap();
                assert_eq!(request.channel_code, 2);
                assert!(
                    matches!(request.payload, DtxPayload::MethodInvocation { selector: actual, .. } if actual == selector)
                );
            }
            peer.write_all(&fps_raw_frame(&[])).await.unwrap();
            peer
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap()
    }

    fn fps_raw_frame(chunk: &[u8]) -> bytes::Bytes {
        ios_core::dtx::encode_dtx(100, 0, -2, false, 1, chunk, &[])
    }

    struct FpsReadCounter {
        stream: tokio::io::DuplexStream,
        bytes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl tokio::io::AsyncRead for FpsReadCounter {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let before = buffer.filled().len();
            let result = std::pin::Pin::new(&mut self.stream).poll_read(cx, buffer);
            self.bytes.fetch_add(
                buffer.filled().len() - before,
                std::sync::atomic::Ordering::Relaxed,
            );
            result
        }
    }

    impl tokio::io::AsyncWrite for FpsReadCounter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.stream).poll_write(cx, bytes)
        }
        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.stream).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.stream).poll_shutdown(cx)
        }
    }

    fn fps_record(timestamp: u64) -> [u8; 64] {
        let mut record = [0; 64];
        record[..8].copy_from_slice(&timestamp.to_le_bytes());
        record[48..52].copy_from_slice(&0x3180_0318u32.to_le_bytes());
        record
    }

    async fn fps_expect_stop(peer: &mut tokio::io::DuplexStream) {
        use tokio::io::AsyncWriteExt;
        let request = ios_core::dtx::read_dtx_frame(peer).await.unwrap();
        assert_eq!(request.channel_code, 2);
        assert!(
            matches!(request.payload, ios_core::dtx::DtxPayload::MethodInvocation { selector, .. } if selector == "stop")
        );
        let notice = ios_core::archive_dict(vec![("k".into(), plist::Value::Integer(5.into()))]);
        peer.write_all(&ios_core::dtx::encode_dtx(
            101,
            0,
            -2,
            false,
            3,
            &notice,
            &[],
        ))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn lifecycle_fps_input_output_and_timestamp_admission() {
        use std::error::Error;
        let error = run_fps("owned-device".into(), 1, 0, true)
            .await
            .unwrap_err();
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::InvalidInput
        );
        assert!(error
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .source()
            .is_none());
        assert!(fps_deadline(tokio::time::Instant::now(), std::time::Duration::MAX).is_err());
        let sample = ios_core::instruments::FpsSample {
            fps: 60.0,
            jank: 1,
            big_jank: 0,
            stutter: 0.25,
            frame_count: 6,
            window_ms: 100.0,
            frame_times_ms: Vec::new(),
            smooth: 0.0,
        };
        let mut output = Vec::new();
        write_fps_sample_to(&mut output, &sample, 2, true).unwrap();
        assert_eq!(output, b"{\"fps\":60.0,\"jank\":1,\"big_jank\":0,\"stutter\":0.25,\"frame_count\":6,\"window_ms\":100.0,\"frame_times_ms\":[],\"smooth\":0.0}\n");
        output.clear();
        write_fps_sample_to(&mut output, &sample, 2, false).unwrap();
        assert_eq!(output, b"[   2] FPS:  60.0 | Jank: 1 | BigJank: 0 | Stutter:  25.0% | Frames: 6 | Window: 100ms\n");
        let info = ios_core::instruments::MachTimeInfo { numer: 1, denom: 1 };
        let mut timestamps = vec![0; FPS_TIMESTAMP_LIMIT - 1];
        append_fps_timestamps(&mut timestamps, &fps_record(16_000_000), &info).unwrap();
        assert_eq!(timestamps.len(), FPS_TIMESTAMP_LIMIT);
        let error =
            append_fps_timestamps(&mut timestamps, &fps_record(32_000_000), &info).unwrap_err();
        assert_eq!(timestamps.len(), FPS_TIMESTAMP_LIMIT);
        assert_eq!(timestamps.last(), Some(&16_000_000));
        let envelope = crate::output::operation_failure_message(
            crate::output::ErrorFormat::Json,
            "instruments",
            &error,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&envelope).unwrap()["error"]["class"],
            "resource_limit"
        );
    }

    #[tokio::test]
    async fn lifecycle_fps_setup_timeout_drops_owned_public_client_transport() {
        use tokio::io::AsyncReadExt;
        let (stream, mut peer) = tokio::io::duplex(4096);
        let caller = fps_setup(std::time::Duration::from_millis(20), async {
            ios_core::instruments::CoreProfileSessionClient::connect(stream)
                .await
                .map_err(anyhow::Error::new)
        });
        let server = async {
            let request = ios_core::dtx::read_dtx_frame(&mut peer).await.unwrap();
            assert!(
                matches!(request.payload, ios_core::dtx::DtxPayload::MethodInvocation { selector, .. } if selector == "_requestChannelWithCode:identifier:")
            );
            assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap();
        let error = result.err().unwrap();
        assert!(error
            .chain()
            .any(|source| source.is::<tokio::time::error::Elapsed>()));
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Timeout
        );
    }

    #[tokio::test]
    async fn lifecycle_fps_count_emits_exact_rows_and_sends_stop() {
        let (stream, peer) = tokio::io::duplex(4096);
        let (session, mut peer) = fps_fixture(stream, peer).await;
        let mut output = Vec::new();
        let caller = capture_fps(
            session,
            2,
            std::time::Duration::from_millis(5),
            |sample, index| write_fps_sample_to(&mut output, sample, index, true),
            std::future::pending(),
            std::time::Duration::from_secs(1),
        );
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(caller, fps_expect_stop(&mut peer))
        })
        .await
        .unwrap();
        result.unwrap();
        let row = b"{\"fps\":0.0,\"jank\":0,\"big_jank\":0,\"stutter\":0.0,\"frame_count\":0,\"window_ms\":5.0,\"frame_times_ms\":[],\"smooth\":0.0}\n";
        assert_eq!(output, [row.as_slice(), row.as_slice()].concat());
    }

    #[tokio::test]
    async fn lifecycle_fps_partial_frame_survives_sampling_ticks() {
        use tokio::io::AsyncWriteExt;
        let (stream, peer) = tokio::io::duplex(4096);
        let (session, mut peer) = fps_fixture(stream, peer).await;
        let frame = fps_raw_frame(&[fps_record(0), fps_record(16_000_000)].concat());
        peer.write_all(&frame[..16]).await.unwrap();
        let (tick, first_tick) = tokio::sync::oneshot::channel();
        let mut tick = Some(tick);
        let mut rows = Vec::new();
        let caller = capture_fps(
            session,
            3,
            std::time::Duration::from_millis(20),
            |sample, index| {
                rows.push(sample.clone());
                if index == 1 {
                    tick.take().unwrap().send(()).unwrap();
                }
                Ok(())
            },
            std::future::pending(),
            std::time::Duration::from_secs(1),
        );
        let server = async {
            first_tick.await.unwrap();
            peer.write_all(&frame[16..]).await.unwrap();
            fps_expect_stop(&mut peer).await;
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].frame_count, 0);
        assert_eq!(rows.iter().map(|row| row.frame_count).sum::<u32>(), 1);
        assert!(rows
            .iter()
            .any(|row| row.fps == 62.5 && row.window_ms == 16.0));
    }

    #[tokio::test]
    async fn lifecycle_fps_completion_finishes_partial_frame_before_stop() {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (stream, peer) = tokio::io::duplex(4096);
        let bytes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (session, mut peer) = fps_fixture(
            FpsReadCounter {
                stream,
                bytes: bytes.clone(),
            },
            peer,
        )
        .await;
        bytes.store(0, Ordering::Relaxed);
        let frame = fps_raw_frame(&fps_record(16_000_000));
        peer.write_all(&frame[..16]).await.unwrap();
        let (emitted, last_row) = tokio::sync::oneshot::channel();
        let mut emitted = Some(emitted);
        let caller = capture_fps(
            session,
            2,
            std::time::Duration::from_millis(30),
            |_, index| {
                if index == 2 {
                    emitted.take().unwrap().send(()).unwrap();
                }
                Ok(())
            },
            std::future::pending(),
            std::time::Duration::from_secs(1),
        );
        let server = async {
            while bytes.load(Ordering::Relaxed) < 16 {
                tokio::task::yield_now().await;
            }
            last_row.await.unwrap();
            assert!(tokio::time::timeout(
                std::time::Duration::from_millis(20),
                peer.read(&mut [0; 1])
            )
            .await
            .is_err());
            peer.write_all(&frame[16..]).await.unwrap();
            fps_expect_stop(&mut peer).await;
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn lifecycle_fps_stalled_partial_frame_reports_cleanup_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (stream, peer) = tokio::io::duplex(4096);
        let (session, mut peer) = fps_fixture(stream, peer).await;
        peer.write_all(&fps_raw_frame(&fps_record(16_000_000))[..16])
            .await
            .unwrap();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            capture_fps(
                session,
                1,
                std::time::Duration::from_millis(20),
                |_, _| Ok(()),
                std::future::pending(),
                std::time::Duration::from_millis(30),
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Timeout
        );
        assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn lifecycle_fps_missing_end_notice_reports_cleanup_timeout() {
        use tokio::io::AsyncWriteExt;
        let (stream, peer) = tokio::io::duplex(4096);
        let (session, mut peer) = fps_fixture(stream, peer).await;
        let mut rows = 0;
        let caller = capture_fps(
            session,
            1,
            std::time::Duration::from_millis(5),
            |_, _| {
                rows += 1;
                Ok(())
            },
            std::future::pending(),
            std::time::Duration::from_millis(50),
        );
        let server = async {
            let request = ios_core::dtx::read_dtx_frame(&mut peer).await.unwrap();
            assert!(
                matches!(request.payload, ios_core::dtx::DtxPayload::MethodInvocation { selector, .. } if selector == "stop")
            );
            peer.write_all(&fps_raw_frame(&fps_record(1)))
                .await
                .unwrap();
            let notice =
                ios_core::archive_dict(vec![("k".into(), plist::Value::Integer(6.into()))]);
            peer.write_all(&ios_core::dtx::encode_dtx(
                102,
                0,
                -2,
                false,
                3,
                &notice,
                &[],
            ))
            .await
            .unwrap();
            peer
        };
        let (result, _peer) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap();
        assert_eq!(rows, 1);
        let error = result.unwrap_err();
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Timeout
        );
        assert!(error
            .chain()
            .any(|cause| cause.is::<tokio::time::error::Elapsed>()));
    }

    #[tokio::test]
    async fn lifecycle_fps_ready_backlog_cannot_starve_elapsed_windows() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (stream, peer) = tokio::io::duplex(1_048_576);
        let bytes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (mut session, mut peer) = fps_fixture(
            FpsReadCounter {
                stream,
                bytes: bytes.clone(),
            },
            peer,
        )
        .await;
        bytes.store(0, std::sync::atomic::Ordering::Relaxed);
        let frame = fps_raw_frame(&[]);
        for _ in 0..10_000 {
            peer.write_all(&frame).await.unwrap();
        }
        let mut indices = Vec::new();
        let caller = consume_fps_events(
            &mut session,
            3,
            std::time::Duration::from_millis(1),
            |_, index| {
                indices.push(index);
                assert!(
                    bytes.load(std::sync::atomic::Ordering::Relaxed) < 10_000 * frame.len(),
                    "window waited for the ready backlog to drain"
                );
                // Make the next absolute window due while events remain ready.
                std::thread::sleep(std::time::Duration::from_millis(2));
                Ok(())
            },
            std::future::pending(),
            std::time::Duration::from_secs(1),
        );
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), caller)
            .await
            .unwrap();
        outcome.operation.unwrap();
        outcome.drain.unwrap();
        assert_eq!(indices, vec![1, 2, 3]);
        // This test exercises scheduling only; capture_fps owns stop cleanup.
        drop(session);
        assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn lifecycle_fps_native_output_failure_keeps_primary_and_cleanup_timeout() {
        use tokio::io::AsyncReadExt;
        let (stream, peer) = tokio::io::duplex(64);
        let (session, mut peer) = fps_fixture(stream, peer).await;
        let mut full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let mut output = Vec::new();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            capture_fps(
                session,
                0,
                std::time::Duration::from_millis(5),
                |sample, index| {
                    if index == 1 {
                        write_fps_sample_to(&mut output, sample, index, true)
                    } else {
                        write_fps_sample_to(&mut full, sample, index, true)
                    }
                },
                std::future::pending(),
                std::time::Duration::from_millis(20),
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(output.iter().filter(|&&byte| byte == b'\n').count(), 1);
        let failure = error.downcast_ref::<FpsCleanupFailure>().unwrap();
        let native = failure.primary.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(native.raw_os_error(), Some(28));
        assert!(failure
            .cleanup
            .chain()
            .any(|source| source.is::<tokio::time::error::Elapsed>()));
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Io
        );
        assert!(!format!("{failure:?}").contains("No space"));
        let mut cleanup_prefix = Vec::new();
        peer.read_to_end(&mut cleanup_prefix).await.unwrap();
        assert_eq!(cleanup_prefix.len(), 64);
        let envelope = crate::output::operation_failure_message(
            crate::output::ErrorFormat::Json,
            "instruments",
            &error,
        )
        .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(&envelope).unwrap();
        assert_eq!(envelope["error"]["class"], "io");
        assert_eq!(envelope["error"]["effects"], "unknown");
    }

    #[tokio::test]
    async fn lifecycle_fps_operator_stop_and_native_signal_failure_send_stop() {
        for fail in [false, true] {
            let (stream, peer) = tokio::io::duplex(4096);
            let (session, mut peer) = fps_fixture(stream, peer).await;
            let native = if fail {
                Err(std::fs::File::open("").unwrap_err())
            } else {
                Ok(())
            };
            let caller = capture_fps(
                session,
                0,
                std::time::Duration::from_secs(1),
                |_, _| panic!("stopped before sample"),
                std::future::ready(native),
                std::time::Duration::from_secs(1),
            );
            let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                tokio::join!(caller, fps_expect_stop(&mut peer))
            })
            .await
            .unwrap();
            if fail {
                let error = result.unwrap_err();
                assert_eq!(
                    error.downcast_ref::<std::io::Error>().unwrap().kind(),
                    std::io::ErrorKind::NotFound
                );
                assert_eq!(
                    ios_core::classify_error(error.as_ref()),
                    ios_core::ErrorClass::NotFound
                );
            } else {
                result.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn lifecycle_fps_terminal_read_and_cleanup_failures_are_reported() {
        use tokio::io::AsyncReadExt;
        for eof in [true, false] {
            let (stream, peer) = tokio::io::duplex(64);
            let (session, peer) = fps_fixture(stream, peer).await;
            let mut peer = Some(peer);
            if eof {
                drop(peer.take());
            }
            let mut emitted = 0;
            let error = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                capture_fps(
                    session,
                    1,
                    std::time::Duration::from_millis(5),
                    |_, _| {
                        emitted += 1;
                        Ok(())
                    },
                    std::future::pending(),
                    std::time::Duration::from_millis(20),
                ),
            )
            .await
            .unwrap()
            .unwrap_err();
            if eof {
                assert_eq!(emitted, 0);
                let failure = error.downcast_ref::<FpsCleanupFailure>().unwrap();
                let native = failure
                    .primary
                    .downcast_ref::<ios_core::dtx::DtxError>()
                    .unwrap();
                let ios_core::dtx::DtxError::Io(io) = native else {
                    panic!("native EOF flattened")
                };
                assert_eq!(io.kind(), std::io::ErrorKind::UnexpectedEof);
                assert_eq!(
                    ios_core::classify_error(failure.cleanup.as_ref()),
                    ios_core::ErrorClass::Protocol
                );
                assert_eq!(
                    ios_core::classify_error(error.as_ref()),
                    ios_core::ErrorClass::Io
                );
            } else {
                assert_eq!(emitted, 1);
                assert!(error
                    .chain()
                    .any(|source| source.is::<tokio::time::error::Elapsed>()));
                assert_eq!(
                    ios_core::classify_error(error.as_ref()),
                    ios_core::ErrorClass::Timeout
                );
                let mut prefix = Vec::new();
                peer.as_mut()
                    .unwrap()
                    .read_to_end(&mut prefix)
                    .await
                    .unwrap();
                assert_eq!(prefix.len(), 64);
            }
        }
    }

    #[tokio::test]
    async fn lifecycle_fps_caller_cancellation_closes_partial_read_without_detached_task() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (stream, peer) = tokio::io::duplex(4096);
        let (session, mut peer) = fps_fixture(stream, peer).await;
        peer.write_all(&fps_raw_frame(&fps_record(16_000_000))[..16])
            .await
            .unwrap();
        let caller = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            capture_fps(
                session,
                0,
                std::time::Duration::from_secs(1),
                |_, _| panic!("cancelled before sample"),
                std::future::pending(),
                std::time::Duration::from_secs(1),
            ),
        );
        let server = async {
            assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap();
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn stream_contract_fps_channel_retains_original_decoder_error() {
        let (mut stream, peer) = tokio::io::duplex(64);
        drop(peer);
        let native = ios_core::dtx::read_dtx_frame(&mut stream)
            .await
            .unwrap_err();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<ProfileEventResult>();
        sender.send(Err(native)).unwrap();
        drop(sender);
        let error = profile_event_failure(receiver.recv().await.unwrap().unwrap_err());
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Io
        );
        let dtx = error.downcast_ref::<ios_core::dtx::DtxError>().unwrap();
        let ios_core::dtx::DtxError::Io(io) = dtx else {
            panic!("native decoder error flattened")
        };
        assert_eq!(io.kind(), std::io::ErrorKind::UnexpectedEof);
        let envelope = crate::output::operation_failure_message(
            crate::output::ErrorFormat::Json,
            "instruments",
            &error,
        )
        .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(&envelope).unwrap();
        assert_eq!(envelope["error"]["class"], "io");
        assert_eq!(envelope["error"]["effects"], "unknown");
        assert!(receiver.recv().await.is_none());
    }

    #[test]
    fn diagnostic_sources_cpu_json_rejects_nonfinite_before_writing_row() {
        for load in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let sample = ios_core::instruments::CpuSample {
                cpu_count: 2,
                enabled_cpus: 2,
                end_mach_abs_time: 1,
                cpu_total_load: load,
                sample_type: 43,
            };
            let mut output = b"previous row\n".to_vec();
            let error = write_cpu_sample_to(&mut output, &sample, 2, true).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert_eq!(
                ios_core::classify_error(&error),
                ios_core::ErrorClass::Protocol
            );
            assert_eq!(output, b"previous row\n");
        }
    }

    #[tokio::test]
    async fn diagnostic_sources_cpu_owned_dtx_keeps_partial_row_primary_and_stop() {
        use ios_core::archive_dict;
        use ios_core::dtx::{
            decode_dtx_message_from_bytes, encode_dtx, read_dtx_frame, DtxError, DtxPayload,
        };
        use ios_core::instruments::{SysmontapConfig, SysmontapService};
        use std::error::Error;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for count in [0, 1] {
            let mut sample = plist::Dictionary::new();
            sample.insert("CPUCount".into(), plist::Value::Integer(2.into()));
            sample.insert("EnabledCPUs".into(), plist::Value::Integer(2.into()));
            sample.insert("Type".into(), plist::Value::Integer(43.into()));
            sample.insert(
                "SystemCPUUsage".into(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "CPU_TotalLoad".to_owned(),
                    plist::Value::Real(25.0),
                )])),
            );
            // The dictionary encoder recursively archives the nested array and
            // dictionaries. Re-root its generated document at that array.
            let archived = archive_dict(vec![(
                "samples".to_owned(),
                plist::Value::Array(vec![plist::Value::Dictionary(sample)]),
            )]);
            let mut document = plist::Value::from_reader(std::io::Cursor::new(archived)).unwrap();
            let root = document.as_dictionary().unwrap()["$top"]
                .as_dictionary()
                .unwrap()["root"]
                .as_uid()
                .unwrap()
                .get();
            let array_root = document.as_dictionary().unwrap()["$objects"]
                .as_array()
                .unwrap()[usize::try_from(root).unwrap()]
            .as_dictionary()
            .unwrap()["NS.objects"]
                .as_array()
                .unwrap()[0]
                .clone();
            document.as_dictionary_mut().unwrap()["$top"]
                .as_dictionary_mut()
                .unwrap()
                .insert("root".to_owned(), array_root);
            let mut payload = Vec::new();
            document.to_writer_binary(&mut payload).unwrap();
            // Check the owned fixture with the actual public codec before use.
            let sample_frame = encode_dtx(10, 0, 1, false, 3, &payload, &[]);
            let decoded = decode_dtx_message_from_bytes(&sample_frame)
                .unwrap()
                .unwrap()
                .0;
            assert!(matches!(
                decoded.payload,
                DtxPayload::Response(ios_core::dtx::NSObject::Array(_))
            ));
            let (stream, mut peer) = tokio::io::duplex(8192);
            let caller = async move {
                let mut service =
                    SysmontapService::start(stream, &SysmontapConfig::default(), None, None)
                        .await
                        .unwrap();
                let mut rows = Vec::new();
                let mut reports = 0;
                let result = consume_cpu_samples(
                    &mut service,
                    count,
                    None,
                    |sample, received| {
                        write_cpu_sample_to(&mut rows, sample, received, true).map_err(Into::into)
                    },
                    |_| {
                        reports += 1;
                        Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "owned-private-diagnostic",
                        ))
                    },
                )
                .await;
                assert_eq!(
                    rows,
                    b"{\"cpu_total_load\":25.00,\"cpu_count\":2,\"enabled_cpus\":2}\n"
                );
                let parsed: serde_json::Value = serde_json::from_slice(&rows).unwrap();
                assert_eq!(parsed["cpu_total_load"], 25.0);
                assert_eq!(reports, usize::from(count == 0));
                if count == 0 {
                    let error = result.unwrap_err();
                    assert_eq!(
                        ios_core::classify_error(error.as_ref()),
                        ios_core::ErrorClass::Io
                    );
                    let DtxError::Io(io) = error.downcast_ref::<DtxError>().unwrap() else {
                        panic!("primary replaced")
                    };
                    assert_eq!(io.kind(), std::io::ErrorKind::UnexpectedEof);
                    assert!(io.source().is_none());
                } else {
                    result.unwrap();
                }
                drop(service);
            };
            let server = async move {
                let mut messages = Vec::new();
                for _ in 0..2 {
                    let request = read_dtx_frame(&mut peer).await.unwrap();
                    peer.write_all(&encode_dtx(
                        request.identifier,
                        1,
                        request.channel_code,
                        false,
                        3,
                        &[],
                        &[],
                    ))
                    .await
                    .unwrap();
                    messages.push(request);
                }
                messages.push(read_dtx_frame(&mut peer).await.unwrap());
                peer.write_all(&sample_frame).await.unwrap();
                peer.shutdown().await.unwrap();
                let mut bytes = Vec::new();
                peer.read_to_end(&mut bytes).await.unwrap();
                let mut offset = 0;
                while offset < bytes.len() {
                    let (message, size) = decode_dtx_message_from_bytes(&bytes[offset..])
                        .unwrap()
                        .unwrap();
                    offset += size;
                    messages.push(message);
                }
                // A completed EOF now invalidates DTX before best-effort
                // stop. Count completion still sends stop on a usable stream.
                assert_eq!(messages.len(), if count == 0 { 3 } else { 4 });
                assert_eq!(
                    messages.iter().map(|m| m.identifier).collect::<Vec<_>>(),
                    if count == 0 {
                        vec![5, 6, 7]
                    } else {
                        vec![5, 6, 7, 8]
                    }
                );
                if count > 0 {
                    let DtxPayload::MethodInvocation { selector, .. } = &messages[3].payload else {
                        panic!("stop missing")
                    };
                    assert_eq!(selector, "stop");
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                tokio::join!(caller, server);
            })
            .await
            .unwrap();
        }
    }

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: InstrumentsSub,
    }

    #[test]
    fn parses_notifications_subcommand() {
        let cmd = TestCli::parse_from([
            "instruments",
            "notifications",
            "--count",
            "3",
            "--timeout",
            "15",
        ]);
        match cmd.command {
            InstrumentsSub::Notifications { count, timeout } => {
                assert_eq!(count, 3);
                assert_eq!(timeout, 15);
            }
            _ => panic!("expected notifications subcommand"),
        }
    }

    #[test]
    fn parses_cpu_timeout_flag() {
        let cmd = TestCli::parse_from(["instruments", "cpu", "--count", "0", "--timeout", "5"]);
        match cmd.command {
            InstrumentsSub::Cpu {
                count,
                rate,
                timeout,
                json,
            } => {
                assert_eq!(count, 0);
                assert_eq!(rate, 10);
                assert_eq!(timeout, Some(5));
                assert!(!json);
            }
            _ => panic!("expected cpu subcommand"),
        }
    }

    #[test]
    fn parses_ps_apps_flag() {
        let cmd = TestCli::parse_from(["instruments", "ps", "--apps"]);
        match cmd.command {
            InstrumentsSub::Ps { apps, name, json } => {
                assert!(apps);
                assert_eq!(name, None);
                assert!(!json);
            }
            _ => panic!("expected ps subcommand"),
        }
    }

    #[test]
    fn parses_ps_json_flag() {
        let cmd = TestCli::parse_from(["instruments", "ps", "--json"]);
        match cmd.command {
            InstrumentsSub::Ps { apps, name, json } => {
                assert!(!apps);
                assert_eq!(name, None);
                assert!(json);
            }
            _ => panic!("expected ps subcommand"),
        }
    }

    #[test]
    fn parses_sysattrs_subcommand() {
        let cmd = TestCli::parse_from(["instruments", "sysattrs", "--json"]);
        match cmd.command {
            InstrumentsSub::Sysattrs { json } => assert!(json),
            _ => panic!("expected sysattrs subcommand"),
        }
    }

    #[test]
    fn parses_procattrs_subcommand() {
        let cmd = TestCli::parse_from(["instruments", "procattrs"]);
        match cmd.command {
            InstrumentsSub::Procattrs { json } => assert!(!json),
            _ => panic!("expected procattrs subcommand"),
        }
    }

    #[test]
    fn parses_ps_name_filter() {
        let cmd = TestCli::parse_from(["instruments", "ps", "--name", "Chat"]);
        match cmd.command {
            InstrumentsSub::Ps { apps, name, json } => {
                assert!(!apps);
                assert_eq!(name.as_deref(), Some("Chat"));
                assert!(!json);
            }
            _ => panic!("expected ps subcommand"),
        }
    }

    #[test]
    fn format_plist_value_renders_scalars() {
        assert_eq!(
            format_plist_value(&plist::Value::String("cpuUsage".into())),
            "cpuUsage"
        );
        assert_eq!(format_plist_value(&plist::Value::Integer(42.into())), "42");
        assert_eq!(format_plist_value(&plist::Value::Boolean(true)), "true");
    }

    #[test]
    fn parses_apps_subcommand() {
        let cmd = TestCli::parse_from(["instruments", "apps", "--json"]);
        match cmd.command {
            InstrumentsSub::Apps { json } => assert!(json),
            _ => panic!("expected apps subcommand"),
        }
    }

    #[test]
    fn parses_energy_subcommand() {
        let cmd = TestCli::parse_from([
            "instruments",
            "energy",
            "--pid",
            "12,34",
            "--count",
            "5",
            "--json",
        ]);
        match cmd.command {
            InstrumentsSub::Energy { pid, count, json } => {
                assert_eq!(pid, vec![12, 34]);
                assert_eq!(count, 5);
                assert!(json);
            }
            _ => panic!("expected energy subcommand"),
        }
    }

    #[test]
    fn parses_network_subcommand() {
        let cmd = TestCli::parse_from(["instruments", "network", "--count", "3"]);
        match cmd.command {
            InstrumentsSub::Network { count, json } => {
                assert_eq!(count, 3);
                assert!(!json);
            }
            _ => panic!("expected network subcommand"),
        }
    }

    #[test]
    fn parses_gpu_subcommand() {
        let cmd = TestCli::parse_from(["instruments", "gpu", "--count", "2", "--json"]);
        match cmd.command {
            InstrumentsSub::Gpu { count, json } => {
                assert_eq!(count, 2);
                assert!(json);
            }
            _ => panic!("expected gpu subcommand"),
        }
    }

    #[test]
    fn parses_trace_subcommand() {
        let cmd = TestCli::parse_from(["instruments", "trace", "--pid", "42", "--count", "3"]);
        match cmd.command {
            InstrumentsSub::Trace { pid, count, json } => {
                assert_eq!(pid, Some(42));
                assert_eq!(count, 3);
                assert!(!json);
            }
            _ => panic!("expected trace subcommand"),
        }
    }

    #[test]
    fn parses_fps_subcommand() {
        let cmd = TestCli::parse_from([
            "instruments",
            "fps",
            "--count",
            "5",
            "--window-ms",
            "750",
            "--json",
        ]);
        match cmd.command {
            InstrumentsSub::Fps {
                count,
                window_ms,
                json,
            } => {
                assert_eq!(count, 5);
                assert_eq!(window_ms, 750);
                assert!(json);
            }
            _ => panic!("expected fps subcommand"),
        }
    }

    #[test]
    fn parses_sysmon_process_subcommand() {
        let cmd = TestCli::parse_from([
            "instruments",
            "sysmon-process",
            "--count",
            "3",
            "--name",
            "Safari",
            "--json",
        ]);
        match cmd.command {
            InstrumentsSub::SysmonProcess {
                count,
                name,
                pid,
                json,
            } => {
                assert_eq!(count, 3);
                assert_eq!(name.as_deref(), Some("Safari"));
                assert_eq!(pid, None);
                assert!(json);
            }
            _ => panic!("expected sysmon-process subcommand"),
        }
    }

    #[test]
    fn parses_sysmon_process_pid_filter() {
        let cmd = TestCli::parse_from(["instruments", "sysmon-process", "--pid", "42"]);
        match cmd.command {
            InstrumentsSub::SysmonProcess {
                count,
                name,
                pid,
                json,
            } => {
                assert_eq!(count, 0);
                assert_eq!(name, None);
                assert_eq!(pid, Some(42));
                assert!(!json);
            }
            _ => panic!("expected sysmon-process subcommand"),
        }
    }

    #[test]
    fn parses_sysmon_threshold_subcommand() {
        let cmd = TestCli::parse_from([
            "instruments",
            "sysmon-threshold",
            "5.0",
            "--count",
            "10",
            "--json",
        ]);
        match cmd.command {
            InstrumentsSub::SysmonThreshold {
                threshold,
                count,
                json,
            } => {
                assert!((threshold - 5.0).abs() < f64::EPSILON);
                assert_eq!(count, 10);
                assert!(json);
            }
            _ => panic!("expected sysmon-threshold subcommand"),
        }
    }

    #[test]
    fn format_bytes_human_readable() {
        assert_eq!(format_bytes(500), "500B");
        assert_eq!(format_bytes(1536), "1.5KB");
        assert_eq!(format_bytes(5_242_880), "5.0MB");
        assert_eq!(format_bytes(1_610_612_736), "1.5GB");
    }

    #[test]
    fn kdebug_event_slice_skips_stackshot_bplist_and_v2_v3_headers() {
        let mut started = false;
        let mut stackshot = KDEBUG_STACKSHOT_HEADER.to_vec();
        stackshot.extend_from_slice(&[0xAA; 128]);
        assert!(kdebug_event_slice(&stackshot, &mut started).is_empty());
        assert!(!started);

        assert!(kdebug_event_slice(b"bplist00...", &mut started).is_empty());
        assert!(!started);

        let record = fps_record(1234);
        // RAW_VERSION2 with 0 threads -> padded to 4096 bytes, followed by 1 kd_buf record.
        let mut v2 = KDEBUG_RAW_VERSION2.to_vec();
        v2.extend_from_slice(&0u32.to_le_bytes());
        v2.resize(KDEBUG_V2_EVENTS_ALIGNMENT, 0xFF);
        v2.extend_from_slice(&record);
        let sliced = kdebug_event_slice(&v2, &mut started);
        assert!(started);
        assert_eq!(sliced, record.as_slice());

        // Subsequent chunk starting with RAW_VERSION3 bytes is treated as plain events once started.
        let mut after_start = KDEBUG_RAW_VERSION3.to_vec();
        after_start.resize(64, 0x11);
        assert_eq!(
            kdebug_event_slice(&after_start, &mut started),
            after_start.as_slice()
        );

        // Fresh stream with RAW_VERSION3 and 200 threads -> 288 + 200*32 = 6688 -> aligned to 8192.
        let mut started_v3 = false;
        let mut v3 = KDEBUG_RAW_VERSION3.to_vec();
        v3.extend_from_slice(&200u32.to_le_bytes());
        v3.resize(8192, 0xEE);
        v3.extend_from_slice(&record);
        assert_eq!(kdebug_event_slice(&v3, &mut started_v3), record.as_slice());
        assert!(started_v3);

        // Corrupt thread count overflows safely to empty slice.
        let mut started_overflow = false;
        let mut overflow = KDEBUG_RAW_VERSION2.to_vec();
        overflow.extend_from_slice(&u32::MAX.to_le_bytes());
        overflow.resize(512, 0);
        assert!(kdebug_event_slice(&overflow, &mut started_overflow).is_empty());
        assert!(started_overflow);
    }

    #[test]
    fn build_kdebug_filters_encodes_class_and_subclass() {
        assert_eq!(build_kdebug_filters(&[], &[]), vec![u32::MAX]);
        assert_eq!(build_kdebug_filters(&[49], &[]), vec![0x31FF_0000]);
        assert_eq!(build_kdebug_filters(&[49], &[128]), vec![0x3180_0000]);
        assert_eq!(
            build_kdebug_filters(&[49, 1], &[128, 2]),
            vec![0x0102_0000, 0x0180_0000, 0x3102_0000, 0x3180_0000]
        );
        assert_eq!(build_kdebug_filters(&[], &[128]), vec![u32::MAX]);
    }

    #[tokio::test]
    async fn kdebug_ctrl_c_sends_stop_to_release_kperf() {
        let (stream, peer) = tokio::io::duplex(4096);
        let (mut session, mut peer) = fps_fixture(stream, peer).await;
        let caller =
            consume_kdebug_events(&mut session, 0, &[], &[], true, std::future::ready(Ok(())));
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(caller, fps_expect_stop(&mut peer))
        })
        .await
        .unwrap();
        result.unwrap();
    }

    #[test]
    fn parses_callstacks_live_subcommand_and_validates_interval() {
        let default_cmd = TestCli::parse_from(["instruments", "callstacks-live"]);
        assert!(matches!(
            default_cmd.command,
            InstrumentsSub::CallstacksLive { count: 0, .. }
        ));

        let short_count = TestCli::parse_from(["instruments", "callstacks-live", "-n", "7"]);
        assert!(matches!(
            short_count.command,
            InstrumentsSub::CallstacksLive { count: 7, .. }
        ));

        let cmd = TestCli::parse_from([
            "instruments",
            "callstacks-live",
            "--count",
            "15",
            "--pid",
            "42",
            "--process",
            "Demo",
            "--interval-ms",
            "20",
            "--waiting-threads",
            "--unique",
            "--symbols-dir",
            "syms",
            "--symbol-server",
            "http://127.0.0.1:3993",
        ]);
        match cmd.command {
            InstrumentsSub::CallstacksLive {
                count,
                pid,
                process,
                interval_ms,
                waiting_threads,
                unique,
                folded,
                symbols_dir,
                symbol_server,
            } => {
                assert_eq!(count, 15);
                assert_eq!(pid, Some(42));
                assert_eq!(process.as_deref(), Some("Demo"));
                assert_eq!(interval_ms, 20);
                assert!(waiting_threads);
                assert!(unique);
                assert!(!folded);
                assert_eq!(symbols_dir, Some(std::path::PathBuf::from("syms")));
                assert_eq!(symbol_server.as_deref(), Some("http://127.0.0.1:3993"));
            }
            _ => panic!("expected callstacks-live subcommand"),
        }
        assert!(callstack_interval_ns(0).is_err());
        assert_eq!(callstack_interval_ns(10).unwrap(), 10_000_000);
        assert!(callstack_interval_ns(u64::MAX).is_err());
    }

    fn callstack_threadmap_entry(tid: u64, pid: i32, name: &str) -> [u8; 32] {
        let mut entry = [0u8; 32];
        entry[0..8].copy_from_slice(&tid.to_le_bytes());
        entry[8..12].copy_from_slice(&pid.to_le_bytes());
        let copy_len = name.len().min(19);
        entry[12..12 + copy_len].copy_from_slice(&name.as_bytes()[..copy_len]);
        entry
    }

    fn callstack_kd_buf(ts: u64, args: [u64; 4], tid: u64, debug_id: u32, cpu_id: u32) -> [u8; 64] {
        let mut rec = [0u8; 64];
        rec[0..8].copy_from_slice(&ts.to_le_bytes());
        for (i, arg) in args.iter().enumerate() {
            let start = 8 + i * 8;
            rec[start..start + 8].copy_from_slice(&arg.to_le_bytes());
        }
        rec[40..48].copy_from_slice(&tid.to_le_bytes());
        rec[48..52].copy_from_slice(&debug_id.to_le_bytes());
        rec[52..56].copy_from_slice(&cpu_id.to_le_bytes());
        rec
    }

    fn build_raw_v2_callstack_chunk(
        threads: &[(u64, i32, &str)],
        samples: &[(u64, u64, &[u64])],
    ) -> Vec<u8> {
        const EVENT_PERF_EVENT: u32 = 0x2500_0000;
        const EVENT_PERF_STK_UDATA: u32 = 0x2502_0010;
        const EVENT_PERF_STK_UHDR: u32 = 0x2502_0018;
        const SAMPLER_USTACK: u64 = 0x08;

        let mut chunk = KDEBUG_RAW_VERSION2.to_vec();
        chunk.extend_from_slice(&(threads.len() as u32).to_le_bytes());
        chunk.resize(KDEBUG_RAW_VERSION_SIZE + KDEBUG_HEADER_V2_SIZE, 0);
        for &(tid, pid, name) in threads {
            chunk.extend_from_slice(&callstack_threadmap_entry(tid, pid, name));
        }
        chunk.resize(KDEBUG_V2_EVENTS_ALIGNMENT, 0);

        for &(ts, tid, frames) in samples {
            chunk.extend_from_slice(&callstack_kd_buf(
                ts,
                [SAMPLER_USTACK, 1, 0, 0],
                tid,
                EVENT_PERF_EVENT | 1,
                0,
            ));
            chunk.extend_from_slice(&callstack_kd_buf(
                ts + 1,
                [0x04, frames.len() as u64, 0, 0],
                tid,
                EVENT_PERF_STK_UHDR,
                0,
            ));
            for batch in frames.chunks(4) {
                let mut args = [0u64; 4];
                args[..batch.len()].copy_from_slice(batch);
                chunk.extend_from_slice(&callstack_kd_buf(
                    ts + 2,
                    args,
                    tid,
                    EVENT_PERF_STK_UDATA,
                    0,
                ));
            }
        }
        chunk
    }

    #[tokio::test]
    async fn callstacks_live_ctrl_c_sends_stop() {
        let (stream, peer) = tokio::io::duplex(4096);
        let (mut session, mut peer) = fps_fixture(stream, peer).await;
        let opts = CallstacksLiveOptions {
            count: 0,
            pid: None,
            process: None,
            interval_ms: 10,
            waiting_threads: false,
            unique: false,
            folded: true,
            symbols_dir: None,
            symbol_server: None,
        };
        let caller =
            consume_callstack_events(&mut session, &opts, None, None, std::future::ready(Ok(())));
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(caller, fps_expect_stop(&mut peer))
        })
        .await
        .unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn callstacks_live_count_stops_cleanly_and_sends_stop() {
        use tokio::io::AsyncWriteExt;

        let (stream, peer) = tokio::io::duplex(65_536);
        let (mut session, mut peer) = fps_fixture(stream, peer).await;
        let chunk = build_raw_v2_callstack_chunk(
            &[(500, 99, "SpringBoard"), (600, 100, "OtherProc")],
            &[
                (1000, 600, &[0x1_0000_0900]),
                (2000, 500, &[0x1_0000_0200, 0x1_0000_0100]),
                (3000, 500, &[0x1_0000_0300, 0x1_0000_0100]),
                (4000, 500, &[0x1_0000_0400, 0x1_0000_0100]),
            ],
        );
        peer.write_all(&fps_raw_frame(&chunk)).await.unwrap();

        let opts = CallstacksLiveOptions {
            count: 2,
            pid: Some(99),
            process: None,
            interval_ms: 10,
            waiting_threads: false,
            unique: false,
            folded: false,
            symbols_dir: None,
            symbol_server: None,
        };
        let mut emitted = Vec::new();
        let caller = consume_callstack_events_with(
            &mut session,
            &opts,
            None,
            None,
            std::future::pending(),
            |line| {
                emitted.push(line.to_string());
                Ok(())
            },
        );
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(caller, fps_expect_stop(&mut peer))
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(emitted.len(), 2);
        assert!(emitted[0].contains("SpringBoard [99]"));
        assert!(emitted[0].contains("0x100000200"));
        assert!(emitted[1].contains("0x100000300"));
        assert!(!emitted.iter().any(|entry| entry.contains("0x100000400")));
    }

    #[tokio::test]
    async fn callstacks_live_count_with_folded_emits_aggregated_stacks_and_sends_stop() {
        use tokio::io::AsyncWriteExt;

        let (stream, peer) = tokio::io::duplex(65_536);
        let (mut session, mut peer) = fps_fixture(stream, peer).await;
        let chunk = build_raw_v2_callstack_chunk(
            &[(500, 99, "SpringBoard"), (600, 100, "OtherProc")],
            &[
                (1000, 600, &[0x1_0000_0900]),
                (2000, 500, &[0x1_0000_0200, 0x1_0000_0100]),
                (3000, 500, &[0x1_0000_0200, 0x1_0000_0100]),
                (4000, 500, &[0x1_0000_0300, 0x1_0000_0100]),
            ],
        );
        peer.write_all(&fps_raw_frame(&chunk)).await.unwrap();

        let opts = CallstacksLiveOptions {
            count: 2,
            pid: None,
            process: Some("springboard".into()),
            interval_ms: 10,
            waiting_threads: false,
            unique: false,
            folded: true,
            symbols_dir: None,
            symbol_server: None,
        };
        let mut emitted = Vec::new();
        let caller = consume_callstack_events_with(
            &mut session,
            &opts,
            None,
            None,
            std::future::pending(),
            |line| {
                emitted.push(line.to_string());
                Ok(())
            },
        );
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(caller, fps_expect_stop(&mut peer))
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(
            emitted,
            vec!["SpringBoard;0x100000100;0x100000200 2".to_string()]
        );
    }

    #[tokio::test]
    async fn callstacks_live_count_with_unique_counts_only_unique_stacks_and_sends_stop() {
        use tokio::io::AsyncWriteExt;

        let (stream, peer) = tokio::io::duplex(65_536);
        let (mut session, mut peer) = fps_fixture(stream, peer).await;
        let chunk = build_raw_v2_callstack_chunk(
            &[(500, 99, "SpringBoard")],
            &[
                (1000, 500, &[0x1_0000_0200, 0x1_0000_0100]),
                (2000, 500, &[0x1_0000_0200, 0x1_0000_0100]),
                (3000, 500, &[0x1_0000_0300, 0x1_0000_0100]),
                (4000, 500, &[0x1_0000_0400, 0x1_0000_0100]),
            ],
        );
        peer.write_all(&fps_raw_frame(&chunk)).await.unwrap();

        let opts = CallstacksLiveOptions {
            count: 2,
            pid: None,
            process: None,
            interval_ms: 10,
            waiting_threads: false,
            unique: true,
            folded: false,
            symbols_dir: None,
            symbol_server: None,
        };
        let mut emitted = Vec::new();
        let caller = consume_callstack_events_with(
            &mut session,
            &opts,
            None,
            None,
            std::future::pending(),
            |line| {
                emitted.push(line.to_string());
                Ok(())
            },
        );
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(caller, fps_expect_stop(&mut peer))
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(emitted.len(), 2);
        assert!(emitted[0].contains("0x100000200"));
        assert!(emitted[1].contains("0x100000300"));
        assert!(!emitted.iter().any(|entry| entry.contains("0x100000400")));
    }

    #[tokio::test]
    async fn callstacks_live_waits_for_end_notice_after_stop_before_returning() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::AsyncWriteExt;

        let (stream, peer) = tokio::io::duplex(65_536);
        let (mut session, mut peer) = fps_fixture(stream, peer).await;
        let chunk = build_raw_v2_callstack_chunk(
            &[(500, 99, "SpringBoard")],
            &[(1000, 500, &[0x1_0000_0200, 0x1_0000_0100])],
        );
        let post_stop_chunk = build_raw_v2_callstack_chunk(
            &[(500, 99, "SpringBoard")],
            &[(2000, 500, &[0x1_0000_0300, 0x1_0000_0100])],
        );
        peer.write_all(&fps_raw_frame(&chunk)).await.unwrap();

        let opts = CallstacksLiveOptions {
            count: 1,
            pid: None,
            process: None,
            interval_ms: 10,
            waiting_threads: false,
            unique: false,
            folded: true,
            symbols_dir: None,
            symbol_server: None,
        };
        let end_notice_sent = AtomicBool::new(false);
        let mut emitted = Vec::new();
        let caller = async {
            let result = consume_callstack_events_with(
                &mut session,
                &opts,
                None,
                None,
                std::future::pending(),
                |line| {
                    emitted.push(line.to_string());
                    Ok(())
                },
            )
            .await;
            assert!(
                end_notice_sent.load(Ordering::SeqCst),
                "consume_callstack_events_with returned before k=5 end notice arrived"
            );
            result
        };
        let server = async {
            let request = ios_core::dtx::read_dtx_frame(&mut peer).await.unwrap();
            assert_eq!(request.channel_code, 2);
            assert!(
                matches!(request.payload, ios_core::dtx::DtxPayload::MethodInvocation { selector, .. } if selector == "stop")
            );
            peer.write_all(&fps_raw_frame(&post_stop_chunk))
                .await
                .unwrap();
            let other_notice =
                ios_core::archive_dict(vec![("k".into(), plist::Value::Integer(6.into()))]);
            peer.write_all(&ios_core::dtx::encode_dtx(
                101,
                0,
                -2,
                false,
                3,
                &other_notice,
                &[],
            ))
            .await
            .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            end_notice_sent.store(true, Ordering::SeqCst);
            let end_notice =
                ios_core::archive_dict(vec![("k".into(), plist::Value::Integer(5.into()))]);
            peer.write_all(&ios_core::dtx::encode_dtx(
                102,
                0,
                -2,
                false,
                3,
                &end_notice,
                &[],
            ))
            .await
            .unwrap();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(
            emitted,
            vec!["SpringBoard;0x100000100;0x100000200 1".to_string()]
        );
    }
}
