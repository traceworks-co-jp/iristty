//! Community input safety heuristics, not a shell parser or execution sandbox.
//! Root-tree deletion and disk formatting are blocked; destructive operations
//! require a destination check. Production promotes every warning to that check.
//! Only findings may be logged: input and sanitized text can contain credentials.

use serde::Serialize;
use vte::Perform;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Severity {
    Warn,
    ConfirmHost,
    Block,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Finding {
    DestructiveCommand,
    RootDeletion,
    DiskOverwrite,
    SystemShutdown,
    PermissionChange,
    InvisibleCharacters,
    ControlCharacters,
    AnsiEscape,
    MultilinePaste,
    UntrackedInput,
    ExtensionPolicy,
}

#[derive(Clone, Serialize, Zeroize, ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
pub struct Assessment {
    pub sanitized: String,
    #[zeroize(skip)]
    pub findings: Vec<Finding>,
    #[zeroize(skip)]
    pub severity: Option<Severity>,
}

impl Assessment {
    pub fn add(&mut self, finding: Finding, severity: Severity) {
        if !self.findings.contains(&finding) {
            self.findings.push(finding);
        }
        self.severity = Some(self.severity.map_or(severity, |old| old.max(severity)));
    }

    pub fn production(&mut self, production: bool) {
        if production && self.severity == Some(Severity::Warn) {
            self.severity = Some(Severity::ConfirmHost);
        }
    }

    pub fn needs_sanitization(&self) -> bool {
        self.findings.iter().any(|finding| {
            matches!(
                finding,
                Finding::InvisibleCharacters | Finding::ControlCharacters | Finding::AnsiEscape
            )
        })
    }
}

pub fn invisible(c: char) -> bool {
    matches!(c,
        '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}'..='\u{1160}' |
        '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}' |
        '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' |
        '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' |
        '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fff8}' |
        '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' |
        '\u{e0000}'..='\u{e0fff}'
    )
}

struct Sanitizer {
    result: Assessment,
}

impl Perform for Sanitizer {
    fn print(&mut self, c: char) {
        if invisible(c) {
            self.result
                .add(Finding::InvisibleCharacters, Severity::Warn);
        } else if c.is_control() {
            self.result.add(Finding::ControlCharacters, Severity::Warn);
        } else {
            self.result.sanitized.push(c);
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\r' | b'\n' => self.result.sanitized.push(char::from(byte)),
            b'\t' => {
                self.result.sanitized.push(' ');
                self.result.add(Finding::ControlCharacters, Severity::Warn);
            }
            _ => self.result.add(Finding::ControlCharacters, Severity::Warn),
        }
    }
}

pub fn sanitize(input: &str) -> Assessment {
    let mut sanitizer = Sanitizer {
        result: Assessment {
            sanitized: String::new(),
            findings: Vec::new(),
            severity: None,
        },
    };
    let mut normalized = Zeroizing::new(String::new());
    for c in input.chars() {
        if invisible(c) {
            sanitizer
                .result
                .add(Finding::InvisibleCharacters, Severity::Warn);
        }
        if c.is_control() && !matches!(c, '\r' | '\n' | '\u{001b}') {
            sanitizer
                .result
                .add(Finding::ControlCharacters, Severity::Warn);
        }
        match c {
            '\u{0090}' => normalized.push_str("\u{001b}P"),
            '\u{009b}' => normalized.push_str("\u{001b}["),
            '\u{009c}' => normalized.push_str("\u{001b}\\"),
            '\u{009d}' => normalized.push_str("\u{001b}]"),
            '\u{009e}' => normalized.push_str("\u{001b}^"),
            '\u{009f}' => normalized.push_str("\u{001b}_"),
            _ => normalized.push(c),
        }
        if c == '\u{001b}' || matches!(c, '\u{0090}' | '\u{009b}'..='\u{009f}') {
            sanitizer.result.add(Finding::AnsiEscape, Severity::Warn);
        }
    }
    let mut parser = vte::Parser::new();
    for byte in normalized.bytes() {
        parser.advance(&mut sanitizer, byte);
    }
    sanitizer.result.sanitized = sanitizer
        .result
        .sanitized
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    sanitizer.result
}

/// Escape controls and formatting characters even in the original UI preview.
pub fn visible_preview(text: &str) -> String {
    let mut result = String::new();
    for c in text.chars() {
        if (c.is_control() && c != '\n') || invisible(c) {
            result.extend(c.escape_unicode());
        } else {
            result.push(c);
        }
    }
    result
}

pub fn assess(input: &str, production: bool) -> Assessment {
    let mut result = sanitize(input);
    let commands = commands(&result.sanitized);
    for command in commands.iter() {
        detect(command, &mut result);
    }
    let compact = Zeroizing::new(
        result
            .sanitized
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>(),
    );
    if compact.contains(":(){:|:&};:") {
        result.add(Finding::DestructiveCommand, Severity::Block);
    }
    result.production(production);
    result
}

// Keep quoted arguments together, but inspect executable substitutions separately.
// This deliberately does not attempt variable expansion, aliases, or remote history.
fn commands(input: &str) -> Vec<Vec<Zeroizing<String>>> {
    let mut result = Vec::new();
    let mut pending = vec![Zeroizing::new(input.to_string())];
    while let Some(script) = pending.pop() {
        let (mut parsed, substitutions) = lex_commands(&script);
        pending.extend(substitutions);
        for command in &parsed {
            let Some(index) = executable_index(command) else {
                continue;
            };
            let executable = command[index]
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&command[index])
                .to_ascii_lowercase();
            if matches!(
                executable.trim_end_matches(".exe"),
                "sh" | "bash" | "dash" | "zsh" | "pwsh" | "powershell" | "cmd"
            ) {
                if let Some(flag) =
                    command
                        .iter()
                        .enumerate()
                        .skip(index + 1)
                        .find_map(|(i, arg)| {
                            let arg = arg.to_ascii_lowercase();
                            (matches!(arg.as_str(), "-c" | "-lc" | "-command" | "/c")).then_some(i)
                        })
                {
                    if let Some(script) = command.get(flag + 1) {
                        if matches!(
                            executable.trim_end_matches(".exe"),
                            "pwsh" | "powershell" | "cmd"
                        ) {
                            let mut script = Zeroizing::new(String::new());
                            for arg in &command[flag + 1..] {
                                if !script.is_empty() {
                                    script.push(' ');
                                }
                                script.push_str(arg);
                            }
                            pending.push(script);
                        } else {
                            pending.push(Zeroizing::new(script.to_string()));
                        }
                    }
                }
            }
        }
        result.append(&mut parsed);
    }
    result
}

