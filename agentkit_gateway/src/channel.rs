//! The seam between the gateway and a chat client.

/// A file waiting on the servers of the chat client.
#[derive(Clone, Debug, PartialEq)]
pub struct FileRef {
    pub id: String,
    /// As sent by the user, so it is not a safe path.
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum InboundEvent {
    Message {
        text: String,
        files: Vec<FileRef>,
    },
    /// A click on button number `option` of the message `message`.
    Click {
        message: String,
        option: usize,
    },
}

/// Something a person did in a chat. `sender` decides about the permission,
/// `chat` about the session.
#[derive(Clone, Debug, PartialEq)]
pub struct Inbound {
    pub chat: String,
    pub sender: String,
    pub event: InboundEvent,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Style {
    /// Shown character by character. Used wherever the text decides about an
    /// approval: formatting could hide a part of a command.
    Plain,
    Markdown,
}

#[derive(Clone, Copy, Debug)]
pub struct Outbound<'a> {
    pub text: &'a str,
    pub style: Style,
    /// Labels; a click reports the index.
    pub buttons: &'a [String],
}

/// One chat client. Everything specific to it (transport, message length,
/// markup, rate limits) stays behind this trait. The calls block; each chat
/// calls them from its own thread.
pub trait Channel: Send + Sync {
    /// Shown in log lines.
    fn name(&self) -> &str;

    /// Delivers events until the connection fails for good. Temporary errors
    /// are retried inside.
    fn receive(&self, deliver: &mut dyn FnMut(Inbound)) -> Result<(), String>;

    /// Sends a text of any length and returns the ID of the message with the
    /// buttons (the last one, if the text had to be split). Temporary errors
    /// are retried inside, for some minutes.
    fn send(&self, chat: &str, message: Outbound) -> Result<String, String>;

    /// Like [`Channel::send`], but gives up after one attempt. For what may get
    /// lost: the chat handles nothing else while it waits, not even `/stop`.
    fn send_once(&self, chat: &str, message: Outbound) -> Result<String, String> {
        self.send(chat, message)
    }

    /// Replaces the text of a message and removes its buttons. Gives up
    /// early like [`Channel::send_once`].
    fn edit(&self, chat: &str, message: &str, text: &str) -> Result<(), String>;

    /// Shows that an answer is being written. Called every few seconds.
    fn typing(&self, chat: &str);

    fn download(&self, file: &FileRef) -> Result<Vec<u8>, String>;

    fn upload(&self, chat: &str, name: &str, data: &[u8]) -> Result<(), String>;

    /// Largest file [`Channel::upload`] accepts, in bytes.
    fn upload_limit(&self) -> u64;
}
