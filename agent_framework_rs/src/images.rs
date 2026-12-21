//! Inline prompt images live only for the current turn. History, traces and
//! compaction see the text, never the data URLs sent to the model.

use serde_json::{json, Value};
use std::borrow::Cow;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

const MAX_BYTES: usize = 5 * 1024 * 1024;
const MAX_IMAGES: usize = 4;
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Up to four PNG, JPEG, GIF or WebP images, at most 5 MiB each. Clones
/// share the encoded payloads across parallel jobs and structured retries.
#[derive(Clone, Default)]
pub struct PromptImages {
    urls: Vec<Arc<str>>,
    // ACP can interleave text and images. Offsets refer to its original
    // text, before turn context and planning instructions wrap the task.
    offsets: Vec<usize>,
    original: String,
    task: Option<String>,
}

impl PromptImages {
    pub fn is_empty(&self) -> bool {
        self.urls.is_empty()
    }

    pub fn len(&self) -> usize {
        self.urls.len()
    }

    fn check_count(&self) -> Result<(), String> {
        if self.len() >= MAX_IMAGES {
            return Err(format!("At most {MAX_IMAGES} images per prompt."));
        }
        Ok(())
    }

    /// Reads a local file once. The signature determines the media type,
    /// regardless of the extension. Failing to load leaves the list intact.
    pub fn add_file(&mut self, path: &Path) -> Result<(), String> {
        self.check_count()?;
        let read = || -> std::io::Result<Vec<u8>> {
            // Opening a FIFO can block the terminal before a read limit applies.
            if !path.metadata()?.is_file() {
                return Err(std::io::Error::other("expected a regular file"));
            }
            let file = std::fs::File::open(path)?;
            let mut data = Vec::new();
            file.take(MAX_BYTES as u64 + 1).read_to_end(&mut data)?;
            Ok(data)
        };
        let data = read().map_err(|e| format!("Cannot read image {}: {e}", path.display()))?;
        if data.len() > MAX_BYTES {
            return Err("Image exceeds 5 MiB.".into());
        }
        let mime = media_type(&data)?;
        let mut url = format!("data:{mime};base64,");
        url.reserve(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let [a, b, c] = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let digit = |n: u8| ALPHABET[(n & 63) as usize] as char;
            url.push(digit(a >> 2));
            url.push(digit(a << 4 | b >> 4));
            url.push(if chunk.len() > 1 {
                digit(b << 2 | c >> 6)
            } else {
                '='
            });
            url.push(if chunk.len() > 2 { digit(c) } else { '=' });
        }
        self.urls.push(url.into());
        Ok(())
    }

    pub(crate) fn add_inline(&mut self, block: &Value, offset: usize) -> Result<(), String> {
        self.check_count()?;
        let data = block["data"]
            .as_str()
            .ok_or("Image requires base64 data.")?;
        let mime = block["mimeType"]
            .as_str()
            .ok_or("Image requires mimeType.")?;
        let header = validate_base64(data)?;
        if media_type(&header)? != mime {
            return Err("Image data does not match mimeType.".into());
        }
        self.urls.push(format!("data:{mime};base64,{data}").into());
        self.offsets.push(offset);
        Ok(())
    }

    pub(crate) fn set_original(&mut self, text: &str) {
        self.original = text.to_owned();
    }

    pub(crate) fn bind(&mut self, task: &str) {
        if !self.is_empty() && self.task.is_none() {
            self.task = Some(task.to_owned());
        }
    }

    pub(crate) fn request<'a>(&self, messages: &'a [Value]) -> Cow<'a, [Value]> {
        let Some(task) = &self.task else {
            return Cow::Borrowed(messages);
        };
        let mut out = messages.to_vec();
        let mut parts = Vec::new();
        let start = task.rfind(&self.original);
        let mut cursor = 0;
        for (i, url) in self.urls.iter().enumerate() {
            let pos = start
                .zip(self.offsets.get(i))
                .map_or(task.len(), |(s, offset)| s + offset);
            if pos > cursor {
                parts.push(json!({"type": "text", "text": &task[cursor..pos]}));
            }
            parts.push(json!({"type": "image_url", "image_url": {"url": url.as_ref()}}));
            cursor = pos;
        }
        if cursor < task.len() {
            parts.push(json!({"type": "text", "text": &task[cursor..]}));
        }
        // GC can replace the original task with a summary during a long
        // run. Keep the visual input available even in that case.
        if let Some(user) = out
            .iter_mut()
            .rfind(|m| m["role"] == "user" && m["content"] == *task)
        {
            user["content"] = Value::Array(parts);
        } else {
            let mut user = json!({"role": "user"});
            user["content"] = Value::Array(parts);
            out.push(user);
        }
        Cow::Owned(out)
    }
}

fn media_type(data: &[u8]) -> Result<&'static str, String> {
    match data {
        [0x89, b'P', b'N', b'G', 13, 10, 26, 10, ..] => Ok("image/png"),
        [0xff, 0xd8, 0xff, ..] => Ok("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Ok("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Ok("image/webp"),
        _ => Err("Expected a PNG, JPEG, GIF or WebP image.".into()),
    }
}

