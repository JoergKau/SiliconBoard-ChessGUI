//! What annotations mean: the glyphs behind `$1`, and the commands programs
//! write into comments, such as `[%eval 0.17]`.

use crate::engine::Score;

/// The marks for a move, as offered in the menu: glyph and NAG number.
pub const MOVE_MARKS: [(&str, u8); 6] = [
    ("!", 1),
    ("?", 2),
    ("!!", 3),
    ("??", 4),
    ("!?", 5),
    ("?!", 6),
];

/// The marks for a position: glyph, NAG number and meaning.
pub const POSITION_MARKS: [(&str, u8, &str); 8] = [
    ("=", 10, "Equal"),
    ("∞", 13, "Unclear"),
    ("+=", 14, "White is slightly better"),
    ("=+", 15, "Black is slightly better"),
    ("+/-", 16, "White is better"),
    ("-/+", 17, "Black is better"),
    ("+-", 18, "White is winning"),
    ("-+", 19, "Black is winning"),
];

/// How a NAG is shown. One without a glyph of its own is shown as PGN has it.
pub fn nag_text(nag: u8) -> String {
    let glyph = MOVE_MARKS
        .iter()
        .map(|(glyph, number)| (*glyph, *number))
        .chain(
            POSITION_MARKS
                .iter()
                .map(|(glyph, number, _)| (*glyph, *number)),
        )
        .find(|(_, number)| *number == nag)
        .map(|(glyph, _)| glyph);
    match (glyph, nag) {
        (Some(glyph), _) => glyph.to_string(),
        (None, 11 | 12) => "=".to_string(),
        (None, 146) => "N".to_string(),
        (None, nag) => format!("${nag}"),
    }
}

/// The NAG of the marks behind a move, as in `Nf3!?`.
pub fn nag_of_suffix(suffix: &str) -> Option<u8> {
    MOVE_MARKS
        .iter()
        .find(|(glyph, _)| *glyph == suffix)
        .map(|(_, number)| *number)
}

/// Marks of the same kind as `nag`, only one of which makes sense at a time.
pub fn excludes(nag: u8, other: u8) -> bool {
    let kind = |nag: u8| match nag {
        1..=6 => 1,
        10..=19 => 2,
        _ => 0,
    };
    kind(nag) != 0 && kind(nag) == kind(other)
}

/// Split a comment into its text and its commands (`[%clk 0:03:00]`).
pub fn split_commands(comment: &str) -> (String, Vec<&str>) {
    let mut text = String::new();
    let mut commands = Vec::new();
    let mut rest = comment;
    while let Some(at) = rest.find("[%") {
        let Some(length) = rest[at..].find(']') else {
            break;
        };
        text.push_str(&rest[..at]);
        commands.push(&rest[at..=at + length]);
        rest = &rest[at + length + 1..];
    }
    text.push_str(rest);
    (
        text.split_whitespace().collect::<Vec<_>>().join(" "),
        commands,
    )
}

/// The evaluation in the comments of a move, from White's point of view.
pub fn eval_of(comments: &[String]) -> Option<Score> {
    comments
        .iter()
        .flat_map(|comment| split_commands(comment).1)
        .find_map(|command| parse_eval(command.strip_prefix("[%eval")?.strip_suffix(']')?))
}

/// The value of an `%eval` command. Lichess writes pawns (`0.17`, `#-3`),
/// ChessBase centipawns and the depth (`17,24`).
fn parse_eval(value: &str) -> Option<Score> {
    let (value, depth) = match value.trim().split_once(',') {
        Some((value, depth)) => (value.trim(), Some(depth)),
        None => (value.trim(), None),
    };
    if let Some(mate) = value.strip_prefix('#') {
        return mate.parse().ok().map(Score::Mate);
    }
    if depth.is_some() && !value.contains('.') {
        return value.parse().ok().map(Score::Cp);
    }
    let pawns: f64 = value.parse().ok()?;
    pawns
        .is_finite()
        .then(|| Score::Cp((pawns * 100.0).round().clamp(-100_000.0, 100_000.0) as i32))
}

/// Set the evaluation in the comments of a move and leave the rest alone.
pub fn set_eval(comments: &mut Vec<String>, score: Score) {
    let command = match score {
        Score::Cp(cp) => format!("[%eval {:.2}]", f64::from(cp) / 100.0),
        Score::Mate(moves) => format!("[%eval #{moves}]"),
    };
    for comment in comments.iter_mut() {
        let old = split_commands(comment)
            .1
            .into_iter()
            .find(|old| old.starts_with("[%eval"))
            .map(str::to_string);
        if let Some(old) = old {
            *comment = comment.replacen(&old, &command, 1);
            return;
        }
    }
    match comments.first_mut() {
        Some(comment) => *comment = format!("{command} {comment}"),
        None => comments.push(command),
    }
}

/// The text of the comments of a move, for reading and editing.
pub fn text_of(comments: &[String]) -> String {
    let texts: Vec<String> = comments
        .iter()
        .map(|comment| split_commands(comment).0)
        .filter(|text| !text.is_empty())
        .collect();
    texts.join(" ")
}

/// Replace the text of the comments and keep their commands.
pub fn set_text(comments: &mut Vec<String>, text: &str) {
    let mut parts: Vec<String> = comments
        .iter()
        .flat_map(|comment| split_commands(comment).1)
        .map(str::to_string)
        .collect();
    parts.extend(text.split_whitespace().map(str::to_string));
    comments.clear();
    if !parts.is_empty() {
        comments.push(parts.join(" "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(comment: &str) -> Option<Score> {
        eval_of(&[comment.to_string()])
    }

    #[test]
    fn evaluations_of_other_programs_are_read() {
        assert_eq!(eval("[%eval 0.17] [%clk 0:01:00]"), Some(Score::Cp(17)));
        assert_eq!(eval("good [%eval -1.5]"), Some(Score::Cp(-150)));
        assert_eq!(eval("[%eval #-3]"), Some(Score::Mate(-3)));
        assert_eq!(eval("[%eval -34,15]"), Some(Score::Cp(-34)), "ChessBase");
        assert_eq!(eval("[%eval #5,37]"), Some(Score::Mate(5)));
        assert_eq!(eval("[%eval"), None);
        assert_eq!(eval("[%eval x] [%clk 1]"), None);
    }

    #[test]
    fn text_and_commands_can_be_changed_separately() {
        let mut comments = vec!["[%clk 0:01:00] a good move".to_string()];
        set_eval(&mut comments, Score::Cp(-8));
        set_eval(&mut comments, Score::Mate(4));
        assert_eq!(text_of(&comments), "a good move");
        assert_eq!(eval_of(&comments), Some(Score::Mate(4)));
        set_text(&mut comments, "a\nbad  move");
        assert_eq!(comments, ["[%eval #4] [%clk 0:01:00] a bad move"]);
        set_text(&mut comments, "");
        assert_eq!(comments, ["[%eval #4] [%clk 0:01:00]"]);
        let mut comments = vec!["plain".to_string()];
        set_text(&mut comments, " ");
        assert!(comments.is_empty());
    }

    #[test]
    fn a_mark_replaces_one_of_its_kind() {
        assert!(excludes(1, 4));
        assert!(excludes(10, 18));
        assert!(!excludes(1, 18));
        assert!(!excludes(146, 146));
        assert_eq!(nag_of_suffix("!?"), Some(5));
        assert_eq!(nag_of_suffix("!!!"), None);
        assert_eq!(nag_text(3), "!!");
        assert_eq!(nag_text(40), "$40");
    }
}
