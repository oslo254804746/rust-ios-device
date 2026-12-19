use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use anyhow::{Context, Result};
use ios_core::crashreport::{
    prepare_reports, CRASHREPORT_COPY_MOBILE_SERVICE, CRASHREPORT_MOVER_SERVICE,
};
use serde::Serialize;
use serde_json::json;
use tokio::fs;
use tokio::io::AsyncWriteExt;

mod webdav;

#[derive(clap::Args)]
pub struct FileCmd {
    #[arg(
        long,
        conflicts_with_all = ["app", "crash"],
        help = "Use iOS 17+ CoreDevice fileservice for file access"
    )]
    coredevice: bool,
    #[arg(
        long,
        conflicts_with = "crash",
        help = "Open the app container via House Arrest instead of com.apple.afc"
    )]
    app: Option<String>,
    #[arg(
        long,
        requires = "app",
        conflicts_with = "crash",
        help = "Use House Arrest VendDocuments instead of VendContainer"
    )]
    documents: bool,
    #[arg(
        long,
        conflicts_with = "app",
        help = "Open crash logs via crashreportcopymobile instead of com.apple.afc"
    )]
    crash: bool,
    #[arg(
        long,
        requires = "coredevice",
        default_value = "app-data-container",
        value_enum,
        help = "CoreDevice fileservice domain"
    )]
    domain: CoreDeviceFileDomain,
    #[arg(
        long,
        requires = "coredevice",
        help = "CoreDevice domain identifier, usually an app bundle ID"
    )]
    identifier: Option<String>,
    #[command(subcommand)]
    sub: FileSub,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum CoreDeviceFileDomain {
    AppDataContainer,
    AppGroupDataContainer,
    Temporary,
    RootStaging,
    SystemCrashLogs,
}

impl From<CoreDeviceFileDomain> for ios_core::fileservice::Domain {
    fn from(value: CoreDeviceFileDomain) -> Self {
        match value {
            CoreDeviceFileDomain::AppDataContainer => {
                ios_core::fileservice::Domain::AppDataContainer
            }
            CoreDeviceFileDomain::AppGroupDataContainer => {
                ios_core::fileservice::Domain::AppGroupDataContainer
            }
            CoreDeviceFileDomain::Temporary => ios_core::fileservice::Domain::Temporary,
            CoreDeviceFileDomain::RootStaging => ios_core::fileservice::Domain::RootStaging,
            CoreDeviceFileDomain::SystemCrashLogs => ios_core::fileservice::Domain::SystemCrashLogs,
        }
    }
}

#[derive(clap::Subcommand)]
enum FileSub {
    /// List directory contents
    Ls {
        #[arg(default_value = "/")]
        path: String,
        #[arg(short, long, help = "Show detailed info")]
        long: bool,
    },
    /// Download a file or directory from the device
    Pull {
        #[arg(help = "Remote path on device")]
        remote: String,
        #[arg(help = "Local destination path")]
        local: String,
        #[arg(long, help = "Overwrite the local destination if it already exists")]
        force: bool,
        #[arg(
            short,
            long,
            help = "Download directories recursively (remote directories are also auto-detected on AFC)"
        )]
        recursive: bool,
        #[arg(
            short = 'i',
            long,
            help = "Continue downloading remaining entries if an error occurs during recursive pull"
        )]
        ignore_errors: bool,
    },
    /// Upload a file to the device
    Push {
        #[arg(help = "Local source path")]
        local: String,
        #[arg(help = "Remote destination path on device")]
        remote: String,
    },
    /// Remove a file or directory from the device
    Rm {
        #[arg(help = "Remote path to remove")]
        path: String,
        #[arg(short, long, help = "Remove directory and contents recursively")]
        recursive: bool,
    },
    /// Create a directory on the device
    Mkdir { path: String },
    /// Rename or move a file or directory on the device
    Mv {
        #[arg(help = "Existing remote path")]
        from: String,
        #[arg(help = "New remote path")]
        to: String,
    },
    /// Show AFC filesystem/device metadata
    DeviceInfo,
    /// Show file/directory info
    Stat { path: String },
    /// Show AFC connection info attributes (GetConnectionInfo)
    ConnectionInfo,
    /// Compute SHA-1 file hash or byte-range hash on the device (GetFileHash / GetFileHashWithRange)
    Hash {
        path: String,
        #[arg(long)]
        offset: Option<u64>,
        #[arg(long)]
        length: Option<u64>,
    },
    /// Positional read at an explicit offset (FileRefReadWithOffset / pread + FileRefTell)
    Pread {
        path: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long)]
        length: u64,
    },
    /// Positional write at an explicit offset (FileRefWriteWithOffset / pwrite + FileRefTell)
    Pwrite {
        path: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long)]
        data: String,
    },
    /// Truncate or extend a file (TruncateFile or FileRefSetFileSize with --by-fd)
    Truncate {
        path: String,
        #[arg(long)]
        size: u64,
        #[arg(long)]
        by_fd: bool,
    },
    /// Set file modification time in nanoseconds since epoch (SetFileTime)
    SetTime {
        path: String,
        #[arg(long)]
        mtime_ns: u64,
    },
    /// Compute recursive size and block count of directory contents (GetSizeOfPathContents)
    DirSize { path: String },
    /// Show a recursive tree view
    Tree {
        #[arg(default_value = "/")]
        path: String,
        #[arg(long, help = "Maximum directory depth to traverse (0 shows only root)")]
        depth: Option<usize>,
    },
    /// Serve the AFC filesystem over a local loopback WebDAV server
    Webdav(webdav::WebdavArgs),
}

impl FileCmd {
    #[cfg(test)]
    pub(crate) fn test_ls_command(coredevice: bool) -> Self {
        Self {
            coredevice,
            app: None,
            documents: false,
            crash: false,
            domain: if coredevice {
                CoreDeviceFileDomain::Temporary
            } else {
                CoreDeviceFileDomain::AppDataContainer
            },
            identifier: None,
            sub: FileSub::Ls {
                path: "/".into(),
                long: false,
            },
        }
    }

    pub fn run(
        self,
        udid: Option<String>,
        json_output: bool,
    ) -> Pin<Box<dyn Future<Output = Result<()>>>> {
        let Some(udid) = udid else {
            return Box::pin(std::future::ready(Err(anyhow::anyhow!(
                "--udid required for file commands"
            ))));
        };

        if self.coredevice {
            return Box::pin(async move {
                validate_coredevice_file_args(&self)?;
                ensure_coredevice_fileservice_supported(&udid).await?;
                self.run_coredevice(&udid, json_output).await
            });
        }

        self.run_afc(udid, json_output)
    }

