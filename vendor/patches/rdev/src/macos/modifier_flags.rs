//! Decode the state attached to THIS event, never a later HID snapshot.
//! Device masks: macOS SDK IOKit/hidsystem/IOLLEvent.h (NX_DEVICE*KEYMASK).
fn masks(code: u16) -> Option<(u64, u64, u64)> {
    Some(match code {
        59 => (0x0001, 0x2001, 0x040000), // left control
        62 => (0x2000, 0x2001, 0x040000), // right control
        56 => (0x0002, 0x0006, 0x020000), // left shift
        60 => (0x0004, 0x0006, 0x020000), // right shift
        55 => (0x0008, 0x0018, 0x100000), // left command
        54 => (0x0010, 0x0018, 0x100000), // right command
        58 => (0x0020, 0x0060, 0x080000), // left option
        61 => (0x0040, 0x0060, 0x080000), // right option
        _ => return None,
    })
}

/// Exact snapshot state; aggregate-only flags cannot establish a side.
pub fn modifier_down(code: u16, flags: u64) -> Option<bool> {
    if code == 57 { return Some(flags & 0x010000 != 0); }
    if code == 63 { return Some(flags & 0x800000 != 0); }
    let (side, family, aggregate) = masks(code)?;
    if flags & family != 0 { Some(flags & side != 0) }
    else if flags & aggregate == 0 { Some(false) }
    else { None }
}

// Aggregate-only synthetic FlagsChanged events do not reveal a physical side
// or whether that side went up while its sibling stays down. Returning None
// makes the native decoder ignore that ambiguous edge rather than invent one.

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn right_option_and_shift_in_both_orders_and_releases() {
        for (code, flags, expected) in [
            (61, 0x080040, true), (60, 0x0a0044, true),
            (61, 0x020004, false), (60, 0, false),
            (60, 0x020004, true), (61, 0x0a0044, true),
            (60, 0x080040, false), (61, 0, false),
        ] { assert_eq!(modifier_down(code, flags), Some(expected)); }
    }
    #[test]
    fn one_side_released_while_the_other_stays_pressed() {
        for (left, right, aggregate, left_bit, right_bit) in [
            (59, 62, 0x040000, 0x0001, 0x2000),
            (56, 60, 0x020000, 0x0002, 0x0004),
            (55, 54, 0x100000, 0x0008, 0x0010),
            (58, 61, 0x080000, 0x0020, 0x0040),
        ] {
            assert_eq!(modifier_down(left, aggregate | right_bit), Some(false));
            assert_eq!(modifier_down(right, aggregate | right_bit), Some(true));
            assert_eq!(modifier_down(left, aggregate | left_bit), Some(true));
            assert_eq!(modifier_down(right, aggregate | left_bit), Some(false));
        }
    }
    #[test]
    fn unrelated_flag_changes_do_not_reverse_the_key_edge() {
        assert_eq!(modifier_down(61, 0x180040), Some(true));
        assert_eq!(modifier_down(61, 0x100008), Some(false));
        assert_eq!(modifier_down(56, 0x12000a), Some(true));
        assert_eq!(modifier_down(56, 0x100008), Some(false));
    }
    #[test]
    fn normal_shortcuts_keep_the_event_modifiers_even_after_hardware_release() {
        // Cmd+Shift+Y's KeyDown carries both flags even if physical keys have
        // already been released by the time a delayed callback processes it.
        let flags = 0x12000a;
        assert_eq!(modifier_down(55, flags), Some(true));
        assert_eq!(modifier_down(56, flags), Some(true));
        assert_eq!(modifier_down(16, flags), None); // Y is not a modifier.
    }
    #[test]
    fn aggregate_synthetic_flags_caps_and_fn_are_supported() {
        assert_eq!(modifier_down(61, 0x080000), None);
        assert_eq!(modifier_down(61, 0), Some(false));
        assert_eq!(modifier_down(57, 0x010000), Some(true));
        assert_eq!(modifier_down(63, 0x800000), Some(true));
    }
}

#[cfg(test)]
mod synthetic_regression {
    use super::*;
    #[test]
    fn aggregate_only_flags_do_not_invent_left_or_right_option() {
        assert_eq!(modifier_down(58, 0x080000), None);
        assert_eq!(modifier_down(61, 0x080000), None);
        assert_eq!(modifier_down(61, 0), Some(false));
    }
    #[test]
    fn ambiguous_release_cannot_become_a_press_or_clear_the_other_side() {
        // A synthetic Left Option release with Right Option held has only
        // the family flag: neither physical state may be guessed from it.
        assert_eq!(modifier_down(58, 0x080000), None);
        assert_eq!(modifier_down(61, 0x080000), None);
        // Native flags give the exact answer, including the held sibling.
        assert_eq!(modifier_down(58, 0x080040), Some(false));
        assert_eq!(modifier_down(61, 0x080040), Some(true));
    }
}
