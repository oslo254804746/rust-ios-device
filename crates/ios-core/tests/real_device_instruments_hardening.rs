//! Live real-device integration tests for Instruments, diagnostics, shared DTX
//! multiplexing, and usbmuxd port probing against a USB-connected iOS device
//! (e.g. iOS 27.2.1 / `iPhone16,2`).
//!
//! All tests are strictly non-destructive (read-only diagnostics, Instruments
//! monitoring, screenshots, and non-destructive usbmuxd TCP port probing) and
//! marked `#[ignore]` so `cargo test --workspace` stays completely offline.
//!
//! Run against a connected device:
//! ```powershell
//! $env:IOS_UDID = "<device-udid>"
//! cargo test -p ios-core --all-features --test real_device_instruments_hardening -- --ignored --nocapture --test-threads=1
//! ```

use std::time::{Duration, Instant};

async fn resolve_target_udid() -> String {
    if let Ok(udid) = std::env::var("IOS_UDID") {
        let trimmed = udid.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let devices = ios_core::list_devices()
        .await
        .expect("list_devices via usbmuxd must succeed");
    let dev = devices
        .iter()
        .find(|d| d.connection_type == "USB")
        .or_else(|| devices.first())
        .expect("set IOS_UDID or connect a USB iOS device");
    dev.udid.clone()
}

#[tokio::test]
#[ignore = "requires a connected USB iOS device (set IOS_UDID)"]
async fn real_device_probe_listening_ports() {
    let udid = resolve_target_udid().await;
    println!("[probe] target UDID={udid}");

    // 1. Positive detection of real open device port 62078 (lockdownd)
    let t0 = Instant::now();
    let lockdownd_ports =
        ios_core::probe_listening_ports(&udid, 62070..=62085, Duration::from_millis(200))
            .await
            .expect("probe_listening_ports(62070..=62085) must succeed");
    let lockdownd_ms = t0.elapsed().as_millis();
    println!(
        "[probe] range 62070..=62085 (16 ports) -> open={lockdownd_ports:?} in {lockdownd_ms}ms"
    );
    assert!(
        lockdownd_ports.contains(&62078),
        "expected lockdownd port 62078 in {lockdownd_ports:?}"
    );

    // 2. Full 511-port Unity profiler range scan latency measurement
    let t1 = Instant::now();
    let unity_ports =
        ios_core::probe_listening_ports(&udid, 55000..=55510, Duration::from_millis(200))
            .await
            .expect("probe_listening_ports(55000..=55510) must succeed");
    let unity_ms = t1.elapsed().as_millis();
    println!("[probe] range 55000..=55510 (511 ports) -> open={unity_ports:?} in {unity_ms}ms");
}

#[cfg(feature = "diagnostics")]
#[tokio::test]
#[ignore = "requires a connected USB iOS device (set IOS_UDID)"]
async fn real_device_battery_diagnostics_amperage_fallback() {
    use ios_core::diagnostics::{DiagnosticsClient, SERVICE_NAME};
    use ios_core::{ConnectOptions, TunMode};

    let udid = resolve_target_udid().await;
    let device = ios_core::connect(
        &udid,
        ConnectOptions {
            tun_mode: TunMode::Userspace,
            pair_record_path: None,
            skip_tunnel: true,
        },
    )
    .await
    .expect("lockdown connect must succeed");

    let stream = device
        .connect_service(SERVICE_NAME)
        .await
        .expect("diagnostics_relay service connect must succeed");
    let mut client = DiagnosticsClient::new(stream);
    client.set_operation_timeout(Some(Duration::from_secs(15)));

    // Inspect raw IOPMPowerSource keys for live protocol observability
    let raw_power = client
        .query_ioregistry("IOPMPowerSource")
        .await
        .expect("query_ioregistry(IOPMPowerSource) must succeed");
    if let Some(dict) = raw_power.as_dictionary() {
        let top_inst = dict
            .get("InstantAmperage")
            .and_then(plist::Value::as_signed_integer);
        let top_amp = dict
            .get("Amperage")
            .and_then(plist::Value::as_signed_integer);
        let bd = dict
            .get("BatteryData")
            .and_then(plist::Value::as_dictionary);
        let bd_inst = bd
            .and_then(|d| d.get("InstantAmperage"))
            .and_then(plist::Value::as_signed_integer);
        let bd_amp = bd
            .and_then(|d| d.get("Amperage"))
            .and_then(plist::Value::as_signed_integer);
        println!(
            "[battery] raw IOPMPowerSource: top InstantAmperage={top_inst:?} Amperage={top_amp:?} | BatteryData InstantAmperage={bd_inst:?} Amperage={bd_amp:?}"
        );
    }

    let battery = client
        .query_battery()
        .await
        .expect("query_battery must succeed");
    println!(
        "[battery] parsed: voltage={:?}mV instant_amperage={:?}mA amperage={:?}mA effective_amperage={:?}mA temp={:?} capacity={:?}% charging={:?} cycle_count={:?} design={:?}",
        battery.voltage,
        battery.instant_amperage,
        battery.amperage,
        battery.effective_amperage(),
        battery.temperature,
        battery.current_capacity,
        battery.is_charging,
        battery.cycle_count,
        battery.design_capacity,
    );

    assert!(battery.voltage.is_some(), "voltage should be present");
    assert!(
        battery.temperature.is_some(),
        "temperature should be present (including AppleSmartBatteryPack backfill)"
    );
    assert!(
        battery.current_capacity.is_some(),
        "current_capacity should be present"
    );
    assert!(
        battery.effective_amperage().is_some(),
        "effective_amperage() should be populated via InstantAmperage or Amperage fallback"
    );
    assert_eq!(
        battery.effective_amperage(),
        battery.instant_amperage.or(battery.amperage)
    );
}

#[cfg(all(feature = "instruments", feature = "tunnel-userspace"))]
mod instruments_live {
    use std::time::{Duration, Instant};

    use ios_core::device::ConnectedDevice;
    use ios_core::dtx::SharedDtxConnection;
    use ios_core::instruments::{
        parse_frame_commit_timestamps, CoreProfileConfig, CoreProfileEvent,
        CoreProfileSessionClient, DeviceInfoClient, FpsWindowCalculator, NetworkMonitorClient,
        NetworkMonitorConfig, NetworkMonitorEvent, SharedCoreProfileSessionClient,
        SharedDeviceInfoClient, SharedGraphicsMonitorClient, SharedNetworkMonitorClient,
        SharedScreenshotClient, SharedSysmontapService, SysmontapConfig, SysmontapService,
        SERVICE_IOS17,
    };
    use ios_core::{ConnectOptions, TunMode};

    use super::resolve_target_udid;

    async fn connect_tunnel_device() -> ConnectedDevice {
        let udid = resolve_target_udid().await;
        let device = tokio::time::timeout(
            Duration::from_secs(30),
            ios_core::connect(
                &udid,
                ConnectOptions {
                    tun_mode: TunMode::Userspace,
                    pair_record_path: None,
                    skip_tunnel: false,
                },
            ),
        )
        .await
        .expect("userspace tunnel connect timed out")
        .expect("userspace tunnel connect must succeed");
        // Allow RSD services to settle immediately after tunnel handshake.
        tokio::time::sleep(Duration::from_secs(1)).await;
        device
    }

    #[tokio::test]
    #[ignore = "requires a connected USB iOS 17+/27+ device (set IOS_UDID)"]
    async fn real_device_network_monitor_replay_and_null_updates() {
        let device = connect_tunnel_device().await;

        for replay in [false, true] {
            let stream = device
                .connect_rsd_service(SERVICE_IOS17)
                .await
                .expect("connect_rsd_service(dtservicehub) must succeed");
            let cfg = NetworkMonitorConfig {
                replay_last_recorded_session: replay,
            };
            let mut client = tokio::time::timeout(
                Duration::from_secs(10),
                NetworkMonitorClient::connect_with_config(stream, &cfg),
            )
            .await
            .expect("NetworkMonitorClient::connect_with_config timed out")
            .expect("NetworkMonitorClient::connect_with_config must succeed");

            let mut iface_count = 0usize;
            let mut conn_det_count = 0usize;
            let mut conn_upd_count = 0usize;
            let mut zero_fallback_updates = 0usize;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(4);

            while tokio::time::Instant::now() < deadline
                && (iface_count + conn_det_count + conn_upd_count) < 20
            {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, client.next_event()).await {
                    Ok(Ok(NetworkMonitorEvent::InterfaceDetection(ev))) => {
                        if iface_count < 3 {
                            println!(
                                "[network replay={replay}] InterfaceDetection: idx={} name={}",
                                ev.interface_index, ev.name
                            );
                        }
                        iface_count += 1;
                    }
                    Ok(Ok(NetworkMonitorEvent::ConnectionDetection(ev))) => {
                        if conn_det_count < 2 {
                            println!(
                                "[network replay={replay}] ConnectionDetection: pid={} {}:{} -> {}:{} serial={}",
                                ev.pid,
                                ev.local_address.address,
                                ev.local_address.port,
                                ev.remote_address.address,
                                ev.remote_address.port,
                                ev.serial_number
                            );
                        }
                        conn_det_count += 1;
                    }
                    Ok(Ok(NetworkMonitorEvent::ConnectionUpdate(ev))) => {
                        if ev.rx_packets == 0
                            || ev.tx_packets == 0
                            || ev.min_rtt == 0
                            || ev.avg_rtt == 0
                        {
                            zero_fallback_updates += 1;
                        }
                        if conn_upd_count < 3 {
                            println!(
                                "[network replay={replay}] ConnectionUpdate: rx={}/{}B tx={}/{}B rtt=({},{}) serial={}",
                                ev.rx_packets,
                                ev.rx_bytes,
                                ev.tx_packets,
                                ev.tx_bytes,
                                ev.min_rtt,
                                ev.avg_rtt,
                                ev.connection_serial
                            );
                        }
                        conn_upd_count += 1;
                    }
                    Ok(Err(err)) => panic!("network monitor error (replay={replay}): {err}"),
                    Err(_) => break,
                }
            }

            let _ = tokio::time::timeout(Duration::from_secs(3), client.stop()).await;
            println!(
                "[network replay={replay}] totals: iface={iface_count} conn_det={conn_det_count} conn_upd={conn_upd_count} zero_fallback_upd={zero_fallback_updates}"
            );
            assert!(
                iface_count + conn_det_count + conn_upd_count > 0,
                "expected at least one network event (replay={replay})"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires a connected USB iOS 17+/27+ device (set IOS_UDID)"]
    async fn real_device_sysmontap_standalone_cpu_and_system_memory() {
        let device = connect_tunnel_device().await;

        let di_stream = device
            .connect_rsd_service(SERVICE_IOS17)
            .await
            .expect("deviceinfo RSD connect must succeed");
        let mut di = DeviceInfoClient::connect(di_stream)
            .await
            .expect("DeviceInfoClient::connect must succeed");
        let sys_attrs = di
            .system_attributes()
            .await
            .expect("system_attributes must succeed");
        let proc_attrs = di
            .process_attributes()
            .await
            .expect("process_attributes must succeed");
        let sys_attr_names: Vec<String> = sys_attrs
            .iter()
            .filter_map(|v| v.as_string().map(ToOwned::to_owned))
            .collect();
        let proc_attr_names: Vec<String> = proc_attrs
            .iter()
            .filter_map(|v| v.as_string().map(ToOwned::to_owned))
            .collect();
        println!(
            "[sysmontap] sys_attrs({}): {:?}",
            sys_attr_names.len(),
            sys_attr_names
        );
        println!("[sysmontap] proc_attrs({})", proc_attr_names.len());
        drop(di);

        let stream = device
            .connect_rsd_service(SERVICE_IOS17)
            .await
            .expect("sysmontap RSD connect must succeed");
        let mut svc = SysmontapService::start(
            stream,
            &SysmontapConfig::default(),
            Some(sys_attrs),
            Some(proc_attrs),
        )
        .await
        .expect("SysmontapService::start must succeed");

        let mut total_snapshots = 0usize;
        let mut standalone_system_frames = 0usize;
        let mut cpu_frames = 0usize;
        let mut mem_frames = 0usize;
        let mut proc_frames = 0usize;
        let mut saw_valid_cpu = false;
        let mut saw_valid_mem = false;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while total_snapshots < 10 && tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let snap = tokio::time::timeout(remaining, svc.next_process_snapshot(&proc_attr_names))
                .await
                .expect("timed out waiting for sysmontap snapshot")
                .expect("next_process_snapshot must succeed")
                .expect("snapshot should be Some");
            total_snapshots += 1;

            if snap.processes.is_empty()
                && (snap.system_cpu.is_some()
                    || snap.system.is_some()
                    || snap.system_memory.is_some())
            {
                standalone_system_frames += 1;
            }
            if !snap.processes.is_empty() {
                proc_frames += 1;
            }
            if let Some(ref cpu) = snap.system_cpu {
                cpu_frames += 1;
                let normalized = if cpu.cpu_count > 0 {
                    cpu.cpu_total_load / (cpu.cpu_count as f64)
                } else {
                    0.0
                };
                println!(
                    "[sysmontap #{total_snapshots}] CPU: raw_total_load={:.2}% normalized={:.2}% ({}/{} cores) procs={}",
                    cpu.cpu_total_load,
                    normalized,
                    cpu.enabled_cpus,
                    cpu.cpu_count,
                    snap.processes.len()
                );
                assert!(cpu.cpu_count > 0);
                assert!(
                    (0.0..=100.01).contains(&normalized),
                    "normalized per-core CPU load out of 0..=100: {normalized}"
                );
                saw_valid_cpu = true;
            }
            if let Some(ref sys) = snap.system {
                if mem_frames < 2 {
                    println!("[sysmontap #{total_snapshots}] System map: {sys:?}");
                }
            }
            if let Some(ref mem) = snap.system_memory {
                mem_frames += 1;
                let used_gib = mem.memory_used as f64 / (1024.0 * 1024.0 * 1024.0);
                let total_gib = mem.memory_total as f64 / (1024.0 * 1024.0 * 1024.0);
                println!(
                    "[sysmontap #{total_snapshots}] MemSample: used={} ({:.2} GiB) total={} ({:.2} GiB)",
                    mem.memory_used, used_gib, mem.memory_total, total_gib
                );
                saw_valid_mem = true;
            }
        }

        // Also test next_mem_sample() directly
        let direct_mem = tokio::time::timeout(Duration::from_secs(5), svc.next_mem_sample())
            .await
            .expect("next_mem_sample timed out")
            .expect("next_mem_sample must succeed")
            .expect("direct MemSample must be Some");
        println!(
            "[sysmontap] next_mem_sample(): used={:.2} GiB total={:.2} GiB",
            direct_mem.memory_used as f64 / (1024.0 * 1024.0 * 1024.0),
            direct_mem.memory_total as f64 / (1024.0 * 1024.0 * 1024.0)
        );
        // Realistic RAM check on modern iPhones (1 GiB ..= 32 GiB)
        assert!(
            direct_mem.memory_used > 256 * 1024 * 1024
                && direct_mem.memory_used <= 32 * 1024 * 1024 * 1024,
            "unexpected memory_used bytes: {} (unit mismatch?)",
            direct_mem.memory_used
        );
        assert!(
            direct_mem.memory_total >= direct_mem.memory_used
                && direct_mem.memory_total <= 32 * 1024 * 1024 * 1024,
            "unexpected memory_total bytes: {} (unit mismatch?)",
            direct_mem.memory_total
        );

        let _ = svc.stop().await;
        println!(
            "[sysmontap] summary: total={total_snapshots} standalone_sys={standalone_system_frames} cpu={cpu_frames} mem={mem_frames} proc={proc_frames}"
        );
        assert!(saw_valid_cpu, "must observe at least one SystemCPUUsage");
        assert!(saw_valid_mem, "must observe at least one System MemSample");
        assert!(proc_frames > 0, "must observe at least one Processes frame");
    }

    #[tokio::test]
    #[ignore = "requires a connected USB iOS 17+/27+ device (set IOS_UDID)"]
    async fn real_device_lightweight_fps_core_profile_session() {
        let device = connect_tunnel_device().await;
        let stream = device
            .connect_rsd_service(SERVICE_IOS17)
            .await
            .expect("coreprofile RSD connect must succeed");

        let mut session = CoreProfileSessionClient::connect(stream)
            .await
            .expect("CoreProfileSessionClient::connect must succeed");
        let time_info = session.mach_time_info().clone();
        println!(
            "[fps] machTimeInfo: numer={} denom={}",
            time_info.numer, time_info.denom
        );
        assert!(time_info.denom > 0);

        let cfg = CoreProfileConfig::lightweight_fps();
        session
            .start(&cfg)
            .await
            .expect("CoreProfileSessionClient::start(lightweight_fps) must succeed");

        let mut calc = FpsWindowCalculator::new();
        let mut raw_chunks = 0usize;
        let mut notices = 0usize;
        let mut total_timestamps = 0usize;
        let mut window_timestamps = Vec::new();
        let mut samples = Vec::new();

        for window_idx in 1..=3 {
            let window_end = tokio::time::Instant::now() + Duration::from_secs(1);
            while tokio::time::Instant::now() < window_end {
                let remaining = window_end.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, session.next_event_step()).await {
                    Ok(Ok(Some(CoreProfileEvent::RawChunk(chunk)))) => {
                        raw_chunks += 1;
                        let ts = parse_frame_commit_timestamps(&chunk, &time_info);
                        total_timestamps += ts.len();
                        window_timestamps.extend(ts);
                    }
                    Ok(Ok(Some(CoreProfileEvent::Notice(_)))) => {
                        notices += 1;
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(err)) => panic!("coreprofilesessiontap error: {err}"),
                    Err(_) => break,
                }
            }
            if let Some(sample) = calc.push_timestamps(&window_timestamps) {
                println!(
                    "[fps window #{window_idx}] fps={:.1} frames={} jank={} big_jank={} stutter={:.2} smooth={:.2} frame_times_ms={:?}",
                    sample.fps,
                    sample.frame_count,
                    sample.jank,
                    sample.big_jank,
                    sample.stutter,
                    sample.smooth,
                    sample.frame_times_ms
                );
                assert_eq!(sample.frame_times_ms.len(), sample.frame_count as usize);
                assert!(sample.smooth >= 0.0 && sample.smooth.is_finite());
                if sample.frame_count < 2 {
                    assert_eq!(sample.smooth, 0.0);
                }
                samples.push(sample);
            } else {
                println!("[fps window #{window_idx}] idle (0 frame commit timestamps)");
            }
            window_timestamps.clear();
        }

        let stop_res = tokio::time::timeout(
            Duration::from_secs(5),
            session.stop_and_wait_for_end_notice(),
        )
        .await;
        println!(
            "[fps] summary: raw_chunks={raw_chunks} notices={notices} total_timestamps={total_timestamps} samples={} stop_end_notice={:?}",
            samples.len(),
            stop_res.as_ref().map(|r| r.is_ok())
        );
        assert!(
            raw_chunks + notices > 0,
            "expected live coreprofilesessiontap traffic with lightweight_fps()"
        );
    }

    #[tokio::test]
    #[ignore = "requires a connected USB iOS 17+/27+ device (set IOS_UDID)"]
    async fn real_device_shared_dtx_multiplex_all_services() {
        let device = connect_tunnel_device().await;
        let stream = device
            .connect_rsd_service(SERVICE_IOS17)
            .await
            .expect("single shared dtservicehub RSD connect must succeed");
        let shared = SharedDtxConnection::new(stream);
        let t_start = Instant::now();

        // 1. DeviceInfo over shared connection
        let device_info = SharedDeviceInfoClient::connect(&shared)
            .await
            .expect("SharedDeviceInfoClient::connect must succeed");
        let (sys_attrs_res, proc_attrs_res, procs_res, mach_res) = tokio::join!(
            device_info.system_attributes(),
            device_info.process_attributes(),
            device_info.running_processes(),
            device_info.mach_time_info(),
        );
        let sys_attrs = sys_attrs_res.expect("system_attributes must succeed");
        let proc_attrs = proc_attrs_res.expect("process_attributes must succeed");
        let procs = procs_res.expect("running_processes must succeed");
        let mach = mach_res.expect("mach_time_info must succeed");
        let proc_names: Vec<String> = proc_attrs
            .iter()
            .filter_map(|v| v.as_string().map(ToOwned::to_owned))
            .collect();
        println!(
            "[shared] deviceinfo: {} running procs, {} sys_attrs, {} proc_attrs, mach={}/{}",
            procs.len(),
            sys_attrs.len(),
            proc_attrs.len(),
            mach.numer,
            mach.denom
        );
        assert!(!procs.is_empty());
        assert!(mach.denom > 0);

        // 2. Open sysmontap, graphics, networking (replay=true), screenshot, and coreprofile
        //    concurrently over ONE single SharedDtxConnection!
        let sysmon_cfg = SysmontapConfig::default();
        let net_cfg = NetworkMonitorConfig {
            replay_last_recorded_session: true,
        };
        let (sysmon_res, gpu_res, net_res, shot_res, fps_res) = tokio::join!(
            SharedSysmontapService::start(&shared, &sysmon_cfg, Some(sys_attrs), Some(proc_attrs)),
            SharedGraphicsMonitorClient::connect(&shared),
            SharedNetworkMonitorClient::connect_with_config(&shared, &net_cfg),
            SharedScreenshotClient::connect(&shared),
            SharedCoreProfileSessionClient::connect(&shared),
        );
        let mut sysmon = sysmon_res.expect("SharedSysmontapService::start must succeed");
        let mut gpu = gpu_res.expect("SharedGraphicsMonitorClient::connect must succeed");
        let mut net =
            net_res.expect("SharedNetworkMonitorClient::connect_with_config must succeed");
        let screenshot = shot_res.expect("SharedScreenshotClient::connect must succeed");
        let mut fps = fps_res.expect("SharedCoreProfileSessionClient::connect must succeed");

        println!(
            "[shared] opened 6 channels on 1 connection: deviceinfo={} sysmon={} gpu={} net={} screenshot={} fps={}",
            device_info.channel_code(),
            sysmon.channel_code(),
            gpu.channel_code(),
            net.channel_code(),
            screenshot.channel_code(),
            fps.core_profile_channel(),
        );

        // 3. Drive ALL services concurrently!
        let sysmon_task = tokio::spawn(async move {
            let mut snapshots = 0usize;
            let mut cpu_seen = false;
            let mut mem_seen = false;
            let mut proc_seen = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
            while snapshots < 6 && tokio::time::Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(rem, sysmon.next_process_snapshot(&proc_names)).await {
                    Ok(Ok(Some(snap))) => {
                        snapshots += 1;
                        cpu_seen |= snap.system_cpu.is_some();
                        mem_seen |= snap.system_memory.is_some();
                        proc_seen |= !snap.processes.is_empty();
                    }
                    Ok(Ok(None)) => break,
                    Ok(Err(e)) => panic!("shared sysmontap error: {e}"),
                    Err(_) => break,
                }
            }
            let _ = sysmon.stop().await;
            (snapshots, cpu_seen, mem_seen, proc_seen)
        });

        let gpu_task = tokio::spawn(async move {
            let mut samples = 0usize;
            let mut last_payload = None;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
            while samples < 3 && tokio::time::Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(rem, gpu.next_sample()).await {
                    Ok(Ok(sample)) => {
                        samples += 1;
                        last_payload = Some(sample.payload);
                    }
                    Ok(Err(e)) => panic!("shared graphics error: {e}"),
                    Err(_) => break,
                }
            }
            let _ = gpu.stop().await;
            (samples, last_payload)
        });

        let net_task = tokio::spawn(async move {
            let mut events = 0usize;
            let mut updates = 0usize;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while events < 10 && tokio::time::Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(rem, net.next_event()).await {
                    Ok(Ok(ev)) => {
                        events += 1;
                        if matches!(ev, NetworkMonitorEvent::ConnectionUpdate(_)) {
                            updates += 1;
                        }
                    }
                    Ok(Err(e)) => panic!("shared network error: {e}"),
                    Err(_) => break,
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), net.stop()).await;
            (events, updates)
        });

        let fps_task = tokio::spawn(async move {
            fps.start(&CoreProfileConfig::lightweight_fps())
                .await
                .expect("shared lightweight_fps start must succeed");
            let mut chunks = 0usize;
            let mut notices = 0usize;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(rem, fps.next_event_step()).await {
                    Ok(Ok(Some(CoreProfileEvent::RawChunk(_)))) => chunks += 1,
                    Ok(Ok(Some(CoreProfileEvent::Notice(_)))) => notices += 1,
                    Ok(Ok(None)) => {}
                    Ok(Err(e)) => panic!("shared coreprofile error: {e}"),
                    Err(_) => break,
                }
            }
            let _ =
                tokio::time::timeout(Duration::from_secs(5), fps.stop_and_wait_for_end_notice())
                    .await;
            (chunks, notices)
        });

        let shot_task = tokio::spawn(async move {
            let t0 = Instant::now();
            let png1 = tokio::time::timeout(Duration::from_secs(10), screenshot.take_screenshot())
                .await
                .expect("screenshot #1 timed out")
                .expect("screenshot #1 must succeed");
            let dt1 = t0.elapsed().as_millis();
            tokio::time::sleep(Duration::from_millis(400)).await;
            let t1 = Instant::now();
            let png2 = tokio::time::timeout(Duration::from_secs(10), screenshot.take_screenshot())
                .await
                .expect("screenshot #2 timed out")
                .expect("screenshot #2 must succeed");
            let dt2 = t1.elapsed().as_millis();
            (png1, dt1, png2, dt2)
        });

        let (sys_res, gpu_res, net_res, fps_res, shot_res) =
            tokio::join!(sysmon_task, gpu_task, net_task, fps_task, shot_task);

        let (sys_snaps, cpu_seen, mem_seen, proc_seen) = sys_res.unwrap();
        let (gpu_samples, gpu_last) = gpu_res.unwrap();
        let (net_events, net_updates) = net_res.unwrap();
        let (fps_chunks, fps_notices) = fps_res.unwrap();
        let (png1, dt1, png2, dt2) = shot_res.unwrap();

        let png_magic = b"\x89PNG\r\n\x1a\n";
        println!(
            "[shared] RESULTS ({}ms total): sysmon=(snaps={sys_snaps}, cpu={cpu_seen}, mem={mem_seen}, proc={proc_seen}) | gpu=(samples={gpu_samples}, last={gpu_last:?}) | net=(events={net_events}, updates={net_updates}) | fps=(chunks={fps_chunks}, notices={fps_notices}) | screenshots=(#1: {}B/{dt1}ms, #2: {}B/{dt2}ms)",
            t_start.elapsed().as_millis(),
            png1.len(),
            png2.len(),
        );

        assert!(sys_snaps > 0 && cpu_seen && mem_seen);
        assert!(gpu_samples > 0, "expected live GPU samples");
        assert!(net_events > 0, "expected live network events");
        assert!(
            fps_chunks + fps_notices > 0,
            "expected live coreprofile traffic"
        );
        assert!(
            png1.len() > 1000 && png1.starts_with(png_magic),
            "screenshot #1 must be valid PNG"
        );
        assert!(
            png2.len() > 1000 && png2.starts_with(png_magic),
            "screenshot #2 must be valid PNG"
        );

        drop(device_info);
        let _ = shared.close(Duration::from_secs(2)).await;
    }
}
