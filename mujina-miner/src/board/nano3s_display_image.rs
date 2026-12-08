//! Custom display image for the Nano 3S round 240x240 panel.
//!
//! The browser (or `tools/mujina-img.py`) resizes a PNG/JPEG to 240x240 and
//! packs it into the fixed `MJIMG001` container. The device never parses
//! PNG/JPEG.
//!
//! Container (little-endian), 22-byte header then payload:
//! ```text
//! 0   8  magic "MJIMG001"
//! 8   2  width  = 240
//! 10  2  height = 240
//! 12  2  format: 1 = RGB565 LE raw, 2 = RGB565 LE + zlib
//! 14  4  payload length
//! 18  4  CRC-32 (IEEE) of the decoded 115,200-byte RGB565 frame
//! 22  .. payload
//! ```
//! Stored at `/data/userconfig/display/custom.mjimg` as uploaded (validated),
//! written atomically. `nano3s_ui` reads and re-validates it on its own.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const MAGIC: &[u8; 8] = b"MJIMG001";
pub const HEADER_LEN: usize = 22;
pub const WIDTH: u16 = 240;
pub const HEIGHT: u16 = 240;
pub const FRAME_BYTES: usize = 240 * 240 * 2; // 115,200
/// Whole container (header + payload) limit: 120 KiB.
pub const MAX_CONTAINER_BYTES: usize = 120 * 1024;
pub const FORMAT_RAW: u16 = 1;
pub const FORMAT_ZLIB: u16 = 2;

pub const IMAGE_DIR: &str = "/data/userconfig/display";
pub const IMAGE_PATH: &str = "/data/userconfig/display/custom.mjimg";
pub const OVERLAY_CONF_PATH: &str = "/data/userconfig/display_overlay.conf";

/// Space kept free on /data for the next OTA on top of the image: the
/// largest bundle we ship plus the 2 MiB upload margin, plus 512 KiB spare.
/// The v5.2.0-ixcanaan.14 bundle is about 23.9 MB (23,906,520 B for rc2).
pub const OTA_BUNDLE_RESERVE_BYTES: u64 = 23_906_520;
pub const OTA_UPLOAD_MARGIN_BYTES: u64 = 2 * 1024 * 1024;
pub const OTA_SPARE_BYTES: u64 = 512 * 1024;
/// Minimum seconds between uploads.
pub const UPLOAD_MIN_INTERVAL_S: u64 = 5;

static WRITE_LOCK: Mutex<()> = Mutex::new(());
static LAST_UPLOAD: Mutex<Option<std::time::Instant>> = Mutex::new(None);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageError {
    TooLarge(usize),
    BadMagic,
    BadDimensions(u16, u16),
    BadFormat(u16),
    Truncated,
    LengthMismatch,
    BadCrc,
    DecodeFailed,
    RateLimited,
    NoSpace { free: u64, needed: u64 },
    Io(String),
}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImageError::TooLarge(n) => write!(f, "image container is {n} bytes, limit is {MAX_CONTAINER_BYTES} bytes (120 KiB)"),
            ImageError::BadMagic => write!(f, "not an MJIMG001 container"),
            ImageError::BadDimensions(w, h) => write!(f, "image is {w}x{h}, must be 240x240"),
            ImageError::BadFormat(x) => write!(f, "unknown pixel format {x} (1 = RGB565 raw, 2 = RGB565 zlib)"),
            ImageError::Truncated => write!(f, "container is shorter than its header"),
            ImageError::LengthMismatch => write!(f, "payload length does not match the container, or decoded frame is not 115200 bytes"),
            ImageError::BadCrc => write!(f, "CRC32 mismatch"),
            ImageError::DecodeFailed => write!(f, "zlib payload did not decode"),
            ImageError::RateLimited => write!(f, "one upload per {UPLOAD_MIN_INTERVAL_S} s"),
            ImageError::NoSpace { free, needed } => write!(f, "not enough free space on /data: {free} bytes free, need {needed} to keep OTA headroom"),
            ImageError::Io(e) => write!(f, "{e}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageHeader {
    pub width: u16,
    pub height: u16,
    pub format: u16,
    pub payload_len: u32,
    pub crc32: u32,
}

fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// CRC-32/ISO-HDLC (IEEE 802.3), the zlib/PNG CRC.
const CRC32_IEEE: crc_all::CrcAlgo<u32> =
    crc_all::CrcAlgo::<u32>::new(0x04C1_1DB7, 32, 0xFFFF_FFFF, 0xFFFF_FFFF, true);

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    CRC32_IEEE.update_crc(&mut crc, data);
    CRC32_IEEE.finish_crc(&crc)
}

pub fn parse_header(buf: &[u8]) -> Result<ImageHeader, ImageError> {
    if buf.len() < HEADER_LEN {
        return Err(ImageError::Truncated);
    }
    if &buf[..8] != MAGIC {
        return Err(ImageError::BadMagic);
    }
    let h = ImageHeader {
        width: le16(&buf[8..10]),
        height: le16(&buf[10..12]),
        format: le16(&buf[12..14]),
        payload_len: le32(&buf[14..18]),
        crc32: le32(&buf[18..22]),
    };
    if h.width != WIDTH || h.height != HEIGHT {
        return Err(ImageError::BadDimensions(h.width, h.height));
    }
    if h.format != FORMAT_RAW && h.format != FORMAT_ZLIB {
        return Err(ImageError::BadFormat(h.format));
    }
    Ok(h)
}

/// Validates a container and returns its header and decoded frame.
pub fn validate(buf: &[u8]) -> Result<(ImageHeader, Vec<u8>), ImageError> {
    if buf.len() > MAX_CONTAINER_BYTES {
        return Err(ImageError::TooLarge(buf.len()));
    }
    let h = parse_header(buf)?;
    let payload = &buf[HEADER_LEN..];
    if payload.len() != h.payload_len as usize {
        return Err(ImageError::LengthMismatch);
    }
    let frame = match h.format {
        FORMAT_RAW => {
            if payload.len() != FRAME_BYTES {
                return Err(ImageError::LengthMismatch);
            }
            payload.to_vec()
        }
        _ => {
            // Bounded: read at most one byte past the frame so a zip bomb
            // stops early instead of allocating.
            let mut out = Vec::with_capacity(FRAME_BYTES);
            let mut dec = flate2::read::ZlibDecoder::new(payload).take(FRAME_BYTES as u64 + 1);
            dec.read_to_end(&mut out).map_err(|_| ImageError::DecodeFailed)?;
            if out.len() != FRAME_BYTES {
                return Err(ImageError::LengthMismatch);
            }
            out
        }
    };
    if crc32(&frame) != h.crc32 {
        return Err(ImageError::BadCrc);
    }
    Ok((h, frame))
}

/// Builds a container (used by tests and the CLI helper's Rust twin).
pub fn pack(frame: &[u8], zlib: bool) -> Vec<u8> {
    assert_eq!(frame.len(), FRAME_BYTES);
    let payload = if zlib {
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        e.write_all(frame).unwrap();
        e.finish().unwrap()
    } else {
        frame.to_vec()
    };
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&WIDTH.to_le_bytes());
    out.extend_from_slice(&HEIGHT.to_le_bytes());
    out.extend_from_slice(&(if zlib { FORMAT_ZLIB } else { FORMAT_RAW }).to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32(frame).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), ImageError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ImageError::Io(e.to_string()))?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(ImageError::Io(e.to_string()));
    }
    std::fs::rename(&tmp, path).map_err(|e| ImageError::Io(e.to_string()))
}

