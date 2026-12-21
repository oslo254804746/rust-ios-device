use anyhow::{Context, Result};
use ios_core::error::CoreError;
use ios_core::plist_json::{self, DataEncoding, PlistJsonPolicy};
use sha2::{Digest, Sha256};
use std::time::Duration;

use crate::cmd::connect::{
    connect_lockdown_only, finite_service_operation, probe_product_version, CommandDevice,
};

mod install_observer;
mod mutation_output;
#[cfg(test)]
mod staged_tests;
mod streaming_install;
use mutation_output::Mutation;

#[derive(clap::Args)]
pub struct AppsCmd {
    #[command(subcommand)]
    sub: AppsSub,
}

impl AppsCmd {
    pub fn needs_default_udid(&self) -> bool {
        !matches!(
            self.sub,
            AppsSub::InstallRecord {
                observe_zero_budget_recovery: true,
                ..
            }
        )
    }
}

#[derive(clap::Subcommand)]
enum AppsSub {
    /// List installed apps
    List {
        #[arg(
            long,
            default_value = "user",
            help = "App type: user, system, hidden, all, file-sharing"
        )]
        app_type: String,
        #[arg(long, help = "Use iOS 17+ CoreDevice appservice listapps")]
        coredevice: bool,
    },
    /// Install an IPA or unpacked .app bundle from the local filesystem
    Install {
        #[arg(help = "Path to the IPA file or unpacked .app directory")]
        ipa_path: String,
        #[arg(
            long,
            help = "Use streaming zip conduit for faster IPA installation (IPA files only)"
        )]
        streaming: bool,
    },
    /// Upgrade an installed app from a staged IPA
    Upgrade {
        #[arg(help = "Path to the IPA file")]
        ipa_path: String,
    },
    /// Archive an installed app by bundle ID
    Archive {
        #[arg(help = "Bundle ID (e.g. com.example.App)")]
        bundle_id: String,
    },
    /// Restore an archived app by bundle ID
    Restore {
        #[arg(help = "Bundle ID (e.g. com.example.App)")]
        bundle_id: String,
    },
    /// Show details for a single installed app
    Show {
        #[arg(help = "Bundle ID (e.g. com.apple.Preferences)")]
        bundle_id: String,
        #[arg(
            long,
            value_delimiter = ',',
            help = "Comma-separated return attributes to request from installation_proxy"
        )]
        attrs: Vec<String>,
    },
    /// Query an iOS 17+ InstallCoordinationProxy LaunchServices record
    InstallRecord {
        #[arg(help = "Bundle ID (e.g. com.apple.Preferences)")]
        bundle_id: String,
        #[arg(long, default_value_t = 30)]
        timeout_secs: u64,
        #[arg(
            long,
            requires = "rsd_address",
            help = "Observe original integer wire type and recovery after a zero-budget query on the same client"
        )]
        observe_zero_budget_recovery: bool,
        #[arg(
            long,
            requires = "observe_zero_budget_recovery",
            help = "Explicit already established RSD endpoint for the read-only observer"
        )]
        rsd_address: Option<std::net::SocketAddrV6>,
        #[arg(long, requires = "rsd_address")]
        rsd_proxy_port: Option<u16>,
    },
    /// List running app processes (iOS 17+ appservice)
    Processes {
        #[arg(long, help = "Only include processes marked as applications")]
        apps: bool,
        #[arg(
            long,
            help = "Only include processes whose name contains this substring, case-insensitive; blank values are ignored"
        )]
        name: Option<String>,
    },
    /// Kill a running process by PID (iOS 17+ appservice), or watch and kill bundle IDs on launch
    Kill {
        #[arg(
            required_unless_present = "watch",
            conflicts_with = "watch",
            help = "Process ID"
        )]
        pid: Option<u64>,
        #[arg(
            long,
            requires = "bundle_id",
            conflicts_with = "pid",
            help = "Watch applicationStateNotification: events and kill matching bundle IDs on launch until Ctrl-C"
        )]
        watch: bool,
        #[arg(
            long = "bundle-id",
            value_name = "BUNDLE_ID",
            requires = "watch",
            conflicts_with = "pid",
            help = "Bundle ID to watch and kill on launch (repeatable)"
        )]
        bundle_id: Vec<String>,
    },
    /// Send a signal to a process by PID (iOS 17+ appservice)
    Signal {
        #[arg(help = "Process ID")]
        pid: u64,
        #[arg(help = "Signal number (e.g. 9=SIGKILL, 15=SIGTERM, 17=SIGSTOP, 19=SIGCONT)")]
        signal: i64,
    },
    /// Kill processes by name pattern (iOS 17+ appservice)
    Pkill {
        #[arg(help = "Process name pattern (case-insensitive substring match)")]
        pattern: String,
        #[arg(
            long,
            default_value_t = 9,
            help = "Signal to send (default: 9 SIGKILL)"
        )]
        signal: i64,
    },
    /// Launch an app by bundle ID (iOS 17+ appservice)
    Launch {
        #[arg(help = "Bundle ID (e.g. com.example.App)")]
        bundle_id: String,
    },
    /// List CoreDevice appservice roots (iOS 17+ appservice)
    Roots,
    /// Spawn an executable through CoreDevice appservice (iOS 17+ appservice)
    Spawn {
        #[arg(help = "Executable path, e.g. /usr/bin/log")]
        executable: String,
        #[arg(last = true, allow_hyphen_values = true, help = "Arguments after --")]
        args: Vec<String>,
    },
    /// Fetch an app icon (CoreDevice iconservice on iOS 17+, SpringBoard on older devices)
    #[command(alias = "icon")]
    Icons {
        #[arg(help = "Bundle ID (e.g. com.example.App)")]
        bundle_id: String,
        #[arg(long, default_value = ".")]
        output_dir: String,
        #[arg(long, default_value_t = 60.0)]
        width: f64,
        #[arg(long, default_value_t = 60.0)]
        height: f64,
        // CoreDevice's FetchAppIconParams defaults to a 2x render scale.
        // Keep the CLI default aligned with the service (and pymobiledevice3)
        // rather than silently requesting a different image size.
        #[arg(long, default_value_t = 2.0)]
        scale: f64,
        /// Compatibility spelling retained for callers of the first CLI
        /// implementation.  CoreDevice itself defaults to allowing a
        /// placeholder; `--no-placeholder` is the explicit opt-out below.
        #[arg(long, hide = true, conflicts_with = "no_placeholder")]
        allow_placeholder: bool,
        #[arg(
            long = "no-placeholder",
            conflicts_with = "allow_placeholder",
            help = "Fail instead of returning a placeholder for apps without an icon"
        )]
        no_placeholder: bool,
        #[arg(long, help = "Overwrite existing icon files")]
        force: bool,
    },
    /// Wait for a process termination event (iOS 17+ appservice)
    Monitor {
        #[arg(help = "Process ID")]
        pid: u64,
        #[arg(long, default_value_t = 300)]
        timeout_secs: u64,
    },
    /// Uninstall an app by bundle ID
    Uninstall {
        #[arg(help = "Bundle ID (e.g. com.example.App)")]
        bundle_id: String,
    },
}

impl AppsCmd {
    #[cfg(test)]
    pub(crate) fn connected_async_state_bytes() -> usize {
        fn measure<F>(
            _: impl FnOnce(AppsSub, CommandDevice, Option<u64>, String, bool) -> F,
        ) -> usize {
            std::mem::size_of::<F>()
        }
        measure(Self::run_connected)
    }

    pub async fn run(self, udid: Option<String>, json: bool) -> Result<()> {
        let udid = udid.ok_or_else(|| anyhow::anyhow!("--udid required for apps commands"))?;

        if let AppsSub::InstallRecord {
            bundle_id,
            timeout_secs,
            observe_zero_budget_recovery: true,
            rsd_address: Some(address),
            rsd_proxy_port,
        } = &self.sub
        {
            return Box::pin(install_observer::run(
                &udid,
                bundle_id,
                *address,
                *rsd_proxy_port,
                *timeout_secs,
                json,
            ))
            .await;
        }

        let staged_install = matches!(
            &self.sub,
            AppsSub::Install {
                streaming: false,
                ..
            } | AppsSub::Upgrade { .. }
        );
        let kill_watch = matches!(&self.sub, AppsSub::Kill { watch: true, .. });
        let budget = apps_operation_budget(&self.sub);
        let scope = crate::cmd::tunnel::NativeScope::new()?;
        let operation = Box::pin(async {
            let (device, ios_major) = cancellable_apps_operation(
                Some(Duration::from_secs(30)),
                tokio::signal::ctrl_c(),
                async {
                    let connected = if apps_subcommand_requires_version_probe(&self.sub) {
                        let version = Box::pin(probe_product_version(&udid)).await?;
                        if matches!(
                            &self.sub,
                            AppsSub::List {
                                coredevice: true,
                                ..
                            }
                        ) && version.major < 17
                        {
                            return Err(crate::output::unsupported_cli_decision(
                                "--coredevice requires iOS 17 or later",
                            ));
                        }
                        let device = if apps_subcommand_prefers_tunnel(&self.sub, version.major) {
                            let connected = tokio::time::timeout(
                                Duration::from_secs(30),
                                Box::pin(scope.connect(&udid, ios_core::TunMode::Userspace)),
                            )
                            .await
                            .context("apps native setup deadline")??;
                            CommandDevice::Scoped(Box::new(connected))
                        } else {
                            CommandDevice::Plain(Box::new(
                                Box::pin(connect_lockdown_only(&udid)).await?,
                            ))
                        };
                        (device, Some(version.major))
                    } else {
                        (
                            CommandDevice::Plain(Box::new(
                                Box::pin(connect_lockdown_only(&udid)).await?,
                            )),
                            None,
                        )
                    };
                    Ok(connected)
                },
            )
            .await?;
            // Preserve the existing heap-backed boundary for the large match.
            Box::pin(Self::run_connected(self.sub, device, ios_major, udid, json)).await
        });
        // Staged installs and `kill --watch` own their cancellation signal directly.
        let result = if staged_install || kill_watch {
            operation.await
        } else {
            cancellable_apps_operation(budget, tokio::signal::ctrl_c(), operation).await
        };
        crate::cmd::test_workflow::combine_results(
            result,
            scope.close(Duration::from_secs(15)).await,
            "apps original native retirement failed",
        )
    }

