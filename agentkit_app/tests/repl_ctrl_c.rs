//! Ctrl-C at a terminal reaches a run of the interactive REPL.
#![cfg(target_os = "linux")]

#[cfg(feature = "openai")]
mod shell_model;

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

extern "C" {
    fn posix_openpt(flags: i32) -> i32;
    fn grantpt(fd: i32) -> i32;
    fn unlockpt(fd: i32) -> i32;
    fn ptsname_r(fd: i32, buffer: *mut std::ffi::c_char, length: usize) -> i32;
    fn setsid() -> i32;
}

/// The two ends of a new terminal.
fn terminal() -> (File, File) {
    const O_RDWR: i32 = 2;
    const O_NOCTTY: i32 = 0o400;
    let mut name = [0u8; 64];
    let master = unsafe {
        let fd = posix_openpt(O_RDWR | O_NOCTTY);
        assert!(fd >= 0, "no terminal");
        assert_eq!(grantpt(fd), 0);
        assert_eq!(unlockpt(fd), 0);
        assert_eq!(ptsname_r(fd, name.as_mut_ptr().cast(), name.len()), 0);
        File::from_raw_fd(fd)
    };
    let name = std::ffi::CStr::from_bytes_until_nul(&name).unwrap();
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, O_NOCTTY);
    (master, options.open(name.to_str().unwrap()).unwrap())
}

/// The interactive program at its own terminal, in its own directory. Both are
/// gone afterwards, also when an assertion fails.
struct Session {
    dir: PathBuf,
    program: Child,
    keyboard: File,
    screen: Arc<Mutex<String>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    dir
}

impl Session {
    fn start(mut cmd: Command, dir: PathBuf) -> Session {
        let (keyboard, slave) = terminal();
        cmd.current_dir(&dir)
            .env("AGENTKIT_HOME", dir.join("home"))
            .env_remove("AGENTKIT_HOOKS")
            .env("TERM", "xterm")
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        unsafe {
            // The terminal must control the program, or Ctrl-C sends no signal.
            // Opening it as the leader of a new session does that.
            cmd.pre_exec(|| {
                setsid();
                File::open("/proc/self/fd/0").map(drop)
            });
        }
        let program = cmd.spawn().unwrap();
        let screen = Arc::new(Mutex::new(String::new()));
        let (mut output, seen) = (keyboard.try_clone().unwrap(), screen.clone());
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(n) = output.read(&mut buffer) {
                let text = String::from_utf8_lossy(&buffer[..n]);
                seen.lock().unwrap().push_str(&text);
            }
        });
        Session {
            dir,
            program,
            keyboard,
            screen,
        }
    }

    fn press(&mut self, keys: &str) {
        self.keyboard.write_all(keys.as_bytes()).unwrap();
    }

    fn wait_until(&mut self, what: &str, mut done: impl FnMut(&mut Session) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(self) {
            let screen = self.screen.lock().unwrap();
            assert!(Instant::now() < deadline, "no {what}: {screen}");
            drop(screen);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for `text` in what was shown since the last call.
    fn wait_for(&mut self, text: &str) {
        self.wait_until(text, |session| {
            let mut screen = session.screen.lock().unwrap();
            let at = screen.find(text);
            if let Some(at) = at {
                screen.drain(..at + text.len());
            }
            at.is_some()
        });
    }

    /// Ctrl-D at the prompt: the session was still alive.
    fn quit(&mut self) {
        self.press("\x04");
        let mut code = None;
        self.wait_until("end", |session| {
            let status = session.program.try_wait().unwrap();
            code = status.map(|status| status.code());
            code.is_some()
        });
        assert_eq!(code, Some(Some(0)));
    }
}

#[test]
fn ctrl_c_stops_the_run_and_the_session_goes_on() {
    let dir = test_dir("repl_ctrl_c");
    // A run that lasts: a hook that says when it starts and then waits.
    let started = dir.join("started");
    let hook = r#"touch "$STARTED_FILE"; sleep 30"#;
    let hooks = serde_json::json!({"user_prompt": [{"command": hook}]});
    std::fs::write(dir.join("home/hooks.json"), hooks.to_string()).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    cmd.args(["--demo", "--repl", "--no-color", "--tools", "none"])
        .env("STARTED_FILE", &started);
    let mut session = Session::start(cmd, dir);

    session.wait_for("› ");
    session.press("go\r");
    session.wait_until("run", |_| started.exists());
    session.press("\x03");
    session.wait_for("unterbreche");

    // Back at the prompt long before the hook would have ended.
    session.wait_for("› ");
    session.quit();
}

/// Ctrl-C at the question for a shell command is a no, whatever is typed after.
#[test]
#[cfg(feature = "openai")]
fn ctrl_c_at_an_approval_refuses_the_command() {
    let dir = test_dir("repl_ctrl_c_approval");
    let marker = dir.join("marker.txt");
    let cmd = shell_model::agentkit(&dir, &shell_model::serve(), &["--repl", "--no-color"]);
    let mut session = Session::start(cmd, dir);

    session.wait_for("› ");
    session.press("go\r");
    session.wait_for("[d]auerhaft › ");
    session.press("\x03");
    session.wait_for("unterbreche");
    session.press("j\r");
    session.wait_for("command refused");

    session.wait_for("› ");
    assert!(!marker.exists(), "the command ran");
    session.quit();
}
