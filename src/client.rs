//! `stevedore run` from start to end: queue, wait, launch, follow, report
use crate::away::{self, Asking};
use crate::machine::*;
use crate::plan::{Copies, Plan, plan};
use crate::state::*;
use crate::sys;
use crate::travel::{self, Asked, Repo, TOOLS};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// nothing but trouble for so many seconds, and a waiting command is dropped, loudly
const GIVE_UP: f64 = 600.0;

#[derive(Default)]
pub struct Run {
    pub priority: Priority,
    pub cores: f64,
    pub mem: Option<u64>,
    pub label: Option<String>,
    pub expect: Option<f64>,
    pub keep: bool,
    pub now: bool,
    pub anywhere: bool,
    pub repeatable: bool,
    pub bring: Vec<String>,
    pub send: Vec<String>,
    pub pass_on: Vec<String>,
    pub needs: Vec<String>,
    pub command: Vec<OsString>,
    /// what a job from another machine gets on top of our own environment
    pub env: BTreeMap<String, String>,
}

/// what a job changes before it goes in again
pub enum Again {
    StayHere,
    Avoid(String),
}

/// a queue that doesn't work never means running without limits. that once took a server from load 80 to 200
pub fn not_run(reason: impl std::fmt::Display, job: Option<&Job>) -> i32 {
    if let Some(job) = job {
        let _ = locked().and_then(|_lock| finish(job, ended(OWN_FAILURE, "not run")));
    }
    say("*".repeat(60));
    say("YOUR COMMAND DID NOT RUN");
    say(reason);
    say("submit it again. if it keeps happening, tell whoever looks after this machine. please don't run it without the queue");
    say("*".repeat(60));
    OWN_FAILURE
}

pub fn systemctl(args: &[&str]) {
    let _ = Command::new("systemctl").arg("--user").args(args).env("XDG_RUNTIME_DIR", runtime_dir()).stderr(Stdio::null()).status();
}

pub fn stop_scope(id: &str) {
    systemctl(&["--no-block", "stop", &scope(id)]);
}

pub fn my_cgroup() -> Option<PathBuf> {
    // a legacy controller can come before the cgroup v2 entry
    let text = fs::read_to_string("/proc/self/cgroup").ok()?;
    Some(Path::new("/sys/fs/cgroup").join(text.lines().find_map(|l| l.strip_prefix("0::/"))?))
}

/// puts this client under the queue's own hard limits, or ends here
pub fn enter_slice() {
    if let Err(why) = try_slice() {
        say("YOUR COMMAND DID NOT RUN");
        say(why);
        std::process::exit(OWN_FAILURE);
    }
}

/// for whoever only reads a job's output. trouble with the queue changes nothing for the job
pub fn join_slice(id: &str) {
    if let Err(why) = try_slice()
        && !HOME.join("off").exists()
    {
        say(format!("can't follow {id} now, which changes nothing for the job itself. {why}"));
        std::process::exit(OWN_FAILURE);
    }
}

const UNITS: [(&str, &str); 3] = [
    (JOBS, include_str!("../systemd/app-jobq.slice")),
    (WORK, include_str!("../systemd/app-stevedore-work.slice")),
    (OWN, include_str!("../systemd/app-stevedore.slice")),
];

/// the limits are systemd's to enforce, so it has to know them. the queue's own comes last and says the rest are there
fn install_units() -> std::io::Result<()> {
    let base = std::env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()).map_or_else(|| USER.join(".config"), PathBuf::from);
    let folder = base.join("systemd/user");
    if folder.join(OWN).exists() {
        return Ok(());
    }
    fs::create_dir_all(&folder)?;
    for (name, text) in UNITS {
        let new = folder.join(format!(".{name}.{}", std::process::id()));
        fs::write(&new, text)?;
        fs::rename(new, folder.join(name))?;
    }
    systemctl(&["daemon-reload"]);
    Ok(())
}

fn try_slice() -> Result<(), String> {
    if HOME.join("off").exists() {
        return Err("the queue is switched off. please don't run it without the queue".into());
    }
    if open_state().is_err() && !HOME.is_dir() {
        return Err("no folder for the queue's state".into());
    }
    if number(&own_slice().join("pids.current"), "").is_some_and(|n| n > 200.0) {
        return Err("too many jobs are waiting already".into());
    }
    install_units().map_err(|e| format!("its limits could not be given to systemd: {e}"))?;
    let me = std::process::id().to_string();
    let unit = format!("stevedore-client-{me}-{:x}.scope", (now() * 1e6) as u64);
    let _ = Command::new("timeout")
        .args([
            "-k",
            "2",
            "60",
            "busctl",
            "--user",
            "--quiet",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &unit,
            "fail",
            "3",
            "PIDs",
            "au",
            "1",
            &me,
            "Slice",
            "s",
            OWN,
            "CollectMode",
            "s",
            "inactive-or-failed",
            "0",
        ])
        .env("XDG_RUNTIME_DIR", runtime_dir())
        .stderr(Stdio::null())
        .status();
    for _ in 0..1000 {
        if my_cgroup().is_some_and(|c| c.starts_with(own_slice()) && c.ends_with(&unit)) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5)); // systemd moves us a moment later
    }
    Err("systemd did not put it under the queue's limits".into())
}

