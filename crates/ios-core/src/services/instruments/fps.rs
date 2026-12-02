use serde::Serialize;

const NANOS_PER_SECOND: f64 = 1_000_000_000.0;
const NANOS_PER_MILLI: f64 = 1_000_000.0;
const PENDING_FENCE_TIMESTAMP: i64 = i64::MAX;
const MOVIE_FRAME_COST_NS: f64 = NANOS_PER_SECOND / 24.0;
const TWO_FRAME_THRESHOLD_NS: f64 = MOVIE_FRAME_COST_NS * 2.0;
const THREE_FRAME_THRESHOLD_NS: f64 = MOVIE_FRAME_COST_NS * 3.0;
const MIN_FRAME_DURATION_NS: i64 = 4_000_000;
const KPERF_RECORD_SIZE: usize = 64;
const KDBG_CLASS_MASK: u32 = 0xFF00_0000;
const KDBG_SUBCLASS_MASK: u32 = 0x00FF_0000;
const KDBG_CODE_MASK: u32 = 0x0000_FFFC;
const KDBG_CLASS_OFFSET: u32 = 24;
const KDBG_SUBCLASS_OFFSET: u32 = 16;
const KDBG_CODE_OFFSET: u32 = 2;
const FRAME_COMMIT_CLASS: u32 = 0x31;
const FRAME_COMMIT_SUBCLASS: u32 = 0x80;
const FRAME_COMMIT_CODE: u32 = 0xC6;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FpsSample {
    pub fps: f64,
    pub jank: u32,
    pub big_jank: u32,
    pub stutter: f64,
    pub frame_count: u32,
    pub window_ms: f64,
    /// Per-frame intervals (ms) captured within this window, rounded to 2 decimal places.
    pub frame_times_ms: Vec<f32>,
    /// Frame-time stability index (population standard deviation of `frame_times_ms`,
    /// rounded to 2 decimal places; `0.0` when fewer than 2 frames are present).
    pub smooth: f64,
}

#[derive(Debug, Clone)]
pub struct MachTimeInfo {
    pub numer: u64,
    pub denom: u64,
}

#[derive(Debug, Default)]
pub struct FpsWindowCalculator {
    last_frame_vsync_time: Option<i64>,
    last_three_frame_times: Vec<i64>,
}

impl FpsWindowCalculator {
    pub fn new() -> Self {
        Self {
            last_frame_vsync_time: None,
            last_three_frame_times: Vec::with_capacity(3),
        }
    }

    pub fn push_timestamps(&mut self, timestamps_ns: &[i64]) -> Option<FpsSample> {
        if timestamps_ns.is_empty() {
            return None;
        }

        let mut duration_ns = 0i64;
        let mut frame_count = 0u32;
        let mut jank = 0u32;
        let mut big_jank = 0u32;
        let mut jank_time_ns = 0i64;
        let mut frame_times_ms = Vec::new();
        let mut frame_times_f64 = Vec::new();

        for &timestamp in timestamps_ns {
            if timestamp == PENDING_FENCE_TIMESTAMP {
                continue;
            }
            if self
                .last_frame_vsync_time
                .is_some_and(|last_timestamp| timestamp <= last_timestamp)
            {
                continue;
            }

            let Some(last_frame_vsync_time) = self.last_frame_vsync_time else {
                self.last_frame_vsync_time = Some(timestamp);
                continue;
            };

            let frame_cost = timestamp - last_frame_vsync_time;
            if frame_cost < MIN_FRAME_DURATION_NS {
                continue;
            }

            duration_ns += frame_cost;
            frame_count += 1;
            let frame_ms = round_to(frame_cost as f64 / NANOS_PER_MILLI, 2);
            frame_times_f64.push(frame_ms);
            frame_times_ms.push(frame_ms as f32);

            if self.last_three_frame_times.len() > 2 {
                let last_frame_avg = self.last_three_frame_times.iter().copied().sum::<i64>()
                    / self.last_three_frame_times.len() as i64;

                if frame_cost > last_frame_avg * 2 {
                    if (frame_cost as f64) > THREE_FRAME_THRESHOLD_NS {
                        big_jank += 1;
                        jank += 1;
                        jank_time_ns += frame_cost;
                    } else if (frame_cost as f64) > TWO_FRAME_THRESHOLD_NS {
                        jank += 1;
                        jank_time_ns += frame_cost;
                    }
                }
            }

            self.last_three_frame_times.push(frame_cost);
            if self.last_three_frame_times.len() > 3 {
                self.last_three_frame_times.remove(0);
            }
            self.last_frame_vsync_time = Some(timestamp);
        }

        if frame_count == 0 || duration_ns <= 0 {
            return Some(FpsSample {
                fps: 0.0,
                jank,
                big_jank,
                stutter: 0.0,
                frame_count,
                window_ms: round_to(duration_ns as f64 / NANOS_PER_MILLI, 2),
                frame_times_ms,
                smooth: 0.0,
            });
        }

        let smooth = calculate_smooth_f64(&frame_times_f64);

        Some(FpsSample {
            fps: round_to(
                frame_count as f64 / (duration_ns as f64 / NANOS_PER_SECOND),
                1,
            ),
            jank,
            big_jank,
            stutter: round_to(jank_time_ns as f64 / duration_ns as f64, 2),
            frame_count,
            window_ms: round_to(duration_ns as f64 / NANOS_PER_MILLI, 2),
            frame_times_ms,
            smooth,
        })
    }
}

