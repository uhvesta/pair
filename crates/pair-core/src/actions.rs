//! The actions an agent sends in `step`, and how their targets resolve
//! against buffer text.

use serde::{Deserialize, Serialize};

use crate::text;

/// The cursor marker inside `type` text: where the cursor rests afterwards.
pub const CURSOR_MARKER: char = '▌';

/// Where an action points. Every field is optional; what is given decides
/// how it resolves (see [`Target::resolve_point`] and
/// [`Target::resolve_range`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    /// File path, relative to the project root or absolute. Defaults to the
    /// file the agent cursor is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// One based line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// One based column, in characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    /// One based end line for ranges (inclusive when `end_col` is absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    /// One based end column, exclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_col: Option<u32>,
    /// Exact text to find.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find: Option<String>,
    /// Which match of `find`, one based. Defaults to the first match after
    /// the agent cursor, wrapping to the start of the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<u32>,
    /// For points from `find`: `start` (default) or `end` of the match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

/// One step action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    /// Narrate to the human.
    Say { text: String },
    /// Move the agent cursor.
    Move {
        #[serde(flatten)]
        to: Target,
    },
    /// Select a range.
    Select {
        #[serde(flatten)]
        range: Target,
    },
    /// Type at the cursor, replacing the selection, at human pace.
    Type {
        text: String,
        #[serde(flatten)]
        at: Target,
    },
    /// Insert at once.
    TypeFast {
        text: String,
        #[serde(flatten)]
        at: Target,
    },
    /// Delete the selection or the given range.
    Delete {
        #[serde(flatten)]
        range: Target,
    },
    /// Draw attention to a place.
    Point {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(flatten)]
        to: Target,
    },
    /// Run a shell command in the editor's terminal, with confirmation.
    Run {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
}

impl Action {
    pub fn kind(&self) -> &'static str {
        match self {
            Action::Say { .. } => "say",
            Action::Move { .. } => "move",
            Action::Select { .. } => "select",
            Action::Type { .. } => "type",
            Action::TypeFast { .. } => "type_fast",
            Action::Delete { .. } => "delete",
            Action::Point { .. } => "point",
            Action::Run { .. } => "run",
        }
    }
}

/// Parse a list of actions, naming the first bad one.
pub fn parse_actions(v: &serde_json::Value) -> Result<Vec<Action>, String> {
    let arr = v.as_array().ok_or_else(|| "`actions` must be an array".to_string())?;
    arr.iter()
        .enumerate()
        .map(|(i, a)| {
            check_keys(a).map_err(|e| format!("action {i} is invalid: {e}"))?;
            serde_json::from_value::<Action>(a.clone()).map_err(|e| format!("action {i} is invalid: {e}"))
        })
        .collect()
}

const TARGET_KEYS: &[&str] = &["file", "line", "col", "end_line", "end_col", "find", "nth", "at"];

/// Serde can't deny unknown fields next to `flatten`, so check by hand: a
/// misspelt key should fail loudly, not be ignored.
fn check_keys(a: &serde_json::Value) -> Result<(), String> {
    let obj = a.as_object().ok_or("an action must be an object")?;
    let kind = obj.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let own: &[&str] = match kind {
        "say" => &["text"],
        "move" | "select" | "delete" => &[],
        "type" | "type_fast" => &["text"],
        "point" => &["label"],
        "run" => &["command", "cwd"],
        // Let serde name the bad variant.
        _ => return Ok(()),
    };
    let targets = !matches!(kind, "say" | "run");
    for k in obj.keys() {
        if k == "type" || own.contains(&k.as_str()) || (targets && TARGET_KEYS.contains(&k.as_str())) {
            continue;
        }
        let mut expected: Vec<&str> = own.to_vec();
        if targets {
            expected.extend_from_slice(TARGET_KEYS);
        }
        return Err(format!("unknown field `{k}` for `{kind}`, expected one of {}", expected.join(", ")));
    }
    Ok(())
}

impl Target {
    pub fn is_empty(&self) -> bool {
        self == &Target::default() || (self.file.is_some() && self.line.is_none() && self.find.is_none())
    }

    fn find_match(&self, text: &str, cursor: usize, needle: &str) -> Result<(usize, usize), String> {
        if needle.is_empty() {
            return Err("`find` is empty".into());
        }
        let all: Vec<usize> = text.match_indices(needle).map(|(i, _)| i).collect();
        if all.is_empty() {
            return Err(format!("text not found: {needle:?}"));
        }
        let start = match self.nth {
            Some(n) => {
                *all.get(n.max(1) as usize - 1).ok_or_else(|| format!("only {} matches of {needle:?}", all.len()))?
            }
            None => *all.iter().find(|&&i| i >= cursor).unwrap_or(&all[0]),
        };
        Ok((start, start + needle.len()))
    }

