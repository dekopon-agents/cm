//! Which of the worktree's files a run read: Claude's `Read` calls, and the shell commands of
//! either harness that run a program for reading. Shell text is split just far enough to find
//! those. What would need a shell to work out is passed over.

use std::collections::BTreeSet;
use std::io;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::str::Chars;

use serde::Serialize;

const READERS: [&str; 7] = ["cat", "sed", "head", "tail", "nl", "rg", "grep"];

/// Words that can stand before a command's program.
const BEFORE: [&str; 11] = [
    "{", "!", "if", "then", "elif", "else", "while", "until", "do", "time", "command",
];

const PATHS: usize = 500;

/// A command's output is counted once and whole, even when only part of it is a file's text.
#[derive(Serialize)]
pub(super) struct Counted {
    read_commands: u64,
    /// Absent when the output of one is not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    read_commands_output_bytes: Option<u64>,
    /// Absent for Codex, which has no such tool.
    #[serde(flatten)]
    calls: Option<Calls>,
    files_read: usize,
    read_paths: Vec<String>,
}

impl Counted {
    /// The keys left out for want of an output.
    pub(super) fn unmeasured(&self) -> impl Iterator<Item = &'static str> {
        let calls = self.calls.as_ref();
        let commands =
            (self.read_commands_output_bytes.is_none()).then_some("read_commands_output_bytes");
        let calls = calls
            .is_some_and(|calls| calls.read_calls_output_bytes.is_none())
            .then_some("read_calls_output_bytes");
        commands.into_iter().chain(calls)
    }
}

/// Claude's `Read`.
#[derive(Serialize)]
struct Calls {
    read_calls: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_calls_output_bytes: Option<u64>,
}

/// None once any part is not known: a sum of the rest would pass for the whole.
fn add_output(sum: &mut Option<u64>, output: Option<u64>) {
    *sum = sum.zip(output).map(|(sum, output)| sum + output);
}

pub(super) struct Reads {
    /// Free of links, as each file found is before it is compared.
    root: PathBuf,
    commands: u64,
    commands_output: Option<u64>,
    calls: Option<Calls>,
    files: BTreeSet<PathBuf>,
}

impl Reads {
    pub(super) fn codex(worktree: &Path) -> io::Result<Self> {
        Ok(Self {
            root: worktree.canonicalize()?,
            commands: 0,
            commands_output: Some(0),
            calls: None,
            files: BTreeSet::new(),
        })
    }

    pub(super) fn claude(worktree: &Path) -> io::Result<Self> {
        Ok(Self {
            calls: Some(Calls {
                read_calls: 0,
                read_calls_output_bytes: Some(0),
            }),
            ..Self::codex(worktree)?
        })
    }

    /// A `Read` of `path`, by a session in `from` or in the worktree. Without an `output`, it
    /// was cut before it gave one.
    pub(super) fn call(&mut self, path: Option<&str>, from: Option<&str>, output: Option<u64>) {
        if let Some(calls) = &mut self.calls {
            calls.read_calls += 1;
            add_output(&mut calls.read_calls_output_bytes, output);
        }
        let from = self.root.join(from.unwrap_or_default());
        if let Some(file) = path.and_then(|path| self.file(&from.join(path))) {
            self.files.insert(file);
        }
    }

    /// The shell command `text`, started in `from` or in the worktree, with its output as `call`
    /// has it.
    pub(super) fn command(&mut self, text: &str, from: Option<&str>, output: Option<u64>) {
        let mut at = Some(self.root.join(from.unwrap_or_default()));
        let mut outside = Vec::new();
        let mut part = Vec::new();
        let mut found = BTreeSet::new();
        for token in tokens(text) {
            if let Token::Word(word) = token {
                part.push(word);
                continue;
            }
            self.part(&std::mem::take(&mut part), &mut at, &mut found);
            match token {
                // A `cd` between parentheses ends with them.
                Token::Open => outside.push(at.clone()),
                Token::Close => {
                    if let Some(before) = outside.pop() {
                        at = before;
                    }
                }
                Token::Word(_) | Token::End => {}
            }
        }
        if !found.is_empty() {
            self.commands += 1;
            add_output(&mut self.commands_output, output);
            self.files.append(&mut found);
        }
    }

