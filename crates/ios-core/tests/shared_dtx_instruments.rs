//! End-to-end loopback tests verifying that all major Instruments services
//! (`sysmontap`, `graphics.opengl`, `networking`, `deviceinfo`, `screenshot`,
//! and `coreprofilesessiontap`) safely multiplex concurrently over a single
//! `SharedDtxConnection`.

#![cfg(feature = "instruments")]

use std::collections::HashMap;
use std::time::Duration;

use bytes::Bytes;
use ios_core::dtx::{encode_dtx, read_dtx_frame, DtxPayload, NSObject, SharedDtxConnection};
use ios_core::instruments::{
    take_screenshot_dtx_shared, CoreProfileConfig, CoreProfileEvent, MemSample,
    NetworkMonitorConfig, NetworkMonitorEvent, SharedCoreProfileSessionClient,
    SharedDeviceInfoClient, SharedGraphicsMonitorClient, SharedNetworkMonitorClient,
    SharedScreenshotClient, SharedSysmontapService, SysmontapConfig, APP_LISTING_SVC,
    CORE_PROFILE_SESSION_SVC, DEVICE_INFO_SVC, GRAPHICS_MONITOR_SVC, NETWORK_MONITOR_SVC,
    SCREENSHOT_SVC, SYSMONTAP,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MSG_UNKNOWN_TYPE_ONE: u32 = 1;
const MSG_RESPONSE: u32 = 3;

fn archive_root_array(entries: Vec<plist::Value>) -> Vec<u8> {
    let archived = ios_core::archive_dict(vec![("items".to_owned(), plist::Value::Array(entries))]);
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
    let mut out = Vec::new();
    document.to_writer_binary(&mut out).unwrap();
    out
}

fn archive_network_update_with_nulls() -> Vec<u8> {
    use plist::{Dictionary, Uid, Value};

    let mut arr_class = Dictionary::new();
    arr_class.insert("$classname".into(), Value::String("NSArray".into()));
    arr_class.insert(
        "$classes".into(),
        Value::Array(vec![
            Value::String("NSArray".into()),
            Value::String("NSObject".into()),
        ]),
    );

    let mut inner = Dictionary::new();
    inner.insert("$class".into(), Value::Uid(Uid::new(6)));
    inner.insert(
        "NS.objects".into(),
        Value::Array(vec![
            Value::Uid(Uid::new(3)),
            Value::Uid(Uid::new(4)),
            Value::Uid(Uid::new(0)), // $null
            Value::Uid(Uid::new(0)), // $null
        ]),
    );

    let mut outer = Dictionary::new();
    outer.insert("$class".into(), Value::Uid(Uid::new(6)));
    outer.insert(
        "NS.objects".into(),
        Value::Array(vec![Value::Uid(Uid::new(2)), Value::Uid(Uid::new(5))]),
    );

    let objects = vec![
        Value::String("$null".into()),
        Value::Dictionary(outer),
        Value::Integer(2.into()),
        Value::Integer(42.into()),
        Value::Integer(8192.into()),
        Value::Dictionary(inner),
        Value::Dictionary(arr_class),
    ];

    let mut top = Dictionary::new();
    top.insert("root".into(), Value::Uid(Uid::new(1)));
    let mut doc = Dictionary::new();
    doc.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
    doc.insert("$version".into(), Value::Integer(100000.into()));
    doc.insert("$top".into(), Value::Dictionary(top));
    doc.insert("$objects".into(), Value::Array(objects));

    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &Value::Dictionary(doc)).unwrap();
    out
}

