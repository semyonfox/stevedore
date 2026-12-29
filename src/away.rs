//! the sending side: ask other machines for room, copy a job there and stay with it
use crate::guest::{Broken, GuestJob, Order, Said, SlotGiven};
use crate::machine::*;
use crate::plan::copy_cost;
use crate::state::*;
use crate::sys;
use crate::travel::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

const SSH: [&str; 13] = [
    "ssh",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=6",
    "-o",
    "ServerAliveInterval=10",
    "-o",
    "ServerAliveCountMax=3",
    "-o",
    "LogLevel=QUIET",
    "-o",
    "Compression=yes",
];
pub const THERE: &str = "~/.local/bin/stevedore";
/// tools fill these again by themselves, and some hold paths. only at the top of a node_modules, since a package may ship one
const CACHES: [&str; 6] = [".cache", ".vite", ".vite-temp", ".vitest-cache", ".turbo", ".tmp"];
const PASSED_ON: [&str; 7] = ["CI", "NODE_ENV", "TZ", "LANG", "LC_ALL", "NO_COLOR", "FORCE_COLOR"]; // everything else needs --env

/// ssh to a machine, ended by `timeout` after so many seconds
fn ssh(name: &str, what: &str, seconds: Option<u32>, squeeze: bool) -> Command {
    let limit = seconds.map(|s| ["timeout".to_string(), "-k".into(), "2".into(), s.to_string()]);
    let mut words = limit.into_iter().flatten().chain(SSH[..if squeeze { 13 } else { 11 }].iter().map(|x| x.to_string()));
    let mut cmd = Command::new(words.next().unwrap_or_default());
    cmd.args(words).arg(name).arg(format!("{THERE} {what}"));
    cmd
}

/// what a command prints when it is given this to read
pub fn feed(cmd: &mut Command, input: Vec<u8>) -> Res<(bool, Vec<u8>)> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take();
    // on its own thread, or both sides could wait for the other to read
    let writer = std::thread::spawn(move || stdin.take().map(|mut f| f.write_all(&input)));
    let out = child.wait_with_output()?;
    let _ = writer.join();
    Ok((out.status.success(), out.stdout))
}

/// run one of our own commands on another machine. None if it can't be reached
fn ask<T: DeserializeOwned>(name: &str, what: &str, data: &impl Serialize, seconds: u32) -> Option<T> {
    let (ok, out) = feed(&mut ssh(name, what, Some(seconds), true), serde_json::to_vec(data).ok()?).ok()?;
    if ok { serde_json::from_slice(&out).ok() } else { None }
}

/// a cached answer that is still good
fn room_known(name: &str, fresh: f64, now: f64) -> bool {
    let seen = read_json::<Machine>(&rooms(&format!("{name}.json"))).ok().flatten();
    seen.is_some_and(|m| now - m.at < if m.down { fresh.max(30.0) } else { fresh })
}

/// asks the other machines what they can take, for everyone. clients only read the answers.
/// each client once asked for itself every second, and 900 processes froze a whole server
#[derive(Default)]
pub struct Asking(HashMap<String, (Child, File)>);

impl Asking {
    pub fn open(&self) -> bool {
        !self.0.is_empty()
    }

    pub fn tick(&mut self, cfg: &Config, repos: &BTreeSet<&str>) -> Res<()> {
        for name in cfg.machines.keys() {
            if let Some((child, answer)) = self.0.get_mut(name) {
                if child.try_wait()?.is_none() {
                    continue; // `timeout` ends it. until then nobody asks this machine again
                }
                let mut text = vec![];
                answer.rewind()?;
                answer.read_to_end(&mut text)?;
                let found = serde_json::from_slice(&text).unwrap_or(Machine { down: true, ..Default::default() }); // slow counts as no room
                write_json(&rooms(&format!("{name}.json")), &Machine { at: now(), ..found })?;
                self.0.remove(name);
            } else if !room_known(name, cfg.ask_every * if strained() { 3.0 } else { 1.0 }, now()) {
                let lock = File::create(rooms(&format!("{name}.lock")))?;
                if lock.try_lock().is_err() {
                    continue;
                }
                let answer =
                    OpenOptions::new().read(true).write(true).create(true).truncate(true).open(rooms(&format!("{name}.answer")))?;
                let what = ["_room"].into_iter().chain(repos.iter().copied().take(50)).collect::<Vec<_>>().join(" ");
                // ssh inherits the lock as its stderr, so there is one call per machine even if the lookout that made it is gone
                let child = ssh(name, &what, Some(10), false)
                    .stdin(Stdio::null())
                    .stdout(answer.try_clone()?)
                    .stderr(lock)
                    .process_group(0)
                    .spawn()?;
                self.0.insert(name.clone(), (child, answer));
            }
        }
        Ok(())
    }
}

