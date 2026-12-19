use std::time::Duration;

use anyhow::Result;
use regex::Regex;
use tokio_stream::StreamExt;

#[derive(clap::Args)]
pub struct SyslogCmd {
    #[command(subcommand)]
    sub: Option<SyslogSub>,
    #[arg(long, help = "Only show lines containing this string")]
    filter: Option<String>,
    #[arg(
        long = "regex",
        help = "Only show lines matching this regex; repeat to accept any matching expression"
    )]
    regex: Vec<String>,
    #[arg(
        long = "insensitive-regex",
        help = "Only show lines matching this regex case-insensitively; repeat to accept any matching expression"
    )]
    insensitive_regex: Vec<String>,
    #[arg(short = 'p', long, help = "Only show logs from this process")]
    process: Option<String>,
    #[arg(long, help = "Only show logs from this PID")]
    pid: Option<u32>,
    #[arg(long, help = "Print parsed log fields instead of the raw line")]
    parse: bool,
    #[arg(long, help = "Stop after receiving this many matching log lines")]
    count: Option<u64>,
    #[arg(long, help = "Overall timeout in seconds")]
    timeout: Option<u64>,
}

#[derive(clap::Subcommand)]
enum SyslogSub {
    /// Stream sandbox violation logs and resolve syscall/Mach/MIG IDs to names
    Sandbox(SandboxArgs),
}

#[derive(clap::Args)]
struct SandboxArgs {
    #[arg(
        short = 'p',
        long,
        alias = "process-name",
        help = "Only show violations from this process name"
    )]
    process: Option<String>,
    #[arg(long, help = "Only show violations from this PID")]
    pid: Option<u32>,
    #[arg(long, help = "Stop after receiving this many matching violations")]
    count: Option<u64>,
    #[arg(long, help = "Overall timeout in seconds")]
    timeout: Option<u64>,
}

const SANDBOX_SUBSYSTEM: &str = "com.apple.sandbox.reporting";
const SANDBOX_CATEGORY: &str = "violation";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct SandboxViolation {
    policy: String,
    process: String,
    pid: u32,
    decision: String,
    operation: String,
    argument: Option<String>,
    duplicates: u64,
    argument_name: Option<&'static str>,
}

impl SyslogCmd {
    fn matches_filters(&self, entry: &ios_core::syslog::LogEntry) -> bool {
        if let Some(f) = &self.filter {
            if !entry.raw.contains(f.as_str()) {
                return false;
            }
        }
        if !matches_any_regex(&entry.raw, &self.regex, false) {
            return false;
        }
        if !matches_any_regex(&entry.raw, &self.insensitive_regex, true) {
            return false;
        }
        if let Some(proc_filter) = &self.process {
            let matches_process = entry.process.as_deref().is_some_and(|process| {
                process == proc_filter || Self::base_process_name(process) == proc_filter
            });
            if !matches_process {
                return false;
            }
        }
        if let Some(pid) = self.pid {
            if entry.pid != Some(pid) {
                return false;
            }
        }
        true
    }

    /// Syslog annotates os_log senders with the emitting library, for example
    /// `SpringBoard(FrontBoard)[52]`. Keep the annotation available for exact
    /// matches, while allowing `--process SpringBoard` to match that common form.
    fn base_process_name(process: &str) -> &str {
        if let Some(open) = process.find('(') {
            if open > 0 && process.ends_with(')') {
                return &process[..open];
            }
        }
        process
    }

    pub async fn run(self, udid: Option<String>, json_output: bool) -> Result<()> {
        let udid = udid.ok_or_else(|| anyhow::anyhow!("--udid required for syslog"))?;

        if let Some(SyslogSub::Sandbox(args)) = self.sub {
            return run_syslog_sandbox(&udid, args, json_output).await;
        }

        let opts = ios_core::device::ConnectOptions {
            tun_mode: ios_core::TunMode::Userspace,
            pair_record_path: None,
            skip_tunnel: true,
        };
        let device = ios_core::connect(&udid, opts).await?;
        let stream = device
            .connect_service(ios_core::syslog::SERVICE_NAME)
            .await?;

        crate::output::write_error_line(format_args!("Streaming syslog (Ctrl+C to stop)..."))?;

        let log_stream = ios_core::syslog::into_stream(stream);
        self.consume_logs(log_stream, json_output, |record| {
            crate::output::write_formatted(format_args!("{record}"))
        })
        .await
    }

