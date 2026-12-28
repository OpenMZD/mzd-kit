// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted `--stdin-keys` and opt-in `--bench-stdin` serial/UART ANSI key decoders.

#![forbid(unsafe_code)]

use super::types::MenuInput;
use std::time::{Duration, Instant};

/// Parse a single ASCII byte from `--stdin-keys` hosted mode.
/// Whitespace (`\r`, `\n`, ` `) returns `None`.
pub fn parse_stdin_key_byte(b: u8) -> Option<MenuInput> {
    match b {
        b'+' | b'd' | b'D' => Some(MenuInput::RotateCw),
        b'-' | b'u' | b'U' => Some(MenuInput::RotateCcw),
        b'l' | b'L' => Some(MenuInput::Left),
        b'r' | b'R' => Some(MenuInput::Right),
        b'p' | b'P' => Some(MenuInput::OkPress),
        b'o' | b'O' => Some(MenuInput::OkRelease),
        b'b' | b'B' => Some(MenuInput::Back),
        b'f' | b'F' | b'*' => Some(MenuInput::Favorite),
        b'q' | b'Q' => Some(MenuInput::Preempt),
        b' ' | b'\r' | b'\n' | b'\t' => None,
        _ => None,
    }
}

/// Silence timeout before a lone `ESC` (`0x1b`) byte is emitted as [`MenuInput::Back`].
pub const BENCH_STDIN_ESC_TIMEOUT: Duration = Duration::from_millis(60);
/// Silence timeout before an incomplete CSI/SS3 sequence resets cleanly back to normal decoding.
const BENCH_STDIN_SEQ_ABORT_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BenchEscState {
    Normal,
    Esc { since: Instant },
    Csi { since: Instant, param_len: u8 },
    Ss3 { since: Instant },
}

/// Streaming byte decoder for strictly opt-in `--bench-stdin` serial/UART HIL control.
///
/// Decodes ANSI arrow keys (`ESC [ A/B/C/D` and `ESC O A/B/C/D`), standalone `ESC`, single-byte
/// UART keys (`j`=RotateCw, `k`=RotateCcw, `\r`/`\n`=OkPress with `\r\n` dedup, `q`=Back), and
/// delegates all remaining hosted `--stdin-keys` tokens (`+`/`-`/`d`/`u`/`l`/`r`/`p`/`o`/`b`/`f`/`*`)
/// directly to [`parse_stdin_key_byte`].
#[derive(Debug, Clone)]
pub struct BenchStdinDecoder {
    esc: BenchEscState,
    last_was_cr: bool,
}

impl Default for BenchStdinDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl BenchStdinDecoder {
    pub fn new() -> Self {
        Self {
            esc: BenchEscState::Normal,
            last_was_cr: false,
        }
    }

    /// Feed one raw byte read from non-blocking stdin and append any decoded [`MenuInput`] events.
    pub fn push_byte(&mut self, b: u8, now: Instant, out: &mut Vec<MenuInput>) {
        match self.esc {
            BenchEscState::Normal => {
                if b == 0x1b {
                    self.last_was_cr = false;
                    self.esc = BenchEscState::Esc { since: now };
                } else {
                    self.decode_normal_byte(b, out);
                }
            }
            BenchEscState::Esc { .. } => match b {
                b'[' => {
                    self.esc = BenchEscState::Csi {
                        since: now,
                        param_len: 0,
                    };
                }
                b'O' => {
                    self.esc = BenchEscState::Ss3 { since: now };
                }
                0x1b => {
                    out.push(MenuInput::Back);
                    self.esc = BenchEscState::Esc { since: now };
                }
                _ => {
                    out.push(MenuInput::Back);
                    self.esc = BenchEscState::Normal;
                    self.decode_normal_byte(b, out);
                }
            },
            BenchEscState::Csi { since, param_len } => {
                if (0x20..=0x3f).contains(&b) {
                    if param_len < 8 {
                        self.esc = BenchEscState::Csi {
                            since,
                            param_len: param_len + 1,
                        };
                    } else {
                        self.esc = BenchEscState::Normal;
                    }
                } else if (0x40..=0x7e).contains(&b) {
                    if let Some(ev) = Self::decode_arrow_final(b) {
                        out.push(ev);
                    }
                    self.esc = BenchEscState::Normal;
                } else if b == 0x1b {
                    self.esc = BenchEscState::Esc { since: now };
                } else {
                    self.esc = BenchEscState::Normal;
                }
            }
            BenchEscState::Ss3 { .. } => {
                if let Some(ev) = Self::decode_arrow_final(b) {
                    out.push(ev);
                    self.esc = BenchEscState::Normal;
                } else if b == 0x1b {
                    self.esc = BenchEscState::Esc { since: now };
                } else {
                    self.esc = BenchEscState::Normal;
                }
            }
        }
    }

    /// Flush a pending lone `ESC` byte as [`MenuInput::Back`] once [`BENCH_STDIN_ESC_TIMEOUT`]
    /// has elapsed without a `[` / `O` follow-up, or reset stale partial escape sequences.
    pub fn flush_timeout(&mut self, now: Instant, out: &mut Vec<MenuInput>) {
        match self.esc {
            BenchEscState::Normal => {}
            BenchEscState::Esc { since } => {
                if now.saturating_duration_since(since) >= BENCH_STDIN_ESC_TIMEOUT {
                    out.push(MenuInput::Back);
                    self.esc = BenchEscState::Normal;
                }
            }
            BenchEscState::Csi { since, .. } | BenchEscState::Ss3 { since } => {
                if now.saturating_duration_since(since) >= BENCH_STDIN_SEQ_ABORT_TIMEOUT {
                    self.esc = BenchEscState::Normal;
                }
            }
        }
    }

    fn decode_arrow_final(b: u8) -> Option<MenuInput> {
        match b {
            b'A' => Some(MenuInput::RotateCcw),
            b'B' => Some(MenuInput::RotateCw),
            b'C' => Some(MenuInput::Right),
            b'D' => Some(MenuInput::Left),
            _ => None,
        }
    }

    fn decode_normal_byte(&mut self, b: u8, out: &mut Vec<MenuInput>) {
        match b {
            b'\r' => {
                self.last_was_cr = true;
                out.push(MenuInput::OkPress);
            }
            b'\n' => {
                if self.last_was_cr {
                    self.last_was_cr = false;
                } else {
                    out.push(MenuInput::OkPress);
                }
            }
            b'j' | b'J' => {
                self.last_was_cr = false;
                out.push(MenuInput::RotateCw);
            }
            b'k' | b'K' => {
                self.last_was_cr = false;
                out.push(MenuInput::RotateCcw);
            }
            b'q' | b'Q' => {
                self.last_was_cr = false;
                out.push(MenuInput::Back);
            }
            other => {
                self.last_was_cr = false;
                if let Some(ev) = parse_stdin_key_byte(other) {
                    out.push(ev);
                }
            }
        }
    }
}
