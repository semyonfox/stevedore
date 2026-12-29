//! who starts where
use crate::machine::{Machine, core_claim, memory_claim};
use crate::state::*;
use std::collections::{BTreeMap, HashMap};

pub struct Plan {
    /// (job, machine), front of the queue first. "" is this machine
    pub start: Vec<(String, String)>,
    /// (job, why it waits), the same way
    pub why: Vec<(String, String)>,
}

impl Plan {
    pub fn machine_for(&self, id: &str) -> Option<&str> {
        self.start.iter().find(|x| x.0 == id).map(|x| x.1.as_str())
    }
    pub fn why(&self, id: &str) -> Option<&str> {
        self.why.iter().find(|x| x.0 == id).map(|x| x.1.as_str())
    }
}

/// lower goes first
fn rank(job: &Job, now: f64, cfg: &Config) -> (f64, f64) {
    (-(job.priority as u8 as f64 + (now - job.submitted) / cfg.age_step), job.submitted)
}

pub fn in_order<'a>(jobs: &'a [Job], now: f64, cfg: &Config) -> Vec<&'a Job> {
    let mut waiting: Vec<&Job> = jobs.iter().filter(|j| j.is(State::Queued)).collect();
    waiting.sort_by(|a, b| rank(a, now, cfg).partial_cmp(&rank(b, now, cfg)).unwrap_or(std::cmp::Ordering::Equal));
    waiting
}

/// how long it usually runs, or what the caller expects. zero says nothing
fn usual(job: &Job) -> Option<f64> {
    job.est.filter(|x| *x != 0.0).or(job.expect.filter(|x| *x != 0.0))
}

/// bytes a second to each machine, as last measured, and what past copies cost
pub struct Copies<'a> {
    pub known: &'a History,
    pub speeds: &'a HashMap<String, f64>,
}

pub const USUAL_SPEED: f64 = 30.0 * MB as f64;

/// how long sending this job to m would take, next to the others that leave through the same link
fn copy_seconds(job: &Job, m: &Machine, copies: &Copies, others: f64) -> f64 {
    let has = job.repo.as_ref().and_then(|r| m.has.get(r)).filter(|h| !h.is_empty());
    let install = job.travel.as_ref().and_then(|t| t.install.as_ref()).filter(|x| !x.is_empty());
    // "same" has this install already, "change" has another one of the same repository, "first" has nothing
    let kind = match (install, has) {
        (None, _) => "same",
        (i, Some(h)) if h.iter().any(|x| x.as_ref() == i) => "same",
        (_, Some(_)) => "change",
        _ => "first",
    };
    let about = copy_cost(job, kind, copies.known);
    about.fixed + about.bytes / copies.speeds.get(&m.name).copied().unwrap_or(USUAL_SPEED) * (others + 1.0)
}

/// what the last copy of this kind cost, or numbers to plan with before a repository has been sent once
pub fn copy_cost(job: &Job, kind: &str, known: &History) -> CopyCost {
    let (bytes, fixed) = match kind {
        "same" => (MB as f64, 8.0),
        "change" => (100.0 * MB as f64, 30.0),
        _ => (GB as f64, 60.0),
    };
    known.get(&copy_name(job, kind)).unwrap_or(CopyCost { bytes, fixed })
}

/// why this job may never go to this machine
fn refusal(job: &Job, m: &Machine) -> Option<String> {
    if m.name.is_empty() {
        return None;
    }
    let rules = m.rules.clone().unwrap_or_default();
    if !job.anywhere() {
        return Some("not marked --anywhere".into());
    }
    if job.avoid.contains(&m.name) {
        return Some("it failed to run there".into());
    }
    if rules.repeatable_only && !job.repeatable() {
        return Some("takes only --repeatable jobs".into());
    }
    if !rules.priorities.contains(&job.priority) {
        return Some(format!("takes only {} priority", rules.priorities.iter().map(|p| p.name()).collect::<Vec<_>>().join("/")));
    }
    if job.mem as f64 > rules.max_mem || job.cores > rules.max_cores {
        return Some("too big for it".into());
    }
    let needs = &job.travel.as_ref()?.needs;
    needs.iter().find(|t| !m.tools.contains(t)).map(|t| format!("has no {t}"))
}

