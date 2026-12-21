crate::redaction::error_debug!(CrashReportError);

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio_stream::Stream;

use crate::services::afc::{AfcClient, AfcError, AfcFileInfo, AfcStatusCode};

pub const CRASHREPORT_MOVER_SERVICE: &str = "com.apple.crashreportmover";
pub const CRASHREPORT_COPY_MOBILE_SERVICE: &str = "com.apple.crashreportcopymobile";
pub const RSD_CRASHREPORT_MOVER_SERVICE: &str = "com.apple.crashreportmover.shim.remote";
pub const RSD_CRASHREPORT_COPY_MOBILE_SERVICE: &str = "com.apple.crashreportcopymobile.shim.remote";

/// Maximum report size accepted by the structured parser.  Crash reports are
/// diagnostic input, so a corrupt device entry must not turn a CLI invocation
/// into an unbounded allocation.
pub const MAX_CRASH_REPORT_BYTES: usize = 16 * 1024 * 1024;
const MAX_CRASH_REPORT_LINES: usize = 200_000;
const MAX_CRASH_REPORT_LINE_BYTES: usize = 1024 * 1024;
const MAX_WATCH_PARSE_RETRIES: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashReportEntry {
    pub path: String,
    pub size: Option<u64>,
    pub modified: Option<String>,
}

#[derive(thiserror::Error)]
pub enum CrashReportError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("AFC error: {0}")]
    Afc(#[from] AfcError),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("crash report operation timed out")]
    Timeout,
    #[error("invalid pattern '{pattern}': {message}")]
    InvalidPattern { pattern: String, message: String },
}

#[derive(thiserror::Error)]
#[error("native crash report parse failure")]
struct NativeReportParseFailure(#[source] Box<dyn std::error::Error + Send + Sync>);

crate::redaction::error_debug!(NativeReportParseFailure);

fn native_error(
    kind: std::io::ErrorKind,
    phase: &'static str,
    source: impl std::error::Error + Send + Sync + 'static,
) -> CrashReportError {
    CrashReportError::Io(crate::error::context::retained_io(kind, phase, source))
}

fn report_parse_error(
    phase: &'static str,
    source: impl std::error::Error + Send + Sync + 'static,
) -> CrashReportError {
    native_error(
        std::io::ErrorKind::InvalidData,
        phase,
        NativeReportParseFailure(Box::new(source)),
    )
}

fn is_report_parse_failure(error: &CrashReportError) -> bool {
    if matches!(error, CrashReportError::Protocol(_)) {
        return true;
    }
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(error);
    for _ in 0..32 {
        let Some(error) = next else { break };
        if error.is::<NativeReportParseFailure>() {
            return true;
        }
        next = error.source();
    }
    false
}

/// The small, stable subset of an Apple crash report that is useful to
/// callers.  `raw` retains the complete bounded JSON object (or legacy text)
/// so new Apple fields do not get silently discarded.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ParsedCrashReport {
    pub path: String,
    pub format: String,
    pub incident_id: Option<String>,
    pub timestamp: Option<String>,
    pub process: Option<String>,
    pub bundle_id: Option<String>,
    /// Executable path reported by the crash payload, when present.
    pub process_path: Option<String>,
    pub pid: Option<u64>,
    pub exception: Option<String>,
    pub termination: Option<String>,
    pub triggered_thread: Option<u64>,
    pub threads: Vec<CrashThread>,
    pub images: Vec<CrashImage>,
    pub raw: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CrashThread {
    pub id: Option<u64>,
    pub name: Option<String>,
    pub crashed: bool,
    pub frames: Vec<CrashFrame>,
    pub raw: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CrashFrame {
    pub image: Option<String>,
    pub symbol: Option<String>,
    pub raw: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CrashImage {
    pub name: Option<String>,
    pub path: Option<String>,
    pub uuid: Option<String>,
    pub raw: serde_json::Value,
}

/// Classification of an IPS JSON v2 report by `bug_type` and body structure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IpsReportKind {
    Crash,
    Stackshot,
    KernelPanic,
    Spindump,
    Other(String),
}

/// Normalized callstack frame from an IPS v2 crash, stackshot, panic, or spindump report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IpsFrame {
    pub image_index: Option<usize>,
    pub image_name: Option<String>,
    pub image_uuid: Option<String>,
    pub image_offset: Option<u64>,
    pub image_base: Option<u64>,
    pub symbol: Option<String>,
    pub symbol_location: Option<u64>,
    pub address: Option<u64>,
    pub is_kernel: bool,
}

/// Normalized thread entry inside an [`IpsProcess`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IpsThread {
    pub id: Option<u64>,
    pub name: Option<String>,
    pub queue: Option<String>,
    pub triggered: bool,
    pub state: Vec<String>,
    pub running: bool,
    pub frames: Vec<IpsFrame>,
}

/// Normalized process snapshot inside a [`ParsedIpsReport`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IpsProcess {
    pub pid: Option<u64>,
    pub name: String,
    pub resident_memory_bytes: Option<u64>,
    pub times_throttled: Option<u64>,
    pub threads: Vec<IpsThread>,
    pub images: Vec<CrashImage>,
}

/// Structured fields parsed from an IPS `bug_type == "210"` kernel panic report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KernelPanicDetails {
    pub panic_string: Option<String>,
    pub panic_caller: Option<u64>,
    pub debugger_message: Option<String>,
    pub os_version: Option<String>,
    pub kernel_version: Option<String>,
    pub kernel_uuid: Option<String>,
    pub panicked_task_pid: Option<u64>,
    pub panicked_task_name: Option<String>,
    pub panicked_thread_id: Option<u64>,
    pub kexts_in_backtrace: Vec<String>,
}

/// Typed IPS JSON v2 report supporting stackshots (`288`), kernel panics (`210`),
/// spindumps, and single-process crash reports (`309`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ParsedIpsReport {
    pub path: String,
    pub bug_type: Option<String>,
    pub kind: IpsReportKind,
    pub incident_id: Option<String>,
    pub timestamp: Option<String>,
    pub os_version: Option<String>,
    pub product_type: Option<String>,
    pub exception: Option<String>,
    pub termination: Option<String>,
    pub triggered_thread: Option<u64>,
    pub images: Vec<CrashImage>,
    pub processes: Vec<IpsProcess>,
    pub panic: Option<KernelPanicDetails>,
    pub raw: serde_json::Value,
}

/// Bounded polling options for [`CrashReportClient::watch_reports`].
#[derive(Debug, Clone)]
pub struct CrashWatchOptions {
    pub poll_interval: Duration,
    pub timeout: Option<Duration>,
    pub max_reports: usize,
}

impl Default for CrashWatchOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(1),
            timeout: None,
            max_reports: 1_000,
        }
    }
}