    /// One program and its arguments. `at` is the folder it runs in, or none once a `cd` went
    /// where cm can't tell.
    fn part(&self, words: &[Word], at: &mut Option<PathBuf>, found: &mut BTreeSet<PathBuf>) {
        let mut words = words.iter().skip_while(|word| {
            word.as_deref()
                .is_some_and(|word| BEFORE.contains(&word) || assigns(word))
        });
        let Some(Some(program)) = words.next() else {
            return;
        };
        let program = Path::new(program)
            .file_name()
            .and_then(|name| name.to_str());
        let reach = |at: &Option<PathBuf>, word: &str| match at {
            Some(at) => Some(at.join(word)),
            None => Some(PathBuf::from(word)).filter(|path| path.is_absolute()),
        };
        match program {
            Some("cd") => {
                *at = match (words.next(), words.next()) {
                    (Some(Some(to)), None) => reach(at, to).filter(|to| to.is_dir()),
                    _ => None,
                };
            }
            Some("pushd" | "popd") => *at = None,
            Some(program) if READERS.contains(&program) => found.extend(
                words
                    .flatten()
                    .filter_map(|word| self.file(&reach(at, word)?)),
            ),
            _ => {}
        }
    }

    /// `path` from the worktree, if it is a file there now.
    fn file(&self, path: &Path) -> Option<PathBuf> {
        // Most arguments are options and patterns, so one that names nothing is no error.
        let path = path.canonicalize().ok().filter(|path| path.is_file())?;
        path.strip_prefix(&self.root).ok().map(Path::to_owned)
    }

    pub(super) fn counted(self) -> Counted {
        Counted {
            read_commands: self.commands,
            read_commands_output_bytes: self.commands_output,
            calls: self.calls,
            files_read: self.files.len(),
            read_paths: self
                .files
                .iter()
                .take(PATHS)
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        }
    }
}

/// `NAME=value` before a program.
fn assigns(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// What Codex ran, out of the `/bin/zsh -lc "..."` it prints around it.
pub(super) fn unwrapped(command: &str) -> Option<String> {
    let mut lexer = Lexer::new(command, false);
    let mut word = || {
        let word = lexer.word()??;
        lexer.blanks();
        Some(word)
    };
    let (shell, flags, script) = (word()?, word()?, word()?);
    // More words, or a `;` or the like, which no word takes.
    if lexer.rest.peek().is_some() {
        return None;
    }
    let shell = Path::new(&shell).file_name()?.to_str()?;
    (matches!(shell, "zsh" | "bash" | "sh") && matches!(flags.as_str(), "-lc" | "-c"))
        .then_some(script)
}

/// None for a word only a shell can work out, such as `$name`.
type Word = Option<String>;

enum Token {
    Word(Word),
    /// `&&`, `||`, `;`, `|`, `&` or a new line, outside quotes.
    End,
    Open,
    Close,
}

/// The tokens of `text`, every part ended. A part that can't be split is left out, with what
/// follows it.
fn tokens(text: &str) -> Vec<Token> {
    let mut lexer = Lexer::new(text, true);
    let mut tokens = Vec::new();
    if lexer.split(&mut tokens).is_none() {
        while let Some(Token::Word(_)) = tokens.last() {
            tokens.pop();
        }
    }
    tokens.push(Token::End);
    tokens
}

struct Lexer<'a> {
    rest: Peekable<Chars<'a>>,
    /// Whether `$` and backquotes stand for something else, as a shell has it.
    expands: bool,
    /// The here-documents whose text starts on the next line: the word that ends each, and
    /// whether tabs may stand before it.
    documents: Vec<(String, bool)>,
}

/// Each step gives None when the text ends inside something it opened.
impl<'a> Lexer<'a> {
    fn new(text: &'a str, expands: bool) -> Self {
        Self {
            rest: text.chars().peekable(),
            expands,
            documents: Vec::new(),
        }
    }

    fn split(&mut self, tokens: &mut Vec<Token>) -> Option<()> {
        loop {
            self.blanks();
            let Some(&next) = self.rest.peek() else {
                return Some(());
            };
            match next {
                '#' => while self.rest.next_if(|c| *c != '\n').is_some() {},
                '<' | '>' => self.redirect()?,
                '\n' | ';' | '|' | '&' | '(' | ')' => {
                    self.rest.next();
                    tokens.push(match next {
                        '(' => Token::Open,
                        ')' => Token::Close,
                        _ => Token::End,
                    });
                    match next {
                        '\n' => self.documents()?,
                        '|' => {
                            self.rest.next_if(|c| matches!(c, '|' | '&'));
                        }
                        // `&> file` sends the output there and ends nothing.
                        '&' if self.rest.peek() == Some(&'>') => {
                            tokens.pop();
                        }
                        '&' => {
                            self.rest.next_if_eq(&'&');
                        }
                        _ => {}
                    }
                }
                _ => {
                    let word = self.word()?;
                    // The `2` of `2> file` is no argument.
                    let descriptor = matches!(self.rest.peek(), Some('<' | '>'))
                        && word
                            .as_ref()
                            .is_some_and(|word| word.bytes().all(|b| b.is_ascii_digit()));
                    if !descriptor {
                        tokens.push(Token::Word(word));
                    }
                }
            }
        }
    }