/// arguments can hold secrets, so only the subcommand of well known build tools is kept
fn label_for(command: &[OsString]) -> String {
    let program = Path::new(&command[0]).file_name().unwrap_or(&command[0]).to_string_lossy().into_owned();
    let known = ["cargo", "go", "npm", "pnpm", "yarn", "bun", "uv", "docker", "gradle", "mvn", "dotnet"].contains(&program.as_str());
    let plain = |s: &&str| {
        s.len() <= 21
            && s.starts_with(|c: char| c.is_ascii_lowercase())
            && s.chars().all(|c| c.is_ascii_lowercase() || c == ':' || c == '-')
    };
    match command.get(1).and_then(|s| s.to_str()).filter(plain) {
        Some(sub) if known => format!("{program} {sub}"),
        _ => program,
    }
}

fn entry_for(a: &Run) -> Res<Job> {
    let cfg = config();
    let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
    let git = Repo::here();
    let (root, shared) = git.as_ref().map_or((&cwd, &cwd), |r| (&r.root, &r.shared));
    let sub = Path::new(&cwd).strip_prefix(root).ok().and_then(|p| p.to_str()).filter(|s| !s.is_empty()).unwrap_or(".").to_string();
    let label = a.label.clone().unwrap_or_else(|| label_for(&a.command));
    let repo = keyed(&[shared.as_bytes()])?;
    let mut parts = vec![repo.as_bytes(), sub.as_bytes(), label.as_bytes()];
    parts.extend(a.command.iter().map(|x| x.as_encoded_bytes()));
    let key = keyed(&parts)?;
    let known = History::load();
    let runs: Vec<crate::state::Run> = known.get(&key).unwrap_or_default();
    let total = memory().total;
    let most = (total - cfg.reserve).min(cfg.pool.filter(|p| *p > 0.0).unwrap_or(total)).max(0.0);
    let mem = a.mem.unwrap_or_else(|| {
        let learnt = if runs.is_empty() { 0 } else { estimate(&runs, a.cores, 1 << 60).0 };
        (2 * GB).min(most as u64).max(learnt * 3 / 2)
    });
    if mem as f64 > most || mem == 0 {
        say("YOUR COMMAND DID NOT RUN");
        return Err(Fail::Exit(format!(
            "{} of memory can never fit here, the most is {}. this machine has {}, and reserve and pool in {} say what of it jobs may use",
            show_size(mem as f64),
            show_size(most),
            show_size(total),
            HOME.join("config.json").display()
        )));
    }
    let (mut need, mut busy, est) = estimate(&runs, a.cores, mem);
    if runs.is_empty() {
        (need, busy) = first_guess(&known, a.cores, mem, a.mem.is_some());
    }
    let mut goes = None;
    // builds are left out of that list, because what they write would stay behind without --bring
    let unasked = !a.anywhere && !a.repeatable && !cfg.machines.is_empty() && !cfg.leave_unasked.is_empty() && {
        let command: Vec<String> = a.command.iter().map(|x| x.to_string_lossy().into_owned()).collect();
        git.as_ref().is_some_and(|g| g.lists(&cfg.leave_unasked, &command)) && travel::set_for_this().is_none()
    };
    if a.anywhere || a.repeatable || unasked {
        let asked = Asked { command: &a.command, env: &a.pass_on, bring: &a.bring, send: &a.send };
        match travel::cannot_travel(&asked, git.as_ref(), cfg.may_leave.as_ref()) {
            Some(why) if !unasked => say(format!("it can only run on this machine: {why}")),
            Some(_) => {}
            None => goes = Some(Travel { repeatable: a.repeatable || unasked, ..travel_for(a, root, &sub)? }),
        }
    }
    let pid = std::process::id();
    Ok(Job {
        label,
        priority: a.priority,
        cores: a.cores,
        mem,
        expect: a.expect,
        need: Some(need),
        busy: Some(busy),
        est,
        key: Some(key),
        repo: Some(repo),
        cwd,
        owner: me(),
        pid,
        pid_start: start_ticks(pid).unwrap_or(0),
        submitted: now(),
        travel: goes,
        ..Default::default()
    })
}