pub struct CrashReportClient<S> {
    afc: AfcClient<S>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> CrashReportClient<S> {
    pub fn new(stream: S) -> Self {
        Self {
            afc: AfcClient::new(stream),
        }
    }

    pub async fn list_reports(
        &mut self,
        pattern: Option<&str>,
    ) -> Result<Vec<CrashReportEntry>, CrashReportError> {
        let mut dirs = vec![".".to_string()];
        let mut entries = Vec::new();
        let compiled = compile_pattern(pattern.unwrap_or("*"))?;

        while let Some(dir) = dirs.pop() {
            let listing = match self.afc.list_dir(&dir).await {
                Ok(listing) => listing,
                Err(
                    err @ AfcError::Status(
                        AfcStatusCode::PermDenied | AfcStatusCode::ObjectNotFound,
                    ),
                ) if dir != "." => {
                    tracing::warn!(
                        path = %crate::redaction::diagnostic_id(&dir),
                        error = %crate::redaction::diagnostic_error(&err),
                        "skipping unreadable crash report directory"
                    );
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            for name in listing {
                let path = join_path(&dir, &name);
                let info = match self.afc.stat_info(&path).await {
                    Ok(info) => info,
                    Err(
                        err @ AfcError::Status(
                            AfcStatusCode::PermDenied | AfcStatusCode::ObjectNotFound,
                        ),
                    ) => {
                        tracing::warn!(
                            path = %crate::redaction::diagnostic_id(&path),
                            error = %crate::redaction::diagnostic_error(&err),
                            "skipping unreadable or vanished crash report entry"
                        );
                        continue;
                    }
                    Err(err) => return Err(err.into()),
                };
                if is_dir(&info) {
                    dirs.push(path);
                    continue;
                }
                if !compiled.matches(&name) {
                    continue;
                }
                entries.push(CrashReportEntry {
                    path,
                    size: info.size,
                    modified: modified_time(&info),
                });
            }
        }

        sort_reports(&mut entries);
        Ok(entries)
    }

    pub async fn remove_reports(
        &mut self,
        pattern: Option<&str>,
    ) -> Result<usize, CrashReportError> {
        let reports = self.list_reports(pattern).await?;
        for report in &reports {
            self.afc.remove(&report.path).await?;
        }
        Ok(reports.len())
    }

    pub async fn read_report(&mut self, report: &str) -> Result<Vec<u8>, CrashReportError> {
        let path = self.resolve_report_path(report).await?;
        Ok(self.afc.read_file(&path).await?.to_vec())
    }

    /// Read and parse one report from the device.
    pub async fn parse_report(
        &mut self,
        report: &str,
    ) -> Result<ParsedCrashReport, CrashReportError> {
        let path = self.resolve_report_path(report).await?;
        let data = self.read_report_for_parse(&path).await?;
        parse_report_bytes(&path, &data)
    }

    /// Alias matching the crash-report managers in the reference clients.
    pub async fn parse(&mut self, report: &str) -> Result<ParsedCrashReport, CrashReportError> {
        self.parse_report(report).await
    }

    /// Parse reports and return the newest `count` by event timestamp.
    pub async fn parse_latest(
        &mut self,
        pattern: Option<&str>,
        count: usize,
    ) -> Result<Vec<ParsedCrashReport>, CrashReportError> {
        if count == 0 {
            return Err(CrashReportError::Protocol(
                "parse_latest count must be greater than zero".into(),
            ));
        }
        let entries = self.list_reports(pattern).await?;
        let mut reports = Vec::with_capacity(entries.len());
        for entry in entries {
            if !is_parseable_report_path(&entry.path) {
                continue;
            }
            let data = self.read_report_for_parse(&entry.path).await?;
            reports.push(parse_report_bytes(&entry.path, &data)?);
        }
        if reports.is_empty() {
            return Err(CrashReportError::Protocol("no crash reports found".into()));
        }
        sort_parsed_reports(&mut reports);
        reports.truncate(count);
        Ok(reports)
    }

    /// Remove all entries below `path` without removing the path itself.
    /// `path` is relative to the crash-report AFC jail; `/` means its root.
    pub async fn clear_reports(&mut self, path: &str) -> Result<usize, CrashReportError> {
        let root = match path {
            "" | "." | "./" | "/" => ".".to_string(),
            _ => normalize_report_path(path)?,
        };
        let entries = self.afc.list_dir(&root).await?;
        let mut removed = 0;
        for name in entries {
            let child = join_path(&root, &name);
            match self.afc.remove_all(&child).await {
                Ok(()) => removed += 1,
                // iOS may recreate this bookkeeping directory while a clear
                // is in flight.  Match pmd3's documented exception, but do
                // not hide failures for arbitrary crash-report entries.
                Err(AfcError::Status(AfcStatusCode::DirNotEmpty))
                    if (root == "." && path_basename(&child) == "com.apple.appstored")
                        || child == "./DiagnosticLogs/sysdiagnose" =>
                {
                    if child == "./DiagnosticLogs/sysdiagnose" {
                        tracing::warn!(
                            path = %crate::redaction::diagnostic_id(&child),
                            "ignoring non-empty protected sysdiagnose directory during clear"
                        );
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(removed)
    }

    /// Alias matching pymobiledevice3's manager API.
    pub async fn clear(&mut self, path: &str) -> Result<usize, CrashReportError> {
        self.clear_reports(path).await
    }

    /// Watch for files appearing in the crash-report AFC jail.
    ///
    /// The pinned go-ios mover has no notification stream. This API therefore
    /// uses a bounded directory snapshot poll, seeded before the first poll so
    /// existing reports are not replayed. A report is only read after its
    /// `(size, modified)` signature is unchanged for one poll interval.
    pub fn watch_reports<'a>(
        &'a mut self,
        pattern: Option<&'a str>,
        options: CrashWatchOptions,
    ) -> impl Stream<Item = Result<ParsedCrashReport, CrashReportError>> + 'a {
        async_stream::try_stream! {
            let compiled = compile_pattern(pattern.unwrap_or("*"))?;
            if options.max_reports == 0 {
                Err::<(), CrashReportError>(CrashReportError::Protocol("watch max_reports must be greater than zero".into()))?;
            }
            let mut known = HashMap::<String, (Option<u64>, Option<String>)>::new();
            let mut pending = HashMap::<String, ((Option<u64>, Option<String>), u8)>::new();
            let started = Instant::now();
            let deadline = options
                .timeout
                .and_then(|timeout| tokio::time::Instant::now().checked_add(timeout));
            let initial = if let Some(deadline) = deadline {
                tokio::time::timeout_at(deadline, self.list_reports(pattern))
                    .await
                    .map_err(|error| {
                        native_error(std::io::ErrorKind::TimedOut, "list initial crash reports", error)
                    })??
            } else {
                self.list_reports(pattern).await?
            };
            for report in initial {
                known.insert(report.path, (report.size, report.modified));
            }
            let mut yielded = 0usize;
            loop {
                if let Some(timeout) = options.timeout {
                    if started.elapsed() >= timeout {
                        break;
                    }
                }
                let sleep_for = options.timeout
                    .and_then(|timeout| timeout.checked_sub(started.elapsed()))
                    .map(|remaining| options.poll_interval.min(remaining))
                    .unwrap_or(options.poll_interval);
                tokio::time::sleep(sleep_for).await;
                if let Some(timeout) = options.timeout {
                    if started.elapsed() >= timeout {
                        break;
                    }
                }
                if let Some(deadline) = deadline {
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                }
                let reports = if let Some(deadline) = deadline {
                    tokio::time::timeout_at(
                        deadline,
                        self.list_reports(Some(compiled.0.as_str())),
                    )
                    .await
                    .map_err(|error| {
                        native_error(std::io::ErrorKind::TimedOut, "poll crash reports", error)
                    })??
                } else {
                    self.list_reports(Some(compiled.0.as_str())).await?
                };
                let mut current = HashSet::new();
                for report in reports {
                    if !compiled.matches(path_basename(&report.path)) {
                        continue;
                    }
                    if !is_parseable_report_path(&report.path) {
                        continue;
                    }
                    current.insert(report.path.clone());
                    let signature = (report.size, report.modified.clone());
                    if known.get(&report.path) == Some(&signature) {
                        continue;
                    }
                    // A path may be recreated after a report is consumed.  Its
                    // new AFC signature must be treated as a new event, while
                    // an unchanged snapshot remains deduplicated above.
                    known.remove(&report.path);
                    if pending.len() >= options.max_reports && !pending.contains_key(&report.path) {
                        continue;
                    }
                    if pending
                        .get(&report.path)
                        .map(|(pending_signature, _)| pending_signature)
                        != Some(&signature)
                    {
                        pending.insert(report.path.clone(), (signature, 0));
                        continue;
                    }
                    let data = if let Some(deadline) = deadline {
                        tokio::time::timeout_at(deadline, self.afc.read_file(&report.path))
                            .await
                            .map_err(|error| {
                                native_error(std::io::ErrorKind::TimedOut, "read watched crash report", error)
                            })??
                            .to_vec()
                    } else {
                        self.afc.read_file(&report.path).await?.to_vec()
                    };
                    let parsed = match parse_report_bytes(&report.path, &data) {
                        Ok(parsed) => parsed,
                        Err(error) if is_report_parse_failure(&error) => {
                            let Some((_, retries)) = pending.get_mut(&report.path) else {
                                continue;
                            };
                            if *retries >= MAX_WATCH_PARSE_RETRIES {
                                Err::<(), CrashReportError>(error)?;
                                unreachable!("watch error propagation returned unexpectedly");
                            }
                            // AFC can expose the name before the producer has
                            // finished writing the two-line report. Retry a
                            // few times instead of losing the event or ending
                            // the stream on a transient JSON decode error.
                            *retries += 1;
                            continue;
                        }
                        Err(error) => {
                            Err::<(), CrashReportError>(error)?;
                            unreachable!("watch error propagation returned unexpectedly");
                        }
                    };
                    known.insert(report.path.clone(), signature);
                    pending.remove(&report.path);
                    yielded += 1;
                    yield parsed;
                    if yielded >= options.max_reports {
                        break;
                    }
                }
                known.retain(|path, _| current.contains(path));
                pending.retain(|path, _| current.contains(path));
                if yielded >= options.max_reports {
                    break;
                }
            }
        }
    }

    async fn resolve_report_path(&mut self, report: &str) -> Result<String, CrashReportError> {
        if report.contains('/') {
            return normalize_report_path(report);
        }

        let reports = self.list_reports(Some("*")).await?;
        resolve_report_path_from_entries(report, &reports)
    }

    /// Avoid handing a parser-bound report to AFC's much larger generic
    /// in-memory reader.  The stat is advisory (the file may grow), while the
    /// parser's final length check remains authoritative.
    async fn read_report_for_parse(&mut self, path: &str) -> Result<Vec<u8>, CrashReportError> {
        if let Some(size) = self.afc.stat_info(path).await?.size {
            if size > MAX_CRASH_REPORT_BYTES as u64 {
                return Err(CrashReportError::Protocol(format!(
                    "crash report {path} is {size} bytes; limit is {MAX_CRASH_REPORT_BYTES}"
                )));
            }
        }
        Ok(self.afc.read_file(path).await?.to_vec())
    }

    /// Alias matching the reference clients' watch operation.
    pub fn watch<'a>(
        &'a mut self,
        pattern: Option<&'a str>,
        options: CrashWatchOptions,
    ) -> impl Stream<Item = Result<ParsedCrashReport, CrashReportError>> + 'a {
        self.watch_reports(pattern, options)
    }
}

/// Complete the crashreport mover handshake with one absolute timeout.
pub async fn flush_reports<S>(stream: &mut S, timeout: Duration) -> Result<(), CrashReportError>
where
    S: AsyncRead + Unpin,
{
    let deadline = tokio::time::Instant::now()
        .checked_add(timeout)
        .ok_or(CrashReportError::Timeout)?;
    flush_reports_at(stream, deadline).await
}

/// Complete the RSD crashreport mover handshake.  RSD's lockdown shim sends
/// the five-byte `ping\0` acknowledgement used by pymobiledevice3, whereas
/// the classic lockdown service sends only the four bytes used by go-ios.
pub async fn flush_reports_rsd<S>(stream: &mut S, timeout: Duration) -> Result<(), CrashReportError>
where
    S: AsyncRead + Unpin,
{
    let deadline = tokio::time::Instant::now()
        .checked_add(timeout)
        .ok_or(CrashReportError::Timeout)?;
    flush_reports_rsd_at(stream, deadline).await
}

/// Complete the classic mover handshake before an absolute deadline.
///
/// This variant is useful when opening the service is part of the same
/// operation budget: callers can pass the original deadline instead of
/// converting the remaining time into a fresh relative timeout.
pub async fn flush_reports_at<S>(
    stream: &mut S,
    deadline: tokio::time::Instant,
) -> Result<(), CrashReportError>
where
    S: AsyncRead + Unpin,
{
    tokio::time::timeout_at(deadline, prepare_reports(stream))
        .await
        .map_err(|error| {
            native_error(std::io::ErrorKind::TimedOut, "flush crash reports", error)
        })??;
    Ok(())
}

/// Complete the RSD mover handshake (`ping\0`) before an absolute deadline.
pub async fn flush_reports_rsd_at<S>(
    stream: &mut S,
    deadline: tokio::time::Instant,
) -> Result<(), CrashReportError>
where
    S: AsyncRead + Unpin,
{
    tokio::time::timeout_at(deadline, prepare_reports_rsd(stream))
        .await
        .map_err(|error| {
            native_error(
                std::io::ErrorKind::TimedOut,
                "flush RSD crash reports",
                error,
            )
        })??;
    Ok(())
}

/// Parse an Apple `.ips` (header JSON followed by body JSON) or legacy
/// `.crash` text report without requiring a connected device.
pub fn parse_report_bytes(path: &str, data: &[u8]) -> Result<ParsedCrashReport, CrashReportError> {
    if data.len() > MAX_CRASH_REPORT_BYTES {
        return Err(CrashReportError::Protocol(format!(
            "crash report exceeds {MAX_CRASH_REPORT_BYTES} byte limit"
        )));
    }
    let extension = path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if extension == "crash" {
        return parse_legacy_crash(path, data);
    }
    parse_ips(path, data)
}

/// Parse an IPS JSON v2 report (`bug_type` `288` stackshot, `210` kernel panic,
/// spindump, or `309` crash report) or a plain-text Apple spindump / resource
/// exception `.ips` report (`bug_type` `145` disk writes, `202`/`206` CPU usage,
/// `142` wakeups, `90`, etc.) into a typed multi-process view.
pub fn parse_ips_report_bytes(
    path: &str,
    data: &[u8],
) -> Result<ParsedIpsReport, CrashReportError> {
    if data.len() > MAX_CRASH_REPORT_BYTES {
        return Err(CrashReportError::Protocol(format!(
            "crash report exceeds {MAX_CRASH_REPORT_BYTES} byte limit"
        )));
    }
    let text = std::str::from_utf8(data)
        .map_err(|error| report_parse_error("decode IPS report UTF-8", error))?;
    let (header_text, body_text) = text
        .split_once('\n')
        .ok_or_else(|| CrashReportError::Protocol(".ips report is missing its JSON body".into()))?;
    let header: serde_json::Value = match serde_json::from_str(header_text.trim()) {
        Ok(header) => header,
        Err(header_err) => {
            if text.trim_start().starts_with("Date/Time:") && is_strong_text_spindump(text) {
                return parse_text_spindump_ips(
                    path,
                    serde_json::Value::Object(serde_json::Map::new()),
                    text,
                );
            }
            return Err(report_parse_error(
                "decode IPS report header JSON",
                header_err,
            ));
        }
    };
    if !header.is_object() {
        return Err(CrashReportError::Protocol(
            ".ips header and body must be JSON objects".into(),
        ));
    }

    let header_bug_type = first_string(&[&header], &["bug_type"]);
    let body: serde_json::Value = match serde_json::from_str(body_text.trim()) {
        Ok(body) => body,
        Err(orig_err) => {
            if let Some(repaired) = repair_embedded_panic_newline(body_text) {
                serde_json::from_str(repaired.trim())
                    .map_err(|error| report_parse_error("decode IPS report body JSON", error))?
            } else if is_text_spindump_body(header_bug_type.as_deref(), body_text) {
                return parse_text_spindump_ips(path, header, body_text);
            } else {
                return Err(report_parse_error("decode IPS report body JSON", orig_err));
            }
        }
    };
    if !body.is_object() {
        return Err(CrashReportError::Protocol(
            ".ips header and body must be JSON objects".into(),
        ));
    }

    let sources = [&body, &header];
    let bug_type = first_string(&sources, &["bug_type"]);
    let kind = classify_ips_kind(bug_type.as_deref(), &body);
    let images = parse_ips_images(&body);
    let image_sources = parse_ips_image_sources(&body);
    let triggered_thread = first_u64(
        &sources,
        &["faultingThread", "triggeredThread", "triggered_thread"],
    );

    let panic = if matches!(kind, IpsReportKind::KernelPanic) {
        let panic_text = body
            .get("panicString")
            .or_else(|| body.get("string"))
            .and_then(serde_json::Value::as_str);
        panic_text.map(parse_kernel_panic_details)
    } else {
        None
    };

    let mut processes = parse_ips_processes(&body, &images, &image_sources, triggered_thread);
    if processes.is_empty() && matches!(kind, IpsReportKind::Crash | IpsReportKind::Other(_)) {
        let proc_name = first_string(&sources, &["name", "procName", "processName"])
            .unwrap_or_else(|| "unknown".to_string());
        let pid = first_u64(&sources, &["pid", "processId"]);
        let threads = parse_ips_threads_array(&body, &images, &image_sources, triggered_thread);
        if !threads.is_empty()
            || pid.is_some()
            || first_string(&sources, &["name", "procName", "processName"]).is_some()
        {
            processes.push(IpsProcess {
                pid,
                name: proc_name,
                resident_memory_bytes: body.get("residentMemoryBytes").and_then(value_to_u64),
                times_throttled: body.get("timesThrottled").and_then(value_to_u64),
                threads,
                images: images.clone(),
            });
        }
    }

    Ok(ParsedIpsReport {
        path: path.to_string(),
        bug_type,
        kind,
        incident_id: first_string(&sources, &["incident_id", "incidentId"]),
        timestamp: first_string(&sources, &["timestamp", "date", "captureTime"]),
        os_version: first_string(&sources, &["os_version", "osVersion"])
            .or_else(|| panic.as_ref().and_then(|p| p.os_version.clone())),
        product_type: first_string(&sources, &["modelCode", "productType", "machine"]),
        exception: nested_string(&sources, &["exception"], &["type", "exceptionType"])
            .or_else(|| first_string(&sources, &["exceptionType"])),
        termination: nested_string(&sources, &["termination"], &["reason", "by"])
            .or_else(|| first_string(&sources, &["terminationReason"])),
        triggered_thread,
        images,
        processes,
        panic,
        raw: serde_json::json!({ "header": header, "body": body }),
    })
}

fn repair_embedded_panic_newline(body_text: &str) -> Option<String> {
    let (head, rest) = body_text.split_once("\n  \n")?;
    let (_, tail) = rest.split_once("\",")?;
    let mut repaired = String::with_capacity(head.len() + 2 + tail.len());
    repaired.push_str(head);
    repaired.push_str("\",");
    repaired.push_str(tail);
    Some(repaired)
}

fn is_spindump_bug_type(bug_type: Option<&str>) -> bool {
    matches!(
        bug_type,
        Some(
            "11" | "12"
                | "17"
                | "22"
                | "25"
                | "45"
                | "90"
                | "142"
                | "145"
                | "185"
                | "202"
                | "206"
                | "207"
                | "222"
                | "223"
                | "228"
                | "239"
                | "243"
                | "302"
                | "310"
                | "328"
        )
    )
}

fn classify_ips_kind(bug_type: Option<&str>, body: &serde_json::Value) -> IpsReportKind {
    match bug_type {
        Some("288" | "186" | "188" | "509") => IpsReportKind::Stackshot,
        Some("210" | "110" | "151" | "10") => IpsReportKind::KernelPanic,
        bt if is_spindump_bug_type(bt) => IpsReportKind::Spindump,
        Some("309" | "109" | "327" | "385") => IpsReportKind::Crash,
        _ if body.get("panicString").is_some() => IpsReportKind::KernelPanic,
        _ if body.get("callTree").is_some() || body.get("spindump").is_some() => {
            IpsReportKind::Spindump
        }
        _ if body.get("processByPid").is_some() => IpsReportKind::Stackshot,
        Some(other) => IpsReportKind::Other(other.to_string()),
        None => IpsReportKind::Other("unknown".to_string()),
    }
}

fn strip_spindump_binary_section(text: &str) -> &str {
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "Spindump binary format" {
            return &text[..offset];
        }
        offset += line.len();
    }
    text
}

fn is_heaviest_stack_header(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed == "Heaviest stack for the target process:"
        || (trimmed.starts_with("Heaviest stack") && trimmed.ends_with(':'))
}

fn is_strong_text_spindump(text: &str) -> bool {
    let text = strip_spindump_binary_section(text);
    let mut has_process_header = false;
    let mut has_duration_or_steps = false;
    let mut has_spindump_frame = false;
    for line in text.lines().take(MAX_CRASH_REPORT_LINES) {
        if line.starts_with("Powerstats for:")
            || is_heaviest_stack_header(line)
            || line.starts_with("Event:")
            || line.starts_with("Data Source:")
            || parse_spindump_thread_header(line).is_some()
        {
            return true;
        }
        if parse_spindump_process_header(line).is_some() {
            has_process_header = true;
        } else if line.starts_with("Duration:") || line.starts_with("Steps:") {
            has_duration_or_steps = true;
        } else if let Some(parsed_line) = parse_spindump_stack_line(line) {
            if parsed_line.text.contains(" [0x") || parsed_line.text.contains(" [0X") {
                has_spindump_frame = true;
            }
        }
        if has_process_header && (has_duration_or_steps || has_spindump_frame) {
            return true;
        }
    }
    false
}

fn has_spindump_header_field(text: &str) -> bool {
    for line in text.lines().take(64) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("Date/Time:")
            || trimmed.starts_with("Command:")
            || trimmed.starts_with("Event:")
            || trimmed.starts_with("OS Version:")
            || trimmed.starts_with("Hardware model:")
            || trimmed.starts_with("Hardware Model:")
            || trimmed.starts_with("Duration:")
            || trimmed.starts_with("Powerstats for:")
            || trimmed.starts_with("Process:")
            || trimmed.starts_with("Incident Identifier:")
            || is_heaviest_stack_header(line)
            || trimmed == "Binary Images:"
        {
            return true;
        }
    }
    false
}

fn is_text_spindump_body(bug_type: Option<&str>, body_text: &str) -> bool {
    let trimmed = body_text.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('{') || trimmed.starts_with('[') {
        return false;
    }
    let text = strip_spindump_binary_section(body_text);
    is_strong_text_spindump(text)
        || (is_spindump_bug_type(bug_type) && has_spindump_header_field(text))
}

struct SpindumpImageEntry {
    start: u64,
    end: Option<u64>,
    global_index: usize,
    image: CrashImage,
}

struct SpindumpThreadHeader {
    tids: Vec<u64>,
    name: Option<String>,
    queue: Option<String>,
    details: Vec<String>,
}

struct ParsedSpindumpStackLine<'a> {
    starred: bool,
    text: &'a str,
}

struct RawSpindumpFrame {
    frame: IpsFrame,
    state: Option<String>,
}

#[derive(PartialEq, Eq, Hash)]
struct SpindumpImageKey {
    uuid: Option<String>,
    base: u64,
    path: Option<String>,
}