/// this machine first, then every other one that answered lately
pub fn machines(jobs: &[Job], cfg: &Config, here: Machine, now: f64) -> Vec<Machine> {
    let mut found = vec![here];
    for (name, about) in &cfg.machines {
        let Ok(Some(mut m)) = read_json::<Machine>(&rooms(&format!("{name}.json"))) else { continue };
        if m.down || now - m.at > 45.0 {
            continue;
        }
        m.name = name.clone();
        m.speed = about.speed;
        // jobs on their way there are not in its answer yet
        for j in jobs.iter().filter(|j| j.is(State::Running) && j.machine.as_ref() == Some(name)) {
            if !j.there.as_ref().is_some_and(|t| m.ids.contains(t)) {
                m.left -= core_claim(j);
                m.spare -= memory_claim(j);
            }
        }
        found.push(m);
    }
    found
}

/// whether some machine hasn't been asked in a while
pub fn unasked(cfg: &Config, now: f64) -> bool {
    cfg.machines.keys().any(|name| !room_known(name, 45.0, now))
}

/// bytes a second to a machine. a slow spell counts for an hour, then `usual` does again
#[derive(Serialize, serde::Deserialize)]
struct Speed {
    speed: f64,
    #[serde(default)]
    usual: Option<f64>,
    #[serde(default)]
    at: f64,
}

pub fn speeds(cfg: &Config) -> HashMap<String, f64> {
    cfg.machines.keys().map(|n| (n.clone(), speed_of(n))).collect()
}

fn speed_of(name: &str) -> f64 {
    let known = read_json::<Speed>(&rooms(&format!("{name}.speed"))).ok().flatten();
    known.map_or(crate::plan::USUAL_SPEED, |s| if now() - s.at < 3600.0 { s.speed } else { s.usual.unwrap_or(s.speed) })
}

/// what a copy showed. the usual speed follows it, slowly when it was worse
fn learn_speed(name: &str, speed: f64) -> Res<()> {
    let path = rooms(&format!("{name}.speed"));
    let usual = read_json::<Speed>(&path).ok().flatten().map_or(speed, |s| s.usual.unwrap_or(s.speed));
    write_json(&path, &Speed { speed, usual: Some(if speed < usual { (usual + speed) / 2.0 } else { speed }), at: now() })
}

/// watches the connection of a running copy. only while bytes wait in it is the network what holds the copy up,
/// not a disk that is still being read
struct Meter {
    began: f64,
    /// the best rate so far, whatever held the copy up. the network can do that at least
    least: f64,
    last: Option<(f64, f64, bool)>,
    bytes: f64,
    seconds: f64,
}

impl Meter {
    /// (bytes given to ssh's connection, of those still waiting) of the ssh that rsync started
    fn look(rsync: u32) -> Option<(f64, f64)> {
        let ssh = fs::read_to_string(format!("/proc/{rsync}/task/{rsync}/children")).ok()?.split_whitespace().next()?.to_string();
        let io = fs::read_to_string(format!("/proc/{ssh}/io")).ok()?;
        let given: f64 = io.lines().find_map(|l| l.strip_prefix("wchar: "))?.parse().ok()?;
        let inodes: Vec<String> = fs::read_dir(format!("/proc/{ssh}/fd"))
            .ok()?
            .flatten()
            .filter_map(|f| Some(fs::read_link(f.path()).ok()?.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?.to_string()))
            .collect();
        let tables = ["tcp", "tcp6"].map(|t| fs::read_to_string(format!("/proc/{ssh}/net/{t}")).unwrap_or_default());
        let waiting = tables.iter().flat_map(|t| t.lines()).find_map(|l| {
            let words: Vec<&str> = l.split_whitespace().collect();
            inodes
                .iter()
                .any(|i| words.get(9) == Some(&i.as_str()))
                .then(|| u64::from_str_radix(words[4].split(':').next()?, 16).ok())
                .flatten()
        })?;
        Some((given, waiting as f64))
    }

