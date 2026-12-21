//! Reads MP4 recordings and writes fragmented MP4 for HLS.
//!
//! In the container nginx-vod-module serves recordings as HLS with fMP4
//! segments. This module provides the parts of it MyNVR uses: reading the
//! sample tables of the MP4 files MyNVR records, and writing fMP4 init and
//! media segments from a time range of those samples. Samples are copied,
//! never decoded or re-encoded. Audio that a recording lacks can be replaced
//! with frames of silence.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};

use crate::files::open_shared;

// ISO/IEC 14496-12 sample flags
/// depends on no other sample
pub const SAMPLE_FLAGS_SYNC: u32 = 0x0200_0000;
/// depends on others, not a sync sample
pub const SAMPLE_FLAGS_NON_SYNC: u32 = 0x0101_0000;

const UNITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

/// trun flags: data offset, then per sample duration, size, flags and
/// composition time offset
const TRUN_FLAGS: u32 = 0x000001 | 0x000100 | 0x000200 | 0x000400 | 0x000800;

/// The MPEG-4 audio object type of AAC LC
pub const AAC_LC: u32 = 2;
/// The sample rates of the sampling frequency indexes of an
/// AudioSpecificConfig (ISO/IEC 14496-3)
const AAC_SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// A frame of silence in AAC LC for one and for two channels: a single
/// channel or channel pair element whose bands all use the zero codebook,
/// then the end element
fn aac_silence(channels: u32) -> Option<&'static [u8]> {
    match channels {
        1 => Some(&[0x00, 0xC8, 0x00, 0x80, 0x23, 0x80]),
        2 => Some(&[0x21, 0x00, 0x49, 0x90, 0x02, 0x19, 0x00, 0x23, 0x80]),
        _ => None,
    }
}

#[derive(Debug)]
pub enum Mp4Error {
    Io(io::Error),
    Invalid(String),
}

impl fmt::Display for Mp4Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mp4Error::Io(e) => write!(f, "{e}"),
            Mp4Error::Invalid(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Mp4Error {}

impl From<io::Error> for Mp4Error {
    fn from(e: io::Error) -> Self {
        Mp4Error::Io(e)
    }
}

fn invalid(message: impl Into<String>) -> Mp4Error {
    Mp4Error::Invalid(message.into())
}

pub type Result<T> = std::result::Result<T, Mp4Error>;

/// The parts of an AudioSpecificConfig needed to write silence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AacConfig {
    pub object_type: u32,
    pub sample_rate: u32,
    pub channels: u32,
    /// samples in each frame
    pub frame_length: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Video,
    Audio,
}

#[derive(Debug, Clone)]
pub struct Track {
    pub track_id: u32,
    pub kind: Kind,
    pub timescale: u32,
    pub language: u16,
    pub width: u32,
    pub height: u32,
    /// the complete stsd box, copied to the init segment
    pub stsd: Vec<u8>,
    /// RFC 6381 codec string for the HLS playlist
    pub codec: String,
    pub dts: Vec<i64>,
    pub durations: Vec<i64>,
    /// composition time offsets
    pub cts: Vec<i64>,
    pub sizes: Vec<u32>,
    pub offsets: Vec<u64>,
    pub sync: Vec<bool>,
    /// for AAC audio
    pub aac: Option<AacConfig>,
}

impl Track {
    pub fn sample_count(&self) -> usize {
        self.sizes.len()
    }

    pub fn pts(&self, index: usize) -> i64 {
        self.dts[index] + self.cts[index]
    }