fn travel_for(a: &Run, root: &str, sub: &str) -> Res<Travel> {
    let line = a.command.iter().map(|x| x.to_string_lossy()).collect::<Vec<_>>().join(" ");
    let words = line.split(|c: char| c.is_whitespace() || ";&|(/)".contains(c));
    // a word that a / follows is a folder, not a program
    let named = |w: &&str| TOOLS.contains(w) && line.match_indices(*w).any(|(i, _)| !line[i + w.len()..].starts_with('/'));
    let needs: BTreeSet<String> = words.filter(named).map(String::from).chain(a.needs.iter().cloned()).collect();
    let files = travel::files_to_send(root, &[]).map(|x| x.files).unwrap_or_default(); // sending says what is wrong with them
    let from_top = |all: &[String]| all.iter().map(|p| travel::inside(p, root)).collect();
    Ok(Travel {
        anywhere: true,
        repeatable: false,
        root: root.into(),
        sub: sub.into(),
        env: a.pass_on.clone(),
        needs: needs.into_iter().collect(),
        install: travel::install_id(root, &travel::modules_in(root, &files))?,
        bring: from_top(&a.bring),
        send: from_top(&a.send),
    })
}

pub fn submit(a: &Run) -> i32 {
    let inside = |name| std::env::var_os(name).is_some_and(|x| !x.is_empty());
    if inside("JOBQ_ID") || inside("STEVEDORE_ID") {
        // already inside a job. queueing again could wait forever on our own claim
        let e = Command::new(&a.command[0]).args(&a.command[1..]).exec();
        say(format!("{}: {e}", a.command[0].to_string_lossy()));
        return if e.kind() == ErrorKind::NotFound { 127 } else { 126 };
    }
    enter_slice();
    match open_state().and_then(|()| entry_for(a)) {
        Ok(entry) => through(entry, a),
        Err(Fail::Exit(why)) => {
            say(why);
            OWN_FAILURE
        }
        Err(e) => not_run(format!("it could not be queued: {e}"), None),
    }
}

/// take a job through the queue, and in again if another machine let it down
pub fn through(mut entry: Job, a: &Run) -> i32 {
    loop {
        let job = match enqueue(entry) {
            Ok(job) => job,
            Err(e) => return not_run(format!("it could not be queued: {e}"), None),
        };
        let (code, again) = Client::new(job.clone(), a).attempt();
        entry = Job { id: String::new(), ..job };
        match again {
            None => {
                crate::show::clean_up();
                return code;
            }
            Some(Again::Avoid(name)) => entry.avoid.push(name),
            Some(Again::StayHere) => entry.travel = entry.travel.map(|t| Travel { anywhere: false, ..t }),
        }
    }
}

/// mkdir decides who gets an id, so submitting never needs the lock. jobs move from live to done, so done is looked at last
pub fn claim(id: &str) -> Res<bool> {
    match fs::create_dir(live(id)) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(false),
        x => x?,
    }
    if done(id).exists() {
        fs::remove_dir(live(id))?;
        return Ok(false);
    }
    Ok(true)
}

pub fn enqueue(mut job: Job) -> Res<Job> {
    open_state()?;
    if job.id.is_empty() {
        job.id = random_hex(3)?;
        while !claim(&job.id)? {
            job.id = random_hex(3)?;
        }
    } else if !claim(&job.id)? {
        return Err(Fail::Other("that id is taken".into()));
    }
    let written = sys::make_fifo(&live(&job.id).join("wake")).map_err(Fail::from).and_then(|()| save(&job));
    if written.is_err() {
        let _ = fs::remove_dir_all(live(&job.id)); // nobody would ever file a folder without a job in it
    }
    written.map(|()| job)
}

pub fn decide(jobs: &[Job], cfg: &Config) -> Res<Plan> {
    Ok(decide_with(jobs, cfg, measure(jobs, cfg)?, now()))
}

/// the same for a given moment and state of this machine
pub fn decide_with(jobs: &[Job], cfg: &Config, here: Machine, now: f64) -> Plan {
    // past copies only matter when there is somewhere to go
    let goes = !cfg.machines.is_empty() && jobs.iter().any(|j| j.is(State::Queued) && j.anywhere());
    let known = if goes { History::load() } else { History::default() };
    let mut out = plan(jobs, cfg, away::machines(jobs, cfg, here, now), &Copies { known: &known, speeds: &away::speeds(cfg) }, now);
    if goes && away::unasked(cfg, now) {
        // a few seconds of patience, or it would never go to a machine nobody asked lately
        let early = |id: &str| jobs.iter().any(|j| j.id == id && j.anywhere() && now - j.submitted < 6.0);
        let (wait, start) = out.start.into_iter().partition(|x| early(&x.0));
        out.start = start;
        out.why.extend(wait.into_iter().map(|x| (x.0, "asking the other machines".to_string())));
    }
    out
}

