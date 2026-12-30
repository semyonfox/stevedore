//! what this machine has, what is used and by whom
use crate::state::*;
use crate::sys;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// jobs run here. it kept the queue's first name, so an update never loses sight of a job that runs
pub const JOBS: &str = "app-jobq.slice";
/// the queue itself, under hard limits of its own
pub const OWN: &str = "app-stevedore.slice";
/// copying and connections, inside that one
pub const WORK: &str = "app-stevedore-work.slice";

static APPS: LazyLock<PathBuf> = LazyLock::new(|| {
    let uid = sys::uid();
    format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice").into()
});

pub fn own_slice() -> PathBuf {
    APPS.join(OWN)
}

pub fn scope(id: &str) -> String {
    format!("jobq-{id}.scope")
}

fn cgroup(id: &str) -> PathBuf {
    let away = own_slice().join(WORK).join(scope(id));
    if away.exists() { away } else { APPS.join(JOBS).join(scope(id)) }
}

/// the number after a name in files like memory.stat and /proc/meminfo
pub fn field(text: &str, name: &str) -> Option<f64> {
    text.lines().find_map(|l| l.strip_prefix(name)?.trim_start_matches(':').split_ascii_whitespace().next()?.parse().ok())
}

pub fn number(path: &Path, name: &str) -> Option<f64> {
    field(&fs::read_to_string(path).ok()?, name)
}

/// pids get reused, so a process is its pid plus its start time
pub fn start_ticks(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = text.rsplit_once(')')?.1.split_ascii_whitespace().collect();
    if matches!(fields[0], "Z" | "X") { None } else { fields.get(19)?.parse().ok() }
}

pub fn client_alive(job: &Job) -> bool {
    job.pid > 0 && start_ticks(job.pid) == Some(job.pid_start)
}

pub fn populated(id: &str) -> bool {
    fs::read_to_string(cgroup(id).join("cgroup.procs")).is_ok_and(|s| !s.trim().is_empty())
}

/// page cache is left out because MemAvailable already counts it as free
pub fn anon_in(cgroup: &Path) -> Option<f64> {
    let stat = fs::read_to_string(cgroup.join("memory.stat")).ok()?;
    Some(field(&stat, "anon ")? + field(&stat, "shmem ")?)
}

pub fn anon_memory(id: &str) -> f64 {
    anon_in(&cgroup(id)).unwrap_or(0.0)
}

pub fn cpu_used(id: &str) -> f64 {
    number(&cgroup(id).join("cpu.stat"), "usage_usec ").unwrap_or(0.0) / 1e6
}

/// percent of the last 10 or 60 seconds that work stood waiting for cpu, memory or io
pub fn pressure(kind: &str, line: &str, window: u8) -> f64 {
    pressure_in(&Path::new("/proc/pressure").join(kind), line, window)
}

fn pressure_in(file: &Path, line: &str, window: u8) -> f64 {
    let read = || {
        let text = fs::read_to_string(file).ok()?;
        let line = text.lines().find(|l| l.starts_with(line))?;
        line.split_once(&format!("avg{window}="))?.1.split(' ').next()?.parse().ok()
    };
    read().unwrap_or(0.0)
}

/// waiting for a disk while one is at work. a program stuck on a read that never comes counts as waiting for ever,
/// and one such job once made an idle machine turn every guest away
fn disk_wait(line: &str, window: u8) -> f64 {
    // only what has hardware behind it. the encrypted layer above a drive went on counting that lost read as work
    let worked = || -> Vec<u64> {
        let drives = fs::read_dir("/sys/block").into_iter().flatten().flatten().filter(|d| d.path().join("device").exists());
        drives.filter_map(|d| fs::read_to_string(d.path().join("stat")).ok()?.split_ascii_whitespace().nth(9)?.parse().ok()).collect()
    };
    let waited = pressure("io", line, window);
    if waited < 20.0 {
        return waited;
    }
    let before = worked();
    std::thread::sleep(std::time::Duration::from_millis(100));
    let after = worked();
    // milliseconds, so this is a quarter of the time. less than that is no busy disk, whatever waits for it
    let idle = before.len() == after.len() && before.iter().zip(&after).all(|(a, b)| b.saturating_sub(*a) < 25);
    if idle && !after.is_empty() { 0.0 } else { waited }
}