fn parse_text_spindump_ips(
    path: &str,
    header: serde_json::Value,
    body_text: &str,
) -> Result<ParsedIpsReport, CrashReportError> {
    let text_body = strip_spindump_binary_section(body_text);
    let mut all_lines = Vec::new();
    for (line_number, line) in text_body.lines().enumerate() {
        if line_number >= MAX_CRASH_REPORT_LINES {
            return Err(CrashReportError::Protocol(
                "spindump report has too many lines".into(),
            ));
        }
        if line.len() > MAX_CRASH_REPORT_LINE_BYTES {
            return Err(CrashReportError::Protocol(
                "spindump report line is too long".into(),
            ));
        }
        all_lines.push(line);
    }

    let mut sections: Vec<Vec<&str>> = vec![Vec::new()];
    for line in all_lines {
        if parse_spindump_process_header(line).is_some() {
            sections.push(Vec::new());
        }
        if let Some(current) = sections.last_mut() {
            current.push(line);
        }
    }

    let section0 = &sections[0];
    let heaviest_pos = section0
        .iter()
        .position(|line| is_heaviest_stack_header(line));
    let section0_images_pos = section0
        .iter()
        .position(|line| line.trim() == "Binary Images:");
    let fields_end = heaviest_pos
        .into_iter()
        .chain(section0_images_pos)
        .min()
        .unwrap_or(section0.len());
    let top_fields = parse_spindump_fields(&section0[..fields_end]);

    let mut heaviest_raw_frames = Vec::new();
    if let Some(pos) = heaviest_pos {
        let stop_at = section0_images_pos
            .filter(|&img_pos| img_pos > pos)
            .unwrap_or(section0.len());
        for &line in &section0[pos + 1..stop_at] {
            if let Some(stack_line) = parse_spindump_stack_line(line) {
                heaviest_raw_frames.push(parse_spindump_frame_text(
                    stack_line.text,
                    stack_line.starred,
                ));
            } else if !heaviest_raw_frames.is_empty() && line.trim().is_empty() {
                break;
            }
        }
    }

    let mut all_images: Vec<CrashImage> = Vec::new();
    let mut image_index_map: HashMap<SpindumpImageKey, usize> = HashMap::new();

    let mut register_images = |lines: &[&str]| -> Vec<SpindumpImageEntry> {
        let mut entries = Vec::new();
        for &line in lines {
            let Some((start, end, img)) = parse_spindump_binary_image_line(line) else {
                continue;
            };
            let key = SpindumpImageKey {
                uuid: img.uuid.clone(),
                base: start,
                path: img.path.clone(),
            };
            let global_index = *image_index_map.entry(key).or_insert_with(|| {
                let idx = all_images.len();
                all_images.push(img.clone());
                idx
            });
            entries.push(SpindumpImageEntry {
                start,
                end,
                global_index,
                image: img,
            });
        }
        entries
    };

    let section0_images = section0_images_pos
        .map(|pos| register_images(&section0[pos + 1..]))
        .unwrap_or_default();

    let mut processes: Vec<IpsProcess> = Vec::new();
    let mut process_image_tables: Vec<Vec<SpindumpImageEntry>> = Vec::new();

    for proc_lines in &sections[1..] {
        let Some((proc_name, proc_pid)) = proc_lines
            .first()
            .and_then(|line| parse_spindump_process_header(line))
        else {
            continue;
        };
        let images_pos = proc_lines
            .iter()
            .position(|line| line.trim() == "Binary Images:")
            .unwrap_or(proc_lines.len());
        let thread_starts: Vec<usize> = proc_lines[..images_pos]
            .iter()
            .enumerate()
            .skip(1)
            .filter_map(|(idx, line)| parse_spindump_thread_header(line).map(|_| idx))
            .collect();
        let stack_start = proc_lines[..images_pos]
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(idx, line)| parse_spindump_stack_line(line).map(|_| idx))
            .unwrap_or(images_pos);
        let proc_fields_end = thread_starts
            .first()
            .copied()
            .unwrap_or(images_pos)
            .min(stack_start);
        let proc_fields = parse_spindump_fields(&proc_lines[1..proc_fields_end]);
        let proc_img_entries = if images_pos < proc_lines.len() {
            register_images(&proc_lines[images_pos + 1..])
        } else {
            Vec::new()
        };

        let mut threads = Vec::new();
        if !thread_starts.is_empty() {
            for (idx, &start) in thread_starts.iter().enumerate() {
                let end = thread_starts.get(idx + 1).copied().unwrap_or(images_pos);
                let Some(th) = parse_spindump_thread_header(proc_lines[start]) else {
                    continue;
                };
                let raw_frames = parse_spindump_frames_slice(&proc_lines[start + 1..end]);
                let (frames, mut states, mut running) =
                    finalize_spindump_frames(raw_frames, &proc_img_entries);
                for detail in th.details {
                    if detail.to_ascii_lowercase().contains("running") {
                        running = true;
                    }
                    if !states.contains(&detail) {
                        states.push(detail);
                    }
                }
                threads.push(IpsThread {
                    id: th.tids.first().copied(),
                    name: th.name,
                    queue: th.queue,
                    triggered: false,
                    state: states,
                    running,
                    frames,
                });
            }
        } else if stack_start < images_pos {
            let raw_frames = parse_spindump_frames_slice(&proc_lines[stack_start..images_pos]);
            let (frames, states, running) = finalize_spindump_frames(raw_frames, &proc_img_entries);
            if !frames.is_empty() {
                let name = spindump_field(&proc_fields, "Num samples")
                    .map(|samples| format!("samples: {samples}"))
                    .or_else(|| Some("call tree".to_string()));
                threads.push(IpsThread {
                    id: None,
                    name,
                    queue: None,
                    triggered: false,
                    state: states,
                    running,
                    frames,
                });
            }
        }

        let resident_memory_bytes =
            spindump_field(&proc_fields, "Footprint").and_then(|val| parse_footprint_bytes(&val));
        let proc_crash_images = proc_img_entries
            .iter()
            .map(|entry| entry.image.clone())
            .collect();
        process_image_tables.push(proc_img_entries);
        processes.push(IpsProcess {
            pid: proc_pid,
            name: proc_name,
            resident_memory_bytes,
            times_throttled: None,
            threads,
            images: proc_crash_images,
        });
    }

    let command = spindump_field(&top_fields, "Command")
        .or_else(|| first_string(&[&header], &["name", "app_name", "procName", "processName"]));
    let target_pid = spindump_field(&top_fields, "PID")
        .and_then(|val| val.parse::<u64>().ok())
        .or_else(|| first_u64(&[&header], &["pid", "processId"]));

    if !heaviest_raw_frames.is_empty() {
        let target_idx = target_pid
            .and_then(|pid| processes.iter().position(|p| p.pid == Some(pid)))
            .or_else(|| {
                command.as_deref().and_then(|cmd| {
                    processes
                        .iter()
                        .position(|p| p.name.eq_ignore_ascii_case(cmd))
                })
            })
            .or_else(|| (!processes.is_empty()).then_some(0));

        if let Some(idx) = target_idx {
            let table = if !process_image_tables[idx].is_empty() {
                &process_image_tables[idx]
            } else {
                &section0_images
            };
            let (frames, states, running) = finalize_spindump_frames(heaviest_raw_frames, table);
            processes[idx].threads.insert(
                0,
                IpsThread {
                    id: None,
                    name: Some("heaviest stack".to_string()),
                    queue: None,
                    triggered: true,
                    state: states,
                    running,
                    frames,
                },
            );
        } else {
            let (frames, states, running) =
                finalize_spindump_frames(heaviest_raw_frames, &section0_images);
            processes.push(IpsProcess {
                pid: target_pid,
                name: command.clone().unwrap_or_else(|| "unknown".to_string()),
                resident_memory_bytes: None,
                times_throttled: None,
                threads: vec![IpsThread {
                    id: None,
                    name: Some("heaviest stack".to_string()),
                    queue: None,
                    triggered: true,
                    state: states,
                    running,
                    frames,
                }],
                images: section0_images.into_iter().map(|e| e.image).collect(),
            });
        }
    } else if processes.is_empty() && (command.is_some() || target_pid.is_some()) {
        processes.push(IpsProcess {
            pid: target_pid,
            name: command.clone().unwrap_or_else(|| "unknown".to_string()),
            resident_memory_bytes: None,
            times_throttled: None,
            threads: Vec::new(),
            images: section0_images.into_iter().map(|e| e.image).collect(),
        });
    }

    let bug_type = first_string(&[&header], &["bug_type"]);
    let incident_id = first_string(&[&header], &["incident_id", "incidentId"])
        .or_else(|| spindump_field(&top_fields, "Incident Identifier"));
    let timestamp = first_string(&[&header], &["timestamp", "date", "captureTime"])
        .or_else(|| spindump_field(&top_fields, "Date/Time"))
        .or_else(|| spindump_field(&top_fields, "End time"));
    let os_version = spindump_field(&top_fields, "OS Version")
        .or_else(|| first_string(&[&header], &["os_version", "osVersion"]));
    let product_type = spindump_field(&top_fields, "Hardware model")
        .or_else(|| spindump_field(&top_fields, "Hardware Model"))
        .or_else(|| first_string(&[&header], &["modelCode", "productType", "machine"]));
    let exception = spindump_field(&top_fields, "Event")
        .or_else(|| spindump_field(&top_fields, "Exception Type"));
    let termination = spindump_field(&top_fields, "Termination Reason").or_else(|| {
        spindump_field(&top_fields, "Action taken").filter(|val| !val.eq_ignore_ascii_case("none"))
    });

    let mut fields_json = serde_json::Map::new();
    for (k, v) in &top_fields {
        fields_json.insert(k.clone(), serde_json::Value::String(v.clone()));
    }

    Ok(ParsedIpsReport {
        path: path.to_string(),
        bug_type,
        kind: IpsReportKind::Spindump,
        incident_id,
        timestamp,
        os_version,
        product_type,
        exception,
        termination,
        triggered_thread: None,
        images: all_images,
        processes,
        panic: None,
        raw: serde_json::json!({
            "header": header,
            "fields": fields_json,
            "text": body_text,
        }),
    })
}

fn parse_spindump_fields(lines: &[&str]) -> Vec<(String, String)> {
    let mut fields: Vec<(String, String)> = Vec::new();
    for &line in lines {
        let Some(first) = line.chars().next() else {
            continue;
        };
        if first.is_whitespace() || first == ':' {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || fields.iter().any(|(k, _)| k == key) {
            continue;
        }
        fields.push((key.to_string(), value.trim().to_string()));
    }
    fields
}

fn spindump_field(fields: &[(String, String)], key: &str) -> Option<String> {
    fields
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| nonempty(v))
}

fn parse_spindump_process_header(line: &str) -> Option<(String, Option<u64>)> {
    let rest = line
        .strip_prefix("Powerstats for:")
        .or_else(|| line.strip_prefix("Process:"))?;
    let mut rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    if let Some(prefix) = strip_trailing_unique_pid(rest) {
        rest = prefix.trim_end();
    }
    let (name, pid) = if let Some(stripped) = rest.strip_suffix(']') {
        if let Some((before, pid_str)) = stripped.rsplit_once(" [") {
            if let Ok(pid) = pid_str.parse::<u64>() {
                (before.trim(), Some(pid))
            } else {
                (rest, None)
            }
        } else {
            (rest, None)
        }
    } else {
        (rest, None)
    };
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), pid))
}

fn strip_trailing_unique_pid(s: &str) -> Option<&str> {
    let stripped = s.strip_suffix(']')?;
    let (before, tail) = stripped.rsplit_once(" [unique pid ")?;
    if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
        Some(before)
    } else {
        None
    }
}

fn parse_spindump_thread_header(line: &str) -> Option<SpindumpThreadHeader> {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 4 {
        return None;
    }
    let rest = line[leading_spaces..].strip_prefix("Thread ")?;
    let (ids_part, tail) = match rest.find(char::is_whitespace) {
        Some(pos) => (&rest[..pos], rest[pos..].trim()),
        None => (rest, ""),
    };
    if !(ids_part.starts_with("0x") || ids_part.starts_with("0X")) {
        return None;
    }
    let mut tids = Vec::new();
    for token in ids_part.split(',') {
        tids.push(parse_prefixed_hex_u64(token)?);
    }
    if tids.is_empty() {
        return None;
    }

    let mut name = None;
    let mut queue = None;
    let mut details = Vec::new();
    if !tail.is_empty() {
        for raw_segment in tail.split("    ") {
            let segment = raw_segment.trim();
            if segment.is_empty() {
                continue;
            }
            if let Some(inner) = segment
                .strip_prefix("Thread name \"")
                .and_then(|s| s.strip_suffix('"'))
            {
                name = nonempty(inner);
            } else if let Some(after_q) = segment.strip_prefix("DispatchQueue \"") {
                if let Some((qname, _)) = after_q.split_once('"') {
                    queue = nonempty(qname);
                } else {
                    details.push(segment.to_string());
                }
            } else {
                details.push(segment.to_string());
            }
        }
    }

    Some(SpindumpThreadHeader {
        tids,
        name,
        queue,
        details,
    })
}

fn parse_spindump_stack_line(line: &str) -> Option<ParsedSpindumpStackLine<'_>> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces == 0 {
        return None;
    }
    let rest = &line[spaces..];
    let (starred, rest) = if let Some(after_star) = rest.strip_prefix('*') {
        (true, after_star)
    } else {
        (false, rest)
    };
    let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 {
        return None;
    }
    let after_digits = &rest[digit_len..];
    let ws_len = after_digits
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    if ws_len == 0 {
        return None;
    }
    let text = after_digits[ws_len..].trim();
    if text.is_empty() {
        return None;
    }
    Some(ParsedSpindumpStackLine { starred, text })
}

fn parse_spindump_frames_slice(lines: &[&str]) -> Vec<RawSpindumpFrame> {
    let mut out = Vec::new();
    for &line in lines {
        if let Some(stack_line) = parse_spindump_stack_line(line) {
            out.push(parse_spindump_frame_text(
                stack_line.text,
                stack_line.starred,
            ));
        } else if let Some(numbered) = parse_numbered_backtrace_frame(line) {
            out.push(RawSpindumpFrame {
                frame: numbered,
                state: None,
            });
        }
    }
    out
}

fn parse_spindump_frame_text(text: &str, starred: bool) -> RawSpindumpFrame {
    if let Some((addr_bracket_start, address, state)) = extract_spindump_address_and_state(text) {
        let before = text[..addr_bracket_start].trim_end();
        let (sym_part, image_raw, image_offset) = split_spindump_symbol_and_image(before);
        let (symbol, symbol_location) = parse_spindump_symbol_part(sym_part);

        let mut image_uuid = None;
        let mut image_name = None;
        if let Some(raw_img) = image_raw {
            if let Some(uuid) = raw_img
                .strip_prefix('<')
                .and_then(|s| s.strip_suffix('>'))
                .filter(|s| is_uuid_like(s))
            {
                image_uuid = Some(uuid.to_string());
                image_name = Some(uuid.to_string());
            } else {
                image_name = nonempty(raw_img);
            }
        }
        let image_base = image_offset.and_then(|off| address.checked_sub(off));
        return RawSpindumpFrame {
            frame: IpsFrame {
                image_index: None,
                image_name,
                image_uuid,
                image_offset,
                image_base,
                symbol,
                symbol_location,
                address: Some(address),
                is_kernel: starred,
            },
            state,
        };
    }

    let is_kernel = starred || text.eq_ignore_ascii_case("<Kernel mode>");
    RawSpindumpFrame {
        frame: IpsFrame {
            image_index: None,
            image_name: None,
            image_uuid: None,
            image_offset: None,
            image_base: None,
            symbol: Some(text.to_string()),
            symbol_location: None,
            address: None,
            is_kernel,
        },
        state: None,
    }
}

fn extract_spindump_address_and_state(text: &str) -> Option<(usize, u64, Option<String>)> {
    let bytes = text.as_bytes();
    let mut pos = bytes.len();
    while pos >= 4 {
        pos -= 1;
        if bytes[pos] != b'[' {
            continue;
        }
        if bytes.get(pos + 1) != Some(&b'0') || !matches!(bytes.get(pos + 2), Some(b'x' | b'X')) {
            continue;
        }
        let rest = &text[pos + 1..];
        let Some(close_rel) = rest.find(']') else {
            continue;
        };
        let addr_str = &rest[..close_rel];
        let Some(address) = parse_prefixed_hex_u64(addr_str) else {
            continue;
        };
        let after = rest[close_rel + 1..].trim();
        let state = if after.is_empty() {
            None
        } else if let Some(inner) = after.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
            nonempty(inner.trim())
        } else {
            continue;
        };
        return Some((pos, address, state));
    }
    None
}

fn split_spindump_symbol_and_image(before: &str) -> (&str, Option<&str>, Option<u64>) {
    let Some(without_close) = before.strip_suffix(')') else {
        return (before.trim(), None, None);
    };
    let Some((left, inside)) = without_close.rsplit_once(" (") else {
        return (before.trim(), None, None);
    };
    if let Some((img, off_str)) = inside.rsplit_once(" + ") {
        if let Some(off) = parse_decimal_or_hex_u64(off_str.trim()) {
            return (left.trim(), Some(img.trim()), Some(off));
        }
    }
    (left.trim(), Some(inside.trim()), None)
}

fn parse_spindump_symbol_part(sym_part: &str) -> (Option<String>, Option<u64>) {
    let trimmed = sym_part.trim();
    if trimmed.is_empty() || trimmed == "???" {
        return (None, None);
    }
    if let Some((sym, off_str)) = trimmed.rsplit_once(" + ") {
        if let Some(off) = parse_decimal_or_hex_u64(off_str.trim()) {
            let sym = sym.trim();
            if sym == "???" || sym.is_empty() {
                return (None, None);
            }
            return (Some(sym.to_string()), Some(off));
        }
    }
    (Some(trimmed.to_string()), None)
}

fn parse_numbered_backtrace_frame(line: &str) -> Option<IpsFrame> {
    let trimmed = line.trim();
    let mut parts = trimmed.split_whitespace();
    let index_tok = parts.next()?;
    if !index_tok.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let image = parts.next()?;
    let addr_tok = parts.next()?;
    let address = parse_prefixed_hex_u64(addr_tok)?;
    let remainder: Vec<&str> = parts.collect();
    let (symbol, symbol_location, image_base, image_offset) =
        if remainder.len() >= 3 && remainder[remainder.len() - 2] == "+" {
            let off = parse_decimal_or_hex_u64(remainder[remainder.len() - 1]);
            let left = remainder[..remainder.len() - 2].join(" ");
            if let Some(base) = parse_prefixed_hex_u64(&left) {
                (None, None, Some(base), off)
            } else {
                (nonempty(&left), off, None, None)
            }
        } else {
            let sym = remainder.join(" ");
            (nonempty(&sym), None, None, None)
        };
    Some(IpsFrame {
        image_index: None,
        image_name: Some(image.to_string()),
        image_uuid: None,
        image_offset,
        image_base,
        symbol,
        symbol_location,
        address: Some(address),
        is_kernel: false,
    })
}

fn finalize_spindump_frames(
    raw_frames: Vec<RawSpindumpFrame>,
    proc_images: &[SpindumpImageEntry],
) -> (Vec<IpsFrame>, Vec<String>, bool) {
    let mut frames = Vec::with_capacity(raw_frames.len());
    let mut states = Vec::new();
    let mut running = false;

    for raw in raw_frames {
        let mut frame = raw.frame;
        if let Some(state) = raw.state {
            let lower = state.to_ascii_lowercase();
            if lower.contains("running") || lower.contains("on cpu") || lower.contains("on_cpu") {
                running = true;
            }
            if !states.contains(&state) {
                states.push(state);
            }
        }
        resolve_spindump_frame_image(&mut frame, proc_images);
        frames.push(frame);
    }

    (frames, states, running)
}

fn resolve_spindump_frame_image(frame: &mut IpsFrame, proc_images: &[SpindumpImageEntry]) {
    let matched = frame
        .address
        .and_then(|addr| find_spindump_image_by_address(proc_images, addr))
        .or_else(|| {
            frame.image_uuid.as_deref().and_then(|uuid| {
                proc_images.iter().find(|entry| {
                    entry
                        .image
                        .uuid
                        .as_deref()
                        .is_some_and(|u| u.eq_ignore_ascii_case(uuid))
                })
            })
        })
        .or_else(|| {
            frame.image_name.as_deref().and_then(|name| {
                proc_images
                    .iter()
                    .find(|entry| entry.image.name.as_deref().is_some_and(|n| n == name))
            })
        });

    if let Some(entry) = matched {
        frame.image_index = Some(entry.global_index);
        if frame.image_uuid.is_none() {
            frame.image_uuid = entry.image.uuid.clone();
        }
        if frame.image_base.is_none() {
            frame.image_base = Some(entry.start);
        }
        if frame.image_offset.is_none() {
            if let Some(addr) = frame.address {
                frame.image_offset = addr.checked_sub(entry.start);
            }
        }
        let name_is_uuid = frame.image_name.as_deref().is_some_and(is_uuid_like);
        if (frame.image_name.is_none() || name_is_uuid) && entry.image.name.is_some() {
            frame.image_name = entry.image.name.clone();
        }
    }
}

fn find_spindump_image_by_address(
    proc_images: &[SpindumpImageEntry],
    address: u64,
) -> Option<&SpindumpImageEntry> {
    let mut best: Option<&SpindumpImageEntry> = None;
    for entry in proc_images {
        let is_closer = match best {
            None => true,
            Some(prev) => entry.start > prev.start,
        };
        if entry.start <= address && is_closer {
            best = Some(entry);
        }
    }
    if let Some(entry) = best {
        if let Some(end) = entry.end {
            if address > end {
                return None;
            }
        }
    }
    best
}

