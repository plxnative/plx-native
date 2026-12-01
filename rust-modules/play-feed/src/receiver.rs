// Wire formats ported from Mokto/tvlauncher@876fd1ba4131 src/ff/lossless.rs
// (GPL-3.0), adapted to return owned carrier chunks. MAT follows FFmpeg 9.0's
// LGPL-2.1-or-later libavformat/spdifenc.c (spdif_header_truehd).

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Mode {
    #[default]
    Standard,
    DtsCore,
    HbrDts,
    HbrTrueHd,
}

impl Mode {
    pub(crate) fn hbr(self) -> bool {
        matches!(self, Self::HbrDts | Self::HbrTrueHd)
    }
}

pub(crate) fn choose(codec: &str, dts_core: bool, hbr: bool, output: &str, leased: bool) -> Mode {
    use plx_os::tv::sound::{arc_output, receiver_output};
    match (codec, hbr && leased && arc_output(output)) {
        ("dts" | "dca" | "dtshd" | "dtsma", true) => Mode::HbrDts,
        ("truehd", true) => Mode::HbrTrueHd,
        ("dts" | "dca" | "dtshd" | "dtsma", false) if dts_core && receiver_output(output) => {
            Mode::DtsCore
        }
        _ => Mode::Standard,
    }
}

pub(crate) fn dts(codec: &str) -> bool {
    matches!(codec, "dts" | "dca" | "dtshd" | "dtsma")
}

pub(crate) struct Request {
    codec: String,
    core_load: Option<std::ffi::CString>,
    hbr_load: Option<std::ffi::CString>,
    pub(crate) carrier: Option<crate::receiver_carrier::SessionCarrier>,
}

impl Request {
    pub(crate) fn new(
        codec: &str,
        core: bool,
        hbr: bool,
        rate: i32,
        payload: &std::ffi::CStr,
    ) -> Option<Self> {
        if !(core || hbr)
            || rate != crate::shared::RATE_NORMAL
            || !plx_os::tv::sound::hbr_supported()
        {
            return None;
        }
        let codec = codec.to_ascii_lowercase();
        let core = core && dts(&codec);
        let hbr = hbr && (dts(&codec) || codec == "truehd");
        if !(core || hbr) {
            return None;
        }
        let payload: serde_json::Value = serde_json::from_slice(payload.to_bytes()).ok()?;
        let core_load = core
            .then(|| receiver_payload(payload.clone(), false))
            .flatten();
        let hbr_load = hbr.then(|| receiver_payload(payload, true)).flatten();
        let carrier = hbr_load.as_ref().map(|_| Default::default());
        Some(Self {
            codec,
            core_load,
            hbr_load,
            carrier,
        })
    }

    pub(crate) fn select(self) -> (Mode, Option<std::ffi::CString>) {
        let output = plx_os::tv::sound::active_output().unwrap_or_default();
        let leased = plx_os::tv::sound::arc_output(&output)
            && self.carrier.as_ref().is_some_and(|carrier| carrier.arm());
        let mode = choose(
            &self.codec,
            self.core_load.is_some(),
            self.hbr_load.is_some(),
            &output,
            leased,
        );
        let payload = match mode {
            Mode::Standard => None,
            Mode::DtsCore => self.core_load,
            Mode::HbrDts | Mode::HbrTrueHd => self.hbr_load,
        };
        (mode, payload)
    }
}

fn receiver_payload(mut payload: serde_json::Value, hbr: bool) -> Option<std::ffi::CString> {
    use serde_json::json;
    let contents = payload
        .pointer_mut("/args/0/option/externalStreamingInfo/contents")?
        .as_object_mut()?;
    *contents.get_mut("codec")?.get_mut("audio")? = json!(if hbr { "AC3 PLUS" } else { "PCM" });
    contents.remove("pcmInfo");
    if !hbr {
        contents.insert(
            "pcmInfo".into(),
            json!({
                "format": "S16LE", "channelMode": "stereo", "layout": "interleaved",
                "sampleRate": 48, "bitsPerSample": 16
            }),
        );
    }
    std::ffi::CString::new(serde_json::to_vec(&payload).ok()?).ok()
}

