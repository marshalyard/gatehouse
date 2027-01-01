//! `pattern` of JSON Schema, which means JavaScript's patterns, on the regex crate.

use regex::{Regex, RegexBuilder};

/// Translates what the two write differently, and refuses what only one of them has: look-around and
/// backreferences, which regex lacks so that no pattern can take long, and flags.
pub fn compile(pattern: &str) -> Result<Regex, String> {
    let refused = |what: &str| Err(format!("this pattern cannot be checked: {what}"));
    let mut out = String::new();
    let mut in_class = false;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let Some(next) = chars.next() else {
                    return refused("it ends in `\\`");
                };
                match next {
                    // In JavaScript these are ASCII, in regex any script's.
                    'd' => out.push_str("[0-9]"),
                    'D' => out.push_str("[^0-9]"),
                    'w' => out.push_str("[A-Za-z0-9_]"),
                    'W' => out.push_str("[^A-Za-z0-9_]"),
                    'b' if !in_class => out.push_str(r"(?-u:\b)"),
                    's' | 'S' | 'n' | 'r' | 't' | 'f' | 'v' | 'x' => {
                        out.push('\\');
                        out.push(next);
                    }
                    'u' => {
                        out.push_str(r"\x");
                        if chars.peek() != Some(&'{') {
                            let digits: String = chars.by_ref().take(4).collect();
                            out.push_str(&format!("{{{digits}}}"));
                        }
                    }
                    other if other.is_ascii_punctuation() => {
                        out.push('\\');
                        out.push(other);
                    }
                    other => return refused(&format!("`\\{other}`")),
                }
            }
            // In JavaScript these are themselves inside a class; regex has operations with them.
            '[' | '&' | '~' if in_class => {
                out.push('\\');
                out.push(c);
            }
            '-' if in_class && chars.peek() == Some(&'-') => out.push_str(r"\-"),
            '[' => {
                in_class = true;
                out.push('[');
                if chars.peek() == Some(&'^') {
                    chars.next();
                    out.push('^');
                }
            }
            ']' if in_class => {
                in_class = false;
                out.push(']');
            }
            '.' if !in_class => out.push_str(r"[^\n\r\x{2028}\x{2029}]"),
            '(' if !in_class && chars.peek() == Some(&'?') => {
                chars.next();
                match chars.next() {
                    Some(':') => out.push_str("(?:"),
                    Some('<') if !matches!(chars.peek(), Some('=' | '!')) => out.push_str("(?<"),
                    _ => return refused("look-around and flags"),
                }
            }
            other => out.push(other),
        }
    }
    RegexBuilder::new(&out)
        .size_limit(1 << 20)
        .build()
        .or_else(|_| refused("it is not a pattern that is understood, or too large"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fits(pattern: &str, text: &str) -> bool {
        compile(pattern).unwrap().is_match(text)
    }

    #[test]
    fn as_javascript_reads_them() {
        assert!(fits(r"^\d\w$", "1a"));
        assert!(!fits(r"^\d$", "\u{661}"));
        assert!(!fits(r"^\w$", "ä"));
        assert!(!fits(r"^.$", "\r"));
        assert!(fits(r"^[\d.]+$", "1.2"));
        assert!(fits(r"^[[&&~-]+$", "[&~-"));
        assert!(fits(r"^\u0041\/$", "A/"));
        assert!(fits("b", "abc"), "a pattern need not fit all of it");
    }

    #[test]
    fn what_cannot_be_checked() {
        for pattern in [
            r"(?=a)",
            r"(?<!a)b",
            r"(a)\1",
            r"(?i)a",
            r"\A",
            r"a{9999}{9999}",
        ] {
            assert!(compile(pattern).is_err(), "{pattern}");
        }
    }
}