    async fn run_connected(
        sub: AppsSub,
        device: CommandDevice,
        ios_major: Option<u64>,
        udid: String,
        json: bool,
    ) -> Result<()> {
        let skip_tunnel = device.tunnel_handle().is_none();

        match sub {
            AppsSub::List {
                app_type,
                coredevice,
            } => {
                if coredevice {
                    if ios_major.is_some_and(|major| major < 17) {
                        return Err(crate::output::unsupported_cli_decision(
                            "--coredevice requires iOS 17 or later",
                        ));
                    }
                    let mut client = connect_appservice(&device, &udid).await?;
                    let apps = client
                        .list_apps(ios_core::apps::appservice::ListAppsOptions::default())
                        .await?;

                    if json {
                        let list: Vec<_> = apps.iter().map(coredevice_app_to_json).collect();
                        crate::output::outln!("{}", serde_json::to_string_pretty(&list)?);
                    } else {
                        for app in &apps {
                            crate::output::outln!(
                                "{:<45} {} ({})",
                                app.bundle_id,
                                app.name.as_deref().unwrap_or("-"),
                                app.version.as_deref().unwrap_or("-")
                            );
                        }
                    }
                    return Ok(());
                }

                let stream = device
                    .connect_service(ios_core::apps::INSTALLATION_PROXY_SERVICE)
                    .await?;
                let mut proxy = ios_core::apps::InstallationProxy::new(stream);

                let apps = match parse_app_type(&app_type)? {
                    AppType::User => proxy.list_user_apps().await?,
                    AppType::System => proxy.list_system_apps().await?,
                    AppType::Hidden => proxy.list_hidden_apps().await?,
                    AppType::All => proxy.list_all_apps().await?,
                    AppType::FileSharing => proxy.list_file_sharing_apps().await?,
                };

                if json {
                    let list: Vec<_> = apps
                        .iter()
                        .map(|a| {
                            serde_json::json!({
                                "bundle_id":    a.bundle_id,
                                "display_name": a.display_name,
                                "version":      a.version,
                                "app_type":     a.app_type,
                            })
                        })
                        .collect();
                    crate::output::outln!("{}", serde_json::to_string_pretty(&list)?);
                } else {
                    for a in &apps {
                        crate::output::outln!(
                            "{:<45} {} ({})",
                            a.bundle_id,
                            a.display_name,
                            a.version
                        );
                    }
                }
            }
            AppsSub::Install {
                ipa_path,
                streaming,
            } => {
                let source_path = std::path::Path::new(&ipa_path);

                // Use streaming zip conduit for IPA files when --streaming is set
                if streaming {
                    if source_path.extension().and_then(|e| e.to_str()) != Some("ipa") {
                        return Err(anyhow::anyhow!(
                            "--streaming only supports .ipa files, not directories"
                        ));
                    }

                    // Try streaming zip conduit service
                    let svc_name = if skip_tunnel {
                        ios_core::apps::zipconduit::SERVICE_NAME
                    } else {
                        ios_core::apps::zipconduit::RSD_SERVICE_NAME
                    };

                    let operation = async {
                        let stream = if skip_tunnel {
                            device
                                .connect_service_with_timeout(svc_name, Duration::from_secs(30))
                                .await
                                .context("failed to connect streaming_zip_conduit service")?
                        } else {
                            tokio::time::timeout(
                                Duration::from_secs(30),
                                device.connect_rsd_service(svc_name),
                            )
                            .await
                            .context("ZIP conduit RSD setup deadline")?
                            .context("failed to connect streaming_zip_conduit RSD service")?
                        };

                        crate::output::write_error_line(format_args!(
                            "Installing via streaming zip conduit..."
                        ))?;
                        ios_core::apps::install_ipa_owned_with_timeout(
                            stream,
                            source_path,
                            Some(Box::new(streaming_install::write_progress)),
                            Duration::from_secs(300),
                        )
                        .await
                        .context("streaming zip conduit install failed")?;
                        Ok::<_, anyhow::Error>(())
                    };
                    tokio::select! {biased;
                        signal=tokio::signal::ctrl_c()=>{signal?;return Err(anyhow::Error::new(ios_core::OperationCancelled::new()).context("streaming IPA install cancelled; device effect unknown"));}
                        result=operation=>result?,
                    }
                    mutation_output::emit(
                        &Mutation::Install {
                            path: &ipa_path,
                            streaming: true,
                        },
                        json,
                    )?;
                    return Ok(());
                }

                let install_paths = build_install_paths(source_path)?;

                Box::pin(install_staged_package(
                    |service| async {
                        device
                            .connect_service_with_timeout(service, Duration::from_secs(30))
                            .await
                            .map_err(Into::into)
                    },
                    source_path,
                    &install_paths,
                    false,
                    Duration::from_secs(300),
                    tokio::signal::ctrl_c(),
                ))
                .await?;
                mutation_output::emit(
                    &Mutation::Install {
                        path: &ipa_path,
                        streaming: false,
                    },
                    json,
                )?;
            }
            AppsSub::Upgrade { ipa_path } => {
                let source_path = std::path::Path::new(&ipa_path);
                let install_paths = build_install_paths(source_path)?;
                if install_paths.is_directory {
                    return Err(anyhow::anyhow!(
                        "apps upgrade currently supports IPA input only: {}",
                        source_path.display()
                    ));
                }

                Box::pin(install_staged_package(
                    |service| async {
                        device
                            .connect_service_with_timeout(service, Duration::from_secs(30))
                            .await
                            .map_err(Into::into)
                    },
                    source_path,
                    &install_paths,
                    true,
                    Duration::from_secs(300),
                    tokio::signal::ctrl_c(),
                ))
                .await?;
                mutation_output::emit(&Mutation::Upgrade { path: &ipa_path }, json)?;
            }
            AppsSub::Archive { bundle_id } => {
                let stream = device
                    .connect_service(ios_core::apps::INSTALLATION_PROXY_SERVICE)
                    .await?;
                let mut proxy = ios_core::apps::InstallationProxy::new(stream);
                proxy.archive(&bundle_id).await?;
                mutation_output::emit(
                    &Mutation::Archive {
                        bundle_id: &bundle_id,
                    },
                    json,
                )?;
            }
            AppsSub::Restore { bundle_id } => {
                let stream = device
                    .connect_service(ios_core::apps::INSTALLATION_PROXY_SERVICE)
                    .await?;
                let mut proxy = ios_core::apps::InstallationProxy::new(stream);
                proxy.restore(&bundle_id).await?;
                mutation_output::emit(
                    &Mutation::Restore {
                        bundle_id: &bundle_id,
                    },
                    json,
                )?;
            }
            AppsSub::Show { bundle_id, attrs } => {
                let stream = device
                    .connect_service(ios_core::apps::INSTALLATION_PROXY_SERVICE)
                    .await?;
                let mut proxy = ios_core::apps::InstallationProxy::new(stream);
                let attr_refs: Vec<&str> = attrs.iter().map(String::as_str).collect();
                let app = proxy
                    .lookup_app_with_attributes(&bundle_id, &attr_refs)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("app not found: {bundle_id}"))?;
                let app_json = app_to_json_with_attrs(&app, &attrs);

                if json {
                    crate::output::outln!("{}", serde_json::to_string_pretty(&app_json)?);
                } else {
                    print_app_details(&app_json)?;
                }
            }
            AppsSub::InstallRecord {
                bundle_id,
                timeout_secs,
                ..
            } => {
                let timeout = Duration::from_secs(timeout_secs);
                let result = tokio::time::timeout(timeout, async {
                    let (xpc, metadata) = device
                        .connect_xpc_service_with_metadata(
                            ios_core::installcoordination::SERVICE_NAME,
                        )
                        .await
                        .context("InstallCoordinationProxy requires an iOS 17+ RSD service")?;
                    if metadata.resolved_service_name != ios_core::installcoordination::SERVICE_NAME
                    {
                        anyhow::bail!(
                            "InstallCoordinationProxy resolved unsupported service {}",
                            metadata.resolved_service_name
                        );
                    }
                    let mut proxy =
                        ios_core::installcoordination::InstallCoordinationProxy::with_timeout(
                            xpc, timeout,
                        );
                    Ok::<_, anyhow::Error>(proxy.query(&bundle_id).await?)
                })
                .await
                .with_context(|| format!("install-record timed out after {timeout:?}"))??;
                let output = install_record_to_json(&result);
                if json {
                    crate::output::outln!("{}", serde_json::to_string_pretty(&output)?);
                } else {
                    crate::output::outln!("DB UUID: {}", result.db_uuid);
                    crate::output::outln!("DB sequence: {}", result.db_sequence);
                    crate::output::outln!(
                        "Install path: {}",
                        result.install_path.as_deref().unwrap_or("-")
                    );
                    crate::output::outln!(
                        "Persistent identifier: {}",
                        hex::encode(&result.persistent_identifier)
                    );
                    if !result.extra.is_empty() {
                        crate::output::outln!("Extra fields: {}", result.extra.len());
                    }
                }
            }
            AppsSub::Processes { apps, name } => {
                let processes = match connect_appservice(&device, &udid).await {
                    Ok(mut client) => client.list_processes().await?,
                    Err(e) if should_fallback_to_instruments(&e) => {
                        let stream = connect_apps_instruments(&device, ios_major).await?;
                        let mut di = ios_core::instruments::DeviceInfoClient::connect(stream)
                            .await
                            .context("DTX error")?;
                        di.running_processes()
                            .await
                            .context("runningProcesses error")?
                            .into_iter()
                            .map(|p| ios_core::apps::RunningAppProcess {
                                pid: p.pid,
                                bundle_id: None,
                                name: p.name,
                                executable: Some(p.real_app_name),
                                is_application: Some(p.is_application),
                            })
                            .collect()
                    }
                    Err(e) => return Err(e.into()),
                };
                let processes = filter_running_processes(processes, apps);
                let processes = filter_running_processes_by_name(processes, name.as_deref());

                if json {
                    let list: Vec<_> = processes
                        .iter()
                        .map(|p| {
                            serde_json::json!({
                                "pid": p.pid,
                                "bundle_id": p.bundle_id,
                                "name": p.name,
                                "executable": p.executable,
                                "is_application": p.is_application,
                            })
                        })
                        .collect();
                    crate::output::outln!("{}", serde_json::to_string_pretty(&list)?);
                } else {
                    for process in &processes {
                        let bundle = process.bundle_id.as_deref().unwrap_or("-");
                        crate::output::outln!("{:<8} {:<45} {}", process.pid, bundle, process.name);
                    }
                }
            }
            AppsSub::Kill {
                pid,
                watch,
                bundle_id,
            } => {
                if watch {
                    Box::pin(run_kill_watch(&device, ios_major, bundle_id, json)).await?;
                    return Ok(());
                }
                let pid = pid.ok_or_else(|| {
                    crate::output::input_decision(
                        "apps kill requires a <PID> or --watch --bundle-id <BUNDLE_ID>",
                    )
                })?;
                match connect_appservice(&device, &udid).await {
                    Ok(mut client) => client.kill_process(pid).await?,
                    Err(e) if should_fallback_to_instruments(&e) => {
                        let stream = connect_apps_instruments(&device, ios_major).await?;
                        let mut pc =
                            ios_core::instruments::process_control::ProcessControl::connect(stream)
                                .await
                                .context("DTX error")?;
                        pc.kill(pid).await.context("kill error")?;
                    }
                    Err(e) => return Err(e.into()),
                }
                mutation_output::emit(&Mutation::Kill { pid }, json)?;
            }
            AppsSub::Signal { pid, signal } => match connect_appservice(&device, &udid).await {
                Ok(mut client) => {
                    client.send_signal(pid, signal).await?;
                    mutation_output::emit(&Mutation::Signal { pid, signal }, json)?;
                }
                Err(e) if should_fallback_to_instruments(&e) => {
                    return Err(anyhow::Error::new(e).context(
                            "arbitrary signal sending requires iOS 17+ appservice (not available on this device); \
                             use 'apps kill' for SIGKILL which supports DTX fallback"
                        ));
                }
                Err(e) => return Err(e.into()),
            },
            AppsSub::Pkill { pattern, signal } => {
                let processes = match connect_appservice(&device, &udid).await {
                    Ok(mut client) => client.list_processes().await?,
                    Err(e) if should_fallback_to_instruments(&e) => {
                        let stream = connect_apps_instruments(&device, ios_major).await?;
                        let mut di = ios_core::instruments::DeviceInfoClient::connect(stream)
                            .await
                            .context("DTX error")?;
                        di.running_processes()
                            .await
                            .context("runningProcesses error")?
                            .into_iter()
                            .map(|p| ios_core::apps::RunningAppProcess {
                                pid: p.pid,
                                bundle_id: None,
                                name: p.name,
                                executable: Some(p.real_app_name),
                                is_application: Some(p.is_application),
                            })
                            .collect()
                    }
                    Err(e) => return Err(e.into()),
                };

                let device_ref = &device;
                let udid_ref = udid.as_str();
                mutation_output::signal_matches(&processes, &pattern, signal, json,
                    |pid| async move {
                        match connect_appservice(device_ref, udid_ref).await {
                            Ok(mut client) => client.send_signal(pid, signal).await?,
                            Err(e) if should_fallback_to_instruments(&e) => {
                                if !pkill_signal_allows_instruments_fallback(signal) {
                                    return Err(anyhow::Error::new(e).context(format!(
                                        "apps pkill --signal {signal} requires iOS 17+ appservice \
                                         because Instruments fallback only supports SIGKILL (9)"
                                    )));
                                }
                                let stream=connect_apps_instruments(device_ref,ios_major).await?;
                                let mut pc = ios_core::instruments::process_control::ProcessControl::connect(stream)
                                    .await
                                    .context("DTX error")?;
                                pc.kill(pid)
                                    .await
                                    .context("kill error")?;
                            }
                            Err(e) => return Err(e.into()),
                        }
                        Ok(())
                    },
                    |record| crate::output::write_formatted(format_args!("{record}")),
                ).await?;
            }
            AppsSub::Launch { bundle_id } => {
                let pid = match connect_appservice(&device, &udid).await {
                    Ok(mut client) => client.launch_application(&bundle_id).await?,
                    Err(e) if should_fallback_to_instruments(&e) => {
                        use std::collections::HashMap;

                        let stream = connect_apps_instruments(&device, ios_major).await?;
                        let mut pc =
                            ios_core::instruments::process_control::ProcessControl::connect(stream)
                                .await
                                .context("DTX error")?;
                        let env = HashMap::new();
                        Some(
                            pc.launch(&bundle_id, &[], &env)
                                .await
                                .context("launch error")?,
                        )
                    }
                    Err(e) => return Err(e.into()),
                };
                mutation_output::emit(
                    &Mutation::Launch {
                        bundle_id: &bundle_id,
                        pid,
                    },
                    json,
                )?;
            }
            AppsSub::Roots => {
                let mut client = connect_appservice(&device, &udid).await?;
                let roots = client.list_roots().await?;
                let roots_json = xpc_value_to_json(&roots);
                crate::output::outln!("{}", serde_json::to_string_pretty(&roots_json)?);
            }
            AppsSub::Spawn { executable, args } => {
                let mut client = connect_appservice(&device, &udid).await?;
                let pid = client.spawn_executable(&executable, &args).await?;
                let output = serde_json::json!({
                    "executable": executable,
                    "arguments": args,
                    "pid": pid,
                });
                if json {
                    crate::output::outln!("{}", serde_json::to_string_pretty(&output)?);
                } else if let Some(pid) = pid {
                    crate::output::outln!("Spawned {executable} (pid {pid})");
                } else {
                    crate::output::outln!("Spawned {executable}");
                }
            }
            AppsSub::Icons {
                bundle_id,
                output_dir,
                width,
                height,
                scale,
                allow_placeholder,
                no_placeholder,
                force,
            } => {
                validate_bundle_id_for_output(&bundle_id)?;
                let output_dir = std::path::PathBuf::from(output_dir);
                tokio::fs::create_dir_all(&output_dir).await?;
                // Preserve the historical --allow-placeholder spelling while
                // matching CoreDevice's upstream default (allow=true).
                let allow_placeholder = allow_placeholder || !no_placeholder;
                let results = if ios_major.is_some_and(|major| major >= 17) {
                    let (xpc, metadata) = device
                        .connect_xpc_service_with_metadata(ios_core::iconservice::SERVICE_NAME)
                        .await
                        .context("CoreDevice icon service is unavailable on this device")?;
                    let mut client = ios_core::iconservice::IconServiceClient::new_with_features(
                        xpc,
                        metadata.features,
                    );
                    let icon = client
                        .fetch_icon(
                            Some(&bundle_id),
                            None,
                            width,
                            height,
                            scale,
                            allow_placeholder,
                        )
                        .await?;
                    let output_path = app_icon_output_path(&output_dir, &bundle_id, 0);
                    crate::cmd::file::write_local_bytes_atomic(&output_path, &icon.png_data, force)
                        .await?;
                    vec![coredevice_icon_result_to_json(
                        &bundle_id,
                        0,
                        &output_path,
                        &icon,
                    )]
                } else {
                    // Legacy SpringBoard remains the explicit pre-iOS 17
                    // fallback. It has no size/scale controls, so the output
                    // reports the raw PNG and the requested values are not
                    // silently claimed as device metadata.
                    let stream = device
                        .connect_service(ios_core::springboard::SERVICE_NAME)
                        .await
                        .context("failed to connect legacy SpringBoard icon service")?;
                    let mut springboard = ios_core::springboard::SpringboardClient::new(stream);
                    let png = springboard.get_icon_png_data(&bundle_id).await?;
                    let output_path = app_icon_output_path(&output_dir, &bundle_id, 0);
                    crate::cmd::file::write_local_bytes_atomic(&output_path, &png, force).await?;
                    vec![serde_json::json!({
                        "bundle_id": bundle_id,
                        "index": 0,
                        "output": output_path.display().to_string(),
                        "bytes": png.len(),
                        "sha256": sha256_hex(&png),
                        "format": "png",
                        "transport": "springboard",
                    })]
                };

                if json {
                    crate::output::outln!("{}", serde_json::to_string_pretty(&results)?);
                } else {
                    for result in &results {
                        crate::output::outln!(
                            "{}",
                            result
                                .get("output")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("-")
                        );
                    }
                }
            }
            AppsSub::Monitor { pid, timeout_secs } => {
                let mut client = connect_appservice(&device, &udid).await?;
                let termination = tokio::time::timeout(
                    std::time::Duration::from_secs(timeout_secs),
                    client.monitor_process_termination(pid),
                )
                .await
                .with_context(|| format!("timed out waiting for process {pid} termination"))??;
                let output = process_termination_to_json(&termination);
                crate::output::outln!("{}", serde_json::to_string_pretty(&output)?);
            }
            AppsSub::Uninstall { bundle_id } => {
                let stream = device
                    .connect_service(ios_core::apps::INSTALLATION_PROXY_SERVICE)
                    .await?;
                let mut proxy = ios_core::apps::InstallationProxy::new(stream);
                proxy.uninstall(&bundle_id).await?;
                mutation_output::emit(
                    &Mutation::Uninstall {
                        bundle_id: &bundle_id,
                    },
                    json,
                )?;
            }
        }
        Ok(())
    }
}