    fn blanks(&mut self) {
        while self
            .rest
            .next_if(|c| matches!(c, ' ' | '\t' | '\r'))
            .is_some()
        {}
    }

    /// Passes a redirection and what it names.
    fn redirect(&mut self) -> Option<()> {
        let input = self.rest.next() == Some('<');
        if input && self.rest.next_if_eq(&'<').is_some() {
            if self.rest.next_if_eq(&'<').is_none() {
                let tabs = self.rest.next_if_eq(&'-').is_some();
                self.blanks();
                let end = self.word()??;
                self.documents.push((end, tabs));
                return Some(());
            }
        } else if self.rest.peek() == Some(&'(') {
            return self.nested();
        } else {
            self.rest.next_if(|c| matches!(c, '>' | '&' | '|'));
        }
        self.blanks();
        self.word().map(drop)
    }

    /// Passes the text of the here-documents the last line opened.
    fn documents(&mut self) -> Option<()> {
        for (end, tabs) in std::mem::take(&mut self.documents) {
            loop {
                self.rest.peek()?;
                let mut line = String::new();
                while let Some(c) = self.rest.next().filter(|c| *c != '\n') {
                    line.push(c);
                }
                let line = if tabs {
                    line.trim_start_matches('\t')
                } else {
                    &line
                };
                if line == end {
                    break;
                }
            }
        }
        Some(())
    }

    fn word(&mut self) -> Option<Word> {
        let mut word = Some(String::new());
        while let Some(c) = self.rest.next_if(|c| {
            !matches!(
                c,
                ' ' | '\t' | '\r' | '\n' | ';' | '|' | '&' | '(' | ')' | '<' | '>'
            )
        }) {
            match c {
                '\'' => loop {
                    match self.rest.next()? {
                        '\'' => break,
                        c => add(&mut word, c),
                    }
                },
                '"' => loop {
                    match self.rest.next()? {
                        '"' => break,
                        '\\' => match self.rest.next()? {
                            '\n' => {}
                            c => {
                                if !matches!(c, '$' | '`' | '"' | '\\') {
                                    add(&mut word, '\\');
                                }
                                add(&mut word, c);
                            }
                        },
                        c => self.plain(&mut word, c)?,
                    }
                },
                '\\' => match self.rest.next()? {
                    '\n' => {}
                    c => add(&mut word, c),
                },
                c => self.plain(&mut word, c)?,
            }
        }
        Some(word)
    }

    /// A character with no quoting of its own, and what it stands for when it expands.
    fn plain(&mut self, word: &mut Word, c: char) -> Option<()> {
        match (c, self.rest.peek()) {
            ('`', _) if self.expands => {
                *word = None;
                while self.rest.next()? != '`' {}
            }
            ('$', Some('(')) if self.expands => {
                *word = None;
                self.nested()?;
            }
            ('$', Some('{')) if self.expands => {
                *word = None;
                while self.rest.next()? != '}' {}
            }
            // A pattern can end in `$`.
            ('$', Some(next))
                if self.expands
                    && (next.is_ascii_alphanumeric() || "_@*#?$!-'".contains(*next)) =>
            {
                *word = None;
            }
            _ => add(word, c),
        }
        Some(())
    }

    /// Passes a parenthesis and everything up to the one that closes it.
    fn nested(&mut self) -> Option<()> {
        let mut depth = 0;
        loop {
            match self.rest.next()? {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(());
                    }
                }
                '\\' => {
                    self.rest.next()?;
                }
                '\'' => while self.rest.next()? != '\'' {},
                '"' => loop {
                    match self.rest.next()? {
                        '"' => break,
                        '\\' => {
                            self.rest.next()?;
                        }
                        _ => {}
                    }
                },
                _ => {}
            }
        }
    }
}