fn lex_commands(input: &str) -> (Vec<Vec<Zeroizing<String>>>, Vec<Zeroizing<String>>) {
    let mut commands = Vec::new();
    let mut substitutions = Vec::new();
    let mut command = Vec::new();
    let mut word = Zeroizing::new(String::new());
    let mut quote = None;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && quote != Some('\'') {
            if word.as_bytes().get(1) == Some(&b':')
                || word.starts_with('\\')
                || word.contains('.')
                || (word.is_empty() && chars.peek() == Some(&'\\'))
            {
                word.push(c);
                continue;
            }
            if let Some(next) = chars.next() {
                if next != '\n' {
                    word.push(next);
                }
            }
            continue;
        }
        if c == '`' && quote != Some('\'') {
            if (word.is_empty() || word.ends_with('=')) && chars.clone().any(|next| next == '`') {
                let mut script = Zeroizing::new(String::new());
                for next in chars.by_ref() {
                    if next == '`' {
                        break;
                    }
                    script.push(next);
                }
                substitutions.push(script);
                continue;
            }
            if let Some(next) = chars.next() {
                if next != '\n' {
                    word.push(next);
                }
            }
            continue;
        }
        if c == '$' && quote != Some('\'') && chars.peek() == Some(&'(') {
            chars.next();
            let mut nested = Zeroizing::new(String::new());
            let mut depth = 1;
            for next in chars.by_ref() {
                match next {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    break;
                }
                nested.push(next);
            }
            word.push_str("$()");
            substitutions.push(nested);
            continue;
        }
        if c == '\'' || c == '"' {
            if quote == Some(c) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(c);
            } else {
                word.push(c);
            }
        } else if quote.is_none() && (c.is_whitespace() || ";|&(){}>".contains(c)) {
            if !word.is_empty() {
                command.push(std::mem::take(&mut word));
            }
            if c == '>' {
                command.push(Zeroizing::new(">".to_string()));
            } else if !c.is_whitespace() || c == '\n' {
                if !command.is_empty() {
                    commands.push(std::mem::take(&mut command));
                }
            }
        } else if quote.is_none() && c == '#' && word.is_empty() {
            for next in chars.by_ref() {
                if next == '\n' {
                    break;
                }
            }
            if !word.is_empty() {
                command.push(std::mem::take(&mut word));
            }
            if !command.is_empty() {
                commands.push(std::mem::take(&mut command));
            }
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        command.push(word);
    }
    if !command.is_empty() {
        commands.push(command);
    }
    (commands, substitutions)
}

