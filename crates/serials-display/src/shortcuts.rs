//! Mac text-editing shortcuts, rewritten for a Windows or Linux guest.
//!
//! Command already acts as Control, so Cmd+C, Cmd+V, Cmd+Z and the rest work
//! unchanged. A few Mac shortcuts have different keys on the other side,
//! though: Command+Left is "start of line" (Home), where Control+Left is "back
//! a word"; Option+Left is "back a word", where Alt+Left means something
//! else. Sending the modifiers as they are would do the wrong thing, so these
//! are rewritten: the modifiers the guest should not see are released
//! around the key, and put back when it goes up if they are still held.
//!
//! | Mac                          | Guest                   |
//! |------------------------------|-------------------------|
//! | Command+Left / Right         | Home / End              |
//! | Command+Up / Down            | Control+Home / End      |
//! | Option+Left / Right          | Control+Left / Right    |
//! | Option+Delete (backspace)    | Control+Backspace       |
//! | Option+Forward Delete        | Control+Delete          |
//!
//! Shift stays down, so selecting works as it does on the Mac.

/// `NSEvent` modifier flags, the device-dependent half (see `lib.rs`).
const LEFT_CTRL: usize = 0x1;
const LEFT_CMD: usize = 0x8;
const RIGHT_CMD: usize = 0x10;
const LEFT_OPTION: usize = 0x20;
const RIGHT_OPTION: usize = 0x40;
const RIGHT_CTRL: usize = 0x2000;

/// Linux key codes for the guest's modifiers and keys.
const KEY_LEFT_CTRL: u16 = 29;
const KEY_RIGHT_CTRL: u16 = 97;
const KEY_LEFT_ALT: u16 = 56;
const KEY_RIGHT_ALT: u16 = 100;
const KEY_BACKSPACE: u16 = 14;
const KEY_HOME: u16 = 102;
const KEY_LEFT: u16 = 105;
const KEY_RIGHT: u16 = 106;
const KEY_END: u16 = 107;
const KEY_DELETE: u16 = 111;

/// A shortcut's replacement: the guest key, and whether Control goes with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rewrite {
    pub key: u16,
    pub ctrl: bool,
}

/// What [`press`] changed, so [`release`] can put it back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Undo {
    released: Vec<u16>,
    pressed: Vec<u16>,
}

/// The guest modifier keys that are down because of the Mac's `flags`.
fn held(flags: usize, cmd_is_win: bool) -> Vec<u16> {
    let mut keys = Vec::new();
    let ctrl = |keys: &mut Vec<u16>, code| {
        if !keys.contains(&code) {
            keys.push(code);
        }
    };
    if flags & LEFT_CTRL != 0 || (!cmd_is_win && flags & LEFT_CMD != 0) {
        ctrl(&mut keys, KEY_LEFT_CTRL);
    }
    if flags & RIGHT_CTRL != 0 || (!cmd_is_win && flags & RIGHT_CMD != 0) {
        ctrl(&mut keys, KEY_RIGHT_CTRL);
    }
    if flags & LEFT_OPTION != 0 {
        keys.push(KEY_LEFT_ALT);
    }
    if flags & RIGHT_OPTION != 0 {
        keys.push(KEY_RIGHT_ALT);
    }
    keys
}

fn is_ctrl(code: u16) -> bool {
    code == KEY_LEFT_CTRL || code == KEY_RIGHT_CTRL
}

/// The rewrite for Mac key `key` (a virtual key code) pressed with `flags`,
/// if it is one of the shortcuts above. Anything with Control held, or with
/// both Command and Option, is left alone.
pub fn rewrite(key: u16, flags: usize, cmd_is_win: bool) -> Option<Rewrite> {
    let command = !cmd_is_win && flags & (LEFT_CMD | RIGHT_CMD) != 0;
    let option = flags & (LEFT_OPTION | RIGHT_OPTION) != 0;
    if flags & (LEFT_CTRL | RIGHT_CTRL) != 0 || command == option {
        return None;
    }
    let (code, ctrl) = match (key, command) {
        (123, true) => (KEY_HOME, false),
        (124, true) => (KEY_END, false),
        (126, true) => (KEY_HOME, true),
        (125, true) => (KEY_END, true),
        (123, false) => (KEY_LEFT, true),
        (124, false) => (KEY_RIGHT, true),
        (51, false) => (KEY_BACKSPACE, true),
        (117, false) => (KEY_DELETE, true),
        _ => return None,
    };
    // Up and down have no Option rewrite.
    if matches!(key, 125 | 126) && !command {
        return None;
    }
    Some(Rewrite { key: code, ctrl })
}

/// The guest key events (code, down) for pressing a rewritten shortcut, and
/// what to undo when it is released.
pub fn press(rewrite: Rewrite, flags: usize, cmd_is_win: bool) -> (Vec<(u16, bool)>, Undo) {
    let now = held(flags, cmd_is_win);
    let mut undo = Undo::default();
    let mut events = Vec::new();
    for code in now {
        // Alt never goes with these; Control goes only if wanted.
        if !is_ctrl(code) || !rewrite.ctrl {
            undo.released.push(code);
            events.push((code, false));
        }
    }
    if rewrite.ctrl && !held(flags, cmd_is_win).iter().any(|c| is_ctrl(*c)) {
        undo.pressed.push(KEY_LEFT_CTRL);
        events.push((KEY_LEFT_CTRL, true));
    }
    events.push((rewrite.key, true));
    (events, undo)
}

