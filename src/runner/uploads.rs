//! Pictures the owner sends an agent from a paired phone. An agent takes text only, so a picture
//! is kept in the runner's own private folder and the message names its path. Its file name
//! carries a hash of it and its size, so sending the same one twice is the same file.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use regex::Regex;
use sha2::{Digest, Sha256};

use super::images::{self, MAX_BYTES};
use crate::proto::ImageRef;

/// Most pictures one message may carry.
pub const MAX_PER_MESSAGE: usize = 4;
/// How long a picture is kept; an agent reads it when it takes the message in.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
/// Before the path, on a line of its own at the end of the message.
const LINE: &str = "Attached image: ";
/// Marks an `ImageRef` id as one of these.
const REF: &str = "up-";

static NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[0-9a-f]{16}-(\d{1,5})x(\d{1,5})\.(png|jpg|gif|webp)\z").unwrap()
});

/// The runner's folder of them, `uploads` in its state folder.
pub struct Uploads(PathBuf);

impl Uploads {
    pub fn new(state_dir: &Path) -> Self {
        Self(state_dir.join("uploads"))
    }

    /// Keeps a picture, readable by the owner only, and returns its name.
    pub fn put(&self, data: &str) -> Result<String, String> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let data = data.trim_end_matches('=');
        if data.len() as u64 * 3 / 4 > MAX_BYTES {
            return Err("the picture is too large".into());
        }
        let bytes = STANDARD_NO_PAD
            .decode(data)
            .map_err(|_| "the picture came damaged")?;
        let ext = kind(&bytes).ok_or("only PNG, JPEG, GIF and WebP pictures can be sent")?;
        let (w, h) = images::dimensions(data).unwrap_or_default();
        let hash = hex::encode(&Sha256::digest(&bytes)[..8]);
        let name = format!("{hash}-{w}x{h}.{ext}");
        if !NAME.is_match(&name) {
            return Err("the picture is too large".into());
        }
        let keep = || -> io::Result<()> {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.0)?;
            self.prune();
            let tmp = self.0.join(format!(".{name}.{}", super::random_id()));
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&bytes)?;
            std::fs::rename(&tmp, self.0.join(&name))
        };
        keep().map_err(|e| format!("keeping the picture: {e}"))?;
        Ok(name)
    }

    /// Drops pictures kept long enough.
    pub fn prune(&self) {
        for e in std::fs::read_dir(&self.0).into_iter().flatten().flatten() {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|d| d > KEEP));
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    fn path(&self, name: &str) -> Option<PathBuf> {
        let path = self.0.join(name);
        (NAME.is_match(name) && path.is_file()).then_some(path)
    }

    /// `text` with a line naming each picture; none when one isn't here any more.
    pub fn message(&self, text: &str, names: &[String]) -> Option<String> {
        let mut out = text.trim_end().to_owned();
        for (i, name) in names.iter().enumerate() {
            let path = self.path(name)?;
            out.push_str(if i == 0 { "\n\n" } else { "\n" });
            out.push_str(&format!("{LINE}{}", path.display()));
        }
        Some(out)
    }

    /// The picture an `ImageRef` id names, as its type and unpadded base64, when it is one of
    /// these and still kept.
    pub fn read(&self, id: &str) -> Option<(String, String)> {
        let path = self.path(id.strip_prefix(REF)?)?;
        let bytes = std::fs::read(path).ok()?;
        let media = media(kind(&bytes)?);
        Some((media.into(), STANDARD_NO_PAD.encode(bytes)))
    }
}

/// A logged message without the lines `message` added, and references to their pictures.
pub fn split(text: &str) -> (&str, Vec<ImageRef>) {
    let mut rest = text.trim_end();
    let mut refs = Vec::new();
    loop {
        let (head, last) = rest.rsplit_once('\n').unwrap_or(("", rest));
        let name = last
            .strip_prefix(LINE)
            .and_then(|p| p.rsplit_once("/uploads/"))
            .map(|(_, name)| name);
        let Some(c) = name.and_then(|n| NAME.captures(n)) else {
            break;
        };
        let px = |i: usize| c[i].parse().ok().filter(|n| *n > 0);
        refs.push(ImageRef {
            id: format!("{REF}{}", &c[0]),
            media_type: media(&c[3]).into(),
            bytes: 0,
            width: px(1),
            height: px(2),
        });
        rest = head.trim_end();
    }
    refs.reverse();
    (rest, refs)
}

