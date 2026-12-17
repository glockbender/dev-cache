//! Reading Go's env file (`go env GOENV`) without Go's help.
//!
//! `go env GOCACHE` prints the default path when `GOCACHE` is unset, so it
//! cannot tell "unset" from "set to the default". Rollback needs that
//! difference: an unset value is restored with `go env -u`, not `-w`.

/// The value of `key` in the text of Go's env file; `None` when unset.
///
/// Mirrors `cmd/go/internal/cfg`: one `KEY=VALUE` per line, lines that do not
/// start with an upper-case letter are ignored, the value is trimmed, and the
/// first match wins.
#[must_use]
pub fn env_file_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let line = line.trim_end_matches('\r');
        if !line.starts_with(|c: char| c.is_ascii_uppercase()) {
            return None;
        }
        let (k, v) = line.split_once('=')?;
        (k == key).then(|| v.trim().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn finds_set_values_and_reports_unset() {
        let text = "# comment\nGOPRIVATE=example.com\nGOCACHE= /x/y \r\nGOCACHE=/second\n";
        assert_eq!(env_file_value(text, "GOCACHE").as_deref(), Some("/x/y"));
        assert_eq!(
            env_file_value(text, "GOPRIVATE").as_deref(),
            Some("example.com")
        );
        assert_eq!(env_file_value(text, "GOMODCACHE"), None);
        assert_eq!(env_file_value("", "GOCACHE"), None);
        assert_eq!(env_file_value("gocache=/x\n", "GOCACHE"), None);
        assert_eq!(env_file_value("GOCACHE\n", "GOCACHE"), None);
        assert_eq!(env_file_value("GOCACHE=\n", "GOCACHE").as_deref(), Some(""));
    }

    proptest! {
        #[test]
        fn a_written_line_is_read_back(
            value in "[a-zA-Z0-9/._ -]{0,40}",
            other in "[A-Z]{1,8}",
        ) {
            prop_assume!(other != "GOCACHE");
            let text = format!("{other}=1\nGOCACHE={value}\n");
            prop_assert_eq!(env_file_value(&text, "GOCACHE"), Some(value.trim().to_owned()));
        }
    }
}
