//! Turning what the user passes, pastes or drops into items the sender accepts.

use std::{env, fs};

/// An absolute path to an existing file or folder (symlinks resolved, `~/` expanded), or a
/// URL with a scheme. The sender applies the same rule; checking here reports it at once.
pub fn resolve(word: &str) -> Result<String, String> {
    let expanded = match word.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", env::var("HOME").unwrap_or_default()),
        None => word.to_owned(),
    };
    if let Ok(p) = fs::canonicalize(&expanded) {
        return Ok(p.display().to_string());
    }
    if is_url(word) {
        Ok(word.to_owned())
    } else {
        Err(format!("{word}: no such file"))
    }
}

pub fn is_url(word: &str) -> bool {
    word.split_once(':').is_some_and(|(scheme, rest)| {
        !rest.is_empty()
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    })
}

/// Splits shell-escaped text into words. Terminals paste dropped files this way
/// (`/a/My\ File.pdf /b.txt`, or quoted).
pub fn split_words(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some('"') if c == '\\' => cur.extend(chars.next()),
            Some(_) => cur.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                in_word = true;
            }
            None if c == '\\' => {
                cur.extend(chars.next());
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            None => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_dropped_paths() {
        assert_eq!(
            split_words("/a/My\\ File.pdf  /b.txt "),
            ["/a/My File.pdf", "/b.txt"]
        );
        assert_eq!(
            split_words("'/a/x y' \"/b/\\\"q\\\"\" c"),
            ["/a/x y", "/b/\"q\"", "c"]
        );
        assert_eq!(split_words("''"), [""]);
        assert!(split_words("   ").is_empty());
    }

    #[test]
    fn splits_malformed_input_without_panicking() {
        assert_eq!(split_words("a\\"), ["a"]);
        assert_eq!(split_words("'unterminated quote"), ["unterminated quote"]);
        assert_eq!(split_words("it's"), ["its"]);
    }

    #[test]
    fn resolves_files_to_canonical_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a b.txt");
        fs::write(&file, "x").unwrap();
        let canon = fs::canonicalize(&file).unwrap().display().to_string();
        assert_eq!(resolve(&file.display().to_string()).unwrap(), canon);
        let indirect = tmp.path().join(".").join("a b.txt");
        assert_eq!(resolve(&indirect.display().to_string()).unwrap(), canon);
    }

    #[test]
    fn expands_home() {
        let home = fs::canonicalize(env::var("HOME").unwrap()).unwrap();
        assert_eq!(resolve("~/").unwrap(), home.display().to_string());
    }

    #[test]
    fn accepts_urls_with_a_scheme() {
        for u in [
            "https://example.com",
            "mailto:a@b.c",
            "x-apple.systempreferences:x",
        ] {
            assert_eq!(resolve(u).unwrap(), u);
        }
    }

    #[test]
    fn rejects_everything_else() {
        // Nothing that is not an existing path or a URL reaches the backend, so no word can
        // be read as a command-line flag.
        for w in ["nope.txt", "1:2", ":x", "https:", "-rf", "--timeout"] {
            assert!(resolve(w).is_err(), "{w}");
        }
    }
}
