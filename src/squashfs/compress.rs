//! Pure-Rust decompressors for every squashfs compressor id.

use std::io::{self, Read};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compressor {
    Gzip,
    Lzma,
    Lzo,
    Xz,
    Lz4,
    Zstd,
}

impl Compressor {
    pub fn from_id(id: u16) -> io::Result<Self> {
        Ok(match id {
            1 => Compressor::Gzip,
            2 => Compressor::Lzma,
            3 => Compressor::Lzo,
            4 => Compressor::Xz,
            5 => Compressor::Lz4,
            6 => Compressor::Zstd,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported squashfs compressor id {id}"),
                ));
            }
        })
    }

    /// Decompress `input` into a fresh buffer. `max_out` is the largest size
    /// the decompressed block may have (block size or 8 KiB for metadata).
    pub fn decompress(self, input: &[u8], max_out: usize) -> io::Result<Vec<u8>> {
        let out = match self {
            Compressor::Gzip => {
                miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(input, max_out)
                    .map_err(|e| invalid(format!("zlib: {e:?}")))?
            }
            Compressor::Lzma => {
                let mut r = lzma_rust2::LzmaReader::new_mem_limit(input, u32::MAX, None)
                    .map_err(|e| invalid(format!("lzma: {e}")))?;
                read_bounded(&mut r, max_out)?
            }
            Compressor::Xz => match xz_lzma2_payload(input) {
                // Fast path: a single LZMA2 filter (mksquashfs default).
                // Decode the raw LZMA2 data directly, skipping the xz
                // container's per-block integrity check: squashfs blocks
                // are bounded and validated by the archive structure.
                Some((data, dict)) => {
                    let mut r = lzma_rust2::Lzma2Reader::new(data, dict, None);
                    read_bounded(&mut r, max_out)?
                }
                // Filter chains (e.g. -Xbcj x86) go through the full decoder.
                None => {
                    let mut r = lzma_rust2::XzReader::new(input, true);
                    read_bounded(&mut r, max_out)?
                }
            },
            Compressor::Lzo => lzokay_native::decompress_all_bounded(input, max_out)
                .map_err(|e| invalid(format!("lzo: {e:?}")))?,
            Compressor::Lz4 => {
                let mut buf = vec![0u8; max_out];
                let n = lz4_flex::block::decompress_into(input, &mut buf)
                    .map_err(|e| invalid(format!("lz4: {e}")))?;
                buf.truncate(n);
                buf
            }
            Compressor::Zstd => {
                let mut r = ruzstd::decoding::StreamingDecoder::new(input)
                    .map_err(|e| invalid(format!("zstd: {e}")))?;
                read_bounded(&mut r, max_out)?
            }
        };
        if out.len() > max_out {
            return Err(invalid("decompressed block larger than expected".into()));
        }
        Ok(out)
    }
}

/// If `xz` is a single-block xz stream whose only filter is LZMA2, returns
/// the raw LZMA2 payload and the dictionary size.
fn xz_lzma2_payload(xz: &[u8]) -> Option<(&[u8], u32)> {
    const MAGIC: &[u8] = b"\xFD7zXZ\0";
    if xz.len() < 12 + 8 || &xz[..6] != MAGIC {
        return None;
    }
    let hdr = &xz[12..];
    let hsize = (hdr[0] as usize + 1) * 4;
    if hdr[0] == 0 || hdr.len() < hsize {
        return None;
    }
    let flags = hdr[1];
    if flags & 0x3C != 0 || flags & 0x03 != 0 {
        return None; // reserved bits, or more than one filter
    }
    let mut p = 2;
    let varint = |p: &mut usize| -> Option<u64> {
        let mut v = 0u64;
        for i in 0..9 {
            let b = *hdr.get(*p)?;
            *p += 1;
            v |= ((b & 0x7F) as u64) << (7 * i);
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    };
    if flags & 0x40 != 0 {
        varint(&mut p)?; // compressed size
    }
    if flags & 0x80 != 0 {
        varint(&mut p)?; // uncompressed size
    }
    let (id, props) = (varint(&mut p)?, varint(&mut p)?);
    if id != 0x21 || props != 1 {
        return None; // not LZMA2
    }
    let code = *hdr.get(p)?;
    if code > 40 {
        return None;
    }
    let dict = if code == 40 { u32::MAX } else { (2 | (code as u32 & 1)) << (code / 2 + 11) };
    Some((&hdr[hsize..], dict))
}

fn read_bounded<R: Read>(r: &mut R, max_out: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(max_out);
    r.take(max_out as u64 + 1).read_to_end(&mut out)?;
    Ok(out)
}

pub(crate) fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}
