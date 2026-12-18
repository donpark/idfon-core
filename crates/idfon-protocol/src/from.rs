//! `IDFON-FROM/1`: the sender's name after the text of a 1:1 message, for a
//! first contact who doesn't have you yet (docs/chat-envelopes.md). The
//! apps write it with IdfonShared's `FromEnvelope`; the CLI with this.

use base64::Engine as _;

/// The longest name the envelope carries, in characters.
pub const MAX_NAME_CHARS: usize = 60;

/// `text` with `name` after it as `IDFON-FROM/1`, or just `text` when the
/// name is empty once folded to one line. Longer names are cut to
/// [`MAX_NAME_CHARS`].
pub fn attach(name: &str, text: &str) -> String {
    let line: String = name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_NAME_CHARS)
        .collect();
    if line.is_empty() {
        return text.to_owned();
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(line.as_bytes());
    format!("{text}\nIDFON-FROM/1\nname={encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_goes_after_the_text_on_one_line() {
        assert_eq!(
            attach("Maya", "hi, it's Maya"),
            "hi, it's Maya\nIDFON-FROM/1\nname=TWF5YQ=="
        );
        assert_eq!(attach("  Ma\nya  ", "hi"), attach("Ma ya", "hi"));
        assert_eq!(attach(" \n ", "hi"), "hi", "no name, no envelope");
        let long = "x".repeat(MAX_NAME_CHARS + 5);
        assert_eq!(attach(&long, "hi"), attach(&"x".repeat(MAX_NAME_CHARS), "hi"));
    }
}
