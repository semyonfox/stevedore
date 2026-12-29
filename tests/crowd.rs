//! a hundred waiting clients, whose cost has to stay flat. they measure the whole queue, so run them one at a time:
//! cargo test --test crowd -- --ignored --test-threads=1
#![allow(unsafe_code)] // only to send signals
mod common;
use common::*;
use serde_json::json;
use std::fs;
use std::process::{Child, Command};
use std::time::Instant;

fn crowd(answer: &str, seconds: f64, starve: bool) {
    let q = {
        let mut q = Queue::new(json!({"machines": {"far": {}}, "pool": 150 * MB, "cores": 1}));
        script(&q.path("bin/ssh"), &format!("#!/bin/bash\necho x >> {}\n{answer}\n", q.path("asked").display()));
        q.env.insert("PATH".into(), format!("{}:{}", q.path("bin").display(), std::env::var("PATH").expect("PATH")));
        q
    };
    let repo = q.path("repo");
    assert!(Command::new("git").args(["init", "-q"]).arg(&repo).status().expect("git").success());
    fs::write(repo.join("a"), "a").expect("written");
    let block = q.fill();
    let burners = if starve { std::thread::available_parallelism().map_or(4, |n| n.get()) * 8 } else { 0 };
    let mut burners: Vec<Child> =
        (0..burners).map(|_| Command::new("timeout").args(["140", "sh", "-c", "while :; do :; done"]).spawn().expect("started")).collect();
    let mut all: Vec<Proc> = (0..100).map(|i| q.ask(&format!("w{i}")).with(&["--anywhere"]).at(&repo).sh("true")).collect();
    let look = || {
        let pids = processes_of(&q.home);
        let own = |pid: &i32| -> u64 {
            let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
            status.lines().find_map(|l| l.strip_prefix("RssAnon:")?.split_whitespace().next()?.parse().ok()).unwrap_or(0)
        };
        (pids.len(), pids.iter().map(own).sum::<u64>() >> 10)
    };
    let began = Instant::now();
    until("they are all in line", 75.0, || (q.jobs().len() >= 101).then_some(()));
    nap(5.0); // the last ones are still falling asleep
    let mut calm = vec![];
    let from = Instant::now();
    while from.elapsed().as_secs_f64() < seconds {
        calm.push(look());
        nap(1.0);
    }
    burners.iter_mut().for_each(|b| drop(b.kill().and_then(|()| b.wait())));
    let calls = q.text("asked").lines().count();
    let (procs, mem): (Vec<usize>, Vec<u64>) = calm.into_iter().unzip();
    let range = |v: &[u64]| (v.iter().min().copied().unwrap_or(0), v.iter().max().copied().unwrap_or(0));
    let (p, m) = (range(&procs.iter().map(|x| *x as u64).collect::<Vec<_>>()), range(&mem));
    println!("{} to {} processes, {} to {}M, {calls} calls in {:.0}s", p.0, p.1, m.0, m.1, began.elapsed().as_secs_f64());
    assert!(p.1 - p.0 <= 6 && p.1 < 115 && m.1 < 150, "{p:?} {m:?}");
    assert!(calls as f64 <= 2.0 + began.elapsed().as_secs_f64() / 10.0);
    all[0].signal(libc::SIGKILL); // whoever is the lookout, the rest carry on
    all[0].code();
    all[1..].iter().for_each(|p| p.signal(libc::SIGTERM));
    assert!(all[1..].iter_mut().all(|p| [143, -15].contains(&p.code())));
    q.until("nothing waits", |jobs| jobs.len() == 1);
    q.free(block);
}

#[test]
#[ignore = "measures the whole queue"]
fn hundred_waiting() {
    crowd("echo '{\"down\": true}'", 14.0, false);
}

#[test]
#[ignore = "measures the whole queue"]
fn hundred_waiting_and_a_slow_machine() {
    crowd("sleep 8; echo '{\"down\": true}'", 14.0, false);
}

#[test]
#[ignore = "measures the whole queue"]
fn hundred_waiting_and_a_dead_machine() {
    crowd("trap '' TERM; while :; do sleep 100; done", 25.0, false);
}

#[test]
#[ignore = "measures the whole queue"]
fn hundred_waiting_and_an_answer_after_30s() {
    crowd("sleep 30; echo '{\"down\": false}'", 40.0, false);
}

#[test]
#[ignore = "measures the whole queue"]
fn hundred_waiting_on_a_starved_processor() {
    crowd("sleep 100", 14.0, true);
}