/// Compute the smoothness index (population standard deviation of per-frame
/// intervals in milliseconds, rounded to 2 decimal places).
///
/// Returns `0.0` when fewer than 2 frames are supplied.
pub fn calculate_smooth(frame_times_ms: &[f32]) -> f64 {
    let values: Vec<f64> = frame_times_ms.iter().map(|&v| f64::from(v)).collect();
    calculate_smooth_f64(&values)
}

fn calculate_smooth_f64(frame_times_ms: &[f64]) -> f64 {
    let n = frame_times_ms.len();
    if n < 2 {
        return 0.0;
    }
    let mean = frame_times_ms.iter().copied().sum::<f64>() / (n as f64);
    let variance = frame_times_ms
        .iter()
        .map(|&x| (x - mean).powi(2))
        .sum::<f64>()
        / (n as f64);
    round_to(variance.sqrt(), 2)
}

pub fn parse_frame_commit_timestamps(chunk: &[u8], time_info: &MachTimeInfo) -> Vec<i64> {
    iter_frame_commit_timestamps(chunk, time_info).collect()
}

/// Iterate without allocating a timestamp collection. Consumers can enforce
/// their own admission limit before retaining a large trace window. The
/// conversion and truncated-record policy match `parse_frame_commit_timestamps`.
pub fn iter_frame_commit_timestamps<'a>(
    chunk: &'a [u8],
    time_info: &MachTimeInfo,
) -> impl Iterator<Item = i64> + 'a {
    let (numer, denom) = (time_info.numer, time_info.denom);
    chunk
        .chunks_exact(KPERF_RECORD_SIZE)
        .filter_map(move |record| {
            let mach_time = u64::from_le_bytes(record[0..8].try_into().ok()?);
            let debug_id = u32::from_le_bytes(record[48..52].try_into().ok()?);
            if !is_frame_commit_event(debug_id) {
                return None;
            }
            Some(((mach_time as f64) * (numer as f64) / (denom as f64)) as i64)
        })
        .take(if denom == 0 { 0 } else { usize::MAX })
}

fn is_frame_commit_event(debug_id: u32) -> bool {
    ((debug_id & KDBG_CLASS_MASK) >> KDBG_CLASS_OFFSET) == FRAME_COMMIT_CLASS
        && ((debug_id & KDBG_SUBCLASS_MASK) >> KDBG_SUBCLASS_OFFSET) == FRAME_COMMIT_SUBCLASS
        && ((debug_id & KDBG_CODE_MASK) >> KDBG_CODE_OFFSET) == FRAME_COMMIT_CODE
}

fn round_to(value: f64, precision: i32) -> f64 {
    let ratio = 10f64.powi(precision);
    (value * ratio).round() / ratio
}

#[cfg(test)]
mod tests {
    use super::*;

    const KPERF_RECORD_SIZE: usize = 64;
    const FRAME_COMMIT_DEBUG_ID: u32 = 0x31800318;

    fn build_record(mach_time: u64, debug_id: u32) -> Vec<u8> {
        let mut record = vec![0u8; KPERF_RECORD_SIZE];
        record[0..8].copy_from_slice(&mach_time.to_le_bytes());
        record[48..52].copy_from_slice(&debug_id.to_le_bytes());
        record
    }

    #[test]
    fn parses_frame_commit_records_into_nanosecond_timestamps() {
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&build_record(1_000, FRAME_COMMIT_DEBUG_ID));
        chunk.extend_from_slice(&build_record(1_500, 0x1234_5678));
        chunk.extend_from_slice(&build_record(2_000, FRAME_COMMIT_DEBUG_ID));

