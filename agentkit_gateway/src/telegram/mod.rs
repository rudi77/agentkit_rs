//! Telegram over the Bot API with long polling: the gateway asks for updates,
//! so it needs neither a public address nor a certificate.

mod markup;

use std::io::Read;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::channel::{Channel, FileRef, Inbound, InboundEvent, Outbound, Style};
use markup::{split, split_plain, to_html};

/// Read by the gateway; the agent process does not get to see it.
pub const TOKEN_ENV: &str = "AGENTKIT_TELEGRAM_TOKEN";

pub const DEFAULT_API: &str = "https://api.telegram.org";

/// Telegram holds the request for this long if there is nothing new.
const POLL_SECONDS: u64 = 50;

/// How long to wait for the next part of an album, and how often at most: other
/// messages wait as well.
const ALBUM_WAIT: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 1000 });
const ALBUM_ROUNDS: usize = 3;

const TIMEOUT: Duration = Duration::from_secs(120);

/// Limits of the Bot API for bots.
const MAX_DOWNLOAD: u64 = 20 << 20;
const MAX_UPLOAD: u64 = 50 << 20;

/// Longest pause between two attempts to reach Telegram.
const MAX_BACKOFF: u64 = 60;

/// How long a message is repeated while Telegram cannot be reached.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 300 });

/// The same for a file. The user reads about a failure and can ask again.
const FILE_PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 30 });

/// The longest wait Telegram may ask for before the call counts as failed.
const MAX_RETRY_AFTER: u64 = 900;

pub struct Telegram {
    api: String,
    token: String,
    http: ureq::Agent,
}

/// A refused or failed call.
struct ApiError {
    /// HTTP status, 0 if there was no answer.
    status: u16,
    message: String,
    /// Seconds to wait, if there were too many calls.
    retry_after: Option<u64>,
    /// Waiting does not help: the token (401, 404) or the address is wrong.
    is_final: bool,
}

