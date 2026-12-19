//! Minimal packet capture client for `com.apple.pcapd`.
//!
//! The service sends lockdown plist frames whose payload is a `Data` blob containing
//! an iOS-specific packet header followed by the captured packet bytes.

use plist::Value;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::time::{timeout_at, Instant};

pub const SERVICE_NAME: &str = "com.apple.pcapd";
const DEFAULT_HEADER_SIZE: usize = 95;
const FAKE_ETHERNET_HEADER: [u8; 14] = [
    0xbe, 0xfe, 0xbe, 0xfe, 0xbe, 0xfe, 0xbe, 0xfe, 0xbe, 0xfe, 0xbe, 0xfe, 0x08, 0x00,
];

service_error!(PcapError);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedPacket {
    pub ts_sec: u32,
    pub ts_usec: u32,
    pub interface_name: String,
    pub pid: i32,
    pub pid2: i32,
    pub proc_name: String,
    pub proc_name2: String,
    pub payload: Vec<u8>,
}

impl CapturedPacket {
    /// Returns true if `filter` matches this packet's full unit-qualified interface name
    /// (e.g. `en0`, `pdp_ip0`) or its unitless interface base name (e.g. `en`, `pdp_ip`).
    pub fn matches_interface(&self, filter: &str) -> bool {
        let filter = filter.trim();
        if filter.is_empty() {
            return false;
        }
        let base = self
            .interface_name
            .trim_end_matches(|c: char| c.is_ascii_digit());
        self.interface_name == filter || (!base.is_empty() && base == filter)
    }
}

/// IP addresses observed in packets sourced by the device's Wi-Fi MAC.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct NetworkInfo {
    pub mac: String,
    pub ipv4: String,
    pub ipv6: String,
}

impl NetworkInfo {
    pub fn complete(&self) -> bool {
        !self.mac.is_empty() && !self.ipv4.is_empty() && !self.ipv6.is_empty()
    }
}

/// Bounds for [`PcapClient::find_ip`]. A finite deadline and packet/byte caps
/// are mandatory so a device that emits only unrelated traffic cannot keep a
/// caller blocked forever or consume unbounded memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindIpLimits {
    pub timeout: Duration,
    pub max_packets: usize,
    pub max_bytes: usize,
}

impl Default for FindIpLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            max_packets: 512,
            max_bytes: 16 * 1024 * 1024,
        }
    }
}

pub struct PcapClient<S> {
    stream: S,
}

impl<S: AsyncRead + AsyncWrite + Unpin> PcapClient<S> {
    pub fn new(stream: S) -> Self {
        Self { stream }
    }

    pub async fn next_packet(&mut self) -> Result<CapturedPacket, PcapError> {
        let mut len_buf = [0u8; 4];
        self.stream.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        const MAX_PLIST_SIZE: usize = 4 * 1024 * 1024;
        if len > MAX_PLIST_SIZE {
            return Err(PcapError::Protocol(format!(
                "plist length {len} exceeds maximum of {MAX_PLIST_SIZE}"
            )));
        }

        let mut buf = vec![0u8; len];
        self.stream.read_exact(&mut buf).await?;
        let payload = plist::from_bytes::<Value>(&buf)?
            .into_data()
            .ok_or_else(|| PcapError::Protocol("pcap plist payload was not data".into()))?;

        decode_packet(&payload)
    }

    /// Read pcap frames until both IPv4 and IPv6 source addresses are found
    /// for `mac`, using the same packet-source matching algorithm as go-ios.
    pub async fn find_ip(
        &mut self,
        mac: &str,
        limits: FindIpLimits,
    ) -> Result<NetworkInfo, PcapError> {
        let mac_bytes = parse_mac(mac)
            .ok_or_else(|| PcapError::Protocol(format!("invalid Wi-Fi MAC address: {mac:?}")))?;
        if limits.timeout.is_zero() {
            return Err(PcapError::Protocol(
                "IP finder timeout must be non-zero".into(),
            ));
        }
        if limits.max_packets == 0 || limits.max_bytes == 0 {
            return Err(PcapError::Protocol(
                "IP finder packet and byte limits must be non-zero".into(),
            ));
        }
        let deadline = Instant::now()
            .checked_add(limits.timeout)
            .ok_or_else(|| PcapError::Protocol("IP finder timeout is too large".into()))?;
        let mut info = NetworkInfo {
            mac: format_mac(mac_bytes),
            ..NetworkInfo::default()
        };
        let mut packets = 0usize;
        let mut bytes = 0usize;
        while packets < limits.max_packets && bytes < limits.max_bytes {
            let packet = timeout_at(deadline, self.next_packet())
                .await
                .map_err(|error| {
                    PcapError::Io(crate::error::context::retained_io(
                        std::io::ErrorKind::TimedOut,
                        "find packet capture IP",
                        error,
                    ))
                })??;
            packets += 1;
            bytes = bytes.saturating_add(packet.payload.len());
            if bytes > limits.max_bytes {
                break;
            }
            find_ips_in_packet(&packet.payload, mac_bytes, &mut info);
            if info.complete() {
                return Ok(info);
            }
        }
        if packets >= limits.max_packets {
            return Err(PcapError::Protocol(format!(
                "IP finder packet limit reached ({})",
                limits.max_packets
            )));
        }
        Err(PcapError::Protocol(format!(
            "IP finder byte limit reached ({})",
            limits.max_bytes
        )))
    }
}