pub(crate) const CARRIER_BYTES: usize = 98_304;
// FFmpeg-generated 32 ms silence from sostk/native-jelly@6460301 (GPL-3.0).
pub(crate) const SILENT_EAC3: &[u8] = include_bytes!("receiver/silent-eac3.bin");
const DTS_HBR_PERIOD: usize = CARRIER_BYTES / 3;
const FRAME_NS: i64 = 32_000_000;

#[derive(Default)]
pub(crate) struct DtsHd {
    group: Vec<u8>,
    pts: i64,
    next_pts: Option<i64>,
}

impl DtsHd {
    pub(crate) fn push(
        &mut self,
        raw: &[u8],
        core: &[u8],
        pts: i64,
    ) -> Result<Option<(i64, Vec<u8>)>, ()> {
        if core.len() < 9 {
            return Err(());
        }
        let blocks = ((usize::from(core[4]) << 8 | usize::from(core[5])) >> 2 & 0x7f) + 1;
        if blocks != 16 || (core[8] >> 2) & 0xf != 13 {
            return Err(());
        }
        let frame =
            if raw.starts_with(&[0x7f, 0xfe, 0x80, 0x01]) && raw.len() <= DTS_HBR_PERIOD - 20 {
                raw
            } else {
                core
            };
        if frame.len() > DTS_HBR_PERIOD - 20 {
            return Err(());
        }
        if self.group.is_empty() {
            self.pts = self
                .next_pts
                .filter(|next| next.abs_diff(pts) <= 100_000_000)
                .unwrap_or(pts);
        }
        let offset = self.group.len();
        self.group.resize(offset + DTS_HBR_PERIOD, 0);
        let burst = &mut self.group[offset..];
        burst[..6].copy_from_slice(&[0xf8, 0x72, 0x4e, 0x1f, 0x04, 0x11]);
        let length_code = (frame.len() + 20).div_ceil(16) * 16 - 8;
        burst[6..8].copy_from_slice(&(length_code as u16).to_be_bytes());
        burst[8..18].copy_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0xfe, 0xfe]);
        burst[18..20].copy_from_slice(&(frame.len() as u16).to_be_bytes());
        burst[20..20 + frame.len()].copy_from_slice(frame);
        Ok((self.group.len() == CARRIER_BYTES).then(|| {
            self.next_pts = Some(self.pts.saturating_add(FRAME_NS));
            (self.pts, std::mem::take(&mut self.group))
        }))
    }
}

#[derive(Default)]
struct CarrierChunks {
    chunk: Vec<u8>,
    ready: Vec<Vec<u8>>,
    done: usize,
}

impl CarrierChunks {
    fn bytes(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let n = (CARRIER_BYTES - self.chunk.len()).min(bytes.len());
            self.chunk.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            if self.chunk.len() == CARRIER_BYTES {
                self.ready.push(std::mem::take(&mut self.chunk));
                self.done += 1;
            }
        }
    }
}

const MAT_FRAME: usize = 61424;
const MAT_PKT: usize = 61440;
const MAT_START: [u8; 20] = [
    0x07, 0x9E, 0x00, 0x03, 0x84, 0x01, 0x01, 0x01, 0x80, 0x00, 0x56, 0xA5, 0x3B, 0xF4, 0x81, 0x83,
    0x49, 0x80, 0x77, 0xE0,
];
const MAT_MIDDLE: [u8; 12] = [
    0xC3, 0xC1, 0x42, 0x49, 0x3B, 0xFA, 0x82, 0x83, 0x49, 0x80, 0x77, 0xE0,
];
const MAT_END: [u8; 16] = [
    0xC3, 0xC2, 0xC0, 0xC4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x97, 0x11,
];
const MAT_CODES: [(usize, &[u8]); 3] = [
    (0, &MAT_START),
    (30708, &MAT_MIDDLE),
    (MAT_FRAME - MAT_END.len(), &MAT_END),
];

/// TrueHD access units into MAT frames and IEC 61937 type 22 bursts (big-endian, HBR), a port of
/// FFmpeg 9.0's `spdif_header_truehd`: each unit is padded to its nominal 2560-byte slot from its
/// `input_timing`, with the MAT start/middle/end codes at fixed offsets. The bursts go into a
/// [`CarrierChunks`]; [`Mat::au`] returns the completed carrier chunks and their timestamps.
#[derive(Default)]
pub(crate) struct Mat {
    buf: Vec<u8>,
    filled: usize,
    prev_time: u16,
    prev_size: usize,
    spf: usize,
    stream: CarrierChunks,
    anchor: Option<i64>,
}

