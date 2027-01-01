//! Metrics and encoding for the standard Helvetica text drawn by the
//! prepress slug (page information) and form appearance streams.
//!
//! The widths are the standard Helvetica AFM metrics for WinAnsiEncoding
//! (in 1/1000 em). No font is embedded: `/Helvetica` is one of the PDF
//! standard 14 fonts, and `/Encoding /WinAnsiEncoding` gives the byte
//! mapping to its glyph set.

/// Helvetica advance widths for ASCII 0x20..=0x7E (1/1000 em), from the
/// standard Helvetica AFM.
const ASCII_WIDTHS: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278,
    278, // 0x20-0x2F
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584,
    556, // 0x30-0x3F
    1015, 667, 667, 722, 722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722,
    778, // 0x40-0x4F
    667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 278, 278, 278, 469,
    556, // 0x50-0x5F
    333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500, 222, 833, 556,
    556, // 0x60-0x6F
    556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584, // 0x70-0x7E
];

/// The Helvetica advance width, in 1/1000 em, of a WinAnsi byte. Codes
/// outside the encoding have width 0.
fn win_ansi_width(byte: u8) -> u16 {
    if (0x20..=0x7E).contains(&byte) {
        return ASCII_WIDTHS[usize::from(byte - 0x20)];
    }
    match byte {
        // 0x80..=0x9F: Windows-1252 punctuation and ligatures.
        0x80 => 556,  // Euro
        0x82 => 278,  // single low-9 quotation mark
        0x83 => 556,  // florin
        0x84 => 333,  // double low-9 quotation mark
        0x85 => 1000, // ellipsis
        0x86 => 556,  // dagger
        0x87 => 556,  // double dagger
        0x88 => 333,  // circumflex
        0x89 => 1000, // per mille
        0x8A => 667,  // S caron
        0x8B => 333,  // single left angle quote
        0x8C => 1000, // OE
        0x8E => 611,  // Z caron
        0x91 => 222,  // left single quote
        0x92 => 222,  // right single quote
        0x93 => 333,  // left double quote
        0x94 => 333,  // right double quote
        0x95 => 350,  // bullet
        0x96 => 556,  // en dash
        0x97 => 1000, // em dash
        0x98 => 333,  // tilde
        0x99 => 1000, // trademark
        0x9A => 500,  // s caron
        0x9B => 333,  // single right angle quote
        0x9C => 944,  // oe
        0x9E => 500,  // z caron
        0x9F => 667,  // Y diaeresis
        // 0xA0..=0xFF: Latin-1.
        0xA0 => 278,
        0xA1 => 333,
        0xA2..=0xA5 => 556,
        0xA6 => 260,
        0xA7 => 556,
        0xA8 => 333,
        0xA9 => 737,
        0xAA => 370,
        0xAB => 556,
        0xAC => 584,
        0xAD => 333,
        0xAE => 737,
        0xAF => 333,
        0xB0 => 400,
        0xB1 => 584,
        0xB2..=0xB4 => 333,
        0xB5 => 556,
        0xB6 => 537,
        0xB7 => 278,
        0xB8 => 333,
        0xB9 => 333,
        0xBA => 365,
        0xBB => 556,
        0xBC..=0xBE => 834,
        0xBF => 611,
        0xC0..=0xC5 => 667,
        0xC6 => 1000,
        0xC7 => 722,
        0xC8..=0xCB => 667,
        0xCC..=0xCF => 278,
        0xD0 => 722,
        0xD1 => 722,
        0xD2..=0xD6 => 778,
        0xD7 => 584,
        0xD8 => 778,
        0xD9..=0xDC => 722,
        0xDD => 667,
        0xDE => 667,
        0xDF => 611,
        0xE0..=0xE5 => 556,
        0xE6 => 889,
        0xE7 => 500,
        0xE8..=0xEB => 556,
        0xEC..=0xEF => 278,
        0xF0 => 556,
        0xF1 => 556,
        0xF2..=0xF6 => 556,
        0xF7 => 584,
        0xF8 => 611,
        0xF9..=0xFC => 556,
        0xFD => 500,
        0xFE => 556,
        0xFF => 556,
        _ => 0,
    }
}

/// The WinAnsi byte for a Unicode scalar, when WinAnsiEncoding covers it.
pub(crate) fn win_ansi_byte(ch: char) -> Option<u8> {
    let code = ch as u32;
    match code {
        0x20..=0x7E => Some(code as u8),
        0xA0..=0xFF => Some(code as u8),
        _ => match ch {
            '\u{20AC}' => Some(0x80), // Euro
            '\u{201A}' => Some(0x82),
            '\u{0192}' => Some(0x83),
            '\u{201E}' => Some(0x84),
            '\u{2026}' => Some(0x85), // ellipsis
            '\u{2020}' => Some(0x86),
            '\u{2021}' => Some(0x87),
            '\u{02C6}' => Some(0x88),
            '\u{2030}' => Some(0x89),
            '\u{0160}' => Some(0x8A),
            '\u{2039}' => Some(0x8B),
            '\u{0152}' => Some(0x8C),
            '\u{017D}' => Some(0x8E),
            '\u{2018}' => Some(0x91),
            '\u{2019}' => Some(0x92),
            '\u{201C}' => Some(0x93),
            '\u{201D}' => Some(0x94),
            '\u{2022}' => Some(0x95), // bullet
            '\u{2013}' => Some(0x96), // en dash
            '\u{2014}' => Some(0x97), // em dash
            '\u{02DC}' => Some(0x98),
            '\u{2122}' => Some(0x99), // trademark
            '\u{0161}' => Some(0x9A),
            '\u{203A}' => Some(0x9B),
            '\u{0153}' => Some(0x9C),
            '\u{017E}' => Some(0x9E),
            '\u{0178}' => Some(0x9F),
            _ => None,
        },
    }
}