fn parse_spindump_binary_image_line(line: &str) -> Option<(u64, Option<u64>, CrashImage)> {
    let trimmed = line.trim();
    let (start_part, rest) = trimmed.split_once(" - ")?;
    let start = parse_prefixed_hex_u64(start_part.trim())?;
    let rest = rest.trim_start();
    let (end_part, after_end) = rest.split_once(char::is_whitespace)?;
    let end = if end_part == "???" {
        None
    } else {
        Some(parse_prefixed_hex_u64(end_part)?)
    };
    let after_end = after_end.trim_start();
    let (lt, gt) = find_uuid_angle_brackets(after_end)?;
    let label = after_end[..lt].trim();
    let uuid = after_end[lt + 1..gt].trim().to_string();
    let path = nonempty(after_end[gt + 1..].trim());
    let name = path
        .as_deref()
        .map(|p| path_basename(p).to_string())
        .filter(|n| !n.is_empty())
        .or_else(|| nonempty(label.trim_start_matches('+')))
        .or_else(|| Some(uuid.clone()));

    let mut obj = serde_json::Map::new();
    obj.insert("base".to_string(), serde_json::Value::from(start));
    if let Some(e) = end {
        obj.insert("end".to_string(), serde_json::Value::from(e));
    }
    obj.insert("uuid".to_string(), serde_json::Value::String(uuid.clone()));
    if let Some(p) = &path {
        obj.insert("path".to_string(), serde_json::Value::String(p.clone()));
    }
    if !label.is_empty() {
        obj.insert(
            "identifier".to_string(),
            serde_json::Value::String(label.to_string()),
        );
    }

    Some((
        start,
        end,
        CrashImage {
            name,
            path,
            uuid: Some(uuid),
            raw: serde_json::Value::Object(obj),
        },
    ))
}

fn find_uuid_angle_brackets(s: &str) -> Option<(usize, usize)> {
    let mut search_from = 0usize;
    while let Some(rel_lt) = s[search_from..].find('<') {
        let lt = search_from + rel_lt;
        if let Some(rel_gt) = s[lt + 1..].find('>') {
            let gt = lt + 1 + rel_gt;
            if is_uuid_like(s[lt + 1..gt].trim()) {
                return Some((lt, gt));
            }
            search_from = gt + 1;
        } else {
            break;
        }
    }
    None
}

