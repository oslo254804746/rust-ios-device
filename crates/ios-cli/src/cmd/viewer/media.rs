//! Bounded video media pipeline for Viewer (F05).
//!
//! Production accepts HEVC video access units over Display/RTP as well as PNG screenshots,
//! decoding them through a probed HEVC decoder engine (FFmpeg backend) and bounded frame queues,
//! and publishing shared frames to Web and VNC consumers.
use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
mod transport;

pub const MAX_ENCODED_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PIXEL_BYTES: usize = 16 * 1024 * 1024;
// A full screenshot can exceed the video access-unit budget, even at native
// phone dimensions. Bound its pixels and allow bounded PNG container overhead.
pub const MAX_PNG_BYTES: usize = MAX_PIXEL_BYTES + 64 * 1024;

/// AudioSpecificConfig for AAC-ELD @ 48 kHz stereo, 480 samples/frame (CoreDevice Mirror).
pub const AAC_ELD_ASC_48K_STEREO_480: [u8; 4] = [0xF8, 0xE6, 0x40, 0x00];
pub const AAC_ELD_SAMPLE_RATE: u32 = 48_000;
pub const AAC_ELD_CHANNELS: u16 = 2;
pub const AAC_ELD_SAMPLES_PER_FRAME: u32 = 480;
const DISPLAY_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1500);
const DISPLAY_POLL_MAX_FAILURES: u8 = 3;

/// Active display metadata shared across video capture, rotation/crop, and HID touch binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayTarget {
    pub display_id: u64,
    pub unique_id: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub rotation_degrees: u16,
}

impl Default for DisplayTarget {
    fn default() -> Self {
        Self {
            display_id: 1,
            unique_id: None,
            width: None,
            height: None,
            rotation_degrees: 0,
        }
    }
}

impl DisplayTarget {
    pub fn from_summary(summary: ios_core::deviceinfo::DisplaySummary) -> Self {
        Self {
            display_id: summary.display_id,
            unique_id: summary.unique_id,
            width: summary.width,
            height: summary.height,
            rotation_degrees: summary.rotation_degrees,
        }
    }

    pub fn content_size(&self) -> Option<(u32, u32)> {
        match (self.width, self.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
            _ => None,
        }
    }
}

/// Optional multi-display and paired-audio wiring for [`produce_with_options`].
#[derive(Default)]
pub struct ProduceOptions {
    pub display_id: Option<u64>,
    pub display_target: Option<watch::Sender<DisplayTarget>>,
    pub audio_tx: Option<tokio::sync::broadcast::Sender<Vec<u8>>>,
    pub tun_mode: Option<ios_core::TunMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DisplayChange {
    Unchanged,
    RotationChanged,
    DisplaySwitched,
}

pub(super) fn classify_display_change(
    current: &DisplayTarget,
    next: &DisplayTarget,
    pin_display_id: bool,
) -> DisplayChange {
    if !pin_display_id && next.display_id != current.display_id {
        return DisplayChange::DisplaySwitched;
    }
    if next.rotation_degrees != current.rotation_degrees
        || next.width != current.width
        || next.height != current.height
        || next.unique_id != current.unique_id
    {
        return DisplayChange::RotationChanged;
    }
    DisplayChange::Unchanged
}

/// Compute the cropped frame size inside a padded encoder buffer, matching `vnc_server.py`.
pub(super) fn scaled_content_size(
    frame_width: u32,
    frame_height: u32,
    display_size: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    let (dw, dh) = display_size?;
    if dw == 0 || dh == 0 || frame_width == 0 || frame_height == 0 {
        return None;
    }
    let scale = (f64::from(frame_width) / f64::from(dw)).min(1.0);
    let cw = ((f64::from(dw) * scale).round() as u32)
        .min(frame_width)
        .max(1);
    let ch = ((f64::from(dh) * scale).round() as u32)
        .min(frame_height)
        .max(1);
    Some((cw, ch))
}

/// Inverse of clockwise display rotation (`0`/`90`/`180`/`270`), mapping normalized
/// viewer coordinates `[0.0..=1.0]` back to native panel coordinates `[0.0..=1.0]`.
pub(super) fn viewer_to_native_coords(x: f64, y: f64, rotation_degrees: u16) -> (f64, f64) {
    let u = x.clamp(0.0, 1.0);
    let v = y.clamp(0.0, 1.0);
    let (nx, ny) = match rotation_degrees % 360 {
        90 => (v, 1.0 - u),
        180 => (1.0 - u, 1.0 - v),
        270 => (1.0 - v, u),
        _ => (u, v),
    };
    (nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0))
}

fn crop_and_rotate_pixels(
    src: &[u8],
    src_w: u32,
    crop_w: u32,
    crop_h: u32,
    rotation_degrees: u16,
) -> (Vec<u8>, u32, u32) {
    let rot = rotation_degrees % 360;
    let (out_w, out_h) = match rot {
        90 | 270 => (crop_h, crop_w),
        _ => (crop_w, crop_h),
    };
    let mut dst = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
    for y in 0..crop_h {
        let src_row = (y as usize) * (src_w as usize);
        for x in 0..crop_w {
            let src_off = (src_row + x as usize) * 4;
            let (dx, dy) = match rot {
                90 => (crop_h - 1 - y, x),
                180 => (crop_w - 1 - x, crop_h - 1 - y),
                270 => (y, crop_w - 1 - x),
                _ => (x, y),
            };
            let dst_off = ((dy as usize) * (out_w as usize) + dx as usize) * 4;
            dst[dst_off..dst_off + 4].copy_from_slice(&src[src_off..src_off + 4]);
        }
    }
    (dst, out_w, out_h)
}

/// Crop right/bottom HEVC encoder padding and rotate clockwise to display upright.
/// Takes a zero-reencode fast path when `rotation_degrees == 0` and no cropping is needed.
#[allow(dead_code)]
pub(super) fn crop_and_rotate_rgba_or_png(
    png_bytes: &[u8],
    content_size: Option<(u32, u32)>,
    rotation_degrees: u16,
) -> Result<(Vec<u8>, u32, u32)> {
    ensure!(
        png_bytes.len() <= MAX_PNG_BYTES,
        "encoded frame exceeds budget"
    );
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_limits(png::Limits {
        bytes: MAX_PIXEL_BYTES * 2,
    });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().context("decode PNG header")?;
    let (encoded_w, encoded_h) = (reader.info().width, reader.info().height);
    ensure!(encoded_w > 0 && encoded_h > 0, "invalid PNG dimensions");
    let rot = match rotation_degrees % 360 {
        90 => 90,
        180 => 180,
        270 => 270,
        _ => 0,
    };
    let (crop_w, crop_h) = match content_size {
        Some((cw, ch)) if cw > 0 && ch > 0 && cw <= encoded_w && ch <= encoded_h => (cw, ch),
        _ => (encoded_w, encoded_h),
    };
    if rot == 0 && crop_w == encoded_w && crop_h == encoded_h {
        return Ok((png_bytes.to_vec(), encoded_w, encoded_h));
    }
    let pixels = (encoded_w as usize)
        .checked_mul(encoded_h as usize)
        .context("PNG dimensions overflow")?;
    let rgba_size = pixels.checked_mul(4).context("PNG pixel size overflow")?;
    ensure!(
        rgba_size <= MAX_PIXEL_BYTES && reader.output_buffer_size() <= MAX_PIXEL_BYTES,
        "decoded frame exceeds pixel budget"
    );
    let mut decoded = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut decoded)
        .context("decode PNG pixels")?;
    ensure!(
        info.bit_depth == png::BitDepth::Eight,
        "unsupported PNG bit depth"
    );
    decoded.truncate(info.buffer_size());
    let channels = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        png::ColorType::Indexed => anyhow::bail!("unexpanded indexed PNG"),
    };
    ensure!(
        decoded.len() == pixels * channels,
        "invalid PNG pixel length"
    );
    if channels != 4 {
        decoded.resize(rgba_size, 0);
        for index in (0..pixels).rev() {
            let src = index * channels;
            let (r, g, b, a) = match channels {
                3 => (decoded[src], decoded[src + 1], decoded[src + 2], 255),
                2 => (decoded[src], decoded[src], decoded[src], decoded[src + 1]),
                _ => (decoded[src], decoded[src], decoded[src], 255),
            };
            decoded[index * 4..index * 4 + 4].copy_from_slice(&[r, g, b, a]);
        }
    }
    let (transformed, out_w, out_h) =
        crop_and_rotate_pixels(&decoded, encoded_w, crop_w, crop_h, rot);
    let mut out_png = LimitedOutputPng(Vec::new(), MAX_PNG_BYTES);
    {
        let mut encoder = png::Encoder::new(&mut out_png, out_w, out_h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .context("write transformed PNG header")?
            .write_image_data(&transformed)
            .context("write transformed PNG pixels")?;
    }
    Ok((out_png.0, out_w, out_h))
}

