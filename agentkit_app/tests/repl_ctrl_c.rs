//! Ctrl-C at a terminal reaches a run of the interactive REPL.
#![cfg(target_os = "linux")]

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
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

/// Kills the program also when an assertion fails.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn ctrl_c_stops_the_run_and_the_session_goes_on() {
    let dir = std::env::temp_dir().join(format!("agentkit_repl_ctrl_c_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    // A run that lasts: a hook that says when it starts and then waits.
    let started = dir.join("started");
    let hook = format!("touch '{}'; sleep 30", started.display());
    let hooks = serde_json::json!({"user_prompt": [{"command": hook}]});
    std::fs::write(dir.join("home/hooks.json"), hooks.to_string()).unwrap();

    let (mut master, slave) = terminal();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    cmd.args(["--demo", "--repl", "--no-color", "--tools", "none"])
        .current_dir(&dir)
        .env("AGENTKIT_HOME", dir.join("home"))
        .env_remove("AGENTKIT_HOOKS")
        .env("TERM", "xterm")
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap());
    unsafe {
        // The terminal must control the program, or Ctrl-C sends no signal.
        // Opening it as the leader of a new session does that.
        cmd.pre_exec(|| {
            setsid();
            File::open("/proc/self/fd/0").map(drop)
        });
    }
    let mut agentkit = Running(cmd.spawn().unwrap());
    drop(cmd);
    drop(slave);

    let shown = Arc::new(Mutex::new(String::new()));
    let mut screen = master.try_clone().unwrap();
    let seen = shown.clone();
    std::thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(n) = screen.read(&mut buffer) {
            seen.lock()
                .unwrap()
                .push_str(&String::from_utf8_lossy(&buffer[..n]));
        }
    });
    // Waits for `text` in what was shown since the last call.
    let wait_for = |text: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let mut shown = shown.lock().unwrap();
            if let Some(at) = shown.find(text) {
                shown.drain(..at + text.len());
                return;
            }
            assert!(Instant::now() < deadline, "no {text:?} in {shown}");
            drop(shown);
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    let wait_for_the_run = || {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !started.exists() {
            let shown = shown.lock().unwrap();
            assert!(Instant::now() < deadline, "no run: {shown}");
            drop(shown);
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_file(&started).unwrap();
    };

    wait_for("› ");
    master.write_all(b"go\r").unwrap();
    wait_for_the_run();
    master.write_all(b"\x03").unwrap();
    wait_for("unterbreche");

    // Back at the prompt long before the hook would have ended; Ctrl-D quits.
    wait_for("› ");
    master.write_all(b"\x04").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = agentkit.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "still running");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(0));
    std::fs::remove_dir_all(&dir).ok();
}