/// Stores a validated container. `free_bytes` is /data free space.
pub fn store(buf: &[u8], free_bytes: Option<u64>) -> Result<ImageHeader, ImageError> {
    let _g = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut last = LAST_UPLOAD.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = *last
            && t.elapsed().as_secs() < UPLOAD_MIN_INTERVAL_S
        {
            return Err(ImageError::RateLimited);
        }
        // Only a stored image counts toward the rate limit: a rejected
        // upload must not block the corrected retry.
    }
    let (h, _) = validate(buf)?;
    if let Some(free) = free_bytes {
        let existing = std::fs::metadata(IMAGE_PATH).map(|m| m.len()).unwrap_or(0);
        let needed = buf.len() as u64 + OTA_BUNDLE_RESERVE_BYTES + OTA_UPLOAD_MARGIN_BYTES + OTA_SPARE_BYTES;
        if free + existing < needed {
            return Err(ImageError::NoSpace { free: free + existing, needed });
        }
    }
    atomic_write_bytes(Path::new(IMAGE_PATH), buf)?;
    *LAST_UPLOAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
    Ok(h)
}

pub fn delete() -> Result<bool, ImageError> {
    let _g = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    match std::fs::remove_file(IMAGE_PATH) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(ImageError::Io(e.to_string())),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct CustomImageInfo {
    pub present: bool,
    pub bytes: u64,
    /// Unix time of the last write, seconds.
    pub updated: Option<u64>,
    pub format: Option<u16>,
}

pub fn info() -> CustomImageInfo {
    match std::fs::metadata(IMAGE_PATH) {
        Ok(m) => {
            let updated = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs());
            let format = std::fs::read(IMAGE_PATH).ok().and_then(|b| parse_header(&b).ok()).map(|h| h.format);
            CustomImageInfo { present: true, bytes: m.len(), updated, format }
        }
        Err(_) => CustomImageInfo { present: false, bytes: 0, updated: None, format: None },
    }
}

/// Hashrate overlay drawn by nano3s_ui on top of the custom image.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct Overlay {
    /// `off`, `text`, `ring` or `strip`.
    pub mode: String,
    /// Text position: `top`, `center` or `bottom`.
    pub position: String,
    /// `white`, `black` or `auto`.
    pub color: String,
    /// Dark scrim behind text: 0, 40 or 70 (percent).
    pub scrim: u8,
    pub show_power: bool,
    pub show_temp: bool,
}

impl Default for Overlay {
    fn default() -> Self {
        Self {
            mode: "off".into(),
            position: "bottom".into(),
            color: "auto".into(),
            scrim: 40,
            show_power: false,
            show_temp: false,
        }
    }
}

impl Overlay {
    pub fn validate(&self) -> Result<(), String> {
        if !matches!(self.mode.as_str(), "off" | "text" | "ring" | "strip") {
            return Err(format!("unknown overlay mode '{}'", self.mode));
        }
        if !matches!(self.position.as_str(), "top" | "center" | "bottom") {
            return Err(format!("unknown overlay position '{}'", self.position));
        }
        if !matches!(self.color.as_str(), "white" | "black" | "auto") {
            return Err(format!("unknown overlay color '{}'", self.color));
        }
        if !matches!(self.scrim, 0 | 40 | 70) {
            return Err("overlay scrim must be 0, 40 or 70".into());
        }
        Ok(())
    }

    pub fn to_conf(&self) -> String {
        format!(
            "mode={}\nposition={}\ncolor={}\nscrim={}\nshow_power={}\nshow_temp={}\n",
            self.mode,
            self.position,
            self.color,
            self.scrim,
            if self.show_power { "on" } else { "off" },
            if self.show_temp { "on" } else { "off" },
        )
    }

