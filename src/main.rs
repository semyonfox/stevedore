//! Stevedore, a shared job queue for coding agents and the machines they use. see README.md
mod away;
mod blake2;
mod client;
mod guard;
mod guest;
mod machine;
mod plan;
mod show;
mod state;
mod sys;
mod travel;

use state::*;
use std::ffi::OsString;
use std::fs;
use std::io::Write;

const HELP: &str = include_str!("help.txt");
const COMMANDS: [&str; 11] = ["run", "off", "on", "status", "check", "wait", "cancel", "hold", "release", "prio", "guard"];

/// the help of one command, "" for the program's own
fn help(cmd: &str) -> &'static str {
    HELP.split("== ").find_map(|s| s.strip_prefix(cmd)?.strip_prefix('\n')).unwrap_or("")
}

fn usage(cmd: &str, why: &str) -> ! {
    let short = help(cmd).split("\n\n").next().unwrap_or("");
    let _ = writeln!(std::io::stderr(), "{short}\nstevedore{}{cmd}: error: {why}", if cmd.is_empty() { "" } else { " " });
    std::process::exit(2)
}

fn size(s: &str) -> Option<u64> {
    let s = s.trim().to_uppercase();
    let s = s.strip_suffix('B').unwrap_or(&s);
    let unit = match s.chars().last()? {
        'M' => MB,
        'G' => GB,
        _ => return None,
    };
    let n = &s[..s.len() - 1];
    let plain = n.starts_with(|c: char| c.is_ascii_digit()) && !n.ends_with('.') && n.chars().all(|c| c.is_ascii_digit() || c == '.');
    n.parse::<f64>().ok().filter(|_| plain).map(|n| (n * unit as f64) as u64)
}

fn duration(s: &str) -> Option<f64> {
    let unit = match s.chars().last()? {
        's' => 1.0,
        'm' => 60.0,
        'h' => 3600.0,
        _ => return None,
    };
    let n = &s[..s.len() - 1];
    n.parse::<f64>().ok().filter(|_| n.bytes().all(|c| c.is_ascii_digit())).map(|n| n * unit)
}

/// one command's arguments: its options, as in its help, then the rest
struct Args {
    cmd: &'static str,
    options: Vec<(&'static str, String)>,
    rest: Vec<OsString>,
}

impl Args {
    /// `flags` and `valued` are the long names. a unique beginning of one is enough
    fn read(cmd: &'static str, args: &[OsString], flags: &[&'static str], valued: &[&'static str]) -> Args {
        let mut a = Args { cmd, options: vec![], rest: vec![] };
        let mut args = args.iter().peekable();
        while let Some(arg) = args.next() {
            let text = arg.to_string_lossy();
            if text == "-h" || text == "--help" {
                print!("{}", help(cmd));
                std::process::exit(0);
            }
            if text == "--" || !text.starts_with('-') || text == "-" {
                if cmd == "run" {
                    // from here on it belongs to the command
                    a.rest.extend((text != "--").then(|| arg.clone()).into_iter().chain(args.by_ref().cloned()));
                } else if text != "--" {
                    a.rest.push(arg.clone());
                }
                continue;
            }
            let long = text.starts_with("--");
            let (name, given) = match text.split_once('=').filter(|_| long) {
                Some((n, v)) => (n, Some(v.to_string())),
                None if !long && text.chars().count() > 2 => {
                    text.split_at_checked(2).map(|(n, v)| (n, Some(v.to_string()))).unwrap_or((&text, None))
                }
                None => (&*text, None),
            };
            let all = || flags.iter().chain(valued).copied();
            let fits: Vec<&'static str> = if long {
                all().filter(|o| *o == &name[2..]).chain(all().filter(|o| *o != &name[2..] && o.starts_with(&name[2..]))).collect()
            } else {
                all().filter(|o| ["priority", "cores", "mem"].contains(o) && o[..1] == name[1..]).collect()
            };
            let option = match fits[..] {
                [] => usage("", &format!("unrecognized arguments: {text}")),
                [one, ..] if fits.len() == 1 || one == &name[2..] => one,
                _ => usage(
                    cmd,
                    &format!(
                        "ambiguous option: {name} could match {}",
                        fits.iter().map(|f| format!("--{f}")).collect::<Vec<_>>().join(", ")
                    ),
                ),
            };
            let value = if flags.contains(&option) {
                if given.is_some() {
                    a.wrong(option, &format!("ignored explicit argument '{}'", given.unwrap_or_default()));
                }
                String::new()
            } else {
                given
                    .or_else(|| {
                        args.next_if(|x| !x.to_string_lossy().starts_with('-') || x.len() == 1).map(|x| x.to_string_lossy().into_owned())
                    })
                    .unwrap_or_else(|| a.wrong(option, "expected one argument"))
            };
            a.options.push((option, value));
        }
        a
    }

