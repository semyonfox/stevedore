//! the shared folder: jobs, their results, past runs and the lock. versions share it while a machine updates
use crate::machine::{client_alive, populated};
use crate::sys;
use serde::de::{DeserializeOwned, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MB: u64 = 1 << 20;
pub const GB: u64 = 1 << 30;
pub const OWN_FAILURE: i32 = 125;

pub enum Fail {
    Cancelled,
    LockBusy,
    SwitchedOff,
    /// ends the command with this message
    Exit(String),
    Io(io::Error),
    Other(String),
}
pub type Res<T> = Result<T, Fail>;

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Self {
        Fail::Io(e)
    }
}
impl From<serde_json::Error> for Fail {
    fn from(e: serde_json::Error) -> Self {
        Fail::Other(e.to_string())
    }
}
impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Fail::Cancelled => write!(f, "cancelled"),
            Fail::LockBusy => write!(f, "the queue's lock stayed busy"),
            Fail::SwitchedOff => write!(f, "the queue was switched off"),
            Fail::Io(e) => write!(f, "{e}"),
            Fail::Exit(s) | Fail::Other(s) => write!(f, "{s}"),
        }
    }
}

pub static USER: LazyLock<PathBuf> = LazyLock::new(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into())));
/// jobq was the first name of this. its folder stays in use where there is one, which its salt shows
pub static HOME: LazyLock<PathBuf> = LazyLock::new(|| {
    let given = ["STEVEDORE_HOME", "JOBQ_HOME"].into_iter().find_map(|n| std::env::var_os(n).filter(|p| !p.is_empty()));
    let old = USER.join(".local/state/jobq");
    given.map(PathBuf::from).unwrap_or_else(|| if old.join("salt").is_file() { old } else { USER.join(".local/state/stevedore") })
});

/// who a job belongs to, so agents leave each other's alone
pub fn me() -> Option<String> {
    ["STEVEDORE_OWNER", "T3CODE_THREAD_ID"].into_iter().find_map(|n| std::env::var(n).ok().filter(|x| !x.is_empty()))
}
pub static QUIET: AtomicBool = AtomicBool::new(false);