    fn run_afc(self, udid: String, json_output: bool) -> Pin<Box<dyn Future<Output = Result<()>>>> {
        Box::pin(async move {
            let (prepared_webdav, sub) = match self.sub {
                FileSub::Webdav(args) => (Some(webdav::prepare(args).await?), None),
                other => (None, Some(other)),
            };
            let service = if self.crash {
                CRASHREPORT_MOVER_SERVICE
            } else if self.app.is_some() {
                ios_core::afc::house_arrest::SERVICE_NAME
            } else {
                "com.apple.afc"
            };
            let (device, stream) = crate::cmd::connect::connect_lockdown_service(
                &udid,
                service,
                std::time::Duration::from_secs(30),
            )
            .await?;
            let mut afc = if self.crash {
                let mut mover = stream;
                tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    prepare_reports(&mut mover),
                )
                .await
                .context("crash mover setup deadline")??;
                let stream = device
                    .connect_service_with_timeout(
                        CRASHREPORT_COPY_MOBILE_SERVICE,
                        std::time::Duration::from_secs(30),
                    )
                    .await?;
                ios_core::afc::AfcClient::new(stream)
            } else if let Some(bundle_id) = self.app.as_deref() {
                let house_arrest = ios_core::afc::house_arrest::HouseArrestClient::new(stream)
                    .with_operation_timeout(Some(std::time::Duration::from_secs(30)));
                if self.documents {
                    house_arrest.vend_documents(bundle_id).await?
                } else {
                    house_arrest.vend_container(bundle_id).await?
                }
            } else {
                ios_core::afc::AfcClient::new(stream)
            };
            afc.set_request_timeout(Some(std::time::Duration::from_secs(30)));

            let Some(sub) = sub else {
                let prepared = prepared_webdav.expect("webdav args prepared before connect");
                return Box::pin(webdav::run(afc, udid, prepared)).await;
            };

            match sub {
                FileSub::Ls { path, long } => {
                    let entries = afc.list_dir(&path).await?;
                    if json_output {
                        if long {
                            let mut list = Vec::with_capacity(entries.len());
                            for name in &entries {
                                let full = join_device_path(&path, name);
                                match afc.stat_info(&full).await {
                                    Ok(info) => {
                                        list.push(file_info_to_json(name, &full, Some(&info)))
                                    }
                                    Err(_) => list.push(file_info_to_json(name, &full, None)),
                                }
                            }
                            crate::output::outln!("{}", serde_json::to_string_pretty(&list)?);
                        } else {
                            let list: Vec<_> = entries
                            .iter()
                            .map(|name| json!({ "name": name, "path": join_device_path(&path, name) }))
                            .collect();
                            crate::output::outln!("{}", serde_json::to_string_pretty(&list)?);
                        }
                    } else if long {
                        for name in &entries {
                            let full = join_device_path(&path, name);
                            match afc.stat_info(&full).await {
                                Ok(info) => {
                                    let kind = info.file_type.as_deref().unwrap_or("?");
                                    let size = info.size.map(|n| n.to_string()).unwrap_or_default();
                                    crate::output::outln!("{:<10} {:>12}  {name}", kind, size);
                                }
                                Err(_) => crate::output::outln!("?              {name}"),
                            }
                        }
                    } else {
                        for name in &entries {
                            crate::output::outln!("{name}");
                        }
                    }
                }
                FileSub::Pull {
                    remote,
                    local,
                    force,
                    recursive,
                    ignore_errors,
                } => {
                    pull_afc_entry(
                        &mut afc,
                        &remote,
                        Path::new(&local),
                        force,
                        recursive,
                        ignore_errors,
                    )
                    .await?;
                }
                FileSub::Push { local, remote } => {
                    crate::output::write_error_line(format_args!(
                        "Uploading {} → {}",
                        ios_core::redaction::diagnostic_id(&local),
                        ios_core::redaction::diagnostic_id(&remote)
                    ))?;
                    let data = fs::read(&local).await?;
                    let len = data.len();
                    afc.write_file(&remote, &data).await?;
                    crate::output::write_error_line(format_args!("Done ({len} bytes)"))?;
                }
                FileSub::Rm { path, recursive } => {
                    if recursive {
                        afc.remove_all(&path).await?;
                    } else {
                        afc.remove(&path).await?;
                    }
                    crate::output::write_error_line(format_args!(
                        "Removed {}",
                        ios_core::redaction::diagnostic_id(&path)
                    ))?;
                }
                FileSub::Mkdir { path } => {
                    afc.make_dir(&path).await?;
                    crate::output::write_error_line(format_args!(
                        "Created {}",
                        ios_core::redaction::diagnostic_id(&path)
                    ))?;
                }
                FileSub::Mv { from, to } => {
                    afc.rename(&from, &to).await?;
                    crate::output::write_error_line(format_args!(
                        "Moved {} -> {}",
                        ios_core::redaction::diagnostic_id(&from),
                        ios_core::redaction::diagnostic_id(&to)
                    ))?;
                }
                FileSub::DeviceInfo => {
                    let info = afc.device_info().await?;
                    if json_output {
                        crate::output::outln!(
                            "{}",
                            serde_json::to_string_pretty(&afc_device_info_to_json(&info))?
                        );
                    } else {
                        for line in afc_device_info_lines(&info) {
                            crate::output::outln!("{line}");
                        }
                    }
                }
                FileSub::Stat { path } => {
                    let info = afc.stat_info(&path).await?;
                    if json_output {
                        crate::output::outln!(
                            "{}",
                            serde_json::to_string_pretty(&file_info_to_json(
                                path.rsplit('/').next().unwrap_or(&path),
                                &path,
                                Some(&info),
                            ))?
                        );
                    } else {
                        for (k, v) in &info.raw {
                            if k == "st_mode" {
                                continue;
                            }
                            crate::output::outln!("{k}: {v}");
                        }
                        if let Some(mode) = info.mode {
                            crate::output::outln!("st_mode: {mode:#o}");
                        }
                    }
                }
                FileSub::ConnectionInfo => {
                    let info = afc.get_connection_info().await?;
                    crate::output::outln!("{}", serde_json::to_string_pretty(&info)?);
                }
                FileSub::Hash {
                    path,
                    offset,
                    length,
                } => {
                    let digest = match (offset, length) {
                        (Some(start), Some(len)) => {
                            afc.get_file_hash_with_range(&path, start, len).await?
                        }
                        (None, None) => afc.get_file_hash(&path).await?,
                        _ => anyhow::bail!("--offset and --length must be provided together"),
                    };
                    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                    crate::output::outln!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "path": path,
                            "offset": offset,
                            "length": length,
                            "sha1": hex,
                            "bytes": digest.len(),
                        }))?
                    );
                }
                FileSub::Pread {
                    path,
                    offset,
                    length,
                } => {
                    let fd = afc.open_file(&path, 1).await?;
                    let data = afc.pread(fd, length, offset).await;
                    let tell = afc.file_tell(fd).await;
                    let close = afc.close_file(fd).await;
                    let data = data?;
                    let tell = tell?;
                    close?;
                    crate::output::outln!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "path": path,
                            "offset": offset,
                            "requested": length,
                            "read_bytes": data.len(),
                            "utf8": String::from_utf8_lossy(&data),
                            "file_tell": tell,
                        }))?
                    );
                }
                FileSub::Pwrite { path, offset, data } => {
                    let fd = afc.open_file(&path, 2).await?;
                    let write_res = afc.pwrite(fd, data.as_bytes(), offset).await;
                    let tell = afc.file_tell(fd).await;
                    let close = afc.close_file(fd).await;
                    write_res?;
                    let tell = tell?;
                    close?;
                    crate::output::outln!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "path": path,
                            "offset": offset,
                            "written_bytes": data.len(),
                            "file_tell": tell,
                        }))?
                    );
                }
                FileSub::Truncate { path, size, by_fd } => {
                    if by_fd {
                        let fd = afc.open_file(&path, 2).await?;
                        let res = afc.file_set_size(fd, size).await;
                        let close = afc.close_file(fd).await;
                        res?;
                        close?;
                    } else {
                        afc.truncate_path(&path, size).await?;
                    }
                    let st = afc.stat_info(&path).await?;
                    crate::output::outln!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "path": path,
                            "requested_size": size,
                            "by_fd": by_fd,
                            "actual_size": st.size,
                        }))?
                    );
                }
                FileSub::SetTime { path, mtime_ns } => {
                    afc.set_file_time(&path, mtime_ns).await?;
                    let st = afc.stat_info(&path).await?;
                    crate::output::outln!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "path": path,
                            "requested_mtime_ns": mtime_ns,
                            "st_mtime": st.raw.get("st_mtime"),
                        }))?
                    );
                }
                FileSub::DirSize { path } => {
                    let counts = afc.get_size_of_path_contents(&path).await?;
                    crate::output::outln!("{}", serde_json::to_string_pretty(&counts)?);
                }
                FileSub::Tree { path, depth } => {
                    let tree = build_file_tree(&mut afc, &path, depth).await?;
                    if json_output {
                        crate::output::outln!("{}", serde_json::to_string_pretty(&tree)?);
                    } else {
                        crate::output::out!("{}", render_tree(&tree));
                    }
                }
                FileSub::Webdav(_) => unreachable!("handled above"),
            }
            Ok(())
        })
    }

    fn run_coredevice<'a>(
        self,
        udid: &'a str,
        json_output: bool,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        self.run_coredevice_inner(udid, json_output)
    }

    fn run_coredevice_inner<'a>(
        self,
        udid: &'a str,
        json_output: bool,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        Box::pin(async move {
            validate_coredevice_file_args(&self)?;

            let domain = self.domain;
            let identifier = self.identifier.unwrap_or_default();
            let sub = self.sub;
            let device = connect_coredevice_file_device(udid).await?;
            ensure_coredevice_rsd_service_available(
                device.rsd(),
                ios_core::fileservice::CONTROL_SERVICE_NAME,
            )?;
            ensure_coredevice_fileservice_subcommand_supported(device.rsd(), &sub)?;
            let mut fileservice =
                open_coredevice_file_session(&device, domain, &identifier).await?;
            let result =
                run_coredevice_subcommand(&device, &mut fileservice, sub, json_output).await;
            drop(fileservice);
            // Allow the userspace TCP stack to transmit the TCP FIN for the XPC session
            // before tearing down the ephemeral userspace tunnel; otherwise dtfileserviced
            // keeps the orphaned session open and blocks subsequent sessions.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            drop(device);
            result?;

            Ok(())
        })
    }
}