fn is_uuid_like(s: &str) -> bool {
    match s.len() {
        32 => s.bytes().all(|b| b.is_ascii_hexdigit()),
        36 => s.bytes().enumerate().all(|(idx, b)| {
            if matches!(idx, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        }),
        _ => false,
    }
}

fn parse_prefixed_hex_u64(raw: &str) -> Option<u64> {
    let hex = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X"))?;
    if hex.is_empty() {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

fn parse_decimal_or_hex_u64(raw: &str) -> Option<u64> {
    if let Some(hex) = parse_prefixed_hex_u64(raw) {
        return Some(hex);
    }
    raw.parse::<u64>().ok()
}

fn parse_footprint_bytes(raw: &str) -> Option<u64> {
    let target = raw
        .rsplit_once("->")
        .map(|(_, right)| right)
        .unwrap_or(raw)
        .trim();
    let target = target.split('(').next().unwrap_or(target).trim();
    let mut parts = target.split_whitespace();
    let num: f64 = parts.next()?.parse().ok()?;
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    let mult: f64 = match parts.next().unwrap_or("B").to_ascii_uppercase().as_str() {
        "B" | "BYTES" => 1.0,
        "KB" | "K" | "KIB" => 1024.0,
        "MB" | "M" | "MIB" => 1024.0 * 1024.0,
        "GB" | "G" | "GIB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((num * mult).round() as u64)
}

fn parse_ips_images(body: &serde_json::Value) -> Vec<CrashImage> {
    if let Some(arr) = body
        .get("binaryImages")
        .and_then(serde_json::Value::as_array)
    {
        return arr
            .iter()
            .map(|entry| {
                if let Some(tuple) = entry.as_array() {
                    let uuid = tuple.first().and_then(value_to_string);
                    let base = tuple.get(1).and_then(value_to_u64);
                    let path = tuple.get(3).and_then(value_to_string);
                    let source = tuple.get(2).and_then(value_to_string);
                    let name = path
                        .as_deref()
                        .map(|p| path_basename(p).to_string())
                        .or_else(|| source.filter(|s| s.len() > 1))
                        .or_else(|| uuid.clone());
                    let mut obj = serde_json::Map::new();
                    if let Some(b) = base {
                        obj.insert("base".to_string(), serde_json::Value::from(b));
                    }
                    if let Some(u) = &uuid {
                        obj.insert("uuid".to_string(), serde_json::Value::String(u.clone()));
                    }
                    if let Some(p) = &path {
                        obj.insert("path".to_string(), serde_json::Value::String(p.clone()));
                    }
                    CrashImage {
                        name,
                        path,
                        uuid,
                        raw: serde_json::Value::Object(obj),
                    }
                } else {
                    CrashImage {
                        name: entry.get("name").and_then(value_to_string),
                        path: entry.get("path").and_then(value_to_string),
                        uuid: entry.get("uuid").and_then(value_to_string),
                        raw: entry.clone(),
                    }
                }
            })
            .collect();
    }
    parse_images(body)
}

fn parse_ips_image_sources(body: &serde_json::Value) -> Vec<Option<String>> {
    let Some(arr) = body
        .get("binaryImages")
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    arr.iter()
        .map(|entry| {
            if let Some(tuple) = entry.as_array() {
                tuple.get(2).and_then(value_to_string)
            } else {
                entry.get("source").and_then(value_to_string)
            }
        })
        .collect()
}

fn parse_ips_processes(
    body: &serde_json::Value,
    images: &[CrashImage],
    image_sources: &[Option<String>],
    triggered_thread: Option<u64>,
) -> Vec<IpsProcess> {
    let mut out = Vec::new();
    if let Some(by_pid) = body
        .get("processByPid")
        .and_then(serde_json::Value::as_object)
    {
        for (pid_key, proc_val) in by_pid {
            let pid = proc_val
                .get("pid")
                .and_then(value_to_u64)
                .or_else(|| pid_key.parse::<u64>().ok());
            let name = proc_val
                .get("procname")
                .or_else(|| proc_val.get("name"))
                .or_else(|| proc_val.get("processName"))
                .and_then(value_to_string)
                .unwrap_or_else(|| format!("pid {}", pid.unwrap_or(0)));
            let threads =
                parse_ips_process_threads(proc_val, images, image_sources, triggered_thread);
            let proc_images =
                if proc_val.get("usedImages").is_some() || proc_val.get("binaryImages").is_some() {
                    parse_ips_images(proc_val)
                } else {
                    Vec::new()
                };
            out.push(IpsProcess {
                pid,
                name,
                resident_memory_bytes: proc_val.get("residentMemoryBytes").and_then(value_to_u64),
                times_throttled: proc_val.get("timesThrottled").and_then(value_to_u64),
                threads,
                images: proc_images,
            });
        }
        out.sort_by_key(|p| p.pid.unwrap_or(u64::MAX));
        return out;
    }

    if let Some(arr) = body.get("processes").and_then(serde_json::Value::as_array) {
        for proc_val in arr {
            let pid = proc_val.get("pid").and_then(value_to_u64);
            let name = proc_val
                .get("procname")
                .or_else(|| proc_val.get("name"))
                .and_then(value_to_string)
                .unwrap_or_else(|| format!("pid {}", pid.unwrap_or(0)));
            let threads =
                parse_ips_process_threads(proc_val, images, image_sources, triggered_thread);
            out.push(IpsProcess {
                pid,
                name,
                resident_memory_bytes: proc_val.get("residentMemoryBytes").and_then(value_to_u64),
                times_throttled: proc_val.get("timesThrottled").and_then(value_to_u64),
                threads,
                images: Vec::new(),
            });
        }
    }
    out
}

fn parse_ips_process_threads(
    proc_val: &serde_json::Value,
    images: &[CrashImage],
    image_sources: &[Option<String>],
    triggered_thread: Option<u64>,
) -> Vec<IpsThread> {
    if let Some(by_tid) = proc_val
        .get("threadById")
        .and_then(serde_json::Value::as_object)
    {
        let mut threads: Vec<IpsThread> = by_tid
            .iter()
            .map(|(tid_key, t_val)| {
                let id = t_val
                    .get("id")
                    .and_then(value_to_u64)
                    .or_else(|| tid_key.parse::<u64>().ok());
                parse_single_ips_thread(t_val, id, None, images, image_sources, triggered_thread)
            })
            .collect();
        threads.sort_by_key(|t| t.id.unwrap_or(u64::MAX));
        return threads;
    }
    parse_ips_threads_array(proc_val, images, image_sources, triggered_thread)
}

fn parse_ips_threads_array(
    container: &serde_json::Value,
    images: &[CrashImage],
    image_sources: &[Option<String>],
    triggered_thread: Option<u64>,
) -> Vec<IpsThread> {
    container
        .get("threads")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(idx, t_val)| {
            let id = t_val.get("id").and_then(value_to_u64);
            parse_single_ips_thread(
                t_val,
                id,
                Some(idx as u64),
                images,
                image_sources,
                triggered_thread,
            )
        })
        .collect()
}

fn parse_single_ips_thread(
    t_val: &serde_json::Value,
    id: Option<u64>,
    index: Option<u64>,
    images: &[CrashImage],
    image_sources: &[Option<String>],
    triggered_thread: Option<u64>,
) -> IpsThread {
    let state = match t_val.get("state") {
        Some(serde_json::Value::Array(items)) => items.iter().filter_map(value_to_string).collect(),
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    };
    let explicit_triggered = t_val
        .get("triggered")
        .or_else(|| t_val.get("crashed"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let triggered = explicit_triggered
        || (triggered_thread.is_some() && (triggered_thread == id || triggered_thread == index));
    let running = t_val
        .get("onCPU")
        .or_else(|| t_val.get("running"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        || state.iter().any(|s| {
            let upper = s.to_ascii_uppercase();
            upper == "TH_RUN" || upper == "RUNNING" || upper == "ON_CPU" || upper == "ONCPU"
        });
    let frames = t_val
        .get("frames")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(|f_val| parse_ips_frame(f_val, images, image_sources))
        .collect();

    IpsThread {
        id,
        name: t_val.get("name").and_then(value_to_string),
        queue: t_val
            .get("queue")
            .or_else(|| t_val.get("dispatchQueue"))
            .and_then(value_to_string),
        triggered,
        state,
        running,
        frames,
    }
}

fn parse_ips_frame(
    f_val: &serde_json::Value,
    images: &[CrashImage],
    image_sources: &[Option<String>],
) -> IpsFrame {
    if let Some(tuple) = f_val.as_array() {
        let image_index = tuple
            .first()
            .and_then(value_to_u64)
            .and_then(|v| usize::try_from(v).ok());
        let image_offset = tuple.get(1).and_then(value_to_u64);
        let image = image_index.and_then(|idx| images.get(idx));
        let image_base = image.and_then(|img| img.raw.get("base").and_then(value_to_u64));
        let source = image_index
            .and_then(|idx| image_sources.get(idx))
            .and_then(Option::as_deref);
        let is_kernel = matches!(source, Some("K" | "kernel" | "Kernel" | "P" | "T"));
        let address = match (image_base, image_offset) {
            (Some(base), Some(off)) => base.checked_add(off),
            _ => None,
        };
        return IpsFrame {
            image_index,
            image_name: image.and_then(|img| img.name.clone().or_else(|| img.path.clone())),
            image_uuid: image.and_then(|img| img.uuid.clone()),
            image_offset,
            image_base,
            symbol: None,
            symbol_location: None,
            address,
            is_kernel,
        };
    }

    let image_index = f_val
        .get("imageIndex")
        .and_then(value_to_u64)
        .and_then(|v| usize::try_from(v).ok());
    let image = image_index.and_then(|idx| images.get(idx));
    let image_offset = f_val.get("imageOffset").and_then(value_to_u64);
    let image_base = image.and_then(|img| img.raw.get("base").and_then(value_to_u64));
    let address =
        f_val
            .get("address")
            .and_then(value_to_u64)
            .or_else(|| match (image_base, image_offset) {
                (Some(base), Some(off)) => base.checked_add(off),
                _ => None,
            });
    let source = image_index
        .and_then(|idx| image_sources.get(idx))
        .and_then(Option::as_deref);
    let is_kernel = f_val
        .get("kernel")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        || matches!(source, Some("K" | "kernel" | "Kernel" | "P" | "T"));

    IpsFrame {
        image_index,
        image_name: image
            .and_then(|img| img.name.clone().or_else(|| img.path.clone()))
            .or_else(|| f_val.get("image").and_then(value_to_string)),
        image_uuid: image.and_then(|img| img.uuid.clone()),
        image_offset,
        image_base,
        symbol: f_val.get("symbol").and_then(value_to_string),
        symbol_location: f_val.get("symbolLocation").and_then(value_to_u64),
        address,
        is_kernel,
    }
}

fn parse_kernel_panic_details(text: &str) -> KernelPanicDetails {
    let mut details = KernelPanicDetails {
        panic_string: None,
        panic_caller: None,
        debugger_message: None,
        os_version: None,
        kernel_version: None,
        kernel_uuid: None,
        panicked_task_pid: None,
        panicked_task_name: None,
        panicked_thread_id: None,
        kexts_in_backtrace: Vec::new(),
    };

    let mut in_kexts = false;
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if idx == 0 && !trimmed.is_empty() {
            if let Some(after_caller) = trimmed.strip_prefix("panic(") {
                if let Some((meta, msg)) = after_caller.split_once("): ") {
                    details.panic_string = nonempty(msg.trim());
                    if let Some((_, caller_hex)) = meta.split_once("caller ") {
                        details.panic_caller = parse_hex_u64(caller_hex.trim());
                    }
                } else {
                    details.panic_string = Some(trimmed.to_string());
                }
            } else {
                details.panic_string = Some(trimmed.to_string());
            }
        }
        if trimmed == "Kernel Extensions in backtrace:" {
            in_kexts = true;
            continue;
        }
        if in_kexts {
            if trimmed.is_empty() {
                in_kexts = false;
                continue;
            }
            if !trimmed.starts_with("dependency:") {
                details.kexts_in_backtrace.push(trimmed.to_string());
            }
            continue;
        }
        if let Some(val) = trimmed.strip_prefix("Debugger message:") {
            details.debugger_message = nonempty(val.trim());
        } else if let Some(val) = trimmed.strip_prefix("OS version:") {
            details.os_version = nonempty(val.trim());
        } else if let Some(val) = trimmed.strip_prefix("Kernel version:") {
            details.kernel_version = nonempty(val.trim());
        } else if let Some(val) = trimmed
            .strip_prefix("Fileset Kernelcache UUID:")
            .or_else(|| trimmed.strip_prefix("Kernel UUID:"))
        {
            if details.kernel_uuid.is_none() {
                details.kernel_uuid = nonempty(val.trim());
            }
        } else if let Some(rest) = trimmed.strip_prefix("Panicked task ") {
            if let Some((_, pid_part)) = rest.split_once(": pid ") {
                if let Some((pid_str, name)) = pid_part.split_once(':') {
                    details.panicked_task_pid = pid_str.trim().parse::<u64>().ok();
                    details.panicked_task_name = nonempty(name.trim());
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("Panicked thread:") {
            if let Some((_, tid_str)) = rest.split_once("tid:") {
                details.panicked_thread_id = tid_str.trim().parse::<u64>().ok();
            }
        }
    }

    details
}

fn parse_hex_u64(raw: &str) -> Option<u64> {
    let trimmed = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .unwrap_or(raw);
    u64::from_str_radix(trimmed, 16).ok()
}

fn parse_ips(path: &str, data: &[u8]) -> Result<ParsedCrashReport, CrashReportError> {
    let text = std::str::from_utf8(data)
        .map_err(|error| report_parse_error("decode crash report UTF-8", error))?;
    let (header_text, body_text) = text
        .split_once('\n')
        .ok_or_else(|| CrashReportError::Protocol(".ips report is missing its JSON body".into()))?;
    let header: serde_json::Value = serde_json::from_str(header_text.trim())
        .map_err(|error| report_parse_error("decode crash report header JSON", error))?;
    // Low-battery reports can wrap a second, short JSON header and a text
    // report in the outer .ips header. The two incident IDs may differ.
    if header.get("bug_type").and_then(|value| value.as_str()) == Some("120") {
        if let Some((inner_text, report_text)) = body_text.split_once('\n') {
            if let Ok(inner) = serde_json::from_str::<serde_json::Value>(inner_text.trim()) {
                let is_observed_header = inner.as_object().is_some_and(|object| {
                    object.len() == 2
                        && inner.get("bug_type") == header.get("bug_type")
                        && inner.get("os_version").is_some()
                        && inner.get("os_version") == header.get("os_version")
                });
                if is_observed_header
                    && report_text.trim_start().starts_with("Incident Identifier:")
                {
                    let mut parsed = parse_legacy_crash(path, report_text.as_bytes())?;
                    parsed.format = "ips-legacy".into();
                    for line in report_text.lines() {
                        if let Some(value) = line.strip_prefix("Incident Identifier:") {
                            parsed.incident_id = nonempty(value.trim());
                        } else if let Some(value) = line.strip_prefix("Date:") {
                            parsed.timestamp = nonempty(value.trim());
                        }
                    }
                    parsed.raw = serde_json::json!({"header": header, "inner_header": inner, "text": report_text});
                    return Ok(parsed);
                }
            }
        }
    }
    // Older devices and resource-exception spindumps emit .ips reports with a
    // JSON header and a plain-text body. Recognize the observed text headers
    // before JSON decoding.
    let legacy = body_text.trim_start();
    if header.is_object()
        && (legacy.starts_with("Incident Identifier:")
            || legacy.starts_with("Date/Time:")
            || is_text_spindump_body(
                header.get("bug_type").and_then(serde_json::Value::as_str),
                body_text,
            ))
    {
        let mut parsed = parse_legacy_crash(path, body_text.as_bytes())?;
        parsed.format = "ips-legacy".into();
        if parsed.incident_id.is_none() {
            parsed.incident_id = first_string(&[&header], &["incident_id", "incidentId"]);
        }
        if parsed.timestamp.is_none() {
            parsed.timestamp = first_string(&[&header], &["timestamp", "date", "captureTime"]);
        }
        if parsed.process.is_none() {
            parsed.process =
                first_string(&[&header], &["name", "app_name", "processName", "procName"]);
        }
        if parsed.bundle_id.is_none() {
            parsed.bundle_id = first_string(&[&header], &["bundleID", "bundle_id", "identifier"]);
        }
        if parsed.pid.is_none() {
            parsed.pid = first_u64(&[&header], &["pid", "processId"]);
        }
        parsed.raw = serde_json::json!({"header": header, "text": body_text});
        return Ok(parsed);
    }
    let body: serde_json::Value = serde_json::from_str(body_text.trim())
        .map_err(|error| report_parse_error("decode crash report body JSON", error))?;
    if !header.is_object() || !body.is_object() {
        return Err(CrashReportError::Protocol(
            ".ips header and body must be JSON objects".into(),
        ));
    }
    let sources = [&body, &header];
    let mut parsed = ParsedCrashReport {
        path: path.to_string(),
        format: "ips".into(),
        incident_id: first_string(&sources, &["incident_id", "incidentId"]),
        timestamp: first_string(&sources, &["timestamp", "date"]),
        process: first_string(&sources, &["name", "processName", "procName"]),
        bundle_id: first_string(&sources, &["bundleID", "bundle_id", "identifier"]),
        process_path: first_string(&sources, &["path", "procPath", "executablePath"]),
        pid: first_u64(&sources, &["pid", "processId"]),
        exception: nested_string(&sources, &["exception"], &["type", "exceptionType"])
            .or_else(|| first_string(&sources, &["exceptionType"])),
        termination: nested_string(&sources, &["termination"], &["reason", "by"])
            .or_else(|| first_string(&sources, &["terminationReason"])),
        triggered_thread: first_u64(&sources, &["triggeredThread", "triggered_thread"]),
        threads: parse_threads(&body),
        images: parse_images(&body),
        raw: serde_json::json!({"header": header, "body": body}),
    };
    if parsed.triggered_thread.is_none() {
        parsed.triggered_thread = parsed
            .threads
            .iter()
            .find(|thread| thread.crashed)
            .and_then(|thread| thread.id);
    }
    Ok(parsed)
}

fn parse_legacy_crash(path: &str, data: &[u8]) -> Result<ParsedCrashReport, CrashReportError> {
    let text = std::str::from_utf8(data)
        .map_err(|error| report_parse_error("decode legacy crash report UTF-8", error))?;
    let mut report = ParsedCrashReport {
        path: path.to_string(),
        format: "crash".into(),
        incident_id: None,
        timestamp: None,
        process: None,
        bundle_id: None,
        process_path: None,
        pid: None,
        exception: None,
        termination: None,
        triggered_thread: None,
        threads: Vec::new(),
        images: Vec::new(),
        raw: serde_json::json!({"text": text}),
    };
    let mut current_thread: Option<CrashThread> = None;
    for (line_number, line) in text.lines().enumerate() {
        if line_number >= MAX_CRASH_REPORT_LINES {
            return Err(CrashReportError::Protocol(
                "legacy crash report has too many lines".into(),
            ));
        }
        if line.len() > MAX_CRASH_REPORT_LINE_BYTES {
            return Err(CrashReportError::Protocol(
                "legacy crash report line is too long".into(),
            ));
        }
        let (key, value) = line
            .split_once(':')
            .map(|(k, v)| (k.trim(), v.trim()))
            .unwrap_or(("", ""));
        match key {
            "Incident Identifier" if report.incident_id.is_none() => {
                report.incident_id = nonempty(value);
            }
            "Process" if report.process.is_none() => report.process = nonempty(value),
            "Command" if report.process.is_none() => report.process = nonempty(value),
            "PID" if report.pid.is_none() => report.pid = value.parse().ok(),
            "Identifier" if report.bundle_id.is_none() => report.bundle_id = nonempty(value),
            "Path" if report.process_path.is_none() => report.process_path = nonempty(value),
            "Date/Time" if report.timestamp.is_none() => report.timestamp = nonempty(value),
            "Exception Type" if report.exception.is_none() => report.exception = nonempty(value),
            "Event" if report.exception.is_none() => report.exception = nonempty(value),
            "Termination Reason" if report.termination.is_none() => {
                report.termination = nonempty(value);
            }
            "Triggered by Thread" if report.triggered_thread.is_none() => {
                report.triggered_thread = value.parse().ok();
            }
            _ => {}
        }
        if let Some(rest) = line.strip_prefix("Thread ") {
            if let Some(thread) = current_thread.take() {
                report.threads.push(thread);
            }
            let id = rest
                .split_whitespace()
                .next()
                .and_then(|value| value.parse().ok());
            let crashed = rest.contains("Crashed");
            current_thread = Some(CrashThread {
                id,
                name: None,
                crashed,
                frames: Vec::new(),
                raw: serde_json::json!({"header": line}),
            });
        } else if let Some(thread) = current_thread.as_mut() {
            if line
                .trim_start()
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
            {
                thread.frames.push(CrashFrame {
                    image: None,
                    symbol: Some(line.trim().to_string()),
                    raw: serde_json::json!({"text": line}),
                });
            }
        }
    }
    if let Some(thread) = current_thread {
        report.threads.push(thread);
    }
    Ok(report)
}

fn nonempty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_string())
}

fn is_parseable_report_path(path: &str) -> bool {
    matches!(
        path.rsplit('.')
            .next()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("ips") | Some("panic") | Some("crash")
    )
}

fn first_string(values: &[&serde_json::Value], keys: &[&str]) -> Option<String> {
    values.iter().find_map(|value| {
        keys.iter()
            .find_map(|key| value.get(*key).and_then(value_to_string))
    })
}

fn first_u64(values: &[&serde_json::Value], keys: &[&str]) -> Option<u64> {
    values.iter().find_map(|value| {
        keys.iter()
            .find_map(|key| value.get(*key).and_then(value_to_u64))
    })
}

fn nested_string(values: &[&serde_json::Value], objects: &[&str], keys: &[&str]) -> Option<String> {
    values.iter().find_map(|value| {
        objects.iter().find_map(|object| {
            value.get(*object).and_then(|nested| {
                keys.iter()
                    .find_map(|key| nested.get(*key).and_then(value_to_string))
            })
        })
    })
}

fn value_to_string(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(value) => Some(value.clone()),
        serde_json::Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn value_to_u64(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn parse_threads(body: &serde_json::Value) -> Vec<CrashThread> {
    body.get("threads")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(|thread| CrashThread {
            id: thread.get("id").and_then(value_to_u64),
            name: thread.get("name").and_then(value_to_string),
            crashed: thread
                .get("crashed")
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
            frames: thread
                .get("frames")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .map(|frame| CrashFrame {
                    image: frame
                        .get("imageIndex")
                        .and_then(value_to_string)
                        .or_else(|| frame.get("image").and_then(value_to_string)),
                    symbol: frame
                        .get("symbol")
                        .and_then(value_to_string)
                        .or_else(|| frame.get("symbolLocation").and_then(value_to_string)),
                    raw: frame.clone(),
                })
                .collect(),
            raw: thread.clone(),
        })
        .collect()
}

fn parse_images(body: &serde_json::Value) -> Vec<CrashImage> {
    body.get("usedImages")
        .or_else(|| body.get("images"))
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(|image| CrashImage {
            name: image.get("name").and_then(value_to_string),
            path: image.get("path").and_then(value_to_string),
            uuid: image.get("uuid").and_then(value_to_string),
            raw: image.clone(),
        })
        .collect()
}

/// Sort parsed reports by their event timestamp when it has a comparable
/// Apple ISO-like representation, then use path as a deterministic tie-break.
pub fn sort_parsed_reports(reports: &mut [ParsedCrashReport]) {
    reports.sort_by(|a, b| {
        match (
            a.timestamp.as_deref().and_then(timestamp_sort_key),
            b.timestamp.as_deref().and_then(timestamp_sort_key),
        ) {
            (Some(a), Some(b)) => b.cmp(&a),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b
                .timestamp
                .as_deref()
                .unwrap_or("")
                .cmp(a.timestamp.as_deref().unwrap_or("")),
        }
        .then_with(|| a.path.cmp(&b.path))
    });
}

fn timestamp_sort_key(value: &str) -> Option<i128> {
    let date = value.get(..10)?;
    let year = date.get(..4)?.parse::<i128>().ok()?;
    let month = date.get(5..7)?.parse::<i128>().ok()?;
    let day = date.get(8..10)?.parse::<i128>().ok()?;
    if date.as_bytes().get(4) != Some(&b'-')
        || date.as_bytes().get(7) != Some(&b'-')
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }
    let time = value.get(10..)?.trim_start_matches(['T', ' ']);
    let hour = time.get(..2)?.parse::<i128>().ok()?;
    let minute = time.get(3..5)?.parse::<i128>().ok()?;
    let second = time.get(6..8)?.parse::<i128>().ok()?;
    if time.as_bytes().get(2) != Some(&b':')
        || time.as_bytes().get(5) != Some(&b':')
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut offset = 0i128;
    let rest = &time[8..];
    if let Some(index) = rest.find(['+', '-']) {
        let sign = if rest.as_bytes()[index] == b'+' {
            1
        } else {
            -1
        };
        let zone = &rest[index + 1..];
        let zone = zone.trim_end_matches('Z');
        let zone_hour = zone.get(..2)?.parse::<i128>().ok()?;
        let zone_minute = if zone.as_bytes().get(2) == Some(&b':') {
            zone.get(3..5)?.parse::<i128>().ok()?
        } else {
            zone.get(2..4).unwrap_or("00").parse::<i128>().ok()?
        };
        if zone_hour > 23 || zone_minute > 59 {
            return None;
        }
        offset = sign * (zone_hour * 3_600 + zone_minute * 60);
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second - offset)
}

fn days_from_civil(year: i128, month: i128, day: i128) -> i128 {
    let adjusted_year = year - i128::from(month <= 2);
    let era = (if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    })
    .div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let month_prime = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

pub async fn prepare_reports<S>(stream: &mut S) -> Result<(), CrashReportError>
where
    S: AsyncRead + Unpin,
{
    let mut ping = [0u8; 4];
    stream.read_exact(&mut ping).await?;
    if &ping != b"ping" {
        return Err(CrashReportError::Protocol(format!(
            "crashreport mover did not return ping: {:02x?}",
            ping
        )));
    }
    Ok(())
}

/// Complete the RSD crashreport mover handshake (`ping\0`).
pub async fn prepare_reports_rsd<S>(stream: &mut S) -> Result<(), CrashReportError>
where
    S: AsyncRead + Unpin,
{
    let mut ping = [0u8; 5];
    stream.read_exact(&mut ping).await?;
    if &ping != b"ping\0" {
        return Err(CrashReportError::Protocol(format!(
            "RSD crashreport mover did not return ping\\0: {:02x?}",
            ping
        )));
    }
    Ok(())
}

pub fn matches_pattern(path: &str, pattern: &str) -> Result<bool, CrashReportError> {
    Ok(compile_pattern(pattern)?.matches(path_basename(path)))
}

pub fn sort_reports(entries: &mut [CrashReportEntry]) {
    entries.sort_by(|a, b| match (&a.modified, &b.modified) {
        (Some(a_modified), Some(b_modified)) => {
            b_modified.cmp(a_modified).then_with(|| a.path.cmp(&b.path))
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.path.cmp(&b.path),
    });
}

fn compile_pattern(pattern: &str) -> Result<Pattern, CrashReportError> {
    validate_pattern(pattern)?;
    Ok(Pattern(pattern.to_string()))
}

fn modified_time(info: &AfcFileInfo) -> Option<String> {
    info.raw
        .get("st_mtime")
        .or_else(|| info.raw.get("st_birthtime"))
        .map(|raw| format_human_readable_timestamp(raw))
}

fn format_human_readable_timestamp(raw: &str) -> String {
    match RawTimestamp::parse(raw) {
        Some(timestamp) => timestamp.format_utc(),
        None => raw.to_string(),
    }
}

fn is_dir(info: &AfcFileInfo) -> bool {
    matches!(info.file_type.as_deref(), Some("S_IFDIR"))
}

fn path_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn join_path(dir: &str, name: &str) -> String {
    if dir == "." {
        format!("./{name}")
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name)
    }
}

/// Turn a caller-supplied report path into one rooted at the crash-log jail.
///
/// The leading `/` was already stripped, but `..` was not, and the result is
/// sent verbatim over `crashreportcopymobile`, where the device-side AFC has
/// historically honoured it. Reject traversal rather than normalising it away,
/// matching how `backup2::sanitize_relative_path` treats device-supplied paths.
fn normalize_report_path(report: &str) -> Result<String, CrashReportError> {
    let trimmed = report.trim_start_matches('/');
    let relative = trimmed.strip_prefix("./").unwrap_or(trimmed);

    if relative.is_empty() {
        return Err(CrashReportError::Protocol("empty crash report path".into()));
    }
    if relative.split(['/', '\\']).any(|part| part == "..") {
        return Err(CrashReportError::Protocol(format!(
            "crash report path must stay inside the crash log directory: {report}"
        )));
    }

    Ok(format!("./{relative}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RawTimestamp {
    seconds: i128,
}

impl RawTimestamp {
    fn parse(raw: &str) -> Option<Self> {
        let value = raw.trim().parse::<i128>().ok()?;
        for divisor in [1_000_000_000_i128, 1_000_000, 1_000, 1] {
            let seconds = value.div_euclid(divisor);
            if plausible_year(seconds) {
                return Some(Self { seconds });
            }
        }

        Some(Self { seconds: value })
    }

    fn format_utc(self) -> String {
        let total_seconds = self.seconds;
        let days = total_seconds.div_euclid(86_400);
        let seconds_of_day = total_seconds.rem_euclid(86_400) as u32;
        let (year, month, day) = civil_from_days(days);
        let hour = seconds_of_day / 3_600;
        let minute = (seconds_of_day % 3_600) / 60;
        let second = seconds_of_day % 60;

        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
    }
}

fn plausible_year(seconds: i128) -> bool {
    let days = seconds.div_euclid(86_400);
    let (year, _, _) = civil_from_days(days);
    (1970..=2500).contains(&year)
}

fn civil_from_days(days: i128) -> (i128, i128, i128) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if month <= 2 { 1 } else { 0 };

    (year, month, day)
}

fn resolve_report_path_from_entries(
    report: &str,
    reports: &[CrashReportEntry],
) -> Result<String, CrashReportError> {
    let mut matches = reports
        .iter()
        .filter(|entry| path_basename(&entry.path) == report)
        .map(|entry| entry.path.clone())
        .collect::<Vec<_>>();

    match matches.len() {
        0 => Err(CrashReportError::Protocol(format!(
            "crash report '{report}' not found"
        ))),
        1 => Ok(matches.pop().unwrap()),
        _ => Err(CrashReportError::Protocol(format!(
            "crash report '{report}' is ambiguous"
        ))),
    }
}

struct Pattern(String);

impl Pattern {
    fn matches(&self, candidate: &str) -> bool {
        wildcard_match(self.0.as_bytes(), candidate.as_bytes())
    }
}

fn validate_pattern(pattern: &str) -> Result<(), CrashReportError> {
    for ch in ['[', ']', '{', '}'] {
        if pattern.contains(ch) {
            return Err(CrashReportError::InvalidPattern {
                pattern: pattern.to_string(),
                message: format!("unsupported pattern syntax '{ch}'"),
            });
        }
    }
    Ok(())
}

fn wildcard_match(pattern: &[u8], candidate: &[u8]) -> bool {
    let mut p = 0usize;
    let mut c = 0usize;
    let mut star = None;
    let mut star_match = 0usize;

    while c < candidate.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == candidate[c]) {
            p += 1;
            c += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            star_match = c;
        } else if let Some(star_pos) = star {
            p = star_pos + 1;
            star_match += 1;
            c = star_match;
        } else {
            return false;
        }
    }

    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }

    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use crate::proto::afc::{AfcHeader, AfcOpcode};
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
    use zerocopy::{FromBytes, IntoBytes};

    use super::*;

    #[test]
    fn native_diagnostic_crash_parser_scope_is_typed_bounded_and_does_not_format() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let source = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        let unissued = native_error(
            std::io::ErrorKind::InvalidData,
            "owned other parser",
            source,
        );
        assert_eq!(
            crate::classify_error(&unissued),
            crate::ErrorClass::Protocol
        );
        assert!(!is_report_parse_failure(&unissued));
        let source = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        assert!(is_report_parse_failure(&report_parse_error(
            "owned parser",
            source
        )));
        let shape = parse_report_bytes("owned.ips", b"{}\n[]").unwrap_err();
        assert!(matches!(shape, CrashReportError::Protocol(_)));
        assert!(is_report_parse_failure(&shape));
        assert!(!crate::test_native::has_source::<serde_json::Error>(&shape));
        assert!(!is_report_parse_failure(&CrashReportError::Timeout));
        #[derive(Debug)]
        struct Cycle(Arc<AtomicUsize>);
        impl std::fmt::Display for Cycle {
            fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                panic!("private source must never be formatted")
            }
        }
        impl std::error::Error for Cycle {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Some(self)
            }
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let cycle = CrashReportError::Io(std::io::Error::other(Cycle(Arc::clone(&reads))));
        assert!(!is_report_parse_failure(&cycle));
        assert!(reads.load(Ordering::SeqCst) > 0 && reads.load(Ordering::SeqCst) <= 32);
    }

    #[tokio::test]
    async fn native_diagnostic_crash_flush_deadlines_keep_elapsed() {
        for rsd in [false, true] {
            let (mut stream, _peer) = duplex(16);
            let duration = Duration::from_millis(5);
            let error = if rsd {
                flush_reports_rsd(&mut stream, duration).await
            } else {
                flush_reports(&mut stream, duration).await
            }
            .unwrap_err();
            assert_eq!(crate::classify_error(&error), crate::ErrorClass::Timeout);
            assert!(crate::test_native::has_source::<tokio::time::error::Elapsed>(&error));
        }
        if tokio::time::Instant::now()
            .checked_add(Duration::MAX)
            .is_none()
        {
            let (mut stream, _peer) = duplex(16);
            let error = flush_reports(&mut stream, Duration::MAX).await.unwrap_err();
            assert!(matches!(error, CrashReportError::Timeout));
            assert!(!crate::test_native::has_source::<tokio::time::error::Elapsed>(&error));
        }
    }

    #[test]
    fn native_diagnostic_crash_parsers_keep_utf8_and_json_sources() {
        for path in ["owned-private.ips", "owned-private.crash"] {
            let error = parse_report_bytes(path, &[0xff]).unwrap_err();
            assert_eq!(crate::classify_error(&error), crate::ErrorClass::Protocol);
            assert!(crate::test_native::has_source::<std::str::Utf8Error>(
                &error
            ));
            assert!(!format!("{error:?}").contains("owned-private"));
        }
        for data in [b"{\n{}".as_slice(), b"{}\n{".as_slice()] {
            let error = parse_report_bytes("owned-private.ips", data).unwrap_err();
            assert_eq!(crate::classify_error(&error), crate::ErrorClass::Protocol);
            assert!(crate::test_native::has_source::<serde_json::Error>(&error));
        }
        assert_eq!(
            parse_report_bytes("owned.ips", b"{}\n{\"name\":\"owned\"}")
                .unwrap()
                .process
                .as_deref(),
            Some("owned")
        );
    }

    #[derive(Clone, Copy)]
    enum NativeWatchPeer {
        StallInitial,
        StallPoll,
        StallFile,
        MalformedJson,
    }

    async fn native_watch_peer(
        mut peer: tokio::io::DuplexStream,
        plan: NativeWatchPeer,
    ) -> (usize, usize) {
        let mut directories = 0;
        let mut opens = 0;
        let mut sent_data = false;
        loop {
            let mut bytes = [0; AfcHeader::SIZE];
            if peer.read_exact(&mut bytes).await.is_err() {
                return (directories, opens);
            }
            let header = AfcHeader::ref_from_bytes(&bytes).unwrap();
            let packet = header.packet_num.get();
            let operation = header.operation.get();
            let body_len = header.entire_len.get() as usize - AfcHeader::SIZE;
            assert!(body_len <= 4096);
            let mut body = vec![0; body_len];
            peer.read_exact(&mut body).await.unwrap();
            let (opcode, header_payload, payload) = match operation {
                value if value == AfcOpcode::ReadDir as u64 => {
                    directories += 1;
                    if matches!(plan, NativeWatchPeer::StallInitial)
                        || (matches!(plan, NativeWatchPeer::StallPoll) && directories == 2)
                    {
                        continue;
                    }
                    let names = if directories == 1 {
                        Vec::new()
                    } else {
                        b"Owned.ips\0".to_vec()
                    };
                    (AfcOpcode::Data, Vec::new(), names)
                }
                value if value == AfcOpcode::GetFileInfo as u64 => (
                    AfcOpcode::Data,
                    Vec::new(),
                    b"st_ifmt\0S_IFREG\0st_size\x0032\0".to_vec(),
                ),
                value if value == AfcOpcode::FileRefOpen as u64 => {
                    opens += 1;
                    sent_data = false;
                    (
                        AfcOpcode::FileRefOpenResult,
                        1u64.to_le_bytes().to_vec(),
                        Vec::new(),
                    )
                }
                value if value == AfcOpcode::FileRefRead as u64 => {
                    if matches!(plan, NativeWatchPeer::StallFile) {
                        continue;
                    }
                    let payload = if sent_data {
                        Vec::new()
                    } else {
                        sent_data = true;
                        b"{}\n{".to_vec()
                    };
                    (AfcOpcode::Data, Vec::new(), payload)
                }
                value if value == AfcOpcode::FileRefClose as u64 => {
                    (AfcOpcode::Status, 0u64.to_le_bytes().to_vec(), Vec::new())
                }
                other => panic!("unexpected owned AFC request {other}"),
            };
            let response = AfcHeader::new(packet, opcode, header_payload.len(), payload.len());
            peer.write_all(response.as_bytes()).await.unwrap();
            peer.write_all(&header_payload).await.unwrap();
            peer.write_all(&payload).await.unwrap();
        }
    }

    #[tokio::test]
    async fn native_diagnostic_crash_watch_deadlines_keep_elapsed_at_all_three_stages() {
        use tokio_stream::StreamExt;
        for (plan, expected) in [
            (NativeWatchPeer::StallInitial, (1, 0)),
            (NativeWatchPeer::StallPoll, (2, 0)),
            (NativeWatchPeer::StallFile, (3, 1)),
        ] {
            let (stream, peer) = duplex(4096);
            let server = tokio::spawn(native_watch_peer(peer, plan));
            let mut client = CrashReportClient::new(stream);
            let options = CrashWatchOptions {
                timeout: Some(Duration::from_millis(100)),
                poll_interval: Duration::from_millis(1),
                max_reports: 1,
            };
            let mut reports = Box::pin(client.watch_reports(Some("*.ips"), options));
            let error = reports.next().await.unwrap().unwrap_err();
            assert_eq!(crate::classify_error(&error), crate::ErrorClass::Timeout);
            assert!(crate::test_native::has_source::<tokio::time::error::Elapsed>(&error));
            assert!(reports.next().await.is_none());
            drop(reports);
            drop(client);
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), server)
                    .await
                    .unwrap()
                    .unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn native_diagnostic_crash_watch_parser_retry_limit_keeps_original_json() {
        use tokio_stream::StreamExt;
        let (stream, peer) = duplex(4096);
        let server = tokio::spawn(native_watch_peer(peer, NativeWatchPeer::MalformedJson));
        let mut client = CrashReportClient::new(stream);
        let mut reports = Box::pin(client.watch_reports(
            Some("*.ips"),
            CrashWatchOptions {
                timeout: Some(Duration::from_secs(2)),
                poll_interval: Duration::from_millis(1),
                max_reports: 1,
            },
        ));
        let error = reports.next().await.unwrap().unwrap_err();
        assert_eq!(crate::classify_error(&error), crate::ErrorClass::Protocol);
        assert!(crate::test_native::has_source::<serde_json::Error>(&error));
        assert!(reports.next().await.is_none());
        drop(reports);
        drop(client);
        let (_, opens) = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(opens, MAX_WATCH_PARSE_RETRIES as usize + 1);
    }

    #[tokio::test]
    async fn prepare_reports_accepts_ping() {
        let (mut client, mut server) = duplex(16);
        tokio::spawn(async move {
            server.write_all(b"ping").await.unwrap();
        });

        prepare_reports(&mut client).await.unwrap();
    }

    #[tokio::test]
    async fn prepare_reports_accepts_fragmented_classic_ping() {
        let (mut client, mut server) = duplex(16);
        tokio::spawn(async move {
            server.write_all(b"pi").await.unwrap();
            tokio::task::yield_now().await;
            server.write_all(b"ng").await.unwrap();
        });

        prepare_reports(&mut client).await.unwrap();
    }

    #[tokio::test]
    async fn prepare_reports_rejects_non_ping() {
        let (mut client, mut server) = duplex(16);
        tokio::spawn(async move {
            server.write_all(b"pong").await.unwrap();
        });

        let err = prepare_reports(&mut client).await.unwrap_err();
        assert!(err.to_string().contains("ping"));
    }

    #[tokio::test]
    async fn prepare_reports_rsd_requires_ping_nul() {
        let (mut client, mut server) = duplex(16);
        tokio::spawn(async move {
            server.write_all(b"ping\0").await.unwrap();
        });

        prepare_reports_rsd(&mut client).await.unwrap();

        let (mut client, mut server) = duplex(16);
        tokio::spawn(async move {
            server.write_all(b"pong\0").await.unwrap();
        });
        let err = prepare_reports_rsd(&mut client).await.unwrap_err();
        assert!(err.to_string().contains("ping\\0"));
    }

    #[tokio::test]
    async fn prepare_reports_rsd_accepts_fragmented_ping_nul() {
        let (mut client, mut server) = duplex(16);
        tokio::spawn(async move {
            server.write_all(b"pin").await.unwrap();
            tokio::task::yield_now().await;
            server.write_all(b"g\0").await.unwrap();
        });

        prepare_reports_rsd(&mut client).await.unwrap();
    }

    #[tokio::test]
    async fn flush_reports_has_a_total_timeout() {
        let (mut client, _server) = duplex(8);
        let err = flush_reports(&mut client, Duration::from_millis(1))
            .await
            .unwrap_err();
        assert_eq!(crate::classify_error(&err), crate::ErrorClass::Timeout);
        assert!(crate::test_native::has_source::<tokio::time::error::Elapsed>(&err));
    }

    #[tokio::test]
    async fn flush_reports_rsd_has_a_total_timeout() {
        let (mut client, _server) = duplex(8);
        let err = flush_reports_rsd(&mut client, Duration::from_millis(1))
            .await
            .unwrap_err();
        assert_eq!(crate::classify_error(&err), crate::ErrorClass::Timeout);
        assert!(crate::test_native::has_source::<tokio::time::error::Elapsed>(&err));
    }

    #[tokio::test]
    async fn absolute_flush_deadline_is_not_restarted_after_service_connect() {
        let (mut client, _server) = duplex(8);
        let deadline = tokio::time::Instant::now();
        let err = flush_reports_at(&mut client, deadline).await.unwrap_err();
        assert_eq!(crate::classify_error(&err), crate::ErrorClass::Timeout);
        assert!(crate::test_native::has_source::<tokio::time::error::Elapsed>(&err));

        let (mut client, _server) = duplex(8);
        let deadline = tokio::time::Instant::now();
        let err = flush_reports_rsd_at(&mut client, deadline)
            .await
            .unwrap_err();
        assert_eq!(crate::classify_error(&err), crate::ErrorClass::Timeout);
        assert!(crate::test_native::has_source::<tokio::time::error::Elapsed>(&err));
    }

    #[test]
    fn matches_pattern_uses_basename() {
        assert!(matches_pattern("./foo/bar/Test.ips", "*.ips").unwrap());
        assert!(!matches_pattern("./foo/bar/Test.ips", "foo*").unwrap());
    }

    #[test]
    fn sort_reports_prefers_modified_descending() {
        let mut entries = vec![
            CrashReportEntry {
                path: "./B.ips".into(),
                size: Some(20),
                modified: Some("2026-04-01 10:00:00 UTC".into()),
            },
            CrashReportEntry {
                path: "./A.ips".into(),
                size: Some(10),
                modified: Some("2026-04-02 10:00:00 UTC".into()),
            },
            CrashReportEntry {
                path: "./C.ips".into(),
                size: Some(5),
                modified: None,
            },
        ];

        sort_reports(&mut entries);
        assert_eq!(entries[0].path, "./A.ips");
        assert_eq!(entries[1].path, "./B.ips");
        assert_eq!(entries[2].path, "./C.ips");
    }

    #[test]
    fn modified_time_formats_raw_afc_timestamp() {
        let info = AfcFileInfo {
            name: Some("Example.ips".into()),
            file_type: Some("S_IFREG".into()),
            size: Some(1),
            mode: None,
            link_target: None,
            raw: std::iter::once(("st_mtime".into(), "86400000000000".into())).collect(),
        };

        assert_eq!(modified_time(&info), Some("1970-01-02 00:00:00 UTC".into()));
    }

    #[test]
    fn parse_ips_v2_stackshot_bug_type_288_extracts_processes_threads_and_tuple_frames() {
        let header = r#"{"bug_type":"288","incident_id":"SS-1","timestamp":"2026-04-01 12:00:00 +0000","os_version":"iPhone OS 18.0 (22A3354)"}"#;
        let body = r#"{
            "binaryImages": [
                ["11111111-1111-1111-1111-111111111111", 4294967296, "P", "/Applications/Demo.app/Demo"],
                ["22222222-2222-2222-2222-222222222222", 6442450944, "S", "/usr/lib/libSystem.B.dylib"]
            ],
            "processByPid": {
                "42": {
                    "pid": 42,
                    "procname": "Demo",
                    "residentMemoryBytes": 8192,
                    "threadById": {
                        "100": {
                            "id": 100,
                            "name": "main",
                            "state": ["TH_RUN"],
                            "frames": [[0, 4096], [1, 8192]]
                        },
                        "101": {
                            "id": 101,
                            "state": ["TH_WAIT"],
                            "frames": [[1, 1024]]
                        }
                    }
                }
            }
        }"#;
        let input = format!("{header}\n{body}");
        let parsed = parse_ips_report_bytes("stacks.ips", input.as_bytes()).unwrap();
        assert_eq!(parsed.bug_type.as_deref(), Some("288"));
        assert_eq!(parsed.kind, IpsReportKind::Stackshot);
        assert_eq!(parsed.processes.len(), 1);
        let proc_entry = &parsed.processes[0];
        assert_eq!(proc_entry.pid, Some(42));
        assert_eq!(proc_entry.name, "Demo");
        assert_eq!(proc_entry.threads.len(), 2);
        assert!(proc_entry.threads[0].running);
        assert!(!proc_entry.threads[1].running);
        assert_eq!(proc_entry.threads[0].frames.len(), 2);
        assert_eq!(
            proc_entry.threads[0].frames[0].image_name.as_deref(),
            Some("Demo")
        );
        assert_eq!(proc_entry.threads[0].frames[0].image_offset, Some(4096));
        assert_eq!(
            proc_entry.threads[0].frames[0].address,
            Some(4294967296 + 4096)
        );
    }

    #[test]
    fn parse_ips_v2_kernel_panic_bug_type_210_extracts_panic_and_process_stacks() {
        let header =
            r#"{"bug_type":"210","incident_id":"PANIC-1","timestamp":"2026-04-02 01:02:03 +0000"}"#;
        let body = serde_json::json!({
            "panicString": "panic(cpu 0 caller 0xfffffff007123456): watchdog timeout\nDebugger message: panic\nOS version: 22A3354\nKernel version: Darwin 24.0.0\nKernel UUID: AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE\nPanicked task 0xffffffe000111222: 120 pages, 4 threads: pid 99: SpringBoard\nPanicked thread: 0xffffffe000333444, backtrace: 0xffffffe000555666, tid: 777\n\nKernel Extensions in backtrace:\n  com.apple.driver.Example(1.0)[12345678-1234-1234-1234-1234567890AB]@0xfffffff001000000->0xfffffff001002000\n",
            "binaryImages": [["99999999-9999-9999-9999-999999999999", 18446744005109088256u64, "K", "kernel"]],
            "processByPid": {
                "0": {
                    "pid": 0,
                    "procname": "kernel_task",
                    "threadById": {
                        "777": {
                            "id": 777,
                            "state": ["TH_RUN"],
                            "frames": [[0, 4096]]
                        }
                    }
                }
            }
        });
        let input = format!("{header}\n{body}");
        let parsed = parse_ips_report_bytes("panic-full.panic", input.as_bytes()).unwrap();
        assert_eq!(parsed.kind, IpsReportKind::KernelPanic);
        let panic = parsed.panic.expect("panic details");
        assert_eq!(panic.panic_string.as_deref(), Some("watchdog timeout"));
        assert_eq!(panic.panic_caller, Some(0xffff_fff0_0712_3456));
        assert_eq!(panic.debugger_message.as_deref(), Some("panic"));
        assert_eq!(panic.panicked_task_pid, Some(99));
        assert_eq!(panic.panicked_task_name.as_deref(), Some("SpringBoard"));
        assert_eq!(panic.panicked_thread_id, Some(777));
        assert_eq!(panic.kexts_in_backtrace.len(), 1);
        assert_eq!(parsed.processes.len(), 1);
        assert!(parsed.processes[0].threads[0].frames[0].is_kernel);
    }

    #[test]
    fn parse_ips_v2_crash_bug_type_309_populates_single_process_view() {
        let header = r#"{"bug_type":"309","name":"DemoApp","incident_id":"C-309"}"#;
        let body = r#"{
            "pid": 123,
            "procName": "DemoApp",
            "faultingThread": 0,
            "exception": {"type": "EXC_CRASH"},
            "usedImages": [{"name": "DemoApp", "path": "/Apps/DemoApp", "uuid": "U-1", "base": 4096}],
            "threads": [
                {
                    "id": 50,
                    "triggered": true,
                    "frames": [{"imageIndex": 0, "imageOffset": 256, "symbol": "_main", "symbolLocation": 16}]
                }
            ]
        }"#;
        let input = format!("{header}\n{body}");
        let parsed = parse_ips_report_bytes("DemoApp.ips", input.as_bytes()).unwrap();
        assert_eq!(parsed.kind, IpsReportKind::Crash);
        assert_eq!(parsed.processes.len(), 1);
        assert_eq!(parsed.processes[0].name, "DemoApp");
        assert_eq!(parsed.processes[0].threads.len(), 1);
        assert!(parsed.processes[0].threads[0].triggered);
        assert_eq!(
            parsed.processes[0].threads[0].frames[0].symbol.as_deref(),
            Some("_main")
        );
    }

    #[test]
    fn parse_ips_v2_spindump_classifies_and_extracts_processes() {
        let header = r#"{"bug_type":"207","incident_id":"SPIN-1"}"#;
        let body = r#"{"processByPid":{"12":{"pid":12,"procname":"PerfProc","threadById":{"9":{"id":9,"onCPU":true,"frames":[]}}}}}"#;
        let input = format!("{header}\n{body}");
        let parsed = parse_ips_report_bytes("spin.ips", input.as_bytes()).unwrap();
        assert_eq!(parsed.kind, IpsReportKind::Spindump);
        assert_eq!(parsed.processes.len(), 1);
        assert!(parsed.processes[0].threads[0].running);
    }

    #[test]
    fn parse_ips_text_spindump_bug_type_145_diskwrites_resource() {
        let input = concat!(
            r#"{"app_name":"mobile_installation_proxy","timestamp":"2026-12-21 16:29:55.00 +0800","bug_type":"145","os_version":"iPhone OS 27.3 (24D123)","incident_id":"DW-145","name":"mobile_installation_proxy"}"#,
            "\n",
            "Date/Time:        2026-12-21 16:20:00.000 +0800\n",
            "End time:         2026-12-21 16:29:55.000 +0800\n",
            "OS Version:       iPhone OS 27.3 (Build 24D123)\n",
            "Architecture:     arm64e\n",
            "Incident Identifier: DW-145\n",
            "\n",
            "Data Source:      Microstackshots\n",
            "\n",
            "Command:          mobile_installation_proxy\n",
            "Path:             /usr/libexec/mobile_installation_proxy\n",
            "Identifier:       com.apple.mobile_installation_proxy\n",
            "PID:              1234\n",
            "\n",
            "Event:            disk writes\n",
            "Action taken:     none\n",
            "Writes:           2147.48 MB of file backed memory dirtied over 595 seconds\n",
            "Duration:         595.00s\n",
            "Steps:            42 (10.49 MB/step)\n",
            "\n",
            "Hardware model:   iPhone17,3\n",
            "\n",
            "Heaviest stack for the target process:\n",
            "  42  start + 2360 (dyld + 248000) [0x1a003c8c0]\n",
            "  42  ??? (mobile_installation_proxy + 16384) [0x104004000]\n",
            "  38  write + 8 (libsystem_kernel.dylib + 12344) [0x1d0003038]\n",
            "\n",
            "\n",
            "Powerstats for:   mobile_installation_proxy [1234]\n",
            "UUID:             11111111-2222-3333-4444-555555555555\n",
            "Path:             /usr/libexec/mobile_installation_proxy\n",
            "Footprint:        4096 KB -> 8192 KB (+4096 KB)\n",
            "Num samples:      42 (100%)\n",
            "  42  start + 2360 (dyld + 248000) [0x1a003c8c0]\n",
            "    42  ??? (mobile_installation_proxy + 16384) [0x104004000]\n",
            "      38  write + 8 (libsystem_kernel.dylib + 12344) [0x1d0003038]\n",
            "        35  <Kernel mode>\n",
            "      4  fsync + 8 (libsystem_kernel.dylib + 16400) [0x1d0004010] (running)\n",
            "\n",
            "  Binary Images:\n",
            "           0x104000000 -                ???  mobile_installation_proxy <11111111-2222-3333-4444-555555555555>  /usr/libexec/mobile_installation_proxy\n",
            "           0x1a0000000 -        0x1a0090fff  dyld <22222222-3333-4444-5555-666666666666>  /usr/lib/dyld\n",
            "           0x1d0000000 -        0x1d003ffff  libsystem_kernel.dylib <33333333-4444-5555-6666-777777777777>  /usr/lib/system/libsystem_kernel.dylib\n",
            "\n",
            "Powerstats for:   installd [567]\n",
            "Num samples:      5 (12%)\n",
            "  5  ??? (installd + 4096) [0x105001000] (suspended)\n",
            "\n",
            "  Binary Images:\n",
            "           0x105000000 -                ???  installd <44444444-5555-6666-7777-888888888888>  /usr/libexec/installd\n",
        );

        let parsed = parse_ips_report_bytes(
            "mobile_installation_proxy.diskwrites_resource-2026-12-21-162955.ips",
            input.as_bytes(),
        )
        .unwrap();
        assert_eq!(parsed.kind, IpsReportKind::Spindump);
        assert_eq!(parsed.bug_type.as_deref(), Some("145"));
        assert_eq!(parsed.incident_id.as_deref(), Some("DW-145"));
        assert_eq!(
            parsed.timestamp.as_deref(),
            Some("2026-12-21 16:29:55.00 +0800")
        );
        assert_eq!(
            parsed.os_version.as_deref(),
            Some("iPhone OS 27.3 (Build 24D123)")
        );
        assert_eq!(parsed.product_type.as_deref(), Some("iPhone17,3"));
        assert_eq!(parsed.exception.as_deref(), Some("disk writes"));
        assert_eq!(parsed.termination, None);
        assert_eq!(parsed.images.len(), 4);
        assert_eq!(parsed.processes.len(), 2);

        let target = &parsed.processes[0];
        assert_eq!(target.name, "mobile_installation_proxy");
        assert_eq!(target.pid, Some(1234));
        assert_eq!(target.resident_memory_bytes, Some(8192 * 1024));
        assert_eq!(target.images.len(), 3);
        assert_eq!(target.threads.len(), 2);

        let heaviest = &target.threads[0];
        assert!(heaviest.triggered);
        assert_eq!(heaviest.name.as_deref(), Some("heaviest stack"));
        assert_eq!(heaviest.frames.len(), 3);
        assert_eq!(heaviest.frames[0].symbol.as_deref(), Some("start"));
        assert_eq!(heaviest.frames[0].symbol_location, Some(2360));
        assert_eq!(heaviest.frames[0].image_name.as_deref(), Some("dyld"));
        assert_eq!(
            heaviest.frames[0].image_uuid.as_deref(),
            Some("22222222-3333-4444-5555-666666666666")
        );
        assert_eq!(heaviest.frames[1].symbol, None);
        assert_eq!(heaviest.frames[1].image_offset, Some(16384));
        assert_eq!(heaviest.frames[1].image_base, Some(0x1_0400_0000));
        assert_eq!(
            heaviest.frames[1].image_uuid.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );

        let tree = &target.threads[1];
        assert!(tree.running);
        assert_eq!(tree.frames.len(), 5);
        assert_eq!(tree.frames[3].symbol.as_deref(), Some("<Kernel mode>"));
        assert!(tree.frames[3].is_kernel);

        let other = &parsed.processes[1];
        assert_eq!(other.name, "installd");
        assert_eq!(other.pid, Some(567));
        assert!(!other.threads[0].running);

        // parse_report_bytes also preserves command, pid, and event on ips-legacy spindumps.
        let basic = parse_report_bytes(
            "mobile_installation_proxy.diskwrites_resource-2026-12-21-162955.ips",
            input.as_bytes(),
        )
        .unwrap();
        assert_eq!(basic.format, "ips-legacy");
        assert_eq!(basic.process.as_deref(), Some("mobile_installation_proxy"));
        assert_eq!(basic.pid, Some(1234));
        assert_eq!(basic.exception.as_deref(), Some("disk writes"));
    }

    #[test]
    fn parse_ips_text_spindump_bug_type_202_cpu_resource() {
        let input = concat!(
            r#"{"app_name":"sgs_newui_ios","timestamp":"2026-12-03 14:32:24.00 +0800","bundleID":"com.example.sgs","bug_type":"202","os_version":"iPhone OS 27.3 (24D123)","name":"sgs_newui_ios","incident_id":"CPU-202"}"#,
            "\n",
            "Date/Time:        2026-12-03 14:30:00.000 +0800\n",
            "End time:         2026-12-03 14:32:24.000 +0800\n",
            "OS Version:       iPhone OS 27.3 (Build 24D123)\n",
            "Command:          sgs_newui_ios\n",
            "Path:             /private/var/containers/Bundle/Application/UUID/sgs_newui_ios.app/sgs_newui_ios\n",
            "Identifier:       com.example.sgs\n",
            "PID:              5678\n",
            "\n",
            "Event:            cpu usage\n",
            "Action taken:     Process killed\n",
            "CPU:              90 seconds cpu time over 144 seconds (63% cpu average)\n",
            "Hardware model:   iPhone17,3\n",
            "\n",
            "Heaviest stack for the target process:\n",
            "  60  -[SGSRenderer drawFrame:] + 44 (sgs_newui_ios + 4096) [0x102001000]\n",
            "  60  foo(int, bar) + 12 (libobjc.A.dylib + 8192) [0x180002000]\n",
            "\n",
            "Powerstats for:   sgs_newui_ios [5678]\n",
            "Num samples:      95 (100%)\n",
            "  60  -[SGSRenderer drawFrame:] + 44 (sgs_newui_ios + 4096) [0x102001000]\n",
            "    60  foo(int, bar) + 12 (libobjc.A.dylib + 8192) [0x180002000] (running)\n",
            "  35  ??? (sgs_newui_ios + 8192) [0x102002000]\n",
            "    *35  ??? (<99999999-8888-7777-6666-555555555555> + 1024) [0xfffffff007000400] (suspended)\n",
            "\n",
            "  Binary Images:\n",
            "           0x102000000 -                ???  com.example.sgs 1.0 (100) <AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE>  /private/var/containers/Bundle/Application/UUID/sgs_newui_ios.app/sgs_newui_ios\n",
            "           0x180000000 -        0x18004ffff  libobjc.A.dylib <BBBBBBBB-CCCC-DDDD-EEEE-FFFFFFFFFFFF>  /usr/lib/libobjc.A.dylib\n",
        );

        let parsed = parse_ips_report_bytes(
            "sgs_newui_ios.cpu_resource-2026-12-03-143224.ips",
            input.as_bytes(),
        )
        .unwrap();
        assert_eq!(parsed.kind, IpsReportKind::Spindump);
        assert_eq!(parsed.bug_type.as_deref(), Some("202"));
        assert_eq!(parsed.incident_id.as_deref(), Some("CPU-202"));
        assert_eq!(parsed.exception.as_deref(), Some("cpu usage"));
        assert_eq!(parsed.termination.as_deref(), Some("Process killed"));
        assert_eq!(parsed.images.len(), 2);
        assert_eq!(parsed.images[0].name.as_deref(), Some("sgs_newui_ios"));
        assert_eq!(
            parsed.images[0].uuid.as_deref(),
            Some("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE")
        );

        let proc_entry = &parsed.processes[0];
        assert_eq!(proc_entry.name, "sgs_newui_ios");
        assert_eq!(proc_entry.pid, Some(5678));
        let tree = &proc_entry.threads[1];
        assert!(tree.running);
        assert_eq!(
            tree.frames[0].symbol.as_deref(),
            Some("-[SGSRenderer drawFrame:]")
        );
        assert_eq!(tree.frames[0].symbol_location, Some(44));
        assert_eq!(tree.frames[1].symbol.as_deref(), Some("foo(int, bar)"));
        assert_eq!(tree.frames[1].symbol_location, Some(12));
        assert_eq!(
            tree.frames[1].image_uuid.as_deref(),
            Some("BBBBBBBB-CCCC-DDDD-EEEE-FFFFFFFFFFFF")
        );
        assert!(tree.frames[3].is_kernel);
        assert_eq!(
            tree.frames[3].image_uuid.as_deref(),
            Some("99999999-8888-7777-6666-555555555555")
        );
        assert_eq!(tree.frames[3].image_offset, Some(1024));
    }

    #[test]
    fn parse_ips_text_spindump_threads_and_binary_trailer() {
        let input = concat!(
            r#"{"bug_type":"90","incident_id":"SPIN-90"}"#,
            "\n",
            "Date/Time:        2026-12-21 10:00:00 +0000\n",
            "OS Version:       iPhone OS 27.3 (Build 24D123)\n",
            "Duration:         10.00s\n",
            "Steps:            10\n",
            "Hardware model:   iPhone17,3\n",
            "\n",
            "Process:          SpringBoard [58] [unique pid 58]\n",
            "  Thread 0x1a2b    DispatchQueue \"com.apple.main-thread\"(1)    Thread name \"main\"    8 samples (1-8)\n",
            "    8  -[UIApplication _run] + 888 (UIKitCore + 3145728) [0x1a5300000] (blocked by turnstile waiting for launchd [1] thread 0x12)\n",
            "  Thread 0x1a2c    2 samples (1-2)\n",
            "    2  render_loop + 16 (SpringBoard + 64) [0x104000040] (running)\n",
            "\n",
            "  Binary Images:\n",
            "           0x104000000 -                ???  SpringBoard <11111111-1111-1111-1111-111111111111>  /System/Library/CoreServices/SpringBoard.app/SpringBoard\n",
            "           0x1a5000000 -        0x1a6000000  UIKitCore <22222222-2222-2222-2222-222222222222>  /System/Library/PrivateFrameworks/UIKitCore.framework/UIKitCore\n",
            "\n",
            "Spindump binary format\n",
            "not-parsed-after-trailer\n",
        );

        let parsed = parse_ips_report_bytes("spindump.ips", input.as_bytes()).unwrap();
        assert_eq!(parsed.kind, IpsReportKind::Spindump);
        assert_eq!(parsed.processes.len(), 1);
        let sb = &parsed.processes[0];
        assert_eq!(sb.name, "SpringBoard");
        assert_eq!(sb.pid, Some(58));
        assert_eq!(sb.threads.len(), 2);
        assert_eq!(sb.threads[0].id, Some(0x1a2b));
        assert_eq!(sb.threads[0].name.as_deref(), Some("main"));
        assert_eq!(
            sb.threads[0].queue.as_deref(),
            Some("com.apple.main-thread")
        );
        assert!(!sb.threads[0].running);
        assert_eq!(
            sb.threads[0].frames[0].symbol.as_deref(),
            Some("-[UIApplication _run]")
        );
        assert_eq!(sb.threads[0].frames[0].address, Some(0x1_a530_0000));
        assert_eq!(sb.threads[1].id, Some(0x1a2c));
        assert!(sb.threads[1].running);
    }

    #[test]
    fn parse_ips_report_bytes_still_rejects_malformed_json_bodies() {
        for data in [
            b"{}\n{".as_slice(),
            b"{}\nnot-json".as_slice(),
            b"{\n{}".as_slice(),
        ] {
            let err = parse_ips_report_bytes("bad.ips", data).unwrap_err();
            assert_eq!(crate::classify_error(&err), crate::ErrorClass::Protocol);
            assert!(crate::test_native::has_source::<serde_json::Error>(&err));
        }
        let shape = parse_ips_report_bytes("bad.ips", b"{}\n[]").unwrap_err();
        assert!(matches!(shape, CrashReportError::Protocol(_)));
    }

    #[test]
    fn parse_ips_extracts_header_body_and_unicode() {
        let data = "{\"bug_type\":\"999\",\"incident_id\":\"abc\",\"timestamp\":\"2026-01-02 03:04:05 +0000\",\"name\":\"Demo\",\"pid\":42}\n{\"exception\":{\"type\":\"EXC_BAD_ACCESS\"},\"termination\":{\"reason\":\"signal 11\"},\"threads\":[{\"id\":7,\"crashed\":true,\"frames\":[{\"symbol\":\"δemo\"}]}],\"usedImages\":[{\"name\":\"Demo\",\"uuid\":\"u\"}],\"newField\":\"保留\"}".as_bytes();
        let report = parse_report_bytes("Demo.ips", data).unwrap();
        assert_eq!(report.incident_id.as_deref(), Some("abc"));
        assert_eq!(report.process.as_deref(), Some("Demo"));
        assert_eq!(report.pid, Some(42));
        assert_eq!(report.exception.as_deref(), Some("EXC_BAD_ACCESS"));
        assert_eq!(report.termination.as_deref(), Some("signal 11"));
        assert_eq!(report.triggered_thread, Some(7));
        assert_eq!(report.threads[0].frames[0].symbol.as_deref(), Some("δemo"));
        assert_eq!(report.raw["body"]["newField"], "保留");
    }

    #[test]
    fn parse_legacy_crash_extracts_basic_fields() {
        let data = b"Process: Demo\nPath: /Applications/Demo.app/Demo\nIdentifier: com.example.demo\nDate/Time: 2026-01-02 03:04:05 +0000\nException Type: EXC_CRASH\nTermination Reason: SIGNAL 6\nTriggered by Thread: 3\n\nThread 3 Crashed:\n0   Demo 0x0000 symbol\n";
        let report = parse_report_bytes("Demo.crash", data).unwrap();
        assert_eq!(report.process.as_deref(), Some("Demo"));
        assert_eq!(report.bundle_id.as_deref(), Some("com.example.demo"));
        assert_eq!(
            report.process_path.as_deref(),
            Some("/Applications/Demo.app/Demo")
        );
        assert_eq!(report.triggered_thread, Some(3));
        assert_eq!(report.threads.len(), 1);
        assert!(report.threads[0].crashed);
        assert_eq!(report.threads[0].frames.len(), 1);
    }

    #[test]
    fn parse_ips_with_legacy_text_body_preserves_header_and_fields() {
        for first in ["Date/Time: 2020-01-01", "Incident Identifier: example"] {
            let input = format!(
                "{{\"bug_type\":\"109\"}}\n{first}\nProcess: Demo\nException Type: EXC_CRASH\n"
            );
            let report = parse_report_bytes("Demo.ips", input.as_bytes()).unwrap();
            assert_eq!(report.format, "ips-legacy");
            assert_eq!(report.process.as_deref(), Some("Demo"));
            assert_eq!(report.exception.as_deref(), Some("EXC_CRASH"));
            assert_eq!(report.raw["header"]["bug_type"], "109");
            assert!(report.raw["text"].as_str().unwrap().contains(first));
        }
    }

    #[test]
    fn parse_low_battery_report_keeps_both_headers_and_text_identity() {
        let text = "Incident Identifier: inner-event\nDate: 2026-01-02 03:04:05 +0000\nScreen Brightness: 0.5\n";
        let input = format!(
            "{{\"bug_type\":\"120\",\"os_version\":\"Example OS\",\"incident_id\":\"outer-event\",\"timestamp\":\"2026-01-02 03:04:06 +0000\"}}\n{{\"bug_type\":\"120\",\"os_version\":\"Example OS\"}}\n{text}"
        );
        let report = parse_report_bytes("Demo.ips", input.as_bytes()).unwrap();
        assert_eq!(report.format, "ips-legacy");
        assert_eq!(report.incident_id.as_deref(), Some("inner-event"));
        assert_eq!(
            report.timestamp.as_deref(),
            Some("2026-01-02 03:04:05 +0000")
        );
        assert_eq!(report.raw["header"]["incident_id"], "outer-event");
        assert_eq!(report.raw["inner_header"]["bug_type"], "120");
        assert_eq!(report.raw["text"], text);
    }

    #[test]
    fn parse_low_battery_report_rejects_unrecognized_or_damaged_segments() {
        let outer = "{\"bug_type\":\"120\",\"os_version\":\"Example OS\"}";
        for rest in [
            "{\"bug_type\":\"120\"\nIncident Identifier: inner-event\n",
            "{\"bug_type\":\"121\",\"os_version\":\"Example OS\"}\nIncident Identifier: inner-event\n",
            "{\"bug_type\":\"120\",\"os_version\":\"Different OS\"}\nIncident Identifier: inner-event\n",
            "{\"bug_type\":\"120\",\"os_version\":\"Example OS\"}\nnot a recognized report\n",
            "{\"bug_type\":\"120\",\"os_version\":\"Example OS\"}\n{\"truncated\":",
        ] {
            let input = format!("{outer}\n{rest}");
            assert!(parse_report_bytes("bad.ips", input.as_bytes()).is_err());
        }
    }

    #[test]
    fn parse_legacy_crash_rejects_invalid_utf8() {
        let err = parse_report_bytes("Demo.crash", b"Process: Demo\n\x80").unwrap_err();
        assert_eq!(crate::classify_error(&err), crate::ErrorClass::Protocol);
        assert!(crate::test_native::has_source::<std::str::Utf8Error>(&err));
    }

    #[test]
    fn panic_reports_use_the_ips_parser() {
        let report = parse_report_bytes("Demo.panic", b"{}\n{\"name\":\"Demo\"}").unwrap();
        assert_eq!(report.format, "ips");
        assert_eq!(report.process.as_deref(), Some("Demo"));
    }

    #[test]
    fn parse_ips_rejects_invalid_body_and_budget() {
        let err = parse_report_bytes("bad.ips", b"{}\nnot-json").unwrap_err();
        assert_eq!(crate::classify_error(&err), crate::ErrorClass::Protocol);
        assert!(crate::test_native::has_source::<serde_json::Error>(&err));
        let oversized = vec![b'x'; MAX_CRASH_REPORT_BYTES + 1];
        let err = parse_report_bytes("bad.ips", &oversized).unwrap_err();
        assert!(err.to_string().contains("byte limit"));
    }

    #[test]
    fn parsed_reports_sort_by_event_timestamp() {
        let mut reports = vec![
            parse_report_bytes("new.ips", b"{}\n{\"timestamp\":\"2026-02-01\"}").unwrap(),
            parse_report_bytes("old.ips", b"{}\n{\"timestamp\":\"2026-01-01\"}").unwrap(),
        ];
        sort_parsed_reports(&mut reports);
        assert_eq!(reports[0].path, "new.ips");
    }

    #[test]
    fn parsed_reports_normalize_timezone_offsets_for_latest() {
        let mut reports = vec![
            parse_report_bytes(
                "utc.ips",
                b"{}\n{\"timestamp\":\"2026-01-01 23:30:00 +0000\"}",
            )
            .unwrap(),
            parse_report_bytes(
                "east.ips",
                b"{}\n{\"timestamp\":\"2026-01-02 00:00:00 +0100\"}",
            )
            .unwrap(),
        ];
        sort_parsed_reports(&mut reports);
        assert_eq!(reports[0].path, "utc.ips");
    }

    #[test]
    fn resolve_report_path_from_entries_uses_basename_match() {
        let reports = vec![CrashReportEntry {
            path: "./foo/Example.ips".into(),
            size: Some(1),
            modified: None,
        }];

        let resolved = resolve_report_path_from_entries("Example.ips", &reports).unwrap();
        assert_eq!(resolved, "./foo/Example.ips");
    }

    #[test]
    fn resolve_report_path_from_entries_rejects_ambiguous_basename() {
        let reports = vec![
            CrashReportEntry {
                path: "./foo/Example.ips".into(),
                size: Some(1),
                modified: None,
            },
            CrashReportEntry {
                path: "./bar/Example.ips".into(),
                size: Some(2),
                modified: None,
            },
        ];

        let err = resolve_report_path_from_entries("Example.ips", &reports).unwrap_err();
        assert!(err.to_string().contains("ambiguous"));
    }

    #[test]
    fn clear_and_read_paths_reject_unix_and_windows_traversal() {
        for path in [
            "../outside.ips",
            r"..\outside.ips",
            "./nested/../../outside.ips",
        ] {
            assert!(normalize_report_path(path).is_err(), "accepted {path}");
        }
        assert_eq!(
            normalize_report_path("/nested/report.ips").unwrap(),
            "./nested/report.ips"
        );
    }

    #[tokio::test]
    async fn remove_reports_removes_only_matching_reports() {
        let (client_side, mut server_side) = duplex(4096);
        let removed_paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let removed_paths_server = removed_paths.clone();

        tokio::spawn(async move {
            let stat_names = ["B.log", "A.ips", "C.ips"];
            let mut removed = 0usize;

            loop {
                let mut hdr_buf = [0u8; AfcHeader::SIZE];
                if server_side.read_exact(&mut hdr_buf).await.is_err() {
                    break;
                }
                let hdr = AfcHeader::ref_from_bytes(&hdr_buf).unwrap();
                let entire_len = hdr.entire_len.get() as usize;
                let this_len = hdr.this_len.get() as usize;
                let header_payload_len = this_len.saturating_sub(AfcHeader::SIZE);
                let payload_len = entire_len.saturating_sub(this_len);
                let mut header_payload = vec![0u8; header_payload_len];
                let mut payload = vec![0u8; payload_len];

                if header_payload_len > 0 {
                    server_side.read_exact(&mut header_payload).await.unwrap();
                }
                if payload_len > 0 {
                    server_side.read_exact(&mut payload).await.unwrap();
                }

                match hdr.operation.get() {
                    x if x == AfcOpcode::ReadDir as u64 => {
                        assert_eq!(trim_c_string(&header_payload), ".");
                        let names = stat_names.join("\0") + "\0";
                        let resp = AfcHeader::new(
                            hdr.packet_num.get(),
                            AfcOpcode::ReadDir,
                            0,
                            names.len(),
                        );
                        server_side.write_all(resp.as_bytes()).await.unwrap();
                        server_side.write_all(names.as_bytes()).await.unwrap();
                    }
                    x if x == AfcOpcode::GetFileInfo as u64 => {
                        let path = trim_c_string(&header_payload);
                        let basename = path_basename(&path);
                        let payload = match basename {
                            "B.log" => b"st_ifmt\0S_IFREG\0st_size\x001\0".as_slice(),
                            "A.ips" => b"st_ifmt\0S_IFREG\0st_size\x001\0".as_slice(),
                            "C.ips" => b"st_ifmt\0S_IFREG\0st_size\x001\0".as_slice(),
                            other => panic!("unexpected stat path: {other}"),
                        };
                        let resp = AfcHeader::new(
                            hdr.packet_num.get(),
                            AfcOpcode::GetFileInfo,
                            0,
                            payload.len(),
                        );
                        server_side.write_all(resp.as_bytes()).await.unwrap();
                        server_side.write_all(payload).await.unwrap();
                    }
                    x if x == AfcOpcode::RemovePath as u64 => {
                        let path = trim_c_string(&header_payload);
                        removed_paths_server.lock().unwrap().push(path);
                        removed += 1;
                        let resp = AfcHeader::new(hdr.packet_num.get(), AfcOpcode::Status, 8, 0);
                        server_side.write_all(resp.as_bytes()).await.unwrap();
                        server_side.write_all(&0u64.to_le_bytes()).await.unwrap();
                        if removed == 2 {
                            break;
                        }
                    }
                    other => panic!("unexpected AFC opcode: {other}"),
                }
            }
        });

        let mut client = CrashReportClient::new(client_side);
        let removed = client.remove_reports(Some("*.ips")).await.unwrap();

        assert_eq!(removed, 2);
        assert_eq!(
            removed_paths.lock().unwrap().as_slice(),
            &["./A.ips".to_string(), "./C.ips".to_string()]
        );
    }

    #[tokio::test]
    async fn remove_reports_returns_zero_for_no_matches() {
        let (client_side, mut server_side) = duplex(4096);

        tokio::spawn(async move {
            loop {
                let mut hdr_buf = [0u8; AfcHeader::SIZE];
                if server_side.read_exact(&mut hdr_buf).await.is_err() {
                    break;
                }
                let hdr = AfcHeader::ref_from_bytes(&hdr_buf).unwrap();
                let entire_len = hdr.entire_len.get() as usize;
                let this_len = hdr.this_len.get() as usize;
                let header_payload_len = this_len.saturating_sub(AfcHeader::SIZE);
                let payload_len = entire_len.saturating_sub(this_len);
                let mut header_payload = vec![0u8; header_payload_len];
                let mut payload = vec![0u8; payload_len];

                if header_payload_len > 0 {
                    server_side.read_exact(&mut header_payload).await.unwrap();
                }
                if payload_len > 0 {
                    server_side.read_exact(&mut payload).await.unwrap();
                }

                match hdr.operation.get() {
                    x if x == AfcOpcode::ReadDir as u64 => {
                        let names = b"Only.log\0".to_vec();
                        let resp = AfcHeader::new(
                            hdr.packet_num.get(),
                            AfcOpcode::ReadDir,
                            0,
                            names.len(),
                        );
                        server_side.write_all(resp.as_bytes()).await.unwrap();
                        server_side.write_all(&names).await.unwrap();
                    }
                    x if x == AfcOpcode::GetFileInfo as u64 => {
                        let payload = b"st_ifmt\0S_IFREG\0st_size\0\x31\0";
                        let resp = AfcHeader::new(
                            hdr.packet_num.get(),
                            AfcOpcode::GetFileInfo,
                            0,
                            payload.len(),
                        );
                        server_side.write_all(resp.as_bytes()).await.unwrap();
                        server_side.write_all(payload).await.unwrap();
                    }
                    other => panic!("unexpected AFC opcode: {other}"),
                }
            }
        });

        let mut client = CrashReportClient::new(client_side);
        let removed = client.remove_reports(Some("*.ips")).await.unwrap();

        assert_eq!(removed, 0);
    }

    fn trim_c_string(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes)
            .trim_end_matches('\0')
            .to_string()
    }

    #[tokio::test]
    async fn list_reports_skips_unreadable_subdir_and_vanished_entry() {
        let (client_side, mut server_side) = duplex(4096);
        tokio::spawn(async move {
            loop {
                let mut hdr_buf = [0u8; AfcHeader::SIZE];
                if server_side.read_exact(&mut hdr_buf).await.is_err() {
                    break;
                }
                let hdr = AfcHeader::ref_from_bytes(&hdr_buf).unwrap();
                let header_payload_len = hdr.this_len.get() as usize - AfcHeader::SIZE;
                let payload_len = (hdr.entire_len.get() - hdr.this_len.get()) as usize;
                let mut header_payload = vec![0u8; header_payload_len];
                let mut payload = vec![0u8; payload_len];
                if header_payload_len > 0 {
                    server_side.read_exact(&mut header_payload).await.unwrap();
                }
                if payload_len > 0 {
                    server_side.read_exact(&mut payload).await.unwrap();
                }
                let path = trim_c_string(&header_payload);
                match hdr.operation.get() {
                    x if x == AfcOpcode::ReadDir as u64 => {
                        if path == "." {
                            let names = b"Protected\0Vanished.ips\0Good.ips\0";
                            let resp = AfcHeader::new(
                                hdr.packet_num.get(),
                                AfcOpcode::ReadDir,
                                0,
                                names.len(),
                            );
                            server_side.write_all(resp.as_bytes()).await.unwrap();
                            server_side.write_all(names).await.unwrap();
                        } else if path == "./Protected" {
                            let resp =
                                AfcHeader::new(hdr.packet_num.get(), AfcOpcode::Status, 8, 0);
                            server_side.write_all(resp.as_bytes()).await.unwrap();
                            server_side
                                .write_all(&10u64.to_le_bytes()) // PermDenied
                                .await
                                .unwrap();
                        } else {
                            panic!("unexpected ReadDir path: {path}");
                        }
                    }
                    x if x == AfcOpcode::GetFileInfo as u64 => match path.as_str() {
                        "./Protected" => {
                            let data = b"st_ifmt\0S_IFDIR\0";
                            let resp = AfcHeader::new(
                                hdr.packet_num.get(),
                                AfcOpcode::GetFileInfo,
                                0,
                                data.len(),
                            );
                            server_side.write_all(resp.as_bytes()).await.unwrap();
                            server_side.write_all(data).await.unwrap();
                        }
                        "./Vanished.ips" => {
                            let resp =
                                AfcHeader::new(hdr.packet_num.get(), AfcOpcode::Status, 8, 0);
                            server_side.write_all(resp.as_bytes()).await.unwrap();
                            server_side
                                .write_all(&8u64.to_le_bytes()) // ObjectNotFound
                                .await
                                .unwrap();
                        }
                        "./Good.ips" => {
                            let data = b"st_ifmt\0S_IFREG\0st_size\0\x31\0";
                            let resp = AfcHeader::new(
                                hdr.packet_num.get(),
                                AfcOpcode::GetFileInfo,
                                0,
                                data.len(),
                            );
                            server_side.write_all(resp.as_bytes()).await.unwrap();
                            server_side.write_all(data).await.unwrap();
                        }
                        other => panic!("unexpected GetFileInfo path: {other}"),
                    },
                    other => panic!("unexpected AFC opcode: {other}"),
                }
            }
        });

        let mut client = CrashReportClient::new(client_side);
        let entries = client.list_reports(Some("*.ips")).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "./Good.ips");
    }

    #[tokio::test]
    async fn clear_reports_ignores_dir_not_empty_on_sysdiagnose_only() {
        for (dir_path, child_name, expect_ok) in [
            ("DiagnosticLogs", "sysdiagnose", true),
            ("DiagnosticLogs", "other", false),
        ] {
            let (client_side, mut server_side) = duplex(4096);
            let child_name_owned = child_name.to_owned();
            tokio::spawn(async move {
                loop {
                    let mut hdr_buf = [0u8; AfcHeader::SIZE];
                    if server_side.read_exact(&mut hdr_buf).await.is_err() {
                        break;
                    }
                    let hdr = AfcHeader::ref_from_bytes(&hdr_buf).unwrap();
                    let header_payload_len = hdr.this_len.get() as usize - AfcHeader::SIZE;
                    let payload_len = (hdr.entire_len.get() - hdr.this_len.get()) as usize;
                    let mut header_payload = vec![0u8; header_payload_len];
                    let mut payload = vec![0u8; payload_len];
                    if header_payload_len > 0 {
                        server_side.read_exact(&mut header_payload).await.unwrap();
                    }
                    if payload_len > 0 {
                        server_side.read_exact(&mut payload).await.unwrap();
                    }
                    let path = trim_c_string(&header_payload);
                    match hdr.operation.get() {
                        x if x == AfcOpcode::ReadDir as u64 => {
                            if path == "./DiagnosticLogs" {
                                let names = format!("{child_name_owned}\0");
                                let resp = AfcHeader::new(
                                    hdr.packet_num.get(),
                                    AfcOpcode::ReadDir,
                                    0,
                                    names.len(),
                                );
                                server_side.write_all(resp.as_bytes()).await.unwrap();
                                server_side.write_all(names.as_bytes()).await.unwrap();
                            } else {
                                // Empty child dir so remove_all attempts RemovePath directly.
                                let resp =
                                    AfcHeader::new(hdr.packet_num.get(), AfcOpcode::ReadDir, 0, 0);
                                server_side.write_all(resp.as_bytes()).await.unwrap();
                            }
                        }
                        x if x == AfcOpcode::GetFileInfo as u64 => {
                            let data = b"st_ifmt\0S_IFDIR\0";
                            let resp = AfcHeader::new(
                                hdr.packet_num.get(),
                                AfcOpcode::GetFileInfo,
                                0,
                                data.len(),
                            );
                            server_side.write_all(resp.as_bytes()).await.unwrap();
                            server_side.write_all(data).await.unwrap();
                        }
                        x if x == AfcOpcode::RemovePath as u64
                            || x == AfcOpcode::RemovePathAndContents as u64 =>
                        {
                            let resp =
                                AfcHeader::new(hdr.packet_num.get(), AfcOpcode::Status, 8, 0);
                            server_side.write_all(resp.as_bytes()).await.unwrap();
                            server_side
                                .write_all(&33u64.to_le_bytes()) // DirNotEmpty
                                .await
                                .unwrap();
                        }
                        other => panic!("unexpected AFC opcode: {other}"),
                    }
                }
            });

            let mut client = CrashReportClient::new(client_side);
            let result = client.clear_reports(dir_path).await;
            if expect_ok {
                assert_eq!(result.unwrap(), 0);
            } else {
                assert!(matches!(
                    result.unwrap_err(),
                    CrashReportError::Afc(AfcError::Status(AfcStatusCode::DirNotEmpty))
                ));
            }
        }
    }
}
