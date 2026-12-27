//! Images live only for the current turn (prompt) or run (`read_file`).
//! History, traces and compaction see the text, never the data URLs sent to
//! the model.

use serde_json::{json, Value};
use std::borrow::Cow;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

const MAX_BYTES: usize = 5 * 1024 * 1024;
const MAX_IMAGES: usize = 4;
const TOO_BIG: &str = "Image exceeds 5 MiB.";
/// Status codes that say the model does not take the image.
const REFUSED: &[&str] = &["400", "404", "413", "415", "422"];
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Up to four PNG, JPEG, GIF or WebP images, at most 5 MiB each. Clones
/// share the encoded payloads across parallel jobs and structured retries.
#[derive(Clone, Default)]
pub struct PromptImages {
    urls: Vec<Arc<str>>,
    // ACP can interleave text and images. Offsets refer to its original
    // text, before turn context and planning instructions wrap the task.
    offsets: Vec<usize>,
    task: Option<String>,
    /// The text is enough for the task, so a model that refuses the images gets
    /// only that, see [`Self::give_up`].
    pub(crate) optional: bool,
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
        let data = read_image(path)?;
        if data.len() > MAX_BYTES {
            return Err(TOO_BIG.into());
        }
        self.urls.push(data_url(media_type(&data)?, &data));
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

    // Account for wrappers as they are composed. Searching the finished
    // prompt would confuse a short user phrase with the same words in a plan.
    pub(crate) fn prepend(&mut self, bytes: usize) {
        if self.task.is_none() {
            for offset in &mut self.offsets {
                *offset += bytes;
            }
        }
    }

    pub(crate) fn bind(&mut self, task: &str) {
        if !self.is_empty() && self.task.is_none() {
            self.task = Some(task.to_owned());
        }
    }

    /// Drops optional images if `error` says that the model refused the request.
    /// Others, such as 401, 429 or 500, have other causes.
    pub(crate) fn give_up(&mut self, error: &str) -> bool {
        let drop = self.optional && !self.is_empty() && has_status(error, REFUSED);
        if drop {
            *self = Self::default();
        }
        drop
    }

    // Error bodies may echo even a truncated or escaped part of the image.
    // Keep the original error for retry decisions, but never publish its body.
    pub(crate) fn event_error<'a>(&self, error: &'a str) -> Cow<'a, str> {
        if self.is_empty() {
            return Cow::Borrowed(error);
        }
        without_details(error).into()
    }

    pub(crate) fn request<'a>(&self, messages: &'a [Value]) -> Cow<'a, [Value]> {
        let Some(task) = &self.task else {
            return Cow::Borrowed(messages);
        };
        let mut out = messages.to_vec();
        // Managed context joins adjacent user blocks with a blank line.
        // Preserve the whole rendered message, including any corrections.
        let location = messages.iter().enumerate().rev().find_map(|(i, m)| {
            let text = m["content"].as_str().filter(|_| m["role"] == "user")?;
            let (start, _) = text.rmatch_indices(task).find(|(pos, _)| {
                let end = pos + task.len();
                (*pos == 0 || text[..*pos].ends_with("\n\n"))
                    && (end == text.len() || text[end..].starts_with("\n\n"))
            })?;
            Some((i, text, start))
        });
        if let Some((i, text, start)) = location {
            out[i]["content"] = self.parts(text, Some((start, task.len())));
        } else if let Some(user) = out
            .iter_mut()
            .rfind(|m| m["role"] == "user" && m["content"].is_string())
        {
            // Compaction can remove the planning turn. Keep the images
            // before the current instructions without replaying the old task.
            user["content"] = self.parts(user["content"].as_str().unwrap(), None);
        } else {
            let i = out.iter().take_while(|m| m["role"] == "system").count();
            out.insert(i, json!({"role":"user","content":self.parts("", None)}));
        }
        Cow::Owned(out)
    }

    fn parts(&self, text: &str, task: Option<(usize, usize)>) -> Value {
        let mut parts = Vec::new();
        let mut cursor = 0;
        for (i, url) in self.urls.iter().enumerate() {
            let pos = task.map_or(0, |(start, len)| {
                start + self.offsets.get(i).copied().unwrap_or(len)
            });
            if pos > cursor {
                parts.push(json!({"type": "text", "text": &text[cursor..pos]}));
            }
            parts.push(json!({"type": "image_url", "image_url": {"url": url.as_ref()}}));
            cursor = pos;
        }
        if cursor < text.len() {
            parts.push(json!({"type": "text", "text": &text[cursor..]}));
        }
        Value::Array(parts)
    }
}