    /// Resolve to a byte offset in `text`. `cursor` is the agent cursor in
    /// this file, if it is here.
    pub fn resolve_point(&self, text: &str, cursor: usize) -> Result<usize, String> {
        if let Some(needle) = &self.find {
            let (s, e) = self.find_match(text, cursor, needle)?;
            return Ok(if self.at.as_deref() == Some("end") { e } else { s });
        }
        if let Some(line) = self.line {
            return text::offset_of_agent(text, line, self.col.unwrap_or(1))
                .ok_or_else(|| format!("line {line} is past the end of the file"));
        }
        Ok(text::clamp_boundary(text, cursor))
    }

    /// Resolve to a byte range. `selection` is the current selection here.
    pub fn resolve_range(
        &self,
        text: &str,
        cursor: usize,
        selection: Option<(usize, usize)>,
    ) -> Result<(usize, usize), String> {
        if let Some(needle) = &self.find {
            return self.find_match(text, cursor, needle);
        }
        if let Some(line) = self.line {
            let start = text::offset_of_agent(text, line, self.col.unwrap_or(1))
                .ok_or_else(|| format!("line {line} is past the end of the file"))?;
            let end = match (self.end_line, self.end_col) {
                (Some(el), Some(ec)) => text::offset_of_agent(text, el, ec),
                (None, Some(ec)) => text::offset_of_agent(text, line, ec),
                // Whole lines through end_line (or just `line`), with the newline.
                (el, None) => {
                    let last = el.unwrap_or(line);
                    if self.col.is_some() && el.is_none() {
                        // A point: nothing to span.
                        Some(start)
                    } else {
                        text::offset_of_agent(text, last + 1, 1).or(Some(text.len()))
                    }
                }
            }
            .ok_or_else(|| "end of range is past the end of the file".to_string())?;
            if end < start {
                return Err("range ends before it starts".into());
            }
            return Ok((start, end));
        }
        selection.ok_or_else(|| "nothing selected and no range given".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_every_action_kind() {
        let acts = parse_actions(&json!([
            {"type": "say", "text": "hi"},
            {"type": "move", "file": "a.rs", "line": 3},
            {"type": "select", "find": "foo"},
            {"type": "type", "text": "x▌y"},
            {"type": "type_fast", "text": "z"},
            {"type": "delete", "line": 2},
            {"type": "point", "find": "bar", "label": "here"},
            {"type": "run", "command": "cargo test"}
        ]))
        .unwrap();
        assert_eq!(acts.len(), 8);
        assert_eq!(acts[3].kind(), "type");
        let err = parse_actions(&json!([{"type": "say", "text": "x"}, {"type": "fly"}])).unwrap_err();
        assert!(err.starts_with("action 1"), "{err}");
        let err = parse_actions(&json!([{"type": "move", "lien": 3}])).unwrap_err();
        assert!(err.contains("lien"), "{err}");
    }

    #[test]
    fn find_prefers_matches_after_the_cursor() {
        let text = "foo bar foo baz";
        let t = Target { find: Some("foo".into()), ..Default::default() };
        assert_eq!(t.resolve_point(text, 0).unwrap(), 0);
        assert_eq!(t.resolve_point(text, 1).unwrap(), 8);
        assert_eq!(t.resolve_point(text, 12).unwrap(), 0);
        let t = Target { find: Some("foo".into()), at: Some("end".into()), nth: Some(2), ..Default::default() };
        assert_eq!(t.resolve_point(text, 0).unwrap(), 11);
    }

    #[test]
    fn line_ranges_cover_whole_lines() {
        let text = "a\nbb\nccc\n";
        let t = Target { line: Some(2), ..Default::default() };
        assert_eq!(t.resolve_range(text, 0, None).unwrap(), (2, 5));
        let t = Target { line: Some(2), end_line: Some(3), ..Default::default() };
        assert_eq!(t.resolve_range(text, 0, None).unwrap(), (2, 9));
        let t = Target { line: Some(3), col: Some(2), end_col: Some(4), ..Default::default() };
        assert_eq!(t.resolve_range(text, 0, None).unwrap(), (6, 8));
        assert!(Target::default().resolve_range(text, 0, None).is_err());
        assert_eq!(Target::default().resolve_range(text, 0, Some((1, 2))).unwrap(), (1, 2));
    }
}