/// Refuse to replace an existing local file unless the caller passed `--force`.
///
/// Every command that saves device data to disk routes through this so `file
/// pull`, `screenshot`, `provisioning export` and `crash pull` all fail with
/// the same sentence instead of quietly destroying the previous download.
pub(crate) fn ensure_local_overwrite_allowed(path: &Path, force: bool) -> Result<()> {
    // `Path::exists()` follows symlinks and reports false for a dangling
    // symlink. Inspect the directory entry itself so an output path cannot
    // silently replace a pre-existing (possibly attacker-created) link unless
    // the caller explicitly opts into replacement with `--force`.
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if local_path_entry_missing(&error) => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    crate::output::require_force(
        force,
        &format!("overwrite {}", path.display()),
        "the existing local file would be replaced",
    )
}

// `ErrorKind::NotADirectory` is not available on the repository's MSRV yet.
// Keep the equivalent errno fallback local and platform-specific so a path
// below a regular file is treated like a fresh destination without requiring a
// newer compiler or an extra libc dependency.
fn local_path_entry_missing(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::NotFound {
        return true;
    }
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(20) // ENOTDIR
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(267) // ERROR_DIRECTORY
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Write device bytes with a private temporary file and atomic replacement.
///
/// This is used by file pulls and image commands. The temporary is always 0600;
/// the destination is replaced only after the complete payload is flushed.
pub(crate) async fn write_local_bytes_atomic(path: &Path, data: &[u8], force: bool) -> Result<()> {
    let mut output = LocalOutput::create(path, force).await?;
    output.file.write_all(data).await?;
    output.commit().await
}

/// Owns the temporary entry even if a transfer future is dropped. The Tokio
/// file is declared first so its handle drops before the cleanup guard.
struct LocalOutput {
    file: fs::File,
    temporary: LocalTemporary,
    destination: PathBuf,
    force: bool,
}

struct LocalTemporary {
    path: PathBuf,
    armed: bool,
}

impl Drop for LocalTemporary {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Err(error) = std::fs::remove_file(&self.path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(kind = ?error.kind(), "temporary output cleanup failed");
            }
        }
    }
}

impl LocalOutput {
    async fn create(path: &Path, force: bool) -> Result<Self> {
        let destination = path.to_owned();
        let (file, temporary) = tokio::task::spawn_blocking(move || {
            ensure_local_overwrite_allowed(&destination, force)?;
            destination
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("output path must name a file"))?;
            let parent = destination
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            // Do not extend the user's filename: a valid 255-byte component
            // must not fail just because staging appends a suffix to it.
            for _ in 0..16 {
                let temporary = parent.join(format!(".ios-image-{}.tmp", uuid::Uuid::new_v4()));
                let mut options = std::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                match options.open(&temporary) {
                    Ok(file) => {
                        return Ok::<_, anyhow::Error>((
                            file,
                            LocalTemporary {
                                path: temporary,
                                armed: true,
                            },
                        ))
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            Err(anyhow::anyhow!(
                "could not allocate a unique temporary output path"
            ))
        })
        .await??;
        Ok(Self {
            file: fs::File::from_std(file),
            temporary,
            destination: path.to_owned(),
            force,
        })
    }

    async fn commit(mut self) -> Result<()> {
        self.file.flush().await?;
        self.file.sync_all().await?;
        drop(self.file);
        // The worker owns the guard once publication starts. Dropping the
        // awaiting future cannot delete its source while a move is pending.
        // A started filesystem commit cannot be rolled back by cancellation.
        tokio::task::spawn_blocking(move || {
            let mut temporary = self.temporary;
            if self.force {
                replace_local_file(&temporary.path, &self.destination)?;
            } else {
                // Unlike precheck + rename, hard-link creation cannot overwrite
                // a destination created concurrently after the precheck. A
                // filesystem without hard links fails explicitly.
                std::fs::hard_link(&temporary.path, &self.destination)?;
                std::fs::remove_file(&temporary.path)?;
            }
            temporary.armed = false;
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }
}

fn replace_local_file(temporary: &Path, destination: &Path) -> Result<()> {
    // Refuse symlinks and non-files before replacing.  The replacement itself
    // is MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH) via the shared helper:
    // ReplaceFileW was evaluated and removed because its
    // ERROR_UNABLE_TO_MOVE_REPLACEMENT (1176/1177) states delete the old
    // destination while the replacement remains at the temporary path when no
    // backup file is supplied, which would have turned a failed write into a
    // lost file.  MoveFileExW leaves the destination untouched on failure, so
    // the caller's temporary cleanup is always safe.
    let metadata = match std::fs::symlink_metadata(destination) {
        Ok(metadata) => metadata,
        // MoveFileExW(REPLACE_EXISTING) also creates a missing destination;
        // only inspect the existing entry when there is one.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ios_core::fs_replace::move_file_replace(temporary, destination)?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        anyhow::bail!(
            "refusing to replace symlink output: {}",
            destination.display()
        );
    }
    if !metadata.is_file() {
        anyhow::bail!(
            "output path is not a regular file: {}",
            destination.display()
        );
    }
    ios_core::fs_replace::move_file_replace(temporary, destination)?;
    Ok(())
}

fn connect_coredevice_file_device(
    udid: &str,
) -> Pin<Box<dyn Future<Output = Result<ios_core::ConnectedDevice>> + '_>> {
    Box::pin(async move {
        let opts = ios_core::device::ConnectOptions {
            tun_mode: ios_core::TunMode::Userspace,
            pair_record_path: None,
            skip_tunnel: false,
        };
        Ok(ios_core::connect(udid, opts).await?)
    })
}

fn open_coredevice_file_session<'a>(
    device: &'a ios_core::ConnectedDevice,
    domain: CoreDeviceFileDomain,
    identifier: &'a str,
) -> Pin<Box<dyn Future<Output = Result<ios_core::fileservice::FileServiceClient>> + 'a>> {
    Box::pin(async move {
        let control = device
            .connect_xpc_service(ios_core::fileservice::CONTROL_SERVICE_NAME)
            .await?;
        let fileservice =
            connect_coredevice_fileservice_session(device, control, domain.into(), identifier)
                .await?;
        Ok(fileservice)
    })
}

async fn connect_coredevice_fileservice_session(
    device: &ios_core::ConnectedDevice,
    control: ios_core::XpcClient,
    domain: ios_core::fileservice::Domain,
    identifier: &str,
) -> Result<ios_core::fileservice::FileServiceClient> {
    let client = if let Some(features) = device
        .rsd()
        .and_then(|rsd| {
            rsd.get_resolved_service_features(ios_core::fileservice::CONTROL_SERVICE_NAME)
        })
        .map(|slice| slice.to_vec())
    {
        ios_core::fileservice::FileServiceClient::connect_with_features(
            control, domain, identifier, features,
        )
        .await?
    } else {
        ios_core::fileservice::FileServiceClient::connect(control, domain, identifier).await?
    };
    Ok(client)
}

fn ensure_coredevice_fileservice_subcommand_supported(
    rsd: Option<&ios_core::RsdHandshake>,
    sub: &FileSub,
) -> Result<()> {
    let required_feature = match sub {
        FileSub::Ls { .. } => Some(ios_core::fileservice::FEATURE_LIST_FILES),
        FileSub::Pull { .. } | FileSub::Push { .. } => {
            Some(ios_core::fileservice::FEATURE_TRANSFER_FILES)
        }
        FileSub::Rm { .. } | FileSub::Mkdir { .. } | FileSub::Mv { .. } => {
            Some(ios_core::fileservice::FEATURE_FILE_SYSTEM_OPERATION)
        }
        FileSub::DeviceInfo
        | FileSub::Stat { .. }
        | FileSub::Tree { .. }
        | FileSub::Webdav(_)
        | FileSub::ConnectionInfo
        | FileSub::Hash { .. }
        | FileSub::Pread { .. }
        | FileSub::Pwrite { .. }
        | FileSub::Truncate { .. }
        | FileSub::SetTime { .. }
        | FileSub::DirSize { .. } => None,
    };
    let Some(feature) = required_feature else {
        return Ok(());
    };
    if let Some(features) = rsd
        .and_then(|r| r.get_resolved_service_features(ios_core::fileservice::CONTROL_SERVICE_NAME))
    {
        if !features.is_empty() && !features.iter().any(|item| item == feature) {
            return Err(anyhow::anyhow!(
                "CoreDevice feature {feature} is not advertised by RSD for '{}'",
                ios_core::fileservice::CONTROL_SERVICE_NAME
            ));
        }
    }
    Ok(())
}