fn root_target(value: &str) -> bool {
    let value = value.replace('\\', "/");
    let path = value.trim_end_matches('*');
    let path = if path.as_bytes().get(1) == Some(&b':') {
        &path[2..]
    } else {
        path
    };
    if path == "/" || path == "//" {
        return true;
    }
    if !path.starts_with('/') {
        return false;
    }
    let mut depth = 0usize;
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => depth = depth.saturating_sub(1),
            _ => depth += 1,
        }
    }
    depth == 0
}

fn disk_target(value: &str) -> bool {
    let value = value.replace('\\', "/");
    [
        "/dev/sd",
        "/dev/hd",
        "/dev/vd",
        "/dev/nvme",
        "/dev/mmcblk",
        "/dev/disk",
        "//./physicaldrive",
    ]
    .iter()
    .any(|prefix| value.starts_with(prefix))
}

fn executable_index(words: &[Zeroizing<String>]) -> Option<usize> {
    let mut index = 0;
    while let Some(word) = words.get(index) {
        let word = word.to_ascii_lowercase();
        let executable = word.rsplit(['/', '\\']).next().unwrap_or(&word);
        if matches!(
            executable,
            "sudo" | "doas" | "env" | "command" | "exec" | "nohup" | "time"
        ) {
            index += 1;
            while let Some(option) = words.get(index).filter(|word| word.starts_with('-')) {
                let takes_value = matches!(
                    option.as_str(),
                    "-u" | "-g" | "-h" | "-p" | "-c" | "-C" | "--user" | "--group" | "--unset"
                );
                index += 1 + usize::from(takes_value);
            }
        } else if word.contains('=') && !word.starts_with('-') {
            index += 1;
        } else {
            break;
        }
    }
    words.get(index).map(|_| index)
}