enum Turn {
    Started,
    Cancelled,
    /// why everyone waits, and who may start
    Waiting(Plan),
}

pub struct Client<'a> {
    job: Job,
    a: &'a Run,
    /// filled the moment the process exists
    child: Option<Child>,
    /// used while we are the lookout
    asking: Asking,
}

impl Client<'_> {
    pub fn new(job: Job, a: &Run) -> Client<'_> {
        Client { job, a, child: None, asking: Asking::default() }
    }

    /// returns the exit code, and what to change if it should go in again
    pub fn attempt(mut self) -> (i32, Option<Again>) {
        sys::catch_stops();
        match self.wait_and_run() {
            Ok(x) => x,
            Err(Fail::Cancelled) => (self.cancelled(), None),
            Err(Fail::Exit(why)) => {
                say(why);
                (OWN_FAILURE, None)
            }
            Err(e) => (not_run(e, Some(&self.job)), None),
        }
    }

    fn wait_and_run(&mut self) -> Res<(i32, Option<Again>)> {
        let id = self.job.id.clone();
        for go in 1.. {
            if let Some(code) = self.wait_for_turn()? {
                return Ok((code, None));
            }
            if sys::stopped() {
                return Err(Fail::Cancelled);
            }
            let begun = || job_file(&id, "started.json").is_some();
            let mut status = None;
            while status.is_none() && !begun() {
                sys::nap(0.01);
                status = self.child.as_mut().map(|c| c.try_wait()).transpose()?.flatten();
            }
            if begun() {
                break;
            }
            if status.is_some_and(|s| s.signal().is_some()) {
                settle(&id, "stopped");
                say(format!("{id} was stopped before it began"));
                return Ok((143, None));
            }
            let mut detail = String::new();
            if let Some(mut f) = job_file(&id, "stderr") {
                f.read_to_string(&mut detail)?;
            }
            let detail = detail.trim();
            if go == 3 {
                return Ok((not_run(format!("systemd refused to start it three times: {detail}"), Some(&self.job)), None));
            }
            say(format!("{id} back in line, systemd did not start it: {detail}"));
            self.child = None;
            sys::nap(5.0);
            let _lock = locked()?;
            save(&self.job)?;
        }
        let job = follow(&id, [0, 0])?;
        if let Some(child) = &mut self.child {
            wait_child(child, 2.0); // so the claim is free by the time we return
        }
        tidy();
        Ok(outcome_of(&job))
    }

    /// Ctrl-C, or nobody reads our output any more, as in `stevedore run ... | head`
    fn cancelled(&mut self) -> i32 {
        let by = sys::stopped_by().unwrap_or_else(|| "nothing reads its output any more, as after `| head` or a closed session".into());
        sys::ignore_stops();
        let id = &self.job.id;
        let Some(child) = &mut self.child else {
            let result = JobResult { detail: Some(by.clone()), ..ended(143, "cancelled") };
            let _ = locked().and_then(|_lock| if live(id).exists() { finish(&self.job, result) } else { Ok(()) });
            say(format!("{id} cancelled while waiting: {by}"));
            return 143;
        };
        if self.a.keep {
            say(format!("{id} is still running. get the result with: stevedore wait {id}"));
            return 143;
        }
        blame(&live(id), &by);
        say(format!("{id} cancelled, stopping it: {by}"));
        // the scope may not exist yet when the cancel lands, so ask until the process is gone
        for _ in 0..24 {
            stop_scope(id);
            if wait_child(child, 0.5) {
                settle(id, "cancelled");
                break;
            }
        }
        if result_of(id).ok().flatten().is_none_or(|r| r.unconfirmed) {
            say(format!("nothing has confirmed that it stopped. see: stevedore wait {id}"));
        }
        143
    }

    /// returns an exit code if it will not start. one waiting client at a time is the lookout, which looks
    /// every few seconds for all of them. the others sleep until it wakes them
    fn wait_for_turn(&mut self) -> Res<Option<i32>> {
        let post = OpenOptions::new().append(true).create(true).open(HOME.join("lookout"))?;
        let mut lookout = false;
        let out = self.wait_at(&post, &mut lookout);
        drop(post);
        relieve(&self.job.id); // also if we were rung to be the lookout just as our own turn came
        out
    }

    fn wait_at(&mut self, post: &File, lookout: &mut bool) -> Res<Option<i32>> {
        let id = self.job.id.clone();
        let folder = live(&id);
        let gone = || {
            say(format!("{id} was cancelled while waiting"));
            Ok(Some(143))
        };
        if let Err(e) = sys::make_fifo(&folder.join("wake")) {
            // it is there, unless systemd refused the job and it is back in line
            if e.kind() == ErrorKind::NotFound {
                return gone();
            }
        }
        let open = |p: PathBuf| OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(p);
        let (bell, wake) = (open(HOME.join("bell"))?, open(folder.join("wake"))?);
        let (mut said, mut trouble_since, mut trouble_said) = (false, None, 0.0);
        ring(&HOME.join("bell")); // somebody new to place
        loop {
            *lookout = *lookout || post.try_lock().is_ok();
            let plan = match self.take_turn(*lookout) {
                Err(Fail::Cancelled) => return Err(Fail::Cancelled),
                Err(Fail::SwitchedOff) => return Ok(Some(not_run(Fail::SwitchedOff, Some(&self.job)))),
                Err(_) if self.child.is_some() => return Ok(None),
                Err(e) => {
                    let since = *trouble_since.get_or_insert(now());
                    if now() - since > GIVE_UP {
                        return Ok(Some(not_run(
                            format!("the queue has been in trouble for {}: {e}", show_time(GIVE_UP)),
                            Some(&self.job),
                        )));
                    }
                    if now() - trouble_said > 60.0 {
                        say(format!("{id} still waiting, the queue is slow or in trouble: {e}"));
                        trouble_said = now();
                    }
                    sys::nap(2.0);
                    if sys::stopped() {
                        return Err(Fail::Cancelled);
                    }
                    continue;
                }
                Ok(Turn::Cancelled) => return gone(),
                Ok(Turn::Started) => return Ok(None),
                Ok(Turn::Waiting(plan)) => plan,
            };
            trouble_since = None;
            if let Some(place) = plan.why.iter().position(|x| x.0 == id).filter(|_| !said) {
                say(format!("{id} waiting, {} of {} in line: {}. see stevedore status", place + 1, plan.why.len(), plan.why[place].1));
                if !self.job.anywhere() && !config().machines.is_empty() {
                    say("if it doesn't need this machine's services or secrets, --anywhere lets it start on another one");
                }
                said = true;
            }
            if self.job.guest && now() - self.job.submitted > 30.0 {
                // only guests give up, so the machine that sent it can choose again
                let _lock = locked()?;
                finish(&self.job, ended(OWN_FAILURE, "no room"))?;
                return Ok(Some(OWN_FAILURE));
            }
            drop(plan);
            if *lookout || self.job.guest {
                let stalled = pressure("memory", "full", 10) > config().max_memory_stall;
                let pause = if stalled {
                    30
                } else if strained() {
                    10
                } else {
                    3
                };
                let pause = Duration::from_secs(if self.asking.open() { 1 } else { pause });
                let ready = if *lookout { sys::wait([&bell, &wake], pause) } else { [false, sys::wait([&wake], pause)[0]] };
                if ready[0] {
                    drain(&bell);
                }
                drain(&wake);
                if ready != [false, false] {
                    sys::nap(if strained() { 2.0 } else { 0.05 }); // a burst of news is one look
                }
            } else {
                sys::give_back();
                *lookout = doze(&wake, post);
            }
            if sys::stopped() {
                return Err(Fail::Cancelled);
            }
        }
    }

    fn take_turn(&mut self, lookout: bool) -> Res<Turn> {
        let id = self.job.id.clone();
        if result_of(&id)?.is_some() || forgotten(&id) {
            return Ok(Turn::Cancelled);
        }
        // looking is free. the lock is only for starting a job or filing one that is over
        let found = look()?;
        let over = found.iter().any(|x| x.1.is_some());
        let jobs: Vec<Job> = found.into_iter().filter(|x| x.1.is_none()).map(|x| x.0).collect();
        let plan = decide(&jobs, &config())?;
        if !self.a.now && plan.machine_for(&id).is_none() && !over {
            if lookout {
                look_out(&plan, &id)?;
                let away: BTreeSet<&str> =
                    jobs.iter().filter(|j| j.is(State::Queued) && j.anywhere()).filter_map(|j| j.repo.as_deref()).collect();
                if !away.is_empty() {
                    self.asking.tick(&config(), &away)?;
                }
            }
            return Ok(Turn::Waiting(plan));
        }
        let _lock = locked()?;
        let jobs = sweep()?;
        let Some(mut mine) = jobs.iter().find(|j| j.id == id).cloned() else { return Ok(Turn::Cancelled) };
        let plan = decide(&jobs, &config())?;
        if !self.a.now && plan.machine_for(&id).is_none() {
            return Ok(Turn::Waiting(plan));
        }
        if sys::stopped() {
            return Err(Fail::Cancelled);
        }
        // from here a signal is only looked at once the job is on its way, or we would lose track of it
        mine.state = State::Running;
        mine.started = Some(now());
        mine.jumped = self.a.now;
        if let Some(name) = plan.machine_for(&id).filter(|n| !n.is_empty()) {
            mine.machine = Some(name.into());
            mine.there = Some(random_hex(3)?);
            mine.speed = config().machines.get(name).map(|m| m.speed);
        }
        match save(&mine).and_then(|()| launch(&mine, self.a)) {
            Ok(child) => {
                say_started(&mine, self.a.now);
                self.child = Some(child);
            }
            Err(e) => {
                save(&self.job)?;
                return Err(e);
            }
        }
        let _ = fs::remove_file(live(&id).join("wake"));
        Ok(Turn::Started)
    }
}

