//! POSIX-style command-line quoting for commands typed into a shell.

pub fn shell_split(input: &str) -> Option<Vec<String>> {
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut bare = true;
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    push_word(&mut words, &mut word, bare)?;
                    in_word = false;
                    bare = true;
                }
            }
            '\'' => {
                in_word = true;
                bare = false;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => word.push(c),
                    }
                }
            }
            '"' => {
                in_word = true;
                bare = false;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            c @ ('"' | '\\' | '$' | '`') => word.push(c),
                            c => {
                                word.push('\\');
                                word.push(c);
                            }
                        },
                        '$' | '`' => return None,
                        c => word.push(c),
                    }
                }
            }
            '\\' => {
                in_word = true;
                bare = false;
                word.push(chars.next()?);
            }
            ';' | '&' | '|' | '<' | '>' | '$' | '`' | '~' | '*' | '?' | '(' | ')' => return None,
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        push_word(&mut words, &mut word, bare)?;
    }
    Some(words)
}

fn push_word(words: &mut Vec<String>, word: &mut String, bare: bool) -> Option<()> {
    if words.is_empty() && bare && is_env_assignment(word) {
        return None;
    }
    words.push(std::mem::take(word));
    Some(())
}

fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn shell_join(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn shell_quote(arg: &str) -> String {
    let is_safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !arg.is_empty() && arg.chars().all(is_safe) {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_join_round_trips_through_shell_split() {
        let argv: Vec<String> = [
            "agy",
            "--settings",
            r#"{"a": "it's"}"#,
            "",
            "$HOME/x y",
            "back\\slash",
        ]
        .map(str::to_owned)
        .into();

        assert_eq!(shell_split(&shell_join(&argv)), Some(argv));
        assert_eq!(
            shell_split(r#"a "b \" c" d\ e"#).unwrap(),
            ["a", "b \" c", "d e"]
        );
        assert_eq!(shell_split("'unterminated"), None);
    }

    #[test]
    fn shell_split_rejects_unquoted_operators_and_expansions() {
        for input in [
            "a && b",
            "a; b",
            "a | b",
            "a > f",
            "a $HOME",
            "a `x`",
            "a ~/x",
            "a *.rs",
            "a (b)",
            "a \"$HOME\"",
            "FOO=1 a",
        ] {
            assert_eq!(shell_split(input), None, "{input}");
        }
        assert_eq!(
            shell_split(r#"a '$HOME;&|*' "x;y" \$z --k=v"#).unwrap(),
            ["a", "$HOME;&|*", "x;y", "$z", "--k=v"]
        );
    }
}
