/// Whether `command` is nothing but plain calls to `program`: no redirection, substitution,
/// expansion or other programs.
pub fn runs_only(program: &str, command: &str) -> bool {
    split(command).is_some_and(|calls| {
        !calls.is_empty()
            && calls.iter().all(|call| call.split_whitespace().next() == Some(program))
    })
}

/// Splits at `;`, `&&`, `||` and newlines. `None` if anything else has a meaning to the shell.
fn split(command: &str) -> Option<Vec<&str>> {
    let mut calls = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut chars = command.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (Some('"'), '$' | '`') => return None,
            (Some('"'), '\\') => {
                chars.next()?;
            }
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, ';' | '\n' | '&' | '|') => {
                calls.push(&command[start..at]);
                start = at + 1;
                if matches!(c, '&' | '|') {
                    chars.next_if(|&(_, next)| next == c)?;
                    start += 1;
                }
            }
            (None, c) if c.is_alphanumeric() || " \t-_./,:=@%+".contains(c) => {}
            (None, _) => return None,
        }
    }
    calls.push(&command[start..]);
    calls.retain(|call| !call.trim().is_empty());
    quote.is_none().then_some(calls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_calls_are_recognized() {
        for command in [
            "agentboard read",
            "agentboard claims; agentboard agents && agentboard read --limit 5\n",
            "agentboard post api \"it's {qty, min}; see > store.py\" --kind decision",
            "agentboard post api 'costs $5 `now` \\ | &\nsecond line'",
            "agentboard post api \"b\\\"; rm x; \\\"\"",
            "agentboard claim --wait src/a.rs 'b c.rs' || agentboard claims",
        ] {
            assert!(runs_only("agentboard", command), "{command}");
        }
    }

    #[test]
    fn anything_else_is_not() {
        for command in [
            "",
            ";",
            "ls",
            "agentboardx read",
            "./agentboard read",
            "PATH=/tmp agentboard read",
            "agentboard read; rm -rf x",
            "agentboard read\nrm -rf x",
            "agentboard read && rm x",
            "agentboard read || rm x",
            "agentboard read | sh",
            "agentboard read & rm x",
            "agentboard read &",
            "agentboard read |& sh",
            "agentboard read > .bashrc",
            "agentboard post a $(rm x)",
            "agentboard post a \"$(rm x)\"",
            "agentboard post a \"`rm x`\"",
            "agentboard post a <(rm x)",
            "agentboard post a 'b'\\''; rm x; '",
            "agentboard post a \"unclosed",
            "agentboard post a \"b\\\\\"; rm x",
            "agentboard post a \"b\\\\$(rm x)\"",
            "agentboard post a $'b\\'; rm x'",
            "agentboard read\r\nrm x",
        ] {
            assert!(!runs_only("agentboard", command), "{command}");
        }
    }
}