    fn tick(&mut self, rsync: u32) {
        let Some((given, waiting)) = Self::look(rsync) else { return };
        let (through, full, at) = (given - waiting, waiting >= 65536.0, now());
        self.least = self.least.max(through / (at - self.began).max(1.0));
        if let Some((then, before, true)) = self.last.filter(|_| full) {
            self.bytes += through - before;
            self.seconds += at - then;
        }
        self.last = Some((at, through, full));
    }

    fn measured(&self) -> Option<f64> {
        (self.seconds >= 2.0).then(|| (self.bytes / self.seconds).max(1000.0))
    }

    fn speed(&self, known: f64) -> Option<f64> {
        self.measured().or(Some(self.least).filter(|x| *x > known))
    }
}

/// how rsync failed. 255 and the like say the connection did
#[derive(Debug)]
struct CopyFailed(i32);
const TOO_SLOW: i32 = -2;

/// returns the bytes sent. it learns the machine's speed on the way, and ends early once `give_up` says so
fn rsync(
    name: &str,
    args: &[String],
    input: Option<&[u8]>,
    squeeze: bool,
    give_up: &dyn Fn(Option<f64>) -> bool,
) -> Result<f64, CopyFailed> {
    let (mut total, sent) = (0.0, re(r"Total bytes sent: ([\d,.]+)"));
    for _ in 0..2 {
        // a file that vanishes mid copy gives 23 once
        let mut cmd = Command::new("nice");
        // by itself it compares times in whole seconds, and would miss a second edit that keeps a file's size
        cmd.args(["ionice", "-c3", "rsync", "-a", "--modify-window=-1", "--stats", "-e", &SSH[..if squeeze { 13 } else { 11 }].join(" ")])
            .args(args)
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|_| CopyFailed(-1))?;
        if let Some((mut to, data)) = child.stdin.take().zip(input) {
            let _ = to.write_all(data); // it reads the whole list before it says anything
        }
        let (mut meter, mut slow) = (Meter { began: now(), least: 0.0, last: None, bytes: 0.0, seconds: 0.0 }, false);
        while child.try_wait().is_ok_and(|x| x.is_none()) && !slow {
            sys::nap(1.0);
            meter.tick(child.id());
            slow = sys::stopped() || give_up(meter.measured());
        }
        if slow {
            let _ = child.kill();
        }
        let out = child.wait_with_output().map_err(|_| CopyFailed(-1))?;
        if let Some(speed) = meter.speed(speed_of(name)).filter(|_| slow || matches!(out.status.code(), Some(0 | 23 | 24))) {
            // a cut says nothing about speed
            let _ = learn_speed(name, speed);
        }
        if slow {
            return Err(CopyFailed(TOO_SLOW));
        }
        if let Some(m) = sent.captures(&String::from_utf8_lossy(&out.stdout)) {
            total += m[1].replace([',', '.'], "").parse::<f64>().unwrap_or(0.0);
        }
        match out.status.code() {
            Some(0 | 24) => return Ok(total),
            Some(23) => {}
            code => return Err(CopyFailed(code.unwrap_or(-1))),
        }
    }
    Err(CopyFailed(23))
}

/// whether this machine has room for the job after all
fn fits_here(job: &Job) -> Res<bool> {
    let jobs: Vec<Job> = look()?.into_iter().filter(|x| x.1.is_none()).map(|x| x.0).collect();
    let m = measure(&jobs, &config())?;
    Ok(m.busy.is_none() && m.quiet.is_none() && memory_claim(job) <= m.spare && core_claim(job) <= m.left)
}

enum Trouble {
    /// this job can't be prepared for another machine, whichever it is
    StayHome(String),
    Other(String),
}
impl From<Fail> for Trouble {
    fn from(e: Fail) -> Self {
        Trouble::Other(e.to_string())
    }
}
impl From<std::io::Error> for Trouble {
    fn from(e: std::io::Error) -> Self {
        Trouble::Other(e.to_string())
    }
}
fn because<T>(x: Option<T>, why: &str) -> Result<T, Trouble> {
    x.ok_or_else(|| Trouble::Other(why.into()))
}

