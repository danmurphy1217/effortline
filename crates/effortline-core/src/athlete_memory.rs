//! The athlete's memory (D17): one short Markdown document about who the athlete is. The app
//! reads it only as lines. It bounds and checks the text and applies an update's line edits, all
//! or none; it never interprets the Markdown, so the athlete can write anything that fits.

use std::collections::BTreeMap;

/// The most characters memory may hold, about 375 tokens of the local model's context.
pub const MAX_MEMORY_CHARS: usize = 1_500;

/// The outline that an update starts from when memory is empty.
pub const MEMORY_OUTLINE: &str = "## About\n## Goals\n## Preferences\n## Health and circumstances";

/// One edit an update makes. Line numbers count from 1 in the memory the update read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryEdit {
    /// Insert one line after line `after`; 0 inserts at the top.
    Add { after: usize, text: String },
    /// Swap line `line` for a new line.
    Replace { line: usize, text: String },
    /// Delete line `line`.
    Remove { line: usize },
}

/// Why memory text or an update's edits were refused. Nothing is changed when this is returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryError {
    /// An edit names a line that the memory does not have.
    NoSuchLine,
    /// Two edits replace or remove the same line.
    LineEditedTwice,
    /// The text holds a control character, or an edit's line is empty or holds a line break.
    InvalidText,
    /// The result is longer than `MAX_MEMORY_CHARS`.
    TooLong,
}

impl MemoryError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoSuchLine => "memory_no_such_line",
            Self::LineEditedTwice => "memory_line_edited_twice",
            Self::InvalidText => "memory_invalid_text",
            Self::TooLong => "memory_too_long",
        }
    }
}

/// Memory text as it is stored: line breaks as `\n`, and no trailing blank space.
pub fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_end()
        .to_owned()
}

/// Check text the athlete saves: no control characters except line breaks and tabs, and within
/// the size limit.
pub fn check_text(text: &str) -> Result<(), MemoryError> {
    if text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(MemoryError::InvalidText);
    }
    if text.chars().count() > MAX_MEMORY_CHARS {
        return Err(MemoryError::TooLong);
    }
    Ok(())
}

/// The lines an update reads and edits: the memory, or the outline when memory is empty.
fn update_base(memory: &str) -> &str {
    if memory.trim().is_empty() {
        MEMORY_OUTLINE
    } else {
        memory
    }
}