struct LimitedOutputPng(Vec<u8>, usize);
impl std::io::Write for LimitedOutputPng {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.1.saturating_sub(self.0.len()) {
            return Err(std::io::Error::other(
                "transformed frame exceeds PNG budget",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn transform_decoded_frame(frame: &DecodedFrame, target: &DisplayTarget) -> Result<DecodedFrame> {
    let encoded_w = u32::from(frame.width);
    let encoded_h = u32::from(frame.height);
    let rot = match target.rotation_degrees % 360 {
        90 => 90,
        180 => 180,
        270 => 270,
        _ => 0,
    };
    let scaled = scaled_content_size(encoded_w, encoded_h, target.content_size());
    let (crop_w, crop_h) = match scaled {
        Some((cw, ch)) if cw > 0 && ch > 0 && cw <= encoded_w && ch <= encoded_h => (cw, ch),
        _ => (encoded_w, encoded_h),
    };
    if rot == 0 && crop_w == encoded_w && crop_h == encoded_h {
        return Ok(frame.clone());
    }
    let (mut bgra, out_w, out_h) =
        crop_and_rotate_pixels(&frame.bgra, encoded_w, crop_w, crop_h, rot);
    ensure!(
        out_w > 0 && out_h > 0 && out_w <= u32::from(u16::MAX) && out_h <= u32::from(u16::MAX),
        "transformed frame dimensions cannot be represented by RFB"
    );
    for pixel in bgra.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let mut out_png = LimitedOutputPng(Vec::new(), MAX_PNG_BYTES);
    {
        let mut encoder = png::Encoder::new(&mut out_png, out_w, out_h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .context("write rotated PNG header")?
            .write_image_data(&bgra)
            .context("write rotated PNG pixels")?;
    }
    for pixel in bgra.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(DecodedFrame {
        png: Bytes::from(out_png.0),
        bgra: Arc::new(bgra),
        width: out_w as u16,
        height: out_h as u16,
        timestamp_ms: frame.timestamp_ms,
        timestamp_clock: frame.timestamp_clock,
    })
}

fn mp4_box(fourcc: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(&fourcc);
    out.extend_from_slice(payload);
    out
}

fn mp4_full_box(fourcc: [u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.extend_from_slice(&flags.to_be_bytes()[1..4]);
    body.extend_from_slice(payload);
    mp4_box(fourcc, &body)
}

/// Build a fragmented MP4 (`ftyp` + `moov`) initialization segment describing an
/// AAC-ELD 48 kHz stereo stream so FFmpeg's `mp4` demuxer can decode live
/// variable-length AUs over `pipe:0` without seeking.
///
/// Mirrors `aac_eld.py`: sets `frameLengthFlag` (byte 2 bit `0x10`) so libav
/// decodes 480-sample frames rather than 512.
pub(super) fn build_aac_eld_fmp4_init(asc: [u8; 4]) -> Vec<u8> {
    let mut libav_asc = asc;
    libav_asc[2] |= 0x10;

    let mut ftyp_body = Vec::with_capacity(20);
    ftyp_body.extend_from_slice(b"isom");
    ftyp_body.extend_from_slice(&512u32.to_be_bytes());
    ftyp_body.extend_from_slice(b"isomiso5mp41");
    let ftyp = mp4_box(*b"ftyp", &ftyp_body);

    const UNITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

    let mut mvhd_body = Vec::with_capacity(96);
    mvhd_body.extend_from_slice(&[0u8; 8]); // creation/modification time
    mvhd_body.extend_from_slice(&AAC_ELD_SAMPLE_RATE.to_be_bytes());
    mvhd_body.extend_from_slice(&0u32.to_be_bytes()); // duration
    mvhd_body.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd_body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd_body.extend_from_slice(&[0u8; 10]); // reserved
    for v in UNITY_MATRIX {
        mvhd_body.extend_from_slice(&v.to_be_bytes());
    }
    mvhd_body.extend_from_slice(&[0u8; 24]); // pre_defined
    mvhd_body.extend_from_slice(&2u32.to_be_bytes()); // next_track_ID
    let mvhd = mp4_full_box(*b"mvhd", 0, 0, &mvhd_body);

    let mut trex_body = Vec::with_capacity(20);
    trex_body.extend_from_slice(&1u32.to_be_bytes()); // track_ID
    trex_body.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    trex_body.extend_from_slice(&AAC_ELD_SAMPLES_PER_FRAME.to_be_bytes());
    trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
    let mvex = mp4_box(*b"mvex", &mp4_full_box(*b"trex", 0, 0, &trex_body));

    let mut tkhd_body = Vec::with_capacity(80);
    tkhd_body.extend_from_slice(&[0u8; 8]); // creation/modification time
    tkhd_body.extend_from_slice(&1u32.to_be_bytes()); // track_ID
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // reserved
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // duration
    tkhd_body.extend_from_slice(&[0u8; 8]); // reserved
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // layer
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    tkhd_body.extend_from_slice(&0x0100u16.to_be_bytes()); // audio volume 1.0
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for v in UNITY_MATRIX {
        tkhd_body.extend_from_slice(&v.to_be_bytes());
    }
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // width
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // height
    let tkhd = mp4_full_box(*b"tkhd", 0, 3, &tkhd_body);

    let mut mdhd_body = Vec::with_capacity(20);
    mdhd_body.extend_from_slice(&[0u8; 8]);
    mdhd_body.extend_from_slice(&AAC_ELD_SAMPLE_RATE.to_be_bytes());
    mdhd_body.extend_from_slice(&0u32.to_be_bytes());
    mdhd_body.extend_from_slice(&0x55c4u16.to_be_bytes()); // "und"
    mdhd_body.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = mp4_full_box(*b"mdhd", 0, 0, &mdhd_body);

    let mut hdlr_body = Vec::with_capacity(33);
    hdlr_body.extend_from_slice(&0u32.to_be_bytes());
    hdlr_body.extend_from_slice(b"soun");
    hdlr_body.extend_from_slice(&[0u8; 12]);
    hdlr_body.extend_from_slice(b"SoundHandler\0");
    let hdlr = mp4_full_box(*b"hdlr", 0, 0, &hdlr_body);

    let smhd = mp4_full_box(*b"smhd", 0, 0, &[0u8; 4]);
    let url = mp4_full_box(*b"url ", 0, 1, &[]);
    let mut dref_body = Vec::with_capacity(4 + url.len());
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url);
    let dinf = mp4_box(*b"dinf", &mp4_full_box(*b"dref", 0, 0, &dref_body));

    let mut dsi = Vec::with_capacity(2 + libav_asc.len());
    dsi.push(0x05);
    dsi.push(libav_asc.len() as u8);
    dsi.extend_from_slice(&libav_asc);

    let mut dec_cfg = Vec::with_capacity(15 + dsi.len());
    dec_cfg.push(0x04);
    dec_cfg.push((13 + dsi.len()) as u8);
    dec_cfg.push(0x40); // objectTypeIndication: MPEG-4 Audio
    dec_cfg.push((0x05 << 2) | 0x01); // streamType: AudioStream, reserved=1
    dec_cfg.extend_from_slice(&[0u8; 3]); // bufferSizeDB
    dec_cfg.extend_from_slice(&128_000u32.to_be_bytes()); // maxBitrate
    dec_cfg.extend_from_slice(&128_000u32.to_be_bytes()); // avgBitrate
    dec_cfg.extend_from_slice(&dsi);

    let sl_cfg = [0x06u8, 0x01, 0x02];
    let mut es_desc = Vec::with_capacity(5 + dec_cfg.len() + sl_cfg.len());
    es_desc.push(0x03);
    es_desc.push((3 + dec_cfg.len() + sl_cfg.len()) as u8);
    es_desc.extend_from_slice(&1u16.to_be_bytes()); // ES_ID
    es_desc.push(0); // flags
    es_desc.extend_from_slice(&dec_cfg);
    es_desc.extend_from_slice(&sl_cfg);
    let esds = mp4_full_box(*b"esds", 0, 0, &es_desc);

    let mut mp4a_body = Vec::with_capacity(28 + esds.len());
    mp4a_body.extend_from_slice(&[0u8; 6]); // reserved
    mp4a_body.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    mp4a_body.extend_from_slice(&[0u8; 8]); // reserved
    mp4a_body.extend_from_slice(&AAC_ELD_CHANNELS.to_be_bytes());
    mp4a_body.extend_from_slice(&16u16.to_be_bytes()); // sampleSize
    mp4a_body.extend_from_slice(&[0u8; 4]); // pre_defined + reserved
    mp4a_body.extend_from_slice(&(AAC_ELD_SAMPLE_RATE << 16).to_be_bytes());
    mp4a_body.extend_from_slice(&esds);
    let mp4a = mp4_box(*b"mp4a", &mp4a_body);

    let mut stsd_body = Vec::with_capacity(4 + mp4a.len());
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&mp4a);
    let stsd = mp4_full_box(*b"stsd", 0, 0, &stsd_body);

    let stts = mp4_full_box(*b"stts", 0, 0, &0u32.to_be_bytes());
    let stsc = mp4_full_box(*b"stsc", 0, 0, &0u32.to_be_bytes());
    let stsz = mp4_full_box(*b"stsz", 0, 0, &[0u8; 8]);
    let stco = mp4_full_box(*b"stco", 0, 0, &0u32.to_be_bytes());

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&stts);
    stbl_body.extend_from_slice(&stsc);
    stbl_body.extend_from_slice(&stsz);
    stbl_body.extend_from_slice(&stco);
    let stbl = mp4_box(*b"stbl", &stbl_body);

    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&smhd);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = mp4_box(*b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = mp4_box(*b"mdia", &mdia_body);

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&mdia);
    let trak = mp4_box(*b"trak", &trak_body);

    let mut moov_body = Vec::new();
    moov_body.extend_from_slice(&mvhd);
    moov_body.extend_from_slice(&trak);
    moov_body.extend_from_slice(&mvex);
    let moov = mp4_box(*b"moov", &moov_body);

    let mut out = Vec::with_capacity(ftyp.len() + moov.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out
}

/// Build a single-AU fragmented MP4 (`moof` + `mdat`) chunk for live AAC-ELD piping.
pub(super) fn build_aac_eld_fmp4_fragment(seq: u32, dts: u64, au: &[u8]) -> Vec<u8> {
    let mfhd = mp4_full_box(*b"mfhd", 0, 0, &seq.to_be_bytes());
    let mut tfhd_body = Vec::with_capacity(12);
    tfhd_body.extend_from_slice(&1u32.to_be_bytes()); // track_ID
    tfhd_body.extend_from_slice(&AAC_ELD_SAMPLES_PER_FRAME.to_be_bytes());
    tfhd_body.extend_from_slice(&(au.len() as u32).to_be_bytes());
    // default-base-is-moof (0x020000) | default-sample-duration (0x000008) | default-sample-size (0x000010)
    let tfhd = mp4_full_box(*b"tfhd", 0, 0x020018, &tfhd_body);
    let tfdt = mp4_full_box(*b"tfdt", 1, 0, &dts.to_be_bytes());

    let mut trun_body = [0u8; 8];
    trun_body[..4].copy_from_slice(&1u32.to_be_bytes()); // sample_count
    let trun = mp4_full_box(*b"trun", 0, 0x000001, &trun_body);

    let mut traf_body = Vec::with_capacity(tfhd.len() + tfdt.len() + trun.len());
    traf_body.extend_from_slice(&tfhd);
    traf_body.extend_from_slice(&tfdt);
    traf_body.extend_from_slice(&trun);
    let traf = mp4_box(*b"traf", &traf_body);

    let mut moof_body = Vec::with_capacity(mfhd.len() + traf.len());
    moof_body.extend_from_slice(&mfhd);
    moof_body.extend_from_slice(&traf);
    let mut moof = mp4_box(*b"moof", &moof_body);
    let data_offset = (moof.len() + 8) as i32;
    let trun_offset_pos = moof.len() - 4;
    moof[trun_offset_pos..trun_offset_pos + 4].copy_from_slice(&data_offset.to_be_bytes());

    let mdat = mp4_box(*b"mdat", au);
    let mut out = Vec::with_capacity(moof.len() + mdat.len());
    out.extend_from_slice(&moof);
    out.extend_from_slice(&mdat);
    out
}

fn probe_ffmpeg_binary(program: &std::ffi::OsStr) -> Option<String> {
    let output = std::process::Command::new(program)
        .arg("-version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .to_string(),
    )
}

#[cfg(windows)]
fn windows_ffmpeg_candidates() -> Vec<std::path::PathBuf> {
    let mut candidates = Vec::new();
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let base = std::path::PathBuf::from(local_app_data)
            .join("Microsoft")
            .join("WinGet");
        candidates.push(base.join("Links").join("ffmpeg.exe"));
        let packages = base.join("Packages");
        if let Ok(entries) = std::fs::read_dir(&packages) {
            let mut pkg_dirs: Vec<_> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.is_dir()
                        && path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.to_ascii_lowercase().contains("ffmpeg"))
                })
                .collect();
            pkg_dirs.sort();
            for pkg in pkg_dirs {
                candidates.push(pkg.join("ffmpeg.exe"));
                candidates.push(pkg.join("bin").join("ffmpeg.exe"));
                if let Ok(children) = std::fs::read_dir(&pkg) {
                    let mut child_dirs: Vec<_> = children
                        .flatten()
                        .map(|entry| entry.path())
                        .filter(|path| path.is_dir())
                        .collect();
                    child_dirs.sort();
                    for child in child_dirs {
                        candidates.push(child.join("ffmpeg.exe"));
                        candidates.push(child.join("bin").join("ffmpeg.exe"));
                    }
                }
            }
        }
    }
    candidates.push(std::path::PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe"));
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        candidates.push(
            std::path::PathBuf::from(program_files)
                .join("ffmpeg")
                .join("bin")
                .join("ffmpeg.exe"),
        );
    }
    candidates
}