fn run_coredevice_subcommand<'a>(
    device: &'a ios_core::ConnectedDevice,
    fileservice: &'a mut ios_core::fileservice::FileServiceClient,
    sub: FileSub,
    json_output: bool,
) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
    match sub {
        FileSub::Ls { path, long } => Box::pin(async move {
            if long {
                return Err(anyhow::anyhow!(
                    "CoreDevice fileservice directory list does not expose stat metadata yet"
                ));
            }
            let entries = fileservice.list_directory(&path).await?;
            if json_output {
                let list: Vec<_> = entries
                    .iter()
                    .map(|name| json!({ "name": name, "path": join_device_path(&path, name) }))
                    .collect();
                crate::output::outln!("{}", serde_json::to_string_pretty(&list)?);
            } else {
                for name in entries {
                    crate::output::outln!("{name}");
                }
            }
            Ok(())
        }),
        FileSub::Pull {
            remote,
            local,
            force,
            recursive,
            ignore_errors: _,
        } => Box::pin(async move {
            if recursive {
                return Err(anyhow::anyhow!(
                    "CoreDevice fileservice does not support recursive directory pull yet"
                ));
            }
            ensure_local_overwrite_allowed(Path::new(&local), force)?;
            crate::output::write_error_line(format_args!(
                "Downloading {} -> {}",
                ios_core::redaction::diagnostic_id(&remote),
                ios_core::redaction::diagnostic_id(&local)
            ))?;
            ensure_coredevice_rsd_service_available(
                device.rsd(),
                ios_core::fileservice::DATA_SERVICE_NAME,
            )?;
            let mut output = LocalOutput::create(Path::new(&local), force).await?;
            let ticket = fileservice.retrieve_file_ticket(&remote).await?;
            let mut data_stream = device
                .connect_rsd_service(ios_core::fileservice::DATA_SERVICE_NAME)
                .await?;
            let bytes = fileservice
                .download_file_data_to_writer(&mut data_stream, &ticket, &mut output.file)
                .await?;
            output.commit().await?;
            crate::output::write_error_line(format_args!("Done ({bytes} bytes)"))?;
            Ok(())
        }),
        FileSub::Push { local, remote } => Box::pin(async move {
            let metadata = fs::metadata(&local).await?;
            if !metadata.is_file() {
                return Err(anyhow::anyhow!(
                    "CoreDevice fileservice push requires a regular file: {local}"
                ));
            }

            let file_size = metadata.len();
            let options = ios_core::fileservice::FileWriteOptions::mobile_defaults_now();
            crate::output::write_error_line(format_args!(
                "Uploading {} -> {}",
                ios_core::redaction::diagnostic_id(&local),
                ios_core::redaction::diagnostic_id(&remote)
            ))?;
            if file_size == 0 {
                fileservice.propose_empty_file(&remote, options).await?;
            } else if file_size <= ios_core::fileservice::MAX_INLINE_DATA_SIZE {
                let data = fs::read(&local).await?;
                fileservice
                    .upload_inline_file(&remote, data.into(), options)
                    .await?;
            } else {
                let ticket = fileservice
                    .propose_file_upload(&remote, file_size, options)
                    .await?;
                ensure_coredevice_rsd_service_available(
                    device.rsd(),
                    ios_core::fileservice::DATA_SERVICE_NAME,
                )?;
                let mut data_stream = device
                    .connect_rsd_service(ios_core::fileservice::DATA_SERVICE_NAME)
                    .await?;
                let mut input = fs::File::open(&local).await?;
                fileservice
                    .upload_file_data(&mut data_stream, &ticket, &mut input, file_size)
                    .await?;
            }
            crate::output::write_error_line(format_args!("Done ({file_size} bytes)"))?;
            Ok(())
        }),
        FileSub::Rm { path, recursive } => Box::pin(async move {
            fileservice.remove_item(&path, recursive).await?;
            crate::output::write_error_line(format_args!(
                "Removed {}",
                ios_core::redaction::diagnostic_id(&path)
            ))?;
            Ok(())
        }),
        FileSub::Mkdir { path } => Box::pin(async move {
            let options = ios_core::fileservice::FileWriteOptions {
                permissions: 0o755,
                ..ios_core::fileservice::FileWriteOptions::mobile_defaults_now()
            };
            fileservice.create_directory(&path, options).await?;
            crate::output::write_error_line(format_args!(
                "Created {}",
                ios_core::redaction::diagnostic_id(&path)
            ))?;
            Ok(())
        }),
        FileSub::Mv { from, to } => Box::pin(async move {
            fileservice.rename_item(&from, &to).await?;
            crate::output::write_error_line(format_args!(
                "Moved {} -> {}",
                ios_core::redaction::diagnostic_id(&from),
                ios_core::redaction::diagnostic_id(&to)
            ))?;
            Ok(())
        }),
        FileSub::DeviceInfo
        | FileSub::Stat { .. }
        | FileSub::Tree { .. }
        | FileSub::Webdav(_)
        | FileSub::ConnectionInfo
        | FileSub::Hash { .. }
        | FileSub::Pread { .. }
        | FileSub::Pwrite { .. }
        | FileSub::Truncate { .. }
        | FileSub::SetTime { .. }
        | FileSub::DirSize { .. } => Box::pin(std::future::ready(Err(anyhow::anyhow!(
            "CoreDevice fileservice currently supports ls, pull, push, rm, mkdir, and mv"
        )))),
    }
}

fn validate_coredevice_file_args(cmd: &FileCmd) -> Result<()> {
    if matches!(
        cmd.domain,
        CoreDeviceFileDomain::AppDataContainer | CoreDeviceFileDomain::AppGroupDataContainer
    ) && cmd.identifier.as_deref().unwrap_or_default().is_empty()
    {
        return Err(anyhow::anyhow!(
            "--identifier is required for CoreDevice app container domains"
        ));
    }
    Ok(())
}

async fn ensure_coredevice_fileservice_supported(udid: &str) -> Result<()> {
    let probe_opts = ios_core::device::ConnectOptions {
        tun_mode: ios_core::TunMode::Userspace,
        pair_record_path: None,
        skip_tunnel: true,
    };
    let probe = ios_core::connect(udid, probe_opts).await?;
    let product_version = probe.product_version().await?;
    drop(probe);
    if !supports_coredevice_fileservice(product_version.major) {
        return Err(crate::output::CoreDeviceRequiresIos17.into());
    }
    Ok(())
}