        let timestamps = parse_frame_commit_timestamps(
            &chunk,
            &MachTimeInfo {
                numer: 125,
                denom: 3,
            },
        );

        assert_eq!(timestamps, vec![41_666, 83_333]);
    }

    #[test]
    fn timestamp_iterator_preserves_filter_truncation_and_numeric_edges() {
        let mut chunk = build_record(1_000, FRAME_COMMIT_DEBUG_ID | 3);
        chunk.extend(build_record(2_000, 0x3180_031c));
        chunk.extend(build_record(u64::MAX, FRAME_COMMIT_DEBUG_ID));
        chunk.extend_from_slice(&[0xff; 63]);
        let info = MachTimeInfo {
            numer: 125,
            denom: 3,
        };
        let expected = vec![41_666, i64::MAX];
        assert_eq!(
            iter_frame_commit_timestamps(&chunk, &info).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(parse_frame_commit_timestamps(&chunk, &info), expected);
        assert_eq!(
            iter_frame_commit_timestamps(&chunk, &info)
                .take(1)
                .collect::<Vec<_>>(),
            vec![41_666]
        );
        assert_eq!(
            iter_frame_commit_timestamps(&chunk, &MachTimeInfo { numer: 0, denom: 1 })
                .collect::<Vec<_>>(),
            vec![0, 0]
        );
        assert!(
            iter_frame_commit_timestamps(&chunk, &MachTimeInfo { numer: 1, denom: 0 })
                .next()
                .is_none()
        );
        assert!(
            parse_frame_commit_timestamps(&chunk, &MachTimeInfo { numer: 1, denom: 0 }).is_empty()
        );
    }

    #[test]
    fn calculates_fps_jank_and_stutter_from_frame_timestamps() {
        let mut calculator = FpsWindowCalculator::new();
        let sample = calculator
            .push_timestamps(&[
                0,
                16_000_000,
                32_000_000,
                48_000_000,
                64_000_000,
                180_000_000,
            ])
            .expect("sample should be emitted");

        assert_eq!(sample.frame_count, 5);
        assert_eq!(sample.window_ms, 180.0);
        assert_eq!(sample.jank, 1);
        assert_eq!(sample.big_jank, 0);
        assert_eq!(sample.frame_times_ms, vec![16.0, 16.0, 16.0, 16.0, 116.0]);
        assert_eq!(sample.smooth, 40.0);
        assert!(
            (sample.fps - 27.8).abs() < 0.1,
            "unexpected fps: {}",
            sample.fps
        );
        assert!(sample.stutter > 0.60 && sample.stutter < 0.70);
    }

    #[test]
    fn smooth_and_frame_times_handle_zero_one_constant_and_varying_frames() {
        // 0 frames (only baseline timestamp)
        let mut calc = FpsWindowCalculator::new();
        let zero = calc.push_timestamps(&[1_000_000]).unwrap();
        assert_eq!(zero.frame_count, 0);
        assert!(zero.frame_times_ms.is_empty());
        assert_eq!(zero.smooth, 0.0);

        // 1 frame (needs >= 2 frames for std dev)
        let one = calc.push_timestamps(&[17_670_000]).unwrap();
        assert_eq!(one.frame_count, 1);
        assert_eq!(one.frame_times_ms, vec![16.67]);
        assert_eq!(one.smooth, 0.0);

        // Constant frames -> smooth == 0.0
        let constant = calc
            .push_timestamps(&[34_340_000, 51_010_000, 67_680_000])
            .unwrap();
        assert_eq!(constant.frame_count, 3);
        assert_eq!(constant.frame_times_ms, vec![16.67, 16.67, 16.67]);
        assert_eq!(constant.smooth, 0.0);

        // Varying frames: population std dev of [16.67, 16.67, 33.33] rounded to 2 decimals == 7.85
        let mut calc2 = FpsWindowCalculator::new();
        let varying = calc2
            .push_timestamps(&[0, 16_670_000, 33_340_000, 66_670_000])
            .unwrap();
        assert_eq!(varying.frame_times_ms, vec![16.67, 16.67, 33.33]);
        assert_eq!(varying.smooth, 7.85);

        // Standalone helper edge cases
        assert_eq!(calculate_smooth(&[]), 0.0);
        assert_eq!(calculate_smooth(&[16.67]), 0.0);
        assert_eq!(calculate_smooth(&[10.0, 20.0]), 5.0);
        assert_eq!(calculate_smooth(&[16.67, 16.67, 33.33]), 7.85);
    }
}
