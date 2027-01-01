//! The interactive terminal, driven through a pseudo-terminal the way a person would.

use super::*;
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use std::fs::File;
use std::os::unix::process::CommandExt;
use std::sync::mpsc::{Receiver, channel};

const LIMIT: Duration = Duration::from_secs(30);

struct Terminal {
    child: Child,
    keyboard: File,
    screen: Receiver<Vec<u8>>,
    /// What was shown after the last text that [`Terminal::see`] waited for, without escape codes.
    unseen: String,
    pending: Vec<u8>,
}

impl Terminal {
    fn open(ws: &Workspace, args: &[&str]) -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let path = ptsname(&master, Vec::new()).unwrap();
        let side = File::options()
            .read(true)
            .write(true)
            .open(path.to_str().unwrap())
            .unwrap();
        let size = rustix::termios::Winsize {
            ws_row: 40,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        rustix::termios::tcsetwinsize(&side, size).unwrap();

        let mut cmd = ws.program();
        cmd.args(args)
            .env("TERM", "xterm-256color")
            .stdin(side.try_clone().unwrap())
            .stdout(side.try_clone().unwrap())
            .stderr(side);
        // SAFETY: both are plain system calls, which are allowed between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                rustix::process::setsid()?;
                rustix::process::ioctl_tiocsctty(std::io::stdin())?;
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        drop(cmd); // closes our copies of the terminal side

        let keyboard = File::from(master);
        let mut output = keyboard.try_clone().unwrap();
        let (tx, screen) = channel();
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(n @ 1..) = output.read(&mut buffer) {
                if tx.send(buffer[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            keyboard,
            screen,
            unseen: String::new(),
            pending: Vec::new(),
        }
    }

    /// Take in what is shown during `time`.
    fn watch(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            let Ok(bytes) = self.screen.recv_timeout(left) else {
                // Keep to the time even if the program has ended.
                std::thread::sleep(end.saturating_duration_since(Instant::now()));
                break;
            };
            self.pending.extend(bytes);
            // A real terminal answers the question where the cursor is.
            if self.pending.windows(4).any(|w| w == b"\x1b[6n") {
                self.press("\x1b[1;1R");
            }
            let text = String::from_utf8_lossy(&self.pending).into_owned();
            self.pending.clear();
            self.unseen += &console::strip_ansi_codes(&text);
        }
    }

    /// Wait until `text` is shown and return everything up to its end.
    fn see(&mut self, text: &str) -> String {
        let start = Instant::now();
        loop {
            if let Some(at) = self.unseen.find(text) {
                let rest = self.unseen.split_off(at + text.len());
                return std::mem::replace(&mut self.unseen, rest);
            }
            assert!(
                start.elapsed() < LIMIT,
                "never saw {text:?} in:\n{}",
                self.unseen
            );
            self.watch(Duration::from_millis(50));
        }
    }

    fn press(&mut self, keys: &str) {
        self.keyboard.write_all(keys.as_bytes()).unwrap();
    }

    /// Type like a person: one key after the other.
    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.press(c.encode_utf8(&mut [0; 4]));
            self.watch(Duration::from_millis(5));
        }
    }

    fn send(&mut self, line: &str) {
        self.type_text(line);
        self.press("\r");
    }

    /// Approval prompts ignore keys until the user has paused.
    fn pause(&mut self) {
        self.watch(Duration::from_millis(1_000));
    }

    fn exit_status(&mut self) -> std::process::ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < LIMIT, "still running:\n{}", self.unseen);
            self.watch(Duration::from_millis(50));
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const PROMPT: &str = "›";
const END_OF_TURN: &str = "tokens in";

fn user_texts(request: &Value) -> Vec<&str> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_str())
        .collect()
}

