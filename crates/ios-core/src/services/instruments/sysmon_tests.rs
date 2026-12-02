use super::*;
fn message(payload: DtxPayload) -> DtxMessage {
    DtxMessage {
        identifier: 1,
        conversation_idx: 0,
        channel_code: 1,
        expects_reply: false,
        payload,
    }
}
#[test]
fn process_archive_keeps_unsigned_sentinels_and_signed_values() {
    let values = plist::Value::Array(vec![
        plist::Value::Integer(42.into()),
        plist::Value::Integer(u64::MAX.into()),
        plist::Value::Integer((-1).into()),
    ]);
    let processes =
        plist::Value::Dictionary(plist::Dictionary::from_iter([("42".to_string(), values)]));
    let bytes = crate::archive_dict(vec![("Processes".into(), processes)]);
    let msg = checked_sysmontap_message(message(DtxPayload::Raw(bytes.into()))).unwrap();
    let sample = parse_process_snapshot(
        &msg,
        &[],
        &["pid".into(), "sentinel".into(), "signed".into()],
    )
    .unwrap();
    assert_eq!(sample.processes.len(), 1);
    assert_eq!(sample.processes[0]["pid"].as_u64(), Some(42));
    assert_eq!(sample.processes[0]["sentinel"].as_u64(), Some(u64::MAX));
    assert_eq!(sample.processes[0]["signed"].as_i64(), Some(-1));
}
#[test]
fn malformed_archive_and_remote_error_do_not_silently_wait_for_another_snapshot() {
    assert!(
        checked_sysmontap_message(message(DtxPayload::Raw(bytes::Bytes::from_static(
            b"not-an-archive"
        ))))
        .is_err()
    );
    assert!(
        checked_sysmontap_message(message(DtxPayload::Error(NSObject::String(
            "rejected".into()
        ))))
        .is_err()
    );
}

#[test]
fn parse_system_memory_handles_vm_counts_page_size_and_fallbacks() {
    let sys_names = vec![
        "vmFreeCount".to_string(),
        "vmUsedCount".to_string(),
        "vmWireCount".to_string(),
    ];
    let msg = message(DtxPayload::Response(NSObject::Array(vec![NSObject::Dict(
        indexmap::IndexMap::from_iter([(
            "System".to_string(),
            NSObject::Array(vec![
                NSObject::Uint(1_000),
                NSObject::Uint(3_000),
                NSObject::Uint(500),
            ]),
        )]),
    )])));
    let sample = parse_process_snapshot(&msg, &sys_names, &[]).unwrap();
    assert!(sample.processes.is_empty());
    assert!(sample.system_cpu.is_none());
    let sys = sample.system.as_ref().expect("system attrs should parse");
    assert_eq!(sys["vmFreeCount"].as_u64(), Some(1_000));
    assert_eq!(sys["vmUsedCount"].as_u64(), Some(3_000));
    assert_eq!(sys["vmWireCount"].as_u64(), Some(500));
    assert_eq!(
        sample.system_memory,
        Some(MemSample {
            memory_used: 3_000 * 16_384,
            memory_total: 4_000 * 16_384,
        })
    );

    // Explicit vmPageSize + int/ext/wire fallback when vmUsedCount is absent
    let msg_custom_page = message(DtxPayload::Response(NSObject::Array(vec![NSObject::Dict(
        indexmap::IndexMap::from_iter([(
            "System".to_string(),
            NSObject::Dict(indexmap::IndexMap::from_iter([
                ("vmPageSize".to_string(), NSObject::Uint(4096)),
                ("vmIntPageCount".to_string(), NSObject::Uint(100)),
                ("vmExtPageCount".to_string(), NSObject::Uint(50)),
                ("vmWireCount".to_string(), NSObject::Uint(25)),
                ("vmFreeCount".to_string(), NSObject::Uint(25)),
            ])),
        )]),
    )])));
    let sample_custom = parse_process_snapshot(&msg_custom_page, &[], &[]).unwrap();
    assert_eq!(
        sample_custom.system_memory,
        Some(MemSample {
            memory_used: 175 * 4096,
            memory_total: 200 * 4096,
        })
    );

    // Real iOS 27.2.1 iPhone16,2 (8GB) sysmontap reports physMemSize in VM pages
    // equal to vmUsedCount + vmFreeCount (469004 + 20949 = 489953 pages * 16384 = ~7.48 GiB).
    let ios27_msg = message(DtxPayload::Response(NSObject::Array(vec![NSObject::Dict(
        indexmap::IndexMap::from_iter([(
            "System".to_string(),
            NSObject::Dict(indexmap::IndexMap::from_iter([
                ("physMemSize".to_string(), NSObject::Uint(489_953)),
                ("vmUsedCount".to_string(), NSObject::Uint(469_004)),
                ("vmFreeCount".to_string(), NSObject::Uint(20_949)),
            ])),
        )]),
    )])));
    let ios27_sample = parse_process_snapshot(&ios27_msg, &[], &[]).unwrap();
    assert_eq!(
        ios27_sample.system_memory,
        Some(MemSample {
            memory_used: 469_004 * 16_384,
            memory_total: 489_953 * 16_384,
        })
    );

    // Empty dicts do not emit empty phantom snapshots
    let empty_msg = message(DtxPayload::Response(NSObject::Array(vec![NSObject::Dict(
        indexmap::IndexMap::new(),
    )])));
    assert!(parse_process_snapshot(&empty_msg, &sys_names, &[]).is_none());
}