struct Sent {
    folder: String,
    held_back: Vec<String>,
    copy: Copied,
}

fn send_files(job: &Job, t: &Travel, there: &str, name: &str, argv: &[String]) -> Result<Sent, Trouble> {
    let began = now();
    let root = &t.root;
    let ToSend { files, held_back, asked } = files_to_send(root, &t.send).map_err(|e| Trouble::StayHome(e.to_string()))?;
    let modules = modules_in(root, &files);
    if let Some(link) = strange_link(root, &modules)? {
        return Err(Trouble::StayHome(format!("{link} is a link to a folder outside this repository")));
    }
    let install = install_id(root, &modules)?;
    // one install goes over once. jobs that come while it does wait here, then get a clone of it
    let turn = File::create(rooms(&format!("{name}.{}.copy", install.as_ref().unwrap_or(&job.id))))?;
    turn.lock()?;
    let cargo = t.needs.iter().any(|x| x == "cargo");
    let mut order = Order {
        repo: job.repo.clone().unwrap_or_default(),
        job: there.into(),
        files,
        asked,
        modules,
        install,
        cargo,
        bring: t.bring.clone(),
        ..Default::default()
    };
    let slot: SlotGiven = because(ask(name, "_slot", &order, 300), "it gave no folder to work in")?;
    let to = format!("{name}:{}/", slot.path);
    // a copy that takes twice what was planned, or meets a network half as fast, is given up once this machine could run the job itself
    let (cost, planned) = (copy_cost(job, &slot.kind, &History::load()), speed_of(name));
    let patience = 2.0 * (cost.fixed + cost.bytes / planned) + 10.0;
    let looked = std::cell::Cell::new((began, false));
    let give_up = |speed: Option<f64>| {
        let (last, fitted) = looked.get();
        let patience = if speed.is_some_and(|s| s < planned / 2.0) { 10.0 } else { patience };
        if now() - began < patience || now() - last < 5.0 {
            return false;
        }
        let fits = fits_here(job).unwrap_or(false);
        looked.set((now(), fits));
        fits && fitted
    };
    let failed = |what: &str| {
        let what = what.to_string();
        move |e: CopyFailed| Trouble::Other(if e.0 == TOO_SLOW { "the copy was too slow and there is room here now".into() } else { what })
    };
    let words = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<String>>();
    // rsync takes a line that starts with # or ; for a comment
    let list: String = order.files.iter().map(|f| format!("./{f}\0")).collect();
    let mut how = words(if cargo { &["--no-times", "--checksum"] } else { &[] });
    how.extend(words(&["--from0", "--files-from=-", &format!("{root}/"), &to]));
    let mut sent = rsync(name, &how, Some(list.as_bytes()), true, &give_up).map_err(failed("copying the files failed"))?;
    // before the install goes over, which can be gigabytes. an older version there gives no answer, and then it just tries
    order.sub = t.sub.clone();
    order.starts = starts_in(argv, &t.needs);
    if !order.starts.is_empty() {
        match ask::<Broken>(name, "_usable", &order, 200) {
            Some(Broken { broken: Some(bad) }) => return Err(Trouble::Other(format!("where {bad}"))),
            None if cargo => return Err(Trouble::Other("its tools could not be checked".into())), // nor which files are new to cargo
            _ => {}
        }
    }
    if sys::stopped() {
        // a cancel ends the check without an answer, like an older version does
        return Err(Trouble::Other("cancelled".into()));
    }
    if !order.modules.is_empty() && slot.kind != "same" {
        // it fills in what it can by itself. what counts is the copy after that, which looks at every file and
        // makes them equal to the ones here, so a poor guess costs time but never changes what a job sees
        let slow = speed_of(name) < 60.0 * MB as f64;
        let top = Path::new(root);
        order.manager = if top.join("node_modules/.pnpm").is_dir() { "pnpm" } else { "npm" }.into();
        let filled = slot.kind == "change" || ask::<Said>(name, "_fetch", &order, 400).is_some_and(|s| s.ok);
        let skip = words(&["--delete", "--copy-unsafe-links", "--from0", "--exclude-from=-"]);
        let (linked, plain): (Vec<&String>, Vec<&String>) = order.modules.iter().partition(|m| top.join(m).is_symlink());
        let mut copies = vec![];
        if !plain.is_empty() {
            let mut a = skip.clone();
            a.push("--relative".into());
            a.extend(plain.iter().map(|m| format!("{root}/./{m}")));
            a.push(to.clone());
            copies.push((a, plain));
        }
        for m in linked {
            // worktrees often share one install through a link
            let mut a = skip.clone();
            a.extend(["--mkpath".into(), format!("{root}/{m}/"), format!("{to}{m}/")]);
            copies.push((a, vec![m]));
        }
        let one = File::create(rooms("install.copy"))?; // reading a whole install is hard on the disk, so one at a time
        one.lock()?;
        for (a, modules) in copies {
            let mut out = vec![];
            for m in modules {
                match leave_out(root, m, &CACHES)? {
                    Ok(more) => out.extend(more),
                    Err(link) => return Err(Trouble::StayHome(format!("{link} is a link to a folder outside this repository"))),
                }
            }
            sent += rsync(name, &a, Some(out.join("\0").as_bytes()), slow || filled, &give_up)
                .map_err(failed("copying node_modules failed"))?;
        }
        because(ask::<Said>(name, "_installed", &order, 60), "copying node_modules failed")?;
    }
    let copy = Copied { kind: slot.kind, bytes: sent, speed: speed_of(name), took: ((now() - began) * 10.0).round() / 10.0 };
    Ok(Sent { folder: slot.path, held_back, copy })
}