/// The WinAnsi bytes for `text`; characters outside the encoding become
/// `?` (0x3F), the same replacement the appearance streams and the page
/// information line draw.
pub(crate) fn encode_win_ansi(text: &str) -> Vec<u8> {
    text.chars()
        .map(|ch| win_ansi_byte(ch).unwrap_or(b'?'))
        .collect()
}

/// The advance width of `text` at `size` points in Helvetica.
pub(crate) fn text_width(text: &str, size: f64) -> f64 {
    let units: u32 = text
        .chars()
        .map(|ch| u32::from(win_ansi_width(win_ansi_byte(ch).unwrap_or(b'?'))))
        .sum();
    f64::from(units) * size / 1000.0
}

/// A PDF literal string for `text`, WinAnsi-encoded: printable ASCII as
/// itself except `(`, `)` and `\` (backslash-escaped); every other byte as
/// a three-digit octal escape.
pub(crate) fn literal_string(text: &str) -> String {
    let mut out = String::from("(");
    for byte in encode_win_ansi(text) {
        match byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(byte as char);
            }
            0x20..=0x7E => out.push(byte as char),
            other => out.push_str(&format!("\\{other:03o}")),
        }
    }
    out.push(')');
    out
}

/// As much of `text` as is at most `max` wide at `size` in Helvetica, with
/// an ellipsis when some is left out. Empty when not even a letter and the
/// ellipsis fit. The ellipsis is the WinAnsi 0x85 glyph (U+2026).
pub(crate) fn fitted(text: &str, size: f64, max: f64) -> String {
    if text_width(text, size) <= max {
        return text.to_owned();
    }
    let ellipsis = "\u{2026}";
    let room = max - text_width(ellipsis, size);
    let mut used = 0.0;
    let mut cut_at = None;
    for (index, ch) in text.char_indices() {
        used += text_width(&ch.to_string(), size);
        if used > room {
            cut_at = Some(index);
            break;
        }
    }
    let kept = cut_at
        .and_then(|index| text.get(..index))
        .unwrap_or_default()
        .trim_end();
    if kept.is_empty() {
        String::new()
    } else {
        format!("{kept}{ellipsis}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helvetica_metrics_match_the_standard_widths() {
        assert_eq!(text_width("", 12.0), 0.0);
        // The standard Helvetica advance of a space and of the digits.
        assert_eq!(text_width(" ", 1000.0), 278.0);
        assert_eq!(text_width("A", 1000.0), 667.0);
        assert_eq!(text_width("i", 1000.0), 222.0);
        assert_eq!(
            text_width("Hello", 10.0),
            (722.0 + 556.0 + 222.0 + 222.0 + 556.0) * 10.0 / 1000.0
        );
        // The ellipsis is WinAnsi 0x85, a 1000-unit glyph.
        assert_eq!(text_width("\u{2026}", 6.0), 6.0);
        // Unmappable characters take the replacement `?` width.
        assert_eq!(text_width("\u{4E2D}", 10.0), 556.0 * 10.0 / 1000.0);
    }

    #[test]
    fn win_ansi_encoding_covers_latin_one_and_punctuation() {
        assert_eq!(encode_win_ansi("A"), b"A");
        assert_eq!(encode_win_ansi("\u{00E9}"), vec![0xE9]);
        assert_eq!(encode_win_ansi("\u{2026}"), vec![0x85]);
        assert_eq!(encode_win_ansi("\u{2014}"), vec![0x97]);
        assert_eq!(encode_win_ansi("\u{20AC}"), vec![0x80]);
        assert_eq!(encode_win_ansi("\u{4E2D}"), b"?");
    }

    #[test]
    fn literal_strings_escape_delimiters_and_non_ascii() {
        assert_eq!(literal_string("Page 1"), "(Page 1)");
        assert_eq!(literal_string("a(b)\\c"), "(a\\(b\\)\\\\c)");
        assert_eq!(literal_string("\u{00E9}\u{2026}"), "(\\351\\205)");
    }

    #[test]
    fn fitted_shortens_with_an_ellipsis() {
        assert_eq!(fitted("Page 1", 7.0, 1000.0), "Page 1");
        let wide = fitted("Annual Report 2026", 7.0, 40.0);
        assert!(wide.ends_with("\u{2026}"), "{wide}");
        assert!(text_width(&wide, 7.0) <= 40.0);
        // Too narrow for even one letter plus the ellipsis.
        assert_eq!(fitted("Annual", 7.0, 2.0), "");
    }
}
