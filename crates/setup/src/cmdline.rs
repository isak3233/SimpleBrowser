//! Quoting for command lines stored in the registry and in shortcuts.

use std::path::Path;

/// Quotes one argument so that `CommandLineToArgvW` gives it back unchanged.
pub fn quote(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote must be doubled, and the quote escaped.
                out.extend(std::iter::repeat_n('\\', backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        out.push(c);
    }
    out.extend(std::iter::repeat_n('\\', backslashes));
    out.push('"');
    out
}

/// `"<program>"` followed by the given text (already quoted where needed).
pub fn command(program: &Path, tail: &str) -> String {
    let mut out = quote(&program.to_string_lossy());
    if !tail.is_empty() {
        out.push(' ');
        out.push_str(tail);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::UI::Shell::CommandLineToArgvW;
    use windows_core::HSTRING;

    fn split(line: &str) -> Vec<String> {
        let mut n = 0;
        // SAFETY: the returned array holds `n` strings and is freed below.
        unsafe {
            let argv = CommandLineToArgvW(&HSTRING::from(line), &mut n);
            let out = (0..n)
                .map(|i| (*argv.add(i as usize)).to_string().unwrap())
                .collect();
            LocalFree(Some(HLOCAL(argv.cast())));
            out
        }
    }

    #[test]
    fn windows_reads_back_what_was_quoted() {
        for arg in [
            "a b",
            "C:\\x y\\",
            "a\"b",
            "a\\\\\"b",
            "å & %PATH% ^ ! (1)",
            "",
        ] {
            let line = format!("p.exe {}", quote(arg));
            assert_eq!(split(&line), ["p.exe", arg], "{line}");
        }
    }

    #[test]
    fn builds_open_commands() {
        let c = command(Path::new("C:\\a b\\simplebrowser.exe"), "\"%1\"");
        assert_eq!(c, "\"C:\\a b\\simplebrowser.exe\" \"%1\"");
    }
}