async fn run_kill_watch(
    device: &ios_core::ConnectedDevice,
    ios_major: Option<u64>,
    bundle_ids: Vec<String>,
    json: bool,
) -> Result<()> {
    use ios_core::dtx::{archived_object, SharedDtxConnection};
    use ios_core::instruments::notifications::SharedNotificationClient;
    use std::collections::{HashMap, HashSet};

    if bundle_ids.is_empty() {
        return Err(crate::output::input_decision(
            "--watch requires at least one --bundle-id",
        ));
    }

    let watched_bundles: HashSet<String> = bundle_ids.iter().cloned().collect();
    let exec_names: HashMap<String, String> = resolve_bundle_exec_names(device, &bundle_ids).await;

    let stream = connect_apps_instruments(device, ios_major).await?;
    let shared = SharedDtxConnection::new(stream);
    let mut notifications = SharedNotificationClient::connect(&shared)
        .await
        .context("DTX mobile notifications error")?;
    let proc_ctrl = shared
        .request_channel(ios_core::instruments::PROCESS_CTRL_SVC)
        .await
        .context("DTX process control error")?;

    crate::output::write_error_line(format_args!(
        "Watching applicationStateNotification: for {} bundle ID(s) (Ctrl+C to stop)...",
        watched_bundles.len()
    ))?;

    let mut result = Ok(());
    loop {
        let next = tokio::select! {
            biased;
            signal = tokio::signal::ctrl_c() => {
                if let Err(err) = signal {
                    result = Err(anyhow::Error::new(err).context("apps kill --watch signal error"));
                }
                break;
            }
            event = notifications.next_notification() => event,
        };

        let event = match next {
            Ok(event) => event,
            Err(err) => {
                result = Err(anyhow::Error::new(err).context("DTX notification stream error"));
                break;
            }
        };

        let Some((pid, target)) =
            match_app_state_kill_target(&event, &watched_bundles, &exec_names)
        else {
            continue;
        };

        let pid_arg = archived_object(ios_core::archive_int(pid as i64));
        if let Err(err) = proc_ctrl.method_call_async("killPid:", &[pid_arg]).await {
            result = Err(anyhow::Error::new(err).context("DTX killPid: error"));
            break;
        }

        if json {
            let line = serde_json::json!({
                "process": target,
                "pid": pid,
                "killed": true,
            });
            crate::output::write_formatted(format_args!("{line}\n"))?;
        } else {
            crate::output::write_formatted(format_args!("Killed {target} (pid {pid})\n"))?;
        }
    }

    let _ = notifications.disable().await;
    let _ = shared.close(Duration::from_secs(2)).await;
    result
}