fn parse_mac(mac: &str) -> Option<[u8; 6]> {
    let mut bytes = [0u8; 6];
    let mut parts = mac.split(':');
    for byte in &mut bytes {
        let part = parts.next()?;
        if part.len() != 2 {
            return None;
        }
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(bytes)
}

fn format_mac(mac: [u8; 6]) -> String {
    mac.iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn find_ips_in_packet(packet: &[u8], mac: [u8; 6], info: &mut NetworkInfo) {
    if packet.len() < 14 || packet[6..12] != mac {
        return;
    }
    let mut network_offset = 14usize;
    let mut ether_type = u16::from_be_bytes([packet[12], packet[13]]);
    while matches!(ether_type, 0x8100 | 0x88a8 | 0x9100) {
        if packet.len() < network_offset + 4 {
            return;
        }
        ether_type = u16::from_be_bytes([packet[network_offset + 2], packet[network_offset + 3]]);
        network_offset += 4;
    }
    match ether_type {
        0x0800 if packet.len() >= network_offset + 20 => {
            let ip = &packet[network_offset..];
            let ihl = usize::from(ip[0] & 0x0f) * 4;
            if ip[0] >> 4 == 4 && ihl >= 20 && ip.len() >= ihl {
                info.ipv4 = std::net::Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]).to_string();
            }
        }
        0x86dd if packet.len() >= network_offset + 40 => {
            let ip = &packet[network_offset..];
            if ip[0] >> 4 == 6 {
                let mut address = [0u8; 16];
                address.copy_from_slice(&ip[8..24]);
                info.ipv6 = std::net::Ipv6Addr::from(address).to_string();
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PacketFilter {
    pub pid: Option<i32>,
    pub process_prefix: Option<String>,
}

impl PacketFilter {
    pub fn matches(&self, packet: &CapturedPacket) -> bool {
        if let Some(pid) = self.pid {
            if packet.pid != pid && packet.pid2 != pid {
                return false;
            }
        }

        if let Some(prefix) = &self.process_prefix {
            if !packet.proc_name.starts_with(prefix) && !packet.proc_name2.starts_with(prefix) {
                return false;
            }
        }

        true
    }
}

pub fn write_global_header<W: std::io::Write>(writer: &mut W) -> Result<(), PcapError> {
    writer.write_all(&[
        0xd4, 0xc3, 0xb2, 0xa1, 0x02, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xff, 0xff, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
    ])?;
    writer.flush()?;
    Ok(())
}

pub fn write_packet_record<W: std::io::Write>(
    writer: &mut W,
    packet: &CapturedPacket,
) -> Result<(), PcapError> {
    let length = checked_packet_record_len(packet.payload.len())?;
    writer.write_all(&packet.ts_sec.to_le_bytes())?;
    writer.write_all(&packet.ts_usec.to_le_bytes())?;
    writer.write_all(&length.to_le_bytes())?;
    writer.write_all(&length.to_le_bytes())?;
    writer.write_all(&packet.payload)?;
    writer.flush()?;
    Ok(())
}

fn checked_packet_record_len(len: usize) -> Result<u32, PcapError> {
    u32::try_from(len).map_err(|error| {
        PcapError::Io(crate::error::context::retained_io(
            std::io::ErrorKind::InvalidInput,
            "encode pcap packet length",
            error,
        ))
    })
}

fn decode_packet(buf: &[u8]) -> Result<CapturedPacket, PcapError> {
    if buf.len() < DEFAULT_HEADER_SIZE {
        return Err(PcapError::Protocol(format!(
            "pcap frame too short for header: {}",
            buf.len()
        )));
    }

    let hdr_size = be_u32(buf, 0)? as usize;
    if hdr_size < DEFAULT_HEADER_SIZE {
        return Err(PcapError::Protocol(format!(
            "pcap header too small: {hdr_size}"
        )));
    }
    if buf.len() < hdr_size {
        return Err(PcapError::Protocol(format!(
            "pcap frame shorter than header size: {} < {hdr_size}",
            buf.len()
        )));
    }

    let unit = be_u16(buf, 10)?;
    let frame_pre_length = be_u32(buf, 17)?;
    let raw_interface_name = parse_fixed_string(buf, 25, 16)?;
    let interface_name = if !raw_interface_name.is_empty()
        && !raw_interface_name.ends_with(|c: char| c.is_ascii_digit())
    {
        format!("{raw_interface_name}{unit}")
    } else {
        raw_interface_name
    };
    let pid = le_i32(buf, 41)?;
    let proc_name = parse_fixed_string(buf, 45, 17)?;
    let pid2 = le_i32(buf, 66)?;
    let proc_name2 = parse_fixed_string(buf, 70, 17)?;
    let ts_sec = be_u32(buf, 87)?;
    let ts_usec = be_u32(buf, 91)?;

    let payload = &buf[hdr_size..];
    let payload = if frame_pre_length == 0 {
        let mut packet = Vec::with_capacity(FAKE_ETHERNET_HEADER.len() + payload.len());
        packet.extend_from_slice(&FAKE_ETHERNET_HEADER);
        packet.extend_from_slice(payload);
        packet
    } else {
        payload.to_vec()
    };

    Ok(CapturedPacket {
        ts_sec,
        ts_usec,
        interface_name,
        pid,
        pid2,
        proc_name,
        proc_name2,
        payload,
    })
}

fn be_u16(buf: &[u8], offset: usize) -> Result<u16, PcapError> {
    let bytes = buf
        .get(offset..offset + 2)
        .ok_or_else(|| PcapError::Protocol(format!("missing u16 at offset {offset}")))?;
    // Safety: .get(offset..offset+2) returns exactly 2 bytes, so try_into::<[u8; 2]>() is infallible.
    Ok(u16::from_be_bytes(bytes.try_into().unwrap()))
}

fn be_u32(buf: &[u8], offset: usize) -> Result<u32, PcapError> {
    let bytes = buf
        .get(offset..offset + 4)
        .ok_or_else(|| PcapError::Protocol(format!("missing u32 at offset {offset}")))?;
    // Safety: .get(offset..offset+4) returns exactly 4 bytes, so try_into::<[u8; 4]>() is infallible.
    Ok(u32::from_be_bytes(bytes.try_into().unwrap()))
}

fn le_i32(buf: &[u8], offset: usize) -> Result<i32, PcapError> {
    let bytes = buf
        .get(offset..offset + 4)
        .ok_or_else(|| PcapError::Protocol(format!("missing i32 at offset {offset}")))?;
    // Safety: .get(offset..offset+4) returns exactly 4 bytes, so try_into::<[u8; 4]>() is infallible.
    Ok(i32::from_le_bytes(bytes.try_into().unwrap()))
}

fn parse_fixed_string(buf: &[u8], offset: usize, len: usize) -> Result<String, PcapError> {
    let bytes = buf
        .get(offset..offset + len)
        .ok_or_else(|| PcapError::Protocol(format!("missing string at offset {offset}")))?;
    let trimmed = bytes
        .iter()
        .copied()
        .take_while(|byte| *byte != 0)
        .collect::<Vec<_>>();
    String::from_utf8(trimmed).map_err(|error| {
        PcapError::Io(crate::error::context::retained_io(
            std::io::ErrorKind::InvalidData,
            "decode packet capture metadata",
            error,
        ))
    })
}

#[cfg(test)]
mod tests {
    use crate::test_util::MockStream;

    use super::*;

    #[test]
    fn native_packet_metadata_utf8_fault_keeps_owned_bytes() {
        let mut raw = sample_header(14);
        raw[25] = 0xff;
        let error = decode_packet(&raw).unwrap_err();
        assert_eq!(crate::classify_error(&error), crate::ErrorClass::Protocol);
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
        let mut found = None;
        for _ in 0..32 {
            let Some(error) = source else { break };
            if let Some(error) = error.downcast_ref::<std::string::FromUtf8Error>() {
                found = Some(error);
                break;
            }
            source = error.source();
        }
        assert_eq!(found.unwrap().as_bytes(), b"\xffn0");
    }

    #[tokio::test]
    async fn native_ip_finder_timeout_retains_elapsed() {
        let (stream, _peer) = tokio::io::duplex(64);
        let error = PcapClient::new(stream)
            .find_ip(
                "02:00:00:00:00:01",
                FindIpLimits {
                    timeout: Duration::from_millis(1),
                    ..FindIpLimits::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(crate::classify_error(&error), crate::ErrorClass::Timeout);
        assert!(crate::test_native::has_source::<tokio::time::error::Elapsed>(&error));
    }

    fn sample_header(frame_pre_length: u32) -> Vec<u8> {
        let mut buf = vec![0u8; DEFAULT_HEADER_SIZE];
        buf[0..4].copy_from_slice(&(DEFAULT_HEADER_SIZE as u32).to_be_bytes());
        buf[17..21].copy_from_slice(&frame_pre_length.to_be_bytes());
        buf[25..29].copy_from_slice(b"en0\0");
        buf[41..45].copy_from_slice(&1234i32.to_le_bytes());
        buf[45..52].copy_from_slice(b"Safari\0");
        buf[66..70].copy_from_slice(&4321i32.to_le_bytes());
        buf[70..77].copy_from_slice(b"WebKit\0");
        buf[87..91].copy_from_slice(&123u32.to_be_bytes());
        buf[91..95].copy_from_slice(&456u32.to_be_bytes());
        buf
    }

    #[test]
    fn decode_packet_prepends_fake_ethernet_header_for_ip_payloads() {
        let mut raw = sample_header(0);
        raw.extend_from_slice(&[0x45, 0x00, 0x00, 0x14]);

        let packet = decode_packet(&raw).unwrap();
        assert_eq!(packet.ts_sec, 123);
        assert_eq!(packet.ts_usec, 456);
        assert_eq!(packet.interface_name, "en0");
        assert_eq!(packet.pid, 1234);
        assert_eq!(packet.proc_name, "Safari");
        assert_eq!(&packet.payload[..14], &FAKE_ETHERNET_HEADER);
        assert_eq!(&packet.payload[14..], &[0x45, 0x00, 0x00, 0x14]);
    }

    #[test]
    fn decode_packet_qualifies_unitless_interface_name_and_matches_interface() {
        let mut raw = sample_header(14);
        raw[10..12].copy_from_slice(&2u16.to_be_bytes());
        raw[25..41].fill(0);
        raw[25..31].copy_from_slice(b"pdp_ip");
        raw.extend_from_slice(&[0xaa, 0xbb]);

        let packet = decode_packet(&raw).unwrap();
        assert_eq!(packet.interface_name, "pdp_ip2");
        assert!(packet.matches_interface("pdp_ip2"));
        assert!(packet.matches_interface("pdp_ip"));
        assert!(!packet.matches_interface("pdp_ip0"));
        assert!(!packet.matches_interface("pdp"));
        assert!(!packet.matches_interface("en0"));
        assert!(!packet.matches_interface(""));
    }

    #[test]
    fn checked_packet_record_len_rejects_large_lengths() {
        let err = checked_packet_record_len(u32::MAX as usize + 1).unwrap_err();

        assert_eq!(crate::classify_error(&err), crate::ErrorClass::InvalidInput);
        assert!(crate::test_native::has_source::<std::num::TryFromIntError>(
            &err
        ));
    }

    #[tokio::test]
    async fn next_packet_roundtrips_plist_data_frame() {
        let mut raw = sample_header(14);
        raw.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
        let stream = MockStream::with_packet_data(raw);
        let mut client = PcapClient::new(stream);

        let packet = client.next_packet().await.unwrap();
        assert_eq!(packet.ts_sec, 123);
        assert_eq!(packet.ts_usec, 456);
        assert_eq!(packet.pid2, 4321);
        assert_eq!(packet.proc_name2, "WebKit");
        assert_eq!(packet.payload, vec![0xaa, 0xbb, 0xcc, 0xdd]);
    }

    #[test]
    fn write_global_header_writes_standard_pcap_magic() {
        let mut buf = Vec::new();
        write_global_header(&mut buf).unwrap();
        assert_eq!(&buf[..4], &[0xd4, 0xc3, 0xb2, 0xa1]);
        assert_eq!(buf.len(), 24);
    }

    #[test]
    fn write_helpers_flush_after_header_and_each_packet() {
        struct FlushCountingWriter {
            bytes: Vec<u8>,
            flushes: usize,
        }
        impl std::io::Write for FlushCountingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }
        let mut writer = FlushCountingWriter {
            bytes: Vec::new(),
            flushes: 0,
        };
        write_global_header(&mut writer).unwrap();
        assert_eq!(writer.flushes, 1);
        let packet = CapturedPacket {
            ts_sec: 1,
            ts_usec: 2,
            interface_name: "en0".into(),
            pid: 0,
            pid2: 0,
            proc_name: String::new(),
            proc_name2: String::new(),
            payload: vec![0xaa, 0xbb],
        };
        write_packet_record(&mut writer, &packet).unwrap();
        assert_eq!(writer.flushes, 2);
        assert_eq!(writer.bytes.len(), 24 + 16 + 2);
    }

    #[test]
    fn packet_filter_matches_on_either_pid_field() {
        let packet = CapturedPacket {
            ts_sec: 0,
            ts_usec: 0,
            interface_name: "en0".into(),
            pid: 111,
            pid2: 222,
            proc_name: "Safari".into(),
            proc_name2: "WebKit".into(),
            payload: vec![1, 2, 3],
        };

        assert!(PacketFilter {
            pid: Some(111),
            process_prefix: None
        }
        .matches(&packet));
        assert!(PacketFilter {
            pid: Some(222),
            process_prefix: None
        }
        .matches(&packet));
        assert!(!PacketFilter {
            pid: Some(333),
            process_prefix: None
        }
        .matches(&packet));
    }

    #[test]
    fn packet_filter_matches_on_either_process_name_field() {
        let packet = CapturedPacket {
            ts_sec: 0,
            ts_usec: 0,
            interface_name: "en0".into(),
            pid: 111,
            pid2: 222,
            proc_name: "Safari".into(),
            proc_name2: "WebKit.Networking".into(),
            payload: vec![1, 2, 3],
        };

        assert!(PacketFilter {
            pid: None,
            process_prefix: Some("Saf".into())
        }
        .matches(&packet));
        assert!(PacketFilter {
            pid: None,
            process_prefix: Some("WebKit".into())
        }
        .matches(&packet));
        assert!(!PacketFilter {
            pid: None,
            process_prefix: Some("SpringBoard".into())
        }
        .matches(&packet));
    }

    fn ethernet(mac: [u8; 6], ether_type: u16, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0u8; 14];
        packet[..6].copy_from_slice(&[0, 1, 2, 3, 4, 5]);
        packet[6..12].copy_from_slice(&mac);
        packet[12..14].copy_from_slice(&ether_type.to_be_bytes());
        packet.extend_from_slice(payload);
        packet
    }

    #[test]
    fn find_ips_matches_source_mac_and_extracts_both_families() {
        let mac = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];
        let mut ipv4 = vec![0u8; 20];
        ipv4[0] = 0x45;
        ipv4[12..16].copy_from_slice(&[192, 0, 2, 7]);
        let mut ipv6 = vec![0u8; 40];
        ipv6[0] = 0x60;
        ipv6[8..24].copy_from_slice(&[0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7]);
        let mut info = NetworkInfo {
            mac: format_mac(mac),
            ..NetworkInfo::default()
        };
        find_ips_in_packet(&ethernet(mac, 0x0800, &ipv4), mac, &mut info);
        find_ips_in_packet(&ethernet(mac, 0x86dd, &ipv6), mac, &mut info);
        assert_eq!(info.ipv4, "192.0.2.7");
        assert_eq!(info.ipv6, "2001:db8::7");
        assert!(info.complete());
    }

    #[test]
    fn find_ips_ignores_wrong_mac_and_truncated_headers() {
        let mac = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];
        let mut info = NetworkInfo {
            mac: format_mac(mac),
            ..NetworkInfo::default()
        };
        find_ips_in_packet(&[0; 14], mac, &mut info);
        find_ips_in_packet(
            &ethernet([1, 2, 3, 4, 5, 6], 0x0800, &[0x45]),
            mac,
            &mut info,
        );
        assert_eq!(info.ipv4, "");
        assert_eq!(parse_mac("AA:bb:CC:dd:EE:ff"), Some(mac));
        assert!(parse_mac("not-a-mac").is_none());
    }
}