    pub fn duration(&self) -> i64 {
        match (self.dts.first(), self.dts.last(), self.durations.last()) {
            (Some(first), Some(last), Some(duration)) => last + duration - first,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Movie {
    pub path: String,
    pub tracks: Vec<Track>,
}

impl Movie {
    pub fn video(&self) -> Option<&Track> {
        self.tracks.iter().find(|t| t.kind == Kind::Video)
    }

    pub fn audio(&self) -> Option<&Track> {
        self.tracks.iter().find(|t| t.kind == Kind::Audio)
    }

    /// The tracks that are served: the first video and audio tracks.
    pub fn media_tracks(&self) -> Vec<&Track> {
        self.video().into_iter().chain(self.audio()).collect()
    }
}

// reading

fn u8_at(data: &[u8], pos: usize) -> Result<u8> {
    data.get(pos)
        .copied()
        .ok_or_else(|| invalid("truncated box"))
}

fn u16_at(data: &[u8], pos: usize) -> Result<u16> {
    Ok(u16::from_be_bytes(bytes_at(data, pos)?))
}

fn u32_at(data: &[u8], pos: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(bytes_at(data, pos)?))
}

fn i32_at(data: &[u8], pos: usize) -> Result<i32> {
    Ok(i32::from_be_bytes(bytes_at(data, pos)?))
}

fn u64_at(data: &[u8], pos: usize) -> Result<u64> {
    Ok(u64::from_be_bytes(bytes_at(data, pos)?))
}

fn bytes_at<const N: usize>(data: &[u8], pos: usize) -> Result<[u8; N]> {
    data.get(pos..pos + N)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| invalid("truncated box"))
}

/// A box: its type, where it starts, where its payload starts and its end.
#[derive(Debug, Clone, Copy)]
struct BoxPos {
    kind: [u8; 4],
    start: usize,
    payload: usize,
    end: usize,
}

/// The child boxes between start and end.
fn boxes(data: &[u8], start: usize, end: usize) -> Result<Vec<BoxPos>> {
    let mut result = Vec::new();
    let mut pos = start;

    while pos + 8 <= end {
        let mut size = u32_at(data, pos)? as u64;
        let kind: [u8; 4] = bytes_at(data, pos + 4)?;
        let mut header = 8u64;

        if size == 1 {
            if pos + 16 > end {
                return Err(invalid("truncated box header"));
            }

            size = u64_at(data, pos + 8)?;
            header = 16;
        } else if size == 0 {
            size = (end - pos) as u64;
        }

        if size < header || pos as u64 + size > end as u64 {
            return Err(invalid(format!(
                "invalid {:?} box",
                String::from_utf8_lossy(&kind)
            )));
        }

        result.push(BoxPos {
            kind,
            start: pos,
            payload: pos + header as usize,
            end: pos + size as usize,
        });
        pos += size as usize;
    }

    Ok(result)
}

/// Find a nested box.
fn find(data: &[u8], start: usize, end: usize, path: &[&[u8; 4]]) -> Result<BoxPos> {
    let mut current = BoxPos {
        kind: *b"root",
        start,
        payload: start,
        end,
    };

    for kind in path {
        current = boxes(data, current.payload, current.end)?
            .into_iter()
            .find(|b| &b.kind == *kind)
            .ok_or_else(|| invalid(format!("missing {:?} box", String::from_utf8_lossy(*kind))))?;
    }

    Ok(current)
}

fn find_optional(data: &[u8], start: usize, end: usize, kind: &[u8; 4]) -> Option<BoxPos> {
    find(data, start, end, &[kind]).ok()
}

/// Read the moov box of an MP4 file without reading the media data.
pub fn read_moov(path: &str) -> Result<Vec<u8>> {
    let mut file = open_shared(path)?;
    let file_size = file.seek(SeekFrom::End(0))?;
    let mut pos = 0u64;

    while pos + 8 <= file_size {
        file.seek(SeekFrom::Start(pos))?;
        let mut header = [0u8; 16];
        let read = read_up_to(&mut file, &mut header)?;

        if read < 8 {
            break;
        }

        let mut size = u32::from_be_bytes(header[0..4].try_into().unwrap()) as u64;
        let kind = &header[4..8];
        let mut header_size = 8u64;

        if size == 1 {
            if read < 16 {
                break;
            }

            size = u64::from_be_bytes(header[8..16].try_into().unwrap());
            header_size = 16;
        } else if size == 0 {
            size = file_size - pos;
        }

        if size < header_size {
            return Err(invalid(format!(
                "invalid {:?} box in {path}",
                String::from_utf8_lossy(kind)
            )));
        }

        if kind == b"moov" {
            let length = (size - header_size) as usize;
            file.seek(SeekFrom::Start(pos + header_size))?;
            let mut data = vec![0u8; length];

            if read_up_to(&mut file, &mut data)? != length {
                return Err(invalid(format!("truncated moov box in {path}")));
            }

            return Ok(data);
        }

        pos += size;
    }

    Err(invalid(format!("no moov box in {path}")))
}

fn read_up_to(file: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;

    while total < buffer.len() {
        match file.read(&mut buffer[total..])? {
            0 => break,
            n => total += n,
        }
    }

    Ok(total)
}

/// Read an MPEG-4 descriptor header, returning (tag, payload, end).
fn read_descriptor(data: &[u8], mut pos: usize) -> Result<(u8, usize, usize)> {
    let tag = u8_at(data, pos)?;
    pos += 1;
    let mut length = 0usize;

    for _ in 0..4 {
        let byte = u8_at(data, pos)?;
        pos += 1;
        length = (length << 7) | (byte & 0x7F) as usize;

        if byte & 0x80 == 0 {
            break;
        }
    }

    Ok((tag, pos, pos + length))
}

/// Where the DecoderConfigDescriptor of an esds box payload starts.
fn decoder_config(esds: &[u8]) -> Result<Option<usize>> {
    let (tag, mut pos, _) = read_descriptor(esds, 4)?;

    if tag != 0x03 {
        return Ok(None);
    }

    let flags = u8_at(esds, pos + 2)?;
    pos += 3;

    if flags & 0x80 != 0 {
        pos += 2;
    }

    if flags & 0x40 != 0 {
        pos += 1 + u8_at(esds, pos)? as usize;
    }

    if flags & 0x20 != 0 {
        pos += 2;
    }

    let (tag, pos, _) = read_descriptor(esds, pos)?;
    Ok((tag == 0x04).then_some(pos))
}

/// The DecoderSpecificInfo after the DecoderConfigDescriptor at config. For
/// MPEG-4 audio this is the AudioSpecificConfig.
fn decoder_specific_info(esds: &[u8], config: usize) -> Result<&[u8]> {
    let (tag, pos, end) = read_descriptor(esds, config + 13)?;

    if tag != 0x05 {
        return Ok(&[]);
    }

    esds.get(pos..end)
        .ok_or_else(|| invalid("truncated descriptor"))
}

/// The codec string of an esds box payload.
fn aac_codec(esds: &[u8]) -> String {
    let codec = || -> Result<String> {
        let Some(config) = decoder_config(esds)? else {
            return Ok("mp4a.40.2".into());
        };
        let object_type = u8_at(esds, config)?;

        if object_type != 0x40 {
            return Ok(format!("mp4a.{object_type:02x}"));
        }

        let info = decoder_specific_info(esds, config)?;

        if info.is_empty() {
            return Ok("mp4a.40.2".into());
        }

        let mut audio_object_type = (info[0] >> 3) as u32;

        if audio_object_type == 31 && info.len() > 1 {
            audio_object_type = 32 + ((((info[0] & 0x07) as u32) << 3) | (info[1] >> 5) as u32);
        }

        Ok(format!("mp4a.40.{audio_object_type}"))
    };

    codec().unwrap_or_else(|_| "mp4a.40.2".into())
}

/// Reads bits from the start of a byte string.
struct Bits<'a> {
    data: &'a [u8],
    position: usize,
}

impl Bits<'_> {
    fn read(&mut self, bits: usize) -> Option<u32> {
        let mut value = 0u32;

        for _ in 0..bits {
            let byte = *self.data.get(self.position / 8)?;
            let bit = (byte >> (7 - self.position % 8)) & 1;
            value = (value << 1) | bit as u32;
            self.position += 1;
        }

        Some(value)
    }
}