async fn resolve_bundle_exec_names(
    device: &ios_core::ConnectedDevice,
    bundle_ids: &[String],
) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let stream = match device
        .connect_service_with_timeout(
            ios_core::apps::INSTALLATION_PROXY_SERVICE,
            Duration::from_secs(15),
        )
        .await
    {
        Ok(stream) => stream,
        Err(err) => {
            tracing::warn!(
                error = %ios_core::redaction::diagnostic_error(&err),
                "could not resolve CFBundleExecutable names; matching bundle IDs directly"
            );
            return map;
        }
    };
    let mut proxy = ios_core::apps::InstallationProxy::new(stream);
    for bundle_id in bundle_ids {
        match proxy
            .lookup_app_with_attributes(bundle_id, &["CFBundleExecutable"])
            .await
        {
            Ok(Some(app)) => {
                if let Some(exec_name) = app
                    .extra
                    .get("CFBundleExecutable")
                    .and_then(plist::Value::as_string)
                    .filter(|name| !name.is_empty())
                {
                    map.insert(exec_name.to_string(), bundle_id.clone());
                }
            }
            Ok(None) => {
                tracing::warn!(
                    bundle = %ios_core::redaction::diagnostic_id(bundle_id),
                    "bundle ID not currently installed; watching for future bundle ID notifications"
                );
            }
            Err(err) => {
                tracing::warn!(
                    error = %ios_core::redaction::diagnostic_error(&err),
                    "CFBundleExecutable lookup failed; continuing watch"
                );
                break;
            }
        }
    }
    map
}

fn match_app_state_kill_target(
    event: &ios_core::instruments::NotificationEvent,
    bundle_ids: &std::collections::HashSet<String>,
    exec_names: &std::collections::HashMap<String, String>,
) -> Option<(u64, String)> {
    use ios_core::dtx::NSObject;

    if event.selector != "applicationStateNotification:" {
        return None;
    }
    let NSObject::Dict(dict) = &event.payload else {
        return None;
    };
    let pid = match dict.get("pid") {
        Some(NSObject::Int(n)) if *n > 0 => *n as u64,
        Some(NSObject::Uint(n)) if *n > 0 => *n,
        _ => return None,
    };

    if let Some(NSObject::String(desc)) = dict.get("state_description") {
        if !desc.to_ascii_lowercase().contains("running") {
            return None;
        }
    } else if let Some(state_num) = dict.get("State").or_else(|| dict.get("state")) {
        match state_num {
            NSObject::Int(n) if *n < 4 => return None,
            NSObject::Uint(n) if *n < 4 => return None,
            _ => {}
        }
    }

    for key in [
        "ApplicationBundleIdentifier",
        "bundleIdentifier",
        "bundleID",
        "bundle_id",
        "SBApplicationStateDisplayIDKey",
        "displayID",
    ] {
        if let Some(NSObject::String(id)) = dict.get(key) {
            if bundle_ids.contains(id) {
                return Some((pid, id.clone()));
            }
        }
    }

    for key in ["execName", "appName"] {
        if let Some(NSObject::String(name)) = dict.get(key) {
            if let Some(bundle_id) = exec_names.get(name) {
                return Some((pid, bundle_id.clone()));
            }
            if bundle_ids.contains(name) {
                return Some((pid, name.clone()));
            }
        }
    }

    None
}

async fn connect_apps_instruments(
    device: &ios_core::ConnectedDevice,
    major: Option<u64>,
) -> Result<ios_core::device::ServiceStream> {
    let major = major.ok_or_else(|| {
        anyhow::anyhow!("apps instruments fallback requires observed device version")
    })?;
    if major >= 17 {
        device
            .connect_rsd_service(ios_core::instruments::SERVICE_IOS17)
            .await
            .map_err(Into::into)
    } else {
        match device
            .connect_service(ios_core::instruments::SERVICE_IOS14)
            .await
        {
            Ok(stream) => Ok(stream),
            Err(_) => device
                .connect_service(ios_core::instruments::SERVICE_LEGACY)
                .await
                .map_err(Into::into),
        }
    }
}

fn apps_operation_budget(sub: &AppsSub) -> Option<Duration> {
    match sub {
        AppsSub::Monitor { .. } | AppsSub::Kill { watch: true, .. } => None,
        AppsSub::Install { .. }
        | AppsSub::Upgrade { .. }
        | AppsSub::Archive { .. }
        | AppsSub::Restore { .. }
        | AppsSub::Uninstall { .. } => Some(Duration::from_secs(300)),
        AppsSub::InstallRecord { timeout_secs, .. } => Some(Duration::from_secs(*timeout_secs)),
        _ => Some(Duration::from_secs(30)),
    }
}

fn apps_subcommand_requires_version_probe(sub: &AppsSub) -> bool {
    matches!(
        sub,
        AppsSub::List {
            coredevice: true,
            ..
        } | AppsSub::Processes { .. }
            | AppsSub::InstallRecord { .. }
            | AppsSub::Kill { .. }
            | AppsSub::Signal { .. }
            | AppsSub::Pkill { .. }
            | AppsSub::Launch { .. }
            | AppsSub::Roots
            | AppsSub::Spawn { .. }
            | AppsSub::Icons { .. }
            | AppsSub::Monitor { .. }
    )
}

fn apps_subcommand_prefers_tunnel(sub: &AppsSub, ios_major: u64) -> bool {
    ios_major >= 17
        && matches!(
            sub,
            AppsSub::List {
                coredevice: true,
                ..
            } | AppsSub::Processes { .. }
                | AppsSub::InstallRecord { .. }
                | AppsSub::Kill { .. }
                | AppsSub::Signal { .. }
                | AppsSub::Pkill { .. }
                | AppsSub::Launch { .. }
                | AppsSub::Roots
                | AppsSub::Spawn { .. }
                | AppsSub::Icons { .. }
                | AppsSub::Monitor { .. }
        )
}

async fn connect_appservice(
    device: &ios_core::ConnectedDevice,
    udid: &str,
) -> Result<ios_core::apps::AppServiceClient, CoreError> {
    let (xpc, metadata) = tokio::time::timeout(
        Duration::from_secs(30),
        device.connect_xpc_service_with_metadata(ios_core::apps::APPSERVICE_SERVICE),
    )
    .await
    .map_err(|error| CoreError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, error)))??;
    let mut client = ios_core::apps::AppServiceClient::new_with_features(
        xpc,
        udid.to_string(),
        metadata.features,
    );
    client.set_request_timeout(Some(Duration::from_secs(30)));
    Ok(client)
}

fn should_fallback_to_instruments(err: &CoreError) -> bool {
    match err {
        CoreError::Xpc(ios_core::XpcError::ServiceNotFound(service)) => matches!(
            service.as_str(),
            ios_core::apps::APPSERVICE_SERVICE | "com.apple.coredevice.appservice.shim.remote"
        ),
        CoreError::Unsupported(message) => {
            message.contains("service 'com.apple.coredevice.appservice' not found")
                || message.contains("RSD not available")
        }
        _ => false,
    }
}

fn pkill_signal_allows_instruments_fallback(signal: i64) -> bool {
    signal == 9
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppType {
    User,
    System,
    Hidden,
    All,
    FileSharing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallPaths {
    temp_remote_path: String,
    final_remote_path: String,
    package_path: String,
    is_directory: bool,
}

fn build_install_paths(path: &std::path::Path) -> Result<InstallPaths> {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "install path must include a file or bundle name: {}",
                path.display()
            )
        })?;
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("failed to inspect install path {}", path.display()))?;
    let is_directory = metadata.is_dir();

    if is_directory {
        if !file_name.ends_with(".app") {
            return Err(anyhow::anyhow!(
                "app directory installs require a .app bundle: {}",
                path.display()
            ));
        }
    } else if !metadata.is_file() || !file_name.ends_with(".ipa") {
        return Err(anyhow::anyhow!(
            "install path must be an .ipa file or unpacked .app directory: {}",
            path.display()
        ));
    }

    Ok(InstallPaths {
        temp_remote_path: format!("/PublicStaging/{file_name}.upload"),
        final_remote_path: format!("/PublicStaging/{file_name}"),
        package_path: format!("/PublicStaging/{file_name}"),
        is_directory,
    })
}

async fn cancellable_apps_operation<T>(
    budget: Option<Duration>,
    stop: impl std::future::Future<Output = std::io::Result<()>>,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let bounded = async {
        match budget {
            Some(budget) => finite_service_operation(budget, operation).await,
            None => operation.await,
        }
    };
    tokio::select! { biased;
        signal = stop => {
            signal.context("apps cancellation signal failed")?;
            Err(anyhow::Error::new(ios_core::OperationCancelled::new())
                .context("apps command cancelled; device effects may be unknown"))
        },
        result = bounded => result,
    }
}