/// The file extension its first bytes say.
fn kind(b: &[u8]) -> Option<&'static str> {
    match b {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("png"),
        [0xff, 0xd8, 0xff, ..] => Some("jpg"),
        [b'G', b'I', b'F', b'8', ..] => Some("gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("webp"),
        _ => None,
    }
}

fn media(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "image/jpeg",
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn png(w: u32, h: u32) -> String {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        b.extend(w.to_be_bytes());
        b.extend(h.to_be_bytes());
        b.extend([7; 40]);
        STANDARD_NO_PAD.encode(b)
    }

    #[test]
    fn a_picture_is_kept_privately_named_in_the_message_and_shown_again() {
        let dir = tempfile::tempdir().unwrap();
        let up = Uploads::new(dir.path());
        let (a, b) = (up.put(&png(30, 60)).unwrap(), up.put(&png(5, 4)).unwrap());
        assert_eq!(up.put(&png(30, 60)).unwrap(), a, "the same one is one file");
        let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.path().join("uploads")), 0o700);
        assert_eq!(mode(&dir.path().join("uploads").join(&a)), 0o600);

        let sent = up.message("this looks off", &[a.clone(), b]).unwrap();
        let path = dir.path().join("uploads").join(&a);
        assert!(sent.contains(&format!("\nAttached image: {}\n", path.display())));
        let (text, refs) = split(&sent);
        assert_eq!(text, "this looks off");
        assert_eq!(
            refs.iter().map(|r| (r.width, r.height)).collect::<Vec<_>>(),
            [(Some(30), Some(60)), (Some(5), Some(4))]
        );
        let (media, data) = up.read(&refs[0].id).unwrap();
        assert_eq!((media.as_str(), data), ("image/png", png(30, 60)));
    }

    #[test]
    fn nothing_outside_its_folder_is_named_or_read() {
        let dir = tempfile::tempdir().unwrap();
        let up = Uploads::new(dir.path());
        let name = up.put(&png(1, 1)).unwrap();
        std::fs::write(dir.path().join("secret.png"), "x").unwrap();
        for bad in ["../secret.png", "secret.png", "", &format!("x/{name}")] {
            assert!(up.message("hi", &[bad.to_string()]).is_none(), "{bad}");
            assert!(up.read(&format!("up-{bad}")).is_none(), "{bad}");
        }
        assert!(up.read(&name).is_none(), "only by its reference");
    }

    #[test]
    fn only_pictures_of_a_sendable_size_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let up = Uploads::new(dir.path());
        assert!(up.put(&STANDARD_NO_PAD.encode("#!/bin/sh")).is_err());
        assert!(up.put("not base64!").is_err());
        assert!(up.put(&"A".repeat(1 << 20)).is_err());
        assert!(!dir.path().join("uploads").exists());
    }

    #[test]
    fn other_text_is_left_as_it_was() {
        for t in [
            "hi",
            "Attached image: /etc/passwd",
            "Attached image: /x/uploads/../a.png",
            "",
        ] {
            assert_eq!(split(t), (t, vec![]));
        }
    }

    #[test]
    fn old_pictures_go() {
        let dir = tempfile::tempdir().unwrap();
        let up = Uploads::new(dir.path());
        let (old, new) = (up.put(&png(1, 1)).unwrap(), up.put(&png(2, 2)).unwrap());
        let f = std::fs::File::open(dir.path().join("uploads").join(&old)).unwrap();
        f.set_modified(SystemTime::now() - KEEP - Duration::from_secs(60))
            .unwrap();
        up.prune();
        assert!(up.path(&old).is_none() && up.path(&new).is_some());
    }
}
