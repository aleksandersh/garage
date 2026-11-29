use std::future;
use std::io::{self, IsTerminal, Read};
use std::thread;
use std::time::{Duration, Instant};

use rustix::termios::{self, Termios};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

const ESC: u8 = 0x1b;
const R: u8 = b'r';
const DOUBLE_PRESS_WINDOW: Duration = Duration::from_millis(1500);
const ESC_SETTLE: Duration = Duration::from_millis(50);
const HINT: &str = "Press Esc twice to exit";

pub enum KeyEvent {
    Exit,
    Reload,
}

enum KeyPress {
    Esc(Instant),
    Reload,
}

pub struct Keyboard {
    presses: UnboundedReceiver<KeyPress>,
    double_press: DoublePress,
    _terminal: Option<TerminalMode>,
}

impl Keyboard {
    pub fn listen() -> io::Result<Self> {
        let (sender, presses) = mpsc::unbounded_channel();
        let is_terminal = io::stdin().is_terminal();
        let terminal = if is_terminal {
            TerminalMode::enter()
        } else {
            None
        };
        if terminal.is_some() || !is_terminal {
            thread::Builder::new()
                .name("keyboard".to_owned())
                .spawn(move || read_keys(sender))?;
        }
        Ok(Self {
            presses,
            double_press: DoublePress::default(),
            _terminal: terminal,
        })
    }

    pub async fn next_event(&mut self) -> KeyEvent {
        while let Some(press) = self.presses.recv().await {
            match press {
                KeyPress::Esc(at) => {
                    if self.double_press.press(at) == PressResult::Double {
                        return KeyEvent::Exit;
                    }
                    eprintln!("{HINT}");
                }
                KeyPress::Reload => return KeyEvent::Reload,
            }
        }
        future::pending::<KeyEvent>().await
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "sender is consumed by the reader thread"
)]
fn read_keys(sender: UnboundedSender<KeyPress>) {
    let mut stdin = io::stdin().lock();
    let mut buffer = [0; 64];
    let mut trailing_esc = false;
    loop {
        let read = match stdin.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        let chunk = &buffer[..read];
        let mut esc_count = esc_presses(chunk);
        let mut r_count = r_presses(chunk);
        if trailing_esc {
            trailing_esc = false;
            let first = chunk.first().copied();
            if first.is_some_and(|b| b != ESC) {
                esc_count = esc_count.saturating_sub(1);
            }
            if first == Some(R) {
                r_count = r_count.saturating_sub(1);
            }
        }
        if chunk.last() == Some(&ESC) && esc_count > 0 {
            esc_count -= 1;
            trailing_esc = true;
            let sender = sender.clone();
            thread::spawn(move || {
                thread::sleep(ESC_SETTLE);
                let _ = sender.send(KeyPress::Esc(Instant::now()));
            });
        }
        let pressed = Instant::now();
        for _ in 0..esc_count {
            if sender.send(KeyPress::Esc(pressed)).is_err() {
                return;
            }
        }
        for _ in 0..r_count {
            if sender.send(KeyPress::Reload).is_err() {
                return;
            }
        }
    }
}

fn esc_presses(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .enumerate()
        .filter(|&(index, &byte)| {
            byte == ESC && bytes.get(index + 1).is_none_or(|&next| next == ESC)
        })
        .count()
}