fn detect(command: &[Zeroizing<String>], result: &mut Assessment) {
    let words: Vec<Zeroizing<String>> = command
        .iter()
        .map(|word| Zeroizing::new(word.to_lowercase()))
        .collect();
    let Some(index) = executable_index(command) else {
        return;
    };
    let executable = &words[index];
    let executable = executable
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(executable)
        .trim_end_matches(".exe");
    let args = &words[index + 1..];
    if words
        .windows(2)
        .any(|pair| pair[0].as_str() == ">" && disk_target(&pair[1]))
    {
        result.add(Finding::DiskOverwrite, Severity::Block);
    }
    if matches!(
        executable,
        "rm" | "rmdir" | "rd" | "del" | "erase" | "remove-item" | "ri"
    ) {
        if args.is_empty()
            || args
                .iter()
                .all(|arg| matches!(arg.as_str(), "--help" | "-?" | "-help"))
        {
            return;
        }
        let recursive = args.iter().any(|arg| {
            arg.starts_with("--recursive")
                || arg.starts_with("-rec")
                || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('r'))
        });
        if recursive && args.iter().any(|arg| root_target(arg)) {
            result.add(Finding::RootDeletion, Severity::Block);
        } else {
            result.add(Finding::DestructiveCommand, Severity::ConfirmHost);
        }
    } else if executable.starts_with("mkfs")
        || matches!(
            executable,
            "mke2fs" | "wipefs" | "format-volume" | "clear-disk" | "initialize-disk" | "diskpart"
        )
        || (executable == "parted"
            && args
                .iter()
                .any(|arg| matches!(arg.as_str(), "mklabel" | "mkpart" | "rm")))
    {
        result.add(Finding::DiskOverwrite, Severity::Block);
    } else if executable == "dd" {
        if let Some(output) = args.iter().find_map(|arg| arg.strip_prefix("of=")) {
            if disk_target(output) {
                result.add(Finding::DiskOverwrite, Severity::Block);
            } else if output != "/dev/null" {
                result.add(Finding::DestructiveCommand, Severity::ConfirmHost);
            }
        }
    } else if matches!(
        executable,
        "shutdown"
            | "reboot"
            | "halt"
            | "poweroff"
            | "stop-computer"
            | "restart-computer"
            | "stop-service"
            | "restart-service"
    ) || (executable == "systemctl"
        && args
            .iter()
            .any(|arg| matches!(arg.as_str(), "reboot" | "poweroff" | "halt")))
        || (executable == "init" && args.iter().any(|arg| matches!(arg.as_str(), "0" | "6")))
    {
        result.add(Finding::SystemShutdown, Severity::ConfirmHost);
    } else if matches!(executable, "chmod" | "chown")
        && args
            .iter()
            .any(|arg| arg.starts_with('-') && arg.contains('r'))
    {
        result.add(Finding::PermissionChange, Severity::Warn);
    }
}

/// Best-effort local echo tracking; never consults or stores terminal output.
#[derive(Clone, Default, Zeroize, ZeroizeOnDrop)]
pub struct InputLine {
    pub text: Zeroizing<String>,
    cursor: usize,
    pub uncertain: bool,
}

impl InputLine {
    /// Bracketed paste inserts literal newlines; they are not submission keys.
    pub fn insert_literal(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    pub fn apply(&mut self, input: &str) -> Zeroizing<String> {
        let mut submitted = Zeroizing::new(String::new());
        match input {
            "\u{1b}[D" | "\u{1b}OD" => {
                self.cursor = self.text[..self.cursor]
                    .char_indices()
                    .next_back()
                    .map_or(0, |(i, _)| i);
                return submitted;
            }
            "\u{1b}[C" | "\u{1b}OC" => {
                self.cursor += self.text[self.cursor..]
                    .chars()
                    .next()
                    .map_or(0, char::len_utf8);
                return submitted;
            }
            "\u{1b}[H" | "\u{1b}OH" | "\u{1}" => {
                self.cursor = 0;
                return submitted;
            }
            "\u{1b}[F" | "\u{1b}OF" | "\u{5}" => {
                self.cursor = self.text.len();
                return submitted;
            }
            "\u{1b}[3~" => {
                if let Some(c) = self.text[self.cursor..].chars().next() {
                    self.text.drain(self.cursor..self.cursor + c.len_utf8());
                }
                return submitted;
            }
            _ if input.starts_with('\u{1b}') => {
                self.uncertain = true;
                return submitted;
            }
            _ => {}
        }
        for c in input.chars() {
            match c {
                '\r' | '\n' | '\u{f}' => {
                    submitted.push_str(&self.text);
                    submitted.push('\n');
                    self.text.zeroize();
                    self.cursor = 0;
                    self.uncertain = c == '\u{f}';
                }
                '\u{3}' => {
                    self.text.zeroize();
                    self.cursor = 0;
                    self.uncertain = false;
                }
                '\u{8}' | '\u{7f}' => {
                    let previous = self.text[..self.cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i);
                    if let Some(previous) = previous {
                        self.text.drain(previous..self.cursor);
                        self.cursor = previous;
                    }
                }
                '\u{15}' => {
                    self.text.drain(..self.cursor);
                    self.cursor = 0;
                }
                c if c.is_control() => self.uncertain = true,
                _ => {
                    self.text.insert(self.cursor, c);
                    self.cursor += c.len_utf8();
                }
            }
        }
        submitted
    }
}

/// Complete focus, status, cursor, device and size replies, not executable input.
/// Clipboard text must never use this exemption.
pub fn terminal_report(input: &str) -> bool {
    let Some(reply) = input.strip_prefix("\x1b[") else {
        return false;
    };
    if matches!(reply, "I" | "O" | "0n") {
        return true;
    }
    let numeric = |params: &str, count: Option<usize>| {
        let fields = params.split(';');
        count.is_none_or(|count| fields.clone().count() == count)
            && fields
                .clone()
                .all(|field| !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit()))
    };
    if let Some(params) = reply.strip_suffix('R') {
        return numeric(params.strip_prefix('?').unwrap_or(params), Some(2));
    }
    if let Some(params) = reply.strip_suffix('c') {
        return params
            .strip_prefix(['?', '>'])
            .is_some_and(|params| numeric(params, None));
    }
    if let Some(params) = reply.strip_suffix('t') {
        return matches!(params.split(';').next(), Some("4" | "6" | "8"))
            && numeric(params, Some(3));
    }
    if let Some(params) = reply.strip_suffix("$y") {
        return numeric(params.strip_prefix('?').unwrap_or(params), Some(2));
    }
    false
}