pub(super) fn resolve_ffmpeg_program() -> &'static std::ffi::OsStr {
    static FFMPEG_PROGRAM: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();
    FFMPEG_PROGRAM
        .get_or_init(|| {
            let default = std::ffi::OsString::from("ffmpeg");
            if probe_ffmpeg_binary(&default).is_some() {
                return default;
            }
            #[cfg(windows)]
            for candidate in windows_ffmpeg_candidates() {
                if candidate.is_file() && probe_ffmpeg_binary(candidate.as_os_str()).is_some() {
                    return candidate.into_os_string();
                }
            }
            default
        })
        .as_os_str()
}

fn spawn_audio_decoder() -> Result<tokio::process::Child> {
    use std::process::Stdio;
    tokio::process::Command::new(resolve_ffmpeg_program())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-probesize",
            "4096",
            "-analyzeduration",
            "0",
            "-f",
            "mp4",
            "-i",
            "pipe:0",
            "-vn",
            "-acodec",
            "pcm_s16le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-f",
            "s16le",
            "-flush_packets",
            "1",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn FFmpeg AAC-ELD audio decoder")
}

async fn run_audio_session(
    mut session: ios_core::display::MediaStreamSession,
    audio_tx: tokio::sync::broadcast::Sender<Vec<u8>>,
    mut stop: watch::Receiver<bool>,
) -> ios_core::display::MediaStreamSession {
    let mut child = match spawn_audio_decoder() {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(
                error_class = %ios_core::classify_error(error.as_ref()),
                "viewer --audio: ffmpeg AAC-ELD decoder unavailable; keeping video alive without audio"
            );
            session.spawn_drain();
            let _ = stop.changed().await;
            return session;
        }
    };
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        tracing::warn!("viewer --audio: ffmpeg pipes missing; keeping video alive without audio");
        let _ = stop_stream_decoder(&mut child).await;
        session.spawn_drain();
        let _ = stop.changed().await;
        return session;
    };
    if let Err(error) = stdin
        .write_all(&build_aac_eld_fmp4_init(AAC_ELD_ASC_48K_STEREO_480))
        .await
    {
        tracing::warn!(
            error_class = %ios_core::classify_error(&error),
            "viewer --audio: failed to write fMP4 init header; continuing video without audio"
        );
        drop((stdin, stdout));
        let _ = stop_stream_decoder(&mut child).await;
        session.spawn_drain();
        let _ = stop.changed().await;
        return session;
    }
    let _ = stdin.flush().await;
    let input = async {
        let mut seq = 1u32;
        let mut dts = 0u64;
        loop {
            match session
                .recv_access_unit_with_keepalive(std::time::Duration::from_secs(10))
                .await
            {
                Ok(Some(au)) => {
                    if au.data.is_empty() || au.data.len() > MAX_ENCODED_BYTES {
                        continue;
                    }
                    let fragment = build_aac_eld_fmp4_fragment(seq, dts, &au.data);
                    if let Err(error) = stdin.write_all(&fragment).await {
                        tracing::warn!(
                            error_class = %ios_core::classify_error(&error),
                            "viewer --audio: audio decoder input closed; continuing video without audio"
                        );
                        break;
                    }
                    if stdin.flush().await.is_err() {
                        break;
                    }
                    seq = seq.wrapping_add(1).max(1);
                    dts = dts.saturating_add(u64::from(AAC_ELD_SAMPLES_PER_FRAME));
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        error_class = %ios_core::classify_error(&error),
                        "viewer --audio: audio RTP stream ended; continuing video without audio"
                    );
                    break;
                }
            }
        }
    };
    let output = async {
        let mut buf = vec![0u8; (AAC_ELD_SAMPLES_PER_FRAME as usize) * 4 * 4];
        let mut carry = Vec::with_capacity(3);
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let mut chunk = Vec::with_capacity(carry.len() + n);
                    chunk.extend_from_slice(&carry);
                    chunk.extend_from_slice(&buf[..n]);
                    carry.clear();
                    let rem = chunk.len() % 4;
                    if rem != 0 {
                        carry.extend_from_slice(&chunk[chunk.len() - rem..]);
                        chunk.truncate(chunk.len() - rem);
                    }
                    if !chunk.is_empty() {
                        let _ = audio_tx.send(chunk);
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        error_class = %ios_core::classify_error(&error),
                        "viewer --audio: audio decoder output failed; continuing video without audio"
                    );
                    break;
                }
            }
        }
    };
    tokio::select! {
        biased;
        _ = stop.changed() => {}
        _ = input => {}
        _ = output => {}
    }
    drop((stdin, stdout));
    if let Err(error) = stop_stream_decoder(&mut child).await {
        tracing::debug!(
            error_class = %ios_core::classify_error(error.as_ref()),
            "viewer --audio: audio decoder shutdown warning"
        );
    }
    session
}

fn has_service(device: &crate::cmd::tunnel::NativeConnection, name: &str) -> bool {
    if let Some(rsd) = device.rsd() {
        return rsd.services.contains_key(name);
    }
    if let Some(catalogue) = device.current_rsd_catalogue() {
        return catalogue.service_port(name).is_some();
    }
    true
}

pub(super) async fn fetch_display_target(
    device: &crate::cmd::tunnel::NativeConnection,
    udid: &str,
    requested_display_id: Option<u64>,
) -> Option<DisplayTarget> {
    if !has_service(device, ios_core::deviceinfo::SERVICE_NAME) {
        return None;
    }
    let xpc = match tokio::time::timeout(
        std::time::Duration::from_secs(3),
        device.connect_xpc_service(ios_core::deviceinfo::SERVICE_NAME),
    )
    .await
    {
        Ok(Ok(xpc)) => xpc,
        Ok(Err(error)) => {
            tracing::debug!(
                error_class = %ios_core::classify_error(&error),
                "viewer deviceinfo unavailable; using fallback display target"
            );
            return None;
        }
        Err(_) => {
            tracing::debug!("viewer deviceinfo connect timed out; using fallback display target");
            return None;
        }
    };
    let mut client = ios_core::deviceinfo::DeviceInfoClient::new(xpc, udid);
    let info =
        match tokio::time::timeout(std::time::Duration::from_secs(3), client.get_display_info())
            .await
        {
            Ok(Ok(info)) => info,
            Ok(Err(error)) => {
                tracing::debug!(
                    error_class = %ios_core::classify_error(&error),
                    "viewer get_display_info failed; using fallback display target"
                );
                return None;
            }
            Err(_) => {
                tracing::debug!("viewer get_display_info timed out; using fallback display target");
                return None;
            }
        };
    let summary = ios_core::deviceinfo::select_display(&info, requested_display_id);
    Some(DisplayTarget::from_summary(summary))
}

/// HEVC NAL Unit types according to ITU-T H.265 / ISO/IEC 23008-2.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HevcNalType {
    CodedSliceTrail,
    CodedSliceTsa,
    CodedSliceStsa,
    CodedSliceRadl,
    CodedSliceRasl,
    IdrKeyframe,
    CraKeyframe,
    Vps,
    Sps,
    Pps,
    AccessUnitDelimiter,
    Sei,
    Other(u8),
}

#[allow(dead_code)]
impl HevcNalType {
    pub fn from_header(byte0: u8) -> Self {
        let nal_type = (byte0 >> 1) & 0x3F;
        match nal_type {
            0 | 1 => Self::CodedSliceTrail,
            2 | 3 => Self::CodedSliceTsa,
            4 | 5 => Self::CodedSliceStsa,
            6 | 7 => Self::CodedSliceRadl,
            8 | 9 => Self::CodedSliceRasl,
            19 | 20 => Self::IdrKeyframe,
            21 => Self::CraKeyframe,
            32 => Self::Vps,
            33 => Self::Sps,
            34 => Self::Pps,
            35 => Self::AccessUnitDelimiter,
            39 | 40 => Self::Sei,
            other => Self::Other(other),
        }
    }