pub fn plan(jobs: &[Job], cfg: &Config, mut machines: Vec<Machine>, copies: &Copies, now: f64) -> Plan {
    let mut out = Plan { start: vec![], why: vec![] };
    // room kept on a machine: for whom, and until when
    let mut kept: BTreeMap<String, (String, f64)> = BTreeMap::new();

    for job in in_order(jobs, now, cfg) {
        if job.held {
            out.why.push((job.id.clone(), "held".into()));
            continue;
        }
        let seconds = |m: &Machine| {
            let copy = if m.name.is_empty() { 0.0 } else { copy_seconds(job, m, copies, machines[0].sending) };
            copy + usual(job).unwrap_or(60.0) * m.crowd / m.speed
        };
        let refused: Vec<Option<String>> = machines.iter().map(|m| refusal(job, m)).collect();
        let mut allowed: Vec<(usize, f64)> =
            (0..machines.len()).filter(|i| refused[*i].is_none()).map(|i| (i, seconds(&machines[i]))).collect();
        allowed.sort_by(|a, b| a.1.total_cmp(&b.1));
        let blocked: Vec<(usize, Option<String>)> =
            allowed.iter().map(|&(i, takes)| (i, obstacle(job, &machines[i], machines[0].copies, takes, &kept, now))).collect();

        if let Some(&(i, _)) = blocked.iter().find(|x| x.1.is_none()) {
            if i > 0 {
                machines[0].copies -= 1.0;
                machines[0].sending += 1.0;
            }
            let m = &mut machines[i];
            m.left -= core_claim(job);
            m.spare -= memory_claim(job);
            if let Some(g) = m.guests.as_mut().filter(|_| job.guest) {
                g.left -= core_claim(job);
                g.spare -= memory_claim(job);
            }
            m.ids.push(job.id.clone());
            out.start.push((job.id.clone(), m.name.clone()));
            continue;
        }
        let mut reasons: Vec<(usize, &str)> = blocked.iter().map(|(i, p)| (*i, p.as_deref().unwrap_or(""))).collect();
        if job.anywhere() {
            reasons.extend(refused.iter().enumerate().filter_map(|(i, p)| Some((i, p.as_deref()?))));
        }
        let name = |i: usize| if machines[i].name.is_empty() { "here" } else { &machines[i].name };
        let many = reasons.len() > 1;
        let told: Vec<String> = reasons.iter().map(|&(i, p)| if many { format!("{}: {p}", name(i)) } else { p.into() }).collect();
        out.why.push((job.id.clone(), told.join("; ")));

        if now - job.submitted > cfg.head_patience {
            // keep room only where the queue's own jobs are in the way.
            // outside work has no known end, so waiting for it must not stop everyone
            for &(i, _) in &allowed {
                let m = &machines[i];
                if kept.contains_key(&m.name) || m.busy.is_some() {
                    continue;
                }
                if let Some(when) = free_at(job, m, jobs, now) {
                    kept.insert(m.name.clone(), (job.id.clone(), when));
                    break;
                }
            }
        }
    }
    out
}

fn obstacle(job: &Job, m: &Machine, copies: f64, takes: f64, kept: &BTreeMap<String, (String, f64)>, now: f64) -> Option<String> {
    let (busy, spare, left) = match m.guests.as_ref().filter(|_| job.guest) {
        // the machine's own jobs may have taken some of it in this same round
        Some(g) => (&g.busy, g.spare.min(m.spare), g.left.min(m.left)),
        None => (&m.busy, m.spare, m.left),
    };
    if busy.is_some() {
        return busy.clone();
    }
    if !m.name.is_empty() && copies < 1.0 {
        return Some("enough jobs are being sent already".into());
    }
    if let Some(q) = m.quiet.as_ref().filter(|_| m.name.is_empty())
        && job.owner.as_ref().is_none_or(|o| o.is_empty() || Some(o) != q.owner.as_ref())
    {
        return Some(format!("kept quiet for {}, {} left", q.label, show_time(q.until - now)));
    }
    if memory_claim(job) > spare {
        let kept = if m.reserve > 0.0 { format!(" after the reserve of {}", show_size(m.reserve)) } else { String::new() };
        return Some(format!("needs {} memory, {} spare{kept}", show_size(memory_claim(job)), show_size(spare.max(0.0).trunc())));
    }
    let alone = m.name.is_empty() && m.ids.is_empty() && !job.guest; // one job may always run here, however busy it is
    if core_claim(job) > left && !alone {
        let outside = if m.outside >= 1.0 { format!(" ({:.0} are busy outside the queue)", m.outside) } else { String::new() };
        return Some(format!(
            "needs {} cores, {} of {} left{outside}",
            short(core_claim(job), 6),
            short(left.max(0.0), 1),
            short(m.limit, 6)
        ));
    }
    // only jobs that have run before may slip in, not ones that merely say how long they take
    let in_time = |end: f64| job.est.is_some_and(|x| x != 0.0) && now + takes < end;
    kept.get(&m.name).filter(|x| !in_time(x.1)).map(|x| format!("room is being kept for {}, which has waited too long", x.0))
}

/// when the queue's own jobs will have made room, or None if they are not what is in the way
fn free_at(job: &Job, m: &Machine, jobs: &[Job], now: f64) -> Option<f64> {
    let (mut spare, mut left) = (m.spare, m.left);
    let end = |j: &Job| j.started() + usual(j).unwrap_or(600.0);
    let mut mine: Vec<&Job> = jobs.iter().filter(|j| j.is(State::Running) && j.machine.as_deref().unwrap_or("") == m.name).collect();
    mine.sort_by(|a, b| end(a).total_cmp(&end(b)));
    for j in mine {
        spare += memory_claim(j);
        left += core_claim(j);
        if memory_claim(job) <= spare && core_claim(job) <= left.max(m.limit) {
            return Some(now.max(end(j)));
        }
    }
    None
}

/// like %g: so many digits that matter, and no trailing zeros
pub fn short(x: f64, digits: usize) -> String {
    if x == 0.0 {
        return "0".into();
    }
    let science = format!("{x:.*e}", digits - 1);
    let (_, exp) = science.split_once('e').unwrap_or(("", "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if exp < -4 || exp >= digits as i32 {
        let head = science.split('e').next().unwrap_or("");
        let head = if head.contains('.') { head.trim_end_matches('0').trim_end_matches('.') } else { head };
        return format!("{head}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    let text = format!("{x:.*}", (digits as i32 - 1 - exp).max(0) as usize);
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').into() } else { text }
}
