//! `stevedore guard`: a hook for coding agents that stops a heavy command from running outside the queue.
//! it reads what the agent is about to run and answers with the line to use instead. whatever it doesn't understand may run
use crate::machine::{own_slice, runtime_dir};
use crate::state::*;
use crate::sys;
use serde::Deserialize;
use serde_json::json;
use std::io::Read;

#[derive(Deserialize)]
struct Asked {
    tool_input: Input,
}
#[derive(Deserialize)]
struct Input {
    command: String,
}

/// where it starts in the text, and what it says without its quotes
struct Word {
    at: usize,
    text: String,
}

impl Word {
    fn at(at: usize) -> Word {
        Word { at, text: String::new() }
    }
}

pub fn guard() -> Res<i32> {
    let mut text = String::new();
    std::io::stdin().take(1 << 20).read_to_string(&mut text)?;
    let Ok(asked) = serde_json::from_str::<Asked>(&text) else { return Ok(0) };
    let command = &asked.tool_input.command;
    // nobody types that much, and reading it must never cost more than the command
    if command.len() > 1 << 16 {
        return Ok(0);
    }
    let found = heavy_in(command);
    if found.is_empty() || !works() {
        return Ok(0);
    }
    let mut line = command.clone();
    for at in found.iter().rev() {
        line.insert_str(*at, "stevedore run -- ");
    }
    let why = format!(
        "This is heavy work, and other agents share this machine. Run it through the queue:\n\n{line}\n\n\
         Start it as a background command and allow time for the wait as well. `stevedore run --help` has -m, -c and --anywhere."
    );
    // claude code and codex both read this. an exit code of 2 doesn't stop every version of codex
    let answer = json!({"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": why});
    println!("{}", json!({"hookSpecificOutput": answer}));
    Ok(0)
}

/// a queue that is off, full or without systemd must never be the reason that nothing can run
fn works() -> bool {
    let tasks = std::fs::read_to_string(own_slice().join("pids.current")).ok().and_then(|n| n.trim().parse::<u32>().ok());
    HOME.is_dir()
        && !HOME.join("off").exists()
        && std::path::Path::new(&runtime_dir()).join("systemd/private").exists()
        && tasks.is_none_or(|n| n < 200)
        && sys::cpus() > 0.0
}

/// where `stevedore run --` belongs in a command line
pub fn heavy_in(line: &str) -> Vec<usize> {
    steps(line).iter().filter_map(|words| heavy_step(words)).collect()
}

fn heavy_step(words: &[Word]) -> Option<usize> {
    let assigns =
        |w: &str| w.split_once('=').is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    let shell = |w: &str| ["if", "then", "elif", "else", "while", "until", "do", "!", "{", "time", "exec", "command"].contains(&w);
    let first = words.iter().position(|w| !shell(&w.text) && !assigns(&w.text))?;
    let mut rest: Vec<&str> = words[first..].iter().map(|w| w.text.as_str()).collect();
    // programs that only start another one
    while let Some(p) = rest.first() {
        let options = match *p {
            "nice" | "ionice" | "env" | "timeout" | "stdbuf" => 1,
            _ => break,
        };
        let limit = usize::from(*p == "timeout");
        rest.drain(..options);
        while rest.first().is_some_and(|w| w.starts_with('-') || assigns(w)) {
            let takes_one = ["-n", "-c", "-k", "-s", "-u"].contains(&rest[0]);
            rest.drain(..(1 + usize::from(takes_one)).min(rest.len()));
        }
        rest.drain(..limit.min(rest.len()));
    }
    is_heavy(&rest, 0).then_some(words[first].at)
}

