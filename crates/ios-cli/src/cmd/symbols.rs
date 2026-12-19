use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ios_core::TunMode;
use ios_core::{connect, ConnectOptions};

#[derive(clap::Args)]
pub struct SymbolsCmd {
    #[command(subcommand)]
    sub: SymbolsSub,
}

#[derive(clap::Subcommand)]
enum SymbolsSub {
    /// List symbol files exposed by the device
    List,
    /// Download a symbol file by index
    Pull {
        index: u32,
        output: PathBuf,
        #[arg(long, help = "Maximum number of bytes to copy for probing")]
        max_bytes: Option<u64>,
    },
    /// Download all symbol files into a directory
    Download {
        #[arg(
            help = "Optional destination directory (defaults to ~/.ios-rs/symbols/<version>-<build>)"
        )]
        output_dir: Option<PathBuf>,
        #[arg(
            long = "out",
            help = "Destination directory (alternative to positional argument)"
        )]
        out: Option<PathBuf>,
        #[arg(
            long,
            help = "Re-download files even when local byte size matches remote size"
        )]
        force: bool,
    },
}

impl SymbolsCmd {
    pub async fn run(self, udid: Option<String>, json: bool) -> Result<()> {
        let udid = udid.ok_or_else(|| anyhow::anyhow!("--udid required for symbols"))?;
        let probe = connect(
            &udid,
            ConnectOptions {
                tun_mode: TunMode::Userspace,
                pair_record_path: None,
                skip_tunnel: true,
            },
        )
        .await?;
        let version = probe.product_version().await?;
        let version_str = format!("{}.{}", version.major, version.minor);
        let version_display = if version.patch > 0 {
            format!("{version_str}.{}", version.patch)
        } else {
            version_str
        };
        let build_version = probe
            .lockdown_get_value(Some("BuildVersion"))
            .await
            .ok()
            .and_then(|v| v.as_string().map(ToOwned::to_owned));
        drop(probe);

        if version.major >= 17 {
            self.run_remote(&udid, &version_display, build_version.as_deref(), json)
                .await
        } else {
            self.run_legacy(&udid, &version_display, build_version.as_deref(), json)
                .await
        }
    }

    async fn run_legacy(
        self,
        udid: &str,
        version: &str,
        build: Option<&str>,
        json: bool,
    ) -> Result<()> {
        let device = connect(
            udid,
            ConnectOptions {
                tun_mode: TunMode::Userspace,
                pair_record_path: None,
                skip_tunnel: true,
            },
        )
        .await?;
        let stream = device
            .connect_service(ios_core::fetchsymbols::SERVICE_NAME)
            .await?;
        let mut client = ios_core::fetchsymbols::FetchSymbolsClient::new(stream);
        match self.sub {
            SymbolsSub::List => render_list(client.list_files().await?, json),
            SymbolsSub::Pull {
                index,
                output,
                max_bytes,
            } => {
                let file = create_output(&output).await?;
                let bytes = client.download(index, file, max_bytes).await?;
                render_pull(index, &output, bytes, max_bytes.is_some(), json)
            }
            SymbolsSub::Download {
                output_dir,
                out,
                force: _,
            } => {
                let target_dir = resolve_download_dir(output_dir, out, version, build)?;
                tokio::fs::create_dir_all(&target_dir)
                    .await
                    .with_context(|| format!("failed to create {}", target_dir.display()))?;
                let files = client.list_files().await?;
                drop(client);
                let mut downloaded = std::collections::HashSet::<PathBuf>::new();
                let mut total = 0u64;
                for (index, remote_path) in files.iter().enumerate() {
                    let output =
                        ios_core::fetchsymbols::remote_symbol_output_path(&target_dir, remote_path);
                    if downloaded.insert(output.clone()) {
                        let _ = tokio::fs::remove_file(&output).await;
                    }
                    let file = open_append(&output).await?;
                    let stream = device
                        .connect_service(ios_core::fetchsymbols::SERVICE_NAME)
                        .await?;
                    let mut client = ios_core::fetchsymbols::FetchSymbolsClient::new(stream);
                    total += client.download(index as u32, file, None).await?;
                }
                render_download(&target_dir, files.len(), 0, total, json)
            }
        }
    }

