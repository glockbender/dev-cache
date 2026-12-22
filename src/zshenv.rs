//! Editing the marked `dev-cache` block in `~/.zshenv`.
//!
//! The tool only ever adds or removes lines inside its own block, so rollback
//! is exact: removing the last line removes the block, and the file is again
//! what it was (plus a final newline if it had none).

use std::fmt::Write as _;

/// First line of the managed block.
pub const BEGIN: &str = "# >>> dev-cache >>> managed by `dev-cache enable/disable`";
/// Last line of the managed block.
pub const END: &str = "# <<< dev-cache <<<";

/// `export VAR='value'`, quoted for any value.
#[must_use]
pub fn export_line(var: &str, value: &str) -> String {
    format!("export {var}={}", quoted(value))
}

fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// `path` as one word of a command to copy: quoted only where the shell
/// would read a character otherwise.
#[must_use]
pub fn word(path: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "/._-+".contains(c);
    if path.chars().all(plain) {
        path.to_owned()
    } else {
        quoted(path)
    }
}

fn sets_var(line: &str, var: &str) -> bool {
    line.trim_start()
        .strip_prefix("export ")
        .and_then(|rest| rest.trim_start().strip_prefix(var))
        .is_some_and(|rest| rest.starts_with('='))
}

/// Locates the block as `(begin, end)` line indexes, both inclusive.
fn find_block(lines: &[&str]) -> Result<Option<(usize, usize)>, String> {
    let is = |line: &str, marker: &str| line.trim_end_matches(['\n', '\r']) == marker;
    let Some(begin) = lines.iter().position(|l| is(l, BEGIN)) else {
        return if lines.iter().any(|l| is(l, END)) {
            Err("~/.zshenv has a dev-cache end marker without a start marker".to_owned())
        } else {
            Ok(None)
        };
    };
    let end = lines
        .iter()
        .skip(begin + 1)
        .position(|l| is(l, END))
        .map(|offset| begin + 1 + offset)
        .ok_or("~/.zshenv has a dev-cache start marker without an end marker")?;
    if lines
        .iter()
        .skip(end + 1)
        .any(|l| is(l, BEGIN) || is(l, END))
    {
        return Err("~/.zshenv has more than one dev-cache block".to_owned());
    }
    Ok(Some((begin, end)))
}

/// The line the block holds for `var`, without its newline.
///
/// # Errors
/// When the block markers are broken.
pub fn block_line(text: &str, var: &str) -> Result<Option<String>, String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let Some((begin, end)) = find_block(&lines)? else {
        return Ok(None);
    };
    Ok(lines
        .get(begin + 1..end)
        .unwrap_or_default()
        .iter()
        .find(|l| sets_var(l, var))
        .map(|l| l.trim_end_matches(['\n', '\r']).to_owned()))
}

/// Lines outside the block that set `var` and come after it (so they win).
///
/// # Errors
/// When the block markers are broken.
pub fn overriding_lines(text: &str, var: &str) -> Result<Vec<String>, String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let after = find_block(&lines)?.map_or(0, |(_, end)| end + 1);
    Ok(lines
        .iter()
        .skip(after)
        .filter(|l| sets_var(l, var))
        .map(|l| l.trim_end_matches(['\n', '\r']).to_owned())
        .collect())
}

/// Puts `line` (setting `var`) into the block, creating the block if needed.
///
/// # Errors
/// When the block markers are broken.
pub fn set_var(text: &str, var: &str, line: &str) -> Result<String, String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let new_line = format!("{line}\n");
    let Some((begin, end)) = find_block(&lines)? else {
        let mut out = text.to_owned();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        let _ = write!(out, "{BEGIN}\n{new_line}{END}\n");
        return Ok(out);
    };
    let mut out: Vec<&str> = Vec::with_capacity(lines.len() + 1);
    let mut replaced = false;
    for (i, l) in lines.iter().enumerate() {
        if i > begin && i < end && sets_var(l, var) {
            if !replaced {
                out.push(&new_line);
                replaced = true;
            }
            continue;
        }
        if i == end && !replaced {
            out.push(&new_line);
        }
        out.push(l);
    }
    Ok(out.concat())
}