/// programs that start others can go on for ever, so past a few it may run
fn is_heavy(words: &[&str], deep: u8) -> bool {
    if deep > 8 {
        return false;
    }
    let Some((program, args)) = words.split_first() else { return false };
    let program = program.rsplit('/').next().unwrap_or(program);
    // -v alone asks for the version, and next to anything else for more output
    let asks = ["--help", "-h", "--version", "-version", "--print-config", "--showConfig"];
    if args.iter().any(|a| asks.contains(a)) || ["-v", "-V"].iter().any(|v| args == [*v]) {
        return false;
    }
    let plain: Vec<&str> = args.iter().copied().filter(|a| !a.starts_with('-')).collect();
    let first = plain.first().copied().unwrap_or("");
    match program {
        "bash" | "sh" | "zsh" => args
            .iter()
            .position(|a| a.starts_with('-') && a.ends_with('c'))
            .and_then(|i| args.get(i + 1))
            .is_some_and(|s| !heavy_in(s).is_empty()),
        "vitest" => !["list", "init"].contains(&first),
        "tsc" | "eslint" | "jest" | "pytest" => true,
        "playwright" => first == "test",
        "vite" | "next" | "astro" | "webpack" => first == "build",
        "npx" | "bunx" => runner(args).is_some_and(|x| is_heavy(x, deep + 1)),
        "pnpm" | "npm" | "yarn" | "bun" => manager(args, deep),
        "node" => {
            let script = args.iter().position(|a| !a.starts_with('-'));
            (args.contains(&"--test") && !one_file(&plain, args))
                || script.is_some_and(|i| {
                    let path = args[i];
                    let tool = path.rsplit('/').next().unwrap_or("").split('.').next().unwrap_or("");
                    path.contains("node_modules/") && is_heavy(&[&[tool], &args[i + 1..]].concat(), deep + 1)
                })
        }
        "python" | "python3" => args.windows(2).any(|w| w == ["-m", "pytest"]),
        "uv" => first == "run" && plain.contains(&"pytest"),
        "go" => ["test", "build"].contains(&first) || first == "vet" && plain.iter().any(|p| p.contains("...")),
        "cargo" => {
            let first = plain.iter().find(|a| !a.starts_with('+')).copied().unwrap_or("");
            ["build", "test", "clippy", "check", "bench", "nextest"].contains(&first)
        }
        "ffmpeg" => args.contains(&"-i") && !one_picture(args),
        "gradle" | "gradlew" => !plain.is_empty() && first != "tasks",
        "flutter" => ["build", "test"].contains(&first),
        _ => false,
    }
}

/// `node --test` with a single test file
fn one_file(plain: &[&str], args: &[&str]) -> bool {
    let [file] = plain else { return false };
    let script = [".js", ".mjs", ".cjs", ".ts", ".mts", ".cts"].iter().any(|e| file.ends_with(e));
    script && !file.contains(['*', '?', '[', '{']) && !args.iter().any(|a| a.starts_with("--watch"))
}

/// whether ffmpeg only makes one picture, out of a film or out of other pictures. pictures can also become a film
fn one_picture(args: &[&str]) -> bool {
    let after = |names: &[&str]| args.windows(2).filter(|w| names.contains(&w[0])).map(|w| w[1]).collect::<Vec<_>>();
    if after(&["-frames:v", "-vframes"]) == ["1"] {
        return true;
    }
    let film = ["-loop", "-stream_loop", "-framerate", "-pattern_type", "-f"];
    let still = |f: &&str| {
        let f = f.to_lowercase();
        [".png", ".jpg", ".jpeg", ".webp", ".avif", ".bmp"].iter().any(|e| f.ends_with(e)) && !f.contains(['%', '*', '?'])
    };
    let mut files = after(&["-i"]);
    files.extend(args.last());
    // a name in a variable says nothing, so the others have to
    files.retain(|f| !f.starts_with('$') || still(f));
    !args.iter().any(|a| film.contains(a)) && !files.is_empty() && files.iter().all(still)
}