/// The images `read_file` showed in this run. The provider formats share no
/// way to put an image into a tool result, so [`Self::request`] sends them in a
/// user message behind the results.
#[derive(Default)]
pub(crate) struct ToolImages(Vec<ToolImage>);

struct ToolImage {
    call_id: String,
    path: String,
    /// `None` once the model refused it.
    url: Option<Arc<str>>,
}

impl ToolImages {
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    fn shown(&self) -> usize {
        self.0.iter().filter(|image| image.url.is_some()).count()
    }

    /// Only the latest [`MAX_IMAGES`] stay: every step sends them again.
    pub(crate) fn add(&mut self, call_id: &str, (path, url): (String, Arc<str>)) {
        self.0.push(ToolImage {
            call_id: call_id.to_owned(),
            path,
            url: Some(url),
        });
        if self.shown() > MAX_IMAGES {
            let oldest = self.0.iter().position(|image| image.url.is_some());
            self.0.remove(oldest.unwrap());
        }
    }

    /// Like [`PromptImages::give_up`], but the images are always optional: the
    /// model chose to open them. Some servers answer 500 to an image their
    /// model cannot read.
    pub(crate) fn give_up(&mut self, error: &str) -> bool {
        let refused = has_status(error, REFUSED) || has_status(error, &["500", "501"]);
        let drop = self.shown() > 0 && refused;
        if drop {
            for image in &mut self.0 {
                image.url = None;
            }
        }
        drop
    }

    /// Like [`PromptImages::event_error`].
    pub(crate) fn event_error<'a>(&self, error: Cow<'a, str>) -> Cow<'a, str> {
        if self.shown() == 0 {
            return error;
        }
        without_details(&error).into()
    }

    /// Adds the images behind the block of tool results that holds their call.
    /// An image whose result left the context leaves with it.
    pub(crate) fn request<'a>(&self, messages: Cow<'a, [Value]>) -> Cow<'a, [Value]> {
        if self.0.is_empty() {
            return messages;
        }
        let mut out = Vec::with_capacity(messages.len() + 1);
        let mut images: Vec<&ToolImage> = Vec::new();
        for message in messages.iter() {
            if message["role"] == "tool" {
                let id = message["tool_call_id"].as_str();
                let of_call = |image: &&ToolImage| Some(image.call_id.as_str()) == id;
                images.extend(self.0.iter().filter(of_call));
            } else if !images.is_empty() {
                out.push(image_message(&std::mem::take(&mut images)));
            }
            out.push(message.clone());
        }
        if !images.is_empty() {
            out.push(image_message(&images));
        }
        Cow::Owned(out)
    }
}

fn image_message(images: &[&ToolImage]) -> Value {
    let mut parts = Vec::new();
    for ToolImage { path, url, .. } in images {
        parts.push(match url {
            Some(_) => json!({"type": "text", "text": format!("[Image from read_file: {path}]")}),
            None => json!({"type": "text", "text": format!(
                "[The model refused the image {path}. You cannot see it: say so instead of \
                 guessing what it shows.]"
            )}),
        });
        if let Some(url) = url {
            parts.push(json!({"type": "image_url", "image_url": {"url": url.as_ref()}}));
        }
    }
    // Servers of text-only models may accept nothing but a plain string.
    if images.iter().all(|image| image.url.is_none()) {
        let lines: Vec<_> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
        return json!({"role": "user", "content": lines.join("\n")});
    }
    json!({"role": "user", "content": parts})
}

/// A description (type and size) and the data URL of the image at `path`.
/// `None`: the file is not an image a model can read.
pub(crate) fn load(path: &Path) -> Result<Option<(String, Arc<str>)>, String> {
    let data = read_image(path)?;
    let Ok(mime) = media_type(&data) else {
        return Ok(None);
    };
    if data.len() > MAX_BYTES {
        return Err(TOO_BIG.into());
    }
    let description = format!("{mime}, {} bytes", data.len());
    Ok(Some((description, data_url(mime, &data))))
}