impl Telegram {
    pub fn new(api: &str, token: &str) -> Self {
        Telegram {
            api: api.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(20))
                .timeout(TIMEOUT)
                .build(),
        }
    }

    fn url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.api, self.token)
    }

    /// Calls a method and returns its `result`.
    fn call(&self, method: &str, params: &Value) -> Result<Value, ApiError> {
        self.result(self.http.post(&self.url(method)).send_json(params))
    }

    fn result(&self, response: Result<ureq::Response, ureq::Error>) -> Result<Value, ApiError> {
        let (status, response) = match response {
            Ok(response) => (response.status(), response),
            Err(ureq::Error::Status(status, response)) => (status, response),
            Err(e) => {
                use ureq::ErrorKind::{InvalidUrl, UnknownScheme};
                return Err(ApiError {
                    is_final: matches!(e.kind(), InvalidUrl | UnknownScheme),
                    ..self.failure(0, &e.to_string())
                });
            }
        };
        let mut body: Value = response.into_json().map_err(|e| {
            // A cut off success is a lost connection.
            let kind = if status < 300 { 0 } else { status };
            self.failure(kind, &format!("HTTP {status}: {e}"))
        })?;
        if body["ok"] == true {
            return Ok(body["result"].take());
        }
        let description = body["description"].as_str().unwrap_or("unknown error");
        Err(ApiError {
            retry_after: body["parameters"]["retry_after"].as_u64(),
            ..self.failure(status, description)
        })
    }

    /// The token is part of every address, and ureq quotes the address in its
    /// messages. It must not reach the log.
    fn failure(&self, status: u16, message: &str) -> ApiError {
        ApiError {
            status,
            message: format!("Telegram: {}", message.replace(&self.token, "<token>")),
            retry_after: None,
            is_final: matches!(status, 401 | 404),
        }
    }

    fn poll(&self, offset: i64, seconds: u64) -> Result<Vec<Value>, ApiError> {
        let params = json!({
            "offset": offset,
            "timeout": seconds,
            "allowed_updates": ["message", "callback_query"],
        });
        match self.call("getUpdates", &params)? {
            Value::Array(updates) => Ok(updates),
            _ => Err(self.failure(0, "getUpdates returned no list")),
        }
    }

    /// A poll returns with the first update, and the other parts of an album may
    /// follow a moment later. The same offset returns the updates again with
    /// what is new, and Telegram keeps all of them until they are delivered.
    fn complete_albums(&self, offset: i64, mut updates: Vec<Value>) -> Vec<Value> {
        let parts = |updates: &[Value]| updates.iter().filter(|u| !album(u).is_null()).count();
        let mut wait = ALBUM_WAIT;
        for _ in 0..ALBUM_ROUNDS {
            let known = parts(&updates);
            if known == 0 {
                break;
            }
            std::thread::sleep(wait);
            wait = ALBUM_WAIT;
            match self.poll(offset, 0) {
                Ok(more) if more.len() >= updates.len() => {
                    updates = more;
                    if parts(&updates) == known {
                        break;
                    }
                }
                Ok(_) => break,
                Err(e) => {
                    let seconds = e.retry_after.unwrap_or(0).min(MAX_BACKOFF);
                    wait = ALBUM_WAIT.max(Duration::from_secs(seconds));
                }
            }
        }
        updates
    }

    fn send_part(
        &self,
        chat: &str,
        part: &str,
        style: Style,
        markup: &Value,
        patience: Duration,
    ) -> Result<Value, String> {
        let send = |params: &Value| patiently(patience, || self.call("sendMessage", params));
        let mut params = json!({"chat_id": chat, "text": part,
            "link_preview_options": {"is_disabled": true}});
        if !markup.is_null() {
            params["reply_markup"] = markup.clone();
        }
        if style == Style::Markdown {
            let mut formatted = params.clone();
            formatted["text"] = json!(to_html(part));
            formatted["parse_mode"] = json!("HTML");
            match send(&formatted) {
                // Markup Telegram cannot parse: the plain text still arrives.
                Err(e) if e.status == 400 => {}
                result => return result.map_err(|e| e.message),
            }
        }
        send(&params).map_err(|e| e.message)
    }

    fn send_parts(
        &self,
        chat: &str,
        message: Outbound,
        patience: Duration,
    ) -> Result<String, String> {
        let parts = match message.style {
            Style::Plain => split_plain(message.text),
            Style::Markdown => split(message.text),
        };
        let mut id = String::new();
        for (i, part) in parts.iter().enumerate() {
            let mut markup = Value::Null;
            if i + 1 == parts.len() && !message.buttons.is_empty() {
                // One button per row, since the labels can be long.
                let rows: Vec<Value> = message
                    .buttons
                    .iter()
                    .enumerate()
                    .map(|(n, label)| json!([{"text": label, "callback_data": n.to_string()}]))
                    .collect();
                markup = json!({"inline_keyboard": rows});
            }
            let sent = self.send_part(chat, part, message.style, &markup, patience)?;
            id = sent["message_id"].to_string();
        }
        Ok(id)
    }
}

