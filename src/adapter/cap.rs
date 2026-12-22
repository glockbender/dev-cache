//! The contract's size caps: a line of output is at most 64 KB, its newline
//! included, and Agent Watch reads a state file of at most 64 KB.
//!
//! What can grow is bounded where it is made (a list of holders, a
//! result's text). This is the last check, for what slips past that: a
//! text JSON escapes to six bytes a character, a long `doctor` finding,
//! the state file of an older dev-cache that `status` prints.

use super::End;
use crate::json::Json;

/// The most bytes of a line with its newline, and of the state file.
pub(super) const MAX_BYTES: usize = 64 * 1024;

/// A text is cut no shorter than this, in bytes.
const SHORTEST: usize = 16;

/// The fields of a line that are never cut: what Agent Watch decides by.
const KEPT: [&str; 5] = ["type", "outcome", "code", "token", "level"];

/// `line`, cut until it fits in a line: its longest texts first, halved
/// again and again, then its longest lists, from their end. The holders
/// of a `needs_confirmation` result are never cut, being the ones its
/// token stores: such a result that cannot fit becomes `failed`, and any
/// other line a warning that it was left out.
pub(super) fn line(line: Json) -> Json {
    let size = |j: &Json| j.to_line().len() + 1;
    if size(&line) <= MAX_BYTES {
        return line;
    }
    let field = |key: &str| line.get(key).and_then(Json::as_str).map(str::to_owned);
    let result = field("type").as_deref() == Some("result");
    let mut kept = KEPT.to_vec();
    if field("outcome").as_deref() == Some("needs_confirmation") {
        kept.push("holders");
    }
    match fit(line, &size, &kept) {
        Ok(line) => line,
        Err(_) if result => End::Failed.result("the reply does not fit in a line of 64 KB"),
        Err(_) => Json::obj([
            ("type", Json::str("log")),
            ("text", Json::str("a line longer than 64 KB was left out")),
            ("level", Json::str("warning")),
        ]),
    }
}

/// The state file's document, cut until it fits in 64 KB as it is
/// written: `held_by`'s list loses holders from its end first, then as
/// [`line()`] cuts, on the best it can do.
pub(super) fn state_file(mut doc: Json) -> Json {
    let size = |j: &Json| j.to_pretty().len();
    while size(&doc) > MAX_BYTES && pop_held(&mut doc) {}
    fit(doc, &size, &[]).unwrap_or_else(|doc| doc)
}

/// Removes the last holder of `held_by`'s list; false when there is none.
fn pop_held(doc: &mut Json) -> bool {
    let Json::Obj(pairs) = doc else {
        return false;
    };
    let list = pairs
        .iter_mut()
        .find(|(k, _)| k == "held_by")
        .and_then(|(_, held)| match held {
            Json::Obj(pairs) => pairs.iter_mut().find(|(k, _)| k == "list"),
            _ => None,
        });
    match list {
        Some((_, Json::Arr(items))) => items.pop().is_some(),
        _ => false,
    }
}

/// `doc`, cut until `size` finds it within [`MAX_BYTES`], leaving the
/// top-level fields `kept` alone; the best it could do when it cannot.
fn fit(mut doc: Json, size: &dyn Fn(&Json) -> usize, kept: &[&str]) -> Result<Json, Json> {
    let text = |j: &Json| match j {
        Json::Str(s) if s.len() > SHORTEST => Some(s.len()),
        _ => None,
    };
    while size(&doc) > MAX_BYTES {
        let Some(path) = heaviest(&doc, kept, &text) else {
            break;
        };
        if let Some(Json::Str(s)) = at_mut(&mut doc, &path) {
            halve(s);
        }
    }
    let list = |j: &Json| match j {
        Json::Arr(items) if !items.is_empty() => Some(j.to_line().len()),
        _ => None,
    };
    loop {
        let over = size(&doc).saturating_sub(MAX_BYTES);
        if over == 0 {
            return Ok(doc);
        }
        let Some(path) = heaviest(&doc, kept, &list) else {
            return Err(doc);
        };
        // As many as free `over` bytes on a line, in one go: a pretty
        // form frees more for each.
        if let Some(Json::Arr(items)) = at_mut(&mut doc, &path) {
            let mut freed = 0;
            while freed < over
                && let Some(item) = items.pop()
            {
                freed += item.to_line().len() + 1;
            }
        }
    }
}

