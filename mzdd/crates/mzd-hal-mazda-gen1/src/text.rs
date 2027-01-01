// SPDX-License-Identifier: GPL-3.0-or-later
//! Texts from outside the car: names on a disc, songs from a radio station.

/// Text as it may be shown. Whoever made the disc or runs the station decides what is in it, so
/// everything that would change how other text is shown is removed. `None` if nothing readable is
/// left.
pub(crate) fn readable(text: &str) -> Option<String> {
    let is_gap = |c: char| c.is_whitespace() || c == char::REPLACEMENT_CHARACTER;
    let text: String = text
        .chars()
        .take_while(|&c| c != '\0')
        .filter(|&c| !is_invisible(c))
        .collect();
    // The end can be half a character, where the message had no more room.
    let text = text.trim_start().trim_end_matches(is_gap);
    (!text.chars().all(is_gap)).then(|| text.to_string())
}

/// Control characters and those that reverse, join or hide text.
pub(crate) fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
        )
}

/// ISO 8859-1.
pub(crate) fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

pub(crate) fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units = bytes.chunks_exact(2).map(|b| unit([b[0], b[1]]));
    char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}
