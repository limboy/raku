//! Images a prompt names through `@` mentions.
//!
//! Raku delivers attachments as `@path` text. Providers that accept native
//! image content (Antigravity's ACP blocks, Pi's `images` field) also get the
//! bytes, so a vision model sees the picture without spending a tool call to
//! read it. The mention text stays in the prompt either way, so the model
//! still sees the file name and transcripts round-trip unchanged.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use base64::Engine as _;

/// Largest single image attached natively.
pub(crate) const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
/// Most images attached natively to one request; further mentions stay text.
pub(crate) const MAX_IMAGES_PER_REQUEST: usize = 10;
/// Largest combined size of the images attached to one request. The whole
/// request travels as one stdin line, base64 inflating it by a third.
pub(crate) const MAX_TOTAL_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// Most whitespace-separated words one `@` mention may span. Attachment
/// mentions are paths, which can contain spaces (`/tmp/no project.png`).
const MAX_MENTION_WORDS: usize = 16;

/// Punctuation a sentence may put right after a mention (`see @shot.png,`).
const TRAILING_PUNCTUATION: &[char] = &[',', '.', ';', ':', '!', '?', ')', ']', '}', '"', '\''];

/// Every distinct `@` mention at a word start that resolves to an image file
/// within the size limits, in prompt order. A mention may run across spaces up
/// to the next mention; the shortest span naming an existing image wins.
/// Relative paths resolve against the session's `cwd`, never the process's.
pub(crate) fn image_mentions(text: &str, cwd: &Path) -> Vec<(PathBuf, &'static str)> {
    let starts = text
        .char_indices()
        .filter(|&(index, ch)| {
            ch == '@'
                && text[..index]
                    .chars()
                    .next_back()
                    .is_none_or(char::is_whitespace)
        })
        .map(|(index, _)| index + 1)
        .collect::<Vec<_>>();

    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut total_bytes = 0_u64;
    for (position, &start) in starts.iter().enumerate() {
        if found.len() >= MAX_IMAGES_PER_REQUEST {
            break;
        }
        // A mention never reaches into the next one.
        let limit = starts.get(position + 1).map_or(text.len(), |next| next - 1);
        let rest = &text[start..limit];
        let ends = rest
            .char_indices()
            .filter(|&(_, ch)| ch.is_whitespace())
            .map(|(index, _)| index)
            .chain(std::iter::once(rest.len()))
            .take(MAX_MENTION_WORDS);
        'mention: for end in ends {
            let candidate = rest[..end].trim_end();
            let stripped = candidate.trim_end_matches(TRAILING_PUNCTUATION);
            for candidate in [candidate, stripped] {
                let Some((path, mime, len)) = resolve_image(candidate, cwd) else {
                    continue;
                };
                if seen.insert(path.clone()) && total_bytes + len <= MAX_TOTAL_IMAGE_BYTES {
                    total_bytes += len;
                    found.push((path, mime));
                }
                break 'mention;
            }
        }
    }
    found
}

fn resolve_image(candidate: &str, cwd: &Path) -> Option<(PathBuf, &'static str, u64)> {
    if candidate.is_empty() {
        return None;
    }
    let raw = Path::new(candidate);
    let mime = image_mime_for_path(raw)?;
    let path = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        cwd.join(raw)
    };
    let meta = std::fs::metadata(&path).ok()?;
    (meta.is_file() && meta.len() > 0 && meta.len() <= MAX_IMAGE_BYTES).then_some((
        path,
        mime,
        meta.len(),
    ))
}

pub(crate) fn image_mime_for_path(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

/// The mentioned images read and base64-encoded, as `(data, mime)`. A file
/// that vanished or cannot be read since it was resolved is skipped. Blocking
/// I/O: call this on a transport worker, never the UI thread.
pub(crate) fn encoded_images(text: &str, cwd: &Path) -> Vec<(String, &'static str)> {
    image_mentions(text, cwd)
        .into_iter()
        .filter_map(|(path, mime)| {
            let bytes = std::fs::read(&path).ok()?;
            Some((
                base64::engine::general_purpose::STANDARD.encode(bytes),
                mime,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("raku-prompt-images-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn png(path: &Path, len: usize) {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(len.max(8), 0);
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn mentions_resolve_relative_paths_strip_punctuation_and_deduplicate() {
        let dir = scratch("mentions");
        png(&dir.join("shot.png"), 16);
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        png(&dir.join("assets/mock up.png"), 16);
        let prompt = "Compare @shot.png, @assets/mock up.png and @shot.png. \
                      Ignore @missing.png @src/main.rs (also @shot.png)";
        let found = image_mentions(prompt, &dir);
        assert_eq!(
            found,
            vec![
                (dir.join("shot.png"), "image/png"),
                (dir.join("assets/mock up.png"), "image/png"),
            ]
        );
        // A mention never resolves against the process directory.
        assert!(image_mentions("@shot.png", Path::new("/nonexistent")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_caps_bound_the_count_and_total_size() {
        let dir = scratch("caps");
        let mut prompt = String::new();
        for index in 0..MAX_IMAGES_PER_REQUEST + 3 {
            png(&dir.join(format!("{index}.png")), 16);
            prompt.push_str(&format!("@{index}.png "));
        }
        assert_eq!(image_mentions(&prompt, &dir).len(), MAX_IMAGES_PER_REQUEST);

        // Each fits alone; the third would push the request past the total.
        let big = (MAX_TOTAL_IMAGE_BYTES * 2 / 5) as usize;
        assert!(big as u64 <= MAX_IMAGE_BYTES);
        for name in ["big-a", "big-b", "big-c"] {
            png(&dir.join(format!("{name}.png")), big);
        }
        png(&dir.join("small.png"), 16);
        let found = image_mentions("@big-a.png @big-b.png @big-c.png @small.png", &dir);
        assert_eq!(
            found
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>(),
            vec![
                dir.join("big-a.png"),
                dir.join("big-b.png"),
                dir.join("small.png")
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encoded_images_carry_base64_bytes_and_mime() {
        let dir = scratch("encode");
        std::fs::write(dir.join("a.jpg"), b"jpeg-bytes").unwrap();
        let images = encoded_images("look at @a.jpg", &dir);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].1, "image/jpeg");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&images[0].0)
                .unwrap(),
            b"jpeg-bytes"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
