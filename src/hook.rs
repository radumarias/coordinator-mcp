//! Keeps a lead from doing the work itself. Claude Code runs `coord hook` for each request the
//! person sends to a lead, and before each command the lead runs.
//!
//! This guides an agent that wants to help. It is no protection against one that wants around it.

use serde_json::{Value, json};

const RULE: &str = "If this asks for work, give it to a coder now, all of it: setup, research, reading \
docs, the choices left to you, and running the result. Call find_tasks, and then message_agent, \
request_changes, reopen_task or draft_plan. Don't prepare it yourself. A question you can answer.";

/// Programs that only look. Others change something, or begin the work.
const LOOKS: [&str; 46] = [
    "[", "[[", "awk", "basename", "cat", "cd", "column", "comm", "coord", "cut", "date", "diff", "dirname", "du",
    "echo", "export", "false", "file", "find", "grep", "head", "jq", "ls", "nl", "printf", "pwd", "read", "readlink",
    "realpath", "rg", "sed", "seq", "sleep", "sort", "stat", "tail", "test", "tr", "tree", "true", "type", "uniq",
    "wait", "wc", "which", "ugrep",
];
/// Also pushing, which the person asks a lead for.
const GIT: [&str; 23] = [
    "blame",
    "branch",
    "cat-file",
    "describe",
    "diff",
    "fetch",
    "for-each-ref",
    "grep",
    "log",
    "ls-files",
    "ls-remote",
    "ls-tree",
    "merge-base",
    "name-rev",
    "push",
    "remote",
    "rev-list",
    "rev-parse",
    "shortlog",
    "show",
    "show-ref",
    "status",
    "worktree",
];
const GH: [&str; 5] = ["auth", "issue", "pr", "release", "run"];
/// The program comes after these.
const BEFORE: [&str; 15] = [
    "!", "builtin", "command", "do", "elif", "else", "env", "exec", "if", "nohup", "then", "time", "until", "while",
    "xargs",
];
/// The rest of these is no program, or there is none.
const WORDS: [&str; 6] = ["case", "done", "esac", "fi", "for", "}"];

/// What Claude Code should hear about `input`, if anything.
pub fn answer(input: &str) -> Option<String> {
    let input: Value = serde_json::from_str(input).ok()?;
    let event = input["hook_event_name"].as_str()?;
    let said = match event {
        "UserPromptSubmit" if !input["prompt"].as_str()?.trim_start().starts_with("[coordinator]") => {
            json!({"hookEventName": event, "additionalContext": RULE})
        }
        "PreToolUse" if input["tool_name"] == "Bash" => {
            let what = refused(input["tool_input"]["command"].as_str()?)?;
            let why = format!(
                "A lead only looks, and `{what}` does more. Give this to a coder, with the rest of the work it \
                 belongs to: message_agent or request_changes for a task that is there, draft_plan for a new one. \
                 When the person wants just this command from you, they can type it here after a `!`."
            );
            json!({"hookEventName": event, "permissionDecision": "deny", "permissionDecisionReason": why})
        }
        _ => return None,
    };
    Some(json!({"hookSpecificOutput": said}).to_string())
}

/// The first thing in a shell command that does more than look.
pub fn refused(command: &str) -> Option<String> {
    split(command).iter().find_map(|words| refused_program(words))
}

fn refused_program(words: &[String]) -> Option<String> {
    let mut words = words.iter().map(String::as_str).peekable();
    let mut wrapped = false;
    let program = loop {
        let word = words.next()?;
        if word == ">" {
            return Some(word.into());
        }
        let assigns = word
            .split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        if BEFORE.contains(&word) {
            wrapped = true;
        } else if !(assigns || word.is_empty() || word == "{" || wrapped && word.starts_with('-')) {
            break word;
        }
    };
    let rest: Vec<_> = words.collect();
    let program = program.rsplit('/').next().unwrap_or(program);
    let has = |flag: &str| rest.iter().any(|w| w.starts_with(flag));
    let more = match program {
        "git" => {
            let mut rest = rest.iter();
            let verb = loop {
                match rest.next() {
                    Some(&("-C" | "-c" | "--git-dir" | "--work-tree")) => drop(rest.next()),
                    Some(option) if option.starts_with('-') => {}
                    other => break other,
                }
            };
            verb.filter(|v| !GIT.contains(v)).map(|v| format!("git {v}"))
        }
        "gh" => match rest[..] {
            ["pr", "merge", ..] => Some("gh pr merge".into()),
            [verb, ..] if !GH.contains(&verb) && !verb.starts_with('-') => Some(format!("gh {verb}")),
            _ => None,
        },
        "sed" if has("-i") || has("--in-place") => Some("sed -i".into()),
        "find" => ["-delete", "-exec", "-ok"].iter().find(|f| has(f)).map(|f| format!("find {f}")),
        _ if LOOKS.contains(&program) || WORDS.contains(&program) => None,
        _ => Some(program.into()),
    };
    more.or_else(|| rest.contains(&">").then(|| ">".into()))
}

/// The words of each program in a shell command. `>` is one that writes to a file.
fn split(command: &str) -> Vec<Vec<String>> {
    let mut all = vec![];
    let mut words: Vec<String> = vec![];
    let mut word: Option<String> = None;
    // Inside "…", and what to go back to after `$(…)` in it.
    let mut quoted = false;
    let mut outer = vec![];
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        let mut ends = false;
        match c {
            '\\' => match chars.next() {
                Some('\n') | None => {}
                Some(next) => word.get_or_insert_default().push(next),
            },
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            '\'' if !quoted => word.get_or_insert_default().extend(chars.by_ref().take_while(|c| *c != '\'')),
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                outer.push(std::mem::take(&mut quoted));
                ends = true;
            }
            ')' if !quoted => {
                quoted = outer.pop().unwrap_or_default();
                ends = true;
            }
            '(' if !quoted => {
                outer.push(false);
                ends = true;
            }
            '`' => ends = true,
            _ if quoted => word.get_or_insert_default().push(c),
            '#' if word.is_none() => while chars.next_if(|c| *c != '\n').is_some() {},
            '>' => {
                // A number before it says which output.
                if word.as_ref().is_some_and(|w| !w.chars().all(|c| c.is_ascii_digit())) {
                    words.extend(word.take());
                }
                word = None;
                while chars.next_if(|c| matches!(c, '>' | '|' | ' ')).is_some() {}
                let mut to = String::new();
                while let Some(c) =
                    chars.next_if(|c| !(c.is_whitespace() || ";|)".contains(*c) || *c == '&' && !to.is_empty()))
                {
                    to.push(c);
                }
                if !(to.starts_with('&') || to == "/dev/null") {
                    words.push(">".into());
                }
            }
            ';' | '|' | '&' | '\n' => ends = true,
            c if c.is_whitespace() => words.extend(word.take()),
            c => word.get_or_insert_default().push(c),
        }
        if ends {
            words.extend(word.take());
            all.push(std::mem::take(&mut words));
        }
    }
    words.extend(word);
    all.push(words);
    all
}
