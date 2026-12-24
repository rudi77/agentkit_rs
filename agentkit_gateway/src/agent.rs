//! The agent of a chat: an `agentkit acp` child process.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::chat::Event;

/// How an agent process is started. The working directory of the chat becomes
/// its current directory.
#[derive(Clone)]
pub struct AgentCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Variables the agent must not see: the credentials of the chat client.
    pub hidden_env: Vec<String>,
}

/// Time for the end of a session (hooks, memory) before the process is killed.
const SHUTDOWN: Duration = Duration::from_secs(20);

/// The writing side of a running agent. Dropping it ends the agent.
pub(crate) struct Connection {
    out: Option<Box<dyn Write + Send>>,
    child: Option<Child>,
}

impl Connection {
    pub(crate) fn new(out: impl Write + Send + 'static) -> Self {
        Connection {
            out: Some(Box::new(out)),
            child: None,
        }
    }

    pub(crate) fn send(&mut self, message: &Value) -> std::io::Result<()> {
        let out = self.out.as_mut().expect("open until dropped");
        writeln!(out, "{message}")?;
        out.flush()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // The end of stdin cancels the run and ends the session.
        self.out = None;
        let Some(mut child) = self.child.take() else {
            return;
        };
        std::thread::spawn(move || {
            let start = Instant::now();
            while start.elapsed() < SHUTDOWN {
                if !matches!(child.try_wait(), Ok(None)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = child.kill();
            let _ = child.wait();
        });
    }
}

impl AgentCommand {
    /// Starts the agent. Its messages arrive in `events`, marked with `run`.
    pub(crate) fn start(
        &self,
        workspace: &Path,
        run: u64,
        events: Sender<Event>,
    ) -> Result<Connection, String> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        // Empty instead of removed: the agent reads its own configuration, which
        // sets only variables that are missing.
        for name in &self.hidden_env {
            command.env(name, "");
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("{}: {e}", self.program.display()))?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(message) = serde_json::from_str(&line) else {
                    continue;
                };
                if events.send(Event::Agent(run, message)).is_err() {
                    return;
                }
            }
            let _ = events.send(Event::AgentGone(run));
        });
        let mut connection = Connection::new(stdin);
        connection.child = Some(child);
        Ok(connection)
    }
}