    async fn run_remote(
        self,
        udid: &str,
        version: &str,
        build: Option<&str>,
        json: bool,
    ) -> Result<()> {
        let device = connect(
            udid,
            ConnectOptions {
                tun_mode: TunMode::Userspace,
                pair_record_path: None,
                skip_tunnel: false,
            },
        )
        .await?;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let stream = device
            .connect_rsd_service(ios_core::fetchsymbols::REMOTE_SERVICE_NAME)
            .await?;
        let mut client = connect_remote_client(stream).await?;
        match self.sub {
            SymbolsSub::List => {
                let files = client
                    .list_files()
                    .await?
                    .into_iter()
                    .map(|file| file.path)
                    .collect();
                render_list(files, json)
            }
            SymbolsSub::Pull {
                index,
                output,
                max_bytes,
            } => {
                let file = create_output(&output).await?;
                let bytes = client.download(index, file, max_bytes).await?;
                render_pull(index, &output, bytes, max_bytes.is_some(), json)
            }
            SymbolsSub::Download {
                output_dir,
                out,
                force,
            } => {
                let target_dir = resolve_download_dir(output_dir, out, version, build)?;
                tokio::fs::create_dir_all(&target_dir)
                    .await
                    .with_context(|| format!("failed to create {}", target_dir.display()))?;
                let files = client.list_files().await?;
                let mut total = 0u64;
                let mut downloaded_count = 0usize;
                let mut skipped_count = 0usize;
                for (index, remote_file) in files.iter().enumerate() {
                    let output = ios_core::fetchsymbols::remote_symbol_output_path(
                        &target_dir,
                        &remote_file.path,
                    );
                    if should_skip_existing_file(&output, remote_file.size, force) {
                        skipped_count += 1;
                        continue;
                    }
                    let file = create_output(&output).await?;
                    total += client
                        .download_known(index as u32, remote_file, file, None)
                        .await?;
                    downloaded_count += 1;
                }
                render_download(&target_dir, downloaded_count, skipped_count, total, json)
            }
        }
    }
}

fn resolve_download_dir(
    positional: Option<PathBuf>,
    out_flag: Option<PathBuf>,
    version: &str,
    build: Option<&str>,
) -> Result<PathBuf> {
    if positional.is_some() && out_flag.is_some() {
        return Err(crate::output::input_decision(
            "pass either a positional output directory or --out, not both",
        ));
    }
    if let Some(dir) = positional.or(out_flag) {
        return Ok(dir);
    }
    let home = resolve_home_dir().ok_or_else(|| {
        crate::output::input_decision(
            "could not determine home directory (USERPROFILE/HOME); pass --out <DIR>",
        )
    })?;
    default_symbols_dir(&home, version, build)
}

fn resolve_home_dir() -> Option<PathBuf> {
    let userprofile = std::env::var("USERPROFILE").ok();
    let home = std::env::var("HOME").ok();
    resolve_home_dir_from(userprofile.as_deref(), home.as_deref())
}

fn resolve_home_dir_from(userprofile: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    #[cfg(windows)]
    let candidates = [userprofile, home];
    #[cfg(not(windows))]
    let candidates = [home, userprofile];

    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn default_symbols_dir(home: &Path, version: &str, build: Option<&str>) -> Result<PathBuf> {
    let version = sanitize_dir_segment(version, "product version")?;
    let folder = match build.map(str::trim).filter(|b| !b.is_empty()) {
        Some(build) => format!(
            "{version}-{}",
            sanitize_dir_segment(build, "build version")?
        ),
        None => version,
    };
    Ok(home.join(".ios-rs").join("symbols").join(folder))
}

fn sanitize_dir_segment(raw: &str, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['/', '\\', '\0'])
    {
        return Err(crate::output::input_message(
            "invalid default symbols directory",
            format!("invalid {label} for default symbols directory"),
        ));
    }
    Ok(trimmed.to_string())
}

fn should_skip_existing_file(path: &Path, remote_size: u64, force: bool) -> bool {
    if force {
        return false;
    }
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() == remote_size)
}

async fn connect_remote_client<S>(
    stream: S,
) -> Result<ios_core::fetchsymbols::RemoteFetchSymbolsClient<S>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    ios_core::fetchsymbols::RemoteFetchSymbolsClient::connect(stream)
        .await
        .context("connect remote symbols")
}

/// Open the download sink without blocking the runtime.
///
/// The download itself streams into a `std::io::Write`, which is the sink type
/// `fetchsymbols` takes.
async fn create_output(output: &Path) -> Result<std::fs::File> {
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
    }
    let file = tokio::fs::File::create(output)
        .await
        .with_context(|| format!("failed to create {}", output.display()))?;
    Ok(file.into_std().await)
}

/// Same as [`create_output`], but appends so a symbol file split across several
/// remote entries accumulates instead of being truncated each time.
async fn open_append(output: &Path) -> Result<std::fs::File> {
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
    }
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(output)
        .await
        .with_context(|| format!("failed to open {}", output.display()))?;
    Ok(file.into_std().await)
}

fn render_list(files: Vec<String>, json: bool) -> Result<()> {
    if json {
        crate::output::outln!("{}", serde_json::to_string_pretty(&files)?);
    } else {
        for (index, path) in files.iter().enumerate() {
            crate::output::outln!("[{index}] {path}");
        }
    }
    Ok(())
}

fn render_pull(index: u32, output: &Path, bytes: u64, truncated: bool, json: bool) -> Result<()> {
    if json {
        crate::output::outln!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "index": index,
                "output": output.display().to_string(),
                "bytes": bytes,
                "truncated": truncated,
            }))?
        );
    } else {
        crate::output::outln!(
            "Downloaded {bytes} bytes from symbol index {index} to {}",
            output.display()
        );
    }
    Ok(())
}