/// what npx starts, past its own options
fn runner<'a>(args: &'a [&'a str]) -> Option<&'a [&'a str]> {
    let mut i = 0;
    while args.get(i)?.starts_with('-') {
        i += if ["-p", "--package"].contains(&args[i]) { 2 } else { 1 };
    }
    Some(&args[i..])
}

/// a package manager runs its own scripts and installed programs, with options in between
fn manager(args: &[&str], deep: u8) -> bool {
    let mut i = 0;
    while let Some(a) = args.get(i) {
        match *a {
            "-C" | "--dir" | "--filter" | "-F" | "--prefix" | "-w" | "--workspace" if a.len() > 2 || *a != "-w" => i += 2,
            "run" | "run-script" => i += 1,
            "exec" | "dlx" | "x" => return runner(&args[i + 1..]).is_some_and(|x| is_heavy(x, deep + 1)),
            a if a.starts_with('-') => i += 1,
            _ => break,
        }
    }
    let Some(script) = args.get(i) else { return false };
    let word = script.split(':').next().unwrap_or("");
    match word {
        "install" | "i" | "ci" => !args.iter().any(|a| ["-g", "--global"].contains(a)),
        "test" | "build" | "lint" | "typecheck" | "check" | "knip" => true,
        _ => is_heavy(&args[i..], deep + 1),
    }
}

/// the simple commands in a line, however they are joined. text in quotes and here-documents is never one
fn steps(line: &str) -> Vec<Vec<Word>> {
    let (mut all, mut words, mut word) = (vec![], vec![], None::<Word>);
    let mut documents: Vec<String> = vec![];
    // the name after a redirect belongs to the shell and not to the command
    let mut to_file = false;
    let end = |words: &mut Vec<Word>, word: &mut Option<Word>, to_file: &mut bool| {
        if let Some(w) = word.take().filter(|_| !std::mem::take(to_file)) {
            words.push(w);
        }
    };
    let mut chars = line.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some((_, '\n')) | None => {}
                Some((_, c)) => word.get_or_insert_with(|| Word::at(at)).text.push(c),
            },
            '\'' | '"' => {
                let text = &mut word.get_or_insert_with(|| Word::at(at)).text;
                while let Some((_, x)) = chars.next().filter(|x| x.1 != c) {
                    if x == '\\' && c == '"' {
                        text.extend(chars.next().map(|x| x.1));
                    } else {
                        text.push(x);
                    }
                }
            }
            '#' if word.is_none() => while chars.next_if(|x| x.1 != '\n').is_some() {},
            '<' if line[at..].starts_with("<<") && !line[at..].starts_with("<<<") => {
                let rest = line[at + 2..].trim_start_matches('-').trim_start_matches(' ');
                let end = rest.split(|c: char| c.is_whitespace() || ";&|)<>".contains(c)).next().unwrap_or("");
                documents.push(end.replace(['\'', '"', '\\'], ""));
                chars.next();
            }
            '>' | '<' | '&' if c != '&' || line[..at].ends_with(['>', '<']) || line[at..].starts_with("&>") => {
                // the 2 of 2>&1 is no word either
                word = word.filter(|w| w.text.is_empty() || w.text.contains(|c: char| !c.is_ascii_digit()));
                end(&mut words, &mut word, &mut to_file);
                to_file = true;
            }
            ' ' | '\t' => end(&mut words, &mut word, &mut to_file),
            ';' | '&' | '|' | '\n' | '(' | ')' | '`' => {
                end(&mut words, &mut word, &mut to_file);
                to_file = false;
                all.push(std::mem::take(&mut words));
                if c == '\n' {
                    for end in documents.drain(..) {
                        // to the line that says so, or to the end when there is none
                        let mut body = String::new();
                        for (_, x) in chars.by_ref() {
                            if x != '\n' {
                                body.push(x);
                            } else if std::mem::take(&mut body).trim_start_matches('\t') == end {
                                break;
                            }
                        }
                    }
                }
            }
            c => word.get_or_insert_with(|| Word::at(at)).text.push(c),
        }
    }
    end(&mut words, &mut word, &mut to_file);
    all.push(words);
    all
}