pub fn keyboard_sequence(input: &str) -> bool {
    if input.chars().count() == 1 && input.chars().all(|c| c.is_ascii_control()) {
        return true;
    }
    if input.len() == 2
        && input.starts_with('\u{1b}')
        && input
            .as_bytes()
            .get(1)
            .is_some_and(|c| c.is_ascii_alphabetic() || *c == 0x7f)
    {
        return true;
    }
    if !(input.starts_with("\u{1b}[") || input.starts_with("\u{1b}O")) || input.len() > 16 {
        return false;
    }
    let tail = &input[2..];
    if tail.ends_with('~') {
        return matches!(
            tail,
            "1~" | "2~"
                | "3~"
                | "4~"
                | "5~"
                | "6~"
                | "7~"
                | "8~"
                | "11~"
                | "12~"
                | "13~"
                | "14~"
                | "15~"
                | "17~"
                | "18~"
                | "19~"
                | "20~"
                | "21~"
                | "23~"
                | "24~"
        );
    }
    tail.chars()
        .last()
        .is_some_and(|c| "ABCDHFPQRS".contains(c))
        && tail[..tail.len().saturating_sub(1)]
            .chars()
            .all(|c| c.is_ascii_digit() || c == ';')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_reports_are_exempt_only_when_the_entire_payload_is_a_known_reply() {
        for reply in [
            "\x1b[I",
            "\x1b[O",
            "\x1b[0n",
            "\x1b[12;80R",
            "\x1b[?12;80R",
            "\x1b[?1;2c",
            "\x1b[>0;276;0c",
            "\x1b[8;24;80t",
            "\x1b[?1004;1$y",
        ] {
            assert!(terminal_report(reply), "{reply:?}");
        }
        for input in [
            "\x1b[",
            "\x1b[I\n",
            "\x1b[Irm -rf /",
            "echo \x1b[O",
            "\x1b[I\x1b[O",
            "\x1b]52;c;payload\x07",
            "\x1b[2J",
            "\x1b[A",
            "\x1b[;R",
            "\x1b[10;20X",
        ] {
            assert!(!terminal_report(input), "{input:?}");
        }
    }

    #[test]
    fn destructive_posix_and_powershell_commands_follow_severity_policy() {
        for input in [
            "/usr/bin/sudo /bin/rm -rf /",
            "sudo rm -rf /",
            "sudo -H rm -rf /",
            "rm -r /tmp/..",
            "rm -r /var/../",
            "Remove-Item -Recurse -Force C:\\",
            "Remove-Item -Recurse C:\\Windows\\..",
            "Microsoft.PowerShell.Management\\Remove-Item -Recurse C:\\*",
            "Format-Volume -DriveLetter D",
            "dd if=image of=/dev/sda",
            "echo image > /dev/sda",
        ] {
            assert_eq!(
                assess(input, false).severity,
                Some(Severity::Block),
                "{input}"
            );
        }
        for input in [
            "rm -rf ./build",
            "Remove-Item -Recurse -Force C:\\temp",
            "Stop-Computer",
            "sudo -u root shutdown -h now",
            "echo ok; reboot",
        ] {
            assert_eq!(
                assess(input, false).severity,
                Some(Severity::ConfirmHost),
                "{input}"
            );
        }
        assert_eq!(
            assess("chmod -R 700 ./keys", false).severity,
            Some(Severity::Warn)
        );
        assert_eq!(
            assess("chmod -R 700 ./keys", true).severity,
            Some(Severity::ConfirmHost)
        );
        for input in [
            "echo 'rm -rf /'",
            "printf \"%s\" \"Stop-Computer\"",
            "ls -la",
            "rm --help",
            "dd if=/dev/zero of=/dev/null",
        ] {
            assert_eq!(assess(input, false).severity, None, "{input}");
        }
    }

    #[test]
    fn sanitization_removes_hidden_and_terminal_injection_before_detection() {
        let result = assess("r\u{200b}m -rf /\u{1b}]52;c;secret\u{7}\u{1b}[2J", false);
        assert_eq!(result.sanitized, "rm -rf /");
        assert_eq!(result.severity, Some(Severity::Block));
        assert!(result.findings.contains(&Finding::InvisibleCharacters));
        assert!(result.findings.contains(&Finding::AnsiEscape));
        let result = sanitize("echo\tok\r\npwd\u{0}\u{202e}\u{009b}31m");
        assert_eq!(result.sanitized, "echo ok\npwd");
        assert!(result.needs_sanitization());
        assert!(!visible_preview("\u{202e}\u{1b}").contains('\u{202e}'));
        assert_eq!(sanitize("日本語 café\n").sanitized, "日本語 café\n");
        let deleted = sanitize("echo\u{7f} ok");
        assert_eq!(deleted.sanitized, "echo ok");
        assert!(deleted.findings.contains(&Finding::ControlCharacters));
        assert_eq!(
            assess("r\u{fe0f}m -rf /", false).severity,
            Some(Severity::Block)
        );
    }

    #[test]
    fn quoted_executables_chains_and_substitutions_are_inspected() {
        for input in [
            "'rm' -rf /",
            "r\\m -rf /",
            "echo \"$(rm -rf /)\"",
            "echo `rm -rf /`",
            "sudo sh -c 'rm -rf /'",
            "pwsh -Command 'Format-Volume -DriveLetter D'",
            "pwsh -Command Remove-Item -Recurse -Force C:\\",
        ] {
            assert_eq!(
                assess(input, false).severity,
                Some(Severity::Block),
                "{input}"
            );
        }
    }

    #[test]
    fn split_keystrokes_and_cursor_edits_reconstruct_the_submitted_line() {
        let mut line = InputLine::default();
        for input in ["rm ", "-rf ", "/", "x", "\u{7f}"] {
            line.apply(input);
        }
        let submitted = line.apply("\r");
        assert_eq!(assess(&submitted, false).severity, Some(Severity::Block));
        assert!(line.text.is_empty());
        line.apply("echo 日本");
        line.apply("\u{1b}[D");
        line.apply("\u{1b}[3~");
        assert_eq!(line.text.as_str(), "echo 日");
        line.apply("\u{1b}[A");
        assert!(line.uncertain);
        line.apply("\u{3}");
        assert!(!line.uncertain);
        assert!(keyboard_sequence("\u{1b}[1;5D"));
        assert!(keyboard_sequence("\u{1b}"));
        assert!(keyboard_sequence("\u{1b}b"));
        assert!(!keyboard_sequence("\u{1b}["));
        assert!(!keyboard_sequence("\u{1b}[201~"));
        assert!(!keyboard_sequence("\u{1b}]52;c;payload\u{7}"));
    }
}