    async fn consume_logs<S, F>(&self, log_stream: S, json_output: bool, mut emit: F) -> Result<()>
    where
        S: tokio_stream::Stream<Item = std::io::Result<String>>,
        F: FnMut(&str) -> std::io::Result<()>,
    {
        tokio::pin!(log_stream);

        let deadline = self
            .timeout
            .map(|secs| tokio::time::Instant::now() + Duration::from_secs(secs));
        let mut received = 0u64;

        loop {
            let result = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(remaining, log_stream.next()).await {
                        Ok(Some(result)) => result,
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
                None => match log_stream.next().await {
                    Some(result) => result,
                    None => break,
                },
            };

            let entry = ios_core::syslog::LogEntry::parse(result?);
            if !self.matches_filters(&entry) {
                continue;
            }
            emit(&render_log_entry(&entry, json_output, self.parse)?)?;
            received += 1;
            if self.count.is_some_and(|count| received >= count) {
                break;
            }
        }
        Ok(())
    }
}

async fn run_syslog_sandbox(udid: &str, args: SandboxArgs, json_output: bool) -> Result<()> {
    let opts = ios_core::device::ConnectOptions {
        tun_mode: ios_core::TunMode::Userspace,
        pair_record_path: None,
        skip_tunnel: true,
    };
    let device = ios_core::connect(udid, opts).await?;
    let stream = device
        .connect_service(ios_core::ostrace::SERVICE_NAME)
        .await?;
    let client = ios_core::ostrace::OsTraceClient::new(stream);
    let mut trace = client
        .start_activity(ios_core::ostrace::TraceOptions::default())
        .await?;

    crate::output::write_error_line(format_args!(
        "Streaming sandbox violations (Ctrl+C to stop)..."
    ))?;

    let deadline = args
        .timeout
        .map(|secs| tokio::time::Instant::now() + Duration::from_secs(secs));
    let mut received = 0u64;

    loop {
        let entry = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                tokio::select! {
                    biased;
                    signal = tokio::signal::ctrl_c() => {
                        signal?;
                        break;
                    }
                    result = tokio::time::timeout(remaining, trace.next_entry()) => match result {
                        Ok(Ok(Some(entry))) => entry,
                        Ok(Ok(None)) => break,
                        Ok(Err(err)) => return Err(err.into()),
                        Err(_) => break,
                    }
                }
            }
            None => {
                tokio::select! {
                    biased;
                    signal = tokio::signal::ctrl_c() => {
                        signal?;
                        break;
                    }
                    result = trace.next_entry() => match result {
                        Ok(Some(entry)) => entry,
                        Ok(None) => break,
                        Err(err) => return Err(err.into()),
                    }
                }
            }
        };

        let Some(label) = entry.label.as_ref() else {
            continue;
        };
        if label.subsystem != SANDBOX_SUBSYSTEM || label.category != SANDBOX_CATEGORY {
            continue;
        }
        let Some(violation) = parse_sandbox_violation(&entry.message) else {
            continue;
        };
        if !matches_sandbox_filters(&violation, args.pid, args.process.as_deref()) {
            continue;
        }
        let timestamp = format_trace_timestamp(&entry.timestamp, json_output);
        let rendered = render_sandbox_violation(&timestamp, &violation, json_output)?;
        crate::output::write_formatted(format_args!("{rendered}"))?;
        received += 1;
        if args.count.is_some_and(|count| received >= count) {
            break;
        }
    }
    Ok(())
}

fn matches_sandbox_filters(
    violation: &SandboxViolation,
    pid: Option<u32>,
    process: Option<&str>,
) -> bool {
    if let Some(pid) = pid {
        if violation.pid != pid {
            return false;
        }
    }
    if let Some(process) = process {
        if violation.process != process {
            return false;
        }
    }
    true
}

fn format_trace_timestamp(ts: &ios_core::ostrace::TraceTimestamp, iso: bool) -> String {
    match chrono::DateTime::from_timestamp(ts.seconds as i64, ts.microseconds.saturating_mul(1000))
    {
        Some(dt) if iso => dt.naive_utc().format("%Y-%m-%dT%H:%M:%S").to_string(),
        Some(dt) => dt.naive_utc().format("%Y-%m-%d %H:%M:%S").to_string(),
        None => format!("{}.{:06}", ts.seconds, ts.microseconds),
    }
}

fn parse_sandbox_violation(message: &str) -> Option<SandboxViolation> {
    let trimmed = message.trim();
    let (duplicates, rest) = parse_duplicate_prefix(trimmed);
    let (policy, rest) = rest.split_once(": ")?;
    let policy = policy.trim();
    if policy.is_empty() {
        return None;
    }

    let (proc_part, after_proc) = rest.split_once(") ")?;
    let (process, pid_str) = proc_part.rsplit_once('(')?;
    let pid: u32 = pid_str.parse().ok()?;
    let process = process.trim();
    if process.is_empty() {
        return None;
    }

    let mut parts = after_proc.split_whitespace();
    let decision = parts.next()?;
    if !decision.starts_with("deny") && !decision.starts_with("allow") {
        return None;
    }
    let operation = parts.next()?;
    let remainder = parts.collect::<Vec<_>>().join(" ");
    let argument = (!remainder.is_empty()).then_some(remainder);
    let argument_name = argument
        .as_deref()
        .and_then(|arg| resolve_sandbox_operation_arg(operation, arg));

    Some(SandboxViolation {
        policy: policy.to_string(),
        process: process.to_string(),
        pid,
        decision: decision.to_string(),
        operation: operation.to_string(),
        argument,
        duplicates,
        argument_name,
    })
}