impl Mat {
    pub fn au(&mut self, pkt: &[u8], pts: i64) -> Result<Vec<(i64, Vec<u8>)>, ()> {
        if pkt.len() < 10 {
            return Err(());
        }
        if self.buf.is_empty() {
            self.buf = vec![0; MAT_FRAME];
        }
        if pkt[4..7] == [0xf8, 0x72, 0x6f] {
            let ratebits = match pkt[7] {
                0xba => pkt[8] >> 4,
                0xbb => pkt[9] >> 4,
                _ => return Err(()),
            };
            self.spf = 40 << (ratebits & 3);
        }
        if self.spf == 0 {
            return Ok(Vec::new());
        }
        let anchor = *self.anchor.get_or_insert(pts);
        let input_timing = u16::from_be_bytes([pkt[2], pkt[3]]);
        let mut padding = 0usize;
        if self.prev_size > 0 {
            let delta_bytes =
                usize::from(input_timing.wrapping_sub(self.prev_time)) * 2560 / self.spf;
            padding = match delta_bytes.checked_sub(self.prev_size) {
                Some(p) if p < MAT_FRAME / 2 => p,
                _ => 0,
            };
        }
        let mut total = pkt.len();
        let mut next = MAT_CODES
            .iter()
            .position(|c| self.filled <= c.0)
            .ok_or(())?;
        let mut data = pkt;
        let before = self.stream.done;
        while padding > 0 || !data.is_empty() || MAT_CODES[next].0 == self.filled {
            if MAT_CODES[next].0 == self.filled {
                let code = MAT_CODES[next].1;
                self.buf[self.filled..self.filled + code.len()].copy_from_slice(code);
                self.filled += code.len();
                let mut code_left = code.len();
                next += 1;
                if next == MAT_CODES.len() {
                    next = 0;
                    self.stream
                        .bytes(&[0xf8, 0x72, 0x4e, 0x1f, 0x00, 0x16, 0xef, 0xf0]);
                    let frame = std::mem::take(&mut self.buf);
                    self.stream.bytes(&frame);
                    self.buf = frame;
                    self.stream.bytes(&[0; MAT_PKT - 8 - MAT_FRAME]);
                    self.filled = 0;
                    code_left += MAT_PKT - MAT_FRAME;
                }
                if padding > 0 {
                    let c = padding.min(code_left);
                    padding -= c;
                    code_left -= c;
                }
                total += code_left;
            }
            if padding > 0 {
                let n = (MAT_CODES[next].0 - self.filled).min(padding);
                self.buf[self.filled..self.filled + n].fill(0);
                self.filled += n;
                padding -= n;
                if padding > 0 {
                    continue;
                }
            }
            if !data.is_empty() {
                let n = (MAT_CODES[next].0 - self.filled).min(data.len());
                self.buf[self.filled..self.filled + n].copy_from_slice(&data[..n]);
                self.filled += n;
                data = &data[n..];
            }
        }
        self.prev_size = total;
        self.prev_time = input_timing;
        Ok(std::mem::take(&mut self.stream.ready)
            .into_iter()
            .enumerate()
            .map(|(i, chunk)| (anchor.saturating_add((before + i) as i64 * FRAME_NS), chunk))
            .collect())
    }
}