    fn wrong(&self, option: &str, why: &str) -> ! {
        let short =
            if ["priority", "cores", "mem"].contains(&option) && self.cmd == "run" { format!("-{}/", &option[..1]) } else { String::new() };
        usage(self.cmd, &format!("argument {short}--{option}: {why}"))
    }
    fn has(&self, name: &str) -> bool {
        self.options.iter().any(|o| o.0 == name)
    }
    fn last(&self, name: &str) -> Option<String> {
        self.options.iter().rfind(|o| o.0 == name).map(|o| o.1.clone())
    }
    fn all(&self, name: &str) -> Vec<String> {
        self.options.iter().filter(|o| o.0 == name).map(|o| o.1.clone()).collect()
    }
    fn read_as<T>(&self, name: &str, read: impl Fn(&str) -> Option<T>, why: &str) -> Option<T> {
        self.last(name).map(|v| read(&v).unwrap_or_else(|| self.wrong(name, &why.replace("{}", &v))))
    }
    /// the ones without a name, of which so many must be there
    fn words(&self, names: &[&str], needed: usize) -> Vec<String> {
        if self.rest.len() < needed {
            usage(self.cmd, &format!("the following arguments are required: {}", names[self.rest.len()..needed].join(", ")));
        }
        if let Some(extra) = self.rest.get(names.len()..).filter(|x| !x.is_empty()) {
            usage("", &format!("unrecognized arguments: {}", extra.iter().map(|x| x.to_string_lossy()).collect::<Vec<_>>().join(" ")));
        }
        self.rest.iter().map(|x| x.to_string_lossy().into_owned()).collect()
    }
}

fn priority(s: &str) -> Option<Priority> {
    Priority::ALL.into_iter().find(|p| p.name() == s)
}
const NOT_A_PRIORITY: &str = "invalid choice: '{}' (choose from 'low', 'normal', 'high')";
const NOT_A_TIME: &str = "use a time like 90s, 20m or 2h";

fn run(args: &[OsString]) -> i32 {
    let a = Args::read(
        "run",
        args,
        &["keep", "now", "anywhere", "repeatable"],
        &["priority", "cores", "mem", "label", "expect", "bring", "send", "env", "needs"],
    );
    let cpus = sys::cpus();
    let run = client::Run {
        priority: a.read_as("priority", priority, NOT_A_PRIORITY).unwrap_or_default(),
        cores: a
            .read_as(
                "cores",
                |v| v.trim().parse().ok().filter(|n| *n > 0.0 && *n <= cpus),
                &format!("cores must be above 0 and at most {cpus}"),
            )
            .unwrap_or(2.0),
        mem: a.read_as("mem", size, "use a size like 800M or 4G"),
        expect: a.read_as("expect", duration, NOT_A_TIME),
        label: a.last("label").filter(|l| !l.is_empty()),
        keep: a.has("keep"),
        now: a.has("now"),
        anywhere: a.has("anywhere"),
        repeatable: a.has("repeatable"),
        bring: a.all("bring"),
        send: a.all("send"),
        pass_on: a.all("env"),
        needs: a.last("needs").map(|n| n.split(',').map(String::from).collect()).unwrap_or_default(),
        command: a.rest,
        env: Default::default(),
    };
    if run.command.is_empty() {
        usage("", "give a command after --");
    }
    client::submit(&run)
}