pub fn live(id: &str) -> PathBuf {
    HOME.join("live").join(id)
}
pub fn done(id: &str) -> PathBuf {
    HOME.join("done").join(id)
}
pub fn rooms(name: &str) -> PathBuf {
    HOME.join("rooms").join(name)
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

/// a closed stderr must never decide what happens to a job
pub fn say(text: impl std::fmt::Display) {
    if !QUIET.load(Relaxed) {
        let _ = io::stderr().write_all(format!("stevedore: {text}\n").as_bytes());
    }
}

pub fn show_size(n: f64) -> String {
    if n >= GB as f64 { format!("{:.1}G", n / GB as f64) } else { format!("{:.0}M", (n / MB as f64).floor()) }
}

pub fn show_time(s: f64) -> String {
    let s = s as i64;
    match s {
        ..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// a missing file is no error, a broken one is
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Res<Option<T>> {
    match fs::read(path) {
        Ok(text) => Ok(Some(serde_json::from_slice(&text)?)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// no fsync. most of these happen under the lock, and on a busy disk that once kept it shut for 30s
pub fn write_json(path: &Path, data: &impl Serialize) -> Res<()> {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let wrote = fs::write(&tmp, serde_json::to_vec(data)?).and_then(|()| fs::rename(&tmp, path));
    if wrote.is_err() {
        let _ = fs::remove_file(&tmp); // half a file on a full disk helps nobody
    }
    Ok(wrote?)
}

/// room for the result, taken when the job starts, so a disk that fills up later can't cost the exit code
pub fn keep_room(job: &Path) -> Res<()> {
    Ok(fs::write(job.join("result.room"), [b' '; ROOM])?)
}
const ROOM: usize = 4096;

pub fn write_result(job: &Path, result: &JobResult) -> Res<()> {
    let (room, to) = (job.join("result.room"), job.join("result.json"));
    let full = |e: &io::Error| matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded);
    loop {
        match write_json(&to, result) {
            Err(Fail::Io(e)) if full(&e) => {}
            x => {
                let _ = fs::remove_file(room);
                return x;
            }
        }
        // the spaces left behind it are still valid json
        let text = serde_json::to_vec(result)?;
        let write = || OpenOptions::new().write(true).open(&room)?.write_all(&text).and_then(|()| fs::rename(&room, &to));
        if text.len() <= ROOM && write().is_ok() {
            return Ok(());
        }
        sys::nap(1.0); // btrfs needs new space even here, so wait for some
    }
}

pub fn open_state() -> Res<()> {
    for d in ["live", "done", "rooms", "work"] {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(HOME.join(d))?;
    }
    match sys::make_fifo(&HOME.join("bell")) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(e.into()),
        _ => Ok(()),
    }
}

/// wake whoever sleeps on this fifo. nobody there is fine
pub fn ring(fifo: &Path) {
    if let Ok(mut f) = OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(fifo) {
        let _ = f.write(b"\n");
    }
}

// ---- settings

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// the most that jobs may claim. work outside the queue comes off this
    pub cores: f64,
    /// what is left for jobs however busy the rest is, never zero
    pub busy_cores: f64,
    /// percent of time something waited for memory, over the last minute
    pub max_memory_wait: f64,
    /// percent of time everything stood still for memory, over 10 seconds
    pub max_memory_stall: f64,
    /// stays free. 4G, or a quarter of a smaller machine. keep it above the point where something like earlyoom steps in
    pub reserve: f64,
    /// kept free on top while swap is full, because then nothing cushions a mistake
    pub no_swap_reserve: f64,
    /// optional ceiling on the sum of memory claims
    pub pool: Option<f64>,
    /// waiting this long is worth one priority level
    pub age_step: f64,
    pub lock_wait: f64,
    /// after this, only jobs that end in time may overtake the front job
    pub head_patience: f64,
    /// where else --anywhere jobs may go: {"desktop": {"speed": 0.7}}
    pub machines: BTreeMap<String, About>,
    /// {"*": ["eslint *"], "shop": ["pnpm lint"]}: the only commands that may go, by repository. "!" forbids
    pub may_leave: Option<BTreeMap<String, Vec<String>>>,
    /// the same way, commands that only read, so they are sent and started over without --repeatable
    pub leave_unasked: BTreeMap<String, Vec<String>>,
    /// disk for copies kept for other machines
    pub work_cap: f64,
    /// what this machine accepts from others. {} is nothing, like leaving it out
    #[serde(deserialize_with = "unless_empty")]
    pub guests: Option<Guests>,
    /// jobs being sent to other machines at once
    pub copies: f64,
    /// the same while this machine is busy. above `max_memory_wait` none are, whatever this says
    pub copies_busy: f64,
    /// seconds between asking a machine for room. three times that while busy
    pub ask_every: f64,
    /// seconds without a machine before its job counts as lost
    pub lost_after: f64,
    #[serde(flatten)]
    pub more: Map<String, Value>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct About {
    #[serde(default = "one")]
    pub speed: f64,
}
fn unless_empty<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Guests>, D::Error> {
    let rules = Option::<Map<String, Value>>::deserialize(d)?.filter(|m| !m.is_empty());
    rules.map(|m| serde_json::from_value(Value::Object(m)).map_err(serde::de::Error::custom)).transpose()
}
fn one() -> f64 {
    1.0
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Guests {
    pub cores: f64,
    pub mem: f64,
    pub max_cores: f64,
    pub max_mem: f64,
    pub min_disk: f64,
    /// for machines that may vanish
    pub repeatable_only: bool,
    pub priorities: Vec<Priority>,
    /// percent. no guests while on battery and below this
    pub min_battery: f64,
    /// programs that must have the machine to themselves, such as backups
    pub not_while: Vec<String>,
    /// times of day without guests, such as "01:00-05:00"
    pub quiet: Vec<String>,
}

impl Default for Guests {
    fn default() -> Self {
        let two = 2.0 * GB as f64;
        Guests {
            cores: 2.0,
            mem: two,
            max_cores: 2.0,
            max_mem: two,
            min_disk: 10.0 * GB as f64,
            repeatable_only: false,
            min_battery: 0.0,
            priorities: Priority::ALL.to_vec(),
            not_while: vec![],
            quiet: vec![],
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        let (cpus, gb) = (sys::cpus(), GB as f64);
        Config {
            cores: (cpus - 2.0).max(1.0),
            busy_cores: (cpus / 3.0).floor().max(1.0),
            max_memory_wait: 10.0,
            max_memory_stall: 5.0,
            reserve: Some(crate::machine::memory().total / 4.0).filter(|x| *x > 0.0).map_or(4.0 * gb, |x| x.min(4.0 * gb)),
            no_swap_reserve: 1.5 * gb,
            pool: None,
            age_step: 1800.0,
            lock_wait: 30.0,
            head_patience: 600.0,
            machines: BTreeMap::new(),
            may_leave: None,
            leave_unasked: BTreeMap::new(),
            work_cap: (40.0 * gb).min((sys::disk(&USER).0 / 10) as f64),
            guests: None,
            copies: 2.0,
            copies_busy: 1.0,
            ask_every: 10.0,
            lost_after: 180.0,
            more: Map::new(),
        }
    }
}

pub fn config() -> Config {
    static WARNED: AtomicBool = AtomicBool::new(false);
    read_json(&HOME.join("config.json"))
        .unwrap_or_else(|e| {
            if !WARNED.swap(true, Relaxed) {
                say(format!("config.json can't be read, using the defaults: {e}"));
            }
            None
        })
        .unwrap_or_default()
}

// ---- jobs

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
}
impl Priority {
    pub const ALL: [Priority; 3] = [Priority::Low, Priority::Normal, Priority::High];
    pub fn name(self) -> &'static str {
        ["low", "normal", "high"][self as usize]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Queued,
    Running,
    Done,
}

fn no(x: &bool) -> bool {
    !x
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Job {
    pub id: String,
    pub state: State,
    pub label: String,
    pub priority: Priority,
    pub cores: f64,
    pub mem: u64,
    pub expect: Option<f64>,
    /// what past runs say it will use, where the two above are the limits
    pub need: Option<u64>,
    pub busy: Option<f64>,
    pub est: Option<f64>,
    pub key: Option<String>,
    pub repo: Option<String>,
    pub cwd: String,
    pub owner: Option<String>,
    pub pid: u32,
    pub pid_start: u64,
    pub submitted: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<f64>,
    #[serde(skip_serializing_if = "no")]
    pub jumped: bool,
    #[serde(skip_serializing_if = "no")]
    pub held: bool,
    #[serde(skip_serializing_if = "no")]
    pub cancel: bool,
    #[serde(skip_serializing_if = "no")]
    pub guest: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// its id on that machine
    #[serde(skip_serializing_if = "Option::is_none")]
    pub there: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub avoid: Vec<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub travel: Option<Travel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<JobResult>,
}

/// what a job needs to run on another machine
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Travel {
    pub anywhere: bool,
    pub repeatable: bool,
    pub root: String,
    pub sub: String,
    pub env: Vec<String>,
    pub needs: Vec<String>,
    pub install: Option<String>,
    pub bring: Vec<String>,
    pub send: Vec<String>,
}

impl Job {
    pub fn anywhere(&self) -> bool {
        self.travel.as_ref().is_some_and(|t| t.anywhere)
    }
    pub fn repeatable(&self) -> bool {
        self.travel.as_ref().is_some_and(|t| t.repeatable)
    }
    pub fn is(&self, state: State) -> bool {
        self.state == state
    }
    pub fn started(&self) -> f64 {
        self.started.unwrap_or_default()
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct JobResult {
    pub exit: i32,
    pub why: String,
    pub ended: f64,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub used: Option<Used>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy: Option<Copied>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held_back: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "no")]
    pub stay: bool,
    #[serde(skip_serializing_if = "no")]
    pub unconfirmed: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Used {
    pub ran: f64,
    pub peak: u64,
    pub need: u64,
    pub cpu_seconds: f64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Copied {
    pub kind: String,
    pub bytes: f64,
    pub speed: f64,
    pub took: f64,
}

pub fn ended(exit: i32, why: &str) -> JobResult {
    JobResult { exit, why: why.into(), ended: now(), ..Default::default() }
}

pub fn is_id(id: &str) -> bool {
    id.len() == 6 && id.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// jobs only ever move from live to done, so looking in that order can't miss one
pub fn job_file(id: &str, name: &str) -> Option<File> {
    File::open(live(id).join(name)).or_else(|_| File::open(done(id).join(name))).ok()
}

pub fn job_json<T: DeserializeOwned>(id: &str, name: &str) -> Res<Option<T>> {
    let Some(mut f) = job_file(id, name) else { return Ok(None) };
    let mut text = vec![];
    f.read_to_end(&mut text)?;
    Ok(Some(serde_json::from_slice(&text)?))
}

pub fn result_of(id: &str) -> Res<Option<JobResult>> {
    if let Some(r) = job_json(id, "result.json")? {
        return Ok(Some(r));
    }
    Ok(job_json::<Job>(id, "job.json")?.and_then(|j| j.result))
}

/// someone deleted its record, so there will never be a result. live first, because that is the way jobs move
pub fn forgotten(id: &str) -> bool {
    !live(id).exists() && !done(id).exists()
}

pub fn save(job: &Job) -> Res<()> {
    write_json(&live(&job.id).join("job.json"), job)
}

/// the lock, until this is dropped
pub fn locked() -> Res<File> {
    let f = File::create(HOME.join("lock"))?;
    sys::lock(&f, config().lock_wait)?;
    Ok(f)
}

/// who is about to stop this job and how. the first one to say so is the cause
pub fn blame(d: &Path, who: &str) {
    if let Ok(mut f) = File::create_new(d.join("stopped_by")) {
        let _ = f.write_all(who.as_bytes());
    }
}

/// a stopped job's result, with who did it
pub fn stopped_result(d: &Path, why: &str) -> JobResult {
    JobResult { detail: fs::read_to_string(d.join("stopped_by")).ok().filter(|t| !t.is_empty()), ..ended(143, why) }
}

/// the result to file for a job that is over, or None while it still counts
fn verdict(job: &Job) -> Res<Option<JobResult>> {
    let d = live(&job.id);
    if job.is(State::Done) {
        return Ok(job.result.clone()); // whoever was filing it died before the move
    }
    if job.is(State::Queued) {
        return Ok((!client_alive(job)).then(|| ended(OWN_FAILURE, "abandoned")));
    }
    // before started.json the scope may still be on its way. the order matters:
    // marker, then processes, then result, or a job that starts or ends in between looks lost
    let begun = d.join("started.json").exists() || (now() - job.started() > 60.0 && !client_alive(job));
    if !begun || populated(&job.id) {
        return Ok(None); // leftovers of a finished command still use what it claimed
    }
    Ok(Some(read_json(&d.join("result.json"))?.unwrap_or_else(|| ended(OWN_FAILURE, "lost"))))
}

/// every live job with its verdict. needs no lock, so waiting clients can call it all day
pub fn look() -> Res<Vec<(Job, Option<JobResult>)>> {
    let mut found = vec![];
    for d in fs::read_dir(HOME.join("live"))? {
        if let Some(job) = read_json::<Job>(&d?.path().join("job.json"))? {
            let result = verdict(&job)?;
            found.push((job, result));
        }
    }
    Ok(found)
}

/// file what is over and return the rest. call with the lock held
pub fn sweep() -> Res<Vec<Job>> {
    let mut jobs = vec![];
    for (job, result) in look()? {
        match result {
            Some(r) => match finish(&job, r) {
                Err(Fail::Io(e)) if e.kind() == ErrorKind::NotFound => {} // an older client may have moved it already
                x => x?,
            },
            None => jobs.push(job),
        }
    }
    Ok(jobs)
}

/// call with the lock held
pub fn finish(job: &Job, result: JobResult) -> Res<()> {
    let (from, to) = (live(&job.id), done(&job.id));
    let _ = learn(job, &result); // a full disk must not keep a job from ending
    write_json(&from.join("job.json"), &Job { state: State::Done, result: Some(result), ..job.clone() })?;
    fs::rename(&from, &to)?;
    ring(&to.join("wake")); // after the move, so its client finds the result
    let _ = fs::remove_file(to.join("wake"));
    ring(&HOME.join("bell"));
    relieve(&job.id); // or a lookout killed outright is missed for up to a minute, with room for the next job
    Ok(())
}

/// wake a waiting client to be the lookout, if nobody is
pub fn relieve(me: &str) {
    if !File::open(HOME.join("lookout")).is_ok_and(|post| post.try_lock().is_ok()) {
        return;
    }
    let queued =
        |id: &String| *id != me && read_json::<Job>(&live(id).join("job.json")).ok().flatten().is_some_and(|j| j.is(State::Queued));
    let ids = fs::read_dir(HOME.join("live")).into_iter().flatten().flatten().filter_map(|d| d.file_name().into_string().ok());
    if let Some(next) = ids.into_iter().find(queued) {
        ring(&live(&next).join("wake"));
    }
}

/// housekeeping that must never get in the way of a result
pub fn tidy() {
    let _ = locked().and_then(|_lock| sweep());
}

/// for a job whose process we saw end. its own result wins if it got as far as writing one
pub fn settle(id: &str, why: &str) {
    let _ = locked().and_then(|_lock| {
        for job in sweep()? {
            if job.id == id && result_of(id)?.is_none() && !populated(id) {
                finish(&job, stopped_result(&live(id), why))?;
            }
        }
        Ok(())
    });
}

// ---- what past runs needed

/// in the order they were last used, and read no further than that until someone asks for one
#[derive(Default)]
pub struct History(pub Vec<(String, Box<RawValue>)>);

impl<'de> Deserialize<'de> for History {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Entries;
        impl<'de> Visitor<'de> for Entries {
            type Value = History;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<History, A::Error> {
                let mut all = vec![];
                while let Some(entry) = m.next_entry()? {
                    all.push(entry);
                }
                Ok(History(all))
            }
        }
        d.deserialize_map(Entries)
    }
}

impl Serialize for History {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(self.0.len()))?;
        for (name, value) in &self.0 {
            m.serialize_entry(name, value)?;
        }
        m.end()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Run {
    pub need: u64,
    pub ran: f64,
    pub cpu: f64,
    pub busy: f64,
    pub over: bool,
    pub mem: u64,
    /// ended by itself with exit 0. older versions didn't say
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct CopyCost {
    pub bytes: f64,
    pub fixed: f64,
}

impl History {
    pub fn load() -> History {
        read_json(&HOME.join("history.json")).ok().flatten().unwrap_or_default()
    }
    pub fn get<T: DeserializeOwned>(&self, name: &str) -> Option<T> {
        self.0.iter().find(|x| x.0 == name).and_then(|x| serde_json::from_str(x.1.get()).ok())
    }
    /// the last one used goes to the end, so the oldest names are at the front
    pub fn put(&mut self, name: String, value: &impl Serialize) -> Res<()> {
        self.0.retain(|x| x.0 != name);
        self.0.push((name, to_raw_value(value)?));
        Ok(())
    }
}

/// remember what a job really needed. call with the lock held
pub fn learn(job: &Job, result: &JobResult) -> Res<()> {
    let (Some(key), Some(used)) = (&job.key, &result.used) else { return Ok(()) };
    if job.is(State::Done) {
        return Ok(());
    }
    let mut known = History::load();
    let over = result.why == "over memory";
    if over || result.why == "exited" {
        // the older ones stay as they are, another version may have written more in them
        let mut runs: Vec<Box<RawValue>> = known.get(key).unwrap_or_default();
        runs.push(to_raw_value(&Run {
            need: used.need,
            ran: used.ran * job.speed.unwrap_or(1.0),
            cpu: used.cpu_seconds,
            busy: used.cpu_seconds / used.ran.max(1.0),
            over,
            mem: job.mem,
            ok: Some(!over && result.exit == 0),
        })?);
        runs.drain(..runs.len().saturating_sub(8));
        known.put(key.clone(), &runs)?;
        let mut shares: Vec<(f64, f64)> = known.get(SHARES).unwrap_or_default();
        let share = |x: f64| (x * 1000.0).round() / 1000.0;
        shares.push((share(used.need as f64 / job.mem.max(1) as f64), share(used.cpu_seconds / used.ran.max(1.0) / job.cores)));
        shares.drain(..shares.len().saturating_sub(300));
        known.put(SHARES.into(), &shares)?;
    }
    if let Some(copy) = &result.copy {
        known.put(copy_name(job, &copy.kind), &CopyCost { bytes: copy.bytes, fixed: (copy.took - copy.bytes / copy.speed).max(1.0) })?;
    }
    let extra = known.0.len().saturating_sub(2000);
    known.0.drain(..extra);
    write_json(&HOME.join("history.json"), &known)
}

pub fn copy_name(job: &Job, kind: &str) -> String {
    format!("copy {kind} {}", job.repo.as_deref().unwrap_or("None"))
}

/// how much of its -m and -c each of the last 300 jobs used
const SHARES: &str = "shares";

/// memory and busy cores to plan with for a command nobody ran before. most are, and nearly all use far less than they ask for.
/// 19 in 20 jobs stay below this. for the odd one there is the reserve, and its limit is still what it asked for
pub fn first_guess(known: &History, cores: f64, mem: u64, asked: bool) -> (u64, f64) {
    let shares: Vec<(f64, f64)> = known.get(SHARES).unwrap_or_default();
    if shares.len() < 30 {
        // nobody knows yet. half of what is only the default, or a small machine would keep a new user waiting for nothing
        return (if asked { mem } else { mem / 2 }, cores);
    }
    let high = |f: fn(&(f64, f64)) -> f64| {
        let mut all: Vec<f64> = shares.iter().map(f).collect();
        all.sort_by(f64::total_cmp);
        all[(all.len() - 1) * 19 / 20]
    };
    (mem.min((high(|s| s.0) * mem as f64) as u64 + 64 * MB), cores.min((high(|s| s.1) * cores).max(0.5)))
}

/// what to plan with: memory, busy cores and seconds. the limits stay what the caller asked for
pub fn estimate(runs: &[Run], cores: f64, mem: u64) -> (u64, f64, Option<f64>) {
    let Some(last) = runs.last() else { return (mem, cores, None) };
    let most = |f: fn(&Run) -> f64| runs.iter().map(f).fold(0.0, f64::max);
    let need = if last.over { last.mem * 2 } else { (most(|x| x.need as f64) * 1.2) as u64 + 64 * MB };
    let busy = cores.min(((most(|x| x.busy) * 2.6 + 0.5).round_ties_even() / 2.0).max(0.5));
    // the best run is the one that met the least competition. a run that failed says nothing about how long it takes
    let best = |ok| runs.iter().filter(|x| x.ok == ok).map(|x| x.ran).reduce(f64::min);
    (need.min(mem), busy, best(Some(true)).or_else(|| best(None)))
}

/// names a job or a repo without saying what it is. the salt never leaves this machine
pub fn keyed(parts: &[&[u8]]) -> Res<String> {
    let path = HOME.join("salt");
    if !path.exists() {
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(mut f) => f.write_all(random_hex(16)?.as_bytes())?,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    let salt = fs::read(path)?;
    Ok(crate::blake2::hex9(&salt[..salt.len().min(64)], &parts.join(&0)))
}

pub fn random_hex(bytes: usize) -> Res<String> {
    let mut b = vec![0; bytes];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}