fn say_started(job: &Job, jumped: bool) {
    if jumped {
        say("--now: started without waiting for room");
    }
    let on = job.machine.as_ref().map_or(String::new(), |m| format!(" on {m}"));
    say(format!("{} started{on}, {} cores and {}", job.id, crate::plan::short(job.cores, 6), show_size(job.mem as f64)));
}

/// wake those who may start. they look for themselves
fn look_out(plan: &Plan, me: &str) -> Res<()> {
    let beat = HOME.join("beat.new");
    fs::write(&beat, format!("{}\n", now() as u64))?;
    fs::rename(beat, HOME.join("beat"))?;
    for (id, _) in plan.start.iter().filter(|x| x.0 != me).take(4) {
        ring(&live(id).join("wake"));
    }
    Ok(())
}

pub fn drain(mut f: &File) {
    let mut old = [0; 4096];
    while f.read(&mut old).is_ok_and(|n| n == old.len()) {}
}

/// sleep until the lookout rings. returns whether we are the lookout now.
/// if nobody rang and the lookout is gone, one of us takes over, and we ask less eagerly each time
fn doze(wake: &File, post: &File) -> bool {
    let mut patience = 20.0 + (now() * 1e6 % 40.0).floor();
    loop {
        if sys::wait([wake], Duration::from_secs_f64(patience))[0] || sys::stopped() {
            drain(wake);
            return false;
        }
        let beat = fs::read_to_string(HOME.join("beat")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0.0);
        if now() - beat > patience {
            if post.try_lock().is_ok() {
                return true;
            }
            patience = (patience * 2.0).min(480.0);
        }
    }
}

