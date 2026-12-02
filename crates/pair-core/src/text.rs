//! Text positions and the core's mirror of editor buffers.
//!
//! A buffer is a plain `String`. Positions on the editor wire are
//! `(line, character)` pairs, zero based, where `character` counts UTF-8
//! bytes or UTF-16 code units depending on what the adapter negotiated
//! (Neovim speaks bytes, VS Code speaks UTF-16). Positions the agent sees are
//! one based lines and one based columns counted in Unicode scalar values.

use serde::{Deserialize, Serialize};

/// How an adapter counts columns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Encoding {
    #[serde(rename = "utf-8")]
    Utf8,
    #[default]
    #[serde(rename = "utf-16")]
    Utf16,
}

/// A wire position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Pos {
    pub line: u32,
    pub character: u32,
}

/// A wire range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Range {
    pub start: Pos,
    pub end: Pos,
}

fn line_start(text: &str, line: u32) -> Option<usize> {
    let mut start = 0usize;
    for _ in 0..line {
        let rest = &text[start..];
        let nl = rest.find('\n')?;
        start += nl + 1;
    }
    Some(start)
}

fn line_end(text: &str, start: usize) -> usize {
    text[start..].find('\n').map_or(text.len(), |i| start + i)
}

fn col_to_byte(line: &str, col: u32, enc: Encoding) -> usize {
    match enc {
        Encoding::Utf8 => {
            let mut b = (col as usize).min(line.len());
            while !line.is_char_boundary(b) {
                b -= 1;
            }
            b
        }
        Encoding::Utf16 => {
            let mut units = 0u32;
            for (i, ch) in line.char_indices() {
                if units >= col {
                    return i;
                }
                units += ch.len_utf16() as u32;
            }
            line.len()
        }
    }
}

fn byte_to_col(line_prefix: &str, enc: Encoding) -> u32 {
    match enc {
        Encoding::Utf8 => line_prefix.len() as u32,
        Encoding::Utf16 => line_prefix.chars().map(|c| c.len_utf16() as u32).sum(),
    }
}

/// Byte offset of a wire position. Positions past the end clamp to it.
pub fn offset_of(text: &str, pos: Pos, enc: Encoding) -> usize {
    let Some(start) = line_start(text, pos.line) else {
        return text.len();
    };
    let end = line_end(text, start);
    start + col_to_byte(&text[start..end], pos.character, enc)
}

/// Wire position of a byte offset.
pub fn pos_of(text: &str, offset: usize, enc: Encoding) -> Pos {
    let offset = clamp_boundary(text, offset);
    let before = &text[..offset];
    let line = before.matches('\n').count() as u32;
    let ls = before.rfind('\n').map_or(0, |i| i + 1);
    Pos { line, character: byte_to_col(&text[ls..offset], enc) }
}

/// Clamp `offset` into `text` and back onto a char boundary.
pub fn clamp_boundary(text: &str, offset: usize) -> usize {
    let mut o = offset.min(text.len());
    while !text.is_char_boundary(o) {
        o -= 1;
    }
    o
}

/// The lines an agent sees: no trailing empty line for a final newline.
pub fn agent_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

/// Byte offset of a one based line and one based column (in chars).
/// Line `n + 1` (one past the last) addresses the end of the text.
pub fn offset_of_agent(text: &str, line: u32, col: u32) -> Option<usize> {
    let line = line.max(1);
    let start = line_start(text, line - 1)?;
    let end = line_end(text, start);
    let l = &text[start..end];
    let col = col.max(1) as usize - 1;
    let b = l.char_indices().nth(col).map_or(l.len(), |(i, _)| i);
    Some(start + b)
}

/// One based line and column (in chars) of a byte offset.
pub fn agent_pos_of(text: &str, offset: usize) -> (u32, u32) {
    let offset = clamp_boundary(text, offset);
    let before = &text[..offset];
    let line = before.matches('\n').count() as u32 + 1;
    let ls = before.rfind('\n').map_or(0, |i| i + 1);
    (line, text[ls..offset].chars().count() as u32 + 1)
}

/// Shift an offset across a replacement of `start..old_end` by `new_len`
/// bytes. Offsets inside the replaced span move to its new end.
pub fn shift(offset: usize, start: usize, old_end: usize, new_len: usize) -> usize {
    if offset <= start {
        offset
    } else if offset >= old_end {
        offset - (old_end - start) + new_len
    } else {
        start + new_len
    }
}

/// Compare file contents, ignoring one difference in trailing newlines
/// (Neovim writes `eol`, the mirror may not carry it).
pub fn same_content(a: &str, b: &str) -> bool {
    a.strip_suffix('\n').unwrap_or(a) == b.strip_suffix('\n').unwrap_or(b)
}

/// Whether bytes look like text we can show and diff.
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|b| *b == 0) || std::str::from_utf8(bytes).is_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_and_utf8_columns_round_trip() {
        let text = "a😀b\nxyz\n";
        // 😀 is 4 bytes, 2 UTF-16 units.
        let b_off = "a😀".len();
        assert_eq!(pos_of(text, b_off, Encoding::Utf16), Pos { line: 0, character: 3 });
        assert_eq!(pos_of(text, b_off, Encoding::Utf8), Pos { line: 0, character: 5 });
        assert_eq!(offset_of(text, Pos { line: 0, character: 3 }, Encoding::Utf16), b_off);
        assert_eq!(offset_of(text, Pos { line: 0, character: 5 }, Encoding::Utf8), b_off);
        // Past the end of a line clamps to the line end; line past the end clamps to text end.
        assert_eq!(offset_of(text, Pos { line: 1, character: 99 }, Encoding::Utf16), 10);
        assert_eq!(offset_of(text, Pos { line: 2, character: 0 }, Encoding::Utf8), text.len());
        assert_eq!(offset_of(text, Pos { line: 9, character: 0 }, Encoding::Utf8), text.len());
    }

    #[test]
    fn agent_positions_are_one_based_chars() {
        let text = "fn main() {\n    let é = 1;\n}\n";
        let off = offset_of_agent(text, 2, 9).unwrap();
        assert_eq!(&text[off..off + 2], "é");
        assert_eq!(agent_pos_of(text, off), (2, 9));
        assert_eq!(agent_lines(text), vec!["fn main() {", "    let é = 1;", "}"]);
        assert_eq!(offset_of_agent(text, 4, 1), Some(text.len()));
        assert_eq!(offset_of_agent(text, 9, 1), None);
    }

    #[test]
    fn shift_offsets() {
        assert_eq!(shift(3, 5, 8, 1), 3);
        assert_eq!(shift(10, 5, 8, 1), 8);
        assert_eq!(shift(6, 5, 8, 1), 6);
        assert_eq!(shift(5, 5, 5, 4), 5);
    }

    #[test]
    fn content_comparison_ignores_one_trailing_newline() {
        assert!(same_content("a\nb\n", "a\nb"));
        assert!(!same_content("a\nb\n", "a\nc"));
        assert!(looks_binary(b"\x00\x01"));
        assert!(!looks_binary(b"hello"));
    }
}