/// waits for a connection to end, and ends it when the job is stopped
fn stay_with(mut child: Child) -> Res<()> {
    while child.try_wait()?.is_none() {
        if sys::stopped() {
            child.kill()?;
        }
        sys::nap(1.0);
    }
    Ok(())
}

/// the runner's counterpart for a job on another machine. leaves the same files behind
pub fn remote(d: &Path, argv: &[OsString]) -> Res<i32> {
    sys::catch_stops(); // systemd signals ssh and rsync as well, so nothing here waits for long
    keep_room(d)?;
    write_json(&d.join("started.json"), &serde_json::json!({"at": now()}))?;
    let gone = || Fail::Other("the job has no record".into());
    let job: Job = read_json(&d.join("job.json"))?.ok_or_else(gone)?;
    let (Some(name), Some(there), Some(t)) = (&job.machine, &job.there, &job.travel) else { return Err(gone()) };
    let mut ordered = false;
    let no_start = |detail: String, stay| JobResult { detail: Some(detail), stay, ..ended(OWN_FAILURE, "no start") };
    let mut result = if job.cancel {
        stopped_result(d, "stopped")
    } else {
        match away(d, &job, t, there, name, argv, &mut ordered) {
            Ok(r) => r,
            Err(Trouble::StayHome(why)) => no_start(why, true),
            // once the order is out, trouble on this side says nothing about whether the command ran
            Err(Trouble::Other(why)) if ordered => JobResult { detail: Some(why), ..ended(OWN_FAILURE, "machine lost") },
            Err(Trouble::Other(why)) => no_start(why, false),
        }
    };
    if sys::stopped() || job.cancel {
        let confirmed = || ask::<Said>(name, &format!("_stop {there}"), &(), 10).is_some_and(|s| s.stopped);
        let sure = !ordered || (0..3).any(|_| confirmed());
        let stop = stopped_result(d, "stopped");
        result = JobResult { unconfirmed: !sure, detail: stop.detail.clone().or_else(sys::stopped_by), ..stop };
    }
    if result.why != "machine lost" && !result.unconfirmed {
        // else it may still be using its folder
        ask::<Said>(name, &format!("_release {} {there}", job.repo.as_deref().unwrap_or("")), &(), 60);
    }
    result.ended = now();
    write_result(d, &result)?;
    Ok(0)
}

/// the job's folder there in place of the one here, in every argument that names it
fn moved(text: &str, root: &str, folder: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(i) = rest.find(root) {
        let after = &rest[i + root.len()..];
        let whole = !after.starts_with(|c: char| c.is_alphanumeric() || "_.-".contains(c));
        out += &rest[..i];
        out += if whole { folder } else { root };
        rest = after;
    }
    out + rest
}