async fn install_staged_package<C, F, S>(
    mut connect: C,
    source: &std::path::Path,
    paths: &InstallPaths,
    upgrade: bool,
    budget: Duration,
    stop: impl std::future::Future<Output = std::io::Result<()>>,
) -> Result<()>
where
    C: FnMut(&'static str) -> F,
    F: std::future::Future<Output = Result<S>>,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut staging_started = false;
    let operation = async {
        let mut afc = ios_core::afc::AfcClient::new(connect("com.apple.afc").await?);
        ensure_remote_dir(&mut afc, "/PublicStaging").await?;
        // From this point even a partial upload needs cleanup on a fresh stream.
        staging_started = true;
        if paths.is_directory {
            remove_staged_path(&mut afc, &paths.final_remote_path, true).await?;
            stage_app_bundle(&mut afc, source, &paths.final_remote_path).await?;
        } else {
            remove_staged_path(&mut afc, &paths.temp_remote_path, false).await?;
            remove_staged_path(&mut afc, &paths.final_remote_path, false).await?;
            let mut file = tokio::fs::File::open(source).await?;
            afc.write_file_from_reader(&paths.temp_remote_path, &mut file)
                .await?;
            afc.rename(&paths.temp_remote_path, &paths.final_remote_path)
                .await?;
        }
        drop(afc);
        let stream = connect(ios_core::apps::INSTALLATION_PROXY_SERVICE).await?;
        let mut proxy = ios_core::apps::InstallationProxy::new(stream);
        if upgrade {
            proxy
                .upgrade_with_timeout(&paths.package_path, budget)
                .await?;
        } else {
            proxy
                .install_with_timeout(&paths.package_path, budget)
                .await?;
        }
        Ok(())
    };
    let primary = cancellable_apps_operation(Some(budget), stop, operation).await;
    if !staging_started {
        return primary;
    }
    // The original operation is dropped before reconnecting. Its partial AFC
    // framing and late installation replies are never reused by cleanup.
    let cleanup = finite_service_operation(Duration::from_secs(5), async {
        let mut afc = ios_core::afc::AfcClient::new(connect("com.apple.afc").await?);
        let temporary = if paths.is_directory {
            Ok(())
        } else {
            remove_staged_path(&mut afc, &paths.temp_remote_path, false).await
        };
        let final_path =
            remove_staged_path(&mut afc, &paths.final_remote_path, paths.is_directory).await;
        crate::cmd::test_workflow::combine_results(
            temporary,
            final_path,
            "final staging path cleanup failed",
        )
    })
    .await;
    crate::cmd::test_workflow::combine_results(
        primary,
        cleanup,
        "staged app payload cleanup failed",
    )
}

async fn remove_staged_path<S>(
    afc: &mut ios_core::afc::AfcClient<S>,
    path: &str,
    is_directory: bool,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    if !is_directory {
        return match afc.remove(path).await {
            Ok(()) => Ok(()),
            Err(ios_core::afc::AfcError::Status(ios_core::afc::AfcStatusCode::ObjectNotFound)) => {
                Ok(())
            }
            Err(err) => Err(err.into()),
        };
    }

    for _ in 0..5 {
        match afc.remove_all(path).await {
            Ok(()) => {}
            Err(ios_core::afc::AfcError::Status(ios_core::afc::AfcStatusCode::ObjectNotFound)) => {
                return Ok(())
            }
            Err(err) => return Err(err.into()),
        }

        match afc.remove(path).await {
            Ok(()) => return Ok(()),
            Err(ios_core::afc::AfcError::Status(ios_core::afc::AfcStatusCode::ObjectNotFound)) => {
                return Ok(())
            }
            Err(ios_core::afc::AfcError::Status(
                ios_core::afc::AfcStatusCode::DirNotEmpty
                | ios_core::afc::AfcStatusCode::ObjectBusy
                | ios_core::afc::AfcStatusCode::OpWouldBlock,
            )) => {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            Err(err) => return Err(err.into()),
        }

        match afc.stat(path).await {
            Err(ios_core::afc::AfcError::Status(ios_core::afc::AfcStatusCode::ObjectNotFound)) => {
                return Ok(())
            }
            Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
            Err(err) => return Err(err.into()),
        }
    }

    Err(anyhow::anyhow!(
        "staged app bundle still exists after recursive cleanup: {path}"
    ))
}

async fn stage_app_bundle<S>(
    afc: &mut ios_core::afc::AfcClient<S>,
    local_root: &std::path::Path,
    remote_root: &str,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    ensure_remote_dir(afc, remote_root).await?;

    let mut stack = vec![(local_root.to_path_buf(), remote_root.to_string())];
    while let Some((local_dir, remote_dir)) = stack.pop() {
        ensure_remote_dir(afc, &remote_dir).await?;

        let mut entries = tokio::fs::read_dir(&local_dir).await.with_context(|| {
            format!(
                "failed to read app bundle directory {}",
                local_dir.display()
            )
        })?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .with_context(|| format!("failed to enumerate {}", local_dir.display()))?
        {
            let local_path = entry.path();
            let file_type = entry
                .file_type()
                .await
                .with_context(|| format!("failed to inspect {}", local_path.display()))?;
            let entry_name = entry.file_name();
            let remote_path = join_remote_path(&remote_dir, &entry_name)?;

            if file_type.is_dir() {
                stack.push((local_path, remote_path));
                continue;
            }

            if file_type.is_file() {
                let mut file = tokio::fs::File::open(&local_path)
                    .await
                    .with_context(|| format!("open {}", local_path.display()))?;
                afc.write_file_from_reader(&remote_path, &mut file)
                    .await
                    .with_context(|| format!("failed to upload {}", remote_path))?;
                continue;
            }

            if file_type.is_symlink() {
                return Err(anyhow::anyhow!(
                    "symbolic links are not supported inside app bundles: {}",
                    local_path.display()
                ));
            }

            return Err(anyhow::anyhow!(
                "unsupported app bundle entry type: {}",
                local_path.display()
            ));
        }
    }

    Ok(())
}

async fn ensure_remote_dir<S>(afc: &mut ios_core::afc::AfcClient<S>, path: &str) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match afc.make_dir(path).await {
        Ok(()) => Ok(()),
        Err(ios_core::afc::AfcError::Status(ios_core::afc::AfcStatusCode::ObjectExists)) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn join_remote_path(base: &str, name: &std::ffi::OsStr) -> Result<String> {
    let name = name.to_string_lossy();
    if name.is_empty() {
        return Err(anyhow::anyhow!("app bundle entry name cannot be empty"));
    }
    Ok(format!("{base}/{name}"))
}

fn parse_app_type(input: &str) -> Result<AppType> {
    match input.trim().to_ascii_lowercase().as_str() {
        "user" => Ok(AppType::User),
        "system" => Ok(AppType::System),
        "hidden" => Ok(AppType::Hidden),
        "all" => Ok(AppType::All),
        "file-sharing" | "filesharing" => Ok(AppType::FileSharing),
        other => Err(anyhow::anyhow!(
            "unsupported app type '{other}', expected one of: user, system, hidden, all, file-sharing"
        )),
    }
}

fn app_to_json(app: &ios_core::apps::AppInfo) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "bundle_id".to_string(),
        serde_json::Value::String(app.bundle_id.clone()),
    );
    obj.insert(
        "display_name".to_string(),
        serde_json::Value::String(app.display_name.clone()),
    );
    obj.insert(
        "version".to_string(),
        serde_json::Value::String(app.version.clone()),
    );
    obj.insert(
        "app_type".to_string(),
        serde_json::Value::String(app.app_type.clone()),
    );
    obj.insert(
        "path".to_string(),
        serde_json::Value::String(app.path.clone()),
    );

    for (key, value) in &app.extra {
        obj.entry(key.clone())
            .or_insert_with(|| plist_to_json(value));
    }

    serde_json::Value::Object(obj)
}

fn app_to_json_with_attrs(app: &ios_core::apps::AppInfo, attrs: &[String]) -> serde_json::Value {
    let json = app_to_json(app);
    if attrs.is_empty() {
        return json;
    }

    let Some(obj) = json.as_object() else {
        return json;
    };

    let mut filtered = serde_json::Map::new();
    filtered.insert(
        "bundle_id".to_string(),
        serde_json::Value::String(app.bundle_id.clone()),
    );
    for attr in attrs {
        if let Some(value) = obj.get(attr) {
            filtered.insert(attr.clone(), value.clone());
        }
    }
    serde_json::Value::Object(filtered)
}

fn coredevice_app_to_json(
    app: &ios_core::apps::appservice::CoreDeviceAppInfo,
) -> serde_json::Value {
    serde_json::json!({
        "bundle_id": app.bundle_id,
        "name": app.name,
        "version": app.version,
        "is_removable": app.is_removable,
        "is_hidden": app.is_hidden,
        "is_internal": app.is_internal,
        "is_app_clip": app.is_app_clip,
    })
}

fn install_record_to_json(
    record: &ios_core::installcoordination::InstallRecord,
) -> serde_json::Value {
    let mut object = serde_json::Map::from_iter([
        ("db_uuid".to_string(), serde_json::json!(record.db_uuid)),
        (
            "db_sequence".to_string(),
            serde_json::json!(record.db_sequence),
        ),
        (
            "install_path".to_string(),
            record
                .install_path
                .as_deref()
                .map_or(serde_json::Value::Null, |path| {
                    serde_json::Value::String(path.to_string())
                }),
        ),
        (
            "persistent_identifier".to_string(),
            serde_json::Value::String(hex::encode(&record.persistent_identifier)),
        ),
    ]);
    for (key, value) in &record.extra {
        object
            .entry(key.clone())
            .or_insert_with(|| xpc_value_to_json(value));
    }
    serde_json::Value::Object(object)
}

fn plist_to_json(value: &plist::Value) -> serde_json::Value {
    plist_json::to_json(value, PlistJsonPolicy::new(DataEncoding::NumericArray))
}