/// The AAC config of an esds box payload, None for other audio.
fn aac_config(esds: &[u8]) -> Option<AacConfig> {
    let config = decoder_config(esds).ok()??;

    if u8_at(esds, config).ok()? != 0x40 {
        return None;
    }

    let info = decoder_specific_info(esds, config).ok()?;
    let mut bits = Bits {
        data: info,
        position: 0,
    };
    let mut object_type = bits.read(5)?;

    if object_type == 31 {
        object_type = 32 + bits.read(6)?;
    }

    let index = bits.read(4)?;
    let sample_rate = if index == 15 {
        bits.read(24)?
    } else {
        *AAC_SAMPLE_RATES.get(index as usize)?
    };
    let channels = bits.read(4)?;
    // the frameLengthFlag of the GASpecificConfig that follows for AAC LC
    let frame_length = if object_type == AAC_LC && bits.read(1)? == 1 {
        960
    } else {
        1024
    };

    Some(AacConfig {
        object_type,
        sample_rate,
        channels,
        frame_length,
    })
}

/// The codec string of an hvcC box payload (ISO/IEC 14496-15 E.3).
fn hevc_codec(fourcc: &str, config: &[u8]) -> String {
    if config.len() < 13 {
        return fourcc.to_string();
    }

    let profile_space = (config[1] >> 6) as usize;
    let tier = (config[1] >> 5) & 1;
    let profile_idc = config[1] & 0x1F;
    let compatibility = u32::from_be_bytes(config[2..6].try_into().unwrap()).reverse_bits();
    let mut constraints = &config[6..12];

    while let [rest @ .., 0] = constraints {
        constraints = rest;
    }

    let level = config[12];
    let mut codec = format!(
        "{fourcc}.{}{profile_idc}.{compatibility:X}.{}{level}",
        ["", "A", "B", "C"][profile_space],
        if tier == 1 { "H" } else { "L" },
    );

    for byte in constraints {
        codec += &format!(".{byte:X}");
    }

    codec
}

/// The format of the first sample entry of an stsd box and its child boxes
/// by type.
/// The payloads of the child boxes of a sample entry, by type
type Children = Vec<([u8; 4], Vec<u8>)>;

fn sample_entry(stsd: &[u8], kind: Kind) -> Result<(String, Children)> {
    // stsd box header, version and flags, entry count
    let entry = boxes(stsd, 16, stsd.len())?
        .into_iter()
        .next()
        .ok_or_else(|| invalid("empty stsd box"))?;
    // fields of a visual or an audio sample entry before its child boxes
    let children_start = entry.payload + if kind == Kind::Video { 78 } else { 28 };
    let mut children: Children = Vec::new();

    if let Ok(found) = boxes(stsd, children_start, entry.end) {
        for child in found {
            if !children.iter().any(|(k, _)| *k == child.kind) {
                children.push((child.kind, stsd[child.payload..child.end].to_vec()));
            }
        }
    }

    Ok((entry.kind.iter().map(|b| *b as char).collect(), children))
}

fn child<'a>(children: &'a [([u8; 4], Vec<u8>)], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children
        .iter()
        .find(|(k, _)| k == kind)
        .map(|(_, v)| v.as_slice())
}

/// The codec string of a sample entry from its format and boxes.
fn codec_string(fourcc: &str, children: &[([u8; 4], Vec<u8>)]) -> String {
    match fourcc {
        "avc1" | "avc3" => match child(children, b"avcC") {
            Some(avcc) if avcc.len() >= 4 => {
                format!("{fourcc}.{:02x}{:02x}{:02x}", avcc[1], avcc[2], avcc[3])
            }
            _ => fourcc.to_string(),
        },
        "hvc1" | "hev1" => match child(children, b"hvcC") {
            Some(hvcc) if !hvcc.is_empty() => hevc_codec(fourcc, hvcc),
            _ => fourcc.to_string(),
        },
        "mp4a" => match child(children, b"esds") {
            Some(esds) if !esds.is_empty() => aac_codec(esds),
            _ => "mp4a.40.2".to_string(),
        },
        "Opus" => "opus".into(),
        "fLaC" => "flac".into(),
        "mp4v" => "mp4v.20".into(),
        other => other.to_string(),
    }
}