/// waiting for memory, apart from jobs up against their own limit. that says nothing about the machine,
/// and one such build once kept everything else from starting for 20 minutes
fn short_of_memory(jobs: &[&Job], line: &str, window: u8) -> f64 {
    let own = |j: &&Job| {
        let of = |file| number(&cgroup(&j.id).join(file), "").unwrap_or(0.0);
        if of("memory.current") < 0.98 * j.mem as f64 {
            return 0.0;
        }
        pressure_in(&cgroup(&j.id).join("memory.pressure"), line, window)
    };
    (pressure("memory", line, window) - jobs.iter().map(own).sum::<f64>()).max(0.0)
}

pub struct Memory {
    pub total: f64,
    pub available: f64,
    pub swap_total: f64,
    pub swap_free: f64,
}

pub fn memory() -> Memory {
    let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let get = |name| field(&text, name).unwrap_or(0.0) * 1024.0;
    Memory { total: get("MemTotal"), available: get("MemAvailable"), swap_total: get("SwapTotal"), swap_free: get("SwapFree") }
}

pub fn load() -> f64 {
    fs::read_to_string("/proc/loadavg").ok().and_then(|s| s.split(' ').next()?.parse().ok()).unwrap_or(0.0)
}

pub fn processes() -> impl Iterator<Item = PathBuf> {
    fs::read_dir("/proc").into_iter().flatten().flatten().filter(|e| e.file_name().as_encoded_bytes()[0].is_ascii_digit()).map(|e| e.path())
}

/// memory held by programs the queue didn't start, swap included, as (name, processes, bytes)
pub fn biggest_outside() -> Vec<(String, u64, u64)> {
    let mut held: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for p in processes() {
        let Ok(text) = fs::read(p.join("status")) else { continue };
        let text = String::from_utf8_lossy(&text);
        let sizes = ["RssAnon", "RssShmem", "VmSwap"].map(|k| field(&text, k));
        let [Some(a), Some(b), Some(c)] = sizes else { continue }; // a kernel thread
        let size = (a + b + c) as u64 * 1024;
        if size > 10 * MB && fs::read_to_string(p.join("cgroup")).is_ok_and(|c| c.contains(JOBS)) {
            continue;
        }
        let name = text.lines().next().and_then(|l| l.strip_prefix("Name:")).unwrap_or("").trim();
        let entry = held.entry(name.into()).or_default();
        *entry = (entry.0 + 1, entry.1 + size);
    }
    let mut all: Vec<_> = held.into_iter().map(|(name, (n, size))| (name, n, size)).collect();
    all.sort_by_key(|x| std::cmp::Reverse(x.2));
    all.truncate(5);
    all
}

/// busy seconds since boot, of the whole machine and of the queue's own jobs
fn cpu_seconds() -> (f64, f64) {
    let text = fs::read_to_string("/proc/stat").unwrap_or_default();
    let t: Vec<f64> = text.lines().next().unwrap_or("").split_ascii_whitespace().skip(1).take(8).filter_map(|x| x.parse().ok()).collect();
    let idle: f64 = t.iter().skip(3).take(2).sum();
    let own = number(&APPS.join(JOBS).join("cpu.stat"), "usage_usec ").unwrap_or(0.0) / 1e6;
    ((t.iter().sum::<f64>() - idle) / sys::ticks_per_second(), own)
}

#[derive(Serialize, Deserialize)]
struct Sample {
    at: f64,
    sample: (f64, f64),
    #[serde(default)]
    outside: f64,
}