fn print_app_details(json: &serde_json::Value) -> Result<()> {
    let mut rows: Vec<(String, String)> = json
        .as_object()
        .into_iter()
        .flat_map(|obj| obj.iter())
        .map(|(key, value)| (key.clone(), format_json_value(value)))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    for (key, value) in rows {
        crate::output::outln!("{key}: {value}");
    }
    Ok(())
}

fn format_json_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Bool(v) => v.to_string(),
        serde_json::Value::Number(v) => v.to_string(),
        serde_json::Value::String(v) => v.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
    }
}

fn xpc_value_to_json(value: &ios_core::XpcValue) -> serde_json::Value {
    match value {
        ios_core::XpcValue::Null => serde_json::Value::Null,
        ios_core::XpcValue::Bool(value) => serde_json::Value::Bool(*value),
        ios_core::XpcValue::Int64(value) => serde_json::Value::from(*value),
        ios_core::XpcValue::Uint64(value) => serde_json::Value::from(*value),
        ios_core::XpcValue::Double(value) => serde_json::Number::from_f64(*value)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        ios_core::XpcValue::Date(value) => serde_json::Value::from(*value),
        ios_core::XpcValue::Data(bytes) => serde_json::Value::String(hex::encode(bytes)),
        ios_core::XpcValue::String(value) => serde_json::Value::String(value.clone()),
        ios_core::XpcValue::Uuid(bytes) => {
            serde_json::Value::String(uuid::Uuid::from_bytes(*bytes).to_string())
        }
        ios_core::XpcValue::Array(values) => {
            serde_json::Value::Array(values.iter().map(xpc_value_to_json).collect())
        }
        ios_core::XpcValue::Dictionary(values) => serde_json::Value::Object(
            values
                .iter()
                .map(|(key, value)| (key.clone(), xpc_value_to_json(value)))
                .collect(),
        ),
        ios_core::XpcValue::FileTransfer { msg_id, data } => serde_json::json!({
            "msg_id": msg_id,
            "data": xpc_value_to_json(data),
        }),
    }
}

fn app_icon_output_path(
    output_dir: &std::path::Path,
    bundle_id: &str,
    index: usize,
) -> std::path::PathBuf {
    output_dir.join(format!("{bundle_id}-{index}.png"))
}

fn validate_bundle_id_for_output(bundle_id: &str) -> Result<()> {
    // The CLI derives the output filename from the bundle ID. Keep user input
    // from turning that convenience into a path escape on either host OS;
    // Unicode bundle IDs remain valid and are intentionally not normalized.
    if bundle_id.is_empty()
        || bundle_id == "."
        || bundle_id == ".."
        || bundle_id.contains(['/', '\\', ':'])
        || bundle_id.contains('\0')
    {
        return Err(anyhow::anyhow!(
            "bundle ID must be a non-empty filename component without '/', '\\', or ':'"
        ));
    }
    Ok(())
}

fn coredevice_icon_result_to_json(
    bundle_id: &str,
    index: usize,
    output_path: &std::path::Path,
    icon: &ios_core::iconservice::AppIcon,
) -> serde_json::Value {
    serde_json::json!({
        "bundle_id": bundle_id,
        "index": index,
        "output": output_path.display().to_string(),
        "bytes": icon.png_data.len(),
        "sha256": sha256_hex(&icon.png_data),
        "pixel_size": [icon.pixel_size.0, icon.pixel_size.1],
        "size": [icon.size.0, icon.size.1],
        "scale": icon.scale,
        "is_placeholder": icon.is_placeholder,
        "format": "png",
        "transport": "coredevice.iconservice",
    })
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn process_termination_to_json(
    termination: &ios_core::apps::appservice::ProcessTermination,
) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("pid".to_string(), serde_json::json!(termination.pid));
    map.insert(
        "exit_status".to_string(),
        serde_json::json!(termination.exit_status),
    );
    map.insert("signal".to_string(), serde_json::json!(termination.signal));
    map.insert("reason".to_string(), serde_json::json!(termination.reason));
    if let Some(raw) = &termination.raw {
        map.insert("raw".to_string(), raw.clone());
    }
    serde_json::Value::Object(map)
}

fn filter_running_processes(
    processes: Vec<ios_core::apps::RunningAppProcess>,
    apps_only: bool,
) -> Vec<ios_core::apps::RunningAppProcess> {
    if !apps_only {
        return processes;
    }

    processes
        .into_iter()
        .filter(|process| process.is_application == Some(true))
        .collect()
}

