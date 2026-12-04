//! Text from users, couriers or the AI shown on an administrator's terminal (bug fixes 6c).
//!
//! A control character (ESC above all) in a login's label, a courier's name or a repair's
//! summary could move the cursor, rewrite lines or retitle the terminal when an admin command
//! lists it; a text-direction mark makes it read other than it is.

/// A character that must not reach a terminal: a control character, or one that changes the
/// direction text is shown in (U+202A to U+202E, U+2066 to U+2069, U+200E, U+200F, U+061C).
pub fn unsafe_to_show(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}')
}

/// `text` without the characters that must not reach a terminal.
pub fn shown(text: &str) -> String {
    text.chars().filter(|&c| !unsafe_to_show(c)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_and_direction_marks_are_left_out() {
        assert_eq!(shown("a\u{1b}]0;owned\u{7}b"), "a]0;ownedb");
        assert_eq!(shown("x\u{202E}gnp.exe\r\ny\u{9b}"), "xgnp.exey");
        assert_eq!(shown("Ünïcödé label ✓"), "Ünïcödé label ✓");
    }
}