fn wait_child(child: &mut Child, seconds: f64) -> bool {
    let end = now() + seconds;
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        if now() >= end {
            return false;
        }
        sys::nap(end - now());
    }
}

/// the installed program, also when it was replaced since we started
fn own_path() -> Res<PathBuf> {
    let p = std::env::current_exe()?.into_os_string().into_encoded_bytes();
    let p = p.strip_suffix(b" (deleted)").unwrap_or(&p);
    Ok(PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(p)))
}

fn systemd_version() -> Res<u32> {
    let out = Command::new("systemctl").arg("--version").output()?.stdout;
    let text = String::from_utf8_lossy(&out);
    text.split_ascii_whitespace()
        .nth(1)
        .and_then(|x| x.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok())
        .ok_or_else(|| Fail::Other("systemctl doesn't say its version".into()))
}

fn launch(job: &Job, a: &Run) -> Res<Child> {
    // the scope is outside the caller's cgroup, so the job outlives a killed agent.
    // the environment is inherited and never written to disk.
    // for a job on another machine the scope here only holds the copying and the connection
    if HOME.join("off").exists() {
        return Err(Fail::SwitchedOff);
    }
    let (d, version, away) = (live(&job.id), systemd_version()?, job.machine.is_some());
    let (mem, cpu) = if away { (256 * MB, 100) } else { (job.mem, (job.cores * 100.0) as u64) };
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--scope", "--quiet", "--collect"]).arg(format!("--slice={}", if away { WORK } else { JOBS }));
    if version >= 254 {
        cmd.arg("--expand-environment=no");
    }
    cmd.arg(format!("--unit={}", scope(&job.id))).arg(format!("--description=stevedore {}", job.label)).args([
        "-p",
        &format!("MemoryMax={mem}"),
        "-p",
        "MemorySwapMax=0",
        "-p",
        &format!("CPUQuota={cpu}%"),
    ]);
    if version >= 253 {
        cmd.args(["-p", "OOMPolicy=continue"]);
    }
    cmd.args(["-p", if away { "TimeoutStopSec=40" } else { "TimeoutStopSec=10" }, "--"])
        .arg(own_path()?)
        .arg(if away { "_remote" } else { "_run" })
        .arg(&d)
        .arg("--")
        .args(&a.command)
        .envs(&a.env)
        .env("XDG_RUNTIME_DIR", runtime_dir())
        .env("JOBQ_ID", &job.id)
        .env("STEVEDORE_ID", &job.id)
        .stdin(Stdio::null())
        .stdout(File::create(d.join("stdout"))?)
        .stderr(File::create(d.join("stderr"))?);
    sys::new_session(&mut cmd);
    Ok(cmd.spawn()?)
}