fn render_download(
    output_dir: &Path,
    files: usize,
    skipped: usize,
    bytes: u64,
    json: bool,
) -> Result<()> {
    if json {
        crate::output::outln!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "output_dir": output_dir.display().to_string(),
                "files": files,
                "skipped": skipped,
                "bytes": bytes,
            }))?
        );
    } else if skipped > 0 {
        crate::output::outln!(
            "Downloaded {files} symbol files ({bytes} bytes, skipped {skipped} up-to-date) to {}",
            output_dir.display()
        );
    } else {
        crate::output::outln!(
            "Downloaded {files} symbol files ({bytes} bytes) to {}",
            output_dir.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[tokio::test]
    async fn remote_connect_keeps_actual_core_h2_source_and_safe_failure_envelope() {
        let (stream, peer) = tokio::io::duplex(64);
        drop(peer);
        let error = connect_remote_client(stream)
            .await
            .err()
            .expect("closed stream accepted");
        assert!(error
            .chain()
            .any(|source| source.is::<ios_core::fetchsymbols::FetchSymbolsError>()));
        let native = error
            .chain()
            .filter_map(|source| source.downcast_ref::<std::io::Error>())
            .last()
            .expect("native transport source lost");
        assert_eq!(native.kind(), std::io::ErrorKind::BrokenPipe);
        let message = crate::output::operation_failure_message(
            crate::output::ErrorFormat::Json,
            "symbols",
            &error,
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_str(&message).unwrap();
        assert_eq!(json["error"]["class"], "disconnected");
        assert_eq!(json["error"]["phase"], "symbols");
        assert_eq!(json["error"]["exit_code"], 1);
        assert_eq!(json["error"]["effects"], "unknown");
    }

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: SymbolsSub,
    }

    #[test]
    fn parses_symbols_list_subcommand() {
        let parsed = TestCli::try_parse_from(["symbols", "list"]);
        assert!(parsed.is_ok(), "symbols list should parse");
    }

    #[test]
    fn parses_symbols_pull_subcommand() {
        let parsed = TestCli::try_parse_from([
            "symbols",
            "pull",
            "1",
            "ios-rs-tmp/dyld_shared_cache",
            "--max-bytes",
            "1024",
        ]);
        assert!(parsed.is_ok(), "symbols pull should parse");
    }

    #[test]
    fn parses_symbols_download_subcommand() {
        let parsed = TestCli::try_parse_from(["symbols", "download", "ios-rs-tmp/Symbols"]);
        assert!(parsed.is_ok(), "symbols download should parse");

        let default_dir = TestCli::try_parse_from(["symbols", "download"]).unwrap();
        assert!(matches!(
            default_dir.command,
            SymbolsSub::Download {
                output_dir: None,
                out: None,
                force: false,
            }
        ));

        let with_flags =
            TestCli::try_parse_from(["symbols", "download", "--out", "out-dir", "--force"])
                .unwrap();
        assert!(matches!(
            with_flags.command,
            SymbolsSub::Download {
                output_dir: None,
                out: Some(_),
                force: true,
            }
        ));
    }

    #[test]
    fn default_symbols_dir_and_home_resolution_handle_windows_and_unix() {
        assert_eq!(
            default_symbols_dir(Path::new("home"), "18.2", Some("22C150")).unwrap(),
            PathBuf::from("home")
                .join(".ios-rs")
                .join("symbols")
                .join("18.2-22C150")
        );
        assert_eq!(
            default_symbols_dir(Path::new("home"), "18.2", None).unwrap(),
            PathBuf::from("home")
                .join(".ios-rs")
                .join("symbols")
                .join("18.2")
        );
        assert!(default_symbols_dir(Path::new("home"), "../bad", Some("22C150")).is_err());
        assert!(default_symbols_dir(Path::new("home"), "18.2", Some("a/b")).is_err());
        assert!(resolve_download_dir(
            Some(PathBuf::from("a")),
            Some(PathBuf::from("b")),
            "18.2",
            Some("22C150"),
        )
        .is_err());
        assert_eq!(
            resolve_home_dir_from(Some("C:\\Users\\demo"), None),
            Some(PathBuf::from("C:\\Users\\demo"))
        );
        assert_eq!(
            resolve_home_dir_from(None, Some("/home/demo")),
            Some(PathBuf::from("/home/demo"))
        );
    }

    #[test]
    fn should_skip_existing_file_matches_remote_size_unless_forced() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ios-symbols-skip-{}-{nonce}.bin",
            std::process::id()
        ));
        std::fs::write(&path, b"123456").unwrap();

        assert!(should_skip_existing_file(&path, 6, false));
        assert!(!should_skip_existing_file(&path, 7, false));
        assert!(!should_skip_existing_file(&path, 6, true));
        assert!(!should_skip_existing_file(
            &path.with_extension("missing"),
            6,
            false
        ));

        std::fs::remove_file(&path).unwrap();
    }
}