fn filter_running_processes_by_name(
    processes: Vec<ios_core::apps::RunningAppProcess>,
    name: Option<&str>,
) -> Vec<ios_core::apps::RunningAppProcess> {
    let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) else {
        return processes;
    };
    let name = name.to_ascii_lowercase();

    processes
        .into_iter()
        .filter(|process| process.name.to_ascii_lowercase().contains(&name))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn app_command_clock_profiles_distinguish_finite_mutations_and_long_monitoring() {
        use clap::Parser;
        let command = TestCli::parse_from(["apps", "list"]);
        assert_eq!(
            super::apps_operation_budget(&command.command),
            Some(std::time::Duration::from_secs(30))
        );
        let command = TestCli::parse_from(["apps", "install", "Example.ipa", "--streaming"]);
        assert_eq!(
            super::apps_operation_budget(&command.command),
            Some(std::time::Duration::from_secs(300))
        );
        let command = TestCli::parse_from(["apps", "monitor", "42", "--timeout-secs", "600"]);
        assert_eq!(super::apps_operation_budget(&command.command), None);
    }
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use clap::Parser;

    use super::*;

    fn unique_test_temp_dir() -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ios-apps-test-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        if path.exists() {
            remove_test_dir(&path);
        }
        path
    }

    fn remove_test_dir(path: &Path) {
        for _ in 0..5 {
            match std::fs::remove_dir_all(path) {
                Ok(()) => return,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(err) => panic!("failed to remove {}: {err}", path.display()),
            }
        }

        panic!("failed to remove {} after retries", path.display());
    }

    #[test]
    fn parse_app_type_distinguishes_system_and_all() {
        assert_eq!(parse_app_type("system").unwrap(), AppType::System);
        assert_eq!(parse_app_type("hidden").unwrap(), AppType::Hidden);
        assert_eq!(parse_app_type("all").unwrap(), AppType::All);
        assert_eq!(parse_app_type("user").unwrap(), AppType::User);
        assert_eq!(
            parse_app_type("file-sharing").unwrap(),
            AppType::FileSharing
        );
        assert_eq!(parse_app_type("filesharing").unwrap(), AppType::FileSharing);
    }

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: AppsSub,
    }

    #[test]
    fn parses_apps_show_subcommand() {
        let cmd = TestCli::parse_from(["apps", "show", "com.apple.Preferences"]);
        match cmd.command {
            AppsSub::Show { bundle_id, attrs } => {
                assert_eq!(bundle_id, "com.apple.Preferences");
                assert!(attrs.is_empty());
            }
            _ => panic!("expected show subcommand"),
        }
    }

    #[test]
    fn parses_apps_install_record_subcommand() {
        let cmd = TestCli::parse_from([
            "apps",
            "install-record",
            "com.apple.Preferences",
            "--timeout-secs",
            "7",
        ]);
        match cmd.command {
            AppsSub::InstallRecord {
                bundle_id,
                timeout_secs,
                ..
            } => {
                assert_eq!(bundle_id, "com.apple.Preferences");
                assert_eq!(timeout_secs, 7);
            }
            _ => panic!("expected install-record subcommand"),
        }
    }

    #[test]
    fn install_record_json_contains_known_and_unknown_fields() {
        let record = ios_core::installcoordination::InstallRecord {
            db_uuid: "db".into(),
            db_sequence: 4,
            install_path: Some("file:///Applications/Test.app/".into()),
            persistent_identifier: vec![0, 1],
            extra: indexmap::IndexMap::from([(
                "FutureField".into(),
                ios_core::XpcValue::String("kept".into()),
            )]),
        };
        let json = install_record_to_json(&record);
        assert_eq!(json["db_sequence"], 4);
        assert_eq!(json["persistent_identifier"], "0001");
        assert_eq!(json["FutureField"], "kept");
    }

    #[test]
    fn parses_apps_list_coredevice_flag() {
        let cmd = TestCli::parse_from(["apps", "list", "--coredevice"]);
        match cmd.command {
            AppsSub::List {
                app_type,
                coredevice,
            } => {
                assert_eq!(app_type, "user");
                assert!(coredevice);
            }
            _ => panic!("expected list subcommand"),
        }
    }

    #[test]
    fn parses_apps_install_subcommand() {
        let cmd = TestCli::parse_from(["apps", "install", r"C:\tmp\Example.ipa"]);
        match cmd.command {
            AppsSub::Install {
                ipa_path,
                streaming,
            } => {
                assert_eq!(ipa_path, r"C:\tmp\Example.ipa");
                assert!(!streaming);
            }
            _ => panic!("expected install subcommand"),
        }
    }

    #[test]
    fn parses_apps_install_streaming_flag() {
        let cmd = TestCli::parse_from(["apps", "install", "--streaming", r"C:\tmp\Example.ipa"]);
        match cmd.command {
            AppsSub::Install {
                ipa_path,
                streaming,
            } => {
                assert_eq!(ipa_path, r"C:\tmp\Example.ipa");
                assert!(streaming);
            }
            _ => panic!("expected install subcommand"),
        }
    }

    #[test]
    fn parses_apps_upgrade_subcommand() {
        let cmd = TestCli::parse_from(["apps", "upgrade", r"C:\tmp\Example.ipa"]);
        match cmd.command {
            AppsSub::Upgrade { ipa_path } => assert_eq!(ipa_path, r"C:\tmp\Example.ipa"),
            _ => panic!("expected upgrade subcommand"),
        }
    }

    #[test]
    fn parses_apps_archive_subcommand() {
        let parsed = TestCli::try_parse_from(["apps", "archive", "com.example.app"]);
        assert!(parsed.is_ok(), "apps archive subcommand should parse");
    }

    #[test]
    fn parses_apps_restore_subcommand() {
        let parsed = TestCli::try_parse_from(["apps", "restore", "com.example.app"]);
        assert!(parsed.is_ok(), "apps restore subcommand should parse");
    }

    #[test]
    fn parses_apps_show_attrs_flag() {
        let parsed = TestCli::try_parse_from([
            "apps",
            "show",
            "com.example.app",
            "--attrs",
            "CFBundleVersion,Path",
        ]);
        assert!(parsed.is_ok(), "apps show --attrs command should parse");
    }

    #[test]
    fn build_install_paths_uses_public_staging() {
        let temp_dir = unique_test_temp_dir();
        std::fs::create_dir_all(&temp_dir).unwrap();
        let ipa_path = temp_dir.join("Example.ipa");
        std::fs::write(&ipa_path, b"ipa").unwrap();

        let paths = build_install_paths(&ipa_path).unwrap();
        assert_eq!(paths.temp_remote_path, "/PublicStaging/Example.ipa.upload");
        assert_eq!(paths.final_remote_path, "/PublicStaging/Example.ipa");
        assert_eq!(paths.package_path, "/PublicStaging/Example.ipa");
        assert!(!paths.is_directory);

        remove_test_dir(&temp_dir);
    }

    #[test]
    fn build_install_paths_uses_bundle_name_for_directories() {
        let temp_dir = unique_test_temp_dir();
        let app_dir = temp_dir.join("Example.app");
        std::fs::create_dir_all(&app_dir).unwrap();

        let paths = build_install_paths(&app_dir).unwrap();
        assert_eq!(paths.final_remote_path, "/PublicStaging/Example.app");
        assert_eq!(paths.package_path, paths.final_remote_path);
        assert!(paths.is_directory);

        remove_test_dir(&temp_dir);
    }

    #[test]
    fn build_install_paths_rejects_non_installable_inputs() {
        let temp_dir = unique_test_temp_dir();
        std::fs::create_dir_all(&temp_dir).unwrap();
        let plain_dir = temp_dir.join("NotAnApp");
        std::fs::create_dir_all(&plain_dir).unwrap();
        let plain_file = temp_dir.join("NotAnIpa.zip");
        std::fs::write(&plain_file, b"zip").unwrap();

        let dir_err = build_install_paths(&plain_dir).unwrap_err().to_string();
        assert!(dir_err.contains(".app bundle"));

        let file_err = build_install_paths(&plain_file).unwrap_err().to_string();
        assert!(file_err.contains(".ipa file"));

        remove_test_dir(&temp_dir);
    }

    #[test]
    fn parses_apps_processes_apps_flag() {
        let cmd = TestCli::parse_from(["apps", "processes", "--apps"]);
        match cmd.command {
            AppsSub::Processes { apps, name } => {
                assert!(apps);
                assert_eq!(name, None);
            }
            _ => panic!("expected processes subcommand"),
        }
    }

    #[test]
    fn parses_apps_processes_name_flag() {
        let cmd = TestCli::parse_from(["apps", "processes", "--name", "Phone"]);
        match cmd.command {
            AppsSub::Processes { apps, name } => {
                assert!(!apps);
                assert_eq!(name.as_deref(), Some("Phone"));
            }
            _ => panic!("expected processes subcommand"),
        }
    }

    #[test]
    fn filter_running_processes_keeps_only_apps_when_requested() {
        let processes = vec![
            ios_core::apps::RunningAppProcess {
                pid: 1,
                bundle_id: Some("com.apple.mobilephone".into()),
                name: "Phone".into(),
                executable: Some("MobilePhone".into()),
                is_application: Some(true),
            },
            ios_core::apps::RunningAppProcess {
                pid: 2,
                bundle_id: None,
                name: "mediaserverd".into(),
                executable: Some("mediaserverd".into()),
                is_application: Some(false),
            },
            ios_core::apps::RunningAppProcess {
                pid: 3,
                bundle_id: None,
                name: "unknown".into(),
                executable: None,
                is_application: None,
            },
        ];

        let filtered = filter_running_processes(processes, true);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].pid, 1);
    }

    #[test]
    fn filter_running_processes_by_name_uses_substring_matching() {
        let processes = vec![
            ios_core::apps::RunningAppProcess {
                pid: 1,
                bundle_id: Some("com.apple.mobilephone".into()),
                name: "Phone".into(),
                executable: Some("MobilePhone".into()),
                is_application: Some(true),
            },
            ios_core::apps::RunningAppProcess {
                pid: 2,
                bundle_id: Some("com.apple.Preferences".into()),
                name: "Settings".into(),
                executable: Some("Settings".into()),
                is_application: Some(true),
            },
            ios_core::apps::RunningAppProcess {
                pid: 3,
                bundle_id: None,
                name: "mediaremoted".into(),
                executable: Some("mediaremoted".into()),
                is_application: Some(false),
            },
        ];

        let filtered = filter_running_processes_by_name(processes, Some("Phone"));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].pid, 1);
    }

    #[test]
    fn filter_running_processes_by_name_is_case_insensitive() {
        let processes = vec![
            ios_core::apps::RunningAppProcess {
                pid: 1,
                bundle_id: Some("com.apple.mobilephone".into()),
                name: "Phone".into(),
                executable: Some("MobilePhone".into()),
                is_application: Some(true),
            },
            ios_core::apps::RunningAppProcess {
                pid: 2,
                bundle_id: Some("com.apple.Preferences".into()),
                name: "Settings".into(),
                executable: Some("Settings".into()),
                is_application: Some(true),
            },
        ];

        let filtered = filter_running_processes_by_name(processes, Some("phone"));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].pid, 1);
    }

    #[test]
    fn filter_running_processes_by_name_ignores_empty_filter() {
        let processes = vec![
            ios_core::apps::RunningAppProcess {
                pid: 1,
                bundle_id: Some("com.apple.mobilephone".into()),
                name: "Phone".into(),
                executable: Some("MobilePhone".into()),
                is_application: Some(true),
            },
            ios_core::apps::RunningAppProcess {
                pid: 2,
                bundle_id: Some("com.apple.Preferences".into()),
                name: "Settings".into(),
                executable: Some("Settings".into()),
                is_application: Some(false),
            },
        ];

        let filtered = filter_running_processes_by_name(processes.clone(), Some(""));
        assert_eq!(filtered, processes);
        assert_eq!(filter_running_processes_by_name(processes, None).len(), 2);
    }

    #[test]
    fn filter_running_processes_applies_name_after_apps_only() {
        let processes = vec![
            ios_core::apps::RunningAppProcess {
                pid: 1,
                bundle_id: Some("com.apple.mobilephone".into()),
                name: "Phone".into(),
                executable: Some("MobilePhone".into()),
                is_application: Some(true),
            },
            ios_core::apps::RunningAppProcess {
                pid: 2,
                bundle_id: None,
                name: "Phone Helper".into(),
                executable: Some("PhoneHelper".into()),
                is_application: Some(false),
            },
            ios_core::apps::RunningAppProcess {
                pid: 3,
                bundle_id: Some("com.apple.Preferences".into()),
                name: "Settings".into(),
                executable: Some("Settings".into()),
                is_application: Some(true),
            },
        ];

        let filtered = filter_running_processes_by_name(
            filter_running_processes(processes, true),
            Some("phone"),
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].pid, 1);
    }

    #[test]
    fn tunnel_probe_targets_only_runtime_process_commands() {
        assert!(apps_subcommand_requires_version_probe(
            &AppsSub::Processes {
                apps: false,
                name: None,
            }
        ));
        assert!(apps_subcommand_requires_version_probe(&AppsSub::Kill {
            pid: Some(1),
            watch: false,
            bundle_id: Vec::new(),
        }));
        assert!(apps_subcommand_requires_version_probe(&AppsSub::Signal {
            pid: 1,
            signal: 15,
        }));
        assert!(apps_subcommand_requires_version_probe(&AppsSub::Pkill {
            pattern: "test".into(),
            signal: 9,
        }));
        assert!(apps_subcommand_requires_version_probe(&AppsSub::Launch {
            bundle_id: "com.example.app".into(),
        }));
        assert!(!apps_subcommand_requires_version_probe(&AppsSub::List {
            app_type: "user".into(),
            coredevice: false,
        }));
        assert!(apps_subcommand_requires_version_probe(&AppsSub::List {
            app_type: "user".into(),
            coredevice: true,
        }));
    }

    #[test]
    fn tunnel_preference_is_ios17_plus_only() {
        let launch = AppsSub::Launch {
            bundle_id: "com.example.app".into(),
        };
        let list = AppsSub::List {
            app_type: "user".into(),
            coredevice: false,
        };
        let coredevice_list = AppsSub::List {
            app_type: "user".into(),
            coredevice: true,
        };

        assert!(apps_subcommand_prefers_tunnel(&launch, 17));
        assert!(apps_subcommand_prefers_tunnel(&launch, 26));
        assert!(!apps_subcommand_prefers_tunnel(&launch, 15));
        assert!(!apps_subcommand_prefers_tunnel(&list, 26));
        assert!(apps_subcommand_prefers_tunnel(&coredevice_list, 17));
    }

    #[test]
    fn coredevice_app_json_includes_flags() {
        let app = ios_core::apps::appservice::CoreDeviceAppInfo {
            bundle_id: "com.example.App".to_string(),
            name: Some("Example".to_string()),
            version: Some("1.2.3".to_string()),
            is_removable: Some(true),
            is_hidden: Some(false),
            is_internal: Some(false),
            is_app_clip: Some(true),
        };

        let json = coredevice_app_to_json(&app);

        assert_eq!(json["bundle_id"], "com.example.App");
        assert_eq!(json["name"], "Example");
        assert_eq!(json["version"], "1.2.3");
        assert_eq!(json["is_app_clip"], true);
    }

    #[test]
    fn instruments_fallback_accepts_non_rsd_devices() {
        assert!(should_fallback_to_instruments(&CoreError::Unsupported(
            "RSD not available (no tunnel or iOS <17)".into()
        )));
        assert!(should_fallback_to_instruments(&CoreError::Unsupported(
            "service 'com.apple.coredevice.appservice' not found".into()
        )));
    }

    #[test]
    fn instruments_fallback_accepts_only_named_typed_appservice_misses() {
        for name in [
            ios_core::apps::APPSERVICE_SERVICE,
            "com.apple.coredevice.appservice.shim.remote",
        ] {
            assert!(should_fallback_to_instruments(&CoreError::Xpc(
                ios_core::XpcError::ServiceNotFound(name.into()),
            )));
        }
        assert!(!should_fallback_to_instruments(&CoreError::Xpc(
            ios_core::XpcError::ServiceNotFound("other-service".into()),
        )));
        for kind in [
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::BrokenPipe,
        ] {
            assert!(!should_fallback_to_instruments(&CoreError::Xpc(
                ios_core::XpcError::Io(std::io::Error::from(kind)),
            )));
        }
        assert!(!should_fallback_to_instruments(&CoreError::Other(
            "service 'com.apple.coredevice.appservice' not found".into(),
        )));
    }

    #[test]
    fn parses_apps_roots_subcommand() {
        let parsed = TestCli::try_parse_from(["apps", "roots"]);
        assert!(parsed.is_ok(), "apps roots subcommand should parse");
    }

    #[test]
    fn parses_apps_spawn_with_trailing_arguments() {
        let cmd = TestCli::parse_from([
            "apps",
            "spawn",
            "/usr/bin/log",
            "--",
            "stream",
            "--style",
            "json",
        ]);
        match cmd.command {
            AppsSub::Spawn { executable, args } => {
                assert_eq!(executable, "/usr/bin/log");
                assert_eq!(args, ["stream", "--style", "json"]);
            }
            _ => panic!("expected spawn subcommand"),
        }
    }

    #[test]
    fn parses_apps_icons_options() {
        let cmd = TestCli::parse_from([
            "apps",
            "icons",
            "com.example.App",
            "--output-dir",
            "icons",
            "--width",
            "120",
            "--height",
            "80",
            "--scale",
            "2",
            "--allow-placeholder",
        ]);
        match cmd.command {
            AppsSub::Icons {
                bundle_id,
                output_dir,
                width,
                height,
                scale,
                allow_placeholder,
                no_placeholder,
                force,
            } => {
                assert_eq!(bundle_id, "com.example.App");
                assert_eq!(output_dir, "icons");
                assert_eq!(width, 120.0);
                assert_eq!(height, 80.0);
                assert_eq!(scale, 2.0);
                assert!(allow_placeholder);
                assert!(!no_placeholder);
                assert!(!force);
            }
            _ => panic!("expected icons subcommand"),
        }
    }

    #[test]
    fn icon_is_an_alias_for_icons() {
        let cmd = TestCli::parse_from(["apps", "icon", "com.example.App"]);
        assert!(matches!(cmd.command, AppsSub::Icons { force: false, .. }));
    }

    #[test]
    fn icon_defaults_match_coredevice_and_supports_no_placeholder() {
        let cmd = TestCli::parse_from(["apps", "icons", "com.example.App"]);
        match cmd.command {
            AppsSub::Icons {
                scale,
                allow_placeholder,
                no_placeholder,
                ..
            } => {
                assert_eq!(scale, 2.0);
                assert!(!allow_placeholder);
                assert!(!no_placeholder);
                // The effective default is true; the run path computes this
                // after parsing so the compatibility field remains hidden.
                assert!(allow_placeholder || !no_placeholder);
            }
            _ => panic!("expected icons subcommand"),
        }

        let cmd = TestCli::parse_from(["apps", "icons", "com.example.App", "--no-placeholder"]);
        match cmd.command {
            AppsSub::Icons {
                allow_placeholder,
                no_placeholder,
                ..
            } => {
                assert!(!allow_placeholder);
                assert!(no_placeholder);
            }
            _ => panic!("expected icons subcommand"),
        }
    }

    #[test]
    fn parses_apps_monitor_timeout() {
        let cmd = TestCli::parse_from(["apps", "monitor", "1234", "--timeout-secs", "30"]);
        match cmd.command {
            AppsSub::Monitor { pid, timeout_secs } => {
                assert_eq!(pid, 1234);
                assert_eq!(timeout_secs, 30);
            }
            _ => panic!("expected monitor subcommand"),
        }
    }

    #[test]
    fn app_icon_output_path_uses_bundle_id_and_index() {
        let path = app_icon_output_path(std::path::Path::new("icons"), "com.example.App", 2);
        assert_eq!(
            path,
            std::path::PathBuf::from("icons/com.example.App-2.png")
        );
    }

    #[test]
    fn icon_bundle_id_validation_blocks_host_path_syntax_but_keeps_unicode() {
        assert!(validate_bundle_id_for_output("com.example.应用").is_ok());
        assert!(validate_bundle_id_for_output("com.example.App").is_ok());
        assert!(validate_bundle_id_for_output("../outside").is_err());
        assert!(validate_bundle_id_for_output(r"com.example\outside").is_err());
        assert!(validate_bundle_id_for_output(r"C:\outside").is_err());
        assert!(validate_bundle_id_for_output("..").is_err());
    }

    #[test]
    fn process_termination_json_includes_pid_status_signal_and_reason() {
        let json = process_termination_to_json(&ios_core::apps::appservice::ProcessTermination {
            pid: Some(1234),
            exit_status: Some(0),
            signal: Some(9),
            reason: Some("killed".to_string()),
            raw: None,
        });

        assert_eq!(json["pid"], 1234);
        assert_eq!(json["exit_status"], 0);
        assert_eq!(json["signal"], 9);
        assert_eq!(json["reason"], "killed");
        assert!(json.get("raw").is_none());
    }

    #[test]
    fn process_termination_json_preserves_raw_coredevice_output_when_present() {
        let json = process_termination_to_json(&ios_core::apps::appservice::ProcessTermination {
            pid: None,
            exit_status: None,
            signal: None,
            reason: None,
            raw: Some(serde_json::json!({"exitContext": {"custom": 1}})),
        });

        assert!(json["pid"].is_null());
        assert_eq!(json["raw"]["exitContext"]["custom"], 1);
    }

    #[test]
    fn pkill_instruments_fallback_is_limited_to_sigkill() {
        assert!(pkill_signal_allows_instruments_fallback(9));
        assert!(!pkill_signal_allows_instruments_fallback(15));
    }

    #[test]
    fn parses_apps_kill_pid_and_watch_flags_with_conflicts() {
        let by_pid = TestCli::parse_from(["apps", "kill", "1234"]);
        match by_pid.command {
            AppsSub::Kill {
                pid,
                watch,
                ref bundle_id,
            } => {
                assert_eq!(pid, Some(1234));
                assert!(!watch);
                assert!(bundle_id.is_empty());
            }
            _ => panic!("expected kill subcommand"),
        }

        let watch = TestCli::parse_from([
            "apps",
            "kill",
            "--watch",
            "--bundle-id",
            "com.example.One",
            "--bundle-id",
            "com.example.Two",
        ]);
        match watch.command {
            AppsSub::Kill {
                pid,
                watch,
                ref bundle_id,
            } => {
                assert_eq!(pid, None);
                assert!(watch);
                assert_eq!(*bundle_id, vec!["com.example.One", "com.example.Two"]);
            }
            _ => panic!("expected kill --watch subcommand"),
        }
        assert_eq!(apps_operation_budget(&watch.command), None);

        assert!(TestCli::try_parse_from(["apps", "kill", "--watch"]).is_err());
        assert!(
            TestCli::try_parse_from(["apps", "kill", "42", "--watch", "--bundle-id", "a.b"])
                .is_err()
        );
        assert!(TestCli::try_parse_from(["apps", "kill", "42", "--bundle-id", "a.b"]).is_err());
        assert!(TestCli::try_parse_from(["apps", "kill"]).is_err());
    }

    #[test]
    fn match_app_state_kill_target_checks_bundle_id_exec_name_state_and_positive_pid() {
        use ios_core::dtx::NSObject;
        use ios_core::instruments::NotificationEvent;
        use std::collections::{HashMap, HashSet};

        let bundle_ids = HashSet::from(["com.example.Target".to_string()]);
        let exec_names =
            HashMap::from([("TargetExec".to_string(), "com.example.Target".to_string())]);

        let make_event = |selector: &str, entries: Vec<(&str, NSObject)>| NotificationEvent {
            selector: selector.to_string(),
            channel_code: 0,
            payload: NSObject::Dict(
                entries
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            ),
        };

        let by_bundle = make_event(
            "applicationStateNotification:",
            vec![
                (
                    "ApplicationBundleIdentifier",
                    NSObject::String("com.example.Target".into()),
                ),
                ("pid", NSObject::Int(4321)),
                ("state_description", NSObject::String("Running".into())),
            ],
        );
        assert_eq!(
            match_app_state_kill_target(&by_bundle, &bundle_ids, &exec_names),
            Some((4321, "com.example.Target".to_string()))
        );

        let by_exec = make_event(
            "applicationStateNotification:",
            vec![
                ("execName", NSObject::String("TargetExec".into())),
                ("pid", NSObject::Uint(99)),
                ("state", NSObject::Int(4)),
            ],
        );
        assert_eq!(
            match_app_state_kill_target(&by_exec, &bundle_ids, &exec_names),
            Some((99, "com.example.Target".to_string()))
        );

        let zero_pid = make_event(
            "applicationStateNotification:",
            vec![
                ("execName", NSObject::String("TargetExec".into())),
                ("pid", NSObject::Int(0)),
                ("state_description", NSObject::String("Running".into())),
            ],
        );
        assert_eq!(
            match_app_state_kill_target(&zero_pid, &bundle_ids, &exec_names),
            None
        );

        let terminated = make_event(
            "applicationStateNotification:",
            vec![
                ("execName", NSObject::String("TargetExec".into())),
                ("pid", NSObject::Int(123)),
                ("state_description", NSObject::String("Terminated".into())),
            ],
        );
        assert_eq!(
            match_app_state_kill_target(&terminated, &bundle_ids, &exec_names),
            None
        );

        let memory = make_event(
            "memoryLevelNotification:",
            vec![("pid", NSObject::Int(123))],
        );
        assert_eq!(
            match_app_state_kill_target(&memory, &bundle_ids, &exec_names),
            None
        );
    }
}

#[cfg(test)]
#[test]
fn plist_json_legacy_contract() {
    crate::plist_contract::check(
        plist_to_json(&crate::plist_contract::value()),
        serde_json::json!([0, 127, 255]),
        serde_json::json!([]),
        true,
    );
}