/// runs inside the scope, so the exit code is recorded even when the client is dead
pub fn runner(d: &Path, argv: &[OsString]) -> Res<i32> {
    let began = now();
    // systemd signals the whole scope. the command gets its own copy, we stay to record the result
    sys::catch_stops();
    keep_room(d)?;
    write_json(&d.join("started.json"), &serde_json::json!({"at": began}))?;
    let me = my_cgroup().ok_or_else(|| Fail::Other("no cgroup v2".into()))?;
    let (mut need, mut stopped) = (0.0f64, false);
    let mut code = 143;
    // cancelled before the scope existed, when there was nothing to stop yet
    if sys::stopped() || read_json::<Job>(&d.join("job.json"))?.is_some_and(|j| j.cancel) {
        stopped = true;
    } else {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        sys::goes_first(&mut cmd);
        match cmd.spawn() {
            Err(e) => {
                let why = match e.kind() {
                    ErrorKind::NotFound => "command not found".into(),
                    ErrorKind::PermissionDenied => "not executable".into(),
                    _ => e.to_string(),
                };
                code = if e.kind() == ErrorKind::NotFound { 127 } else { 126 };
                say(format!("{why}: {}", argv[0].to_string_lossy()));
            }
            Ok(mut child) => {
                let mut pause = 0.05f64;
                loop {
                    // memory.peak counts page cache too, which says little about what the next run needs
                    need = need.max(anon_in(&me).unwrap_or(0.0));
                    if let Some(status) = child.try_wait()? {
                        code = status.code().unwrap_or_else(|| -status.signal().unwrap_or(0));
                        break;
                    }
                    sys::nap(pause);
                    pause = (pause * 1.5).min(1.0);
                }
            }
        }
    }
    stopped |= sys::stopped();
    let oom = number(&me.join("memory.events"), "oom_kill ").unwrap_or(0.0) > 0.0;
    let why = if oom {
        "over memory"
    } else if stopped {
        "stopped"
    } else if code < 0 {
        "killed"
    } else {
        "exited"
    };
    let used = Used {
        ran: now() - began,
        peak: number(&me.join("memory.peak"), "").unwrap_or(0.0) as u64,
        need: need as u64,
        cpu_seconds: number(&me.join("cpu.stat"), "usage_usec ").unwrap_or(0.0) / 1e6,
    };
    // newer versions of systemd let the rest carry on, and that must not pass for a job that went well
    // systemd 252 stops the whole scope after such a kill, so the command may end by that signal instead
    let code = if oom && [0, 143, -libc::SIGTERM].contains(&code) { 137 } else { code };
    let mut result = JobResult { used: Some(used), ..ended(if code < 0 { 128 - code } else { code }, why) };
    if why == "stopped" {
        // the signal itself is systemd's. without a name on file, someone went to systemd directly
        result.detail = stopped_result(d, why).detail.or_else(sys::stopped_by);
    }
    write_result(d, &result)?;
    if fs::read_to_string(me.join("cgroup.procs"))?.lines().count() > 1 {
        // leftover daemons would hold the claim
        systemctl(&["--no-block", "stop", &me.file_name().unwrap_or_default().to_string_lossy()]);
    }
    Ok(0)
}

/// copies a job's two output files to ours as they grow
struct Follower([(File, Option<File>); 2]);

impl Follower {
    fn new(id: &str, seen: [u64; 2]) -> Res<Follower> {
        let open = |name, from, to: std::os::fd::BorrowedFd| -> Res<_> {
            let mut f = job_file(id, name).ok_or_else(|| Fail::Other(format!("{id} has no {name}")))?;
            f.seek(SeekFrom::Start(from))?;
            Ok((f, Some(File::from(to.try_clone_to_owned()?))))
        };
        Ok(Follower([open("stdout", seen[0], io::stdout().as_fd())?, open("stderr", seen[1], io::stderr().as_fd())?]))
    }

    /// returns whether there was anything
    fn pump(&mut self, id: &str) -> Res<bool> {
        let (mut moved, mut buffer) = (false, [0; 1 << 15]);
        for (from, to) in &mut self.0 {
            while let Some(f) = to {
                let n = from.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                moved = true;
                match f.write_all(&buffer[..n]) {
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => return Err(Fail::Cancelled),
                    Err(e) => {
                        // a full disk on our side is no reason to stop the job
                        say(format!("the output can't be written: {e}. all of it is in: stevedore wait {id}"));
                        *to = None;
                    }
                    Ok(()) => {}
                }
            }
        }
        Ok(moved)
    }
}