fn ensure_coredevice_rsd_service_available(
    rsd: Option<&ios_core::RsdHandshake>,
    service_name: &str,
) -> Result<()> {
    let Some(rsd) = rsd else {
        return Err(anyhow::anyhow!(
            "RSD directory is not available for CoreDevice fileservice"
        ));
    };

    let shim_service = format!("{service_name}.shim.remote");
    if rsd.services.contains_key(service_name) || rsd.services.contains_key(&shim_service) {
        return Ok(());
    }

    Err(anyhow::anyhow!(
        "service '{service_name}' not found in RSD directory"
    ))
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct FileTreeEntry {
    name: String,
    path: String,
    file_type: Option<String>,
    size: Option<u64>,
    link_target: Option<String>,
    children: Vec<FileTreeEntry>,
}

fn join_device_path(base: &str, name: &str) -> String {
    if base == "/" {
        format!("/{name}")
    } else {
        format!("{}/{}", base.trim_end_matches('/'), name)
    }
}

fn file_info_to_json(
    name: &str,
    path: &str,
    info: Option<&ios_core::afc::AfcFileInfo>,
) -> serde_json::Value {
    match info {
        Some(info) => json!({
            "name": name,
            "path": path,
            "file_type": info.file_type,
            "size": info.size,
            "mode": info.mode.map(|mode| format!("{mode:#o}")),
            "link_target": info.link_target,
            "raw": info.raw,
        }),
        None => json!({
            "name": name,
            "path": path,
            "file_type": null,
            "size": null,
            "mode": null,
            "link_target": null,
            "raw": null,
        }),
    }
}

fn afc_device_info_to_json(info: &HashMap<String, String>) -> serde_json::Value {
    let mut entries: Vec<_> = info.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut obj = serde_json::Map::with_capacity(entries.len());
    for (key, value) in entries {
        obj.insert(key.clone(), serde_json::Value::String(value.clone()));
    }
    serde_json::Value::Object(obj)
}

fn afc_device_info_lines(info: &HashMap<String, String>) -> Vec<String> {
    let mut entries: Vec<_> = info.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    entries
        .into_iter()
        .map(|(key, value)| format!("{key}: {value}"))
        .collect()
}

fn validate_remote_entry_name(name: &str) -> Result<()> {
    let bad = name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0');
    anyhow::ensure!(!bad, "refusing unsafe remote entry name");
    Ok(())
}

async fn pull_afc_entry<S>(
    afc: &mut ios_core::afc::AfcClient<S>,
    remote: &str,
    local: &Path,
    force: bool,
    recursive: bool,
    ignore_errors: bool,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let initial_info = afc.stat_info(remote).await?;
    let (effective_remote, is_dir) = if matches!(initial_info.file_type.as_deref(), Some("S_IFLNK"))
    {
        if let Some(target) = initial_info.link_target.as_deref() {
            let resolved = if target.starts_with('/') {
                target.to_string()
            } else {
                match remote.rfind('/') {
                    Some(0) => format!("/{target}"),
                    Some(idx) => format!("{}/{target}", &remote[..idx]),
                    None => target.to_string(),
                }
            };
            let target_info = afc.stat_info(&resolved).await?;
            (
                resolved,
                matches!(target_info.file_type.as_deref(), Some("S_IFDIR")),
            )
        } else {
            (remote.to_string(), false)
        }
    } else {
        (
            remote.to_string(),
            matches!(initial_info.file_type.as_deref(), Some("S_IFDIR")),
        )
    };

    if !is_dir {
        let _ = recursive;
        ensure_local_overwrite_allowed(local, force)?;
        crate::output::write_error_line(format_args!(
            "Downloading {} → {}",
            ios_core::redaction::diagnostic_id(remote),
            ios_core::redaction::diagnostic_id(&local.to_string_lossy())
        ))?;
        let data = afc.read_file_follow_links(&effective_remote).await?;
        write_local_bytes_atomic(local, &data, force).await?;
        crate::output::write_error_line(format_args!("Done ({} bytes)", data.len()))?;
        return Ok(());
    }

    match std::fs::symlink_metadata(local) {
        Ok(meta) if !meta.is_dir() => {
            anyhow::bail!(
                "cannot pull remote directory onto non-directory path: {}",
                local.display()
            );
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }

    fs::create_dir_all(local).await?;
    let mut stack = vec![(effective_remote, local.to_path_buf())];
    let mut files_done = 0u64;
    let mut bytes_done = 0u64;
    let mut skipped = 0u64;

    while let Some((remote_dir, local_dir)) = stack.pop() {
        let mut entries = match afc.list_dir(&remote_dir).await {
            Ok(entries) => entries,
            Err(err) if ignore_errors => {
                skipped += 1;
                let _ = crate::output::write_error_line(format_args!(
                    "Skipping unreadable directory {}: {}",
                    ios_core::redaction::diagnostic_id(&remote_dir),
                    ios_core::redaction::diagnostic_error(&err)
                ));
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        entries.sort();

        for name in entries {
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            validate_remote_entry_name(&name)?;
            let child_remote = join_device_path(&remote_dir, &name);
            let child_local = local_dir.join(&name);
            let info = match afc.stat_info(&child_remote).await {
                Ok(info) => info,
                Err(err) if ignore_errors => {
                    skipped += 1;
                    let _ = crate::output::write_error_line(format_args!(
                        "Skipping {}: {}",
                        ios_core::redaction::diagnostic_id(&child_remote),
                        ios_core::redaction::diagnostic_error(&err)
                    ));
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            match info.file_type.as_deref() {
                Some("S_IFDIR") => {
                    if let Err(err) = fs::create_dir_all(&child_local).await {
                        if ignore_errors {
                            skipped += 1;
                            let _ = crate::output::write_error_line(format_args!(
                                "Skipping directory {}: {}",
                                ios_core::redaction::diagnostic_id(&child_remote),
                                ios_core::redaction::diagnostic_error(&err)
                            ));
                            continue;
                        }
                        return Err(err.into());
                    }
                    stack.push((child_remote, child_local));
                }
                Some("S_IFLNK") => {
                    // Never descend into directory symlinks during recursive pull.
                    skipped += 1;
                    let _ = crate::output::write_error_line(format_args!(
                        "Skipping symlink {}",
                        ios_core::redaction::diagnostic_id(&child_remote)
                    ));
                }
                _ => {
                    let data = match afc.read_file(&child_remote).await {
                        Ok(data) => data,
                        Err(err) if ignore_errors => {
                            skipped += 1;
                            let _ = crate::output::write_error_line(format_args!(
                                "Skipping {}: {}",
                                ios_core::redaction::diagnostic_id(&child_remote),
                                ios_core::redaction::diagnostic_error(&err)
                            ));
                            continue;
                        }
                        Err(err) => return Err(err.into()),
                    };
                    if let Err(err) = write_local_bytes_atomic(&child_local, &data, force).await {
                        if ignore_errors {
                            skipped += 1;
                            let _ = crate::output::write_error_line(format_args!(
                                "Skipping {}: {}",
                                ios_core::redaction::diagnostic_id(&child_remote),
                                ios_core::redaction::diagnostic_error(err.as_ref())
                            ));
                            continue;
                        }
                        return Err(err);
                    }
                    files_done += 1;
                    bytes_done += data.len() as u64;
                }
            }
        }
    }

    crate::output::write_error_line(format_args!(
        "Done ({files_done} files, {bytes_done} bytes, {skipped} skipped)"
    ))?;
    Ok(())
}

fn build_file_tree<'a, S>(
    afc: &'a mut ios_core::afc::AfcClient<S>,
    path: &'a str,
    max_depth: Option<usize>,
) -> Pin<Box<dyn Future<Output = Result<FileTreeEntry, ios_core::afc::AfcError>> + 'a>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + 'a,
{
    Box::pin(async move {
        build_file_tree_inner(afc, path, true, max_depth)
            .await?
            .ok_or(ios_core::afc::AfcError::Status(
                ios_core::afc::AfcStatusCode::ObjectNotFound,
            ))
    })
}

fn build_file_tree_inner<'a, S>(
    afc: &'a mut ios_core::afc::AfcClient<S>,
    path: &'a str,
    is_root: bool,
    remaining_depth: Option<usize>,
) -> Pin<Box<dyn Future<Output = Result<Option<FileTreeEntry>, ios_core::afc::AfcError>> + 'a>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + 'a,
{
    Box::pin(async move {
        let info = match afc.stat_info(path).await {
            Ok(info) => info,
            Err(
                err @ ios_core::afc::AfcError::Status(
                    ios_core::afc::AfcStatusCode::PermDenied
                    | ios_core::afc::AfcStatusCode::ObjectNotFound,
                ),
            ) if !is_root => {
                tracing::warn!(
                    path = %ios_core::redaction::diagnostic_id(path),
                    error = %ios_core::redaction::diagnostic_error(&err),
                    "skipping unreadable or vanished entry during file tree walk"
                );
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let file_type = info.file_type.clone();
        let mut children = Vec::new();
        let should_descend = remaining_depth != Some(0);
        let next_depth = remaining_depth.map(|d| d.saturating_sub(1));

        if should_descend && matches!(file_type.as_deref(), Some("S_IFDIR")) {
            let entries = match afc.list_dir(path).await {
                Ok(mut entries) => {
                    entries.sort();
                    entries
                }
                Err(
                    err @ ios_core::afc::AfcError::Status(
                        ios_core::afc::AfcStatusCode::PermDenied
                        | ios_core::afc::AfcStatusCode::ObjectNotFound,
                    ),
                ) if !is_root => {
                    tracing::warn!(
                        path = %ios_core::redaction::diagnostic_id(path),
                        error = %ios_core::redaction::diagnostic_error(&err),
                        "skipping unreadable directory during file tree walk"
                    );
                    Vec::new()
                }
                Err(err) => return Err(err),
            };
            for name in entries {
                let child_path = join_device_path(path, &name);
                if let Some(child) =
                    build_file_tree_inner(afc, &child_path, false, next_depth).await?
                {
                    children.push(child);
                }
            }
        }

        Ok(Some(FileTreeEntry {
            name: tree_entry_name(path),
            path: path.to_string(),
            file_type,
            size: info.size,
            link_target: info.link_target,
            children,
        }))
    })
}

fn tree_entry_name(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.rsplit('/').next().unwrap_or(trimmed).to_string()
    }
}

fn supports_coredevice_fileservice(ios_major: u64) -> bool {
    ios_major >= 17
}

fn render_tree(tree: &FileTreeEntry) -> String {
    let mut output = String::new();
    output.push_str(&render_tree_label(tree));
    output.push('\n');

    for (index, child) in tree.children.iter().enumerate() {
        render_tree_entry(child, "", index + 1 == tree.children.len(), &mut output);
    }

    output
}

fn render_tree_entry(entry: &FileTreeEntry, prefix: &str, is_last: bool, output: &mut String) {
    output.push_str(prefix);
    output.push_str(if is_last { "`-- " } else { "|-- " });
    output.push_str(&render_tree_label(entry));
    output.push('\n');

    if entry.children.is_empty() {
        return;
    }

    let next_prefix = format!("{prefix}{}", if is_last { "    " } else { "|   " });
    for (index, child) in entry.children.iter().enumerate() {
        render_tree_entry(
            child,
            &next_prefix,
            index + 1 == entry.children.len(),
            output,
        );
    }
}

fn render_tree_label(entry: &FileTreeEntry) -> String {
    match entry.file_type.as_deref() {
        Some("S_IFDIR") => {
            if entry.name == "/" {
                "/".to_string()
            } else {
                format!("{}/", entry.name)
            }
        }
        Some("S_IFLNK") => match entry.link_target.as_deref() {
            Some(target) => format!("{} -> {target}", entry.name),
            None => entry.name.clone(),
        },
        _ => entry.name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        file: FileCmd,
    }

    #[test]
    fn parses_documents_flag() {
        let cmd = TestCli::parse_from([
            "file",
            "--app",
            "com.example.DocumentsApp",
            "--documents",
            "ls",
            "/",
        ]);
        assert_eq!(cmd.file.app.as_deref(), Some("com.example.DocumentsApp"));
        assert!(cmd.file.documents);
        assert!(!cmd.file.crash);
        match cmd.file.sub {
            FileSub::Ls { path, long } => {
                assert_eq!(path, "/");
                assert!(!long);
            }
            _ => panic!("expected ls subcommand"),
        }
    }

    #[tokio::test]
    async fn atomic_image_write_replaces_only_with_force_and_keeps_private_mode() {
        let path = std::env::temp_dir().join(format!(
            "ios-image-write-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(&path, b"old").unwrap();
        assert!(write_local_bytes_atomic(&path, b"new", false)
            .await
            .is_err());
        write_local_bytes_atomic(&path, b"new", true).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    fn unique_output_directory(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "ios-image-write-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[tokio::test]
    async fn staged_pull_cancellation_keeps_old_bytes_and_only_cleans_its_own_file() {
        let directory = unique_output_directory("cancel");
        let destination = directory.join("下载😀.bin");
        let unrelated = directory.join(".ios-image-other-operation.tmp");
        std::fs::write(&destination, b"old complete file").unwrap();
        std::fs::write(&unrelated, b"another operation").unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let task_path = destination.clone();
        let task = tokio::spawn(async move {
            let mut output = LocalOutput::create(&task_path, true).await.unwrap();
            output.file.write_all(b"partial transfer").await.unwrap();
            output.file.flush().await.unwrap();
            ready_tx.send(()).unwrap();
            std::future::pending::<()>().await;
            output.commit().await.unwrap();
        });
        ready_rx.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(std::fs::read(&destination).unwrap(), b"old complete file");
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"another operation");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 2);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn staged_pull_does_not_clobber_a_concurrently_created_destination() {
        let directory = unique_output_directory("no-clobber");
        let destination = directory.join("out.bin");
        let mut output = LocalOutput::create(&destination, false).await.unwrap();
        output.file.write_all(b"device bytes").await.unwrap();
        // Another producer creates the target after our existence check.
        std::fs::write(&destination, b"other producer").unwrap();
        assert!(output.commit().await.is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"other producer");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn staged_pull_unicode_and_full_length_component_match_size_and_hash() {
        use sha2::{Digest, Sha256};
        let directory = unique_output_directory("unicode");
        let data = b"synthetic payload\0with binary bytes\xff";
        for name in ["截图😀.bin".to_owned(), "a".repeat(255)] {
            let destination = directory.join(name);
            write_local_bytes_atomic(&destination, data, false)
                .await
                .unwrap();
            let actual = std::fs::read(&destination).unwrap();
            assert_eq!(actual.len(), data.len());
            assert_eq!(Sha256::digest(&actual), Sha256::digest(data));
            std::fs::remove_file(destination).unwrap();
        }
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        std::fs::remove_dir(directory).unwrap();
    }

    #[tokio::test]
    async fn staged_pull_rejects_nul_without_writing_the_path_prefix() {
        let directory = unique_output_directory("nul");
        let destination = directory.join("out.bin");
        std::fs::write(&destination, b"old").unwrap();
        let malformed = directory.join("out.bin\0ignored");
        assert!(write_local_bytes_atomic(&malformed, b"new", true)
            .await
            .is_err());
        assert_eq!(std::fs::read(destination).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_pull_refuses_symlink_and_replaces_readonly_file_with_private_output() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let directory = unique_output_directory("readonly-symlink");
        let destination = directory.join("out.bin");
        let linked = directory.join("link.bin");
        std::fs::write(&destination, b"old").unwrap();
        symlink(&destination, &linked).unwrap();
        assert!(write_local_bytes_atomic(&linked, b"new", true)
            .await
            .is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"old");
        assert!(std::fs::symlink_metadata(&linked)
            .unwrap()
            .file_type()
            .is_symlink());
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o400)).unwrap();
        // Unix replacement permissions belong to the parent directory. A
        // read-only destination does not imply that rename must be denied.
        write_local_bytes_atomic(&destination, b"new", true)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
        assert_eq!(
            std::fs::metadata(&destination)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 2);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn atomic_image_write_failure_keeps_old_destination_and_cleans_temporaries() {
        let directory = unique_output_directory("failure");
        let destination = directory.join("out.bin");
        std::fs::write(&destination, b"original contents").unwrap();

        // A directory at the output path makes the final replacement fail
        // deterministically after the temporary payload has been written.
        std::fs::remove_file(&destination).unwrap();
        std::fs::create_dir(&destination).unwrap();

        let result = write_local_bytes_atomic(&destination, b"new contents", true).await;
        assert!(result.is_err(), "replacing a directory must fail");

        let leftovers: Vec<_> = std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry.file_name().to_string_lossy().contains(".ios-image-")
                    && entry.file_name().to_string_lossy().ends_with(".tmp")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files must be cleaned up after a failed replacement: {leftovers:?}"
        );

        // Restore a regular file destination and verify a real replacement
        // failure path: the original content stays, the temporary is removed.
        std::fs::remove_dir(&destination).unwrap();
        std::fs::write(&destination, b"original contents").unwrap();
        #[cfg(windows)]
        {
            // A read-only destination makes MoveFileExW(REPLACE_EXISTING)
            // fail with ERROR_ACCESS_DENIED without any lock scaffolding.
            let mut permissions = std::fs::metadata(&destination).unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(&destination, permissions).unwrap();
            let result = write_local_bytes_atomic(&destination, b"new contents", true).await;
            assert!(result.is_err(), "read-only destination must fail");
            let mut permissions = std::fs::metadata(&destination).unwrap().permissions();
            // Windows-only test block; the Unix world-writable concern the
            // lint targets does not apply here.
            #[allow(clippy::permissions_set_readonly_false)]
            {
                permissions.set_readonly(false);
            }
            std::fs::set_permissions(&destination, permissions).unwrap();
            assert_eq!(
                std::fs::read(&destination).unwrap(),
                b"original contents",
                "a failed replacement must leave the old destination contents intact"
            );
            let leftovers: Vec<_> = std::fs::read_dir(&directory)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.contains(".ios-image-") && name.ends_with(".tmp")
                })
                .collect();
            assert!(
                leftovers.is_empty(),
                "temporary files must be cleaned up after a failed replacement: {leftovers:?}"
            );
        }
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[tokio::test]
    async fn atomic_image_write_rejects_missing_parent_without_creating_it() {
        let directory = unique_output_directory("missing-parent");
        let nested = directory.join("nested");
        let destination = nested.join("out.bin");
        assert!(write_local_bytes_atomic(&destination, b"data", true)
            .await
            .is_err());
        assert!(
            !nested.exists(),
            "a missing parent directory must not be created implicitly"
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn atomic_image_write_creates_missing_destination_in_existing_parent() {
        let directory = unique_output_directory("missing-destination");
        let destination = directory.join("out.bin");

        write_local_bytes_atomic(&destination, b"data", true)
            .await
            .expect("a missing destination in an existing parent is writable");
        assert_eq!(std::fs::read(&destination).unwrap(), b"data");

        let leftovers: Vec<_> = std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.contains(".ios-image-") && name.ends_with(".tmp")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "successful replacement must consume its temporary: {leftovers:?}"
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[tokio::test]
    async fn atomic_image_write_rejects_directory_target_without_creating_temporaries() {
        let directory = unique_output_directory("dir-target");
        let destination = directory.join("out.bin");
        std::fs::create_dir(&destination).unwrap();
        assert!(write_local_bytes_atomic(&destination, b"data", true)
            .await
            .is_err());
        assert!(destination.is_dir(), "the directory target must survive");
        let leftovers: Vec<_> = std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.contains(".ios-image-") && name.ends_with(".tmp")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "failed writes must not leave temporary files: {leftovers:?}"
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn parses_crash_flag() {
        let cmd = TestCli::parse_from(["file", "--crash", "ls", "/"]);
        assert_eq!(cmd.file.app, None);
        assert!(!cmd.file.documents);
        assert!(cmd.file.crash);
        match cmd.file.sub {
            FileSub::Ls { path, long } => {
                assert_eq!(path, "/");
                assert!(!long);
            }
            _ => panic!("expected ls subcommand"),
        }
    }

    #[test]
    fn parses_coredevice_domain_and_identifier() {
        let cmd = TestCli::parse_from([
            "file",
            "--coredevice",
            "--domain",
            "app-data-container",
            "--identifier",
            "com.example.App",
            "ls",
            "Documents",
        ]);

        assert!(cmd.file.coredevice);
        assert_eq!(cmd.file.domain, CoreDeviceFileDomain::AppDataContainer);
        assert_eq!(cmd.file.identifier.as_deref(), Some("com.example.App"));
        match cmd.file.sub {
            FileSub::Ls { path, long } => {
                assert_eq!(path, "Documents");
                assert!(!long);
            }
            _ => panic!("expected ls subcommand"),
        }
    }

    #[test]
    fn parses_coredevice_system_crash_logs_domain() {
        let cmd = TestCli::parse_from([
            "file",
            "--coredevice",
            "--domain",
            "system-crash-logs",
            "pull",
            "foo.ips",
            r"C:\tmp\foo.ips",
        ]);

        assert_eq!(cmd.file.domain, CoreDeviceFileDomain::SystemCrashLogs);
        assert_eq!(cmd.file.identifier, None);
    }

    #[test]
    fn parses_coredevice_push_subcommand() {
        let cmd = TestCli::parse_from([
            "file",
            "--coredevice",
            "--domain",
            "temporary",
            "push",
            r"C:\tmp\local.txt",
            "remote.txt",
        ]);

        assert!(cmd.file.coredevice);
        assert_eq!(cmd.file.domain, CoreDeviceFileDomain::Temporary);
        match cmd.file.sub {
            FileSub::Push { local, remote } => {
                assert_eq!(local, r"C:\tmp\local.txt");
                assert_eq!(remote, "remote.txt");
            }
            _ => panic!("expected push subcommand"),
        }
    }

    #[test]
    fn parses_pull_force_flag() {
        let cmd = TestCli::parse_from([
            "file",
            "pull",
            "/var/log/foo.txt",
            "foo.txt",
            "--force",
            "-r",
            "--ignore-errors",
        ]);
        match cmd.file.sub {
            FileSub::Pull {
                remote,
                local,
                force,
                recursive,
                ignore_errors,
            } => {
                assert_eq!(remote, "/var/log/foo.txt");
                assert_eq!(local, "foo.txt");
                assert!(force);
                assert!(recursive);
                assert!(ignore_errors);
            }
            _ => panic!("expected pull subcommand"),
        }
    }

    #[test]
    fn local_overwrite_guard_names_the_path_and_the_flag() {
        // The running test binary is the one file we know exists.
        let existing = std::env::current_exe().expect("test binary path");
        let existing_text = existing.display().to_string();

        let err = ensure_local_overwrite_allowed(&existing, false).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("--force"), "{message}");
        assert!(message.contains(&existing_text), "{message}");

        assert!(ensure_local_overwrite_allowed(&existing, true).is_ok());
        assert!(
            ensure_local_overwrite_allowed(&existing.join("missing-child"), false).is_ok(),
            "a fresh destination should not need --force"
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_overwrite_guard_detects_dangling_symlink() {
        let directory = std::env::temp_dir().join(format!(
            "ios-output-symlink-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let output = directory.join("output");
        std::os::unix::fs::symlink(directory.join("missing-target"), &output).unwrap();

        assert!(ensure_local_overwrite_allowed(&output, false).is_err());
        assert!(ensure_local_overwrite_allowed(&output, true).is_ok());

        std::fs::remove_file(output).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn join_device_path_preserves_root_semantics() {
        assert_eq!(join_device_path("/", "foo"), "/foo");
        assert_eq!(join_device_path("/tmp", "foo"), "/tmp/foo");
        assert_eq!(join_device_path("/tmp/", "foo"), "/tmp/foo");
    }

    #[test]
    fn file_info_to_json_formats_mode_when_present() {
        let info = ios_core::afc::AfcFileInfo {
            name: Some("foo".into()),
            file_type: Some("S_IFREG".into()),
            size: Some(123),
            mode: Some(0o100644),
            link_target: None,
            raw: std::collections::HashMap::from([
                ("st_size".into(), "123".into()),
                ("st_mode".into(), "100644".into()),
            ]),
        };

        let value = file_info_to_json("foo", "/foo", Some(&info));
        assert_eq!(value["name"], "foo");
        assert_eq!(value["path"], "/foo");
        assert_eq!(value["file_type"], "S_IFREG");
        assert_eq!(value["size"], 123);
        assert_eq!(value["mode"], "0o100644");
        assert_eq!(value["raw"]["st_size"], "123");
    }

    #[test]
    fn parses_tree_subcommand() {
        let cmd = TestCli::parse_from(["file", "tree", "/var/mobile", "--depth", "2"]);
        match cmd.file.sub {
            FileSub::Tree { path, depth } => {
                assert_eq!(path, "/var/mobile");
                assert_eq!(depth, Some(2));
            }
            _ => panic!("expected tree subcommand"),
        }
    }

    #[test]
    fn parses_mv_subcommand() {
        let cmd = TestCli::parse_from(["file", "mv", "/Downloads/old.txt", "/Downloads/new.txt"]);
        match cmd.file.sub {
            FileSub::Mv { from, to } => {
                assert_eq!(from, "/Downloads/old.txt");
                assert_eq!(to, "/Downloads/new.txt");
            }
            _ => panic!("expected mv subcommand"),
        }
    }

    #[test]
    fn parses_device_info_subcommand() {
        let cmd = TestCli::parse_from(["file", "device-info"]);
        assert!(matches!(cmd.file.sub, FileSub::DeviceInfo));
    }

    #[test]
    fn render_tree_formats_nested_entries() {
        let tree = FileTreeEntry {
            name: "/".into(),
            path: "/".into(),
            file_type: Some("S_IFDIR".into()),
            size: None,
            link_target: None,
            children: vec![
                FileTreeEntry {
                    name: "Books".into(),
                    path: "/Books".into(),
                    file_type: Some("S_IFDIR".into()),
                    size: None,
                    link_target: None,
                    children: vec![FileTreeEntry {
                        name: "notes.txt".into(),
                        path: "/Books/notes.txt".into(),
                        file_type: Some("S_IFREG".into()),
                        size: Some(42),
                        link_target: None,
                        children: Vec::new(),
                    }],
                },
                FileTreeEntry {
                    name: "shortcut".into(),
                    path: "/shortcut".into(),
                    file_type: Some("S_IFLNK".into()),
                    size: None,
                    link_target: Some("/Books/notes.txt".into()),
                    children: Vec::new(),
                },
            ],
        };

        assert_eq!(
            render_tree(&tree),
            "/\n|-- Books/\n|   `-- notes.txt\n`-- shortcut -> /Books/notes.txt\n"
        );
    }

    #[test]
    fn afc_device_info_json_is_sorted_and_stringified() {
        let info = HashMap::from([
            ("FSFreeBytes".to_string(), "123".to_string()),
            ("Model".to_string(), "AFC2".to_string()),
        ]);

        let value = afc_device_info_to_json(&info);
        assert_eq!(value["FSFreeBytes"], "123");
        assert_eq!(value["Model"], "AFC2");
    }

    #[test]
    fn afc_device_info_lines_are_sorted() {
        let info = HashMap::from([
            ("zeta".to_string(), "last".to_string()),
            ("alpha".to_string(), "first".to_string()),
        ]);

        assert_eq!(
            afc_device_info_lines(&info),
            vec!["alpha: first".to_string(), "zeta: last".to_string()]
        );
    }

    #[test]
    fn file_run_future_fits_within_windows_main_thread_budget() {
        let command = FileCmd {
            coredevice: false,
            app: None,
            documents: false,
            crash: false,
            domain: CoreDeviceFileDomain::AppDataContainer,
            identifier: None,
            sub: FileSub::Ls {
                path: "/".into(),
                long: false,
            },
        };
        let future = command.run(Some("test-udid".into()), false);

        assert!(
            std::mem::size_of_val(&future) <= 16 * 1024,
            "file run future too large for main-thread stack: {} bytes",
            std::mem::size_of_val(&future)
        );
    }

    #[test]
    fn file_coredevice_run_future_fits_within_windows_main_thread_budget() {
        let command = FileCmd {
            coredevice: true,
            app: None,
            documents: false,
            crash: false,
            domain: CoreDeviceFileDomain::Temporary,
            identifier: None,
            sub: FileSub::Ls {
                path: "/".into(),
                long: false,
            },
        };
        let future = command.run_coredevice("test-udid", false);

        assert!(
            std::mem::size_of_val(&future) <= 16 * 1024,
            "coredevice file run future too large for main-thread stack: {} bytes",
            std::mem::size_of_val(&future)
        );
    }

    #[test]
    fn file_coredevice_inner_future_fits_within_windows_main_thread_budget() {
        let command = FileCmd {
            coredevice: true,
            app: None,
            documents: false,
            crash: false,
            domain: CoreDeviceFileDomain::Temporary,
            identifier: None,
            sub: FileSub::Ls {
                path: "/".into(),
                long: false,
            },
        };
        let future = command.run_coredevice_inner("test-udid", false);

        assert!(
            std::mem::size_of_val(&future) <= 16 * 1024,
            "coredevice file inner future too large for main-thread stack: {} bytes",
            std::mem::size_of_val(&future)
        );
    }

    #[test]
    fn coredevice_fileservice_is_ios17_plus_only() {
        assert!(!supports_coredevice_fileservice(14));
        assert!(!supports_coredevice_fileservice(16));
        assert!(supports_coredevice_fileservice(17));
        assert!(supports_coredevice_fileservice(26));
        let error: anyhow::Error = crate::output::CoreDeviceRequiresIos17.into();
        assert_eq!(
            crate::output::error_message(&error),
            "CoreDevice fileservice requires iOS 17 or later"
        );
        let json = crate::output::operation_failure_message(
            crate::output::ErrorFormat::Json,
            "file",
            &error,
        )
        .unwrap();
        assert!(json.contains("\"unsupported\""));
    }

    #[test]
    fn coredevice_fileservice_preflight_reports_missing_rsd_service() {
        let rsd = ios_core::RsdHandshake {
            udid: "test-udid".into(),
            services: std::collections::HashMap::new(),
        };

        let err = ensure_coredevice_rsd_service_available(
            Some(&rsd),
            ios_core::fileservice::CONTROL_SERVICE_NAME,
        )
        .expect_err("missing fileservice control service should fail before connecting");

        assert!(err
            .to_string()
            .contains("service 'com.apple.coredevice.fileservice.control' not found"));
    }

    #[tokio::test]
    async fn coredevice_missing_identifier_fails_before_device_version_probe() {
        let command = FileCmd {
            coredevice: true,
            app: None,
            documents: false,
            crash: false,
            domain: CoreDeviceFileDomain::AppDataContainer,
            identifier: None,
            sub: FileSub::Ls {
                path: "/".into(),
                long: false,
            },
        };
        let err = command
            .run(Some("nonexistent-device".into()), false)
            .await
            .expect_err("missing --identifier must fail before connecting to device");
        assert!(err
            .to_string()
            .contains("--identifier is required for CoreDevice app container domains"));
    }

    #[tokio::test]
    async fn build_file_tree_skips_unreadable_child_dirs_and_keeps_root_errors_fatal() {
        use tokio::io::AsyncReadExt;

        const AFC_MAGIC: u64 = 0x4141_504C_3641_4643;
        const AFC_OP_STATUS: u64 = 0x01;
        const AFC_OP_READ_DIR: u64 = 0x03;
        const AFC_OP_GET_FILE_INFO: u64 = 0x0A;

        async fn send_afc_frame(
            stream: &mut tokio::io::DuplexStream,
            packet_num: u64,
            op: u64,
            hp: &[u8],
            payload: &[u8],
        ) {
            let this_len = 40u64 + hp.len() as u64;
            let entire_len = this_len + payload.len() as u64;
            let mut buf = Vec::with_capacity(entire_len as usize);
            buf.extend_from_slice(&AFC_MAGIC.to_le_bytes());
            buf.extend_from_slice(&entire_len.to_le_bytes());
            buf.extend_from_slice(&this_len.to_le_bytes());
            buf.extend_from_slice(&packet_num.to_le_bytes());
            buf.extend_from_slice(&op.to_le_bytes());
            buf.extend_from_slice(hp);
            buf.extend_from_slice(payload);
            stream.write_all(&buf).await.unwrap();
        }

        async fn read_afc_req(
            stream: &mut tokio::io::DuplexStream,
        ) -> std::io::Result<(u64, u64, String)> {
            let mut hdr = [0u8; 40];
            stream.read_exact(&mut hdr).await?;
            let this_len = u64::from_le_bytes(hdr[16..24].try_into().unwrap()) as usize;
            let packet_num = u64::from_le_bytes(hdr[24..32].try_into().unwrap());
            let op = u64::from_le_bytes(hdr[32..40].try_into().unwrap());
            let mut hp = vec![0u8; this_len - 40];
            stream.read_exact(&mut hp).await?;
            let path = String::from_utf8_lossy(&hp)
                .trim_end_matches('\0')
                .to_string();
            Ok((packet_num, op, path))
        }

        // Case 1: Child dir PermDenied and vanished child are skipped while siblings remain.
        let (client_stream, mut server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            while let Ok(Ok((num, op, path))) =
                tokio::time::timeout(std::time::Duration::from_secs(1), read_afc_req(&mut server))
                    .await
            {
                match (op, path.as_str()) {
                    (AFC_OP_GET_FILE_INFO, "/") => {
                        send_afc_frame(
                            &mut server,
                            num,
                            AFC_OP_GET_FILE_INFO,
                            &[],
                            b"st_ifmt\0S_IFDIR\0",
                        )
                        .await;
                    }
                    (AFC_OP_READ_DIR, "/") => {
                        send_afc_frame(
                            &mut server,
                            num,
                            AFC_OP_READ_DIR,
                            &[],
                            b"Good.txt\0Protected\0Vanished.txt\0",
                        )
                        .await;
                    }
                    (AFC_OP_GET_FILE_INFO, "/Protected") => {
                        send_afc_frame(
                            &mut server,
                            num,
                            AFC_OP_GET_FILE_INFO,
                            &[],
                            b"st_ifmt\0S_IFDIR\0",
                        )
                        .await;
                    }
                    (AFC_OP_READ_DIR, "/Protected") => {
                        send_afc_frame(&mut server, num, AFC_OP_STATUS, &10u64.to_le_bytes(), &[])
                            .await;
                    }
                    (AFC_OP_GET_FILE_INFO, "/Vanished.txt") => {
                        send_afc_frame(&mut server, num, AFC_OP_STATUS, &8u64.to_le_bytes(), &[])
                            .await;
                    }
                    (AFC_OP_GET_FILE_INFO, "/Good.txt") => {
                        send_afc_frame(
                            &mut server,
                            num,
                            AFC_OP_GET_FILE_INFO,
                            &[],
                            b"st_ifmt\0S_IFREG\0st_size\0\x34\0",
                        )
                        .await;
                    }
                    other => panic!("unexpected AFC request: {other:?}"),
                }
            }
        });
        let mut afc = ios_core::afc::AfcClient::new(client_stream);
        let tree = build_file_tree(&mut afc, "/", None).await.unwrap();
        let names: Vec<&str> = tree.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["Good.txt", "Protected"]);
        assert!(tree.children[1].children.is_empty());
        drop(afc);
        server_task.await.unwrap();

        // Case 2: Root PermDenied remains fatal.
        let (client_stream, mut server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let (num, op, path) = read_afc_req(&mut server).await.unwrap();
            assert_eq!((op, path.as_str()), (AFC_OP_GET_FILE_INFO, "/"));
            send_afc_frame(&mut server, num, AFC_OP_STATUS, &10u64.to_le_bytes(), &[]).await;
        });
        let mut afc = ios_core::afc::AfcClient::new(client_stream);
        let err = build_file_tree(&mut afc, "/", None).await.unwrap_err();
        assert!(matches!(
            err,
            ios_core::afc::AfcError::Status(ios_core::afc::AfcStatusCode::PermDenied)
        ));
        server_task.await.unwrap();

        // Case 3: Depth 0 returns root only without listing directory contents.
        let (client_stream, mut server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let (num, op, path) = read_afc_req(&mut server).await.unwrap();
            assert_eq!((op, path.as_str()), (AFC_OP_GET_FILE_INFO, "/"));
            send_afc_frame(
                &mut server,
                num,
                AFC_OP_GET_FILE_INFO,
                &[],
                b"st_ifmt\0S_IFDIR\0",
            )
            .await;
        });
        let mut afc = ios_core::afc::AfcClient::new(client_stream);
        let shallow = build_file_tree(&mut afc, "/", Some(0)).await.unwrap();
        assert!(shallow.children.is_empty());
        drop(afc);
        server_task.await.unwrap();
    }

    #[test]
    fn validate_remote_entry_name_blocks_traversal_and_separators() {
        assert!(validate_remote_entry_name("photo.jpg").is_ok());
        for bad in ["", ".", "..", "a/b", r"a\b", "a\0b"] {
            assert!(
                validate_remote_entry_name(bad).is_err(),
                "expected {bad:?} rejected"
            );
        }
    }

    #[test]
    fn parses_webdav_subcommand_defaults() {
        let cmd = TestCli::parse_from(["file", "webdav", "--local-unauthenticated"]);
        assert!(matches!(cmd.file.sub, FileSub::Webdav(_)));
    }
}