    pub fn is_keyframe(&self) -> bool {
        matches!(self, Self::IdrKeyframe | Self::CraKeyframe)
    }

    pub fn is_parameter_set(&self) -> bool {
        matches!(self, Self::Vps | Self::Sps | Self::Pps)
    }
}

/// Parse an Annex-B byte stream into identified HEVC NAL units.
#[allow(dead_code)]
pub fn parse_hevc_annex_b_nals(data: &[u8]) -> Vec<(HevcNalType, &[u8])> {
    let mut nals = Vec::new();
    let mut i = 0;
    let mut start_indices = Vec::new();

    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                start_indices.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                start_indices.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    for (idx, &(_code_start, nal_start)) in start_indices.iter().enumerate() {
        let nal_end = if idx + 1 < start_indices.len() {
            start_indices[idx + 1].0
        } else {
            data.len()
        };
        if nal_start < nal_end {
            let nal_data = &data[nal_start..nal_end];
            let nal_type = HevcNalType::from_header(nal_data[0]);
            nals.push((nal_type, nal_data));
        }
    }

    nals
}

/// Bounded queue for video frames enforcing bounded memory and backpressure for slow consumers.
#[allow(dead_code)]
pub struct BoundedFrameQueue<T> {
    queue: VecDeque<T>,
    capacity: usize,
    dropped_frames: u64,
}