#[test]
fn a_conversation_with_wide_characters_and_several_lines() {
    let (ws, model) = local(
        vec![
            call("read_file", json!({"path": "f.txt"})),
            Text("The file says **committed**.\n\n- one\n- two"),
        ],
        "",
    );
    let mut t = Terminal::open(&ws, &[]);
    t.see(PROMPT);
    t.type_text("é日本 wrong");
    t.press("\x15"); // Ctrl+U clears the line
    t.type_text("first line");
    t.press("\x1b\r"); // Alt+Enter
    t.type_text(&format!("second 日本 {}", "x".repeat(120)));
    t.press("\r");
    let shown = t.see(END_OF_TURN);
    assert!(
        shown.contains("The file says committed."),
        "Markdown is rendered: {shown}"
    );
    let requests = model.main_requests();
    let asked = user_texts(&requests[0])[0];
    let typed = format!("first line\nsecond 日本 {}", "x".repeat(120));
    assert!(asked.starts_with(&typed), "{asked}");

    t.see(PROMPT);
    t.send("/quit");
    assert!(t.exit_status().success());
}

#[test]
fn ctrl_c_twice_leaves_an_empty_prompt() {
    let (ws, model) = local(vec![], "");
    let mut t = Terminal::open(&ws, &[]);
    t.see(PROMPT);
    t.press("\x03");
    t.watch(Duration::from_millis(300));
    assert!(t.child.try_wait().unwrap().is_none(), "once is not enough");
    t.press("\x03");
    t.exit_status();
    assert!(model.requests().is_empty());
}

#[test]
fn approvals_can_be_given_refused_and_redirected() {
    let (ws, model) = local(
        vec![
            write("first.txt", "x\n"),
            write("better.txt", "x\n"),
            write("again.txt", "x\n"),
            Text("Done."),
            call("bash", json!({"cmd": "touch never.txt"})),
        ],
        "",
    );
    let mut t = Terminal::open(&ws, &[]);
    t.see(PROMPT);
    t.send("go");
    t.see("say what to do instead");
    t.pause();
    t.press("n");
    t.see("instead?");
    t.send("use another name");
    t.see("better.txt");
    t.see("say what to do instead");
    t.pause();
    t.press("a"); // for the rest of the session, so again.txt needs no question
    t.see(END_OF_TURN);
    assert!(!ws.exists("first.txt"));
    assert!(ws.exists("better.txt") && ws.exists("again.txt"));
    let told = model.main_requests()[1]["messages"].to_string();
    assert!(told.contains("use another name"), "{told}");

    t.see(PROMPT);
    t.send("more");
    t.see("say what to do instead");
    t.pause();
    t.press("n");
    t.see("instead?");
    t.press("\r");
    t.see("Stopped");
    assert!(!ws.exists("never.txt"));
}

#[test]
fn messages_typed_during_a_turn_reach_the_model() {
    let (ws, model) = local(
        vec![call("bash", json!({"cmd": "sleep 2"})), Text("Final")],
        "[permissions]\nallow = [\"bash:sleep*\"]",
    );
    let mut t = Terminal::open(&ws, &[]);
    t.see(PROMPT);
    t.send("go");
    t.see("sleep 2");
    t.send("also héllo");
    t.see(END_OF_TURN);
    let last = model.main_requests().pop().unwrap();
    let texts = user_texts(&last);
    assert!(
        texts.iter().any(|text| text.contains("also héllo")),
        "{texts:?}"
    );
}

#[test]
fn escape_stops_the_turn_and_its_command() {
    let (ws, model) = local(
        vec![
            call("bash", json!({"cmd": "sleep 3; touch orphan.txt"})),
            Text("Second answer"),
        ],
        "[permissions]\nallow = [\"bash\"]",
    );
    let mut t = Terminal::open(&ws, &[]);
    t.see(PROMPT);
    t.send("go");
    t.see("sleep 3");
    t.type_text("draft");
    t.press("\x1b"); // clears what was typed
    t.watch(Duration::from_millis(500));
    assert!(!t.unseen.contains("Stopped by you"));
    t.press("\x1b");
    t.see("Stopped by you");
    t.see(PROMPT);
    t.send("next");
    t.see("Second answer");
    assert_eq!(model.main_requests().len(), 2);
    t.watch(Duration::from_secs(3));
    assert!(!ws.exists("orphan.txt"), "the command kept running");
}