/// The memory as an update sees it, with each line's number, such as `2: ## Goals`.
pub fn numbered_lines(memory: &str) -> String {
    update_base(memory)
        .split('\n')
        .enumerate()
        .map(|(index, line)| format!("{}: {line}", index + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

fn check_line(text: &str) -> Result<(), MemoryError> {
    if text.trim().is_empty() || text.chars().any(|c| c.is_control() && c != '\t') {
        return Err(MemoryError::InvalidText);
    }
    Ok(())
}

/// Apply an update's edits to the memory it read, all or none. Lines that no edit names stay
/// exactly as they were. An add that repeats a line already in memory, or an earlier add, is
/// dropped, so memory never holds the same line twice. An empty list changes nothing.
pub fn apply_edits(memory: &str, edits: &[MemoryEdit]) -> Result<String, MemoryError> {
    if edits.is_empty() {
        return Ok(memory.to_owned());
    }
    let lines: Vec<&str> = update_base(memory).split('\n').collect();
    let mut changed: BTreeMap<usize, Option<&str>> = BTreeMap::new();
    let mut added: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
    for edit in edits {
        match edit {
            MemoryEdit::Add { after, text } => {
                check_line(text)?;
                if *after > lines.len() {
                    return Err(MemoryError::NoSuchLine);
                }
                added.entry(*after).or_default().push(text.as_str());
            }
            MemoryEdit::Replace { line, text } => {
                check_line(text)?;
                name_line(&mut changed, lines.len(), *line, Some(text.as_str()))?;
            }
            MemoryEdit::Remove { line } => name_line(&mut changed, lines.len(), *line, None)?,
        }
    }
    let mut seen: std::collections::HashSet<&str> = lines.iter().map(|line| line.trim()).collect();
    let mut new_lines = |after: usize| -> Vec<&str> {
        added
            .get(&after)
            .into_iter()
            .flatten()
            .copied()
            .filter(|text| seen.insert(text.trim()))
            .collect()
    };
    let mut result: Vec<&str> = new_lines(0);
    for (index, line) in lines.iter().enumerate() {
        let number = index + 1;
        match changed.get(&number) {
            Some(Some(text)) => result.push(text),
            Some(None) => {}
            None => result.push(line),
        }
        result.extend(new_lines(number));
    }
    let result = normalize(&result.join("\n"));
    if result.chars().count() > MAX_MEMORY_CHARS {
        return Err(MemoryError::TooLong);
    }
    Ok(result)
}

fn name_line<'a>(
    changed: &mut BTreeMap<usize, Option<&'a str>>,
    line_count: usize,
    line: usize,
    text: Option<&'a str>,
) -> Result<(), MemoryError> {
    if line == 0 || line > line_count {
        return Err(MemoryError::NoSuchLine);
    }
    if changed.insert(line, text).is_some() {
        return Err(MemoryError::LineEditedTwice);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEMORY: &str = "## About\n- Runs since 2019\n## Goals\n- Half marathon in May (said 2026-01-10)\n## Preferences\n## Health and circumstances\n- Left ankle sprain (since 2026-02-01)";

    fn add(after: usize, text: &str) -> MemoryEdit {
        MemoryEdit::Add {
            after,
            text: text.into(),
        }
    }

    fn replace(line: usize, text: &str) -> MemoryEdit {
        MemoryEdit::Replace {
            line,
            text: text.into(),
        }
    }

    #[test]
    fn edits_change_only_the_lines_they_name() {
        let edited = apply_edits(
            MEMORY,
            &[
                replace(
                    7,
                    "- Left ankle sprain (since 2026-02-01; running again 2026-02-20)",
                ),
                add(5, "- Runs in the morning (said 2026-02-21)"),
            ],
        )
        .unwrap();
        assert_eq!(
            edited,
            "## About\n- Runs since 2019\n## Goals\n- Half marathon in May (said 2026-01-10)\n## Preferences\n- Runs in the morning (said 2026-02-21)\n## Health and circumstances\n- Left ankle sprain (since 2026-02-01; running again 2026-02-20)"
        );
        let untouched: Vec<&str> = MEMORY.split('\n').take(5).collect();
        assert!(edited.starts_with(&untouched.join("\n")));
    }

    #[test]
    fn an_add_that_repeats_a_line_is_dropped() {
        let edited = apply_edits(
            "## Goals\n- Marathon",
            &[
                add(0, "## Goals"),
                add(1, "- Marathon"),
                add(2, "- 10K"),
                add(2, "- 10K"),
            ],
        )
        .unwrap();
        assert_eq!(edited, "## Goals\n- Marathon\n- 10K");
    }

    #[test]
    fn a_merge_replaces_one_line_and_removes_its_duplicate() {
        let memory = "## Goals\n- Half marathon in May\n- Race on 2026-05-17";
        let merged = apply_edits(
            memory,
            &[
                replace(2, "- Half marathon on 2026-05-17"),
                MemoryEdit::Remove { line: 3 },
            ],
        )
        .unwrap();
        assert_eq!(merged, "## Goals\n- Half marathon on 2026-05-17");
    }

    #[test]
    fn an_empty_memory_is_edited_from_the_outline() {
        assert_eq!(
            numbered_lines(""),
            "1: ## About\n2: ## Goals\n3: ## Preferences\n4: ## Health and circumstances"
        );
        assert_eq!(
            apply_edits("", &[add(2, "- Marathon in October")]).unwrap(),
            "## About\n## Goals\n- Marathon in October\n## Preferences\n## Health and circumstances"
        );
        assert_eq!(
            apply_edits("", &[]).unwrap(),
            "",
            "no edits leave memory empty"
        );
    }

    #[test]
    fn adds_after_the_same_line_keep_their_order_and_zero_is_the_top() {
        let edited =
            apply_edits("## Goals", &[add(1, "- A"), add(1, "- B"), add(0, "Note")]).unwrap();
        assert_eq!(edited, "Note\n## Goals\n- A\n- B");
    }

    #[test]
    fn one_bad_edit_refuses_the_whole_list() {
        let refused = |edits: &[MemoryEdit]| apply_edits(MEMORY, edits).unwrap_err();
        assert_eq!(
            refused(&[replace(1, "- ok"), replace(8, "- no")]),
            MemoryError::NoSuchLine
        );
        assert_eq!(
            refused(&[MemoryEdit::Remove { line: 0 }]),
            MemoryError::NoSuchLine
        );
        assert_eq!(refused(&[add(8, "- no")]), MemoryError::NoSuchLine);
        assert_eq!(
            refused(&[replace(2, "- a"), MemoryEdit::Remove { line: 2 }]),
            MemoryError::LineEditedTwice
        );
        assert_eq!(refused(&[add(1, "two\nlines")]), MemoryError::InvalidText);
        assert_eq!(refused(&[replace(2, "  ")]), MemoryError::InvalidText);
        assert_eq!(refused(&[add(1, "bell\u{7}")]), MemoryError::InvalidText);
        assert_eq!(
            refused(&[add(1, &"x".repeat(MAX_MEMORY_CHARS))]),
            MemoryError::TooLong
        );
    }

    #[test]
    fn athlete_text_is_normalized_and_bounded() {
        assert_eq!(normalize("a\r\nb\rc  \n\n"), "a\nb\nc");
        assert_eq!(check_text("## Goals\n\t- Tabs are fine"), Ok(()));
        assert_eq!(check_text("nul\u{0}"), Err(MemoryError::InvalidText));
        assert_eq!(
            check_text(&"é".repeat(MAX_MEMORY_CHARS)),
            Ok(()),
            "the limit counts characters, not bytes"
        );
        assert_eq!(
            check_text(&"é".repeat(MAX_MEMORY_CHARS + 1)),
            Err(MemoryError::TooLong)
        );
    }
}