fn archive_sample_array(entries: Vec<plist::Value>) -> Vec<u8> {
    let archived = crate::archive_dict(vec![("samples".to_owned(), plist::Value::Array(entries))]);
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
    payload
}

#[tokio::test]
async fn next_process_snapshot_yields_standalone_system_cpu_and_memory_frames() {
    use crate::services::dtx::{encode_dtx, read_dtx_frame};
    use tokio::io::AsyncWriteExt;

    let (stream, mut peer) = tokio::io::duplex(16384);
    let sys_attrs = vec![
        plist::Value::String("vmFreeCount".into()),
        plist::Value::String("vmUsedCount".into()),
        plist::Value::String("vmWireCount".into()),
    ];
    let proc_attrs = vec![
        plist::Value::String("pid".into()),
        plist::Value::String("cpuUsage".into()),
    ];
    let proc_attr_names = vec!["pid".to_string(), "cpuUsage".to_string()];

    let server = tokio::spawn(async move {
        // 1. request_channel
        let ch_req = read_dtx_frame(&mut peer).await.unwrap();
        peer.write_all(&encode_dtx(ch_req.identifier, 1, 0, false, 3, &[], &[]))
            .await
            .unwrap();
        // 2. setConfig:
        let cfg_req = read_dtx_frame(&mut peer).await.unwrap();
        peer.write_all(&encode_dtx(
            cfg_req.identifier,
            1,
            cfg_req.channel_code,
            false,
            3,
            &[],
            &[],
        ))
        .await
        .unwrap();
        // 3. start
        let start_req = read_dtx_frame(&mut peer).await.unwrap();
        let ch = start_req.channel_code;

        // Frame 1: Standalone SystemCPUUsage (no Processes dict!)
        let mut cpu_dict = plist::Dictionary::new();
        cpu_dict.insert("CPUCount".into(), plist::Value::Integer(6.into()));
        cpu_dict.insert("EnabledCPUs".into(), plist::Value::Integer(6.into()));
        cpu_dict.insert("Type".into(), plist::Value::Integer(43.into()));
        cpu_dict.insert(
            "SystemCPUUsage".into(),
            plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "CPU_TotalLoad".to_string(),
                plist::Value::Real(120.5),
            )])),
        );
        let cpu_payload = archive_sample_array(vec![plist::Value::Dictionary(cpu_dict)]);
        peer.write_all(&encode_dtx(20, 0, -ch, false, 3, &cpu_payload, &[]))
            .await
            .unwrap();

        // Frame 2: Standalone System memory frame (no Processes dict, no SystemCPUUsage!)
        let mut mem_dict = plist::Dictionary::new();
        mem_dict.insert(
            "System".into(),
            plist::Value::Array(vec![
                plist::Value::Integer(2048.into()),
                plist::Value::Integer(6144.into()),
                plist::Value::Integer(512.into()),
            ]),
        );
        let mem_payload = archive_sample_array(vec![plist::Value::Dictionary(mem_dict)]);
        peer.write_all(&encode_dtx(21, 0, -ch, false, 3, &mem_payload, &[]))
            .await
            .unwrap();

        // Frame 3: Processes frame
        let mut procs = plist::Dictionary::new();
        procs.insert(
            "100".into(),
            plist::Value::Array(vec![
                plist::Value::Integer(100.into()),
                plist::Value::Real(60.0),
            ]),
        );
        procs.insert(
            "200".into(),
            plist::Value::Array(vec![
                plist::Value::Integer(200.into()),
                plist::Value::Real(40.0),
            ]),
        );
        let mut proc_dict = plist::Dictionary::new();
        proc_dict.insert("Processes".into(), plist::Value::Dictionary(procs));
        let proc_payload = archive_sample_array(vec![plist::Value::Dictionary(proc_dict)]);
        peer.write_all(&encode_dtx(22, 0, -ch, false, 3, &proc_payload, &[]))
            .await
            .unwrap();

        let _stop = read_dtx_frame(&mut peer).await.unwrap();
    });

    let mut svc = SysmontapService::start(
        stream,
        &SysmontapConfig::default(),
        Some(sys_attrs),
        Some(proc_attrs),
    )
    .await
    .unwrap();

    // Standalone CPU frame MUST be yielded instead of dropped
    let s1 = svc
        .next_process_snapshot(&proc_attr_names)
        .await
        .unwrap()
        .expect("standalone SystemCPUUsage frame must be yielded");
    assert!(s1.processes.is_empty());
    let cpu = s1.system_cpu.expect("system_cpu must be present");
    assert_eq!(cpu.cpu_count, 6);
    assert_eq!(cpu.cpu_total_load, 120.5);
    assert!(s1.system.is_none());
    assert!(s1.system_memory.is_none());

    // Standalone System memory frame MUST be yielded with parsed MemSample
    let s2 = svc
        .next_process_snapshot(&proc_attr_names)
        .await
        .unwrap()
        .expect("standalone System memory frame must be yielded");
    assert!(s2.processes.is_empty());
    assert!(s2.system_cpu.is_none());
    assert_eq!(
        s2.system_memory,
        Some(MemSample {
            memory_used: 6144 * 16_384,
            memory_total: 8192 * 16_384,
        })
    );
    assert_eq!(
        s2.system.as_ref().unwrap()["vmWireCount"].as_u64(),
        Some(512)
    );

    // Processes frame follows cleanly
    let s3 = svc
        .next_process_snapshot(&proc_attr_names)
        .await
        .unwrap()
        .expect("processes frame must be yielded");
    assert_eq!(s3.processes.len(), 2);

    svc.stop().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn next_mem_sample_skips_cpu_only_frames_and_returns_system_memory() {
    use crate::services::dtx::{encode_dtx, read_dtx_frame};
    use tokio::io::AsyncWriteExt;

    let (stream, mut peer) = tokio::io::duplex(8192);
    let sys_attrs = vec![
        plist::Value::String("vmFreeCount".into()),
        plist::Value::String("vmUsedCount".into()),
    ];

    let server = tokio::spawn(async move {
        let ch_req = read_dtx_frame(&mut peer).await.unwrap();
        peer.write_all(&encode_dtx(ch_req.identifier, 1, 0, false, 3, &[], &[]))
            .await
            .unwrap();
        let cfg_req = read_dtx_frame(&mut peer).await.unwrap();
        peer.write_all(&encode_dtx(
            cfg_req.identifier,
            1,
            cfg_req.channel_code,
            false,
            3,
            &[],
            &[],
        ))
        .await
        .unwrap();
        let start_req = read_dtx_frame(&mut peer).await.unwrap();
        let ch = start_req.channel_code;

        // First send a CPU-only frame
        let mut cpu_dict = plist::Dictionary::new();
        cpu_dict.insert(
            "SystemCPUUsage".into(),
            plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "CPU_TotalLoad".to_string(),
                plist::Value::Real(50.0),
            )])),
        );
        let cpu_payload = archive_sample_array(vec![plist::Value::Dictionary(cpu_dict)]);
        peer.write_all(&encode_dtx(30, 0, -ch, false, 3, &cpu_payload, &[]))
            .await
            .unwrap();

        // Then send a System memory frame
        let mut mem_dict = plist::Dictionary::new();
        mem_dict.insert(
            "System".into(),
            plist::Value::Array(vec![
                plist::Value::Integer(500.into()),
                plist::Value::Integer(1500.into()),
            ]),
        );
        let mem_payload = archive_sample_array(vec![plist::Value::Dictionary(mem_dict)]);
        peer.write_all(&encode_dtx(31, 0, -ch, false, 3, &mem_payload, &[]))
            .await
            .unwrap();

        let _stop = read_dtx_frame(&mut peer).await.unwrap();
    });

    let mut svc =
        SysmontapService::start(stream, &SysmontapConfig::default(), Some(sys_attrs), None)
            .await
            .unwrap();

    let mem = svc.next_mem_sample().await.unwrap().expect("mem sample");
    assert_eq!(
        mem,
        MemSample {
            memory_used: 1500 * 16_384,
            memory_total: 2000 * 16_384,
        }
    );
    svc.stop().await.unwrap();
    server.await.unwrap();
}