fn parse_duplicate_prefix(input: &str) -> (u64, &str) {
    if let Some((count_str, rest)) = input.split_once(" duplicate reports for ") {
        if let Ok(count) = count_str.trim().parse::<u64>() {
            return (count, rest);
        }
    }
    if let Some((count_str, rest)) = input.split_once(" duplicate report for ") {
        if let Ok(count) = count_str.trim().parse::<u64>() {
            return (count, rest);
        }
    }
    (0, input)
}

fn resolve_sandbox_operation_arg(operation: &str, argument: &str) -> Option<&'static str> {
    let first_token = argument.split_whitespace().next()?;
    match operation {
        "syscall-unix" => lookup_unix_syscall(first_token.parse::<u64>().ok()?),
        "syscall-mach" => lookup_mach_trap(first_token.parse::<i64>().ok()?.unsigned_abs()),
        "syscall-mig" => lookup_mig_routine(first_token.parse::<u64>().ok()?),
        _ => None,
    }
}

/// Static lookup of common Darwin/XNU BSD syscall numbers (`bsd/kern/syscalls.master`).
/// Unknown IDs return `None` so callers keep the raw numeric ID verbatim.
fn lookup_unix_syscall(id: u64) -> Option<&'static str> {
    match id {
        1 => Some("SYS_exit"),
        2 => Some("SYS_fork"),
        3 => Some("SYS_read"),
        4 => Some("SYS_write"),
        5 => Some("SYS_open"),
        6 => Some("SYS_close"),
        7 => Some("SYS_wait4"),
        9 => Some("SYS_link"),
        10 => Some("SYS_unlink"),
        12 => Some("SYS_chdir"),
        13 => Some("SYS_fchdir"),
        14 => Some("SYS_mknod"),
        15 => Some("SYS_chmod"),
        16 => Some("SYS_chown"),
        20 => Some("SYS_getpid"),
        23 => Some("SYS_setuid"),
        24 => Some("SYS_getuid"),
        25 => Some("SYS_geteuid"),
        26 => Some("SYS_ptrace"),
        33 => Some("SYS_access"),
        37 => Some("SYS_kill"),
        41 => Some("SYS_dup"),
        42 => Some("SYS_pipe"),
        43 => Some("SYS_getegid"),
        47 => Some("SYS_getgid"),
        54 => Some("SYS_ioctl"),
        59 => Some("SYS_execve"),
        61 => Some("SYS_chroot"),
        73 => Some("SYS_munmap"),
        74 => Some("SYS_mprotect"),
        90 => Some("SYS_dup2"),
        92 => Some("SYS_fcntl"),
        97 => Some("SYS_socket"),
        98 => Some("SYS_connect"),
        104 => Some("SYS_bind"),
        105 => Some("SYS_setsockopt"),
        106 => Some("SYS_listen"),
        118 => Some("SYS_getsockopt"),
        128 => Some("SYS_rename"),
        133 => Some("SYS_sendto"),
        136 => Some("SYS_mkdir"),
        137 => Some("SYS_rmdir"),
        188 => Some("SYS_stat"),
        189 => Some("SYS_fstat"),
        190 => Some("SYS_lstat"),
        197 => Some("SYS_mmap"),
        199 => Some("SYS_lseek"),
        202 => Some("SYS_sysctl"),
        220 => Some("SYS_getattrlist"),
        244 => Some("SYS_posix_spawn"),
        274 => Some("SYS_sysctlbyname"),
        294 => Some("SYS_shared_region_check_np"),
        327 => Some("SYS_issetugid"),
        338 => Some("SYS_stat64"),
        339 => Some("SYS_fstat64"),
        340 => Some("SYS_lstat64"),
        344 => Some("SYS_getdirentries64"),
        360 => Some("SYS_bsdthread_create"),
        361 => Some("SYS_bsdthread_terminate"),
        362 => Some("SYS_kqueue"),
        363 => Some("SYS_kevent"),
        366 => Some("SYS_bsdthread_register"),
        367 => Some("SYS_workq_open"),
        368 => Some("SYS_workq_kernreturn"),
        369 => Some("SYS_kevent64"),
        372 => Some("SYS_thread_selfid"),
        463 => Some("SYS_openat"),
        494 => Some("SYS_persona"),
        522 => Some("SYS_necp_session_open"),
        530 => Some("SYS_kqueue_workloop_ctl"),
        _ => None,
    }
}