pub(crate) fn dts_iec61937(core: &[u8]) -> Option<Vec<u8>> {
    if core.len() < 9 || core[..4] != [0x7f, 0xfe, 0x80, 0x01] || (core[8] >> 2) & 0x0f != 13 {
        return None;
    }
    let blocks = ((usize::from(core[4]) << 8 | usize::from(core[5])) >> 2 & 0x7f) + 1;
    let kind: u16 = match blocks {
        16 => 0x0b,
        32 => 0x0c,
        64 => 0x0d,
        _ => return None,
    };
    let period = blocks << 7;
    let len = core.len();
    if len + (len & 1) > period - 8 {
        return None;
    }
    let mut out = vec![0u8; period];
    out[..2].copy_from_slice(&0xf872u16.to_le_bytes());
    out[2..4].copy_from_slice(&0x4e1fu16.to_le_bytes());
    out[4..6].copy_from_slice(&kind.to_le_bytes());
    out[6..8].copy_from_slice(&(((len + 1) & !1) as u16 * 8).to_le_bytes());
    for (i, pair) in core.chunks(2).enumerate() {
        out[8 + 2 * i] = pair.get(1).copied().unwrap_or(0);
        out[9 + 2 * i] = pair[0];
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gates_by_format_output_and_the_lease() {
        assert_eq!(
            choose("dts", false, false, "external_arc", true),
            Mode::Standard
        );
        assert_eq!(
            choose("dts", true, true, "external_arc_sound_alive", false),
            Mode::DtsCore
        );
        assert_eq!(
            choose("dts", true, true, "external_optical", true),
            Mode::DtsCore
        );
        assert_eq!(
            choose("dts", true, true, "tv_speaker", true),
            Mode::Standard
        );
        assert_eq!(
            choose("dts", false, true, "external_arc_sound_alive", true),
            Mode::HbrDts
        );
        assert_eq!(
            choose("truehd", true, true, "external_arc_sound_mode_sync", true),
            Mode::HbrTrueHd
        );
        assert_eq!(
            choose("truehd", true, true, "external_arc", false),
            Mode::Standard
        );
        assert_eq!(
            choose("truehd", true, true, "external_optical", true),
            Mode::Standard
        );
        assert_eq!(
            choose("ac3", true, true, "external_arc", true),
            Mode::Standard
        );
    }

    #[test]
    fn declares_only_the_audio_the_receiver_route_will_feed() {
        let base: serde_json::Value = serde_json::from_str(crate::PAYLOAD_AV).unwrap();
        for hbr in [false, true] {
            let payload = receiver_payload(base.clone(), hbr).unwrap();
            let payload: serde_json::Value = serde_json::from_slice(payload.to_bytes()).unwrap();
            let contents = &payload["args"][0]["option"]["externalStreamingInfo"]["contents"];
            assert_eq!(contents["codec"]["video"], "H264");
            assert_eq!(
                contents["codec"]["audio"],
                if hbr { "AC3 PLUS" } else { "PCM" }
            );
            assert_eq!(contents.get("pcmInfo").is_none(), hbr);
        }
    }

    #[test]
    fn mat_stream_matches_ffmpeg() {
        // FFmpeg 9.1: anullsrc=r=48000:cl=stereo, 0.11 s, truehd encoder.
        // Reference: -c copy -f spdif -spdif_flags be, first three DD+ carrier chunks.
        let mut input =
            include_bytes!("../../../tests/fixtures/receiver-truehd-silence.thd").as_slice();
        let mut packer = Mat::default();
        let mut pts = 0;
        let mut times = Vec::new();
        let mut hash = 0xcbf29ce484222325_u64;
        while !input.is_empty() {
            let size = usize::from(u16::from_be_bytes([input[0], input[1]]) & 0xfff) * 2;
            let (packet, rest) = input.split_at(size);
            input = rest;
            for (timestamp, chunk) in packer.au(packet, pts).unwrap() {
                times.push(timestamp);
                assert_eq!(chunk.len(), CARRIER_BYTES);
                for byte in chunk {
                    hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
                }
            }
            pts += 833_333;
        }
        assert_eq!(times, [0, 32_000_000, 64_000_000]);
        assert_eq!(hash, 0x1504f63f52c61c3e);
    }

    #[test]
    fn packs_a_dts_core_and_three_hbr_frames() {
        let frame = include_bytes!("../../../tests/fixtures/dts-core-frame.dts");
        let core = dts_iec61937(frame).unwrap();
        assert_eq!(&core[..6], &[0x72, 0xf8, 0x1f, 0x4e, 0x0b, 0]);
        assert_eq!(&core[8..12], &[0xfe, 0x7f, 1, 0x80]);
        assert_eq!(core.len(), 2048);
        let mut packer = DtsHd::default();
        assert!(packer.push(frame, frame, 0).unwrap().is_none());
        assert!(packer.push(frame, frame, 11_000_000).unwrap().is_none());
        let (pts, chunk) = packer.push(frame, frame, 21_000_000).unwrap().unwrap();
        assert_eq!(pts, 0);
        assert_eq!(chunk.len(), CARRIER_BYTES);
        for burst in chunk.chunks_exact(DTS_HBR_PERIOD) {
            assert_eq!(&burst[..6], &[0xf8, 0x72, 0x4e, 0x1f, 4, 0x11]);
            assert_eq!(&burst[20..20 + frame.len()], frame);
        }
    }
}