// Validate the entire encoded input, but only decode enough to identify
// the format. The wire adapters use the original base64 verbatim.
fn validate_base64(data: &str) -> Result<Vec<u8>, String> {
    const INVALID: &str = "Invalid base64 image data.";
    if data.len() > MAX_BYTES.div_ceil(3) * 4 {
        return Err("Image exceeds 5 MiB.".into());
    }
    let digits = data.trim_end_matches('=');
    let padding = data.len() - digits.len();
    if digits.is_empty() || data.len() % 4 != 0 || padding > 2 {
        return Err(INVALID.into());
    }
    if data.len() / 4 * 3 - padding > MAX_BYTES {
        return Err("Image exceeds 5 MiB.".into());
    }
    let mut header = Vec::with_capacity(12);
    let mut bits = 0u16;
    let mut count = 0;
    for ch in digits.bytes() {
        let n = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(INVALID.into()),
        };
        bits = bits << 6 | u16::from(n);
        count += 6;
        if count >= 8 {
            count -= 8;
            if header.len() < 12 {
                header.push((bits >> count) as u8);
            }
        }
    }
    if bits & ((1 << count) - 1) != 0 {
        return Err(INVALID.into());
    }
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{testing::FakeLlm, Agent, Chunk, ToolRegistry};

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    #[test]
    fn inline_images_check_type_encoding_and_size_before_use() {
        let mut images = PromptImages::default();
        for (mime, data) in [
            ("image/png", ""),
            ("image/jpeg", PNG),
            ("text/plain", PNG),
            ("image/png", "iVBORw0KGgo=AAAA"),
            ("image/png", "iVBORw0KGgo#"),
            ("image/png", "iVBORw0KGgp="),
            ("image/png", "iVBORw0KGgo"),
            ("image/png", "data:image/png;base64,iVBORw0KGgo="),
        ] {
            assert!(images
                .add_inline(&json!({"mimeType": mime, "data": data}), 0)
                .is_err());
        }
        let oversized = "A".repeat(MAX_BYTES.div_ceil(3) * 4);
        assert!(validate_base64(&oversized).unwrap_err().contains("5 MiB"));
        assert!(images.is_empty());
        let block = json!({"mimeType":"image/png","data":PNG});
        for _ in 0..MAX_IMAGES {
            images.add_inline(&block, 0).unwrap();
        }
        assert!(images.add_inline(&block, 0).is_err());
    }

    #[test]
    fn local_images_use_signatures_and_standard_base64() {
        let path = std::env::temp_dir().join(format!("image-{}.dat", std::process::id()));
        for (bytes, expected) in [
            (
                b"\x89PNG\r\n\x1a\n".as_slice(),
                "image/png;base64,iVBORw0KGgo=",
            ),
            (b"\xff\xd8\xff\x00", "image/jpeg;base64,/9j/AA=="),
            (b"GIF89a", "image/gif;base64,R0lGODlh"),
            (b"RIFF1234WEBP", "image/webp;base64,UklGRjEyMzRXRUJQ"),
        ] {
            std::fs::write(&path, bytes).unwrap();
            let mut images = PromptImages::default();
            images.add_file(&path).unwrap();
            assert_eq!(images.urls[0].as_ref(), format!("data:{expected}"));
            assert_eq!(
                validate_base64(expected.split_once(',').unwrap().1).unwrap(),
                bytes
            );
        }
        let mut images = PromptImages::default();
        std::fs::write(&path, b"text").unwrap();
        assert!(images.add_file(&path).is_err());
        std::fs::File::create(&path)
            .unwrap()
            .set_len(MAX_BYTES as u64 + 1)
            .unwrap();
        assert!(images.add_file(&path).unwrap_err().contains("5 MiB"));
        std::fs::remove_file(&path).unwrap();
        assert!(images.add_file(&path).is_err());
        assert!(images.is_empty());
    }

    #[test]
    fn images_survive_tool_steps_but_stay_out_of_history_and_the_next_turn() {
        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(0, "id", "unknown", "{}")],
            vec![Chunk::text("done")],
            vec![Chunk::text("next")],
        ]));
        let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
        #[cfg(feature = "ctxman")]
        {
            agent.context = Some(crate::ManagedContext::ephemeral(100_000, llm.clone()).unwrap());
        }
        let mut images = PromptImages::default();
        images
            .add_inline(&json!({"mimeType":"image/png","data":PNG}), 0)
            .unwrap();
        images.set_original("look");
        let answer = agent.with_prompt_images(images, |a| a.run("look"));
        assert_eq!(answer, "done");
        assert!(!format!("{:?}", agent.memory.messages).contains(PNG));
        assert_eq!(agent.run("look"), "next");
        let seen = llm.seen_messages.lock().unwrap();
        for request in &seen[..2] {
            let user = request.iter().find(|m| m["role"] == "user").unwrap();
            assert_eq!(
                user["content"][0]["image_url"]["url"],
                format!("data:image/png;base64,{PNG}")
            );
            assert_eq!(user["content"][1]["text"], "look");
        }
        assert!(!format!("{:?}", seen[2]).contains(PNG));
    }

    #[test]
    fn image_only_prompts_leave_a_nonempty_text_record() {
        let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("answer")]]));
        let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
        #[cfg(feature = "ctxman")]
        {
            agent.context = Some(crate::ManagedContext::ephemeral(100_000, llm.clone()).unwrap());
        }
        let mut images = PromptImages::default();
        images
            .add_inline(&json!({"mimeType":"image/png","data":PNG}), 0)
            .unwrap();
        assert_eq!(agent.with_prompt_images(images, |a| a.run("")), "answer");
        let seen = llm.seen_messages.lock().unwrap();
        let parts = seen[0].last().unwrap()["content"].as_array().unwrap();
        assert!(parts.iter().any(|part| part["type"] == "image_url"));
        let user = agent
            .memory
            .messages
            .iter()
            .find(|m| m["role"] == "user")
            .unwrap();
        assert_eq!(user["content"], "[Image prompt]");
    }
}