/// Repeats `call` until it works, however long an outage lasts.
fn until_connected<T>(call: impl Fn() -> Result<T, ApiError>) -> Result<T, String> {
    let mut backoff = 1;
    loop {
        match call() {
            Ok(result) => return Ok(result),
            Err(e) if e.is_final => return Err(e.message),
            Err(e) => {
                eprintln!("[gateway] {}", e.message);
                std::thread::sleep(Duration::from_secs(e.retry_after.unwrap_or(backoff)));
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

impl Channel for Telegram {
    fn name(&self) -> &str {
        "telegram"
    }

    fn receive(&self, deliver: &mut dyn FnMut(Inbound)) -> Result<(), String> {
        let me = until_connected(|| self.call("getMe", &json!({})))?;
        let name = me["username"].as_str().unwrap_or("?");
        eprintln!("[gateway] telegram: connected as @{name}");
        let mut offset = 0;
        loop {
            let updates = until_connected(|| self.poll(offset, POLL_SECONDS))?;
            let updates = self.complete_albums(offset, updates);
            // The next poll confirms these updates; Telegram then forgets them.
            let ids = updates.iter().filter_map(|u| u["update_id"].as_i64());
            offset = ids.max().map_or(offset, |id| id + 1);
            for update in &updates {
                if let Some(id) = update["callback_query"]["id"].as_str() {
                    // Ends the waiting animation of the button.
                    let _ = self.call("answerCallbackQuery", &json!({"callback_query_id": id}));
                }
            }
            for mut inbound in parse_updates(&updates) {
                if is_for(name, &mut inbound.event) {
                    deliver(inbound);
                }
            }
        }
    }

    fn send(&self, chat: &str, message: Outbound) -> Result<String, String> {
        self.send_parts(chat, message, PATIENCE)
    }

    fn send_once(&self, chat: &str, message: Outbound) -> Result<String, String> {
        self.send_parts(chat, message, Duration::ZERO)
    }

    fn edit(&self, chat: &str, message: &str, text: &str) -> Result<(), String> {
        let text = split_plain(text).into_iter().next().unwrap_or_default();
        let params = json!({"chat_id": chat, "message_id": message.parse::<i64>().ok(),
            "text": text, "link_preview_options": {"is_disabled": true}});
        let edit = || self.call("editMessageText", &params);
        // Only a short rate limit is waited out: it also comes in normal use.
        let result = match edit() {
            Err(ApiError {
                retry_after: Some(seconds),
                ..
            }) if seconds <= MAX_BACKOFF => {
                std::thread::sleep(Duration::from_secs(seconds));
                edit()
            }
            result => result,
        };
        result.map(|_| ()).map_err(|e| e.message)
    }

    fn typing(&self, chat: &str) {
        let _ = self.call(
            "sendChatAction",
            &json!({"chat_id": chat, "action": "typing"}),
        );
    }

    fn download(&self, file: &FileRef) -> Result<Vec<u8>, String> {
        let params = json!({"file_id": file.id});
        let info =
            patiently(FILE_PATIENCE, || self.call("getFile", &params)).map_err(|e| e.message)?;
        let path = info["file_path"]
            .as_str()
            .ok_or("Telegram offers no download")?;
        let url = format!("{}/file/bot{}/{path}", self.api, self.token);
        let response = self.http.get(&url).call();
        let response = response.map_err(|e| self.failure(0, &e.to_string()).message)?;
        let mut data = Vec::new();
        response
            .into_reader()
            .take(MAX_DOWNLOAD + 1)
            .read_to_end(&mut data)
            .map_err(|e| self.failure(0, &e.to_string()).message)?;
        if data.len() as u64 > MAX_DOWNLOAD {
            return Err(format!("larger than {} MB", MAX_DOWNLOAD >> 20));
        }
        Ok(data)
    }

    /// Always as a document: Telegram compresses what is sent as a photo.
    fn upload(&self, chat: &str, name: &str, data: &[u8]) -> Result<(), String> {
        let (boundary, body) = multipart(chat, name, data);
        let send = || {
            self.result(
                self.http
                    .post(&self.url("sendDocument"))
                    .set(
                        "Content-Type",
                        &format!("multipart/form-data; boundary={boundary}"),
                    )
                    .send_bytes(&body),
            )
        };
        patiently(FILE_PATIENCE, send)
            .map(|_| ())
            .map_err(|e| e.message)
    }

    fn upload_limit(&self) -> u64 {
        MAX_UPLOAD
    }
}

/// Repeats a call for `patience` if Telegram asks to slow down, does not answer or has an
/// error of its own (5xx). If only the response was lost, a message can appear
/// twice, which is better than a lost answer.
fn patiently(
    patience: Duration,
    call: impl Fn() -> Result<Value, ApiError>,
) -> Result<Value, ApiError> {
    let (start, mut backoff) = (Instant::now(), 1);
    loop {
        let error = match call() {
            Err(e) if e.retry_after.is_some() || e.status == 0 || e.status >= 500 => e,
            result => return result,
        };
        let wait = error.retry_after.unwrap_or(0).max(backoff);
        // Checked before the wait: one that Telegram asks for is kept in full.
        if start.elapsed() >= patience || wait > MAX_RETRY_AFTER {
            return Err(error);
        }
        std::thread::sleep(Duration::from_secs(wait));
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// The form for `sendDocument`: (boundary, body).
fn multipart(chat: &str, name: &str, data: &[u8]) -> (String, Vec<u8>) {
    let contains = |boundary: &str| {
        data.windows(boundary.len())
            .any(|w| w == boundary.as_bytes())
    };
    let boundary = (0..)
        .map(|n| format!("agentkit-boundary-{n}"))
        .find(|b| !contains(b))
        .expect("the counter does not end");
    let name: String = name
        .chars()
        .map(|c| if c == '"' || c.is_control() { '_' } else { c })
        .collect();
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n{chat}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"document\"; \
         filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

/// The IDs are numbers in Telegram and strings in the gateway.
fn id(value: &Value) -> Option<String> {
    value.as_i64().map(|n| n.to_string())
}

/// The ID all parts of an album share, `null` for anything else.
fn album(update: &Value) -> &Value {
    &update["message"]["media_group_id"]
}

/// An album arrives as one update per file, with the text at the first one. It
/// becomes a single message again.
fn parse_updates(updates: &[Value]) -> Vec<Inbound> {
    let mut parsed: Vec<Inbound> = Vec::new();
    // Another message can come between two parts of an album.
    let mut albums: Vec<(&Value, usize)> = Vec::new();
    for update in updates {
        let Some(inbound) = parse_update(update) else {
            continue;
        };
        let album = album(update);
        let next = parsed.len();
        let known = albums.iter().find(|(id, _)| *id == album).map(|(_, i)| *i);
        let previous = known
            .and_then(|index| parsed.get_mut(index))
            .filter(|p| p.chat == inbound.chat && p.sender == inbound.sender);
        if previous.is_none() && !album.is_null() {
            albums.push((album, next));
        }
        match (previous.map(|p| &mut p.event), inbound.event) {
            (
                Some(InboundEvent::Message { text, files }),
                InboundEvent::Message {
                    text: more,
                    files: next,
                },
            ) => {
                files.extend(next);
                if !more.is_empty() {
                    *text = format!("{text}\n{more}").trim().to_string();
                }
            }
            (_, event) => parsed.push(Inbound { event, ..inbound }),
        }
    }
    parsed
}

/// In a group a command can name its bot (`/stop@my_bot`). `false`: it names
/// another one. The own name is taken off.
fn is_for(name: &str, event: &mut InboundEvent) -> bool {
    let InboundEvent::Message { text, .. } = event else {
        return true;
    };
    let word = text.trim_start().split(char::is_whitespace).next();
    let word = word.and_then(|word| word.strip_prefix('/'));
    let Some((command, rest)) = word.and_then(|word| word.split_once('@')) else {
        return true;
    };
    let part_of_a_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
    // Without the punctuation in `/stop@my_bot!`.
    let bot = rest
        .split(|c| !part_of_a_name(c))
        .next()
        .unwrap_or_default();
    // `/srv/x@y` is a path.
    if bot.is_empty() || command.is_empty() || !command.chars().all(part_of_a_name) {
        return true;
    }
    let own = bot.eq_ignore_ascii_case(name);
    if own {
        *text = text.replacen(&format!("@{rest}"), "", 1);
    }
    own
}

/// `None` for everything that is neither content nor a click, such as a new
/// member of a group.
fn parse_update(update: &Value) -> Option<Inbound> {
    let click = &update["callback_query"];
    if click.is_object() {
        let message = &click["message"];
        return Some(Inbound {
            chat: id(&message["chat"]["id"])?,
            sender: id(&click["from"]["id"])?,
            event: InboundEvent::Click {
                message: id(&message["message_id"])?,
                option: click["data"].as_str()?.parse().ok()?,
            },
        });
    }
    let message = &update["message"];
    let text = message["text"].as_str().or(message["caption"].as_str());
    let files: Vec<FileRef> = file_of(message).into_iter().collect();
    if text.is_none() && files.is_empty() {
        return None;
    }
    Some(Inbound {
        chat: id(&message["chat"]["id"])?,
        sender: id(&message["from"]["id"])?,
        event: InboundEvent::Message {
            text: text.unwrap_or_default().to_string(),
            files,
        },
    })
}

/// The file of a message. A photo comes in several sizes, the largest last.
fn file_of(message: &Value) -> Option<FileRef> {
    let photo = message["photo"].as_array().and_then(|sizes| sizes.last());
    let kinds = [
        (photo, "photo.jpg"),
        (message.get("document"), "document"),
        (message.get("audio"), "audio.mp3"),
        (message.get("voice"), "voice.ogg"),
        (message.get("video"), "video.mp4"),
        (message.get("video_note"), "video.mp4"),
    ];
    kinds.into_iter().find_map(|(file, default)| {
        let file = file?;
        Some(FileRef {
            id: file["file_id"].as_str()?.to_string(),
            name: file["file_name"].as_str().unwrap_or(default).to_string(),
        })
    })
}

#[cfg(test)]
mod tests;
