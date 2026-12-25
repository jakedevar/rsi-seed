use crate::input_assets::sniff_image_mime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaError {
    Unsupported,
    Mismatch,
    Malformed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleaned {
    pub bytes: Vec<u8>,
    pub removed: bool,
}

/// # Errors
/// `Mismatch` when the magic bytes are not `mime`, `Malformed` when the structure cannot be walked to its end.
pub fn strip_metadata(mime: &str, bytes: &[u8]) -> Result<Cleaned, MediaError> {
    let walk: fn(&[u8]) -> Option<Vec<u8>> = match mime {
        "image/png" => png,
        "image/jpeg" => jpeg,
        "image/gif" => gif,
        "image/webp" => webp,
        _ => return Err(MediaError::Unsupported),
    };
    if sniff_image_mime(bytes) != Some(mime) {
        return Err(MediaError::Mismatch);
    }
    let cleaned = walk(bytes).ok_or(MediaError::Malformed)?;
    let removed = cleaned != bytes;
    Ok(Cleaned {
        bytes: cleaned,
        removed,
    })
}

fn be32(bytes: &[u8], at: usize) -> Option<usize> {
    let raw: [u8; 4] = bytes.get(at..at.checked_add(4)?)?.try_into().ok()?;
    usize::try_from(u32::from_be_bytes(raw)).ok()
}

fn le32(bytes: &[u8], at: usize) -> Option<usize> {
    let raw: [u8; 4] = bytes.get(at..at.checked_add(4)?)?.try_into().ok()?;
    usize::try_from(u32::from_le_bytes(raw)).ok()
}

const PNG_KEEP: [&[u8; 4]; 18] = [
    b"IHDR", b"PLTE", b"IDAT", b"IEND", b"tRNS", b"cHRM", b"gAMA", b"iCCP", b"sBIT", b"sRGB",
    b"cICP", b"mDCV", b"cLLI", b"bKGD", b"pHYs", b"acTL", b"fcTL", b"fdAT",
];

fn png(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.get(..8)?.to_vec();
    let mut at = 8;
    loop {
        let len = be32(bytes, at)?;
        let end = at.checked_add(12)?.checked_add(len)?;
        let chunk = bytes.get(at..end)?;
        let kind = &chunk[4..8];
        if PNG_KEEP.iter().any(|keep| kind == *keep) {
            out.extend_from_slice(chunk);
        } else if kind[0].is_ascii_uppercase() {
            return None;
        }
        at = end;
        if kind == b"IEND" {
            return Some(out);
        }
    }
}

fn jpeg_keeps(marker: u8, segment: &[u8]) -> Option<bool> {
    let tag = |tag: &[u8]| segment.get(4..4 + tag.len()) == Some(tag);
    match marker {
        0xC0..=0xCF | 0xDA..=0xDF => Some(true),
        0xE0 => Some(tag(b"JFIF\0")),
        0xE2 => Some(tag(b"ICC_PROFILE\0")),
        0xEE => Some(tag(b"Adobe")),
        0xE1..=0xEF | 0xFE => Some(false),
        _ => None,
    }
}

const JFIF_HEADER_LEN: usize = 18;
const JFIF_THUMBNAIL_SIZE_AT: usize = 16;

fn jfif_without_thumbnail(segment: &[u8]) -> Vec<u8> {
    let mut kept = segment.to_vec();
    if kept.len() >= JFIF_HEADER_LEN {
        kept.truncate(JFIF_HEADER_LEN);
        kept[JFIF_THUMBNAIL_SIZE_AT] = 0;
        kept[JFIF_THUMBNAIL_SIZE_AT + 1] = 0;
        let len = u16::try_from(JFIF_HEADER_LEN - 2).unwrap_or_default();
        kept[2..4].copy_from_slice(&len.to_be_bytes());
    }
    kept
}

fn jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.get(..2)?.to_vec();
    let mut at = 2;
    loop {
        if *bytes.get(at)? != 0xFF {
            return None;
        }
        while *bytes.get(at + 1)? == 0xFF {
            at += 1;
        }
        let marker = bytes[at + 1];
        match marker {
            0xD9 => {
                out.extend_from_slice(&[0xFF, 0xD9]);
                return Some(out);
            }
            0x01 | 0xD0..=0xD7 => {
                out.extend_from_slice(&[0xFF, marker]);
                at += 2;
                continue;
            }
            0x00 | 0xD8 => return None,
            _ => {}
        }
        let len = usize::from(u16::from_be_bytes([
            *bytes.get(at + 2)?,
            *bytes.get(at + 3)?,
        ]));
        if len < 2 {
            return None;
        }
        let end = at.checked_add(2 + len)?;
        let segment = bytes.get(at..end)?;
        if jpeg_keeps(marker, segment)? {
            if marker == 0xE0 {
                out.extend_from_slice(&jfif_without_thumbnail(segment));
            } else {
                out.extend_from_slice(segment);
            }
        }
        at = end;
        if marker == 0xDA {
            let scan_end = entropy_end(bytes, at)?;
            out.extend_from_slice(&bytes[at..scan_end]);
            at = scan_end;
        }
    }
}