    pub fn from_conf(text: &str) -> Self {
        let mut o = Overlay::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "mode" => o.mode = v.into(),
                "position" => o.position = v.into(),
                "color" => o.color = v.into(),
                "scrim" => o.scrim = v.parse().unwrap_or(40),
                "show_power" => o.show_power = v == "on",
                "show_temp" => o.show_temp = v == "on",
                _ => {}
            }
        }
        if o.validate().is_err() {
            return Overlay::default();
        }
        o
    }

    pub fn load() -> Self {
        std::fs::read_to_string(OVERLAY_CONF_PATH).map(|t| Self::from_conf(&t)).unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), ImageError> {
        self.validate().map_err(ImageError::Io)?;
        atomic_write_bytes(Path::new(OVERLAY_CONF_PATH), self.to_conf().as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> Vec<u8> {
        (0..FRAME_BYTES).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    #[test]
    fn cli_tool_containers_validate() {
        // Produced by tools/mujina-img.py (zlib and raw variants).
        let z = include_bytes!("testdata/grad.mjimg");
        let (h, f) = validate(z).unwrap();
        assert_eq!(h.format, FORMAT_ZLIB);
        assert_eq!(f.len(), FRAME_BYTES);
        let r = include_bytes!("testdata/noise.mjimg");
        let (h, f) = validate(r).unwrap();
        assert_eq!(h.format, FORMAT_RAW);
        assert_eq!(f.len(), FRAME_BYTES);
    }

    fn raw_and_zlib_round_trip() {
        let f = frame();
        for z in [false, true] {
            let c = pack(&f, z);
            let (h, out) = validate(&c).unwrap();
            assert_eq!(out, f);
            assert_eq!(h.format, if z { FORMAT_ZLIB } else { FORMAT_RAW });
            assert!(c.len() <= MAX_CONTAINER_BYTES);
        }
    }

    #[test]
    fn rejects_bad_containers() {
        let f = frame();
        let good = pack(&f, false);
        let mut b = good.clone();
        b[0] = b'X';
        assert_eq!(validate(&b).unwrap_err(), ImageError::BadMagic);
        let mut b = good.clone();
        b[8] = 100; // width
        assert!(matches!(validate(&b).unwrap_err(), ImageError::BadDimensions(100, 240)));
        let mut b = good.clone();
        b[12] = 9;
        assert_eq!(validate(&b).unwrap_err(), ImageError::BadFormat(9));
        let mut b = good.clone();
        b[HEADER_LEN + 10] ^= 0xff;
        assert_eq!(validate(&b).unwrap_err(), ImageError::BadCrc);
        let b = good[..good.len() - 1].to_vec();
        assert_eq!(validate(&b).unwrap_err(), ImageError::LengthMismatch);
        assert_eq!(validate(&good[..10]).unwrap_err(), ImageError::Truncated);
        let big = vec![0u8; MAX_CONTAINER_BYTES + 1];
        assert_eq!(validate(&big).unwrap_err(), ImageError::TooLarge(MAX_CONTAINER_BYTES + 1));
    }

    #[test]
    fn zlib_bomb_is_bounded() {
        // 4 MiB of zeros compresses to a few KiB; decoded output must be refused.
        let bomb = vec![0u8; 4 * 1024 * 1024];
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        e.write_all(&bomb).unwrap();
        let payload = e.finish().unwrap();
        let mut c = Vec::new();
        c.extend_from_slice(MAGIC);
        c.extend_from_slice(&WIDTH.to_le_bytes());
        c.extend_from_slice(&HEIGHT.to_le_bytes());
        c.extend_from_slice(&FORMAT_ZLIB.to_le_bytes());
        c.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        c.extend_from_slice(&0u32.to_le_bytes());
        c.extend_from_slice(&payload);
        assert!(c.len() < MAX_CONTAINER_BYTES);
        assert_eq!(validate(&c).unwrap_err(), ImageError::LengthMismatch);
    }

    #[test]
    fn crc32_matches_ieee_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn overlay_conf_round_trip_and_validation() {
        let o = Overlay { mode: "strip".into(), show_power: true, ..Default::default() };
        assert_eq!(Overlay::from_conf(&o.to_conf()), o);
        let bad = Overlay { mode: "sparkle".into(), ..Default::default() };
        assert!(bad.validate().is_err());
        assert_eq!(Overlay::from_conf("mode=sparkle\n"), Overlay::default());
    }
}
