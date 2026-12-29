//! status, check, and the commands that change a job
use crate::client::{self, decide, stop_scope};
use crate::machine::*;
use crate::plan::{in_order, short};
use crate::state::*;
use crate::sys;
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::time::SystemTime;

const KEEP_DAYS: u64 = 14;

/// finished jobs, the last one first. drops what is too old, and touches nothing the queue didn't put there
fn finished() -> Vec<String> {
    let _ = fs::write(HOME.join("cleaned"), "");
    let mut all: Vec<(SystemTime, String)> = fs::read_dir(HOME.join("done"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|d| Some((d.metadata().ok()?.modified().ok()?, d.file_name().into_string().ok()?)))
        .filter(|(_, id)| is_id(id) && done(id).join("job.json").is_file())
        .collect();
    all.sort_by(|a, b| b.cmp(a));
    let old = |t: &SystemTime| t.elapsed().is_ok_and(|x| x.as_secs() > KEEP_DAYS * 86400);
    while let Some((_, id)) = all.pop_if(|x| old(&x.0)) {
        let _ = fs::remove_dir_all(done(&id));
    }
    all.into_iter().map(|x| x.1).collect()
}

/// the same after a job, once a day, for whoever never asks for the status
pub fn clean_up() {
    let last = fs::metadata(HOME.join("cleaned")).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    if last.is_none_or(|t| t.as_secs() > 86400) {
        finished();
    }
}

/// 4294967296.0 is a poor way to write a size
fn whole(v: &mut Value) {
    match v {
        Value::Number(n) if n.is_f64() => {
            if let Some(x) = n.as_f64().filter(|x| x.fract() == 0.0 && x.abs() < 9e15) {
                *v = json!(x as i64);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(whole),
        Value::Object(m) => m.values_mut().for_each(whole),
        _ => {}
    }
}

pub fn status(as_json: bool) -> Res<i32> {
    open_state()?;
    let cfg = config();
    let jobs = match locked().and_then(|_lock| sweep()) {
        Ok(jobs) => jobs,
        Err(_) => look()?.into_iter().filter(|x| x.1.is_none()).map(|x| x.0).collect(),
    };
    let recent = finished();
    crate::guest::prune();
    let plan = decide(&jobs, &cfg)?;
    let mut out = String::new();
    if as_json {
        let mut all = vec![];
        for j in &jobs {
            let mut v = serde_json::to_value(j)?;
            v["why"] = json!(plan.why(&j.id));
            all.push(v);
        }
        let mut v = json!({"load": load(), "available": memory().available, "outside": biggest_outside(), "config": cfg, "jobs": all});
        whole(&mut v);
        out = format!("{v}\n");
    } else {
        describe(&mut out, &jobs, &cfg, &plan, &recent);
    }
    let _ = std::io::stdout().write_all(out.as_bytes());
    Ok(0)
}

fn describe(out: &mut String, jobs: &[Job], cfg: &Config, plan: &crate::plan::Plan, recent: &[String]) {
    let mut line = |text: String| {
        out.push_str(&text);
        out.push('\n');
    };
    let (m, at) = (memory(), now());
    line(format!(
        "load {:.0} on {} cores, {} memory available, {} kept free, {} of {} swap free, {:.0}% of the last minute spent waiting for memory",
        load(),
        sys::cpus(),
        show_size(m.available),
        show_size(cfg.reserve),
        show_size(m.swap_free),
        show_size(m.swap_total),
        pressure("memory", "some", 60)
    ));
    let big: Vec<String> = biggest_outside()
        .iter()
        .map(|(name, n, size)| format!("{name}{} {}", if *n > 1 { format!(" x{n}") } else { String::new() }, show_size(*size as f64)))
        .collect();
    line(format!("biggest outside the queue: {}", big.join(", ")));
    if HOME.join("off").exists() {
        line("the queue is switched off. undo: stevedore on".into());
    }
    let own = own_slice();
    if let (Some(anon), Some(n), Some(most)) =
        (number(&own.join("memory.stat"), "anon "), number(&own.join("pids.current"), ""), number(&own.join("memory.max"), ""))
    {
        line(format!("the queue itself: {n} processes, {}, {} at most", show_size(anon), show_size(most)));
    }
    if let Some(q) = quiet_time() {
        line(format!("kept quiet for {}, {} left", q.label, show_time(q.until - at)));
    }
    for name in cfg.machines.keys() {
        if let Ok(Some(m)) = read_json::<Machine>(&rooms(&format!("{name}.json"))) {
            let state = if m.down {
                "can't be reached".into()
            } else {
                m.busy
                    .unwrap_or_else(|| format!("room for {} cores and {}", short(m.left.max(0.0), 6), show_size(m.spare.max(0.0).trunc())))
            };
            // they are only asked while a job waits that may go there
            let old = if at - m.at > 60.0 { ". asked again when a job may leave" } else { "" };
            line(format!("{name}: {state}, asked {} ago{old}", show_time(at - m.at)));
        }
    }
    let mut running: Vec<&Job> = jobs.iter().filter(|j| j.is(State::Running)).collect();
    running.sort_by(|a, b| a.started().total_cmp(&b.started()));
    for j in running {
        let ran = at - j.started();
        let used = j.machine.as_ref().map_or_else(|| show_size(anon_memory(&j.id)), |name| format!("on {name}"));
        line(format!(
            "  running {} {:6} {:24.24} {}c {used}/{} for {}{}{}",
            j.id,
            j.priority.name(),
            j.label,
            short(j.cores, 6),
            show_size(j.mem as f64),
            show_time(ran),
            if j.expect.is_some_and(|e| e != 0.0 && ran > e) { ", over its expected time" } else { "" },
            if client_alive(j) { "" } else { ", client gone" }
        ));
    }
    for j in in_order(jobs, at, cfg) {
        line(format!(
            "  waiting {} {:6} {:24.24} for {}: {}",
            j.id,
            j.priority.name(),
            j.label,
            show_time(at - j.submitted),
            plan.why(&j.id).unwrap_or("starting")
        ));
    }
    for id in recent.iter().take(5) {
        if let Some((j, r)) = read_json::<Job>(&done(id).join("job.json")).ok().flatten().and_then(|j| Some((j.clone(), j.result?))) {
            line(format!(
                "  done    {} {:24.24} exit {}, {}{}{}",
                j.id,
                j.label,
                r.exit,
                r.why,
                if r.unconfirmed { ", not confirmed" } else { "" },
                r.detail.map(|x| format!(", {x}")).unwrap_or_default()
            ));
        }
    }
}

/// what the overseer reads. it only ever reports
pub fn check() -> Res<i32> {
    open_state()?;
    tidy();
    let jobs: Vec<Job> = look()?.into_iter().filter(|x| x.1.is_none()).map(|x| x.0).collect();
    let plan = decide(&jobs, &config())?;
    let before: Vec<f64> = jobs.iter().map(|j| cpu_used(&j.id)).collect();
    if jobs.iter().any(|j| j.is(State::Running)) {
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    let (at, mut notes) = (now(), vec![]);
    for (i, j) in jobs.iter().enumerate() {
        let mut note = |text: String| notes.push(format!("{} {} (thread {}): {text}", j.id, j.label, j.owner.as_deref().unwrap_or("None")));
        if let Some(twin) = jobs[..i].iter().find(|x| x.label == j.label && x.cwd == j.cwd) {
            note(format!("same label and folder as {}, maybe submitted twice", twin.id));
        }
        if j.is(State::Queued) {
            let waited = at - j.submitted;
            if waited > 1800.0 {
                note(format!("waiting for {}, {}", show_time(waited), plan.why(&j.id).unwrap_or("starting")));
            }
            continue;
        }
        let ran = at - j.started();
        if !client_alive(j) {
            note(format!("its client is gone, running for {}", show_time(ran)));
        }
        if let Some(e) = j.expect.filter(|e| *e != 0.0 && ran > 2.0 * e) {
            note(format!("running for {}, expected {}", show_time(ran), show_time(e)));
        }
        let changed = |f: &str| {
            fs::metadata(live(&j.id).join(f)).ok()?.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok().map(|t| t.as_secs_f64())
        };
        let silent = at - ["stdout", "stderr", "started.json"].into_iter().filter_map(changed).reduce(f64::max).unwrap_or(j.started());
        if silent > 600.0 && j.machine.is_none() && cpu_used(&j.id) - before[i] < 0.04 {
            note(format!("no output for {} and no CPU use. Docker work doesn't show here", show_time(silent)));
        }
    }
    println!("{}", if notes.is_empty() { "nothing looks wrong".into() } else { notes.join("\n") });
    Ok(i32::from(!notes.is_empty()))
}

fn name(owner: &Option<String>) -> &str {
    owner.as_deref().unwrap_or("None")
}

pub fn hold(seconds: f64, label: Option<String>) -> Res<i32> {
    open_state()?;
    let lock = locked()?;
    if let Some(q) = quiet_time().filter(|q| q.owner != me()) {
        return Err(Fail::Exit(format!(
            "already kept quiet for {} by thread {}, {} left",
            q.label,
            name(&q.owner),
            show_time(q.until - now())
        )));
    }
    let length = seconds.min(7200.0);
    write_json(&HOME.join("quiet.json"), &Quiet { until: now() + length, label: label.unwrap_or_else(|| "a thread".into()), owner: me() })?;
    let running = sweep()?.into_iter().filter(|j| j.is(State::Running) && j.machine.is_none());
    drop(lock);
    let own = if me().is_some() { ", except your own jobs" } else { "" };
    println!("nothing new starts on this machine for {}{own}. end it early with: stevedore release", show_time(length));
    for j in running {
        println!("  still running {} {} for {}", j.id, j.label, show_time(now() - j.started()));
    }
    Ok(0)
}

pub fn release_hold(force: bool) -> Res<i32> {
    open_state()?;
    let _lock = locked()?;
    if let Some(q) = quiet_time().filter(|q| q.owner != me() && !force) {
        return Err(Fail::Exit(format!("thread {} asked for quiet for {}. ask it, or use --force", name(&q.owner), q.label)));
    }
    let _ = fs::remove_file(HOME.join("quiet.json"));
    Ok(0)
}

fn find(id: &str) -> Res<Job> {
    let job = if is_id(id) { job_json::<Job>(id, "job.json")? } else { None };
    job.ok_or_else(|| Fail::Exit(format!("no job {id}")))
}

/// for a job that still waits
pub fn change(id: &str, edit: impl FnOnce(&mut Job)) -> Res<i32> {
    open_state()?;
    let lock = locked()?;
    let mut job = find(id)?;
    if !job.is(State::Queued) {
        return Err(Fail::Exit(format!("{id} is not waiting")));
    }
    edit(&mut job);
    save(&job)?;
    drop(lock);
    ring(&HOME.join("bell"));
    Ok(0)
}

pub fn cancel(id: &str, force: bool, by: &str) -> Res<i32> {
    open_state()?;
    let _lock = locked()?;
    sweep()?;
    let mut job = find(id)?;
    if job.owner != me() && !force {
        return Err(Fail::Exit(match &job.owner {
            Some(owner) => format!("{id} belongs to another thread ({owner}). ask it, or use --force"),
            None => {
                format!("{id} was submitted without a thread's name. it is {} in {}. if that is yours, use --force", job.label, job.cwd)
            }
        }));
    }
    blame(&live(id), by);
    match job.state {
        State::Queued => finish(&job, stopped_result(&live(id), "cancelled"))?,
        State::Running => {
            // the flag covers a job whose scope doesn't exist yet
            job.cancel = true;
            save(&job)?;
            stop_scope(id);
        }
        State::Done => {}
    }
    Ok(0)
}

pub fn wait(id: &str) -> Res<i32> {
    client::join_slice(id);
    find(id)?;
    if job_file(id, "stdout").is_none() {
        return Err(Fail::Exit(format!("{id} has not started")));
    }
    let job = match client::follow(id, [0, 0]) {
        Err(Fail::Exit(why)) => {
            say(why);
            return Ok(OWN_FAILURE);
        }
        x => x?,
    };
    tidy();
    Ok(client::report(&job))
}