fn entropy_end(bytes: &[u8], from: usize) -> Option<usize> {
    let mut at = from;
    loop {
        if *bytes.get(at)? == 0xFF {
            let next = *bytes.get(at + 1)?;
            if next != 0x00 && !(0xD0..=0xD7).contains(&next) && next != 0xFF {
                return Some(at);
            }
            at += if next == 0xFF { 1 } else { 2 };
        } else {
            at += 1;
        }
    }
}

fn gif_sub_blocks(bytes: &[u8], from: usize) -> Option<usize> {
    let mut at = from;
    loop {
        let size = usize::from(*bytes.get(at)?);
        at = at.checked_add(1 + size)?;
        if size == 0 {
            return (at <= bytes.len()).then_some(at);
        }
    }
}

const fn gif_color_table(packed: u8) -> usize {
    if packed & 0x80 == 0 {
        0
    } else {
        3 << ((packed & 0x07) + 1)
    }
}

fn gif(bytes: &[u8]) -> Option<Vec<u8>> {
    let header = 13 + gif_color_table(*bytes.get(10)?);
    let mut out = bytes.get(..header)?.to_vec();
    let mut at = header;
    loop {
        match *bytes.get(at)? {
            0x3B => {
                out.push(0x3B);
                return Some(out);
            }
            0x2C => {
                let table = gif_color_table(*bytes.get(at + 9)?);
                let end = gif_sub_blocks(bytes, at.checked_add(11 + table)?)?;
                out.extend_from_slice(&bytes[at..end]);
                at = end;
            }
            0x21 => {
                let label = *bytes.get(at + 1)?;
                let end = gif_sub_blocks(bytes, at + 2)?;
                let keep = match label {
                    0xF9 | 0x01 => true,
                    0xFF => matches!(
                        bytes.get(at + 2..at + 14),
                        Some(b"\x0bNETSCAPE2.0" | b"\x0bANIMEXTS1.0")
                    ),
                    _ => false,
                };
                if keep {
                    out.extend_from_slice(&bytes[at..end]);
                }
                at = end;
            }
            _ => return None,
        }
    }
}

fn webp(bytes: &[u8]) -> Option<Vec<u8>> {
    let riff_end = le32(bytes, 4)?.checked_add(8)?;
    if riff_end > bytes.len() || riff_end < 12 {
        return None;
    }
    let mut body = b"WEBP".to_vec();
    webp_chunks(bytes, 12, riff_end, true, &mut body)?;
    let size = u32::try_from(body.len()).ok()?;
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&body);
    Some(out)
}