/// Static lookup of common Darwin/XNU Mach trap indices (`osfmk/kern/syscall_sw.c`).
/// Callers normalize signed trap numbers (e.g. `-45` -> `45`).
fn lookup_mach_trap(id: u64) -> Option<&'static str> {
    match id {
        26 => Some("mach_reply_port"),
        27 => Some("thread_self_trap"),
        28 => Some("task_self_trap"),
        29 => Some("host_self_trap"),
        30 => Some("kern_invalid"),
        31 => Some("mach_msg_trap"),
        32 => Some("mach_msg_overwrite_trap"),
        33 => Some("semaphore_signal_trap"),
        34 => Some("semaphore_signal_all_trap"),
        45 => Some("task_for_pid"),
        47 => Some("mach_msg2_trap"),
        _ => None,
    }
}

/// Static lookup of verified Darwin/XNU MIG routine IDs reported by Seatbelt.
fn lookup_mig_routine(id: u64) -> Option<&'static str> {
    match id {
        133 => Some("io_service_get_matching_services_bin"),
        _ => None,
    }
}

fn render_sandbox_violation(
    timestamp: &str,
    violation: &SandboxViolation,
    json_output: bool,
) -> Result<String> {
    if json_output {
        let record = serde_json::json!({
            "timestamp": timestamp,
            "policy": violation.policy,
            "process": violation.process,
            "pid": violation.pid,
            "decision": violation.decision,
            "operation": violation.operation,
            "argument": violation.argument,
            "duplicates": violation.duplicates,
            "argument_name": violation.argument_name,
        });
        let mut line = serde_json::to_string(&record)?;
        line.push('\n');
        return Ok(line);
    }

    let mut line = format!("{timestamp} ");
    if violation.duplicates > 0 {
        let plural = if violation.duplicates > 1 { "s" } else { "" };
        line.push_str(&format!(
            "{} duplicate report{plural} for ",
            violation.duplicates
        ));
    }
    line.push_str(&format!(
        "{}: {}({}) {} {}",
        violation.policy, violation.process, violation.pid, violation.decision, violation.operation
    ));
    if let Some(arg) = &violation.argument {
        line.push(' ');
        line.push_str(arg);
    }
    if let Some(name) = violation.argument_name {
        line.push_str(&format!(" ({name})"));
    }
    line.push('\n');
    Ok(line)
}

fn render_log_entry(
    entry: &ios_core::syslog::LogEntry,
    json_output: bool,
    parse: bool,
) -> Result<String> {
    if json_output {
        let mut record = serde_json::to_string(&log_entry_to_json(entry))?;
        record.push('\n');
        Ok(record)
    } else if parse {
        Ok(format!("{}\n", format_parsed_entry(entry)))
    } else {
        Ok(entry.raw.clone())
    }
}

fn matches_any_regex(line: &str, patterns: &[String], case_insensitive: bool) -> bool {
    if patterns.is_empty() {
        return true;
    }

    patterns.iter().any(|pattern| {
        let pattern = if case_insensitive {
            format!("(?i){pattern}")
        } else {
            pattern.clone()
        };
        Regex::new(&pattern)
            .map(|regex| regex.is_match(line))
            .unwrap_or(false)
    })
}

fn log_entry_to_json(entry: &ios_core::syslog::LogEntry) -> serde_json::Value {
    serde_json::json!({
        "raw": entry.raw,
        "timestamp": entry.timestamp,
        "device": entry.device,
        "process": entry.process,
        "pid": entry.pid,
        "level": entry.level,
        "message": entry.message,
        "parse_success": entry.parse_success,
        "parse_error": entry.parse_error,
    })
}