/// what another machine asks for, which it does in a fixed form
fn internal(cmd: &str, args: &[OsString]) -> Res<i32> {
    let words: Vec<&str> = args.iter().filter_map(|x| x.to_str()).collect();
    match cmd {
        "_guest" | "_slot" => client::enter_slice(),
        "_attach" => client::join_slice(words.first().unwrap_or(&"")),
        _ => {}
    }
    open_state()?;
    match (cmd, &words[..]) {
        ("_room", _) => guest::room(args),
        ("_slot", []) => guest::slot(),
        ("_usable", []) => guest::usable(),
        ("_fetch", []) => guest::fetch(),
        ("_installed", []) => guest::installed(),
        ("_guest", []) => guest::guest(),
        ("_attach", [id, out, err]) => guest::attach(id, [out.parse().unwrap_or(0), err.parse().unwrap_or(0)]),
        ("_result", [id]) => guest::result_for(id),
        ("_stop", [id]) => guest::stop(id),
        ("_release", [repo, job]) => guest::release(repo, job),
        _ => usage("", &format!("argument cmd: invalid choice: '{cmd}' (choose from {})", COMMANDS.map(|c| format!("'{c}'")).join(", "))),
    }
}

fn main() {
    sys::start();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Some(cmd) = args.first().map(|x| x.to_string_lossy().into_owned()) else { usage("", "the following arguments are required: cmd") };
    let args = &args[1..];
    let result = match cmd.as_str() {
        "run" => Ok(run(args)),
        "off" => {
            // nothing here starts a process
            Args::read("off", args, &[], &[]).words(&[], 0);
            let _ = open_state();
            if let Err(e) = fs::write(HOME.join("off"), "") {
                say(format!("it could not be switched off: {e}"));
                std::process::exit(1);
            }
            let _ = fs::write(machine::own_slice().join("cgroup.kill"), "1");
            println!("stevedore is off. waiting jobs are gone, running ones finish and keep their results. undo: stevedore on");
            Ok(0)
        }
        "on" => {
            Args::read("on", args, &[], &[]).words(&[], 0);
            let _ = fs::remove_file(HOME.join("off"));
            Ok(0)
        }
        "status" => {
            let a = Args::read("status", args, &["json"], &[]);
            a.words(&[], 0);
            show::status(a.has("json"))
        }
        "check" => {
            Args::read("check", args, &[], &[]).words(&[], 0);
            show::check()
        }
        "guard" => {
            Args::read("guard", args, &[], &[]).words(&[], 0);
            guard::guard()
        }
        "wait" => show::wait(&Args::read("wait", args, &[], &[]).words(&["id"], 1)[0]),
        "cancel" => {
            let a = Args::read("cancel", args, &["force"], &[]);
            let mut by = format!("`stevedore cancel` in thread {}", state::me().as_deref().unwrap_or("None"));
            if let Some(from) = sys::lineage(std::os::unix::process::parent_id()) {
                by += &format!(", from {from}");
            }
            show::cancel(&a.words(&["id"], 1)[0], a.has("force"), &by)
        }
        "hold" => {
            let a = Args::read("hold", args, &[], &["for", "label"]);
            match (a.words(&["id"], 0).first(), a.read_as("for", duration, NOT_A_TIME)) {
                (Some(id), _) => show::change(id, |j| j.held = true),
                (None, Some(seconds)) if seconds > 0.0 => show::hold(seconds, a.last("label")),
                _ => Err(Fail::Exit("give a job id, or --for 30m to keep this machine quiet".into())),
            }
        }
        "release" => {
            let a = Args::read("release", args, &["force"], &[]);
            match a.words(&["id"], 0).first() {
                Some(id) => show::change(id, |j| j.held = false),
                None => show::release_hold(a.has("force")),
            }
        }
        "prio" => {
            let words = Args::read("prio", args, &[], &[]).words(&["id", "priority"], 2);
            let Some(p) = priority(&words[1]) else {
                usage("prio", &format!("argument priority: {}", NOT_A_PRIORITY.replace("{}", &words[1])))
            };
            show::change(&words[0], |j| j.priority = p)
        }
        "_run" if args.len() > 2 => client::runner(args[0].as_ref(), &args[2..]),
        "_remote" if args.len() > 2 => away::remote(args[0].as_ref(), &args[2..]),
        "-V" | "--version" => {
            println!("stevedore {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        "-h" | "--help" => {
            print!("{}", help(""));
            Ok(0)
        }
        _ => internal(&cmd, args),
    };
    std::process::exit(result.unwrap_or_else(|e| {
        say(e);
        1
    }));
}