fn webp_chunks(bytes: &[u8], from: usize, to: usize, top: bool, out: &mut Vec<u8>) -> Option<()> {
    const VP8X_EXIF: u8 = 0x08;
    const VP8X_XMP: u8 = 0x04;
    const ANMF_HEADER: usize = 16;
    let mut at = from;
    while at < to {
        let len = le32(bytes, at + 4)?;
        let data = at.checked_add(8)?;
        let end = data.checked_add(len)?.checked_add(len & 1)?;
        if end > to {
            return None;
        }
        match bytes.get(at..data - 4)? {
            b"VP8 " | b"VP8L" | b"ALPH" => out.extend_from_slice(&bytes[at..end]),
            b"ANIM" | b"ICCP" if top => out.extend_from_slice(&bytes[at..end]),
            b"VP8X" if top => {
                let start = out.len();
                out.extend_from_slice(&bytes[at..end]);
                *out.get_mut(start + 8)? &= !(VP8X_EXIF | VP8X_XMP);
            }
            b"ANMF" if top => {
                if len < ANMF_HEADER {
                    return None;
                }
                let mut frame = bytes.get(data..data.checked_add(ANMF_HEADER)?)?.to_vec();
                webp_chunks(bytes, data + ANMF_HEADER, data + len, false, &mut frame)?;
                out.extend_from_slice(b"ANMF");
                out.extend_from_slice(&u32::try_from(frame.len()).ok()?.to_le_bytes());
                let odd = frame.len() & 1 == 1;
                out.extend_from_slice(&frame);
                if odd {
                    out.push(0);
                }
            }
            _ => {}
        }
        at = end;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = u32::try_from(data.len()).unwrap().to_be_bytes().to_vec();
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(data);
        chunk.extend_from_slice(&[1, 2, 3, 4]);
        chunk
    }

    fn png_file(chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
        for chunk in chunks {
            file.extend_from_slice(chunk);
        }
        file
    }

    #[test]
    fn png_text_exif_and_time_chunks_are_removed_and_pixels_kept() {
        let ihdr = png_chunk(b"IHDR", &[0; 13]);
        let idat = png_chunk(b"IDAT", b"pixels");
        let iend = png_chunk(b"IEND", b"");
        let dirty = png_file(&[
            ihdr.clone(),
            png_chunk(b"eXIf", b"GPS 51.5N"),
            png_chunk(b"tEXt", b"Author\0me"),
            png_chunk(b"iTXt", b"XML:com.adobe.xmp\0"),
            png_chunk(b"tIME", &[0; 7]),
            idat.clone(),
            iend.clone(),
        ]);
        let mut trailing = dirty.clone();
        trailing.extend_from_slice(b"hidden after IEND");
        let clean = png_file(&[ihdr, idat, iend]);
        for input in [dirty, trailing] {
            let cleaned = strip_metadata("image/png", &input).unwrap();
            assert_eq!(cleaned.bytes, clean);
            assert!(cleaned.removed);
        }
        let again = strip_metadata("image/png", &clean).unwrap();
        assert_eq!(again.bytes, clean);
        assert!(!again.removed);
    }

    #[test]
    fn a_png_without_its_end_or_with_an_overrunning_chunk_is_malformed() {
        let ihdr = png_chunk(b"IHDR", &[0; 13]);
        assert_eq!(
            strip_metadata("image/png", &png_file(std::slice::from_ref(&ihdr))),
            Err(MediaError::Malformed)
        );
        let mut overrun = png_file(&[ihdr]);
        overrun.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0x00]);
        overrun.extend_from_slice(b"IDAT");
        assert_eq!(
            strip_metadata("image/png", &overrun),
            Err(MediaError::Malformed)
        );
    }

    fn jpeg_segment(marker: u8, data: &[u8]) -> Vec<u8> {
        let mut segment = vec![0xFF, marker];
        segment.extend_from_slice(&u16::try_from(data.len() + 2).unwrap().to_be_bytes());
        segment.extend_from_slice(data);
        segment
    }

    fn jpeg_file(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut file = vec![0xFF, 0xD8];
        for part in parts {
            file.extend_from_slice(part);
        }
        file.extend_from_slice(&[0xFF, 0xD9]);
        file
    }

    #[test]
    fn jpeg_exif_xmp_and_comments_are_removed_and_colour_and_scan_kept() {
        let jfif = jpeg_segment(0xE0, b"JFIF\0\x01\x01");
        let icc = jpeg_segment(0xE2, b"ICC_PROFILE\0\x01\x01profile");
        let adobe = jpeg_segment(0xEE, b"Adobe\0");
        let dqt = jpeg_segment(0xDB, &[0; 65]);
        let mut sos = jpeg_segment(0xDA, &[1, 1, 0, 0, 63, 0]);
        sos.extend_from_slice(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56]);
        let dirty = jpeg_file(&[
            jfif.clone(),
            jpeg_segment(0xE1, b"Exif\0\0GPSLatitude"),
            jpeg_segment(0xE1, b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta/>"),
            jpeg_segment(0xE2, b"MPF\0secondary"),
            icc.clone(),
            jpeg_segment(0xED, b"Photoshop 3.0\0IPTC"),
            adobe.clone(),
            jpeg_segment(0xFE, b"a comment"),
            dqt.clone(),
            sos.clone(),
        ]);
        let mut with_gain_map = dirty.clone();
        with_gain_map.extend_from_slice(&jpeg_file(&[jpeg_segment(0xE1, b"Exif\0\0more")]));
        let clean = jpeg_file(&[jfif, icc, adobe, dqt, sos]);
        for input in [dirty, with_gain_map] {
            let cleaned = strip_metadata("image/jpeg", &input).unwrap();
            assert_eq!(cleaned.bytes, clean);
            assert!(cleaned.removed);
        }
        assert!(!strip_metadata("image/jpeg", &clean).unwrap().removed);
    }

    #[test]
    fn the_jfif_inline_thumbnail_is_removed_and_the_header_kept() {
        let header = b"JFIF\0\x01\x02\x01\x00\x48\x00\x48";
        let with_thumbnail = |dims: [u8; 2], pixels: &[u8]| {
            let mut data = header.to_vec();
            data.extend_from_slice(&dims);
            data.extend_from_slice(pixels);
            jpeg_segment(0xE0, &data)
        };
        let clean_header = with_thumbnail([0, 0], b"");
        let dqt = jpeg_segment(0xDB, &[0; 65]);
        let mut sos = jpeg_segment(0xDA, &[1, 1, 0, 0, 63, 0]);
        sos.extend_from_slice(&[0x12, 0x34]);
        let clean = jpeg_file(&[clean_header.clone(), dqt.clone(), sos.clone()]);
        let dirty = jpeg_file(&[
            with_thumbnail([2, 2], &[7; 12]),
            jpeg_segment(0xE0, b"JFXX\0\x10thumbnail"),
            dqt.clone(),
            sos.clone(),
        ]);
        let cleaned = strip_metadata("image/jpeg", &dirty).unwrap();
        assert_eq!(cleaned.bytes, clean);
        assert!(cleaned.removed);
        let lying_dims = jpeg_file(&[with_thumbnail([5, 5], b""), dqt, sos]);
        assert_eq!(
            strip_metadata("image/jpeg", &lying_dims).unwrap().bytes,
            clean
        );
        assert!(!strip_metadata("image/jpeg", &clean).unwrap().removed);
    }

    #[test]
    fn a_jpeg_cut_before_its_end_is_malformed() {
        let mut cut = vec![0xFF, 0xD8];
        cut.extend_from_slice(&jpeg_segment(0xDB, &[0; 65]));
        cut.extend_from_slice(&jpeg_segment(0xDA, &[1, 1, 0, 0, 63, 0]));
        cut.extend_from_slice(&[0x12, 0x34]);
        assert_eq!(
            strip_metadata("image/jpeg", &cut),
            Err(MediaError::Malformed)
        );
        let mut short = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x40, 0x00];
        short.extend_from_slice(b"Exif");
        assert_eq!(
            strip_metadata("image/jpeg", &short),
            Err(MediaError::Malformed)
        );
    }

    fn gif_extension(label: u8, blocks: &[&[u8]]) -> Vec<u8> {
        let mut ext = vec![0x21, label];
        for block in blocks {
            ext.push(u8::try_from(block.len()).unwrap());
            ext.extend_from_slice(block);
        }
        ext.push(0);
        ext
    }

    #[test]
    fn gif_comments_and_foreign_application_blocks_are_removed_and_looping_kept() {
        let mut head = b"GIF89a".to_vec();
        head.extend_from_slice(&[1, 0, 1, 0, 0x80, 0, 0]);
        head.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
        let looping = gif_extension(0xFF, &[b"NETSCAPE2.0", &[1, 0, 0]]);
        let control = gif_extension(0xF9, &[&[0, 0, 0, 0]]);
        let mut image = vec![0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2];
        image.extend_from_slice(&[2, 0x44, 0x01, 0]);
        let mut dirty = head.clone();
        for part in [
            looping.clone(),
            gif_extension(0xFE, &[b"made on my phone"]),
            gif_extension(0xFF, &[b"XMP DataXMP", b"<x:xmpmeta/>"]),
            control.clone(),
            image.clone(),
        ] {
            dirty.extend_from_slice(&part);
        }
        dirty.push(0x3B);
        let mut clean = head;
        for part in [looping, control, image] {
            clean.extend_from_slice(&part);
        }
        clean.push(0x3B);
        let cleaned = strip_metadata("image/gif", &dirty).unwrap();
        assert_eq!(cleaned.bytes, clean);
        assert!(cleaned.removed);
        assert!(!strip_metadata("image/gif", &clean).unwrap().removed);
        assert_eq!(
            strip_metadata("image/gif", &clean[..clean.len() - 1]),
            Err(MediaError::Malformed)
        );
    }

    fn webp_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = kind.to_vec();
        chunk.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
        chunk.extend_from_slice(data);
        if data.len() % 2 == 1 {
            chunk.push(0);
        }
        chunk
    }

    fn webp_file(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = chunks.concat();
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&u32::try_from(body.len() + 4).unwrap().to_le_bytes());
        file.extend_from_slice(b"WEBP");
        file.extend_from_slice(&body);
        file
    }

    #[test]
    fn webp_exif_and_xmp_chunks_and_flags_are_removed() {
        let vp8x = |flags: u8| webp_chunk(b"VP8X", &[flags, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let image = webp_chunk(b"VP8 ", b"frame");
        let dirty = webp_file(&[
            vp8x(0x08 | 0x04 | 0x20),
            image.clone(),
            webp_chunk(b"EXIF", b"GPS"),
            webp_chunk(b"XMP ", b"<x:xmpmeta/>"),
        ]);
        let clean = webp_file(&[vp8x(0x20), image]);
        let cleaned = strip_metadata("image/webp", &dirty).unwrap();
        assert_eq!(cleaned.bytes, clean);
        assert!(cleaned.removed);
        assert!(!strip_metadata("image/webp", &clean).unwrap().removed);
        let mut overrun = clean.clone();
        overrun[4] = 0xFF;
        assert_eq!(
            strip_metadata("image/webp", &overrun),
            Err(MediaError::Malformed)
        );
    }

    #[test]
    fn only_allowlisted_rendering_structure_survives_and_unknown_critical_parts_are_refused() {
        let ihdr = png_chunk(b"IHDR", &[0; 13]);
        let srgb = png_chunk(b"sRGB", &[0]);
        let idat = png_chunk(b"IDAT", b"pixels");
        let iend = png_chunk(b"IEND", b"");
        let dirty = png_file(&[
            ihdr.clone(),
            png_chunk(b"caNv", b"private"),
            png_chunk(b"sPLT", b"palette name\0"),
            png_chunk(b"exIf", b"lowercase exif"),
            srgb.clone(),
            idat.clone(),
            iend.clone(),
        ]);
        let cleaned = strip_metadata("image/png", &dirty).unwrap();
        assert_eq!(
            cleaned.bytes,
            png_file(&[ihdr.clone(), srgb, idat, iend.clone()])
        );
        assert!(cleaned.removed);
        assert_eq!(
            strip_metadata(
                "image/png",
                &png_file(&[ihdr, png_chunk(b"ZZZZ", b""), iend])
            ),
            Err(MediaError::Malformed)
        );

        let jfif = jpeg_segment(0xE0, b"JFIF\0\x01\x01");
        let sos = jpeg_segment(0xDA, &[1, 1, 0, 0, 63, 0]);
        let dirty = jpeg_file(&[
            jfif.clone(),
            jpeg_segment(0xE0, b"JFXX\0thumbnail"),
            jpeg_segment(0xEE, b"Other\0"),
            sos.clone(),
        ]);
        let cleaned = strip_metadata("image/jpeg", &dirty).unwrap();
        assert_eq!(cleaned.bytes, jpeg_file(&[jfif.clone(), sos.clone()]));
        assert_eq!(
            strip_metadata(
                "image/jpeg",
                &jpeg_file(&[jfif, jpeg_segment(0xF0, b"x"), sos])
            ),
            Err(MediaError::Malformed)
        );

        let frame = |inner: &[Vec<u8>]| {
            let mut data = vec![0u8; 16];
            data.extend(inner.concat());
            webp_chunk(b"ANMF", &data)
        };
        let vp8x = webp_chunk(b"VP8X", &[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let anim = webp_chunk(b"ANIM", &[0; 6]);
        let image = webp_chunk(b"VP8L", b"frame");
        let dirty = webp_file(&[
            vp8x.clone(),
            anim.clone(),
            webp_chunk(b"META", b"vendor"),
            frame(&[image.clone(), webp_chunk(b"NOTE", b"in frame")]),
        ]);
        let cleaned = strip_metadata("image/webp", &dirty).unwrap();
        assert_eq!(
            cleaned.bytes,
            webp_file(&[vp8x.clone(), anim.clone(), frame(&[image])])
        );
        let short_frame = webp_file(&[vp8x, anim, webp_chunk(b"ANMF", &[0; 4])]);
        assert_eq!(
            strip_metadata("image/webp", &short_frame),
            Err(MediaError::Malformed)
        );
    }

    #[test]
    fn a_declared_type_must_match_the_magic_bytes() {
        let png = png_file(&[png_chunk(b"IHDR", &[0; 13]), png_chunk(b"IEND", b"")]);
        assert_eq!(
            strip_metadata("image/jpeg", &png),
            Err(MediaError::Mismatch)
        );
        assert_eq!(
            strip_metadata("image/png", b"#!/bin/sh\nrm -rf /"),
            Err(MediaError::Mismatch)
        );
        assert_eq!(
            strip_metadata("image/heic", &png),
            Err(MediaError::Unsupported)
        );
        assert_eq!(strip_metadata("image/png", b""), Err(MediaError::Mismatch));
    }
}
