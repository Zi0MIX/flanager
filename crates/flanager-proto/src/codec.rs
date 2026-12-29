//! Frame codec.
//!
//! ```text
//! +-------------------+-------------------+---------------------------+
//! | length: u32 (LE)  | flags: u8         | payload: [u8; length - 1] |
//! +-------------------+-------------------+---------------------------+
//! ```
//!
//! `length` counts the flags byte plus the payload. Bit 0 of `flags` marks a
//! zstd-compressed payload. Frames longer than [`MAX_FRAME_LEN`] are rejected.

use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::msg::{ClientMsg, ServerMsg};
use crate::types::{GpuExtra, GpuLoad};

/// Maximum frame size (flags + payload): 4 MiB.
pub const MAX_FRAME_LEN: u32 = 4 * 1024 * 1024;
/// Payloads larger than this are compressed when the message type allows it.
pub const COMPRESS_THRESHOLD: usize = 1024;
/// Upper bound on a decompressed payload, to stop decompression bombs.
pub const MAX_DECOMPRESSED_LEN: usize = 64 * 1024 * 1024;

pub const FLAG_ZSTD: u8 = 0x01;

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("frame length {0} exceeds the limit")]
    FrameTooLarge(u64),
    #[error("empty frame")]
    EmptyFrame,
    #[error("unknown frame flags {0:#04x}")]
    UnknownFlags(u8),
    #[error("decompression failed: {0}")]
    Decompress(std::io::Error),
    #[error("serialization failed: {0}")]
    Serde(#[from] postcard::Error),
    #[error("connection closed")]
    Closed,
}

impl CodecError {
    /// True for a clean or abrupt end of stream rather than a protocol fault.
    pub fn is_disconnect(&self) -> bool {
        match self {
            CodecError::Closed => true,
            CodecError::Io(e) => matches!(
                e.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
            ),
            _ => false,
        }
    }
}