/// cores kept busy by everything that isn't a job. load can't tell the two apart, so a queue that went by load
/// throttled itself for its own work
fn outside_cores() -> Res<f64> {
    let path = HOME.join("cpu.json");
    let last = read_json::<Sample>(&path).ok().flatten();
    let last = match last {
        Some(s) if now() - s.at < 5.0 => return Ok(s.outside),
        Some(s) if now() - s.at <= 60.0 => s,
        _ => {
            let first = Sample { at: now(), sample: cpu_seconds(), outside: 0.0 };
            std::thread::sleep(std::time::Duration::from_millis(100));
            first
        }
    };
    let (at, sample) = (now(), cpu_seconds());
    let (busy, own) = (sample.0 - last.sample.0, sample.1 - last.sample.1);
    let outside = (busy - own.max(0.0)).max(0.0) / (at - last.at);
    write_json(&path, &Sample { at, sample, outside })?;
    Ok(outside)
}

/// percent of the time in which everything waited for memory. from here even sending a job away would make it worse
const STANDSTILL: f64 = 20.0;

/// when this machine is short of anything, the queue itself does less
pub fn strained() -> bool {
    pressure("cpu", "some", 10) > 80.0 || pressure("memory", "some", 10) > 5.0 || disk_wait("full", 10) > 20.0
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Quiet {
    pub until: f64,
    pub label: String,
    pub owner: Option<String>,
}

/// set by `hold --for`. it ends by itself
pub fn quiet_time() -> Option<Quiet> {
    read_json::<Quiet>(&HOME.join("quiet.json")).ok().flatten().filter(|q| now() < q.until)
}

/// what a machine can still take. this is also what one machine tells another
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Machine {
    /// "" is this one
    pub name: String,
    pub busy: Option<String>,
    pub spare: f64,
    /// what it keeps free before that
    pub reserve: f64,
    pub left: f64,
    pub limit: f64,
    pub outside: f64,
    pub crowd: f64,
    pub speed: f64,
    /// jobs being copied out, and how many more may be
    pub sending: f64,
    pub copies: f64,
    pub ids: Vec<String>,
    pub rules: Option<Guests>,
    pub quiet: Option<Quiet>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guests: Option<Room>,
    // only in what another machine said
    pub has: BTreeMap<String, Vec<Option<String>>>,
    pub tools: Vec<String>,
    pub at: f64,
    pub down: bool,
}

/// the part of a machine that jobs from elsewhere may use
#[derive(Clone, Serialize, Deserialize)]
pub struct Room {
    pub left: f64,
    pub spare: f64,
    pub busy: Option<String>,
    pub rules: Guests,
}

pub fn memory_claim(job: &Job) -> f64 {
    job.need.unwrap_or(job.mem) as f64
}

pub fn core_claim(job: &Job) -> f64 {
    job.busy.unwrap_or(job.cores)
}

/// memory and cores to keep aside for a running job. a claim it doesn't use fades to a quarter
/// between its 2nd and 10th minute, because placeholders of 4G that used 9M once kept 40 jobs waiting.
/// the limits stay, and the reserve covers a late grower
fn still_claimed(job: &Job, used: f64) -> (f64, f64) {
    let ran = now() - job.started();
    let fade = (1.0 - 0.75 * (ran - 120.0) / 480.0).clamp(0.25, 1.0);
    (used.max(memory_claim(job) * fade), core_claim(job).min((core_claim(job) * fade).max(1.3 * cpu_used(&job.id) / ran.max(1.0))))
}

/// what this machine can still take. jobs are the live ones that belong to it
pub fn measure(jobs: &[Job], cfg: &Config) -> Res<Machine> {
    let running = |j: &&Job| j.is(State::Running);
    let here: Vec<&Job> = jobs.iter().filter(running).filter(|j| j.machine.is_none()).collect();
    let (mut memory_claims, mut core_claims, mut growth) = (0.0, 0.0, 0.0);
    for j in &here {
        let used = anon_memory(&j.id);
        let (mem, cores) = still_claimed(j, used);
        memory_claims += mem;
        core_claims += cores;
        growth += (mem - used).max(0.0); // running jobs may still grow to their claim, so that growth is already spent
    }
    let m = memory();
    let swapless = m.swap_total > 0.0 && m.swap_free < m.swap_total / 10.0;
    let mut spare = m.available - cfg.reserve - if swapless { cfg.no_swap_reserve } else { 0.0 } - growth;
    if let Some(pool) = cfg.pool.filter(|p| *p > 0.0) {
        spare = spare.min(pool - memory_claims);
    }
    let standing = short_of_memory(&here, "full", 10);
    let stalled = standing > cfg.max_memory_stall || short_of_memory(&here, "some", 60) > cfg.max_memory_wait;
    let outside = outside_cores()?;
    let limit = cfg.busy_cores.min(cfg.cores).max(cfg.cores.min((sys::cpus() - outside).round_ties_even()));
    let sending = jobs.iter().filter(running).filter(|j| j.machine.is_some() && !live(&j.id).join("sent").exists()).count() as f64;
    let mut m = Machine {
        sending,
        copies: match () {
            _ if standing > STANDSTILL => 0.0,
            _ if stalled || strained() => cfg.copies.min(cfg.copies_busy),
            _ => cfg.copies,
        } - sending,
        spare,
        reserve: cfg.reserve,
        limit,
        left: limit - core_claims,
        outside,
        crowd: (load() / sys::cpus()).max(1.0),
        speed: 1.0,
        ids: here.iter().map(|j| j.id.clone()).collect(),
        busy: stalled.then(|| "memory is under pressure, so nothing starts here".into()),
        quiet: quiet_time(),
        ..Default::default()
    };
    if jobs.iter().any(|j| j.guest) {
        m.guests = Some(guest_room(&here, &m, cfg));
    }
    Ok(m)
}

pub fn guest_room(here: &[&Job], m: &Machine, cfg: &Config) -> Room {
    let rules = cfg.guests.clone().unwrap_or_default();
    let used = |claim: fn(&Job) -> f64| here.iter().filter(|j| j.guest).map(|j| claim(j)).sum::<f64>();
    let clock = sys::clock();
    let clock = clock.as_str();
    let quiet_hour =
        |q: &String| q.split_once('-').is_some_and(|(a, b)| if a < b { a <= clock && clock < b } else { clock >= a || clock < b });
    let low;
    let busy = if cfg.guests.is_none() {
        Some("it takes no guests")
    } else if m.quiet.is_some() {
        Some("it is kept quiet for now")
    } else if let Some(left) = battery().filter(|left| *left < rules.min_battery) {
        low = format!("it is on battery at {left}%");
        Some(low.as_str())
    } else if rules.quiet.iter().any(quiet_hour) {
        Some("it takes no guests at this hour")
    } else if !rules.not_while.is_empty() && running_programs().iter().any(|p| rules.not_while.contains(p)) {
        Some("it is busy with work of its own")
    } else if disk_wait("some", 60) > 25.0 {
        Some("its disk is busy")
    } else if (sys::disk(&HOME).1 as f64) < rules.min_disk {
        Some("its disk is nearly full")
    } else {
        None
    };
    Room {
        left: m.left.min(rules.cores - used(core_claim)),
        spare: m.spare.min(rules.mem - used(memory_claim)),
        busy: busy.map(String::from).or_else(|| m.busy.clone()),
        rules,
    }
}

/// percent left while it runs on battery. a mouse has one too, which says nothing about the machine
fn battery() -> Option<f64> {
    fs::read_dir("/sys/class/power_supply").ok()?.flatten().find_map(|e| {
        let get = |name| fs::read_to_string(e.path().join(name)).unwrap_or_default().trim().to_string();
        let ours = get("type") == "Battery" && get("scope") != "Device" && get("status") == "Discharging";
        if ours { get("capacity").parse().ok() } else { None }
    })
}

fn running_programs() -> HashSet<String> {
    processes().filter_map(|p| Some(fs::read_to_string(p.join("comm")).ok()?.trim().to_string())).collect()
}

/// how `systemctl --user` finds its way when the caller's environment is bare
pub fn runtime_dir() -> String {
    std::env::var("XDG_RUNTIME_DIR").ok().filter(|x| !x.is_empty()).unwrap_or_else(|| format!("/run/user/{}", sys::uid()))
}