/// stream until there is a result, then return the job's record with it
pub fn follow(id: &str, seen: [u64; 2]) -> Res<Job> {
    let mut out = Follower::new(id, seen)?;
    let news = sys::watch(&live(id));
    let mut pause = 0.05;
    loop {
        if let Some(f) = &news {
            drain(f);
        }
        // look for the result before reading, so nothing written before it can be missed
        let result = result_of(id)?;
        if result.is_none() && !populated(id) {
            tidy();
        }
        let moved = out.pump(id)?;
        if let Some(mut r) = result {
            if out.0.iter().any(|x| x.1.is_none()) && r.exit == 0 {
                r.exit = OWN_FAILURE;
            }
            let job: Option<Job> = job_json(id, "job.json")?;
            return Ok(Job { result: Some(r), ..job.unwrap_or_default() });
        }
        if forgotten(id) {
            return Err(Fail::Exit(format!("{id} started, but its record was deleted, so whether it finished is unknown")));
        }
        if moved {
            sys::nap(0.02); // let some more come together
        }
        match &news {
            Some(f) => {
                sys::wait([f], Duration::from_secs(2));
            }
            None => {
                pause = if moved { 0.05 } else { f64::min(pause * 1.5, 1.0) };
                sys::nap(pause);
            }
        }
        if sys::stopped() {
            return Err(Fail::Cancelled);
        }
    }
}

/// what attempt() returns for a job that is over
fn outcome_of(job: &Job) -> (i32, Option<Again>) {
    if let Some((r, name)) = job.result.as_ref().zip(job.machine.as_ref()) {
        if r.why == "no start" {
            say(format!("{} did not start on {name}, {}. back in line", job.id, r.detail.as_deref().unwrap_or("")));
            return (OWN_FAILURE, Some(if r.stay { Again::StayHere } else { Again::Avoid(name.clone()) }));
        }
        if r.why == "machine lost" && job.repeatable() {
            say(format!("{} lost touch with {name}. it is marked --repeatable, so it goes back in line and starts over", job.id));
            return (OWN_FAILURE, Some(Again::Avoid(name.clone())));
        }
    }
    (report(job), None)
}

pub fn report(job: &Job) -> i32 {
    let r = job.result.clone().unwrap_or_default();
    let mut text = format!("{} {}: exit {}", job.id, job.label, r.exit);
    if let Some(u) = &r.used {
        if let Some((m, c)) = job.machine.as_ref().zip(r.copy.as_ref()) {
            text += &format!(" on {m}, without git history, sent {} in {}", show_size(c.bytes), show_time(c.took));
        }
        text += &format!(
            ", ran {}, waited {}, peak {} of {}",
            show_time(u.ran),
            show_time(job.started() - job.submitted),
            show_size(u.peak as f64),
            show_size(job.mem as f64)
        );
        // without cpu the work was elsewhere, as with docker build
        if u.ran > 5.0 && u.peak as f64 * 2.5 < job.mem as f64 && job.mem > 500 * MB && u.cpu_seconds > u.ran / 10.0 {
            text += &format!(". -m {}M would do and may start sooner", ((u.peak * 3).div_ceil(2 * 100 * MB) * 100).max(200));
        }
    }
    say(text);
    if !r.held_back.is_empty() && r.exit != 0 {
        say(format!("private files were not copied there: {}", r.held_back.join(", ")));
    }
    if !r.missing.is_empty() {
        say(format!("could not bring back {}", r.missing.join(", ")));
    }
    let machine = job.machine.as_deref().unwrap_or("");
    match r.why.as_str() {
        "machine lost" => say(format!(
            "lost touch with {machine} after the command went there, so it may or may not have finished. \
                                       it was not run again because it isn't marked --repeatable"
        )),
        _ if r.unconfirmed => say(format!(
            "{machine} did not confirm the stop, so the command may still be running there. to stop it: {}",
            crate::guest::how_to_stop(machine, job.there.as_deref().unwrap_or(""))
        )),
        "over memory" => {
            say(format!("a process was killed at this job's own {} limit. resubmit with a larger --mem", show_size(job.mem as f64)))
        }
        "stopped" | "cancelled" => {
            if let Some(who) = &r.detail {
                say(format!("it did not end by itself. stopped by {who}"));
            }
        }
        "killed" if r.exit == 137 => say("killed from outside the job, not at its own limit. earlyoom is the usual cause"),
        "killed" => say(format!("its command got signal {}, which stevedore did not send", r.exit - 128)),
        "abandoned" => say("its `stevedore run` was killed outright while it waited, so it never started"),
        "lost" => say("the job vanished without a result, for example in a reboot. its output so far is kept"),
        _ => {}
    }
    r.exit
}