/// The guest key events for releasing the shortcut: the key, the modifiers
/// that were added, and those that were removed and are still held.
pub fn release(rewrite: Rewrite, undo: &Undo, flags: usize, cmd_is_win: bool) -> Vec<(u16, bool)> {
    let still = held(flags, cmd_is_win);
    let mut events = vec![(rewrite.key, false)];
    events.extend(undo.pressed.iter().map(|code| (*code, false)));
    events.extend(
        undo.released
            .iter()
            .filter(|code| still.contains(code))
            .map(|code| (*code, true)),
    );
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHIFT: usize = 0x2;

    #[test]
    fn command_arrows_are_home_and_end() {
        let r = rewrite(123, LEFT_CMD, false).unwrap();
        assert_eq!(
            r,
            Rewrite {
                key: KEY_HOME,
                ctrl: false
            }
        );
        let (events, undo) = press(r, LEFT_CMD, false);
        // Command was Control for the guest; it must not be while Home goes
        // down.
        assert_eq!(events, [(KEY_LEFT_CTRL, false), (KEY_HOME, true)]);
        // Released with Command still down: Control comes back.
        assert_eq!(
            release(r, &undo, LEFT_CMD, false),
            [(KEY_HOME, false), (KEY_LEFT_CTRL, true)]
        );
        // Released after Command already went up: Control stays up, or it
        // would be stuck down.
        assert_eq!(release(r, &undo, 0, false), [(KEY_HOME, false)]);
    }

    #[test]
    fn command_up_and_down_keep_control() {
        let r = rewrite(126, RIGHT_CMD, false).unwrap();
        assert_eq!(
            r,
            Rewrite {
                key: KEY_HOME,
                ctrl: true
            }
        );
        let (events, undo) = press(r, RIGHT_CMD, false);
        assert_eq!(events, [(KEY_HOME, true)], "Control is already down");
        assert_eq!(release(r, &undo, RIGHT_CMD, false), [(KEY_HOME, false)]);
        assert_eq!(rewrite(125, LEFT_CMD, false).unwrap().key, KEY_END);
    }

    #[test]
    fn option_arrows_become_control_arrows() {
        let r = rewrite(124, LEFT_OPTION, false).unwrap();
        assert_eq!(
            r,
            Rewrite {
                key: KEY_RIGHT,
                ctrl: true
            }
        );
        let (events, undo) = press(r, LEFT_OPTION, false);
        assert_eq!(
            events,
            [
                (KEY_LEFT_ALT, false),
                (KEY_LEFT_CTRL, true),
                (KEY_RIGHT, true)
            ]
        );
        assert_eq!(
            release(r, &undo, LEFT_OPTION, false),
            [
                (KEY_RIGHT, false),
                (KEY_LEFT_CTRL, false),
                (KEY_LEFT_ALT, true)
            ]
        );
        // Option let go first: Alt is not pressed again.
        assert_eq!(
            release(r, &undo, 0, false),
            [(KEY_RIGHT, false), (KEY_LEFT_CTRL, false)]
        );
    }

    #[test]
    fn option_delete_deletes_a_word() {
        assert_eq!(
            rewrite(51, RIGHT_OPTION, false),
            Some(Rewrite {
                key: KEY_BACKSPACE,
                ctrl: true
            })
        );
        assert_eq!(
            rewrite(117, LEFT_OPTION, false),
            Some(Rewrite {
                key: KEY_DELETE,
                ctrl: true
            })
        );
    }

    #[test]
    fn shift_is_left_alone_so_selection_works() {
        let flags = LEFT_CMD | SHIFT;
        let r = rewrite(124, flags, false).unwrap();
        let (events, _) = press(r, flags, false);
        assert!(events.iter().all(|(code, _)| *code != 42));
    }

    #[test]
    fn other_combinations_are_not_rewritten() {
        // Plain arrows, Command alone with a letter, Control+arrow, and
        // Command+Option together.
        assert_eq!(rewrite(123, 0, false), None);
        assert_eq!(rewrite(8, LEFT_CMD, false), None);
        assert_eq!(rewrite(123, LEFT_CTRL, false), None);
        assert_eq!(rewrite(123, LEFT_CMD | LEFT_OPTION, false), None);
        assert_eq!(rewrite(126, LEFT_OPTION, false), None);
        assert_eq!(rewrite(51, LEFT_CMD, false), None);
    }

    #[test]
    fn with_command_as_the_windows_key_only_option_shortcuts_apply() {
        assert_eq!(rewrite(123, LEFT_CMD, true), None);
        assert_eq!(
            rewrite(123, LEFT_OPTION, true),
            Some(Rewrite {
                key: KEY_LEFT,
                ctrl: true
            })
        );
    }
}