fn parse_trak(data: &[u8], start: usize, end: usize) -> Result<Option<Track>> {
    let tkhd = find(data, start, end, &[b"tkhd"])?;
    let version = u8_at(data, tkhd.payload)?;
    let track_id = u32_at(data, tkhd.payload + if version == 1 { 20 } else { 12 })?;
    let width = u32_at(data, tkhd.end - 8)?;
    let height = u32_at(data, tkhd.end - 4)?;

    let mdia = find(data, start, end, &[b"mdia"])?;
    let mdhd = find(data, mdia.payload, mdia.end, &[b"mdhd"])?;
    let (timescale, language) = if u8_at(data, mdhd.payload)? == 1 {
        (
            u32_at(data, mdhd.payload + 20)?,
            u16_at(data, mdhd.payload + 32)?,
        )
    } else {
        (
            u32_at(data, mdhd.payload + 12)?,
            u16_at(data, mdhd.payload + 20)?,
        )
    };

    let hdlr = find(data, mdia.payload, mdia.end, &[b"hdlr"])?;
    let kind = match data.get(hdlr.payload + 8..hdlr.payload + 12) {
        Some(b"vide") => Kind::Video,
        Some(b"soun") => Kind::Audio,
        _ => return Ok(None),
    };

    if timescale == 0 {
        return Ok(None);
    }

    let stbl = find(data, mdia.payload, mdia.end, &[b"minf", b"stbl"])?;
    let stsd_box = find(data, stbl.payload, stbl.end, &[b"stsd"])?;
    let stsd = data[stsd_box.start..stsd_box.end].to_vec();
    let (fourcc, children) = sample_entry(&stsd, kind)?;
    let aac = match (kind, fourcc.as_str(), child(&children, b"esds")) {
        (Kind::Audio, "mp4a", Some(esds)) if !esds.is_empty() => aac_config(esds),
        _ => None,
    };

    // decoding times
    let stts = find(data, stbl.payload, stbl.end, &[b"stts"])?;
    let count = u32_at(data, stts.payload + 4)? as usize;
    let mut durations: Vec<i64> = Vec::new();

    for i in 0..count {
        let sample_count = u32_at(data, stts.payload + 8 + i * 8)? as usize;
        let delta = u32_at(data, stts.payload + 12 + i * 8)? as i64;

        if durations.len() + sample_count > 50_000_000 {
            return Err(invalid("too many samples"));
        }

        durations.extend(std::iter::repeat_n(delta, sample_count));
    }

    // sample sizes
    let stsz = find(data, stbl.payload, stbl.end, &[b"stsz"])?;
    let sample_size = u32_at(data, stsz.payload + 4)?;
    let sample_count = u32_at(data, stsz.payload + 8)? as usize;
    let sizes: Vec<u32> = if sample_size != 0 {
        if sample_count > 50_000_000 {
            return Err(invalid("too many samples"));
        }
        vec![sample_size; sample_count]
    } else {
        (0..sample_count)
            .map(|i| u32_at(data, stsz.payload + 12 + i * 4))
            .collect::<Result<_>>()?
    };

    if durations.len() < sample_count {
        return Err(invalid("stts does not cover all samples"));
    }

    durations.truncate(sample_count);
    let mut dts = Vec::with_capacity(sample_count);
    let mut time = 0i64;

    for duration in &durations {
        dts.push(time);
        time += duration;
    }

    // composition offsets
    let mut cts = vec![0i64; sample_count];

    if let Some(ctts) = find_optional(data, stbl.payload, stbl.end, b"ctts") {
        let count = u32_at(data, ctts.payload + 4)? as usize;
        let mut index = 0;

        'runs: for i in 0..count {
            let run = u32_at(data, ctts.payload + 8 + i * 8)?;
            let offset = i32_at(data, ctts.payload + 12 + i * 8)? as i64;

            for _ in 0..run {
                if index >= sample_count {
                    break 'runs;
                }

                cts[index] = offset;
                index += 1;
            }
        }
    }

    // sync samples, all samples are sync samples without an stss box
    let sync = match find_optional(data, stbl.payload, stbl.end, b"stss") {
        None => vec![true; sample_count],
        Some(stss) => {
            let mut sync = vec![false; sample_count];
            let count = u32_at(data, stss.payload + 4)? as usize;

            for i in 0..count {
                let number = u32_at(data, stss.payload + 8 + i * 4)? as usize;

                if 0 < number && number <= sample_count {
                    sync[number - 1] = true;
                }
            }

            sync
        }
    };

    // sample offsets from the chunk offsets and the samples per chunk
    let chunk_offsets: Vec<u64> = match find_optional(data, stbl.payload, stbl.end, b"stco") {
        Some(stco) => {
            let count = u32_at(data, stco.payload + 4)? as usize;
            (0..count)
                .map(|i| u32_at(data, stco.payload + 8 + i * 4).map(u64::from))
                .collect::<Result<_>>()?
        }
        None => {
            let co64 = find(data, stbl.payload, stbl.end, &[b"co64"])?;
            let count = u32_at(data, co64.payload + 4)? as usize;
            (0..count)
                .map(|i| u64_at(data, co64.payload + 8 + i * 8))
                .collect::<Result<_>>()?
        }
    };

    let stsc = find(data, stbl.payload, stbl.end, &[b"stsc"])?;
    let count = u32_at(data, stsc.payload + 4)? as usize;
    let runs: Vec<(usize, usize)> = (0..count)
        .map(|i| {
            Ok((
                u32_at(data, stsc.payload + 8 + i * 12)? as usize,
                u32_at(data, stsc.payload + 12 + i * 12)? as usize,
            ))
        })
        .collect::<Result<_>>()?;
    let mut offsets = Vec::with_capacity(sample_count);
    let mut sample = 0;

    for (i, (first_chunk, samples_per_chunk)) in runs.iter().enumerate() {
        let last_chunk = match runs.get(i + 1) {
            Some((next, _)) => next.saturating_sub(1),
            None => chunk_offsets.len(),
        };

        for chunk in *first_chunk..=last_chunk {
            let Some(offset) = chunk.checked_sub(1).and_then(|c| chunk_offsets.get(c)) else {
                break;
            };
            let mut offset = *offset;

            for _ in 0..*samples_per_chunk {
                if sample >= sample_count {
                    break;
                }

                offsets.push(offset);
                offset += sizes[sample] as u64;
                sample += 1;
            }
        }
    }

    if offsets.len() != sample_count {
        return Err(invalid("chunk tables do not cover all samples"));
    }

    Ok(Some(Track {
        track_id,
        kind,
        timescale,
        language,
        width: width >> 16,
        height: height >> 16,
        codec: codec_string(&fourcc, &children),
        stsd,
        dts,
        durations,
        cts,
        sizes,
        offsets,
        sync,
        aac,
    }))
}

/// Read the tracks and sample tables of an MP4 file.
pub fn read_movie(path: &str) -> Result<Movie> {
    let moov = read_moov(path)?;
    let mut tracks = Vec::new();

    let parsed = (|| -> Result<()> {
        for b in boxes(&moov, 0, moov.len())? {
            if &b.kind == b"trak"
                && let Some(track) = parse_trak(&moov, b.payload, b.end)?
                && track.sample_count() > 0
            {
                tracks.push(track);
            }
        }

        Ok(())
    })();

    if let Err(e) = parsed {
        return Err(invalid(format!("invalid sample tables in {path}: {e}")));
    }

    if tracks.is_empty() {
        return Err(invalid(format!("no audio or video in {path}")));
    }

    Ok(Movie {
        path: path.to_string(),
        tracks,
    })
}