#[allow(dead_code)]
impl<T> BoundedFrameQueue<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            queue: VecDeque::with_capacity(capacity),
            capacity: capacity.max(1),
            dropped_frames: 0,
        }
    }

    pub fn push(&mut self, item: T) {
        if self.queue.len() >= self.capacity {
            self.queue.pop_front();
            self.dropped_frames += 1;
        }
        self.queue.push_back(item);
    }

    pub fn pop(&mut self) -> Option<T> {
        self.queue.pop_front()
    }

    pub fn dropped_count(&self) -> u64 {
        self.dropped_frames
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct DecoderProbe {
    pub available: bool,
    pub backend: &'static str,
    pub version: String,
}

impl DecoderProbe {
    pub fn probe() -> Self {
        let program = resolve_ffmpeg_program();
        match probe_ffmpeg_binary(program) {
            Some(first_line) => Self {
                available: true,
                backend: "ffmpeg",
                version: first_line,
            },
            None => Self {
                available: false,
                backend: "none",
                version: "unavailable".into(),
            },
        }
    }
}

#[allow(dead_code)]
pub struct HevcDecoder {
    cached_vps: Option<Vec<u8>>,
    cached_sps: Option<Vec<u8>>,
    cached_pps: Option<Vec<u8>>,
    pub last_width: u16,
    pub last_height: u16,
    pub probe: DecoderProbe,
}

#[allow(dead_code)]
impl HevcDecoder {
    pub fn new() -> Result<Self> {
        let probe = DecoderProbe::probe();
        ensure!(
            probe.available,
            "HEVC video decoder requires ffmpeg in PATH (probe failed)"
        );
        Ok(Self {
            cached_vps: None,
            cached_sps: None,
            cached_pps: None,
            last_width: 0,
            last_height: 0,
            probe,
        })
    }

    /// Cache parameter sets (VPS, SPS, PPS) so standalone slices or keyframes
    /// that omit in-band parameter sets can still be reconstructed and decoded.
    pub fn update_parameter_sets(&mut self, data: &[u8]) {
        let nals = parse_hevc_annex_b_nals(data);
        for (nal_type, nal_bytes) in nals {
            let mut full_nal = Vec::with_capacity(4 + nal_bytes.len());
            full_nal.extend_from_slice(&[0, 0, 0, 1]);
            full_nal.extend_from_slice(nal_bytes);
            match nal_type {
                HevcNalType::Vps => self.cached_vps = Some(full_nal),
                HevcNalType::Sps => self.cached_sps = Some(full_nal),
                HevcNalType::Pps => self.cached_pps = Some(full_nal),
                _ => {}
            }
        }
    }

    /// Decode an Annex-B HEVC Access Unit into a DecodedFrame.
    pub fn decode_access_unit(&mut self, data: &[u8], timestamp_ms: u64) -> Result<DecodedFrame> {
        ensure!(
            data.len() <= MAX_ENCODED_BYTES,
            "encoded HEVC access unit exceeds budget"
        );
        self.update_parameter_sets(data);

        // Build self-contained Annex-B stream with parameter sets if missing
        let has_sps = parse_hevc_annex_b_nals(data)
            .iter()
            .any(|(t, _)| *t == HevcNalType::Sps);

        let mut payload = Vec::new();
        if !has_sps {
            if let Some(vps) = &self.cached_vps {
                payload.extend_from_slice(vps);
            }
            if let Some(sps) = &self.cached_sps {
                payload.extend_from_slice(sps);
            }
            if let Some(pps) = &self.cached_pps {
                payload.extend_from_slice(pps);
            }
        }
        payload.extend_from_slice(data);

        let mut child = std::process::Command::new(resolve_ffmpeg_program())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "hevc",
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-f",
                "image2pipe",
                "-vcodec",
                "png",
                "pipe:1",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .context("spawn ffmpeg HEVC decoder")?;

        if let Some(mut stdin) = child.stdin.take() {
            std::io::Write::write_all(&mut stdin, &payload)
                .context("write HEVC payload to decoder stdin")?;
        }

        let output = child
            .wait_with_output()
            .context("await ffmpeg HEVC decoder output")?;

        ensure!(
            output.status.success(),
            "ffmpeg decoder failed with status: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );

        let png_bytes = Bytes::from(output.stdout);
        ensure!(
            png_bytes.len() >= 8 && &png_bytes[..8] == b"\x89PNG\r\n\x1a\n",
            "ffmpeg output is not a valid PNG image"
        );

        let frame = decode_png(png_bytes, timestamp_ms)?;
        self.last_width = frame.width;
        self.last_height = frame.height;
        Ok(frame)
    }
}

#[allow(dead_code)]
pub struct HevcPipeline {
    pub decoder: HevcDecoder,
    pub queue: BoundedFrameQueue<DecodedFrame>,
}

#[allow(dead_code)]
impl HevcPipeline {
    pub fn new(capacity: usize) -> Result<Self> {
        Ok(Self {
            decoder: HevcDecoder::new()?,
            queue: BoundedFrameQueue::new(capacity),
        })
    }

    pub fn push_access_unit(&mut self, data: &[u8], timestamp_ms: u64) -> Result<DecodedFrame> {
        let frame = self.decoder.decode_access_unit(data, timestamp_ms)?;
        self.queue.push(frame.clone());
        Ok(frame)
    }

    pub fn pop_frame(&mut self) -> Option<DecodedFrame> {
        self.queue.pop()
    }

    pub fn dropped_count(&self) -> u64 {
        self.queue.dropped_count()
    }
}

#[derive(Clone)]
pub struct DecodedFrame {
    pub png: Bytes,
    pub bgra: Arc<Vec<u8>>,
    pub width: u16,
    pub height: u16,
    pub timestamp_ms: u64,
    pub timestamp_clock: &'static str,
}

pub fn decode_png(data: Bytes, timestamp_ms: u64) -> Result<DecodedFrame> {
    ensure!(data.len() <= MAX_PNG_BYTES, "encoded frame exceeds budget");
    let mut decoder = png::Decoder::new(Cursor::new(data.clone()));
    decoder.set_limits(png::Limits {
        bytes: MAX_PIXEL_BYTES * 2,
    });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .context("decode screenshot PNG header")?;
    let (width, height) = (reader.info().width, reader.info().height);
    ensure!(
        width > 0 && height > 0 && width <= u16::MAX as u32 && height <= u16::MAX as u32,
        "PNG dimensions cannot be represented by RFB"
    );
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .context("PNG dimensions overflow")?;
    let output_size = pixels.checked_mul(4).context("PNG pixel size overflow")?;
    ensure!(
        output_size <= MAX_PIXEL_BYTES && reader.output_buffer_size() <= MAX_PIXEL_BYTES,
        "decoded frame exceeds pixel budget"
    );
    let mut decoded = vec![0; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut decoded)
        .context("decode screenshot PNG pixels")?;
    ensure!(
        info.bit_depth == png::BitDepth::Eight,
        "unsupported PNG bit depth"
    );
    decoded.truncate(info.buffer_size());
    let channels = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        png::ColorType::Indexed => anyhow::bail!("unexpanded indexed PNG"),
    };
    ensure!(
        decoded.len() == pixels * channels,
        "invalid PNG pixel length"
    );
    // Expand in place, backwards, so old and new full pixel buffers are never retained.
    decoded.resize(output_size, 0);
    for index in (0..pixels).rev() {
        let source = index * channels;
        let (r, g, b, a) = match channels {
            4 => (
                decoded[source],
                decoded[source + 1],
                decoded[source + 2],
                decoded[source + 3],
            ),
            3 => (
                decoded[source],
                decoded[source + 1],
                decoded[source + 2],
                255,
            ),
            2 => (
                decoded[source],
                decoded[source],
                decoded[source],
                decoded[source + 1],
            ),
            _ => (decoded[source], decoded[source], decoded[source], 255),
        };
        decoded[index * 4..index * 4 + 4].copy_from_slice(&[b, g, r, a]);
    }
    Ok(DecodedFrame {
        png: data,
        bgra: Arc::new(decoded),
        width: width as u16,
        height: height as u16,
        timestamp_ms,
        timestamp_clock: "host-unix-ms",
    })
}

#[cfg(test)]
pub async fn capture_frame(
    udid: &str,
    native: &crate::cmd::tunnel::NativeScope,
    mut coredevice_supported: bool,
) -> Result<DecodedFrame> {
    capture_frame_for_display(
        udid,
        native,
        &mut coredevice_supported,
        None,
        None,
        &mut None,
        &mut None,
    )
    .await
}

async fn capture_frame_for_display(
    udid: &str,
    native: &crate::cmd::tunnel::NativeScope,
    coredevice_supported: &mut bool,
    requested_display_id: Option<u64>,
    display_target_tx: Option<&watch::Sender<DisplayTarget>>,
    cached_target: &mut Option<DisplayTarget>,
    last_display_poll: &mut Option<std::time::Instant>,
) -> Result<DecodedFrame> {
    let data = if !*coredevice_supported {
        // Match the screenshot command's product-version gate. Older iOS
        // releases use Instruments/legacy screenshot services and may fail
        // during tunnel setup with a Lockdown error that is not a fallback
        // class. Avoid starting the unsupported CoreDevice path at all.
        Box::pin(crate::cmd::screenshot::capture_fallback_scoped(
            udid, native,
        ))
        .await?
        .data
    } else {
        let should_refresh = match last_display_poll.as_ref() {
            Some(at) => at.elapsed() >= DISPLAY_POLL_INTERVAL,
            None => true,
        };
        let result = Box::pin(async {
            let device = Box::pin(native.connect(udid, ios_core::TunMode::Userspace)).await?;
            if device.rsd().is_some_and(|rsd| {
                !rsd.services
                    .contains_key(ios_core::screencapture::SERVICE_NAME)
            }) {
                return Err(anyhow::Error::new(ios_core::CoreError::Xpc(
                    ios_core::XpcError::ServiceNotFound(
                        ios_core::screencapture::SERVICE_NAME.into(),
                    ),
                )));
            }
            let refreshed = if should_refresh {
                fetch_display_target(&device, udid, requested_display_id).await
            } else {
                None
            };
            let unique_id = refreshed
                .as_ref()
                .and_then(|t| t.unique_id.as_deref())
                .or_else(|| cached_target.as_ref().and_then(|t| t.unique_id.as_deref()));
            let (xpc, meta) = Box::pin(
                device.connect_xpc_service_with_metadata(ios_core::screencapture::SERVICE_NAME),
            )
            .await?;
            let mut client = ios_core::screencapture::ScreenCaptureServiceClient::new_with_features(
                xpc,
                meta.features,
            );
            let image = Box::pin(client.capture_screenshot(unique_id, "png")).await?;
            Ok((image.data, refreshed))
        })
        .await;
        if should_refresh {
            *last_display_poll = Some(std::time::Instant::now());
        }
        match result {
            Ok((data, refreshed)) => {
                if let Some(target) = refreshed {
                    if let Some(tx) = display_target_tx {
                        tx.send_replace(target.clone());
                    }
                    *cached_target = Some(target);
                }
                super::finish(
                    Ok(data),
                    native.collect(super::device::CLEANUP_TIMEOUT).await,
                )?
            }
            Err(error) => {
                // Preserve cleanup failures before considering another service.
                let error = super::finish::<()>(
                    Err(error),
                    native.collect(super::device::CLEANUP_TIMEOUT).await,
                )
                .unwrap_err();
                if error
                    .chain()
                    .any(|cause| cause.is::<super::ViewerCleanupFailure>())
                    || !crate::cmd::screenshot::coredevice_fallback_allowed(&error)
                {
                    return Err(error);
                }
                tracing::debug!(
                    "viewer CoreDevice screenshot unavailable; latching DTX/legacy capture"
                );
                *coredevice_supported = false;
                Box::pin(crate::cmd::screenshot::capture_fallback_scoped(
                    udid, native,
                ))
                .await?
                .data
            }
        }
    };
    let timestamp_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64;
    decode_png(data, timestamp_ms)
}

#[cfg(test)]
fn spawn_stream_decoder() -> Result<tokio::process::Child> {
    use std::process::Stdio;
    tokio::process::Command::new(resolve_ffmpeg_program())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-f",
            "hevc",
            "-i",
            "pipe:0",
            "-threads",
            "1",
            "-fps_mode",
            "passthrough",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-flush_packets",
            "1",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("start persistent FFmpeg HEVC decoder")
}

#[cfg(test)]
async fn read_stream_png(stdout: &mut (impl tokio::io::AsyncRead + Unpin)) -> Result<Bytes> {
    let mut png = vec![0; 8];
    stdout
        .read_exact(&mut png)
        .await
        .context("read FFmpeg PNG signature")?;
    ensure!(png == b"\x89PNG\r\n\x1a\n", "invalid FFmpeg PNG signature");
    loop {
        let mut header = [0; 8];
        stdout.read_exact(&mut header).await?;
        let size = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        ensure!(
            size <= MAX_PNG_BYTES.saturating_sub(png.len() + 12),
            "FFmpeg PNG exceeds frame budget"
        );
        png.extend_from_slice(&header);
        let offset = png.len();
        png.resize(offset + size + 4, 0); // chunk payload and CRC
        stdout.read_exact(&mut png[offset..]).await?;
        if &header[4..] == b"IEND" {
            return Ok(Bytes::from(png));
        }
    }
}

async fn stop_stream_decoder(child: &mut tokio::process::Child) -> Result<()> {
    if child.try_wait()?.is_none() {
        child.start_kill()?;
    }
    tokio::time::timeout(std::time::Duration::from_secs(3), child.wait())
        .await
        .context("FFmpeg shutdown deadline")??;
    Ok(())
}

fn publish_frame(frames: &watch::Sender<Option<DecodedFrame>>, frame: DecodedFrame) {
    frames.send_replace(Some(frame));
}

#[cfg(test)]
fn publish_decoded_png(
    frames: &watch::Sender<Option<DecodedFrame>>,
    png: Bytes,
    timestamp_ms: u64,
    timestamp_clock: &'static str,
) -> Result<()> {
    let mut frame = decode_png(png, timestamp_ms)?;
    frame.timestamp_clock = timestamp_clock;
    publish_frame(frames, frame);
    Ok(())
}

enum HevcLoopExit {
    Done,
    SwitchDisplay(DisplayTarget),
}

async fn produce_hevc(
    udid: &str,
    frames: watch::Sender<Option<DecodedFrame>>,
    mut stop: watch::Receiver<bool>,
    native: &crate::cmd::tunnel::NativeScope,
    opts: &ProduceOptions,
    active_tun_mode: &mut Option<ios_core::TunMode>,
    override_target: Option<DisplayTarget>,
) -> Result<HevcLoopExit> {
    let (device, resolved_mode) = tokio::select! {
        biased;
        _ = stop.changed() => return Ok(HevcLoopExit::Done),
        result = super::connect_display_tunnel(
            native,
            udid,
            *active_tun_mode,
            std::time::Duration::from_secs(10),
        ) => result?,
    };
    *active_tun_mode = Some(resolved_mode);
    let userspace_tunnel = device
        .tunnel_handle()
        .filter(|tunnel| tunnel.userspace_port.is_some())
        .cloned();
    let display_service_present = has_service(&device, ios_core::deviceinfo::SERVICE_NAME);
    let initial_target = match override_target {
        Some(target) => target,
        None => fetch_display_target(&device, udid, opts.display_id)
            .await
            .unwrap_or_else(|| DisplayTarget {
                display_id: opts.display_id.unwrap_or(1),
                ..Default::default()
            }),
    };
    if let Some(tx) = &opts.display_target {
        tx.send_replace(initial_target.clone());
    }
    let shared_session_id = uuid::Uuid::new_v4();
    let mut starting_audio = None;
    let mut audio_session = None;
    if opts.audio_tx.is_some() {
        let audio_startup = async {
            let sender_ip = device
                .server_address()
                .context("missing Display sender address")?
                .to_owned();
            let receiver_ip = device
                .client_address()
                .context("missing Display receiver address")?
                .to_owned();
            let (xpc, metadata) = device
                .connect_xpc_service_with_metadata(ios_core::display::SERVICE_NAME)
                .await?;
            starting_audio = Some(
                ios_core::display::DisplayServiceClient::from_resolved_metadata(xpc, &metadata)?,
            );
            let session = ios_core::display::MediaStreamSession::start_audio_retained(
                &mut starting_audio,
                ios_core::display::MediaStreamOptions {
                    sender_ip,
                    receiver_ip,
                    client_session_id: Some(shared_session_id),
                    userspace_tunnel: userspace_tunnel.clone(),
                    ..Default::default()
                },
            )
            .await?;
            Ok::<_, anyhow::Error>(Some(session))
        };
        let audio_started = tokio::select! {
            biased;
            _ = stop.changed() => Ok(None),
            result = tokio::time::timeout(std::time::Duration::from_secs(10), audio_startup) => {
                result.context("Display audio startup deadline").and_then(|value| value)
            }
        };
        match audio_started {
            Ok(Some(sess)) => audio_session = Some(sess),
            Ok(None) => {
                if let Some(mut display) = starting_audio.take() {
                    if display.request_may_have_executed() {
                        let _ = tokio::time::timeout(
                            super::device::CLEANUP_TIMEOUT,
                            display.stop_media_streams(true, &[]),
                        )
                        .await;
                    }
                }
                drop(userspace_tunnel);
                drop(device);
                return super::finish(
                    Ok(HevcLoopExit::Done),
                    native.collect(super::device::CLEANUP_TIMEOUT).await,
                );
            }
            Err(error) => {
                tracing::warn!(
                    error_class = %ios_core::classify_error(error.as_ref()),
                    "viewer --audio: failed to start paired audio stream; continuing video without audio"
                );
                if let Some(mut display) = starting_audio.take() {
                    if display.request_may_have_executed() {
                        let _ = tokio::time::timeout(
                            super::device::CLEANUP_TIMEOUT,
                            display.stop_media_streams(true, &[]),
                        )
                        .await;
                    }
                }
            }
        }
    }
    let mut starting_display = None;
    let startup = async {
        let sender_ip = device
            .server_address()
            .context("missing Display sender address")?
            .to_owned();
        let receiver_ip = device
            .client_address()
            .context("missing Display receiver address")?
            .to_owned();
        let (xpc, metadata) = device
            .connect_xpc_service_with_metadata(ios_core::display::SERVICE_NAME)
            .await?;
        starting_display =
            Some(ios_core::display::DisplayServiceClient::from_resolved_metadata(xpc, &metadata)?);
        let session = ios_core::display::MediaStreamSession::start_video_retained(
            &mut starting_display,
            ios_core::display::MediaStreamOptions {
                sender_ip,
                receiver_ip,
                display_id: initial_target.display_id,
                client_session_id: Some(shared_session_id),
                userspace_tunnel: userspace_tunnel.clone(),
                ..Default::default()
            },
        )
        .await?;
        Ok::<_, anyhow::Error>(Some(session))
    };
    let started = tokio::select! {
        biased;
        _ = stop.changed() => Ok(None),
        result = tokio::time::timeout(std::time::Duration::from_secs(10), startup) => result.context("Display startup deadline").and_then(|value| value),
    };
    let mut session = match started {
        Ok(Some(session)) => session,
        result => {
            let mut primary = result.map(|_| HevcLoopExit::Done);
            let mut stopped_all = false;
            if let Some(mut display) = starting_display.take() {
                if display.request_may_have_executed() {
                    let cleanup = tokio::time::timeout(
                        super::device::CLEANUP_TIMEOUT,
                        display.stop_media_streams_strict(true, &[]),
                    )
                    .await
                    .map_err(anyhow::Error::new)
                    .and_then(|value| value.map(|_| ()).map_err(Into::into));
                    stopped_all = cleanup.is_ok();
                    primary = super::finish(primary, cleanup);
                }
            }
            if let Some(mut audio) = audio_session.take() {
                if !stopped_all {
                    let _ = audio.stop(std::time::Duration::from_secs(3)).await;
                }
            }
            drop(userspace_tunnel);
            drop(device);
            return super::finish(
                primary,
                native.collect(super::device::CLEANUP_TIMEOUT).await,
            );
        }
    };
    let mut child = match transport::spawn_decoder() {
        Ok(child) => child,
        Err(error) => {
            drop(audio_session);
            drop(userspace_tunnel);
            return super::finish(
                Err(error),
                session
                    .stop_strict(std::time::Duration::from_secs(3), true, &[])
                    .await
                    .map(|_| ())
                    .map_err(Into::into),
            );
        }
    };
    let (audio_stop_tx, audio_stop_rx) = watch::channel(false);
    let audio_task = match (audio_session.take(), opts.audio_tx.clone()) {
        (Some(audio_sess), Some(audio_tx)) => Some(tokio::spawn(run_audio_session(
            audio_sess,
            audio_tx,
            audio_stop_rx,
        ))),
        (Some(audio_sess), None) => {
            drop(audio_sess);
            None
        }
        _ => None,
    };
    let mut stdin = child.stdin.take().context("FFmpeg stdin missing")?;
    let mut stdout = child.stdout.take().context("FFmpeg stdout missing")?;
    let mut stderr =
        tokio::io::BufReader::new(child.stderr.take().context("FFmpeg stderr missing")?);
    let mut mux = transport::HevcTs::default();
    let frame_state = Arc::new(tokio::sync::Mutex::new((
        initial_target,
        None::<DecodedFrame>,
    )));
    let operation = async {
        let input = async {
            let mut saw_media = false;
            loop {
                let silence_timeout = if saw_media {
                    std::time::Duration::from_secs(8)
                } else {
                    std::time::Duration::from_secs(30)
                };
                match session
                    .recv_access_unit_with_keepalive(silence_timeout)
                    .await?
                {
                    Some(au) => {
                        saw_media = true;
                        ensure!(
                            au.data.len() <= MAX_ENCODED_BYTES,
                            "HEVC access unit exceeds budget"
                        );
                        // One process retains parameter sets and all reference pictures.
                        mux.write_access_unit(&mut stdin, &au.data, au.timestamp)
                            .await
                            .context(MediaDecodeFailure)?;
                    }
                    None => {
                        // Healthy idle screen with RTCP/UDP keepalive; switch
                        // from the initial 30s startup window to the 8s window.
                        saw_media = true;
                    }
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        };
        let frame_state_out = Arc::clone(&frame_state);
        let output = async {
            loop {
                let raw_frame = transport::read_frame(&mut stdout, &mut stderr)
                    .await
                    .context(MediaDecodeFailure)?;
                let target = {
                    let mut guard = frame_state_out.lock().await;
                    guard.1 = Some(raw_frame.clone());
                    guard.0.clone()
                };
                let presented =
                    transform_decoded_frame(&raw_frame, &target).context(MediaDecodeFailure)?;
                publish_frame(&frames, presented);
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        };
        let frame_state_watch = Arc::clone(&frame_state);
        let watcher = async {
            if !display_service_present {
                return std::future::pending::<DisplayTarget>().await;
            }
            let mut interval = tokio::time::interval(DISPLAY_POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            let mut failures = 0u8;
            loop {
                interval.tick().await;
                let Some(next) = fetch_display_target(&device, udid, opts.display_id).await else {
                    failures = failures.saturating_add(1);
                    if failures >= DISPLAY_POLL_MAX_FAILURES {
                        tracing::debug!(
                            "viewer display watcher paused after repeated deviceinfo failures"
                        );
                        return std::future::pending::<DisplayTarget>().await;
                    }
                    continue;
                };
                failures = 0;
                let (change, raw_snapshot) = {
                    let mut guard = frame_state_watch.lock().await;
                    let change =
                        classify_display_change(&guard.0, &next, opts.display_id.is_some());
                    match change {
                        DisplayChange::Unchanged => (change, None),
                        DisplayChange::RotationChanged => {
                            guard.0 = next.clone();
                            (change, guard.1.clone())
                        }
                        DisplayChange::DisplaySwitched => (change, None),
                    }
                };
                match change {
                    DisplayChange::Unchanged => {}
                    DisplayChange::RotationChanged => {
                        if let Some(tx) = &opts.display_target {
                            tx.send_replace(next.clone());
                        }
                        if let Some(raw) = raw_snapshot {
                            match transform_decoded_frame(&raw, &next) {
                                Ok(presented) => publish_frame(&frames, presented),
                                Err(error) => {
                                    tracing::debug!(
                                        error_class = %ios_core::classify_error(error.as_ref()),
                                        "viewer rotation re-render skipped"
                                    );
                                }
                            }
                        }
                    }
                    DisplayChange::DisplaySwitched => {
                        tracing::info!(
                            display_id = next.display_id,
                            "viewer active display changed; restarting HEVC stream"
                        );
                        if let Some(tx) = &opts.display_target {
                            tx.send_replace(next.clone());
                        }
                        return next;
                    }
                }
            }
        };
        tokio::select! {
            biased;
            _ = stop.changed() => Ok(HevcLoopExit::Done),
            next_display = watcher => Ok(HevcLoopExit::SwitchDisplay(next_display)),
            result = input => result.map(|()| HevcLoopExit::Done),
            result = output => result.map(|()| HevcLoopExit::Done),
        }
    };
    let result = operation.await;
    drop((stdin, stdout, stderr));
    let result = super::finish(result, stop_stream_decoder(&mut child).await);
    audio_stop_tx.send_replace(true);
    let stopped_audio_session = if let Some(mut task) = audio_task {
        match tokio::time::timeout(std::time::Duration::from_secs(4), &mut task).await {
            Ok(Ok(sess)) => Some(sess),
            Ok(Err(_)) => None,
            Err(_) => {
                task.abort();
                let _ = task.await;
                None
            }
        }
    } else {
        None
    };
    drop(stopped_audio_session);
    drop(userspace_tunnel);
    let result = super::finish(
        result,
        session
            .stop_strict(std::time::Duration::from_secs(3), true, &[])
            .await
            .map(|_| ())
            .map_err(Into::into),
    );
    drop((session, device));
    super::finish(result, native.collect(super::device::CLEANUP_TIMEOUT).await)
}

#[cfg(test)]
pub async fn produce(
    udid: String,
    frames: watch::Sender<Option<DecodedFrame>>,
    stop: watch::Receiver<bool>,
    native: crate::cmd::tunnel::NativeScope,
    hevc: bool,
    reconnect_attempts: u32,
    reconnect_delay: std::time::Duration,
) -> Result<()> {
    produce_with_options(
        udid,
        frames,
        stop,
        native,
        hevc,
        reconnect_attempts,
        reconnect_delay,
        ProduceOptions::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn produce_with_options(
    udid: String,
    frames: watch::Sender<Option<DecodedFrame>>,
    mut stop: watch::Receiver<bool>,
    native: crate::cmd::tunnel::NativeScope,
    hevc: bool,
    reconnect_attempts: u32,
    reconnect_delay: std::time::Duration,
    opts: ProduceOptions,
) -> Result<()> {
    if hevc {
        let mut attempt = 0u32;
        let mut override_target = None;
        let mut active_tun_mode = opts.tun_mode;
        loop {
            let result = produce_hevc(
                &udid,
                frames.clone(),
                stop.clone(),
                &native,
                &opts,
                &mut active_tun_mode,
                override_target.take(),
            )
            .await;
            let result = match result {
                Ok(exit) => Ok(exit),
                Err(error) => Err(retire_failed_capture(Err(error), &native)
                    .await
                    .unwrap_err()),
            };
            match result {
                Ok(HevcLoopExit::Done) => return Ok(()),
                Ok(HevcLoopExit::SwitchDisplay(next_target)) => {
                    if *stop.borrow() {
                        return Ok(());
                    }
                    override_target = Some(next_target);
                    continue;
                }
                Err(error)
                    if attempt < reconnect_attempts
                        && !*stop.borrow()
                        && media_reconnectable(&error) =>
                {
                    attempt += 1;
                    tracing::warn!(attempt,error_class=%ios_core::classify_error(error.as_ref()),"viewer media disconnected; reconnecting after original cleanup");
                    frames.send_replace(None);
                    if wait_reconnect(
                        &mut stop,
                        reconnect_delay.saturating_mul(1 << (attempt - 1).min(4)),
                    )
                    .await
                    {
                        return Ok(());
                    }
                    tokio::select! {
                        biased;
                        _ = stop.changed() => return Ok(()),
                        probe = probe_rsd_reachable(&udid, &native, active_tun_mode) => probe?,
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
    let mut coredevice_supported = tokio::select! {
        biased;
        _ = stop.changed() => return Ok(()),
        version = Box::pin(crate::cmd::connect::probe_product_version(&udid)) =>
            version.map(|version| coredevice_capture_supported(version.major))?,
    };
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut failures = 0;
    let mut cached_target = None;
    let mut last_display_poll = None;
    loop {
        tokio::select! {
            biased;
            changed = stop.changed() => { if changed.is_err() || *stop.borrow() { return Ok(()); } }
            _ = interval.tick() => {}
        }
        let result = tokio::select! {
            biased;
            _ = stop.changed() => return Ok(()),
            // Keep the legacy DTX/Lockdown future chain off the Tokio worker stack.
            frame = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                Box::pin(capture_frame_for_display(
                    &udid,
                    &native,
                    &mut coredevice_supported,
                    opts.display_id,
                    opts.display_target.as_ref(),
                    &mut cached_target,
                    &mut last_display_poll,
                )),
            ) => frame.context("viewer capture deadline").and_then(|frame|frame),
        };
        let result = match result {
            Ok(frame) => Ok(frame),
            Err(error) => Err(retire_failed_capture(Err(error), &native)
                .await
                .unwrap_err()),
        };
        match result {
            Ok(frame) => {
                failures = 0;
                publish_frame(&frames, frame);
            }
            Err(error) if failures < reconnect_attempts && media_reconnectable(&error) => {
                failures += 1;
                frames.send_replace(None);
                tracing::warn!(
                    attempt = failures,
                    "viewer screenshot disconnected; refreshing selected device service"
                );
                if wait_reconnect(
                    &mut stop,
                    reconnect_delay.saturating_mul(1 << (failures - 1).min(4)),
                )
                .await
                {
                    return Ok(());
                }
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) fn coredevice_capture_supported(ios_major: u64) -> bool {
    ios_major >= 17
}

async fn retire_failed_capture(
    result: Result<()>,
    native: &crate::cmd::tunnel::NativeScope,
) -> Result<()> {
    match result {
        Err(error)
            if !error
                .chain()
                .any(|cause| cause.is::<super::ViewerCleanupFailure>()) =>
        {
            super::finish(
                Err(error),
                native.collect(super::device::CLEANUP_TIMEOUT).await,
            )
        }
        result => result,
    }
}

fn media_reconnectable(error: &anyhow::Error) -> bool {
    !error.is::<MediaDecodeFailure>()
        && !error.is::<super::ViewerCleanupOnlyFailure>()
        && !error
            .chain()
            .any(|cause| cause.is::<super::ViewerCleanupFailure>())
        && matches!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Disconnected
                | ios_core::ErrorClass::Timeout
                | ios_core::ErrorClass::DeviceNotFound
        )
}
#[derive(Debug)]
struct MediaDecodeFailure;
impl std::fmt::Display for MediaDecodeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HEVC decoder input or output failed")
    }
}
impl std::error::Error for MediaDecodeFailure {}
async fn probe_rsd_reachable(
    udid: &str,
    native: &crate::cmd::tunnel::NativeScope,
    preferred_mode: Option<ios_core::TunMode>,
) -> Result<()> {
    let probe = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (device, _mode) = super::connect_display_tunnel(
            native,
            udid,
            preferred_mode,
            std::time::Duration::from_secs(5),
        )
        .await?;
        if let (Some(addr), Some(port)) = (device.server_address(), device.rsd_port()) {
            if device.userspace_port().is_none() {
                let ip: std::net::IpAddr = addr.parse().context("parse RSD address")?;
                let stream = tokio::net::TcpStream::connect((ip, port))
                    .await
                    .context("RSD endpoint unreachable")?;
                drop(stream);
                return Ok::<(), anyhow::Error>(());
            }
        }
        let _ = device
            .connect_rsd_service(ios_core::display::SERVICE_NAME)
            .await
            .context("RSD displayservice unreachable")?;
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("RSD reachability probe deadline")
    .and_then(|value| value);
    let cleanup = native.collect(super::device::CLEANUP_TIMEOUT).await;
    super::finish(probe, cleanup)
}

async fn wait_reconnect(stop: &mut watch::Receiver<bool>, delay: std::time::Duration) -> bool {
    if *stop.borrow() {
        return true;
    }
    tokio::select! {biased;
        _=stop.changed()=>true,
        _=tokio::time::sleep(delay)=>false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn media_reconnect_backoff_is_cancellable_and_never_retries_uncertain_cleanup() {
        let (signal, mut stop) = watch::channel(false);
        let started = tokio::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            signal.send_replace(true);
        });
        assert!(wait_reconnect(&mut stop, std::time::Duration::from_secs(5)).await);
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(20));
        let disconnected =
            || anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        assert!(media_reconnectable(&disconnected()));
        let failure = super::super::finish::<()>(
            Err(disconnected()),
            Err(anyhow::anyhow!("stop reply missing")),
        )
        .unwrap_err();
        assert!(!media_reconnectable(&failure));
        for kind in [
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::TimedOut,
        ] {
            let failure =
                super::super::finish::<()>(Ok(()), Err(std::io::Error::from(kind).into()))
                    .unwrap_err();
            assert!(
                !media_reconnectable(&failure),
                "cleanup alone cannot permit retry"
            );
            assert_eq!(
                failure.downcast_ref::<std::io::Error>().unwrap().kind(),
                kind
            );
        }
        assert!(!media_reconnectable(&anyhow::anyhow!("decoder failed")));
        assert!(
            !media_reconnectable(&disconnected().context(MediaDecodeFailure)),
            "a dead local decoder must not restart the device media service"
        );
    }
    #[tokio::test]
    #[ignore = "requires FFmpeg; actual production publisher with stalled subscribers"]
    async fn production_decoder_publisher_retains_only_latest_for_slow_web_and_vnc() {
        let mut child = spawn_stream_decoder().expect("explicit FFmpeg gate requires decoder");
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (frames, web) = watch::channel(None);
        let vnc = web.clone();
        let writer = async {
            stdin
                .write_all(include_bytes!("hevc_inter_sample.bin"))
                .await
                .unwrap();
            drop(stdin);
        };
        let reader = async {
            let mut first = None;
            for timestamp in 0..6 {
                let png = read_stream_png(&mut stdout).await.unwrap();
                publish_decoded_png(&frames, png, timestamp, "host-unix-ms").unwrap();
                if timestamp == 0 {
                    first = Some(Arc::downgrade(&frames.borrow().as_ref().unwrap().bgra));
                }
            }
            assert!(
                first.unwrap().upgrade().is_none(),
                "slow receivers must not retain old pixel buffers"
            );
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(writer, reader);
        })
        .await
        .unwrap();
        assert!(child.wait().await.unwrap().success());
        let web = web.borrow();
        let vnc = vnc.borrow();
        let (web, vnc) = (web.as_ref().unwrap(), vnc.as_ref().unwrap());
        assert_eq!(web.timestamp_ms, 5);
        assert!(Arc::ptr_eq(&web.bgra, &vnc.bgra));
    }
    #[tokio::test]
    #[ignore = "requires FFmpeg HEVC/PNG codecs; explicit offline media gate"]
    async fn review_regression_persistent_decoder_keeps_reference_frames_and_reaps_child() {
        let sample = include_bytes!("hevc_inter_sample.bin");
        assert!(parse_hevc_annex_b_nals(sample)
            .iter()
            .any(|(nal, _)| *nal == HevcNalType::CodedSliceTrail));
        let mut child =
            spawn_stream_decoder().expect("FFmpeg is required for this explicit HEVC gate");
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (first_frame, saw_first_frame) = tokio::sync::oneshot::channel();
        let ((), decoded) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                async {
                    stdin.write_all(sample).await.unwrap();
                    saw_first_frame.await.unwrap(); // a live stream must yield before EOF
                    drop(stdin); // flush the offline fixture's final parser-delayed frame
                },
                async {
                    let mut decoded = Vec::new();
                    let mut first_frame = Some(first_frame);
                    for timestamp in 0..6 {
                        decoded.push(
                            decode_png(read_stream_png(&mut stdout).await.unwrap(), timestamp)
                                .unwrap(),
                        );
                        if let Some(sender) = first_frame.take() {
                            sender.send(()).unwrap();
                        }
                    }
                    decoded
                }
            )
        })
        .await
        .unwrap();
        assert_eq!(decoded.len(), 6);
        assert!(decoded.iter().all(|f| f.width == 32 && f.height == 32));
        assert_ne!(
            decoded[0].bgra, decoded[5].bgra,
            "inter frames must update pixels"
        );
        assert!(child.wait().await.unwrap().success());
        assert!(child.id().is_none());
        let mut stalled = spawn_stream_decoder().unwrap();
        stop_stream_decoder(&mut stalled).await.unwrap();
        assert!(
            stalled.id().is_none(),
            "stop must wait for the original decoder process"
        );
    }

    #[test]
    fn actual_png_pixels_are_converted_and_oversized_headers_are_rejected() {
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[255, 0, 0, 255, 0, 255, 0, 64])
                .unwrap();
        }
        let frame = decode_png(Bytes::from(encoded), 42).unwrap();
        assert_eq!((frame.width, frame.height, frame.timestamp_ms), (2, 1, 42));
        assert_eq!(frame.bgra.as_slice(), &[0, 0, 255, 255, 0, 255, 0, 64]);
        let mut header = Vec::new();
        png::Encoder::new(&mut header, 65535, 65535)
            .write_header()
            .unwrap()
            .finish()
            .unwrap();
        assert!(decode_png(Bytes::from(header), 0).is_err());
        assert!(decode_png(Bytes::from_static(b"not a png"), 0).is_err());
    }

    #[test]
    fn hevc_nal_parsing_and_frame_queue_bounded_drop() {
        // Synthesize an Annex-B stream containing VPS (type 32), SPS (type 33), PPS (type 34), and IDR (type 19)
        let vps_header = (32 << 1) as u8;
        let sps_header = (33 << 1) as u8;
        let pps_header = (34 << 1) as u8;
        let idr_header = (19 << 1) as u8;

        let mut stream = Vec::new();
        // 4-byte start code + VPS
        stream.extend_from_slice(&[0, 0, 0, 1, vps_header, 0x01, 0x02]);
        // 3-byte start code + SPS
        stream.extend_from_slice(&[0, 0, 1, sps_header, 0x03, 0x04]);
        // 4-byte start code + PPS
        stream.extend_from_slice(&[0, 0, 0, 1, pps_header, 0x05]);
        // 4-byte start code + IDR Keyframe
        stream.extend_from_slice(&[0, 0, 0, 1, idr_header, 0x06, 0x07]);

        let nals = parse_hevc_annex_b_nals(&stream);
        assert_eq!(nals.len(), 4);
        assert_eq!(nals[0].0, HevcNalType::Vps);
        assert!(nals[0].0.is_parameter_set());
        assert_eq!(nals[1].0, HevcNalType::Sps);
        assert_eq!(nals[2].0, HevcNalType::Pps);
        assert_eq!(nals[3].0, HevcNalType::IdrKeyframe);
        assert!(nals[3].0.is_keyframe());

        // Test bounded queue drops oldest on overflow to protect slow consumers
        let mut queue = BoundedFrameQueue::new(2);
        assert!(queue.is_empty());
        queue.push(101);
        queue.push(102);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.dropped_count(), 0);

        queue.push(103); // Drops 101
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.dropped_count(), 1);
        assert_eq!(queue.pop(), Some(102));
        assert_eq!(queue.pop(), Some(103));
        assert_eq!(queue.pop(), None);
    }

    fn encode_rgba_png(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(pixels)
            .unwrap();
        out
    }

    fn decode_rgba_png(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(Cursor::new(bytes));
        let mut reader = decoder.read_info().unwrap();
        let (w, h) = (reader.info().width, reader.info().height);
        let mut pixels = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut pixels).unwrap();
        pixels.truncate(info.buffer_size());
        (w, h, pixels)
    }

    #[test]
    fn crop_and_rotate_fast_path_padding_and_rotations() {
        // 2x3 distinct pixels:
        // (0,0)=R  (1,0)=G
        // (0,1)=B  (1,1)=Y
        // (0,2)=C  (1,2)=M
        let r = [255, 0, 0, 255];
        let g = [0, 255, 0, 255];
        let b = [0, 0, 255, 255];
        let y = [255, 255, 0, 255];
        let c = [0, 255, 255, 255];
        let m = [255, 0, 255, 255];
        let mut src = Vec::new();
        for p in [r, g, b, y, c, m] {
            src.extend_from_slice(&p);
        }
        let png_2x3 = encode_rgba_png(2, 3, &src);

        // 0° fast path preserves exact input bytes when content_size is None or matches.
        let (out, w, h) = crop_and_rotate_rgba_or_png(&png_2x3, None, 0).unwrap();
        assert_eq!((w, h), (2, 3));
        assert_eq!(out, png_2x3);
        let (out, w, h) = crop_and_rotate_rgba_or_png(&png_2x3, Some((2, 3)), 0).unwrap();
        assert_eq!((w, h), (2, 3));
        assert_eq!(out, png_2x3);
        // Oversized content_size must not crop or re-encode.
        let (out, w, h) = crop_and_rotate_rgba_or_png(&png_2x3, Some((10, 10)), 0).unwrap();
        assert_eq!((w, h), (2, 3));
        assert_eq!(out, png_2x3);

        // 90° CW: 3x2 rows: [C, B, R] / [M, Y, G]
        let (out90, w, h) = crop_and_rotate_rgba_or_png(&png_2x3, None, 90).unwrap();
        assert_eq!((w, h), (3, 2));
        let (_, _, p90) = decode_rgba_png(&out90);
        let mut expected90 = Vec::new();
        for p in [c, b, r, m, y, g] {
            expected90.extend_from_slice(&p);
        }
        assert_eq!(p90, expected90);

        // 180°: 2x3 rows: [M, C] / [Y, B] / [G, R]
        let (out180, w, h) = crop_and_rotate_rgba_or_png(&png_2x3, None, 180).unwrap();
        assert_eq!((w, h), (2, 3));
        let (_, _, p180) = decode_rgba_png(&out180);
        let mut expected180 = Vec::new();
        for p in [m, c, y, b, g, r] {
            expected180.extend_from_slice(&p);
        }
        assert_eq!(p180, expected180);

        // 270° CW (-90°): 3x2 rows: [G, Y, M] / [R, B, C]
        let (out270, w, h) = crop_and_rotate_rgba_or_png(&png_2x3, None, 270).unwrap();
        assert_eq!((w, h), (3, 2));
        let (_, _, p270) = decode_rgba_png(&out270);
        let mut expected270 = Vec::new();
        for p in [g, y, m, r, b, c] {
            expected270.extend_from_slice(&p);
        }
        assert_eq!(p270, expected270);

        // 16px right/bottom encoder padding crop (e.g. 16x32 padded carrying 10x20 content).
        let mut padded = vec![0u8; 16 * 32 * 4];
        for py in 0..20usize {
            for px in 0..10usize {
                let off = (py * 16 + px) * 4;
                padded[off..off + 4].copy_from_slice(&[12, 34, 56, 255]);
            }
        }
        let padded_png = encode_rgba_png(16, 32, &padded);
        let (cropped, cw, ch) =
            crop_and_rotate_rgba_or_png(&padded_png, Some((10, 20)), 0).unwrap();
        assert_eq!((cw, ch), (10, 20));
        let (_, _, cp) = decode_rgba_png(&cropped);
        assert_eq!(cp.len(), 10 * 20 * 4);
        assert!(cp.chunks_exact(4).all(|px| px == [12, 34, 56, 255]));
    }

    #[test]
    fn viewer_to_native_coords_round_trips_all_rotations() {
        let samples = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0), (0.2, 0.7)];
        for rot in [0u16, 90, 180, 270] {
            for &(u0, v0) in &samples {
                let (vu, vv) = match rot {
                    90 => (1.0 - v0, u0),
                    180 => (1.0 - u0, 1.0 - v0),
                    270 => (v0, 1.0 - u0),
                    _ => (u0, v0),
                };
                let (nu, nv) = viewer_to_native_coords(vu, vv, rot);
                assert!(
                    (nu - u0).abs() < 1e-12 && (nv - v0).abs() < 1e-12,
                    "rot={rot} input=({u0},{v0}) viewer=({vu},{vv}) got=({nu},{nv})"
                );
            }
        }
        // Out-of-range coordinates clamp to unit square.
        assert_eq!(viewer_to_native_coords(-0.5, 1.5, 90), (1.0, 1.0));
    }

    #[test]
    fn aac_eld_asc_and_fmp4_framing_layout() {
        assert_eq!(AAC_ELD_ASC_48K_STEREO_480, [0xF8, 0xE6, 0x40, 0x00]);
        let init = build_aac_eld_fmp4_init(AAC_ELD_ASC_48K_STEREO_480);
        assert_eq!(&init[4..8], b"ftyp");
        let ftyp_len = u32::from_be_bytes(init[0..4].try_into().unwrap()) as usize;
        assert_eq!(&init[ftyp_len + 4..ftyp_len + 8], b"moov");
        let moov_len =
            u32::from_be_bytes(init[ftyp_len..ftyp_len + 4].try_into().unwrap()) as usize;
        assert_eq!(ftyp_len + moov_len, init.len());
        // Must embed the libav ASC with frameLengthFlag bit 0x10 set (0x50).
        assert!(init.windows(4).any(|w| w == [0xF8, 0xE6, 0x50, 0x00]));
        assert!(init.windows(4).any(|w| w == b"mp4a"));
        assert!(init.windows(4).any(|w| w == b"esds"));

        let au = [0xaa, 0xbb, 0xcc, 0xdd, 0xee];
        let frag = build_aac_eld_fmp4_fragment(7, 480 * 6, &au);
        assert_eq!(&frag[4..8], b"moof");
        let moof_len = u32::from_be_bytes(frag[0..4].try_into().unwrap()) as usize;
        assert_eq!(&frag[moof_len + 4..moof_len + 8], b"mdat");
        let mdat_len =
            u32::from_be_bytes(frag[moof_len..moof_len + 4].try_into().unwrap()) as usize;
        assert_eq!(mdat_len, 8 + au.len());
        assert_eq!(&frag[moof_len + 8..], &au);
        // Verify trun data_offset points straight to the first byte of mdat payload.
        let data_offset =
            i32::from_be_bytes(frag[moof_len - 4..moof_len].try_into().unwrap()) as usize;
        assert_eq!(data_offset, moof_len + 8);
        assert_eq!(frag.len(), moof_len + mdat_len);
    }

    #[test]
    fn display_change_classification_respects_pinning() {
        let a = DisplayTarget {
            display_id: 1,
            unique_id: Some("cover".into()),
            width: Some(1398),
            height: Some(2034),
            rotation_degrees: 0,
        };
        assert_eq!(
            classify_display_change(&a, &a, false),
            DisplayChange::Unchanged
        );
        let rotated = DisplayTarget {
            rotation_degrees: 90,
            ..a.clone()
        };
        assert_eq!(
            classify_display_change(&a, &rotated, false),
            DisplayChange::RotationChanged
        );
        let inner = DisplayTarget {
            display_id: 2,
            unique_id: Some("inner".into()),
            width: Some(2000),
            height: Some(2400),
            rotation_degrees: 90,
        };
        assert_eq!(
            classify_display_change(&a, &inner, false),
            DisplayChange::DisplaySwitched
        );
        assert_eq!(
            classify_display_change(&a, &inner, true),
            DisplayChange::RotationChanged
        );
    }

    #[tokio::test]
    async fn aac_eld_fmp4_init_accepted_by_ffmpeg() {
        if !DecoderProbe::probe().available {
            eprintln!("skipping real AAC-ELD fMP4 ffmpeg test: ffmpeg unavailable");
            return;
        }
        let mut child = spawn_audio_decoder().expect("spawn ffmpeg AAC-ELD decoder");
        let mut stdin = child.stdin.take().expect("audio decoder stdin");
        let init = build_aac_eld_fmp4_init(AAC_ELD_ASC_48K_STEREO_480);
        stdin
            .write_all(&init)
            .await
            .expect("write fMP4 init header to ffmpeg");
        stdin.flush().await.expect("flush fMP4 init header");
        drop(stdin);
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .expect("ffmpeg wait timeout")
            .expect("ffmpeg wait result");
        assert!(
            status.success(),
            "ffmpeg rejected AAC-ELD fMP4 init stream: {status}"
        );
    }
}