/// The path, by child positions, of the value `weight` finds heaviest,
/// outside the top-level fields `kept`.
fn heaviest(
    doc: &Json,
    kept: &[&str],
    weight: &dyn Fn(&Json) -> Option<usize>,
) -> Option<Vec<usize>> {
    fn walk(
        node: &Json,
        kept: &[&str],
        path: &mut Vec<usize>,
        weight: &dyn Fn(&Json) -> Option<usize>,
        best: &mut Option<(usize, Vec<usize>)>,
    ) {
        if let Some(w) = weight(node)
            && best.as_ref().is_none_or(|(b, _)| w > *b)
        {
            *best = Some((w, path.clone()));
        }
        let top = path.is_empty();
        let children: Vec<(usize, &Json)> = match node {
            Json::Obj(pairs) => pairs
                .iter()
                .enumerate()
                .filter(|(_, (k, _))| !(top && kept.contains(&k.as_str())))
                .map(|(i, (_, v))| (i, v))
                .collect(),
            Json::Arr(items) => items.iter().enumerate().collect(),
            _ => Vec::new(),
        };
        for (i, child) in children {
            path.push(i);
            walk(child, kept, path, weight, best);
            path.pop();
        }
    }
    let mut best = None;
    walk(doc, kept, &mut Vec::new(), weight, &mut best);
    best.map(|(_, path)| path)
}

fn at_mut<'a>(doc: &'a mut Json, path: &[usize]) -> Option<&'a mut Json> {
    path.iter().try_fold(doc, |node, &i| match node {
        Json::Obj(pairs) => pairs.get_mut(i).map(|(_, v)| v),
        Json::Arr(items) => items.get_mut(i),
        _ => None,
    })
}