/// Removes `var` from the block; removes the block when it becomes empty.
///
/// # Errors
/// When the block markers are broken.
pub fn remove_var(text: &str, var: &str) -> Result<String, String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let Some((begin, end)) = find_block(&lines)? else {
        return Ok(text.to_owned());
    };
    let inner: Vec<&str> = lines
        .get(begin + 1..end)
        .unwrap_or_default()
        .iter()
        .copied()
        .filter(|l| !sets_var(l, var))
        .collect();
    let mut out: Vec<&str> = lines.get(..begin).unwrap_or_default().to_vec();
    if !inner.is_empty() {
        out.extend(lines.get(begin..=begin).unwrap_or_default());
        out.extend(inner);
        out.extend(lines.get(end..=end).unwrap_or_default());
    }
    out.extend(lines.get(end + 1..).unwrap_or_default());
    Ok(out.concat())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn quotes_values() {
        assert_eq!(export_line("A", "/x y"), "export A='/x y'");
        assert_eq!(export_line("A", "it's"), r"export A='it'\''s'");
    }

    #[test]
    fn quotes_a_word_only_where_the_shell_needs_it() {
        assert_eq!(word("/a/b-1.0_x+y/dev-cache"), "/a/b-1.0_x+y/dev-cache");
        assert_eq!(word("/a b/dev-cache"), "'/a b/dev-cache'");
        assert_eq!(word("/it's/dev-cache"), r"'/it'\''s/dev-cache'");
        assert_eq!(word("/$a/dev-cache"), "'/$a/dev-cache'");
    }

    #[test]
    fn adds_replaces_and_removes() {
        let original = "export PATH=/bin\n";
        let one = set_var(original, "TART_HOME", "export TART_HOME='/a'").unwrap();
        assert_eq!(
            one,
            format!("{original}{BEGIN}\nexport TART_HOME='/a'\n{END}\n")
        );
        let two = set_var(&one, "HF_HUB_CACHE", "export HF_HUB_CACHE='/b'").unwrap();
        let replaced = set_var(&two, "TART_HOME", "export TART_HOME='/c'").unwrap();
        assert_eq!(
            block_line(&replaced, "TART_HOME").unwrap().as_deref(),
            Some("export TART_HOME='/c'")
        );
        assert_eq!(
            block_line(&replaced, "HF_HUB_CACHE").unwrap().as_deref(),
            Some("export HF_HUB_CACHE='/b'")
        );
        assert_eq!(block_line(&replaced, "UV_CACHE_DIR").unwrap(), None);
        let less = remove_var(&replaced, "TART_HOME").unwrap();
        assert_eq!(block_line(&less, "TART_HOME").unwrap(), None);
        assert_eq!(remove_var(&less, "HF_HUB_CACHE").unwrap(), original);
        assert_eq!(remove_var(original, "HF_HUB_CACHE").unwrap(), original);
    }

    #[test]
    fn adds_a_newline_to_unterminated_files() {
        let out = set_var("x=1", "A", "export A='1'").unwrap();
        assert!(out.starts_with("x=1\n# >>>"));
        assert_eq!(remove_var(&out, "A").unwrap(), "x=1\n");
    }

    #[test]
    fn reports_overrides_after_the_block() {
        let text = format!("export A=0\n{BEGIN}\nexport A='1'\n{END}\nexport A=2\n");
        assert_eq!(
            overriding_lines(&text, "A").unwrap(),
            vec!["export A=2".to_owned()]
        );
        assert_eq!(
            overriding_lines("export A=3\n", "A").unwrap(),
            vec!["export A=3".to_owned()]
        );
        assert!(!sets_var("export AB=1", "A"));
        assert!(sets_var("  export   A=1", "A"));
    }

    #[test]
    fn refuses_broken_blocks() {
        for broken in [
            format!("{BEGIN}\n"),
            format!("{END}\n"),
            format!("{BEGIN}\n{END}\n{BEGIN}\n{END}\n"),
        ] {
            assert!(set_var(&broken, "A", "export A=1").is_err());
            assert!(remove_var(&broken, "A").is_err());
            assert!(block_line(&broken, "A").is_err());
            assert!(overriding_lines(&broken, "A").is_err());
        }
    }

    proptest! {
        #[test]
        fn add_then_remove_restores_the_file(
            body in prop::collection::vec("[ -~]{0,30}", 0..8),
            vars in prop::collection::vec(prop::sample::select(vec!["TART_HOME", "HF_HUB_CACHE", "UV_CACHE_DIR"]), 1..4),
            value in "[ -~]{0,20}",
        ) {
            let original: String = body.iter().fold(String::new(), |acc, l| acc + l + "\n");
            prop_assume!(!original.contains("dev-cache"));
            let mut text = original.clone();
            for var in &vars {
                text = set_var(&text, var, &export_line(var, &value)).unwrap();
                prop_assert_eq!(block_line(&text, var).unwrap(), Some(export_line(var, &value)));
            }
            for var in &vars {
                text = remove_var(&text, var).unwrap();
            }
            prop_assert_eq!(text, original);
        }
    }
}
