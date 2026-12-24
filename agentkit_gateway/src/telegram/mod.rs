//! Telegram over the Bot API with long polling: the gateway asks for updates,
//! so it needs neither a public address nor a certificate.

mod markup;

use std::io::Read;
use std::time::Duration;

use serde_json::{json, Value};

use crate::channel::{Channel, FileRef, Inbound, InboundEvent, Outbound, Style};
use markup::{split, split_plain, to_html};

/// Read by the gateway; the agent process does not get to see it.
pub const TOKEN_ENV: &str = "AGENTKIT_TELEGRAM_TOKEN";

pub const DEFAULT_API: &str = "https://api.telegram.org";

/// Telegram holds the request for this long if there is nothing new.
const POLL_SECONDS: u64 = 50;

const TIMEOUT: Duration = Duration::from_secs(120);

/// Limits of the Bot API for bots.
const MAX_DOWNLOAD: u64 = 20 << 20;
const MAX_UPLOAD: u64 = 50 << 20;

/// Longest pause between two attempts to reach Telegram.
const MAX_BACKOFF: u64 = 60;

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

    /// Like [`Telegram::call`], but waits once if Telegram asks to slow down.
    fn call_patiently(&self, method: &str, params: &Value) -> Result<Value, ApiError> {
        match self.call(method, params) {
            Err(ApiError {
                retry_after: Some(seconds),
                ..
            }) => {
                std::thread::sleep(Duration::from_secs(seconds.min(MAX_BACKOFF)));
                self.call(method, params)
            }
            result => result,
        }
    }

    fn result(&self, response: Result<ureq::Response, ureq::Error>) -> Result<Value, ApiError> {
        let (status, response) = match response {
            Ok(response) => (response.status(), response),
            Err(ureq::Error::Status(status, response)) => (status, response),
            Err(e) => return Err(self.failure(0, &e.to_string())),
        };
        let mut body: Value = response
            .into_json()
            .map_err(|e| self.failure(status, &format!("HTTP {status}: {e}")))?;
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
        }
    }

    fn poll(&self, offset: i64) -> Result<Vec<Value>, ApiError> {
        let params = json!({
            "offset": offset,
            "timeout": POLL_SECONDS,
            "allowed_updates": ["message", "callback_query"],
        });
        match self.call("getUpdates", &params)? {
            Value::Array(updates) => Ok(updates),
            _ => Err(self.failure(0, "getUpdates returned no list")),
        }
    }

    fn send_part(
        &self,
        chat: &str,
        part: &str,
        style: Style,
        markup: &Value,
    ) -> Result<Value, String> {
        let mut params = json!({"chat_id": chat, "text": part,
            "link_preview_options": {"is_disabled": true}});
        if !markup.is_null() {
            params["reply_markup"] = markup.clone();
        }
        if style == Style::Markdown {
            let mut formatted = params.clone();
            formatted["text"] = json!(to_html(part));
            formatted["parse_mode"] = json!("HTML");
            match self.call_patiently("sendMessage", &formatted) {
                // Markup Telegram cannot parse: the plain text still arrives.
                Err(e) if e.status == 400 => {}
                result => return result.map_err(|e| e.message),
            }
        }
        self.call_patiently("sendMessage", &params)
            .map_err(|e| e.message)
    }
}

impl Channel for Telegram {
    fn name(&self) -> &str {
        "telegram"
    }

    fn receive(&self, deliver: &mut dyn FnMut(Inbound)) -> Result<(), String> {
        let me = self.call("getMe", &json!({})).map_err(|e| e.message)?;
        eprintln!(
            "[gateway] telegram: connected as @{}",
            me["username"].as_str().unwrap_or("?")
        );
        let (mut offset, mut backoff) = (0, 1);
        loop {
            let updates = match self.poll(offset) {
                Ok(updates) => updates,
                Err(e) if e.status == 401 || e.status == 404 => return Err(e.message),
                Err(e) => {
                    eprintln!("[gateway] {}", e.message);
                    std::thread::sleep(Duration::from_secs(e.retry_after.unwrap_or(backoff)));
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            };
            backoff = 1;
            // The next poll confirms these updates; Telegram then forgets them.
            let ids = updates.iter().filter_map(|u| u["update_id"].as_i64());
            offset = ids.max().map_or(offset, |id| id + 1);
            for update in &updates {
                if let Some(id) = update["callback_query"]["id"].as_str() {
                    // Ends the waiting animation of the button.
                    let _ = self.call("answerCallbackQuery", &json!({"callback_query_id": id}));
                }
            }
            parse_updates(&updates).into_iter().for_each(&mut *deliver);
        }
    }

    fn send(&self, chat: &str, message: Outbound) -> Result<String, String> {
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
            let sent = self.send_part(chat, part, message.style, &markup)?;
            id = sent["message_id"].to_string();
        }
        Ok(id)
    }

    fn edit(&self, chat: &str, message: &str, text: &str) -> Result<(), String> {
        let text = split_plain(text).into_iter().next().unwrap_or_default();
        let params = json!({"chat_id": chat, "message_id": message.parse::<i64>().ok(),
            "text": text, "link_preview_options": {"is_disabled": true}});
        self.call_patiently("editMessageText", &params)
            .map(|_| ())
            .map_err(|e| e.message)
    }

    fn typing(&self, chat: &str) {
        let _ = self.call(
            "sendChatAction",
            &json!({"chat_id": chat, "action": "typing"}),
        );
    }

    fn download(&self, file: &FileRef) -> Result<Vec<u8>, String> {
        let info = self
            .call_patiently("getFile", &json!({"file_id": file.id}))
            .map_err(|e| e.message)?;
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
        let result = match send() {
            Err(ApiError {
                retry_after: Some(seconds),
                ..
            }) => {
                std::thread::sleep(Duration::from_secs(seconds.min(MAX_BACKOFF)));
                send()
            }
            result => result,
        };
        result.map(|_| ()).map_err(|e| e.message)
    }

    fn upload_limit(&self) -> u64 {
        MAX_UPLOAD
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

/// An album arrives as one update per file, with the text at the first one. It
/// becomes a single message again.
fn parse_updates(updates: &[Value]) -> Vec<Inbound> {
    let mut parsed: Vec<Inbound> = Vec::new();
    let mut last_album = &Value::Null;
    for update in updates {
        let Some(inbound) = parse_update(update) else {
            continue;
        };
        let album = &update["message"]["media_group_id"];
        let same_album = !album.is_null() && album == last_album;
        last_album = album;
        let previous = parsed
            .last_mut()
            .filter(|p| same_album && p.chat == inbound.chat && p.sender == inbound.sender);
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
