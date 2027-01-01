//! The command line that continues a session (PLAN §4.6): what a provider says to run
//! ([`crate::provider::Provider::resume`]), written for the shell the owner pastes it into, in
//! the folder the session worked in. The folder comes from a transcript, which is untrusted
//! text about to be pasted into a shell: it is quoted whole, and left out when it holds
//! anything that can't be seen.

use crate::location::visible;
use crate::transport::quoted;

/**
 * `words` as a command line that runs in `folder`, when the session recorded one. A Windows
 * path anywhere in it makes it PowerShell's, whose lines a POSIX shell on Windows reads the
 * same but for a folder with a pattern's characters in its name; otherwise it is a POSIX
 * shell's. `None` when a word can't be pasted as it is.
 */
pub fn line(folder: Option<&str>, words: &[String]) -> Option<String> {
    let plain = |text: &str| visible(text) == text;
    if words.is_empty() || !words.iter().all(|word| plain(word)) {
        return None;
    }
    let folder = folder.filter(|folder| !folder.is_empty() && plain(folder));
    let windows = (folder.into_iter())
        .chain(words.iter().map(String::as_str))
        .any(is_windows);
    let quote = if windows { powershell_quoted } else { quoted };
    let command = (words.iter().map(|word| quote(word)))
        .collect::<Vec<_>>()
        .join(" ");
    Some(match folder {
        None => command,
        Some(folder) if windows => {
            /* `cd` takes a path for a pattern unless it is told not to. */
            let literal = if folder.contains(['[', ']', '*', '?', '`']) {
                "-LiteralPath "
            } else {
                ""
            };
            format!("cd {literal}{}; {command}", quote(folder))
        }
        /* A folder that starts with a dash is not an option of `cd`'s. */
        Some(folder) if folder.starts_with('-') => format!("cd -- {} && {command}", quote(folder)),
        Some(folder) => format!("cd {} && {command}", quote(folder)),
    })
}

/// Whether `path` is one on a Windows drive or share.
fn is_windows(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with(r"\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'))
}

/// `word` as PowerShell takes it whole: as it is when it holds nothing PowerShell would take
/// apart, and in single quotes otherwise, in which only a quote is doubled. PowerShell takes
/// the typographic ones for quotes too.
fn powershell_quoted(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|letter| letter.is_ascii_alphanumeric() || "-_.:/\\".contains(letter));
    if plain {
        return word.to_string();
    }
    let mut quoted = String::from("'");
    for letter in word.chars() {
        if matches!(letter, '\'' | '\u{2018}'..='\u{201B}') {
            quoted.push(letter);
        }
        quoted.push(letter);
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn said(folder: Option<&str>, file: &str) -> Option<String> {
        line(folder, &["agent", "--resume", file].map(str::to_string))
    }

    #[test]
    fn a_posix_path_makes_a_posix_line() {
        assert_eq!(
            said(Some("/home/user/code/app"), "id-1").as_deref(),
            Some("cd /home/user/code/app && agent --resume id-1")
        );
        assert_eq!(
            said(Some("/home/user/it's $(mine)"), "/mnt/e/My exports/1.jsonl").as_deref(),
            Some(r"cd '/home/user/it'\''s $(mine)' && agent --resume '/mnt/e/My exports/1.jsonl'")
        );
        assert_eq!(said(None, "id-1").as_deref(), Some("agent --resume id-1"));
        assert_eq!(
            said(Some("-app"), "id-1").as_deref(),
            Some("cd -- -app && agent --resume id-1")
        );
    }

    #[test]
    fn a_windows_path_makes_a_powershell_line() {
        assert_eq!(
            said(Some(r"D:\Projects\app"), "id-1").as_deref(),
            Some(r"cd D:\Projects\app; agent --resume id-1")
        );
        assert_eq!(
            said(Some(r"D:\It’s; $(mine) [1]"), r"E:\My exports\1.jsonl").as_deref(),
            Some(
                r"cd -LiteralPath 'D:\It’’s; $(mine) [1]'; agent --resume 'E:\My exports\1.jsonl'"
            )
        );
        assert_eq!(
            said(None, r"\\server\share\1.jsonl").as_deref(),
            Some(r"agent --resume \\server\share\1.jsonl")
        );
    }

    #[test]
    fn what_cant_be_seen_is_never_pasted() {
        /* The folder is left out; a word that can't be shown leaves no command. */
        assert_eq!(
            said(Some("/home/user\nrm -r ."), "id-1").as_deref(),
            Some("agent --resume id-1")
        );
        assert_eq!(said(Some("/home/user"), "id\u{202e}1"), None);
        assert_eq!(line(None, &[]), None);
    }
}