fn add(word: &mut Word, c: char) {
    if let Some(word) = word {
        word.push(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The files `command` reads in a worktree that holds these, joined by spaces.
    fn reads(command: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        for file in ["a.rs", "word", "src/a.rs", "src/b.rs", "src/in/c.rs", "a b"] {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "text").unwrap();
        }
        let mut reads = Reads::codex(dir.path()).unwrap();
        reads.command(command, None, Some(7));
        let counted = reads.counted();
        let read = u64::from(!counted.read_paths.is_empty());
        assert_eq!(counted.read_commands, read, "{command}");
        assert_eq!(
            counted.read_commands_output_bytes,
            Some(7 * read),
            "{command}"
        );
        assert_eq!(counted.files_read, counted.read_paths.len());
        counted.read_paths.join(" ")
    }

    #[test]
    fn a_command_reads_the_files_its_readers_name() {
        for (command, files) in [
            ("cat a.rs", "a.rs"),
            ("cat 'a b' \"src/a.rs\" src/b\\.rs", "a b src/a.rs src/b.rs"),
            ("rg 'x|y; cat a.rs' src/a.rs", "src/a.rs"),
            ("rg \"x$\" src/a.rs", "src/a.rs"),
            ("/usr/bin/head -n 5 a.rs", "a.rs"),
            ("git diff | tail -5 && nl a.rs || true", "a.rs"),
            ("LC_ALL=C grep -n x a.rs & sed 1p src/b.rs", "a.rs src/b.rs"),
            ("if grep -q x a.rs; then cat src/a.rs; fi", "a.rs src/a.rs"),
            ("cat \\\n  a.rs # src/a.rs", "a.rs"),
            // No reader, folders, missing files and paths outside.
            ("ls a.rs; git show HEAD:a.rs; python3 a.rs", ""),
            ("rg x src; cat gone.rs /etc/hosts ../a.rs src/*.rs", ""),
            // A redirection's target is no argument.
            ("cat a.rs > word 2>src/a.rs", "a.rs"),
            ("cat a.rs 2>&1 | tee word", "a.rs"),
            ("cat a.rs &> word; cat <<< word", "a.rs"),
        ] {
            assert_eq!(reads(command), files, "{command}");
        }
    }

    #[test]
    fn a_cd_moves_the_rest_of_its_command() {
        for (command, files) in [
            ("cd src && cat a.rs; cat in/c.rs", "src/a.rs src/in/c.rs"),
            ("cd src\ncd in\ncat c.rs ../b.rs", "src/b.rs src/in/c.rs"),
            ("(cd src && cat b.rs); cat a.rs", "a.rs src/b.rs"),
            // Where these lead cm can't tell, so a relative path after them is no file.
            ("cd \"$there\" && cat a.rs", ""),
            ("cd gone; cat a.rs", ""),
            ("cd; cat a.rs", ""),
            ("cd - && cat a.rs", ""),
        ] {
            assert_eq!(reads(command), files, "{command}");
        }
    }

    #[test]
    fn what_cm_cannot_split_or_read_is_passed_over() {
        for (command, files) in [
            ("cat a.rs; cat src/a.rs 'open", "a.rs"),
            ("cat $(git ls-files | grep a.rs) src/a.rs", "src/a.rs"),
            ("cat `ls a.rs` \"${name}.rs\" $1 src/b.rs", "src/b.rs"),
            ("$cat a.rs; cat <(sort a.rs) src/b.rs", "src/b.rs"),
            ("python3 - <<'END'\ncat a.rs\nEND\ncat src/a.rs", "src/a.rs"),
            (
                "cat <<-END > word\n\tcat a.rs\n\tEND\ncat src/b.rs",
                "src/b.rs",
            ),
            ("cat a.rs <<END\ncat src/a.rs", "a.rs"),
            ("", ""),
            ("cat a.rs \\", ""),
        ] {
            assert_eq!(reads(command), files, "{command}");
        }
    }

    #[test]
    fn only_the_shell_codex_starts_is_unwrapped() {
        for (command, inside) in [
            (r#"/bin/zsh -lc "rg \"a|b\" '\$x'""#, r#"rg "a|b" '$x'"#),
            (r#"/bin/zsh -lc "cat $file""#, "cat $file"),
            ("bash -c 'cat a.rs'", "cat a.rs"),
            ("/bin/zsh -lc ls", "ls"),
        ] {
            assert_eq!(unwrapped(command).as_deref(), Some(inside), "{command}");
        }
        for command in [
            "cat a.rs",
            "zsh -lc 'open",
            "python3 -c 'cat a.rs'",
            "zsh -lc ls -l",
            // Codex redacts after it quotes, which can take the backslash of a quote.
            r#"/bin/zsh -lc "rg -n \"token: [REDACTED_SECRET]" src && sed -n '1,40p' src/a.rs""#,
            "<command included NUL byte>",
            "cat a.rs; ls",
            "cat a.rs | head",
            "cat a.rs\nls",
            "cat a.rs & ls",
            "cat < a.rs",
            "cat a.rs > b.rs",
            "(cat a.rs)",
            "zsh -lc ls; ls",
        ] {
            assert_eq!(unwrapped(command), None, "{command}");
        }
    }

    #[test]
    fn five_hundred_paths_are_kept_and_every_file_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<_> = (0..501).map(|n| format!("{n:03}")).collect();
        for name in &names {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let mut reads = Reads::codex(dir.path()).unwrap();
        reads.command(&format!("cat {}", names.join(" ")), None, Some(0));
        let counted = reads.counted();
        assert_eq!(counted.files_read, 501);
        assert_eq!(counted.read_paths, names[..500]);
    }
}