fn format_parsed_entry(entry: &ios_core::syslog::LogEntry) -> String {
    if !entry.parse_success {
        if let Some(error) = &entry.parse_error {
            return format!("parse_failed({error}): {}", entry.raw);
        }
        return format!("parse_failed: {}", entry.raw);
    }

    let mut prefix_parts = Vec::new();
    if let Some(timestamp) = &entry.timestamp {
        prefix_parts.push(timestamp.clone());
    }
    if let Some(device) = &entry.device {
        prefix_parts.push(device.clone());
    }

    let mut proc_part = entry
        .process
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    if let Some(pid) = entry.pid {
        proc_part.push('[');
        proc_part.push_str(&pid.to_string());
        proc_part.push(']');
    }
    prefix_parts.push(proc_part);
    let prefix = prefix_parts.join(" ");

    match (entry.level.as_deref(), entry.message.as_deref()) {
        (Some(level), Some(message)) => format!("{prefix} {level}: {message}"),
        (Some(level), None) => format!("{prefix} {level}: {}", entry.raw),
        (None, Some(message)) => format!("{prefix}: {message}"),
        (None, None) => entry.raw.clone(),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use std::io::{self, Write};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        command: SyslogCmd,
    }

    struct OwnedReader {
        input: Vec<u8>,
        offset: usize,
        terminal_error: Option<io::ErrorKind>,
        drops: Arc<AtomicUsize>,
    }

    impl OwnedReader {
        fn new(input: Vec<u8>, terminal_error: Option<io::ErrorKind>) -> Self {
            Self {
                input,
                offset: 0,
                terminal_error,
                drops: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl AsyncRead for OwnedReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.offset == self.input.len() {
                return Poll::Ready(match self.terminal_error {
                    Some(kind) => Err(io::Error::new(kind, "synthetic-private-syslog-source")),
                    None => Ok(()),
                });
            }
            let end = (self.offset + buf.remaining()).min(self.input.len());
            buf.put_slice(&self.input[self.offset..end]);
            self.offset = end;
            Poll::Ready(Ok(()))
        }
    }

    impl Drop for OwnedReader {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn command(args: &[&str]) -> SyslogCmd {
        TestCli::parse_from(std::iter::once("syslog").chain(args.iter().copied())).command
    }

    fn assert_failure(error: &anyhow::Error, kind: io::ErrorKind, class: ios_core::ErrorClass) {
        let source = error
            .chain()
            .find_map(|source| source.downcast_ref::<io::Error>())
            .unwrap();
        assert_eq!(source.kind(), kind);
        assert_eq!(ios_core::classify_error(error.as_ref()), class);
        let message = crate::output::operation_failure_message(
            crate::output::ErrorFormat::Json,
            "syslog",
            error,
        )
        .unwrap();
        assert!(!message.contains("synthetic-private-syslog-source"));
        let body: serde_json::Value = serde_json::from_str(&message).unwrap();
        assert_eq!(body["error"]["class"], class.as_str());
        assert_eq!(body["error"]["phase"], "syslog");
        assert_eq!(body["error"]["exit_code"], 1);
        assert_eq!(body["error"]["effects"], "unknown");
    }

    #[tokio::test]
    async fn partial_json_stream_retains_native_failure_and_complete_records() {
        for (kind, class) in [
            (io::ErrorKind::TimedOut, ios_core::ErrorClass::Timeout),
            (
                io::ErrorKind::PermissionDenied,
                ios_core::ErrorClass::PermissionDenied,
            ),
            (
                io::ErrorKind::ConnectionReset,
                ios_core::ErrorClass::Disconnected,
            ),
            (io::ErrorKind::InvalidData, ios_core::ErrorClass::Protocol),
        ] {
            let first = "Mar 17 12:34:56 iPhone SpringBoard[58] <Notice>: first\n";
            let second =
                "Mar 17 12:34:57 iPhone SpringBoard[58] <Notice>: quoted \"内容\"\ncontinued\n";
            let reader = OwnedReader::new(format!("{first}\0{second}\0").into_bytes(), Some(kind));
            let drops = Arc::clone(&reader.drops);
            let mut output = String::new();
            let error = command(&[])
                .consume_logs(ios_core::syslog::into_stream(reader), true, |record| {
                    output.push_str(record);
                    Ok(())
                })
                .await
                .unwrap_err();
            assert_failure(&error, kind, class);
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().to_string(),
                "synthetic-private-syslog-source"
            );
            assert!(output.ends_with('\n'));
            let records: Vec<serde_json::Value> = output
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(records.len(), 2);
            assert_eq!(records[0]["raw"], first);
            assert_eq!(records[1]["raw"], second);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn relay_eof_fails_without_emitting_unterminated_record() {
        let line = "Mar 17 12:34:56 iPhone SpringBoard[58] <Notice>: complete";
        let reader = OwnedReader::new(format!("{line}\0unfinished record").into_bytes(), None);
        let drops = Arc::clone(&reader.drops);
        let mut output = String::new();
        let error = command(&[])
            .consume_logs(ios_core::syslog::into_stream(reader), true, |record| {
                output.push_str(record);
                Ok(())
            })
            .await
            .unwrap_err();
        assert_failure(
            &error,
            io::ErrorKind::UnexpectedEof,
            ios_core::ErrorClass::Io,
        );
        assert_eq!(output.lines().count(), 1);
        let record: serde_json::Value = serde_json::from_str(output.trim_end()).unwrap();
        assert_eq!(record["raw"], line);
        assert!(!output.contains("unfinished record"));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn relay_message_limit_fails_after_prior_ndjson_record() {
        let mut wire = b"complete\0".to_vec();
        wire.resize(wire.len() + 1024 * 1024 + 1, b'x');
        wire.push(0);
        let reader = OwnedReader::new(wire, None);
        let drops = Arc::clone(&reader.drops);
        let mut output = String::new();
        let error = command(&[])
            .consume_logs(ios_core::syslog::into_stream(reader), true, |record| {
                output.push_str(record);
                Ok(())
            })
            .await
            .unwrap_err();
        assert_failure(
            &error,
            io::ErrorKind::InvalidData,
            ios_core::ErrorClass::Protocol,
        );
        let records: Vec<serde_json::Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["raw"], "complete");
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn matching_count_is_success_and_drops_reader_before_terminal_failure() {
        let reader = OwnedReader::new(
            b"discarded\0selected first\0selected second\0".to_vec(),
            Some(io::ErrorKind::TimedOut),
        );
        let drops = Arc::clone(&reader.drops);
        let mut output = String::new();
        command(&["--filter", "selected", "--count", "2"])
            .consume_logs(ios_core::syslog::into_stream(reader), true, |record| {
                output.push_str(record);
                Ok(())
            })
            .await
            .unwrap();
        let records: Vec<serde_json::Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["raw"], "selected first");
        assert_eq!(records[1]["raw"], "selected second");
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn selected_capture_timeout_is_success_and_closes_owned_stream() {
        let (reader, mut peer) = tokio::io::duplex(64);
        let mut emitted = 0;
        tokio::time::timeout(
            Duration::from_secs(3),
            command(&["--timeout", "1"]).consume_logs(
                ios_core::syslog::into_stream(reader),
                true,
                |_| {
                    emitted += 1;
                    Ok(())
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(emitted, 0);
        assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
    }

    struct FailingOutput {
        bytes: Vec<u8>,
        remaining: usize,
        fail_flush: bool,
    }

    impl Write for FailingOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "synthetic-private-syslog-source",
                ));
            }
            let count = self.remaining.min(bytes.len());
            self.bytes.extend_from_slice(&bytes[..count]);
            self.remaining -= count;
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "synthetic-private-syslog-source",
                ))
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn partial_write_or_flush_failure_stops_stream_with_original_io() {
        for fail_flush in [false, true] {
            let reader = OwnedReader::new(b"first\0second\0".to_vec(), None);
            let drops = Arc::clone(&reader.drops);
            let mut output = FailingOutput {
                bytes: Vec::new(),
                remaining: if fail_flush { usize::MAX } else { 7 },
                fail_flush,
            };
            let mut emitted = 0;
            let error = command(&[])
                .consume_logs(ios_core::syslog::into_stream(reader), true, |record| {
                    emitted += 1;
                    output.write_all(record.as_bytes())?;
                    output.flush()
                })
                .await
                .unwrap_err();
            assert_failure(
                &error,
                io::ErrorKind::BrokenPipe,
                ios_core::ErrorClass::Disconnected,
            );
            let first = render_log_entry(
                &ios_core::syslog::LogEntry::parse("first".into()),
                true,
                false,
            )
            .unwrap();
            assert_eq!(
                output.bytes,
                if fail_flush {
                    first.as_bytes()
                } else {
                    &first.as_bytes()[..7]
                }
            );
            assert_eq!(emitted, 1);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn human_records_preserve_raw_and_parsed_bytes() {
        let raw = "Mar 17 12:34:56 iPhone SpringBoard[58] <Notice>: ready\n";
        for parse in [false, true] {
            let reader = OwnedReader::new(format!("{raw}\0").into_bytes(), None);
            let mut output = String::new();
            let cmd = command(if parse {
                &["--parse", "--count", "1"]
            } else {
                &["--count", "1"]
            });
            cmd.consume_logs(ios_core::syslog::into_stream(reader), false, |record| {
                output.push_str(record);
                Ok(())
            })
            .await
            .unwrap();
            assert_eq!(
                output,
                if parse {
                    "Mar 17 12:34:56 iPhone SpringBoard[58] Notice: ready\n\n"
                } else {
                    raw
                }
            );
        }
    }

    #[test]
    fn parses_syslog_count_and_timeout_flags() {
        let cmd = TestCli::parse_from([
            "syslog",
            "--process",
            "SpringBoard",
            "--regex",
            "lock",
            "--insensitive-regex",
            "NOTICE",
            "--pid",
            "58",
            "--parse",
            "--filter",
            "lock",
            "--count",
            "3",
            "--timeout",
            "10",
        ]);

        assert_eq!(cmd.command.process.as_deref(), Some("SpringBoard"));
        assert_eq!(cmd.command.regex, vec!["lock".to_string()]);
        assert_eq!(cmd.command.insensitive_regex, vec!["NOTICE".to_string()]);
        assert_eq!(cmd.command.pid, Some(58));
        assert!(cmd.command.parse);
        assert_eq!(cmd.command.filter.as_deref(), Some("lock"));
        assert_eq!(cmd.command.count, Some(3));
        assert_eq!(cmd.command.timeout, Some(10));
    }

    #[test]
    fn pid_filter_matches_only_requested_pid() {
        let cmd = SyslogCmd {
            sub: None,
            filter: None,
            regex: Vec::new(),
            insensitive_regex: Vec::new(),
            process: None,
            pid: Some(58),
            parse: false,
            count: Some(1),
            timeout: Some(5),
        };
        let matching = ios_core::syslog::LogEntry::parse(
            "Mar 17 12:34:56 iPhone SpringBoard[58] <Notice>: lock".to_string(),
        );
        let other = ios_core::syslog::LogEntry::parse(
            "Mar 17 12:34:56 iPhone SpringBoard[99] <Notice>: lock".to_string(),
        );

        assert!(cmd.matches_filters(&matching));
        assert!(!cmd.matches_filters(&other));
    }

    #[test]
    fn process_filter_matches_os_log_library_annotation() {
        let cmd = SyslogCmd {
            sub: None,
            filter: None,
            regex: Vec::new(),
            insensitive_regex: Vec::new(),
            process: Some("SpringBoard".into()),
            pid: None,
            parse: false,
            count: Some(1),
            timeout: Some(5),
        };
        let annotated = ios_core::syslog::LogEntry::parse(
            "Mar 17 12:34:56 iPhone SpringBoard(FrontBoard)[52] <Notice>: ready".into(),
        );
        let different = ios_core::syslog::LogEntry::parse(
            "Mar 17 12:34:56 iPhone SpringBoardExtension(Foundation)[52] <Notice>: ready".into(),
        );

        assert!(cmd.matches_filters(&annotated));
        assert!(!cmd.matches_filters(&different));
    }

    #[test]
    fn process_filter_accepts_full_annotated_name() {
        let cmd = SyslogCmd {
            sub: None,
            filter: None,
            regex: Vec::new(),
            insensitive_regex: Vec::new(),
            process: Some("SpringBoard(FrontBoard)".into()),
            pid: None,
            parse: false,
            count: Some(1),
            timeout: Some(5),
        };
        let annotated = ios_core::syslog::LogEntry::parse(
            "Mar 17 12:34:56 iPhone SpringBoard(FrontBoard)[52] <Notice>: ready".into(),
        );

        assert!(cmd.matches_filters(&annotated));
    }

    #[test]
    fn regex_filter_matches_when_any_pattern_matches() {
        let cmd = SyslogCmd {
            sub: None,
            filter: None,
            regex: vec!["daemon".into(), "worker".into()],
            insensitive_regex: Vec::new(),
            process: None,
            pid: None,
            parse: false,
            count: Some(1),
            timeout: Some(5),
        };
        let entry = ios_core::syslog::LogEntry::parse(
            "Mar 17 12:34:56 iPhone SpringBoard[58] <Notice>: worker ready".to_string(),
        );

        assert!(cmd.matches_filters(&entry));
    }

    #[test]
    fn insensitive_regex_filter_matches_case_insensitively() {
        let cmd = SyslogCmd {
            sub: None,
            filter: None,
            regex: Vec::new(),
            insensitive_regex: vec!["READY".into()],
            process: None,
            pid: None,
            parse: false,
            count: Some(1),
            timeout: Some(5),
        };
        let entry = ios_core::syslog::LogEntry::parse(
            "Mar 17 12:34:56 iPhone SpringBoard[58] <Notice>: worker ready".to_string(),
        );

        assert!(cmd.matches_filters(&entry));
    }

    #[test]
    fn invalid_regex_does_not_match_lines() {
        let cmd = SyslogCmd {
            sub: None,
            filter: None,
            regex: vec!["(".into()],
            insensitive_regex: Vec::new(),
            process: None,
            pid: None,
            parse: false,
            count: Some(1),
            timeout: Some(5),
        };
        let entry = ios_core::syslog::LogEntry::parse(
            "Mar 17 12:34:56 iPhone SpringBoard[58] <Notice>: worker ready".to_string(),
        );

        assert!(!cmd.matches_filters(&entry));
    }

    #[test]
    fn log_entry_to_json_preserves_parsed_fields() {
        let entry = ios_core::syslog::LogEntry::parse(
            "Mar 17 12:34:56 iPhone SpringBoard[58] <Notice>: lock".to_string(),
        );

        let value = log_entry_to_json(&entry);
        assert_eq!(value["timestamp"], "Mar 17 12:34:56");
        assert_eq!(value["device"], "iPhone");
        assert_eq!(value["process"], "SpringBoard");
        assert_eq!(value["pid"], 58);
        assert_eq!(value["level"], "Notice");
        assert_eq!(value["message"], "lock");
        assert_eq!(value["parse_success"], true);
        assert!(value["parse_error"].is_null());
        assert!(value["raw"].as_str().unwrap().contains("SpringBoard[58]"));
    }

    #[test]
    fn format_parsed_entry_prefers_structured_fields() {
        let entry = ios_core::syslog::LogEntry::parse(
            "Mar 17 12:34:56 iPhone SpringBoard[58] <Notice>: lock".to_string(),
        );

        assert_eq!(
            format_parsed_entry(&entry),
            "Mar 17 12:34:56 iPhone SpringBoard[58] Notice: lock"
        );
    }

    #[test]
    fn format_parsed_entry_reports_parse_failures() {
        let entry =
            ios_core::syslog::LogEntry::parse("totally unstructured syslog payload".to_string());

        let rendered = format_parsed_entry(&entry);
        assert!(rendered.contains("parse_failed"));
        assert!(rendered.contains("totally unstructured syslog payload"));
    }

    #[test]
    fn parses_syslog_sandbox_subcommand_flags() {
        let cmd = TestCli::parse_from([
            "syslog",
            "sandbox",
            "--process-name",
            "centaurid",
            "--pid",
            "972",
            "--count",
            "2",
            "--timeout",
            "10",
        ]);
        match cmd.command.sub {
            Some(SyslogSub::Sandbox(args)) => {
                assert_eq!(args.process.as_deref(), Some("centaurid"));
                assert_eq!(args.pid, Some(972));
                assert_eq!(args.count, Some(2));
                assert_eq!(args.timeout, Some(10));
            }
            None => panic!("expected sandbox subcommand"),
        }
    }

    #[test]
    fn parses_and_resolves_sandbox_syscall_unix_mach_and_mig_ids() {
        let mig = parse_sandbox_violation("Autobox: dasd(87) deny(1) syscall-mig 133").unwrap();
        assert_eq!(mig.policy, "Autobox");
        assert_eq!(mig.process, "dasd");
        assert_eq!(mig.pid, 87);
        assert_eq!(mig.decision, "deny(1)");
        assert_eq!(mig.operation, "syscall-mig");
        assert_eq!(mig.argument.as_deref(), Some("133"));
        assert_eq!(mig.duplicates, 0);
        assert_eq!(
            mig.argument_name,
            Some("io_service_get_matching_services_bin")
        );
        assert_eq!(
            render_sandbox_violation("2024-01-01 00:00:00", &mig, false).unwrap(),
            "2024-01-01 00:00:00 Autobox: dasd(87) deny(1) syscall-mig 133 (io_service_get_matching_services_bin)\n"
        );
        let json_line = render_sandbox_violation("2024-01-01T00:00:00", &mig, true).unwrap();
        let json_val: serde_json::Value = serde_json::from_str(json_line.trim_end()).unwrap();
        assert_eq!(
            json_val,
            serde_json::json!({
                "timestamp": "2024-01-01T00:00:00",
                "policy": "Autobox",
                "process": "dasd",
                "pid": 87,
                "decision": "deny(1)",
                "operation": "syscall-mig",
                "argument": "133",
                "duplicates": 0,
                "argument_name": "io_service_get_matching_services_bin",
            })
        );

        let unix = parse_sandbox_violation(
            "2 duplicate reports for Protobox: centaurid(972) deny(1) syscall-unix 494",
        )
        .unwrap();
        assert_eq!(unix.duplicates, 2);
        assert_eq!(unix.argument_name, Some("SYS_persona"));
        assert_eq!(
            render_sandbox_violation("2024-01-01 00:00:00", &unix, false).unwrap(),
            "2024-01-01 00:00:00 2 duplicate reports for Protobox: centaurid(972) deny(1) syscall-unix 494 (SYS_persona)\n"
        );

        let mach_neg =
            parse_sandbox_violation("Sandbox: helper(12) deny(1) syscall-mach -45").unwrap();
        assert_eq!(mach_neg.argument_name, Some("task_for_pid"));
        let mach_pos =
            parse_sandbox_violation("Sandbox: helper(12) deny(1) syscall-mach 47").unwrap();
        assert_eq!(mach_pos.argument_name, Some("mach_msg2_trap"));

        let unknown =
            parse_sandbox_violation("Sandbox: helper(12) deny(1) syscall-mig 99999").unwrap();
        assert_eq!(unknown.argument.as_deref(), Some("99999"));
        assert_eq!(unknown.argument_name, None);

        assert!(
            parse_sandbox_violation("/usr/libexec/centaurid[972] ==> (apply-protobox)").is_none()
        );

        assert!(matches_sandbox_filters(&unix, Some(972), Some("centaurid")));
        assert!(!matches_sandbox_filters(
            &unix,
            Some(973),
            Some("centaurid")
        ));
        assert!(!matches_sandbox_filters(&unix, Some(972), Some("other")));
    }
}
