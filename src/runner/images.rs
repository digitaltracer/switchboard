//! Pictures in an agent's own log: what tools returned and what the owner attached. Pages carry
//! only references; one picture is read from its log line when a paired phone asks for it. A
//! picture can't be masked, so the hub gives them to paired phones only, once the owner allows it.

use std::fs::File;
use std::io;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::transcript::{line_end, line_start, read_range};
use crate::proto::ImageRef;

/// Largest picture sent, in bytes: with its encoding it still fits a runner frame.
pub const MAX_BYTES: u64 = 700 * 1024;
/// Longest log line read for the pictures in it.
pub const MAX_LINE: u64 = 16 << 20;
const TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];
/// Enough of a file to find its size in pixels.
const HEADER: usize = 64 * 1024;

/// A picture's type and base64 data in one content block.
fn picture(block: &Value) -> Option<(&str, &str)> {
    let s = |p: &str| block.pointer(p).and_then(Value::as_str);
    let (media, data) = match s("/type")? {
        "image" if s("/source/type") == Some("base64") => {
            (s("/source/media_type")?, s("/source/data")?)
        }
        "input_image" => s("/image_url")?
            .strip_prefix("data:")?
            .split_once(";base64,")?,
        _ => return None,
    };
    let media = TYPES.iter().find(|t| **t == media)?;
    Some((media, data.trim_end_matches('=')))
}

/// Each picture of a log line, with the index of the content block it is in or under.
fn pictures(line: &Value) -> Vec<(usize, &str, &str)> {
    [
        "/message/content",
        "/attachment/prompt",
        "/payload/content",
        "/payload/output",
    ]
    .iter()
    .filter_map(|p| line.pointer(p)?.as_array())
    .flat_map(|blocks| blocks.iter().enumerate())
    .flat_map(|(i, b)| {
        let inner = b.get("content").and_then(Value::as_array);
        std::iter::once(b)
            .chain(inner.into_iter().flatten())
            .filter_map(move |b| picture(b).map(|(media, data)| (i, media, data)))
    })
    .collect()
}

fn id(offset: u64, n: usize, data: &str) -> String {
    let hash = hex::encode(&Sha256::digest(data.as_bytes())[..8]);
    format!("{offset}-{n}-{hash}")
}

/// References to a line's pictures, each with its content block's index.
pub fn refs(line: &Value, offset: u64) -> Vec<(usize, ImageRef)> {
    pictures(line)
        .into_iter()
        .enumerate()
        .map(|(n, (block, media, data))| {
            let size = dimensions(data);
            let r = ImageRef {
                id: id(offset, n, data),
                media_type: media.to_owned(),
                bytes: data.len() as u64 * 3 / 4,
                width: size.map(|s| s.0),
                height: size.map(|s| s.1),
            };
            (block, r)
        })
        .collect()
}

/// The picture `wanted` names, as its type and unpadded base64. None when the log no longer has
/// that same picture there.
pub fn read(path: &Path, wanted: &str) -> io::Result<Option<(String, String)>> {
    let mut parts = wanted.splitn(3, '-');
    let (Some(Ok(offset)), Some(Ok(n))) = (
        parts.next().map(str::parse::<u64>),
        parts.next().map(str::parse::<usize>),
    ) else {
        return Ok(None);
    };
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if offset >= len || line_start(&mut file, offset)? != offset {
        return Ok(None);
    }
    let end = line_end(&mut file, offset, len.min(offset + MAX_LINE))?;
    let Some(end) = end else { return Ok(None) };
    let line = read_range(&mut file, offset, end)?;
    let Ok(line) = serde_json::from_slice::<Value>(&line) else {
        return Ok(None);
    };
    Ok(pictures(&line)
        .get(n)
        .filter(|(_, _, data)| id(offset, n, data) == wanted)
        .map(|(_, media, data)| ((*media).to_owned(), (*data).to_owned())))
}

/// Unpadded base64 with a comma every 16 characters. Text masking runs on everything a runner
/// sends, and a long run of base64 can look like a key; no masking rule matches across a comma.
pub fn wire(data: &str) -> String {
    let mut out = String::with_capacity(data.len() + data.len() / 16 + 1);
    for (i, c) in data.chars().enumerate() {
        if i > 0 && i % 16 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Width and height in pixels, from the start of a PNG or JPEG.
pub(super) fn dimensions(data: &str) -> Option<(u32, u32)> {
    let head = data.get(..data.len().min(HEADER) / 4 * 4)?;
    let b = STANDARD_NO_PAD.decode(head).ok()?;
    let u32_at = |i: usize| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let u16_at = |i: usize| Some(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?));
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((u32_at(16)?, u32_at(20)?));
    }
    if !b.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut i = 2;
    while *b.get(i)? == 0xff {
        let marker = *b.get(i + 1)?;
        // Every start-of-frame, but not the Huffman, arithmetic or reserved markers between them.
        if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            return Some((u16_at(i + 7)?.into(), u16_at(i + 5)?.into()));
        }
        i += 2 + usize::from(u16_at(i + 2)?);
    }
    None
}

#[cfg(test)]
#[path = "images_tests.rs"]
mod tests;