#[tokio::test]
async fn shared_dtx_multiplexes_all_instruments_services_concurrently() {
    let _ = APP_LISTING_SVC; // ensure constant stays exported
    let (client_stream, mut server) = tokio::io::duplex(64 * 1024);
    let shared = SharedDtxConnection::new(client_stream);

    // Mock Instruments server capable of handling interleaved multi-channel traffic.
    let server_task = tokio::spawn(async move {
        let mut channels: HashMap<i32, String> = HashMap::new();
        let mut saw_replay_last_recorded = false;
        let mut screenshot_count = 0usize;

        while let Ok(frame) = read_dtx_frame(&mut server).await {
            match frame.payload {
                DtxPayload::MethodInvocation { selector, args } => {
                    match selector.as_str() {
                        "_requestChannelWithCode:identifier:" => {
                            let code = match args.first() {
                                Some(NSObject::Int(v)) => *v as i32,
                                Some(NSObject::Uint(v)) => *v as i32,
                                other => panic!("unexpected channel code: {other:?}"),
                            };
                            let svc = match args.get(1) {
                                Some(NSObject::String(name)) => name.clone(),
                                other => panic!("unexpected service name: {other:?}"),
                            };
                            channels.insert(code, svc);
                            server
                                .write_all(&encode_dtx(
                                    frame.identifier,
                                    1,
                                    0,
                                    false,
                                    MSG_RESPONSE,
                                    &[],
                                    &[],
                                ))
                                .await
                                .unwrap();
                        }
                        "sysmonSystemAttributes" => {
                            let payload = ios_core::archive_array(vec![
                                plist::Value::String("vmFreeCount".into()),
                                plist::Value::String("vmUsedCount".into()),
                            ]);
                            server
                                .write_all(&encode_dtx(
                                    frame.identifier,
                                    1,
                                    frame.channel_code,
                                    false,
                                    MSG_RESPONSE,
                                    &payload,
                                    &[],
                                ))
                                .await
                                .unwrap();
                        }
                        "sysmonProcessAttributes" => {
                            let payload = ios_core::archive_array(vec![
                                plist::Value::String("pid".into()),
                                plist::Value::String("cpuUsage".into()),
                            ]);
                            server
                                .write_all(&encode_dtx(
                                    frame.identifier,
                                    1,
                                    frame.channel_code,
                                    false,
                                    MSG_RESPONSE,
                                    &payload,
                                    &[],
                                ))
                                .await
                                .unwrap();
                        }
                        "runningProcesses" => {
                            let proc_entry =
                                plist::Value::Dictionary(plist::Dictionary::from_iter([
                                    ("pid".to_string(), plist::Value::Integer(4242.into())),
                                    ("name".to_string(), plist::Value::String("GameApp".into())),
                                    (
                                        "realAppName".to_string(),
                                        plist::Value::String("GameApp".into()),
                                    ),
                                    ("isApplication".to_string(), plist::Value::Boolean(true)),
                                ]));
                            let payload = archive_root_array(vec![proc_entry]);
                            server
                                .write_all(&encode_dtx(
                                    frame.identifier,
                                    1,
                                    frame.channel_code,
                                    false,
                                    MSG_RESPONSE,
                                    &payload,
                                    &[],
                                ))
                                .await
                                .unwrap();
                        }
                        "machTimeInfo" => {
                            let payload = ios_core::archive_array(vec![
                                plist::Value::Integer(0.into()),
                                plist::Value::Integer(125.into()),
                                plist::Value::Integer(3.into()),
                            ]);
                            server
                                .write_all(&encode_dtx(
                                    frame.identifier,
                                    1,
                                    frame.channel_code,
                                    false,
                                    MSG_RESPONSE,
                                    &payload,
                                    &[],
                                ))
                                .await
                                .unwrap();
                        }
                        "setConfig:" => {
                            if frame.expects_reply {
                                server
                                    .write_all(&encode_dtx(
                                        frame.identifier,
                                        1,
                                        frame.channel_code,
                                        false,
                                        MSG_RESPONSE,
                                        &[],
                                        &[],
                                    ))
                                    .await
                                    .unwrap();
                            }
                        }
                        "start" => {
                            let svc = channels
                                .get(&frame.channel_code)
                                .cloned()
                                .unwrap_or_default();
                            if svc == SYSMONTAP {
                                // Emit standalone SystemCPUUsage + standalone System memory + Processes
                                let mut cpu_dict = plist::Dictionary::new();
                                cpu_dict.insert("CPUCount".into(), plist::Value::Integer(6.into()));
                                cpu_dict
                                    .insert("EnabledCPUs".into(), plist::Value::Integer(6.into()));
                                cpu_dict.insert(
                                    "SystemCPUUsage".into(),
                                    plist::Value::Dictionary(plist::Dictionary::from_iter([(
                                        "CPU_TotalLoad".to_string(),
                                        plist::Value::Real(88.5),
                                    )])),
                                );
                                let cpu_payload =
                                    archive_root_array(vec![plist::Value::Dictionary(cpu_dict)]);
                                server
                                    .write_all(&encode_dtx(
                                        1001,
                                        0,
                                        -frame.channel_code,
                                        false,
                                        MSG_RESPONSE,
                                        &cpu_payload,
                                        &[],
                                    ))
                                    .await
                                    .unwrap();

                                let mut mem_dict = plist::Dictionary::new();
                                mem_dict.insert(
                                    "System".into(),
                                    plist::Value::Array(vec![
                                        plist::Value::Integer(1000.into()),
                                        plist::Value::Integer(3000.into()),
                                    ]),
                                );
                                let mem_payload =
                                    archive_root_array(vec![plist::Value::Dictionary(mem_dict)]);
                                server
                                    .write_all(&encode_dtx(
                                        1002,
                                        0,
                                        -frame.channel_code,
                                        false,
                                        MSG_RESPONSE,
                                        &mem_payload,
                                        &[],
                                    ))
                                    .await
                                    .unwrap();
                            } else if svc == CORE_PROFILE_SESSION_SVC {
                                // Emit raw kperf trace chunk on coreprofile channel
                                server
                                    .write_all(&encode_dtx(
                                        1010,
                                        0,
                                        -frame.channel_code,
                                        false,
                                        MSG_UNKNOWN_TYPE_ONE,
                                        b"kperf-chunk-bytes",
                                        &[],
                                    ))
                                    .await
                                    .unwrap();
                            }
                        }
                        "startSamplingAtTimeInterval:" => {
                            server
                                .write_all(&encode_dtx(
                                    frame.identifier,
                                    1,
                                    frame.channel_code,
                                    false,
                                    MSG_RESPONSE,
                                    &[],
                                    &[],
                                ))
                                .await
                                .unwrap();
                            let gpu = ios_core::archive_dict(vec![
                                (
                                    "Device Utilization %".to_string(),
                                    plist::Value::Integer(45.into()),
                                ),
                                (
                                    "Renderer Utilization %".to_string(),
                                    plist::Value::Integer(32.into()),
                                ),
                                (
                                    "Tiler Utilization %".to_string(),
                                    plist::Value::Integer(18.into()),
                                ),
                            ]);
                            server
                                .write_all(&encode_dtx(
                                    1003,
                                    0,
                                    -frame.channel_code,
                                    false,
                                    MSG_RESPONSE,
                                    &gpu,
                                    &[],
                                ))
                                .await
                                .unwrap();
                        }
                        "replayLastRecordedSession" => {
                            saw_replay_last_recorded = true;
                            server
                                .write_all(&encode_dtx(
                                    frame.identifier,
                                    1,
                                    frame.channel_code,
                                    false,
                                    MSG_RESPONSE,
                                    &[],
                                    &[],
                                ))
                                .await
                                .unwrap();
                        }
                        "startMonitoring" => {
                            let update = archive_network_update_with_nulls();
                            server
                                .write_all(&encode_dtx(
                                    1004,
                                    0,
                                    -frame.channel_code,
                                    false,
                                    MSG_RESPONSE,
                                    &update,
                                    &[],
                                ))
                                .await
                                .unwrap();
                        }
                        "takeScreenshot" => {
                            screenshot_count += 1;
                            let png = format!("png-frame-{screenshot_count}");
                            let payload = ios_core::archive_data(png.as_bytes());
                            server
                                .write_all(&encode_dtx(
                                    frame.identifier,
                                    1,
                                    frame.channel_code,
                                    false,
                                    MSG_RESPONSE,
                                    &payload,
                                    &[],
                                ))
                                .await
                                .unwrap();
                        }
                        "stopMonitoring" => {
                            server
                                .write_all(&encode_dtx(
                                    frame.identifier,
                                    1,
                                    frame.channel_code,
                                    false,
                                    MSG_RESPONSE,
                                    &[],
                                    &[],
                                ))
                                .await
                                .unwrap();
                        }
                        "stop" | "stopSampling" => {}
                        other => panic!("unexpected selector: {other}"),
                    }
                }
                DtxPayload::Empty => {}
                other => panic!("unexpected client frame: {other:?}"),
            }
        }

        // Verify all expected service channels were opened over the single shared connection
        let mut opened: Vec<String> = channels.into_values().collect();
        opened.sort();
        assert!(opened.contains(&DEVICE_INFO_SVC.to_string()));
        assert!(opened.contains(&SYSMONTAP.to_string()));
        assert!(opened.contains(&GRAPHICS_MONITOR_SVC.to_string()));
        assert!(opened.contains(&NETWORK_MONITOR_SVC.to_string()));
        assert!(opened.contains(&SCREENSHOT_SVC.to_string()));
        assert!(opened.contains(&CORE_PROFILE_SESSION_SVC.to_string()));
        assert!(saw_replay_last_recorded);
        assert_eq!(screenshot_count, 2);

        let mut leftover = Vec::new();
        let _ = server.read_to_end(&mut leftover).await;
    });

    // 1. Query sysmon attributes & running processes via SharedDeviceInfoClient
    let device_info = SharedDeviceInfoClient::connect(&shared).await.unwrap();
    let (sys_attrs, proc_attrs, procs) = tokio::join!(
        device_info.system_attributes(),
        device_info.process_attributes(),
        device_info.running_processes(),
    );
    let sys_attrs = sys_attrs.unwrap();
    let proc_attrs = proc_attrs.unwrap();
    let procs = procs.unwrap();
    assert_eq!(procs.len(), 1);
    assert_eq!(procs[0].pid, 4242);
    assert_eq!(procs[0].name, "GameApp");

    // 2. Open sysmontap, graphics, networking (with replayLastRecordedSession),
    //    screenshot, and core_profile_session CONCURRENTLY on the same SharedDtxConnection!
    let sysmon_cfg = SysmontapConfig::default();
    let net_cfg = NetworkMonitorConfig {
        replay_last_recorded_session: true,
    };
    let (sysmon, graphics, network, screenshot_client, profile) = tokio::join!(
        SharedSysmontapService::start(&shared, &sysmon_cfg, Some(sys_attrs), Some(proc_attrs),),
        SharedGraphicsMonitorClient::connect(&shared),
        SharedNetworkMonitorClient::connect_with_config(&shared, &net_cfg),
        SharedScreenshotClient::connect(&shared),
        SharedCoreProfileSessionClient::connect(&shared),
    );
    let mut sysmon = sysmon.unwrap();
    let mut graphics = graphics.unwrap();
    let mut network = network.unwrap();
    let screenshot_client = screenshot_client.unwrap();
    let mut profile = profile.unwrap();

    // 3. Concurrently stream from all channels + invoke screenshot RPCs
    let proc_names = vec!["pid".to_string(), "cpuUsage".to_string()];
    let sysmon_task = tokio::spawn(async move {
        let cpu_snap = sysmon
            .next_process_snapshot(&proc_names)
            .await
            .unwrap()
            .unwrap();
        let mem_snap = sysmon
            .next_process_snapshot(&proc_names)
            .await
            .unwrap()
            .unwrap();
        sysmon.stop().await.unwrap();
        (cpu_snap, mem_snap)
    });

    let graphics_task = tokio::spawn(async move {
        let sample = graphics.next_sample().await.unwrap();
        graphics.stop().await.unwrap();
        sample
    });

    let network_task = tokio::spawn(async move {
        let event = network.next_event().await.unwrap();
        network.stop().await.unwrap();
        event
    });

    let profile_task = tokio::spawn(async move {
        assert_eq!(profile.mach_time_info().numer, 125);
        assert_eq!(profile.mach_time_info().denom, 3);
        profile
            .start(&CoreProfileConfig::lightweight_fps())
            .await
            .unwrap();
        let event = profile.next_event().await.unwrap();
        profile.stop().await.unwrap();
        event
    });

    let screenshot_task = tokio::spawn(async move {
        let first = screenshot_client.take_screenshot().await.unwrap();
        first
    });

    let shared_for_oneshot = shared.clone();
    let oneshot_screenshot_task = tokio::spawn(async move {
        take_screenshot_dtx_shared(&shared_for_oneshot)
            .await
            .unwrap()
    });

    let ((cpu_snap, mem_snap), gpu_sample, net_event, profile_event, png_a, png_b) =
        tokio::time::timeout(Duration::from_secs(5), async {
            let sys = sysmon_task.await.unwrap();
            let gpu = graphics_task.await.unwrap();
            let net = network_task.await.unwrap();
            let prof = profile_task.await.unwrap();
            let s1 = screenshot_task.await.unwrap();
            let s2 = oneshot_screenshot_task.await.unwrap();
            (sys, gpu, net, prof, s1, s2)
        })
        .await
        .expect("concurrent multi-channel instruments workflow timed out");

    assert!(cpu_snap.processes.is_empty());
    assert_eq!(cpu_snap.system_cpu.unwrap().cpu_total_load, 88.5);
    assert!(mem_snap.processes.is_empty());
    assert_eq!(
        mem_snap.system_memory,
        Some(MemSample {
            memory_used: 3000 * 16_384,
            memory_total: 4000 * 16_384,
        })
    );
    assert_eq!(gpu_sample.payload["Device Utilization %"], 45);
    assert_eq!(gpu_sample.payload["Renderer Utilization %"], 32);
    assert_eq!(gpu_sample.payload["Tiler Utilization %"], 18);
    match net_event {
        NetworkMonitorEvent::ConnectionUpdate(u) => {
            assert_eq!(u.rx_packets, 42);
            assert_eq!(u.rx_bytes, 8192);
            assert_eq!(u.tx_packets, 0);
            assert_eq!(u.tx_bytes, 0);
        }
        other => panic!("unexpected network event: {other:?}"),
    }
    assert_eq!(
        profile_event,
        CoreProfileEvent::RawChunk(Bytes::from_static(b"kperf-chunk-bytes"))
    );
    let mut pngs = vec![png_a, png_b];
    pngs.sort();
    assert_eq!(
        pngs,
        vec![
            Bytes::from_static(b"png-frame-1"),
            Bytes::from_static(b"png-frame-2"),
        ]
    );

    drop(device_info);
    shared.close(Duration::from_secs(2)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server should finish cleanly after close")
        .unwrap();
}