/// Cuts `s` to its first half, at a character, with `…`.
fn halve(s: &mut String) {
    let end = (0..=s.len() / 2)
        .rev()
        .find(|&at| s.is_char_boundary(at))
        .unwrap_or(0);
    s.truncate(end);
    s.push('…');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fits(line: &Json) -> bool {
        line.to_line().len() < MAX_BYTES
    }

    #[test]
    fn a_line_that_fits_is_left_as_it_is() {
        let small = Json::obj([
            ("type", Json::str("log")),
            ("text", Json::str("x".repeat(100))),
        ]);
        assert_eq!(line(small.clone()), small);
        // Exactly 64 KB with its newline fits; a byte more does not.
        let pad = |n: usize| {
            Json::obj([
                ("type", Json::str("log")),
                ("text", Json::str("y".repeat(n))),
            ])
        };
        let overhead = pad(0).to_line().len() + 1;
        let edge = pad(MAX_BYTES - overhead);
        assert_eq!(line(edge.clone()), edge);
        assert_ne!(
            line(pad(MAX_BYTES - overhead + 1)),
            pad(MAX_BYTES - overhead + 1)
        );
    }

    #[test]
    fn the_longest_text_is_cut_first_and_kept_fields_never() {
        // Each control character escapes to six bytes: 20,000 of them are
        // 120,000 bytes on the line.
        let long = Json::obj([
            ("type", Json::str("result")),
            ("outcome", Json::str("refused")),
            ("text", Json::str("\u{1}".repeat(20_000))),
            ("code", Json::str("a_code_longer_than_sixteen")),
            ("holders", Json::Arr(vec![Json::str("h"); 3])),
        ]);
        let cut = line(long);
        assert!(fits(&cut), "{}", cut.to_line().len());
        assert_eq!(
            cut.get("code").and_then(Json::as_str),
            Some("a_code_longer_than_sixteen")
        );
        assert_eq!(
            cut.get("holders")
                .and_then(Json::as_array)
                .map(<[Json]>::len),
            Some(3)
        );
        let text = cut.get("text").and_then(Json::as_str).unwrap();
        assert!(text.ends_with('…') && text.len() < 20_000, "{}", text.len());
    }

    #[test]
    fn lists_lose_elements_from_their_end_only_once_texts_are_short() {
        let item = |i: usize| {
            Json::obj([
                ("n", Json::Int(i64::try_from(i).unwrap())),
                ("p", Json::str("é".repeat(8))),
            ])
        };
        let doc = Json::obj([
            ("type", Json::str("holders")),
            ("holders", Json::Arr((0..10_000).map(item).collect())),
        ]);
        let cut = line(doc);
        assert!(fits(&cut));
        let holders = cut.get("holders").and_then(Json::as_array).unwrap();
        assert!(holders.len() < 10_000 && !holders.is_empty());
        // The first ones stay, whole: a 16-byte text is not cut.
        assert_eq!(holders.first(), Some(&item(0)));
        assert_eq!(holders.last(), Some(&item(holders.len() - 1)));
    }

    #[test]
    fn a_question_keeps_its_holders_or_fails() {
        let holders = |n: usize| Json::Arr(vec![Json::str("é".repeat(8)); n]);
        let ask = |n: usize, text: &str| {
            Json::obj([
                ("type", Json::str("result")),
                ("outcome", Json::str("needs_confirmation")),
                ("text", Json::str(text)),
                ("token", Json::str("0123456789abcdef0123456789abcdef")),
                ("holders", holders(n)),
            ])
        };
        // A long text is cut; the holders and the token stay.
        let cut = line(ask(2_000, &"\"".repeat(40_000)));
        assert!(fits(&cut));
        assert_eq!(cut.get("holders"), Some(&holders(2_000)));
        assert_eq!(
            cut.get("token").and_then(Json::as_str),
            Some("0123456789abcdef0123456789abcdef")
        );
        // Holders alone over the cap: no question it could not keep.
        let failed = line(ask(10_000, "Eject?"));
        assert_eq!(failed.get("outcome").and_then(Json::as_str), Some("failed"));
        assert!(failed.get("token").is_none() && failed.get("holders").is_none());
        // Any other line that cannot fit says it was left out.
        let kept = Json::obj([("type", Json::str("x".repeat(MAX_BYTES)))]);
        assert_eq!(
            line(kept).get("level").and_then(Json::as_str),
            Some("warning")
        );
    }

    #[test]
    fn the_state_file_drops_holders_before_it_cuts_a_text() {
        let holder = |i: i64| {
            Json::obj([
                ("pid", Json::Int(i)),
                ("path", Json::str("/p/".repeat(600))),
            ])
        };
        let doc = |n: i64, text: &str| {
            Json::obj([
                ("contract", Json::Int(1)),
                ("last_action", Json::obj([("text", Json::str(text))])),
                (
                    "held_by",
                    Json::obj([
                        ("reason", Json::str("in_use")),
                        ("list", Json::Arr((0..n).map(holder).collect())),
                    ]),
                ),
            ])
        };
        let small = doc(3, "done");
        assert_eq!(state_file(small.clone()), small);
        let cut = state_file(doc(50, "done"));
        assert!(
            cut.to_pretty().len() <= MAX_BYTES,
            "{}",
            cut.to_pretty().len()
        );
        let list = cut
            .get("held_by")
            .and_then(|h| h.get("list"))
            .and_then(Json::as_array)
            .unwrap();
        assert!(list.len() < 50 && list.len() > 10, "{}", list.len());
        assert_eq!(list.first(), Some(&holder(0)));
        // The holders' paths are whole: only whole holders went.
        assert_eq!(
            list.last(),
            Some(&holder(i64::try_from(list.len()).unwrap() - 1))
        );
        // With no holder left to drop, the longest text is cut.
        let cut = state_file(doc(0, &"t".repeat(100_000)));
        assert!(cut.to_pretty().len() <= MAX_BYTES);
        let text = cut
            .get("last_action")
            .and_then(|a| a.get("text"))
            .and_then(Json::as_str)
            .unwrap();
        assert!(text.ends_with('…'));
    }

    #[test]
    fn halving_cuts_at_a_character() {
        let mut s = "ééé".to_owned();
        halve(&mut s);
        assert_eq!(s, "é…");
        let mut s = String::new();
        halve(&mut s);
        assert_eq!(s, "…");
    }
}
