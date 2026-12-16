//! Host SGR mouse reports and translation to the protocol selected by a PTY.
use crate::{MouseButton, MouseModifiers};
use vt100::{MouseProtocolEncoding as Encoding, MouseProtocolMode as Mode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    /// Original SGR button code, including modifier, wheel and motion bits.
    pub code: u8,
    pub release: bool,
    /// Zero-based host coordinates.
    pub col: u16,
    pub row: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Press,
    Drag,
    Move,
    Release,
    Wheel(u8),
}

impl MouseEvent {
    pub fn modifiers(self) -> MouseModifiers {
        MouseModifiers::from_pb(self.code.into())
    }

    pub fn kind(self) -> MouseKind {
        if self.code & 64 != 0 {
            MouseKind::Wheel(self.code & 3)
        } else if self.release {
            MouseKind::Release
        } else if self.code & 32 == 0 {
            MouseKind::Press
        } else if self.code & 3 == 3 {
            MouseKind::Move
        } else {
            MouseKind::Drag
        }
    }

    /// Button without modifiers and motion flags.
    pub fn button(self) -> MouseButton {
        match self.code & (128 | 3) {
            0 => MouseButton::Left,
            1 => MouseButton::Middle,
            2 => MouseButton::Right,
            other => MouseButton::Other(other),
        }
    }

    /// Encode at zero-based PTY coordinates. Legacy reports cannot represent
    /// every cell of a wide terminal, so never wrap an out-of-range coordinate.
    pub fn encode(self, mode: Mode, encoding: Encoding, col: u16, row: u16) -> Option<Vec<u8>> {
        let kind = self.kind();
        match mode {
            Mode::None => return None,
            Mode::Press if kind != MouseKind::Press => return None,
            Mode::PressRelease if matches!(kind, MouseKind::Drag | MouseKind::Move) => return None,
            Mode::ButtonMotion if kind == MouseKind::Move => return None,
            _ => {}
        }

        let code = if mode == Mode::Press {
            self.code & 3
        } else {
            self.code
        };
        let x = col.checked_add(1)?;
        let y = row.checked_add(1)?;
        if encoding == Encoding::Sgr {
            let suffix = if self.release { 'm' } else { 'M' };
            return Some(format!("\x1b[<{code};{x};{y}{suffix}").into_bytes());
        }

        // Legacy releases identify no particular button, but retain modifiers.
        let code = if self.release { (code & 28) | 3 } else { code };
        let mut bytes = b"\x1b[M".to_vec();
        for value in [u16::from(code), x, y] {
            let value = value.checked_add(32)?;
            if encoding == Encoding::Utf8 {
                if value > 0x7ff {
                    return None;
                }
                bytes.extend_from_slice(
                    char::from_u32(value.into())?
                        .encode_utf8(&mut [0; 4])
                        .as_bytes(),
                );
            } else {
                bytes.push(value.try_into().ok()?);
            }
        }
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(code: u8, release: bool) -> MouseEvent {
        MouseEvent {
            code,
            release,
            col: 0,
            row: 0,
        }
    }

    #[test]
    fn tracking_modes_filter_reports() {
        let cases = [
            (Mode::None, [false, false, false, false, false]),
            (Mode::Press, [true, false, false, false, false]),
            (Mode::PressRelease, [true, true, true, false, false]),
            (Mode::ButtonMotion, [true, true, true, true, false]),
            (Mode::AnyMotion, [true; 5]),
        ];
        let events = [
            report(0, false),
            report(0, true),
            report(65, false),
            report(32, false),
            report(35, false),
        ];
        for (mode, expected) in cases {
            assert_eq!(
                events.map(|event| event.encode(mode, Encoding::Sgr, 0, 0).is_some()),
                expected
            );
        }
    }

    #[test]
    fn legacy_coordinates_modifiers_and_release() {
        let encode =
            |event: MouseEvent, x| event.encode(Mode::ButtonMotion, Encoding::Default, x, 0);
        assert_eq!(encode(report(18, false), 222).unwrap(), b"\x1b[M2\xff!");
        assert_eq!(encode(report(18, true), 0).unwrap(), b"\x1b[M3!!");
        assert_eq!(encode(report(0, false), 223), None);
        let utf8 = report(0, false)
            .encode(Mode::PressRelease, Encoding::Utf8, 223, 0)
            .unwrap();
        assert_eq!(utf8, "\x1b[M Ā!".as_bytes());
    }
}