/// Reads at most one byte more than allowed, so the caller can tell that the
/// file is too big.
fn read_image(path: &Path) -> Result<Vec<u8>, String> {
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
    read().map_err(|e| format!("Cannot read image {}: {e}", path.display()))
}

fn data_url(mime: &str, data: &[u8]) -> Arc<str> {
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
    url.into()
}

fn has_status(error: &str, codes: &[&str]) -> bool {
    error
        .strip_prefix("HTTP ")
        .is_some_and(|e| codes.iter().any(|code| e.starts_with(code)))
}

fn without_details(error: &str) -> String {
    let status = error
        .strip_prefix("HTTP ")
        .and_then(|s| s.get(..3))
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()));
    match status {
        Some(code) => format!("HTTP {code}: Image request failed. Provider details withheld."),
        None => "Image request failed. Provider details withheld.".into(),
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
        return Err(TOO_BIG.into());
    }
    let digits = data.trim_end_matches('=');
    let padding = data.len() - digits.len();
    if digits.is_empty() || data.len() % 4 != 0 || padding > 2 {
        return Err(INVALID.into());
    }
    if data.len() / 4 * 3 - padding > MAX_BYTES {
        return Err(TOO_BIG.into());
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
        use std::io::{Seek, Write};

        let path = std::env::temp_dir().join(format!("image-{}.dat", std::process::id()));
        let mut file = std::fs::File::create_new(&path).unwrap();
        for (bytes, expected) in [
            (
                b"\x89PNG\r\n\x1a\n".as_slice(),
                "image/png;base64,iVBORw0KGgo=",
            ),
            (b"\xff\xd8\xff\x00", "image/jpeg;base64,/9j/AA=="),
            (b"GIF89a", "image/gif;base64,R0lGODlh"),
            (b"RIFF1234WEBP", "image/webp;base64,UklGRjEyMzRXRUJQ"),
        ] {
            file.rewind().unwrap();
            file.set_len(0).unwrap();
            file.write_all(bytes).unwrap();
            let mut images = PromptImages::default();
            images.add_file(&path).unwrap();
            assert_eq!(images.urls[0].as_ref(), format!("data:{expected}"));
            assert_eq!(
                validate_base64(expected.split_once(',').unwrap().1).unwrap(),
                bytes
            );
        }
        let mut images = PromptImages::default();
        file.rewind().unwrap();
        file.write_all(b"text").unwrap();
        assert!(images.add_file(&path).is_err());
        file.set_len(MAX_BYTES as u64 + 1).unwrap();
        drop(file);
        assert!(images.add_file(&path).unwrap_err().contains("5 MiB"));
        std::fs::remove_file(&path).unwrap();
        assert!(images.add_file(&path).is_err());
        assert!(images.is_empty());
    }

    #[test]
    fn images_are_removed_when_the_callback_unwinds() {
        let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("next")]]));
        let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
        let mut images = PromptImages::default();
        images
            .add_inline(&json!({"mimeType":"image/png","data":PNG}), 0)
            .unwrap();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            agent.with_prompt_images(images, |a| {
                a.run_with_events("look", None, |_| panic!("callback failed"))
            })
        }));
        assert!(panic.is_err());
        assert_eq!(agent.run("unrelated"), "next");
        assert!(!format!("{:?}", llm.seen_messages.lock().unwrap()).contains(PNG));
    }

    #[cfg(feature = "ctxman")]
    #[test]
    fn images_preserve_an_immediate_correction_in_managed_context() {
        let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("ok")]]));
        let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
        agent.context = Some(crate::ManagedContext::ephemeral(100_000, llm.clone()).unwrap());
        let mut images = PromptImages::default();
        images
            .add_inline(&json!({"mimeType":"image/png","data":PNG}), 4)
            .unwrap();
        let handle = agent.run_handle();
        handle.prepare_input(None, agent.max_steps);
        handle.inject_user_message("wait").unwrap();
        agent.with_prompt_images(images, |a| a.run("edit"));
        let seen = llm.seen_messages.lock().unwrap();
        let users: Vec<_> = seen[0].iter().filter(|m| m["role"] == "user").collect();
        assert_eq!(users.len(), 1);
        let parts = &users[0]["content"];
        assert_eq!(parts[0]["text"], "edit");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[2]["text"], "\n\nwait");
    }

    #[test]
    fn images_do_not_repeat_compacted_planning_instructions() {
        let mut images = PromptImages::default();
        images
            .add_inline(&json!({"mimeType":"image/png","data":PNG}), 2)
            .unwrap();
        images.bind("Only make a plan");
        let messages = [
            json!({"role":"system","content":"Summary"}),
            json!({"role":"user","content":"Execute step two"}),
            json!({"role":"assistant","content":null,"tool_calls":[]}),
            json!({"role":"tool","content":"result"}),
        ];
        let request = images.request(&messages);
        assert_eq!(request.len(), messages.len());
        assert_eq!(&request[2..], &messages[2..]);
        assert_eq!(request[1]["content"][0]["type"], "image_url");
        assert_eq!(request[1]["content"][1]["text"], "Execute step two");
        assert!(!format!("{request:?}").contains("Only make a plan"));
    }

    #[test]
    fn images_follow_turn_context_and_precede_the_actual_plan_text() {
        let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("[]")]]));
        let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
        agent.turn_context = Some(Arc::new(|_| Some("Plan 📋".into())));
        let mut images = PromptImages::default();
        images
            .add_inline(&json!({"mimeType":"image/png","data":PNG}), 0)
            .unwrap();
        agent.with_prompt_images(images, |a| {
            crate::run_with_strategy(
                a,
                "Plan",
                &crate::EventBus::new(),
                -1,
                None,
                &crate::RunStrategy::Planning(Default::default()),
            )
        });
        let seen = llm.seen_messages.lock().unwrap();
        let parts = &seen[0].last().unwrap()["content"];
        assert!(parts[0]["text"].as_str().unwrap().ends_with("Plan 📋\n\n"));
        assert_eq!(parts[1]["type"], "image_url");
        assert!(parts[2]["text"].as_str().unwrap().starts_with("Plan\n\n"));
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

    fn reading_agent(dir: &Path, llm: Arc<dyn crate::Llm>) -> Agent {
        let mut tools = ToolRegistry::new();
        let coding = crate::CodingTools::new(dir.to_str().unwrap(), false);
        coding.register(&mut tools, Some(&["read_file"]));
        Agent::new(llm, tools)
    }

    fn workspace(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("images-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..=MAX_IMAGES {
            std::fs::write(dir.join(format!("{i}.png")), b"\x89PNG\r\n\x1a\n").unwrap();
        }
        std::fs::write(dir.join("notes.txt"), "text").unwrap();
        std::fs::write(dir.join("data.bin"), b"\xff\x00").unwrap();
        dir
    }

    fn read(index: usize, path: &str) -> Chunk {
        let args = json!({ "path": path }).to_string();
        Chunk::tool(index, &format!("call-{path}"), "read_file", &args)
    }

    fn image_paths(request: &[Value]) -> Vec<String> {
        let parts = request.iter().filter_map(|m| m["content"].as_array());
        let parts: Vec<_> = parts.flatten().collect();
        parts
            .windows(2)
            .filter(|pair| pair[1]["type"] == "image_url")
            .map(|pair| pair[0]["text"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn read_file_shows_images_behind_the_results_but_not_in_history() {
        let dir = workspace("shown");
        let llm = Arc::new(FakeLlm::new(vec![
            vec![read(0, "0.png"), read(1, "notes.txt")],
            vec![Chunk::text("a red dot")],
            vec![Chunk::text("next")],
        ]));
        let mut agent = reading_agent(&dir, llm.clone());
        #[cfg(feature = "ctxman")]
        {
            agent.context = Some(crate::ManagedContext::ephemeral(100_000, llm.clone()).unwrap());
        }
        assert_eq!(agent.run("look"), "a red dot");
        let history = format!("{:?}", agent.memory.messages);
        assert!(history.contains("[Image: 0.png (image/png, 8 bytes)"));
        assert!(!history.contains("base64"));

        agent.run("next");
        let seen = llm.seen_messages.lock().unwrap();
        let [.., first, second, shown] = seen[1].as_slice() else {
            panic!("too few messages");
        };
        assert_eq!(
            (&first["role"], &second["role"]),
            (&json!("tool"), &json!("tool"))
        );
        assert_eq!(shown["role"], "user");
        assert_eq!(shown["content"][0]["text"], "[Image from read_file: 0.png]");
        assert_eq!(
            shown["content"][1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
        assert!(!format!("{:?}", seen[2]).contains("base64"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_gif_that_is_valid_utf8_is_shown_but_text_with_its_signature_is_read() {
        let dir = workspace("gif");
        // One pixel without a color table: every byte is ASCII.
        let gif = b"GIF87a\x01\0\x01\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";
        assert!(std::str::from_utf8(gif).is_ok());
        std::fs::write(dir.join("dot.gif"), gif).unwrap();
        std::fs::write(dir.join("format.txt"), "GIF89a is a signature").unwrap();
        let coding = crate::CodingTools::new(dir.to_str().unwrap(), false);
        let read = |path| crate::tools::track_call(|| coding.read_file_range(path, None, None));

        let (result, _, image) = read("dot.gif");
        assert!(result.unwrap().starts_with("[Image: dot.gif (image/gif"));
        assert!(image.is_some());
        let (result, _, image) = read("format.txt");
        assert_eq!(result.unwrap(), "GIF89a is a signature");
        assert!(image.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_the_latest_images_from_read_file_stay_in_the_request() {
        let dir = workspace("latest");
        let names: Vec<_> = (0..=MAX_IMAGES).map(|i| format!("{i}.png")).collect();
        let mut script: Vec<_> = names.iter().map(|name| vec![read(0, name)]).collect();
        script.push(vec![Chunk::text("done")]);
        let llm = Arc::new(FakeLlm::new(script));
        assert_eq!(reading_agent(&dir, llm.clone()).run("look"), "done");
        let seen = llm.seen_messages.lock().unwrap();
        let expected: Vec<_> = names[1..]
            .iter()
            .map(|name| format!("[Image from read_file: {name}]"))
            .collect();
        assert_eq!(image_paths(seen.last().unwrap()), expected);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Refuses images like a server whose model reads only text.
    struct TextOnly {
        inner: FakeLlm,
        error: &'static str,
    }

    impl crate::Llm for TextOnly {
        fn complete(&self, m: &[Value], t: Option<&[Value]>) -> Result<crate::Message, String> {
            self.inner.complete(m, t)
        }

        fn stream(
            &self,
            m: &[Value],
            t: Option<&[Value]>,
        ) -> Result<crate::llm::ChunkStream, String> {
            if json!(m).to_string().contains("image_url") {
                return Err(self.error.into());
            }
            self.inner.stream(m, t)
        }
    }

    #[test]
    fn a_model_that_refuses_an_image_from_read_file_is_told_and_goes_on() {
        let dir = workspace("refused");
        for error in ["HTTP 400: no images", "HTTP 500: no vision"] {
            let llm = Arc::new(TextOnly {
                inner: FakeLlm::new(vec![
                    vec![read(0, "0.png")],
                    vec![Chunk::text("I cannot see it")],
                ]),
                error,
            });
            let mut agent = reading_agent(&dir, llm.clone());
            agent.retry_backoff_ms = 0;
            assert_eq!(agent.run("look"), "I cannot see it", "{error}");
            let seen = llm.inner.seen_messages.lock().unwrap();
            let note = seen[1].last().unwrap()["content"].as_str().unwrap();
            assert!(note.contains("refused the image 0.png"), "{note}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_file_keeps_its_soft_error_without_an_image_to_show() {
        let dir = workspace("soft");
        let coding = crate::CodingTools::new(dir.to_str().unwrap(), false);
        let read = |path| coding.read_file_range(path, None, None);
        // Nobody could show an image outside of an agent's call.
        assert!(read("0.png").unwrap().starts_with("ERROR:"));
        let (result, _, image) = crate::tools::track_call(|| read("data.bin"));
        assert!(result.unwrap().starts_with("ERROR:") && image.is_none());

        let file = std::fs::File::options().write(true).open(dir.join("0.png"));
        file.unwrap().set_len(MAX_BYTES as u64 + 1).unwrap();
        let (result, _, image) = crate::tools::track_call(|| read("0.png"));
        assert!(result.unwrap_err().contains("5 MiB") && image.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