/// Keys meant for a message must not answer a question that appears meanwhile.
#[test]
fn typing_does_not_approve_anything() {
    let (ws, _model) = local(
        vec![Calls(vec![
            ("bash", json!({"cmd": "sleep 1"})),
            ("bash", json!({"cmd": "touch danger.txt"})),
        ])],
        "[permissions]\nallow = [\"bash:sleep*\"]",
    );
    let mut t = Terminal::open(&ws, &[]);
    t.see(PROMPT);
    t.send("ask");
    t.see("sleep 1");
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        t.press("a");
        t.watch(Duration::from_millis(100));
    }
    assert!(!ws.exists("danger.txt"));
    t.pause();
    t.press("y");
    t.see(END_OF_TURN);
    assert!(ws.exists("danger.txt"));
}

#[test]
fn undo_restores_files_and_verify_runs_the_tests() {
    let (ws, _model) = local(
        vec![write("f.txt", "changed\n"), Text("Done.")],
        "[permissions]\nallow = [\"write_file\"]\n[verify]\ncommand = \"echo checked > ran.txt\"",
    );
    let mut t = Terminal::open(&ws, &[]);
    t.see(PROMPT);
    t.send("/verify"); // typed by the user, so it needs no approval
    t.see("passed");
    assert_eq!(ws.read("ran.txt"), "checked\n");

    t.see(PROMPT);
    t.send("go");
    t.see(END_OF_TURN);
    assert_eq!(ws.read("f.txt"), "changed\n");
    t.see(PROMPT);
    t.send("/undo");
    t.see("f.txt");
    t.see(PROMPT);
    assert_eq!(ws.read("f.txt"), "committed\n");
}

#[test]
fn a_session_continues_only_in_its_own_directory() {
    let (ws, model) = local(vec![], "");
    let mut t = Terminal::open(&ws, &[]);
    t.see(PROMPT);
    t.send("alpha question");
    t.see(END_OF_TURN);
    t.see(PROMPT);
    t.send("/quit");
    t.exit_status();

    let mut other = Workspace::new();
    other.home = ws.home.clone();
    let mut t = Terminal::open(&other, &["-c"]);
    let shown = t.see(PROMPT);
    assert!(!shown.contains("alpha question"), "{shown}");
    drop(t);

    let mut t = Terminal::open(&ws, &["-c"]);
    let shown = t.see(PROMPT);
    assert!(shown.contains("Resumed"), "{shown}");
    t.send("beta");
    t.see(END_OF_TURN);
    let last = model.main_requests().pop().unwrap();
    assert!(user_texts(&last)[0].starts_with("alpha question"));
}

#[test]
fn project_servers_start_only_after_a_yes_and_are_asked_about_again_when_changed() {
    let (ws, _model) = local(vec![], "");
    let configure = |file: &str| {
        let server = json!({"command": "touch", "args": [ws.root.join(file)]});
        let config = json!({"mcpServers": {"x": server}});
        ws.write("mcp_config.json", &config.to_string());
    };
    let answer = |key: Option<&str>| {
        let mut t = Terminal::open(&ws, &[]);
        if let Some(key) = key {
            t.see("Trust this");
            t.pause();
            t.press(key);
            t.press("\r");
        }
        let shown = t.see("Alt+Enter");
        assert!(key.is_some() || !shown.contains("Trust this"), "{shown}");
    };
    configure("one");
    answer(Some("n"));
    assert!(!ws.exists("one"));
    answer(Some("y"));
    assert!(ws.exists("one"));
    std::fs::remove_file(ws.root.join("one")).unwrap();
    answer(None);
    assert!(ws.exists("one"), "the answer is remembered");
    configure("two");
    answer(Some("n"));
    assert!(!ws.exists("two"));
}