fn r_presses(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .enumerate()
        .filter(|&(index, &byte)| byte == R && (index == 0 || bytes[index - 1] != ESC))
        .count()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PressResult {
    Single,
    Double,
}

#[derive(Debug, Default)]
struct DoublePress {
    first: Option<Instant>,
}

impl DoublePress {
    fn press(&mut self, at: Instant) -> PressResult {
        match self.first.take() {
            Some(first) if at.saturating_duration_since(first) <= DOUBLE_PRESS_WINDOW => {
                PressResult::Double
            }
            _ => {
                self.first = Some(at);
                PressResult::Single
            }
        }
    }
}

struct TerminalMode {
    original: Termios,
}

impl TerminalMode {
    fn enter() -> Option<Self> {
        if !in_foreground() {
            return None;
        }
        let stdin = rustix::stdio::stdin();
        let original = termios::tcgetattr(stdin).ok()?;
        let mut keys = original.clone();
        keys.local_modes &= !(termios::LocalModes::ICANON | termios::LocalModes::ECHO);
        keys.special_codes[termios::SpecialCodeIndex::VMIN] = 1;
        keys.special_codes[termios::SpecialCodeIndex::VTIME] = 0;
        termios::tcsetattr(stdin, termios::OptionalActions::Now, &keys).ok()?;
        Some(Self { original })
    }
}

impl Drop for TerminalMode {
    fn drop(&mut self) {
        if in_foreground() {
            let _ = termios::tcsetattr(
                rustix::stdio::stdin(),
                termios::OptionalActions::Now,
                &self.original,
            );
        }
    }
}

fn in_foreground() -> bool {
    let stdin = rustix::stdio::stdin();
    let Ok(fg) = termios::tcgetpgrp(stdin) else {
        return false;
    };
    let current = rustix::process::getpgrp();
    fg == current
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_lone_esc_bytes_as_presses() {
        let cases: [(&[u8], usize); 9] = [
            (b"\x1b", 1),
            (b"\x1b\x1b", 2),
            (b"\x1b\x1b\x1b", 3),
            (b"\x1b[A", 0),
            (b"\x1bOP", 0),
            (b"\x1bx", 0),
            (b"abc\n", 0),
            (b"", 0),
            (b"\x1b[A\x1b", 1),
        ];

        for (bytes, expected) in cases {
            assert_eq!(esc_presses(bytes), expected, "{bytes:?}");
        }
    }

    #[test]
    fn counts_standalone_r_bytes_as_presses() {
        let cases: [(&[u8], usize); 8] = [
            (b"r", 1),
            (b"rr", 2),
            (b"\x1br", 0),
            (b"ar", 1),
            (b"r\x1br", 1),
            (b"\x1brr", 1),
            (b"", 0),
            (b"abc\n", 0),
        ];

        for (bytes, expected) in cases {
            assert_eq!(r_presses(bytes), expected, "{bytes:?}");
        }
    }

    #[test]
    fn second_press_within_window_is_a_double_press() {
        let start = Instant::now();
        let mut double_press = DoublePress::default();

        assert_eq!(double_press.press(start), PressResult::Single);
        assert_eq!(
            double_press.press(start + Duration::from_millis(300)),
            PressResult::Double
        );
    }

    #[test]
    fn second_press_at_window_end_is_a_double_press() {
        let start = Instant::now();
        let mut double_press = DoublePress::default();

        assert_eq!(double_press.press(start), PressResult::Single);
        assert_eq!(
            double_press.press(start + DOUBLE_PRESS_WINDOW),
            PressResult::Double
        );
    }

    #[test]
    fn press_after_window_starts_over() {
        let start = Instant::now();
        let late = start + DOUBLE_PRESS_WINDOW + Duration::from_millis(1);
        let mut double_press = DoublePress::default();

        assert_eq!(double_press.press(start), PressResult::Single);
        assert_eq!(double_press.press(late), PressResult::Single);
        assert_eq!(
            double_press.press(late + Duration::from_millis(100)),
            PressResult::Double
        );
    }

    #[test]
    fn press_after_double_press_starts_over() {
        let start = Instant::now();
        let mut double_press = DoublePress::default();

        assert_eq!(double_press.press(start), PressResult::Single);
        assert_eq!(
            double_press.press(start + Duration::from_millis(100)),
            PressResult::Double
        );
        assert_eq!(
            double_press.press(start + Duration::from_millis(200)),
            PressResult::Single
        );
        assert_eq!(
            double_press.press(start + Duration::from_millis(300)),
            PressResult::Double
        );
    }
}
