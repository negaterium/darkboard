#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutInput {
    ShiftDown,
    ShiftUp,
    MiddleDown,
    MiddleUp,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutAction {
    Pass,
    Consume,
    Toggle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShortcutState {
    shift_held: bool,
    consume_middle_up: bool,
}

impl ShortcutState {
    pub fn handle(&mut self, input: ShortcutInput) -> ShortcutAction {
        match input {
            ShortcutInput::ShiftDown => {
                self.shift_held = true;
                ShortcutAction::Pass
            }
            ShortcutInput::ShiftUp => {
                self.shift_held = false;
                ShortcutAction::Pass
            }
            ShortcutInput::MiddleDown if self.consume_middle_up => ShortcutAction::Consume,
            ShortcutInput::MiddleDown if self.shift_held => {
                self.consume_middle_up = true;
                ShortcutAction::Toggle
            }
            ShortcutInput::MiddleUp if self.consume_middle_up => {
                self.consume_middle_up = false;
                ShortcutAction::Consume
            }
            ShortcutInput::MiddleDown | ShortcutInput::MiddleUp | ShortcutInput::Other => {
                ShortcutAction::Pass
            }
        }
    }

    pub fn shift_held(self) -> bool {
        self.shift_held
    }

    pub fn suppressing_middle_up(self) -> bool {
        self.consume_middle_up
    }
}

#[cfg(test)]
mod tests {
    use super::{ShortcutAction, ShortcutInput, ShortcutState};

    #[test]
    fn ordinary_middle_click_passes_through() {
        let mut state = ShortcutState::default();

        assert_eq!(
            state.handle(ShortcutInput::MiddleDown),
            ShortcutAction::Pass
        );
        assert_eq!(state.handle(ShortcutInput::MiddleUp), ShortcutAction::Pass);
        assert!(!state.suppressing_middle_up());
    }

    #[test]
    fn shortcut_consumes_both_edges_and_toggles_once() {
        let mut state = ShortcutState::default();

        assert_eq!(state.handle(ShortcutInput::ShiftDown), ShortcutAction::Pass);
        assert_eq!(
            state.handle(ShortcutInput::MiddleDown),
            ShortcutAction::Toggle
        );
        assert_eq!(
            state.handle(ShortcutInput::MiddleUp),
            ShortcutAction::Consume
        );
        assert_eq!(state.handle(ShortcutInput::MiddleUp), ShortcutAction::Pass);
    }

    #[test]
    fn releasing_shift_before_button_up_does_not_leak_button_up() {
        let mut state = ShortcutState::default();

        state.handle(ShortcutInput::ShiftDown);
        assert_eq!(
            state.handle(ShortcutInput::MiddleDown),
            ShortcutAction::Toggle
        );
        assert_eq!(state.handle(ShortcutInput::ShiftUp), ShortcutAction::Pass);
        assert!(!state.shift_held());
        assert_eq!(
            state.handle(ShortcutInput::MiddleUp),
            ShortcutAction::Consume
        );
    }

    #[test]
    fn repeated_chord_requires_a_new_button_down_after_release() {
        let mut state = ShortcutState::default();

        for _ in 0..2 {
            state.handle(ShortcutInput::ShiftDown);
            assert_eq!(
                state.handle(ShortcutInput::MiddleDown),
                ShortcutAction::Toggle
            );
            assert_eq!(
                state.handle(ShortcutInput::MiddleUp),
                ShortcutAction::Consume
            );
            state.handle(ShortcutInput::ShiftUp);
        }
    }
}

#[cfg(any(feature = "shell-platform", test))]
pub(crate) mod keyboard {
    use std::fmt;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct Hotkey {
        pub modifiers: u32,
        pub key: u32,
    }

    impl Hotkey {
        // Values match the public Win32 MOD_* and virtual-key constants.
        const ALT: u32 = 1;
        const CTRL: u32 = 2;
        const SHIFT: u32 = 4;

        pub fn parse(input: &str) -> Result<Self, &'static str> {
            const FORMAT: &str = "Use Ctrl or Alt with A–Z, 0–9, or F1–F11. Add Shift if needed.";
            let mut parts = input.trim().split('+');
            let key = parts.next_back().ok_or(FORMAT)?.trim().to_ascii_uppercase();
            let key = match key.as_bytes() {
                [letter @ (b'A'..=b'Z' | b'0'..=b'9')] => u32::from(*letter),
                [b'F', ..] => match key[1..].parse::<u32>() {
                    Ok(value @ 1..=11) if key == format!("F{value}") => 0x6F + value,
                    _ => return Err(FORMAT),
                },
                _ => return Err(FORMAT),
            };

            let mut modifiers = 0;
            for part in parts {
                let flag = match part.trim().to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => Self::CTRL,
                    "alt" => Self::ALT,
                    "shift" => Self::SHIFT,
                    _ => return Err(FORMAT),
                };
                if modifiers & flag != 0 {
                    return Err(FORMAT);
                }
                modifiers |= flag;
            }
            if modifiers & (Self::CTRL | Self::ALT) == 0 {
                return Err(FORMAT);
            }
            Ok(Self { modifiers, key })
        }
    }

    impl fmt::Display for Hotkey {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            for (flag, name) in [
                (Self::CTRL, "Ctrl+"),
                (Self::ALT, "Alt+"),
                (Self::SHIFT, "Shift+"),
            ] {
                if self.modifiers & flag != 0 {
                    formatter.write_str(name)?;
                }
            }
            match self.key {
                0x70..=0x7A => write!(formatter, "F{}", self.key - 0x6F),
                _ => write!(formatter, "{}", self.key as u8 as char),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::Hotkey;

        #[test]
        fn canonicalizes_a_custom_shortcut_for_storage() {
            let chord = Hotkey::parse(" shift + alt + control + f11 ").unwrap();
            assert_eq!(chord.modifiers, 7);
            assert_eq!(chord.key, 0x7A);
            assert_eq!(chord.to_string(), "Ctrl+Alt+Shift+F11");
            assert_eq!(Hotkey::parse(&chord.to_string()), Ok(chord));
            assert_eq!(Hotkey::parse("Alt+0").unwrap().key, u32::from(b'0'));
        }

        #[test]
        fn rejects_plain_keys_and_reserved_or_ambiguous_combinations() {
            for chord in [
                "",
                "A",
                "Shift+A",
                "Win+A",
                "Ctrl+F12",
                "Ctrl+Ctrl+D",
                "Ctrl++D",
                "Alt+AB",
            ] {
                assert!(Hotkey::parse(chord).is_err(), "{chord}");
            }
        }
    }
}