fn away(d: &Path, job: &Job, t: &Travel, there: &str, name: &str, argv: &[OsString], ordered: &mut bool) -> Result<JobResult, Trouble> {
    let argv = argv.iter().map(|x| text(x)).collect::<Res<Vec<_>>>()?;
    let sent = send_files(job, t, there, name, &argv)?;
    File::create(d.join("sent"))?; // makes room for the next copy
    let tracked = Command::new("git").args(["-C", &t.root, "ls-files", "-z"]).output()?.stdout;
    let names = PASSED_ON.iter().map(|x| x.to_string()).chain(t.env.iter().cloned());
    let order = GuestJob {
        label: job.label.clone(),
        priority: job.priority,
        cores: job.cores,
        mem: job.mem,
        expect: job.expect,
        need: job.need,
        busy: job.busy,
        est: job.est,
        repo: job.repo.clone(),
        id: there.into(),
        argv: argv.iter().map(|x| moved(x, &t.root, &sent.folder)).collect(),
        cwd: format!("{}/{}", sent.folder, t.sub),
        folder: sent.folder.clone(),
        root: t.root.clone(),
        tracked: String::from_utf8_lossy(&tracked).into(),
        env: names.filter_map(|k| Some((k.clone(), std::env::var(&k).ok()?))).collect(),
    };
    let stopped = || Ok(ended(143, "stopped"));
    if sys::stopped() {
        return stopped();
    }
    // ssh writes straight into this job's output files, so their size is how far we got
    let line = format!("{}\n", serde_json::to_string(&order).map_err(Fail::from)?);
    let mut link = ssh(name, "_guest", None, false).stdin(Stdio::piped()).spawn()?;
    *ordered = true;
    if let Some(mut to) = link.stdin.take() {
        let _ = to.write_all(line.as_bytes());
    }
    stay_with(link)?;
    let mut last_heard = now();
    let mut result = loop {
        if sys::stopped() {
            return stopped();
        }
        // ssh's own exit code can't be told from the command's, so ask for the result
        match ask::<Said>(name, &format!("_result {there}"), &(), 60) {
            Some(Said { known: true, result, .. }) => {
                // an older version there may not know a job that can still start
                last_heard = now();
                if let Some(r) = result {
                    break r;
                }
                let have = |f: &str| fs::metadata(d.join(f)).map(|m| m.len());
                let what = format!("_attach {there} {} {}", have("stdout")?, have("stderr")?);
                stay_with(ssh(name, &what, None, false).stdin(Stdio::null()).spawn()?)?;
            }
            _ if now() - last_heard > config().lost_after => return Ok(ended(OWN_FAILURE, "machine lost")),
            _ => sys::nap(5.0),
        }
    };
    let no_start = |why: &str| JobResult { detail: Some(why.into()), ..ended(OWN_FAILURE, "no start") };
    match result.why.as_str() {
        "no room" => return Ok(no_start("it had no room after all")),
        "not run" | "cancelled" => return Ok(no_start("it could not start there")),
        "lost" | "abandoned" => return Ok(ended(OWN_FAILURE, "machine lost")), // it restarted, or its service manager went away
        _ => {}
    }
    result.copy = Some(sent.copy);
    result.held_back = sent.held_back.into_iter().take(5).collect();
    // its files stay there until they are here, so a lost connection only means another try
    let fetch = |p: &&String| {
        let (mut last_heard, mut tries) = (now(), 0);
        loop {
            match rsync(name, &["--relative".into(), format!("{name}:{}/./{p}", sent.folder), format!("{}/", t.root)], None, true, &|_| {
                false
            }) {
                Ok(_) => return false,
                Err(CopyFailed(23 | -1)) => return true,
                Err(_) if sys::stopped() || tries == 5 || now() - last_heard > config().lost_after => return true,
                Err(_) => sys::nap(5.0),
            }
            if ask::<Said>(name, &format!("_result {there}"), &(), 60).is_some() {
                (last_heard, tries) = (now(), tries + 1);
            }
        }
    };
    result.missing = t.bring.iter().filter(fetch).cloned().collect();
    if !result.missing.is_empty() && result.exit == 0 {
        result.exit = OWN_FAILURE;
    }
    Ok(result)
}
