//! Undoes gzip on bytes that arrive still compressed.
//!
//! A tile served over HTTP with `Content-Encoding: gzip` is inflated by the
//! client before it gets here. A tile *stored* gzipped and served as a plain
//! file is not: tippecanoe's directory output (`-e`) writes every `.pbf`
//! gzipped unless told `--no-tile-compression`, and a static host hands those
//! bytes over untouched. Glyph ranges published the same way have the same
//! problem. Without this they fail as "malformed protobuf", which says nothing
//! about the cause.
//!
//! Detected from the bytes rather than from a URL or a header, because the
//! hosts see neither consistently: the gzip magic (`1f 8b`) is not a valid
//! start for an MVT or a glyph message -- `0x1f` would be field 3 with wire
//! type 7, which does not exist -- so the check cannot misread a real tile.

use std::borrow::Cow;
use std::io::Read;

/// The gzip member header's first two bytes.
const MAGIC: [u8; 2] = [0x1f, 0x8b];

/// The most a single compressed payload may inflate to.
///
/// Real tiles are well under a few megabytes even uncompressed; this only
/// stops a hostile or corrupt payload from expanding into all the memory of
/// someone else's app.
const MAX_INFLATED: u64 = 64 * 1024 * 1024;

/// Whether `buf` starts like a gzip stream.
pub fn is_gzip(buf: &[u8]) -> bool {
    buf.starts_with(&MAGIC)
}

/// `buf` itself when it is not gzip, or its inflated bytes when it is.
///
/// Concatenated members are read as one stream, as `gunzip` does.
pub fn inflate_if_gzip(buf: &[u8]) -> Result<Cow<'_, [u8]>, &'static str> {
    if !is_gzip(buf) {
        return Ok(Cow::Borrowed(buf));
    }
    let mut out = Vec::new();
    flate2::read::MultiGzDecoder::new(buf)
        .take(MAX_INFLATED + 1)
        .read_to_end(&mut out)
        .map_err(|_| "corrupt gzip payload")?;
    if out.len() as u64 > MAX_INFLATED {
        return Err("gzip payload inflates past 64 MiB");
    }
    Ok(Cow::Owned(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn plain_bytes_pass_through_without_a_copy() {
        let bytes = [0x1a, 0x02, 0x0a, 0x00];
        assert!(matches!(inflate_if_gzip(&bytes), Ok(Cow::Borrowed(_))));
    }

    #[test]
    fn gzip_is_inflated() {
        let bytes = b"\x1a\x05\x0a\x03abc".to_vec();
        assert_eq!(inflate_if_gzip(&gzip(&bytes)).unwrap().as_ref(), bytes.as_slice());
    }

    #[test]
    fn concatenated_members_read_as_one_stream() {
        let mut both = gzip(b"\x1a\x05");
        both.extend(gzip(b"\x0a\x03abc"));
        assert_eq!(inflate_if_gzip(&both).unwrap().as_ref(), b"\x1a\x05\x0a\x03abc");
    }

    #[test]
    fn a_truncated_stream_is_an_error_not_a_short_tile() {
        let full = gzip(&[7u8; 4096]);
        assert!(inflate_if_gzip(&full[..full.len() / 2]).is_err());
    }
}
