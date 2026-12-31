//! Typing while Helix works.
//!
//! During a turn the terminal delivers single keys without echo; output and Ctrl+C work as usual.
//! What the user sends is handed to the model at its next step, or becomes the next request if the
//! turn ends first. Unix only: elsewhere input waits until the turn is over.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::Notify;

#[derive(Default)]
pub struct Steering {
    draft: Mutex<String>,
    queued: Mutex<Vec<String>>,
    /// Sent, but not yet shown on the screen.
    unshown: Mutex<Vec<String>>,
    stop: Notify,
    ended: AtomicBool,
}

/// When a key was last pressed during a turn.
static LAST_KEY: Mutex<Option<std::time::Instant>> = Mutex::new(None);

pub fn last_key() -> Option<std::time::Instant> {
    *lock(&LAST_KEY)
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|e| e.into_inner())
}

impl Steering {
    /// Listen to the keyboard until the returned guard is dropped.
    pub fn start() -> (Arc<Self>, Listener) {
        let steering = Arc::new(Self::default());
        let listener = Listener::start(steering.clone());
        (steering, listener)
    }

    pub fn draft(&self) -> String {
        lock(&self.draft).clone()
    }

    /// Messages that were sent and not yet handed out.
    pub fn take_queued(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.queued))
    }

    pub fn take_unshown(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.unshown))
    }

    /// Everything typed but not read by the model: sent messages, and the unfinished one.
    pub fn leftovers(&self) -> (Vec<String>, String) {
        (self.take_queued(), std::mem::take(&mut lock(&self.draft)))
    }

    /// Resolves when the user presses Escape.
    pub async fn stopped(&self) {
        self.stop.notified().await;
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    fn handle(&self, event: crossterm::event::Event) {
        use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
        let mut draft = lock(&self.draft);
        let key = match event {
            Event::Paste(text) => {
                draft.push_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
                return;
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => key,
            _ => return,
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('u') if ctrl => draft.clear(),
            KeyCode::Char(c) if !ctrl => draft.push(c),
            KeyCode::Backspace => {
                draft.pop();
            }
            KeyCode::Esc if draft.is_empty() => self.stop.notify_one(),
            KeyCode::Esc => draft.clear(),
            KeyCode::Enter => {
                let text = std::mem::take(&mut *draft).trim().to_string();
                if !text.is_empty() {
                    lock(&self.unshown).push(text.clone());
                    lock(&self.queued).push(text);
                }
            }
            _ => {}
        }
    }
}

/// Reads the keyboard on its own thread and restores the terminal when dropped.
pub struct Listener {
    steering: Arc<Steering>,
    #[cfg(unix)]
    thread: Option<(std::thread::JoinHandle<()>, rustix::termios::Termios)>,
}

#[cfg(unix)]
impl Listener {
    fn start(steering: Arc<Steering>) -> Self {
        let thread = Self::unbuffer().ok().map(|before| {
            let steering = steering.clone();
            let thread = std::thread::spawn(move || {
                while !steering.ended.load(Ordering::SeqCst) {
                    // A prompt reads its own answer.
                    let ready = !crate::tools::scope::is_prompting()
                        && crossterm::event::poll(std::time::Duration::ZERO).unwrap_or(false);
                    if !ready {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    } else if let Ok(event) = crossterm::event::read() {
                        *lock(&LAST_KEY) = Some(std::time::Instant::now());
                        steering.handle(event);
                    }
                }
            });
            (thread, before)
        });
        Self { steering, thread }
    }

    /// Deliver keys one by one without echo. Unlike raw mode this keeps Ctrl+C and line endings.
    fn unbuffer() -> rustix::io::Result<rustix::termios::Termios> {
        use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
        let stdin = std::io::stdin();
        let before = tcgetattr(&stdin)?;
        let mut modes = before.clone();
        modes
            .local_modes
            .remove(LocalModes::ICANON | LocalModes::ECHO);
        tcsetattr(&stdin, OptionalActions::Now, &modes)?;
        bracketed_paste(true);
        Ok(before)
    }
}

#[cfg(not(unix))]
impl Listener {
    fn start(steering: Arc<Steering>) -> Self {
        Self { steering }
    }
}

#[cfg(unix)]
fn bracketed_paste(on: bool) {
    use std::io::Write;
    print!("\x1b[?2004{}", if on { 'h' } else { 'l' });
    let _ = std::io::stdout().flush();
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.steering.ended.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        if let Some((thread, before)) = self.thread.take() {
            let _ = thread.join();
            bracketed_paste(false);
            let _ = rustix::termios::tcsetattr(
                std::io::stdin(),
                rustix::termios::OptionalActions::Now,
                &before,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    #[tokio::test]
    async fn typed_text_is_queued_edited_and_kept() {
        let steering = Steering::default();
        let press = |code| steering.handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        for c in "usé!".chars() {
            press(KeyCode::Char(c));
        }
        press(KeyCode::Backspace);
        press(KeyCode::Enter);
        press(KeyCode::Enter); // nothing typed, nothing sent
        steering.handle(Event::Paste("a\r\nb".into()));
        assert_eq!(steering.draft(), "a\nb");
        assert_eq!(steering.leftovers(), (vec!["usé".into()], "a\nb".into()));

        press(KeyCode::Char('x'));
        press(KeyCode::Esc); // clears the text first
        let stopped = std::time::Duration::from_millis(20);
        assert!(
            tokio::time::timeout(stopped, steering.stopped())
                .await
                .is_err()
        );
        press(KeyCode::Esc);
        assert!(
            tokio::time::timeout(stopped, steering.stopped())
                .await
                .is_ok()
        );
    }
}