/// Build a complete frame (header + payload) from already-serialized bytes.
pub fn frame_bytes(payload: &[u8], allow_compress: bool) -> Result<Vec<u8>, CodecError> {
    // The receiver refuses to inflate more than this; do not send it.
    if payload.len() > MAX_DECOMPRESSED_LEN {
        return Err(CodecError::FrameTooLarge(payload.len() as u64));
    }
    let (flags, body): (u8, std::borrow::Cow<'_, [u8]>) =
        if allow_compress && payload.len() > COMPRESS_THRESHOLD {
            let compressed = zstd::bulk::compress(payload, 3).map_err(CodecError::Io)?;
            if compressed.len() < payload.len() {
                (FLAG_ZSTD, compressed.into())
            } else {
                (0, payload.into())
            }
        } else {
            (0, payload.into())
        };
    let len = body.len() as u64 + 1;
    if len > MAX_FRAME_LEN as u64 {
        return Err(CodecError::FrameTooLarge(len));
    }
    let mut out = Vec::with_capacity(5 + body.len());
    out.extend_from_slice(&(len as u32).to_le_bytes());
    out.push(flags);
    out.extend_from_slice(&body);
    Ok(out)
}

pub fn encode<T: Serialize>(msg: &T, allow_compress: bool) -> Result<Vec<u8>, CodecError> {
    let payload = postcard::to_stdvec(msg)?;
    frame_bytes(&payload, allow_compress)
}

// Protocol 2 uses one postcard per frame. Legacy readers deserialize the
// leading message and ignore trailing bytes. Keep the original detail
// layout intact and only attach the tagged extension on supported hosts.
const RYZEN_V1: &[u8] = b"RZ01";
const PAWNIO_V1: &[u8] = b"PIO1";
const LINUX_CPU_V1: &[u8] = b"LC01";
const SENSOR_IDS: &[u8] = b"RS01";
const UPDATE_V1: &[u8] = b"UP01";
const ADDRESSES_V1: &[u8] = b"AD01";
const RESTART_V1: &[u8] = b"RE01";
/// Per sample: total load (`f32`) and number of cards (`u8`, 0 for none).
const GPU_LOAD_V1: &[u8] = b"GL01";
/// One [`GpuExtra`] for each card of a detail. Older viewers stop reading
/// at the first extension they do not know, so new ones go last.
const GPU_EXTRA_V1: &[u8] = b"GX01";

pub fn encode_server(msg: &ServerMsg) -> Result<Vec<u8>, CodecError> {
    let mut bytes = postcard::to_stdvec(msg)?;
    if let ServerMsg::Welcome { host_info, .. } = msg
        && let Some(update) = &host_info.update
    {
        bytes.extend_from_slice(UPDATE_V1);
        bytes.extend(postcard::to_stdvec(update)?);
    }
    if let ServerMsg::Welcome { host_info, .. } = msg
        && !host_info.addresses.is_empty()
    {
        bytes.extend_from_slice(ADDRESSES_V1);
        bytes.extend(postcard::to_stdvec(&host_info.addresses)?);
    }
    if let ServerMsg::Welcome { host_info, .. } = msg
        && let Some(restart) = &host_info.restart
    {
        bytes.extend_from_slice(RESTART_V1);
        bytes.extend(postcard::to_stdvec(restart)?);
    }
    if let ServerMsg::Detail(d) = msg
        && let Some(data) = &d.ryzen
    {
        bytes.extend_from_slice(RYZEN_V1);
        bytes.extend(postcard::to_stdvec(data)?);
        if let Some(extra) = &d.pawnio {
            bytes.extend_from_slice(PAWNIO_V1);
            bytes.extend(postcard::to_stdvec(extra)?);
        }
    }
    if let ServerMsg::Detail(d) = msg
        && let Some(data) = &d.linux_cpu
    {
        bytes.extend_from_slice(LINUX_CPU_V1);
        bytes.extend(postcard::to_stdvec(data)?);
    }
    let samples = match msg {
        ServerMsg::Detail(d) => std::slice::from_ref(&d.summary),
        ServerMsg::Summary(s) => std::slice::from_ref(s),
        ServerMsg::History { samples } => samples.as_slice(),
        _ => &[],
    };
    if samples.iter().any(|s| s.ryzen_sample_id.is_some()) {
        bytes.extend_from_slice(SENSOR_IDS);
        for sample in samples {
            bytes.extend_from_slice(&sample.ryzen_sample_id.unwrap_or(0).to_le_bytes());
        }
    }
    if samples.iter().any(|s| s.gpu_total.is_some()) {
        bytes.extend_from_slice(GPU_LOAD_V1);
        for sample in samples {
            let (total, cards) = sample
                .gpu_total
                .map_or((0.0, 0), |l| (l.total_pct, l.cards));
            bytes.extend_from_slice(&total.to_le_bytes());
            bytes.push(cards);
        }
    }
    if let ServerMsg::Detail(d) = msg
        && d.gpus.iter().any(|g| !g.extra.is_empty())
    {
        bytes.extend_from_slice(GPU_EXTRA_V1);
        let extra: Vec<GpuExtra> = d.gpus.iter().map(|g| g.extra).collect();
        bytes.extend(postcard::to_stdvec(&extra)?);
    }
    frame_bytes(&bytes, msg.compressible())
}

pub fn encode_client(msg: &ClientMsg) -> Result<Vec<u8>, CodecError> {
    encode(msg, false)
}

/// Decode a payload (without the 5-byte header) given its flags.
pub fn decode_payload<T: DeserializeOwned>(flags: u8, payload: &[u8]) -> Result<T, CodecError> {
    Ok(postcard::from_bytes(&unpack(flags, payload)?)?)
}

fn unpack(flags: u8, payload: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>, CodecError> {
    if flags & !FLAG_ZSTD != 0 {
        return Err(CodecError::UnknownFlags(flags));
    }
    if flags & FLAG_ZSTD != 0 {
        Ok(decompress_limited(payload)?.into())
    } else {
        Ok(payload.into())
    }
}

pub async fn read_server<R: AsyncRead + Unpin>(r: &mut R) -> Result<ServerMsg, CodecError> {
    let (flags, payload) = read_frame(r).await?;
    let raw = unpack(flags, &payload)?;
    let (mut msg, mut tail) = postcard::take_from_bytes::<ServerMsg>(&raw)?;
    if let ServerMsg::Welcome { host_info, .. } = &mut msg
        && let Some(bytes) = tail.strip_prefix(UPDATE_V1)
    {
        let (update, rest) = postcard::take_from_bytes(bytes)?;
        host_info.update = Some(update);
        tail = rest;
    }
    if let ServerMsg::Welcome { host_info, .. } = &mut msg
        && let Some(bytes) = tail.strip_prefix(ADDRESSES_V1)
    {
        let (addresses, rest) = postcard::take_from_bytes(bytes)?;
        host_info.addresses = addresses;
        host_info.addresses.truncate(crate::find::MAX_ADDRESSES);
        tail = rest;
    }
    if let ServerMsg::Welcome { host_info, .. } = &mut msg
        && let Some(bytes) = tail.strip_prefix(RESTART_V1)
    {
        let (restart, rest) = postcard::take_from_bytes(bytes)?;
        host_info.restart = Some(restart);
        tail = rest;
    }
    if let ServerMsg::Detail(d) = &mut msg
        && let Some(bytes) = tail.strip_prefix(RYZEN_V1)
    {
        let (stats, rest) = postcard::take_from_bytes(bytes)?;
        d.ryzen = Some(stats);
        tail = rest;
        if let Some(extra) = tail.strip_prefix(PAWNIO_V1) {
            let (stats, rest) = postcard::take_from_bytes(extra)?;
            d.pawnio = Some(stats);
            tail = rest;
        }
    }
    if let ServerMsg::Detail(d) = &mut msg
        && let Some(bytes) = tail.strip_prefix(LINUX_CPU_V1)
    {
        let (stats, rest) = postcard::take_from_bytes(bytes)?;
        d.linux_cpu = Some(stats);
        tail = rest;
    }
    let samples = match &mut msg {
        ServerMsg::Detail(d) => std::slice::from_mut(&mut d.summary),
        ServerMsg::Summary(s) => std::slice::from_mut(s),
        ServerMsg::History { samples } => samples.as_mut_slice(),
        _ => &mut [],
    };
    if let Some(rest) = tail.strip_prefix(SENSOR_IDS) {
        // One fixed-width ID per base sample. Never allocate from a second,
        // peer-controlled count. Zero denotes a legacy or unavailable sensor.
        let (ids, rest) = per_sample::<8>(rest, samples.len())?;
        for (sample, bytes) in samples.iter_mut().zip(ids) {
            let id = u64::from_le_bytes(*bytes);
            sample.ryzen_sample_id = (id != 0).then_some(id);
        }
        tail = rest;
    }
    if let Some(rest) = tail.strip_prefix(GPU_LOAD_V1) {
        let (loads, rest) = per_sample::<5>(rest, samples.len())?;
        for (sample, [a, b, c, d, cards]) in samples.iter_mut().zip(loads) {
            let total_pct = f32::from_le_bytes([*a, *b, *c, *d]);
            sample.gpu_total = (*cards > 0 && total_pct.is_finite()).then_some(GpuLoad {
                total_pct,
                cards: *cards,
            });
        }
        tail = rest;
    }
    if let ServerMsg::Detail(d) = &mut msg
        && let Some(bytes) = tail.strip_prefix(GPU_EXTRA_V1)
    {
        // By position; what is sent for cards the detail does not have is
        // dropped.
        let (extra, _) = postcard::take_from_bytes::<Vec<GpuExtra>>(bytes)?;
        for (gpu, extra) in d.gpus.iter_mut().zip(extra) {
            gpu.extra = extra.sane();
        }
    }
    Ok(msg)
}

/// Split off one `N`-byte record for each of `n` samples.
fn per_sample<const N: usize>(bytes: &[u8], n: usize) -> Result<(&[[u8; N]], &[u8]), CodecError> {
    let (records, rest) = n
        .checked_mul(N)
        .and_then(|len| bytes.split_at_checked(len))
        .ok_or(postcard::Error::DeserializeUnexpectedEnd)?;
    Ok((records.as_chunks::<N>().0, rest))
}

fn decompress_limited(payload: &[u8]) -> Result<Vec<u8>, CodecError> {
    use std::io::Read;
    let mut decoder = zstd::stream::read::Decoder::new(payload).map_err(CodecError::Decompress)?;
    let mut out = Vec::new();
    let mut limited = (&mut decoder).take(MAX_DECOMPRESSED_LEN as u64 + 1);
    limited
        .read_to_end(&mut out)
        .map_err(CodecError::Decompress)?;
    if out.len() > MAX_DECOMPRESSED_LEN {
        return Err(CodecError::Decompress(std::io::Error::other(
            "decompressed payload exceeds limit",
        )));
    }
    Ok(out)
}

/// Read one frame; returns `(flags, payload)`.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<(u8, Vec<u8>), CodecError> {
    read_frame_max(r, MAX_FRAME_LEN).await
}

/// [`read_frame`] with a lower length limit, for peers whose messages are
/// known to be small (the agent reading client messages).
pub async fn read_frame_max<R: AsyncRead + Unpin>(
    r: &mut R,
    max_len: u32,
) -> Result<(u8, Vec<u8>), CodecError> {
    let mut header = [0u8; 4];
    match r.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(CodecError::Closed),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(header);
    if len == 0 {
        return Err(CodecError::EmptyFrame);
    }
    if len > max_len.min(MAX_FRAME_LEN) {
        return Err(CodecError::FrameTooLarge(len as u64));
    }
    let mut flags = [0u8; 1];
    r.read_exact(&mut flags).await?;
    let mut payload = vec![0u8; (len - 1) as usize];
    r.read_exact(&mut payload).await?;
    Ok((flags[0], payload))
}

pub async fn read_msg<T: DeserializeOwned, R: AsyncRead + Unpin>(
    r: &mut R,
) -> Result<T, CodecError> {
    let (flags, payload) = read_frame(r).await?;
    decode_payload(flags, &payload)
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, frame: &[u8]) -> Result<(), CodecError> {
    w.write_all(frame).await?;
    w.flush().await?;
    Ok(())
}

pub async fn write_server<W: AsyncWrite + Unpin>(
    w: &mut W,
    msg: &ServerMsg,
) -> Result<(), CodecError> {
    let frame = encode_server(msg)?;
    write_frame(w, &frame).await
}

pub async fn write_client<W: AsyncWrite + Unpin>(
    w: &mut W,
    msg: &ClientMsg,
) -> Result<(), CodecError> {
    let frame = encode_client(msg)?;
    write_frame(w, &frame).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::*;

    #[tokio::test]
    async fn ryzen_detail_is_compatible_in_both_directions() {
        for count in [0, 100] {
            let legacy = ServerMsg::Detail(sample_detail(count));
            let original = encode_server(&legacy).unwrap();
            assert_eq!(read_server(&mut original.as_slice()).await.unwrap(), legacy);
            let mut d = sample_detail(count);
            d.ryzen = Some(Box::new(RyzenStats {
                peak_mhz: Some(4400.0),
                ..Default::default()
            }));
            let ryzen_only = ServerMsg::Detail(d.clone());
            let frame = encode_server(&ryzen_only).unwrap();
            assert_eq!(
                read_server(&mut frame.as_slice()).await.unwrap(),
                ryzen_only
            );
            d.summary.ryzen_sample_id = Some(42);
            d.pawnio = Some(Box::new(PawnIoStats {
                package_watts: Some(33.5),
                core_watts: vec![None, Some(2.4)],
                core_voltage: Some(1.2),
            }));
            let extended = ServerMsg::Detail(d);
            let frame = encode_server(&extended).unwrap();
            assert_eq!(
                decode_payload::<ServerMsg>(frame[4], &frame[5..]).unwrap(),
                legacy
            );
            // 0.5 decodes only the first extension.
            let raw = unpack(frame[4], &frame[5..]).unwrap();
            let (_, tail) = postcard::take_from_bytes::<ServerMsg>(&raw).unwrap();
            let old: RyzenStats =
                postcard::from_bytes(tail.strip_prefix(RYZEN_V1).unwrap()).unwrap();
            assert_eq!(old.peak_mhz, Some(4400.0));
            assert_eq!(read_server(&mut frame.as_slice()).await.unwrap(), extended);
        }
    }

    #[tokio::test]
    async fn welcome_extensions_are_optional() {
        let welcome = |update, addresses, restart| ServerMsg::Welcome {
            protocol_version: 2,
            host_info: HostStaticInfo {
                host_id: "box".into(),
                hostname: "box".into(),
                os_kind: OsKind::Linux,
                os_version: String::new(),
                kernel_version: String::new(),
                cpu_model: String::new(),
                physical_cores: 1,
                logical_cores: 1,
                total_mem_bytes: 0,
                total_swap_bytes: 0,
                gpu_names: vec![],
                agent_version: "0.2.0".into(),
                update,
                addresses,
                restart,
            },
            allow_actions: false,
        };
        let legacy = welcome(None, vec![], None);
        let addresses = vec!["192.0.2.15:9420".to_string()];
        let update = Some(AgentUpdate {
            target: Some("linux-x86_64-deb".into()),
            blocked: Some("off".into()),
            last: Some(UpdateOutcome::default()),
        });
        let restart = Some(AgentRestart {
            started_unix_ms: 7,
            blocked: Some("by hand".into()),
        });
        for new in [
            welcome(update.clone(), vec![], None),
            welcome(None, addresses.clone(), None),
            welcome(None, vec![], restart.clone()),
            welcome(update, addresses, restart),
        ] {
            let frame = encode_server(&new).unwrap();
            // An older viewer reads the welcome and ignores the extensions.
            assert_eq!(
                decode_payload::<ServerMsg>(frame[4], &frame[5..]).unwrap(),
                legacy
            );
            assert_eq!(read_server(&mut frame.as_slice()).await.unwrap(), new);
        }
        let old = encode_server(&legacy).unwrap();
        assert_eq!(read_server(&mut old.as_slice()).await.unwrap(), legacy);
    }

    #[tokio::test]
    async fn linux_cpu_preserves_legacy_detail() {
        let mut d = sample_detail(100);
        let old = ServerMsg::Detail(d.clone());
        d.linux_cpu = Some(Box::new(LinuxCpu {
            package_watts: Some(34.5),
            ..Default::default()
        }));
        let msg = ServerMsg::Detail(d);
        let frame = encode_server(&msg).unwrap();
        assert_eq!(
            decode_payload::<ServerMsg>(frame[4], &frame[5..]).unwrap(),
            old
        );
        assert_eq!(read_server(&mut frame.as_slice()).await.unwrap(), msg);
    }

    #[tokio::test]
    async fn gpu_load_adds_up_and_is_optional() {
        let sample = |id, cards: &[Option<f32>]| {
            let mut s = HostSummary {
                ryzen_sample_id: id,
                ..Default::default()
            };
            s.set_gpu_load(cards.iter().copied());
            s
        };
        let two = sample(Some(7), &[Some(50.0), None, Some(100.0)]);
        assert_eq!(two.gpu_max_pct, Some(100.0));
        let load = two.gpu_load().unwrap();
        assert_eq!((load.total_pct, load.cards), (150.0, 2));
        assert_eq!((load.full_pct(), load.share_pct()), (200.0, 75.0));
        let one = sample(None, &[Some(40.0)]);
        assert_eq!(one.gpu_load().unwrap().total_pct, 40.0);
        assert_eq!(one.gpu_load().unwrap().full_pct(), 100.0);
        assert_eq!(sample(None, &[None]).gpu_load(), None);

        let mut detail = sample_detail(0);
        detail.summary = two.clone();
        let mut history = vec![two.clone(); 100];
        history[3] = one.clone();
        for msg in [
            ServerMsg::Summary(two),
            ServerMsg::Summary(sample(None, &[Some(1.0), Some(2.0)])),
            ServerMsg::Summary(one),
            ServerMsg::Detail(detail),
            ServerMsg::History { samples: history },
        ] {
            let frame = encode_server(&msg).unwrap();
            // An older viewer reads the message and ignores the total.
            decode_payload::<ServerMsg>(frame[4], &frame[5..]).unwrap();
            assert_eq!(read_server(&mut frame.as_slice()).await.unwrap(), msg);
        }
    }

    #[tokio::test]
    async fn gpu_extras_are_optional_and_come_last() {
        let card = |extra| GpuStats {
            name: "card".into(),
            util_pct: Some(5.0),
            extra,
            ..Default::default()
        };
        let extra = GpuExtra {
            fan_pct: Some(40.0),
            fan_rpm: Some(1200),
            core_mhz: Some(2100.0),
            mem_mhz: Some(7000.0),
            power_limit_watts: Some(170.0),
            engines: GpuEngines {
                render: Some(5.0),
                encode: Some(90.0),
                ..Default::default()
            },
        };
        let mut legacy = sample_detail(0);
        legacy.gpus = vec![card(GpuExtra::default()); 2];
        let mut new = legacy.clone();
        new.gpus[1].extra = extra;
        let legacy = ServerMsg::Detail(legacy);
        let plain = encode_server(&legacy).unwrap();
        assert_eq!(read_server(&mut plain.as_slice()).await.unwrap(), legacy);
        // With and without the extensions that go before it.
        for (id, loads) in [
            (None, false),
            (Some(7), false),
            (None, true),
            (Some(7), true),
        ] {
            let mut d = new.clone();
            d.summary.ryzen_sample_id = id;
            if loads {
                d.summary.set_gpu_load([Some(1.0), Some(2.0)]);
            }
            let msg = ServerMsg::Detail(d);
            let frame = encode_server(&msg).unwrap();
            assert!(frame.len() > plain.len());
            // An older viewer reads the detail and ignores the extras.
            let old: ServerMsg = decode_payload(frame[4], &frame[5..]).unwrap();
            let ServerMsg::Detail(old) = old else {
                panic!("not a detail")
            };
            assert!(old.gpus.iter().all(|g| g.extra.is_empty()));
            assert_eq!(read_server(&mut frame.as_slice()).await.unwrap(), msg);
        }
    }

    #[tokio::test]
    async fn gpu_extras_of_a_faulty_peer_are_dropped() {
        let mut d = sample_detail(0);
        d.gpus = vec![GpuStats::default()];
        let mut bytes = postcard::to_stdvec(&ServerMsg::Detail(d)).unwrap();
        bytes.extend_from_slice(GPU_EXTRA_V1);
        let nonsense = GpuExtra {
            fan_pct: Some(f32::NAN),
            fan_rpm: Some(u32::MAX),
            core_mhz: Some(-1.0),
            mem_mhz: Some(f32::INFINITY),
            power_limit_watts: Some(150.0),
            engines: GpuEngines {
                render: Some(f32::NAN),
                decode: Some(101.0),
                encode: Some(12.0),
                ..Default::default()
            },
        };
        // More cards than the detail has.
        bytes.extend(postcard::to_stdvec(&vec![nonsense; 3]).unwrap());
        let frame = frame_bytes(&bytes, false).unwrap();
        let ServerMsg::Detail(d) = read_server(&mut frame.as_slice()).await.unwrap() else {
            panic!("not a detail")
        };
        assert_eq!(d.gpus.len(), 1);
        assert_eq!(
            d.gpus[0].extra,
            GpuExtra {
                power_limit_watts: Some(150.0),
                engines: GpuEngines {
                    encode: Some(12.0),
                    ..Default::default()
                },
                ..Default::default()
            }
        );
        // Cut short, it is a broken frame like any other.
        let cut = frame_bytes(&bytes[..bytes.len() - 2], false).unwrap();
        assert!(read_server(&mut cut.as_slice()).await.is_err());
    }

    #[tokio::test]
    async fn truncated_gpu_load_is_refused() {
        let mut s = HostSummary::default();
        s.set_gpu_load([Some(1.0), Some(2.0)]);
        let mut frame = encode_server(&ServerMsg::Summary(s)).unwrap();
        frame.pop();
        let len = frame.len() as u32 - 4;
        frame[..4].copy_from_slice(&len.to_le_bytes());
        assert!(read_server(&mut frame.as_slice()).await.is_err());
    }

    fn sample_detail(processes: usize) -> HostDetail {
        HostDetail {
            summary: HostSummary {
                timestamp_unix_ms: 1,
                cpu_total_pct: 12.5,
                gpu_max_pct: None,
                gpu_vram_used_bytes: Some(3 << 30),
                gpu_vram_total_bytes: Some(12 << 30),
                ..Default::default()
            },
            cpu_per_core_pct: vec![1.0; 16],
            processes: (0..processes)
                .map(|i| ProcessRow {
                    pid: i as u32,
                    ppid: Some(1),
                    start_time_unix: 1_700_000_000,
                    name: format!("proc{i}"),
                    context: ProcessContext::Docker {
                        container_id: "0123456789ab".into(),
                        container_name: Some("ml".into()),
                    },
                    user: None,
                    state: ProcState::Sleeping,
                    cpu_pct: 0.5,
                    gpu_pct: None,
                    gpu_vram_bytes: None,
                    mem_rss_bytes: 4096,
                    disk_read_bps: None,
                    disk_write_bps: Some(0),
                    threads: Some(4),
                    cmdline: "/usr/bin/proc --flag".into(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn roundtrip_small_uncompressed() {
        let msg = ServerMsg::Pong(42);
        let frame = encode_server(&msg).unwrap();
        assert_eq!(frame[4], 0, "small frames are not compressed");
        let mut cur = std::io::Cursor::new(frame);
        let back: ServerMsg = read_msg(&mut cur).await.unwrap();
        assert_eq!(back, msg);
    }

    #[tokio::test]
    async fn roundtrip_detail_compressed() {
        let msg = ServerMsg::Detail(sample_detail(500));
        let frame = encode_server(&msg).unwrap();
        assert_eq!(frame[4], FLAG_ZSTD);
        let len = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(len + 4, frame.len());
        let mut cur = std::io::Cursor::new(frame);
        let back: ServerMsg = read_msg(&mut cur).await.unwrap();
        assert_eq!(back, msg);
    }

    #[tokio::test]
    async fn summary_is_never_compressed() {
        let msg = ServerMsg::Summary(HostSummary::default());
        assert!(!msg.compressible());
        let frame = encode_server(&msg).unwrap();
        assert_eq!(frame[4], 0);
    }

    #[tokio::test]
    async fn rejects_oversized_frame() {
        let mut bytes = (MAX_FRAME_LEN + 1).to_le_bytes().to_vec();
        bytes.push(0);
        let mut cur = std::io::Cursor::new(bytes);
        let err = read_msg::<ServerMsg, _>(&mut cur).await.unwrap_err();
        assert!(matches!(err, CodecError::FrameTooLarge(_)));
    }

    #[tokio::test]
    async fn rejects_unknown_flags() {
        let mut frame = encode_client(&ClientMsg::Ping(1)).unwrap();
        frame[4] = 0x80;
        let mut cur = std::io::Cursor::new(frame);
        let err = read_msg::<ClientMsg, _>(&mut cur).await.unwrap_err();
        assert!(matches!(err, CodecError::UnknownFlags(0x80)));
    }

    #[tokio::test]
    async fn eof_is_disconnect() {
        let mut cur = std::io::Cursor::new(Vec::<u8>::new());
        let err = read_msg::<ClientMsg, _>(&mut cur).await.unwrap_err();
        assert!(err.is_disconnect());
    }

    #[test]
    fn badge_text() {
        assert_eq!(ProcessContext::Host.badge(), "host");
        assert_eq!(
            ProcessContext::Docker {
                container_id: "abc".into(),
                container_name: Some("ml-gpu".into())
            }
            .badge(),
            "docker:ml-gpu"
        );
        assert_eq!(
            ProcessContext::Wsl {
                distro: Some("Debian".into())
            }
            .badge(),
            "wsl:Debian"
        );
        assert_eq!(ProcessContext::Vm { name: None }.badge(), "vm");
    }
}
