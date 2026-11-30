use std::collections::BTreeMap;

use crate::error::ImageError;
use crate::types::FileEntry;

const BLOCK_SIZE: usize = 512;
const MAX_NAME_LEN: usize = 100;
const MAX_PREFIX_LEN: usize = 155;
const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn build_tar(files: &BTreeMap<String, FileEntry>) -> Result<Vec<u8>, ImageError> {
    let mut out = Vec::new();
    for (path, entry) in files {
        let data = entry.bytes()?;
        let mode = if entry.executable { 0o755 } else { 0o644 };
        let header = make_tar_header(path, mode, data.len())?;
        out.extend_from_slice(&header);
        out.extend_from_slice(&data);
        let rem = data.len() % BLOCK_SIZE;
        if rem != 0 {
            out.resize(out.len() + (BLOCK_SIZE - rem), 0);
        }
    }
    out.resize(out.len() + BLOCK_SIZE * 2, 0);
    Ok(out)
}

pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64_TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>, ImageError> {
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if !cleaned.len().is_multiple_of(4) {
        return Err(ImageError::InvalidEncoding(
            "base64 length must be a multiple of 4".to_owned(),
        ));
    }
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    let (chunks, _) = cleaned.as_chunks::<4>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunks.len();
        decode_quad(chunk, is_last, &mut out)?;
    }
    Ok(out)
}

fn decode_quad(chunk: &[u8], is_last: bool, out: &mut Vec<u8>) -> Result<(), ImageError> {
    let v0 = b64_val(chunk[0])?;
    let v1 = b64_val(chunk[1])?;
    out.push((v0 << 2) | (v1 >> 4));
    if chunk[2] == b'=' {
        if !is_last || chunk[3] != b'=' {
            return Err(ImageError::InvalidEncoding("invalid base64 padding".to_owned()));
        }
        return Ok(());
    }
    let v2 = b64_val(chunk[2])?;
    out.push((v1 << 4) | (v2 >> 2));
    if chunk[3] == b'=' {
        if !is_last {
            return Err(ImageError::InvalidEncoding("invalid base64 padding".to_owned()));
        }
        return Ok(());
    }
    let v3 = b64_val(chunk[3])?;
    out.push((v2 << 6) | v3);
    Ok(())
}

fn b64_val(byte: u8) -> Result<u8, ImageError> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(ImageError::InvalidEncoding(format!(
            "invalid base64 byte 0x{byte:02x}"
        ))),
    }
}

fn make_tar_header(path: &str, mode: u32, size: usize) -> Result<[u8; BLOCK_SIZE], ImageError> {
    let (prefix, name) = split_ustar_path(path)?;
    let mut header = [0u8; BLOCK_SIZE];
    write_bytes(&mut header[0..100], name.as_bytes());
    write_octal(&mut header[100..108], u64::from(mode), 7)?;
    write_octal(&mut header[108..116], 0, 7)?;
    write_octal(&mut header[116..124], 0, 7)?;
    write_octal(&mut header[124..136], size as u64, 11)?;
    write_octal(&mut header[136..148], 0, 11)?;
    header[148..156].fill(b' ');
    header[156] = b'0';
    write_bytes(&mut header[257..263], b"ustar\0");
    write_bytes(&mut header[263..265], b"00");
    write_bytes(&mut header[345..500], prefix.as_bytes());
    let checksum: u64 = header.iter().map(|&b| u64::from(b)).sum();
    write_octal(&mut header[148..155], checksum, 6)?;
    header[155] = b' ';
    Ok(header)
}

fn split_ustar_path(path: &str) -> Result<(&str, &str), ImageError> {
    if path.len() <= MAX_NAME_LEN {
        return Ok(("", path));
    }
    let split_at = path
        .match_indices('/')
        .map(|(idx, _)| idx)
        .find(|&idx| idx <= MAX_PREFIX_LEN && path.len() - idx - 1 <= MAX_NAME_LEN)
        .ok_or_else(|| ImageError::Archive(format!("path too long for ustar: {path}")))?;
    Ok((&path[..split_at], &path[split_at + 1..]))
}

fn write_bytes(dest: &mut [u8], src: &[u8]) {
    let len = dest.len().min(src.len());
    dest[..len].copy_from_slice(&src[..len]);
}

fn write_octal(dest: &mut [u8], value: u64, digits: usize) -> Result<(), ImageError> {
    let encoded = format!("{value:0digits$o}");
    if encoded.len() > digits || dest.len() < digits + 1 {
        return Err(ImageError::Archive(format!(
            "octal value {value} overflows field"
        )));
    }
    dest[..digits].copy_from_slice(encoded.as_bytes());
    dest[digits] = 0;
    Ok(())
}