// writing

fn mp4_box(kind: &[u8; 4], payload: &[&[u8]]) -> Vec<u8> {
    let size: usize = 8 + payload.iter().map(|p| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(&(size as u32).to_be_bytes());
    out.extend_from_slice(kind);

    for part in payload {
        out.extend_from_slice(part);
    }

    out
}

fn full_box(kind: &[u8; 4], version: u8, flags: u32, payload: &[&[u8]]) -> Vec<u8> {
    let header = (((version as u32) << 24) | flags).to_be_bytes();
    let mut parts: Vec<&[u8]> = vec![&header];
    parts.extend_from_slice(payload);
    mp4_box(kind, &parts)
}

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

fn trak(track: &Track) -> Vec<u8> {
    let audio = track.kind == Kind::Audio;
    let mut tkhd_fields = be32(&[0, 0, track.track_id, 0, 0]);
    tkhd_fields.extend_from_slice(&[0u8; 8]);
    // layer, alternate group, volume, reserved
    tkhd_fields.extend_from_slice(&0u16.to_be_bytes());
    tkhd_fields.extend_from_slice(&0u16.to_be_bytes());
    tkhd_fields.extend_from_slice(&(if audio { 0x0100u16 } else { 0 }).to_be_bytes());
    tkhd_fields.extend_from_slice(&0u16.to_be_bytes());
    tkhd_fields.extend(be32(&UNITY_MATRIX));
    tkhd_fields.extend(be32(&[track.width << 16, track.height << 16]));
    // enabled, in movie
    let tkhd = full_box(b"tkhd", 0, 3, &[&tkhd_fields]);

    let mut mdhd_fields = be32(&[0, 0, track.timescale, 0]);
    mdhd_fields.extend_from_slice(&track.language.to_be_bytes());
    mdhd_fields.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = full_box(b"mdhd", 0, 0, &[&mdhd_fields]);

    let (handler, name): (&[u8; 4], &[u8]) = if audio {
        (b"soun", b"SoundHandler\0")
    } else {
        (b"vide", b"VideoHandler\0")
    };
    let hdlr = full_box(b"hdlr", 0, 0, &[&[0u8; 4], handler, &[0u8; 12], name]);
    let media_header = if audio {
        full_box(b"smhd", 0, 0, &[&[0u8; 4]])
    } else {
        full_box(b"vmhd", 0, 1, &[&[0u8; 8]])
    };
    let url = full_box(b"url ", 0, 1, &[]);
    let dref = full_box(b"dref", 0, 0, &[&1u32.to_be_bytes(), &url]);
    let dinf = mp4_box(b"dinf", &[&dref]);
    let stbl = mp4_box(
        b"stbl",
        &[
            &track.stsd,
            &full_box(b"stts", 0, 0, &[&[0u8; 4]]),
            &full_box(b"stsc", 0, 0, &[&[0u8; 4]]),
            &full_box(b"stsz", 0, 0, &[&[0u8; 8]]),
            &full_box(b"stco", 0, 0, &[&[0u8; 4]]),
        ],
    );
    let minf = mp4_box(b"minf", &[&media_header, &dinf, &stbl]);
    let mdia = mp4_box(b"mdia", &[&mdhd, &hdlr, &minf]);
    mp4_box(b"trak", &[&tkhd, &mdia])
}

/// The fMP4 initialization segment for the tracks.
pub fn init_segment(tracks: &[&Track]) -> Vec<u8> {
    let ftyp = mp4_box(b"ftyp", &[b"iso5", &512u32.to_be_bytes(), b"iso5iso6mp41"]);
    let mut mvhd_fields = be32(&[0, 0, 1000, 0]);
    mvhd_fields.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_fields.extend_from_slice(&0x0100u16.to_be_bytes());
    mvhd_fields.extend_from_slice(&[0u8; 10]);
    mvhd_fields.extend(be32(&UNITY_MATRIX));
    mvhd_fields.extend_from_slice(&[0u8; 24]);
    let next_track = tracks.iter().map(|t| t.track_id).max().unwrap_or(0) + 1;
    mvhd_fields.extend_from_slice(&next_track.to_be_bytes());
    let mvhd = full_box(b"mvhd", 0, 0, &[&mvhd_fields]);
    let trexes: Vec<Vec<u8>> = tracks
        .iter()
        .map(|t| full_box(b"trex", 0, 0, &[&be32(&[t.track_id, 1, 0, 0, 0])]))
        .collect();
    let trex_parts: Vec<&[u8]> = trexes.iter().map(Vec::as_slice).collect();
    let mvex = mp4_box(b"mvex", &trex_parts);
    let traks: Vec<Vec<u8>> = tracks.iter().map(|t| trak(t)).collect();
    let mut moov_parts: Vec<&[u8]> = vec![&mvhd];
    moov_parts.extend(traks.iter().map(Vec::as_slice));
    moov_parts.push(&mvex);
    let mut out = ftyp;
    out.extend(mp4_box(b"moov", &moov_parts));
    out
}

/// The samples of one track in a media segment, in output timing.
#[derive(Debug, Clone, PartialEq)]
pub struct Fragment {
    pub track_id: u32,
    pub base_time: i64,
    pub durations: Vec<i64>,
    pub cts: Vec<i64>,
    pub flags: Vec<u32>,
    pub sizes: Vec<u32>,
    /// where the samples are in the source file
    pub offsets: Vec<u64>,
    /// the samples themselves, when they are not in the source file
    pub data: Option<Vec<u8>>,
}

fn rescale(value: i64, source: u32, target: u32) -> i64 {
    if source == target {
        return value;
    }

    let (source, target) = (source as i128, target as i128);
    ((value as i128 * target + source / 2).div_euclid(source)) as i64
}

fn round(value: f64) -> i64 {
    // Python's round, half to even, matters little here but keeps parity
    let rounded = value.round();

    if (value - value.trunc()).abs() == 0.5 && rounded as i64 % 2 != 0 {
        (rounded - value.signum()) as i64
    } else {
        rounded as i64
    }
}

/// Select the samples presented in a time window of a source track.
///
/// The window starts at window_start seconds of the source media and lasts
/// duration seconds. Video starts at the last sync sample at or before the
/// window start, and the window is moved to start there. Output times are in
/// the timescale of the target track, the one in the init segment, starting
/// at base_seconds so that segments line up with the playlist.
///
/// Returns the fragment and the start of the window in seconds of the source.
pub fn select_fragment(
    source: &Track,
    target: &Track,
    window_start: f64,
    duration: f64,
    base_seconds: f64,
) -> Option<(Fragment, f64)> {
    let ts = source.timescale;
    let start = round(window_start * ts as f64);
    let count = source.sample_count();
    let video = source.kind == Kind::Video;
    let out_ts = target.timescale;
    let base = round(base_seconds * out_ts as f64);
    let (first, last, origin, end);

    if video {
        // a millisecond of tolerance for the rounding of the window start
        let tolerance = (ts as i64 / 1000).max(1);
        let mut f = 0;

        for i in 0..count {
            if source.pts(i) > start + tolerance {
                break;
            }

            if source.sync[i] {
                f = i;
            }
        }

        first = f;
        origin = source.pts(first);
        end = origin + round(duration * ts as f64);
        let mut l = first;

        for i in first..count {
            if source.pts(i) < end {
                l = i;
            }
        }

        last = l;
    } else {
        origin = start;
        end = origin + round(duration * ts as f64);
        // the frames that play during the window, including the one that
        // starts before it, so the audio of one segment reaches the next
        let mut indexes = (0..count).filter(|&i| {
            let pts = source.pts(i);
            // a frame from before the window must not start before the
            // timeline, as for the first segment
            pts < end
                && pts + source.durations[i] > origin
                && base + rescale(pts - origin, ts, out_ts) >= 0
        });
        first = indexes.next()?;
        last = indexes.next_back().unwrap_or(first);
    }

    let samples = first..=last;
    let (dts, cts, flags): (Vec<i64>, Vec<i64>, Vec<u32>) = if video {
        // the first sample is a sync sample presented at the base time
        let first_dts = source.dts[first];
        let first_cts = source.cts[first];
        (
            samples
                .clone()
                .map(|i| base + rescale(source.dts[i] - first_dts, ts, out_ts))
                .collect(),
            samples
                .clone()
                .map(|i| rescale(source.cts[i] - first_cts, ts, out_ts))
                .collect(),
            samples
                .clone()
                .map(|i| {
                    if source.sync[i] {
                        SAMPLE_FLAGS_SYNC
                    } else {
                        SAMPLE_FLAGS_NON_SYNC
                    }
                })
                .collect(),
        )
    } else {
        (
            samples
                .clone()
                .map(|i| base + rescale(source.dts[i] - origin, ts, out_ts))
                .collect(),
            samples
                .clone()
                .map(|i| rescale(source.cts[i], ts, out_ts))
                .collect(),
            vec![SAMPLE_FLAGS_SYNC; last - first + 1],
        )
    };

    if dts[0] < 0 {
        return None;
    }

    let mut durations: Vec<i64> = dts.windows(2).map(|w| w[1] - w[0]).collect();
    durations.push(rescale(source.durations[last], ts, out_ts).max(1));
    let mut dts = dts;

    if !video && dts[0] > base && dts[0] - base <= durations[0] {
        // the recording's audio starts a little after its video: start the
        // first frame at the window start and keep the others where they
        // are, so there is no gap before it
        durations[0] += dts[0] - base;
        dts[0] = base;
    }

    {
        // extend the last frame to the end of the window, so there is no gap
        // in what is buffered before the next segment; browsers play only
        // the time that both audio and video cover
        let end_time = base + rescale(end - origin, ts, out_ts);
        let last_index = durations.len() - 1;

        let missing = end_time - (dts[last_index] + durations[last_index]);

        // audio only by up to half a second or a frame: more is missing
        // audio, which the caller replaces with silence
        let audio_limit = (out_ts as i64 / 2).max(durations[last_index]);

        if missing > 0 && (video || missing <= audio_limit) {
            durations[last_index] = end_time - dts[last_index];
        }
    }

    Some((
        Fragment {
            track_id: target.track_id,
            base_time: dts[0],
            durations,
            cts,
            flags,
            sizes: source.sizes[first..=last].to_vec(),
            offsets: source.offsets[first..=last].to_vec(),
            data: None,
        },
        origin as f64 / ts as f64,
    ))
}

/// Frames of silence for a time window of an audio track.
///
/// The frames start at base_seconds and cover at least duration seconds, in
/// the timescale of the target track like the fragments of select_fragment.
/// Returns None for audio other than AAC LC with one or two channels.
pub fn silent_fragment(target: &Track, base_seconds: f64, duration: f64) -> Option<Fragment> {
    let config = target.aac?;

    if config.object_type != AAC_LC || config.sample_rate == 0 {
        return None;
    }

    let frame = aac_silence(config.channels)?;
    let ts = target.timescale as i64;
    let rate = config.sample_rate as i64;
    let start = round(base_seconds * ts as f64);
    let length = round(duration * ts as f64).max(1);
    // a frame lasts frame_length * ts / rate in the timescale; each frame time
    // is rounded from the start, so the rounding does not add up
    let step = config.frame_length as i64 * ts;
    let count = (length * rate + step - 1) / step;
    let times: Vec<i64> = (0..=count)
        .map(|i| start + (i * step + rate / 2) / rate)
        .collect();
    let count = count as usize;

    Some(Fragment {
        track_id: target.track_id,
        base_time: start,
        durations: times.windows(2).map(|w| w[1] - w[0]).collect(),
        cts: vec![0; count],
        flags: vec![SAMPLE_FLAGS_SYNC; count],
        sizes: vec![frame.len() as u32; count],
        offsets: Vec::new(),
        data: Some(frame.repeat(count)),
    })
}

/// An fMP4 media segment with the samples of the fragments.
///
/// Samples are read from the file at path, except those of fragments that
/// have their own data.
pub fn media_segment(path: &str, sequence: u32, fragments: &[Fragment]) -> Result<Vec<u8>> {
    let fragments: Vec<&Fragment> = fragments.iter().filter(|f| !f.sizes.is_empty()).collect();

    if fragments.is_empty() {
        return Err(invalid("no samples in segment"));
    }

    // the size of the moof box, to know the data offsets before writing it
    let moof_size: usize = 8
        + 16
        + fragments
            .iter()
            .map(|f| 8 + 16 + 20 + 20 + 16 * f.sizes.len())
            .sum::<usize>();
    let mut trafs = Vec::new();
    let mut data_offset = moof_size + 8;

    for fragment in &fragments {
        let mut samples = Vec::with_capacity(16 * fragment.sizes.len());

        for i in 0..fragment.sizes.len() {
            samples.extend_from_slice(&(fragment.durations[i] as u32).to_be_bytes());
            samples.extend_from_slice(&fragment.sizes[i].to_be_bytes());
            samples.extend_from_slice(&fragment.flags[i].to_be_bytes());
            samples.extend_from_slice(&(fragment.cts[i] as i32).to_be_bytes());
        }

        let mut trun_header = (fragment.sizes.len() as u32).to_be_bytes().to_vec();
        trun_header.extend_from_slice(&(data_offset as i32).to_be_bytes());
        trafs.push(mp4_box(
            b"traf",
            &[
                // default-base-is-moof, data offsets are relative to the moof
                &full_box(b"tfhd", 0, 0x020000, &[&fragment.track_id.to_be_bytes()]),
                &full_box(b"tfdt", 1, 0, &[&(fragment.base_time as u64).to_be_bytes()]),
                &full_box(b"trun", 1, TRUN_FLAGS, &[&trun_header, &samples]),
            ],
        ));
        data_offset += fragment.sizes.iter().map(|s| *s as usize).sum::<usize>();
    }

    let mfhd = full_box(b"mfhd", 0, 0, &[&sequence.to_be_bytes()]);
    let mut moof_parts: Vec<&[u8]> = vec![&mfhd];
    moof_parts.extend(trafs.iter().map(Vec::as_slice));
    let moof = mp4_box(b"moof", &moof_parts);

    if moof.len() != moof_size {
        return Err(invalid("unexpected moof size"));
    }

    // read the media data of the segment at once, the tracks are interleaved
    let stored: Vec<&&Fragment> = fragments.iter().filter(|f| f.data.is_none()).collect();
    let mut start = 0u64;
    let mut data = Vec::new();

    if !stored.is_empty() {
        start = stored
            .iter()
            .flat_map(|f| f.offsets.iter())
            .copied()
            .min()
            .unwrap_or(0);
        let end = stored
            .iter()
            .flat_map(|f| f.offsets.iter().zip(&f.sizes).map(|(o, s)| o + *s as u64))
            .max()
            .unwrap_or(start);
        let length = (end - start) as usize;
        let mut file = open_shared(path)?;
        file.seek(SeekFrom::Start(start))?;
        data = vec![0u8; length];

        if read_up_to(&mut file, &mut data)? != length {
            return Err(invalid(format!("truncated media data in {path}")));
        }
    }

    let payload_size: usize = fragments
        .iter()
        .map(|f| f.sizes.iter().map(|s| *s as usize).sum::<usize>())
        .sum();
    let mut out = Vec::with_capacity(moof.len() + 8 + payload_size);
    out.extend_from_slice(&moof);
    out.extend_from_slice(&((8 + payload_size) as u32).to_be_bytes());
    out.extend_from_slice(b"mdat");

    for fragment in &fragments {
        match &fragment.data {
            Some(own) => out.extend_from_slice(own),
            None => {
                for (offset, size) in fragment.offsets.iter().zip(&fragment.sizes) {
                    let from = (offset - start) as usize;
                    out.extend_from_slice(&data[from..from + *size as usize]);
                }
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A track with frames every 100ms at a timescale of 90000, a key frame
    /// every 10 frames, and a B-frame style composition offset.
    pub fn video_track(frames: usize) -> Track {
        Track {
            track_id: 1,
            kind: Kind::Video,
            timescale: 90000,
            language: 0x55c4,
            width: 800,
            height: 448,
            stsd: full_box(b"stsd", 0, 0, &[&0u32.to_be_bytes()]),
            codec: "avc1.64001f".into(),
            dts: (0..frames as i64).map(|i| i * 9000).collect(),
            durations: vec![9000; frames],
            cts: vec![9000; frames],
            sizes: vec![10; frames],
            offsets: (0..frames as u64).map(|i| 100 + i * 10).collect(),
            sync: (0..frames).map(|i| i % 10 == 0).collect(),
            aac: None,
        }
    }

    pub fn audio_track(frames: usize) -> Track {
        Track {
            track_id: 2,
            kind: Kind::Audio,
            timescale: 8000,
            language: 0x55c4,
            width: 0,
            height: 0,
            stsd: full_box(b"stsd", 0, 0, &[&0u32.to_be_bytes()]),
            codec: "mp4a.40.2".into(),
            dts: (0..frames as i64).map(|i| i * 1024).collect(),
            durations: vec![1024; frames],
            cts: vec![0; frames],
            sizes: vec![6; frames],
            offsets: (0..frames as u64).map(|i| 5000 + i * 6).collect(),
            sync: vec![true; frames],
            aac: Some(AacConfig {
                object_type: AAC_LC,
                sample_rate: 8000,
                channels: 1,
                frame_length: 1024,
            }),
        }
    }

    #[test]
    fn audio_covers_the_whole_window() {
        // frames of 128 ms, a window from 0.2 s to 1.2 s placed at 5 s
        let track = audio_track(40);
        let (fragment, _) = select_fragment(&track, &track, 0.2, 1.0, 5.0).unwrap();
        let end = fragment.base_time + fragment.durations.iter().sum::<i64>();
        // the frame at 0.128 s plays at the window start, 0.072 s early
        assert_eq!(fragment.base_time, 5 * 8000 - 576);
        assert!(end >= 6 * 8000, "{end}");
        // the first segment has no frame before the timeline, so the next
        // frame is stretched to start at 0
        let (first, _) = select_fragment(&track, &track, 0.05, 1.0, 0.0).unwrap();
        assert_eq!(first.base_time, 0);
    }

    #[test]
    fn video_starts_at_the_previous_key_frame() {
        let track = video_track(40);
        // 1.25s is frame 12, after the key frame at frame 10 (pts 1.1s)
        let (fragment, start) = select_fragment(&track, &track, 1.25, 1.0, 5.0).unwrap();
        assert!((start - 1.1).abs() < 1e-9, "{start}");
        assert_eq!(fragment.base_time, 5 * 90000);
        assert_eq!(fragment.flags[0], SAMPLE_FLAGS_SYNC);
        assert_eq!(fragment.flags[1], SAMPLE_FLAGS_NON_SYNC);
        assert_eq!(fragment.cts[0], 0);
        // frames 10 to 19 are presented before 2.1s
        assert_eq!(fragment.sizes.len(), 10);
        // the last frame lasts to the end of the window
        let total: i64 = fragment.durations.iter().sum();
        assert_eq!(total, 90000);
    }

    #[test]
    fn audio_window() {
        let track = audio_track(100);
        let (fragment, start) = select_fragment(&track, &track, 1.024, 1.024, 0.0).unwrap();
        assert!((start - 1.024).abs() < 1e-9);
        assert_eq!(fragment.sizes.len(), 8);
        assert_eq!(fragment.base_time, 0);
        assert!(select_fragment(&track, &track, 100.0, 1.0, 0.0).is_none());
    }

    #[test]
    fn silence_covers_the_window() {
        let track = audio_track(1);
        let fragment = silent_fragment(&track, 2.0, 1.0).unwrap();
        assert_eq!(fragment.base_time, 16000);
        let total: i64 = fragment.durations.iter().sum();
        assert!(total >= 8000);
        assert_eq!(
            fragment.data.as_ref().unwrap().len(),
            6 * fragment.sizes.len()
        );
        let mut stereo = track.clone();
        stereo.aac.as_mut().unwrap().channels = 6;
        assert!(silent_fragment(&stereo, 0.0, 1.0).is_none());
    }

    #[test]
    fn segment_layout() {
        let audio = audio_track(1);
        let silence = silent_fragment(&audio, 0.0, 0.5).unwrap();
        let segment = media_segment("unused", 3, std::slice::from_ref(&silence)).unwrap();
        let top = boxes(&segment, 0, segment.len()).unwrap();
        assert_eq!(&top[0].kind, b"moof");
        assert_eq!(&top[1].kind, b"mdat");
        assert_eq!(top[1].end - top[1].payload, silence.data.unwrap().len());
        let mfhd = find(&segment, top[0].payload, top[0].end, &[b"mfhd"]).unwrap();
        assert_eq!(u32_at(&segment, mfhd.payload + 4).unwrap(), 3);
    }

    #[test]
    fn init_segment_has_the_tracks() {
        let video = video_track(1);
        let audio = audio_track(1);
        let init = init_segment(&[&video, &audio]);
        let top = boxes(&init, 0, init.len()).unwrap();
        assert_eq!(&top[0].kind, b"ftyp");
        assert_eq!(&top[1].kind, b"moov");
        let traks = boxes(&init, top[1].payload, top[1].end)
            .unwrap()
            .into_iter()
            .filter(|b| &b.kind == b"trak")
            .count();
        assert_eq!(traks, 2);
    }

    #[test]
    fn codec_strings() {
        // Main profile, compatible with Main, Main tier, level 4.0
        let mut hvcc = vec![1u8, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 120];
        hvcc.extend([0u8; 10]);
        assert_eq!(hevc_codec("hvc1", &hvcc), "hvc1.1.6.L120.90");
        let children = vec![(*b"avcC", vec![1u8, 0x64, 0x00, 0x1f])];
        assert_eq!(codec_string("avc1", &children), "avc1.64001f");
    }

    #[test]
    fn aac_config_from_esds() {
        // ES descriptor, decoder config with object type 0x40, then the
        // AudioSpecificConfig of AAC LC, 8000 Hz, one channel
        let esds = [
            0, 0, 0, 0, // version and flags
            0x03, 0x19, 0x00, 0x01, 0x00, // ES descriptor
            0x04, 0x11, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // decoder config
            0x05, 0x02, 0x15, 0x88, // AudioSpecificConfig
        ];
        let config = aac_config(&esds).unwrap();
        assert_eq!(config.object_type, AAC_LC);
        assert_eq!(config.sample_rate, 8000);
        assert_eq!(config.channels, 1);
        assert_eq!(config.frame_length, 1024);
        assert_eq!(aac_codec(&esds), "mp4a.40.2");
    }

    #[test]
    fn reads_a_real_recording() {
        // a recording of this computer, when there is one
        let Ok(path) = std::env::var("MYNVR_TEST_RECORDING") else {
            return;
        };
        let movie = read_movie(&path).unwrap();
        let video = movie.video().unwrap();
        assert!(video.sample_count() > 0);
        let init = init_segment(&movie.media_tracks());
        assert!(init.len() > 100);
        let (fragment, _) = select_fragment(video, video, 0.0, 2.0, 0.0).unwrap();
        let segment = media_segment(&path, 1, &[fragment]).unwrap();
        assert!(segment.len() > 1000);
    }
}
