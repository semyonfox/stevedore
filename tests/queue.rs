//! one machine
#![allow(unsafe_code)] // only to send signals
mod common;
use common::*;
use serde_json::json;
use std::fs;
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

#[test]
fn priority_order() {
    let q = Queue::new(json!({"pool": 100 * MB}));
    let block = q.fill();
    let mut all = vec![];
    for p in ["low", "normal", "high"] {
        all.push(q.ask(p).with(&["-p", p]).sh(format!("echo {p} >> {}", q.path("order").display())));
        q.queued(p);
    }
    q.free(block);
    all.iter_mut().for_each(|p| assert_eq!(p.code(), 0));
    assert_eq!(q.text("order"), "high\nnormal\nlow\n");
}

#[test]
fn low_priority_ages() {
    let q = Queue::new(json!({"pool": 100 * MB, "age_step": 1}));
    let order = q.path("order").display().to_string();
    let mut block = q.ask("block").sh("sleep 6");
    q.running("block");
    let mut low = q.ask("low").with(&["-p", "low"]).sh(format!("echo low >> {order}"));
    q.queued("low");
    nap(3.0);
    let mut high = q.ask("high").with(&["-p", "high"]).sh(format!("echo high >> {order}"));
    assert_eq!((block.code(), low.code(), high.code()), (0, 0, 0));
    assert_eq!(q.text("order"), "low\nhigh\n");
}

#[test]
fn no_overcommit() {
    let q = Queue::new(json!({"pool": 250 * MB, "cores": 3}));
    let mut all: Vec<_> = (0..7).map(|i| q.ask(&format!("j{i}")).sh("sleep 1")).collect();
    all.iter_mut().for_each(|p| assert_eq!(p.code(), 0));
    let spans: Vec<_> = (0..7).map(|i| span(&q.finished(&format!("j{i}")).expect("done"))).collect();
    let most = spans.iter().map(|t| spans.iter().filter(|s| s.0 <= t.0 && t.0 < s.1).count()).max();
    assert_eq!(most, Some(2));
}

#[test]
fn real_free_memory_gates() {
    let total =
        fs::read_to_string("/proc/meminfo").expect("meminfo").split_whitespace().nth(1).expect("total").parse::<u64>().expect("a number")
            * 1024;
    let q = Queue::new(json!({"reserve": total - 200 * MB}));
    let mut p = q.ask("big").sh("true");
    q.queued("big");
    nap(2.0);
    assert_eq!(q.jobs()["big"]["state"], "queued");
    q.set(json!({"reserve": 512 * MB, "max_memory_wait": 101, "max_memory_stall": 101, "no_swap_reserve": 0}));
    assert_eq!(p.code(), 0);
}

#[test]
fn front_job_is_not_starved() {
    let q = Queue::new(json!({"pool": 200 * MB, "head_patience": 1}));
    let mut a = q.ask("a").sh("sleep 5");
    q.running("a");
    let mut big = q.ask_mem("big", "200M").sh("true");
    q.queued("big");
    nap(1.5);
    let mut small = q.ask("small").sh("true");
    q.queued("small");
    assert_eq!((a.code(), big.code(), small.code()), (0, 0, 0));
    let at = |l| q.finished(l).expect("done")["started"].as_f64();
    assert!(at("big") < at("small"));
}

#[test]
fn memory_kill_is_contained() {
    let q = Queue::new(json!({}));
    let ok = q.ask("neighbour").sh("sleep 4; echo fine");
    q.running("neighbour");
    let hog = q.ask_mem("hog", "64M").sh("head -c 400M /dev/zero | tail").end();
    assert!(hog.code == 137 && hog.err.contains("own 64M limit"), "{} {}", hog.code, hog.err);
    let hog = q.ask_mem("careless", "64M").sh("head -c 400M /dev/zero | tail; exit 0").end();
    assert!(hog.code == 137 && hog.err.contains("own 64M limit"), "{} {}", hog.code, hog.err);
    let ok = ok.end();
    assert_eq!((ok.code, ok.out.as_str()), (0, "fine\n"));
}

#[test]
fn killed_client_keeps_the_result() {
    let q = Queue::new(json!({}));
    let mut p = q.ask("work").sh("echo before; sleep 3; echo after; exit 9");
    let job = q.running("work");
    p.signal(libc::SIGKILL);
    p.code();
    for _ in 0..2 {
        let done = q.tell(&["wait", id(&job)]);
        assert_eq!((done.code, done.out.as_str()), (9, "before\nafter\n"));
    }
}

#[test]
fn killed_waiting_client_never_runs() {
    let q = Queue::new(json!({"pool": 100 * MB}));
    let mut block = q.ask("block").sh("sleep 3");
    q.running("block");
    let p = q.ask("ghost").sh(format!("touch {}", q.path("ghost").display()));
    q.queued("ghost");
    p.signal(libc::SIGKILL); // not reaped until later, so it stays around as a zombie
    assert_eq!((block.code(), q.ask("next").sh("true").code()), (0, 0));
    assert_eq!(q.finished("ghost").expect("filed")["result"]["why"], "abandoned");
    assert!(!q.path("ghost").exists());
}

fn alive(pid: &str) -> bool {
    Path::new("/proc").join(pid.trim()).exists()
}

#[test]
fn cancel_stops_the_whole_tree() {
    let q = Queue::new(json!({}));
    let p = q.ask("tree").sh(format!("setsid sleep 300 & echo $! > {}; sleep 300", q.path("pid").display()));
    q.running("tree");
    let pid = until("a pid", 20.0, || Some(q.text("pid")).filter(|t| !t.is_empty()));
    p.signal(libc::SIGTERM);
    let end = p.end();
    assert!(end.code == 143 && end.err.contains(&format!("(pid {})", std::process::id())), "{}", end.err); // it says who did it
    q.until("it is all gone", |jobs| jobs.is_empty() && !alive(&pid));
}

#[test]
fn cancel_at_any_moment() {
    let q = Queue::new(json!({}));
    let mut all: Vec<_> = (0..8)
        .map(|i| {
            let p = q.ask(&format!("c{i}")).sh("sleep 300");
            nap(0.05 + 0.1 * i as f64);
            p.signal(libc::SIGTERM);
            p
        })
        .collect();
    let codes: Vec<i32> = all.iter_mut().map(|p| p.code()).collect();
    assert!(codes.iter().all(|c| [143, -libc::SIGTERM].contains(c)), "{codes:?}"); // the earliest signal can beat our own start
    q.settled();
}

#[test]
fn leftover_daemon_frees_its_claim() {
    let q = Queue::new(json!({}));
    let mut p = q.ask("d").sh(format!("setsid sleep 300 >/dev/null 2>&1 & echo $! > {}", q.path("pid").display()));
    assert_eq!(p.code(), 0);
    until("it is gone", 40.0, || (!alive(&q.text("pid"))).then_some(()));
}

#[test]
fn stubborn_leftover_keeps_its_claim_until_gone() {
    let q = Queue::new(json!({"pool": 100 * MB}));
    let pid = q.path("pid").display().to_string();
    let mut p = q.ask("d").sh(format!("setsid bash -c 'trap \"\" TERM; echo $$ > {pid}; while :; do sleep 1; done' >/dev/null 2>&1 & while [ ! -s {pid} ]; do sleep 0.1; done; exit 6"));
    assert_eq!(p.code(), 6);
    assert_eq!(q.ask("after").sh(format!("! kill -0 {}", q.text("pid").trim())).code(), 0);
}

#[test]
fn cancel_while_launching() {
    let q = Queue::new(json!({}));
    let path = slow_launch(&q, "sleep 2");
    let mut p = q.ask("p").env("PATH", path).sh(format!("touch {}", q.path("ran").display()));
    let job = q.running("p");
    assert_eq!(q.tell(&["cancel", id(&job)]).code, 0);
    assert_eq!(p.code(), 143);
    assert!(!q.path("ran").exists() && q.jobs().is_empty());
}

#[test]
fn config_broken_after_launch() {
    let q = Queue::new(json!({}));
    let path = slow_launch(&q, "sleep 2");
    let mut p = q.ask("p").env("PATH", path).sh(format!("echo x >> {}; sleep 1; exit 7", q.path("count").display()));
    q.running("p");
    fs::write(q.path("config.json"), "{broken").expect("written");
    assert_eq!((p.code(), q.text("count").as_str()), (7, "x\n"));
    q.set(json!({}));
    assert!(q.jobs().is_empty());
}

#[test]
fn check_reports_trouble() {
    let q = Queue::new(json!({}));
    assert_eq!(q.tell(&["check"]).code, 0);
    let mut p = q.ask("p").with(&["--expect", "1s"]).sh("sleep 8");
    let mut twin = q.ask("p").sh("sleep 8");
    q.running("p");
    nap(3.0);
    p.signal(libc::SIGKILL);
    p.code();
    let got = q.tell(&["check"]);
    assert_eq!(got.code, 1);
    for text in ["client is gone", "expected 1s", "maybe submitted twice"] {
        assert!(got.out.contains(text), "{}", got.out);
    }
    twin.code();
}

#[test]
fn output_and_codes() {
    let q = Queue::new(json!({}));
    let blob = q.path("blob").display().to_string();
    assert!(Command::new("sh").args(["-c", &format!("head -c 20M /dev/urandom > {blob}")]).status().expect("made").success());
    let mut p = q.ask_mem("blob", "300M").sh(format!("cat {blob}; head -c 1M {blob} >&2"));
    let whole = Command::new("cmp").arg("-").arg(&blob).stdin(p.0.stdout.take().expect("open")).spawn();
    let mut few = q.path("few");
    few.set_extension("err");
    std::io::copy(p.0.stderr.as_mut().expect("open"), &mut File::create(&few).expect("made")).expect("copied");
    assert!(whole.expect("cmp").wait().expect("ended").success());
    assert_eq!(p.code(), 0);
    let (sent, came) = (fs::read(&blob).expect("read"), fs::read(&few).expect("read"));
    assert!(came.windows(MB as usize).any(|w| w == &sent[..MB as usize]));
    for (command, code) in [("exit 0", 0), ("exit 1", 1), ("exit 125", 125), ("kill -9 $$", 137), ("kill -11 $$", 139)] {
        assert_eq!(q.ask("c").sh(command).end().code, code, "{command}");
    }
    let missing = q.ask("m").argv(&["no-such-program"]).end();
    assert!(missing.code == 127 && missing.err.contains("not found"), "{}", missing.err);
}

#[test]
fn instant_jobs_side_by_side() {
    let q = Queue::new(json!({}));
    let all: Vec<_> = (0..25).map(|i| q.ask(&format!("i{i}")).sh(format!("echo {i}; exit 4"))).collect();
    for (i, p) in all.into_iter().enumerate() {
        let r = p.end();
        assert_eq!((r.code, r.out), (4, format!("{i}\n")), "{}", r.err);
    }
}

#[test]
fn broken_queue_is_loud_and_never_runs_it() {
    let q = Queue::new(json!({}));
    let touch = format!("touch {}", q.path("ran").display());
    fs::write(q.path("live"), "in the way").expect("written");
    let r = q.ask("a").sh(&touch).end();
    assert!(r.code == 125 && r.err.contains("DID NOT RUN"), "{}", r.err);
    fs::remove_file(q.path("live")).expect("removed");
    let r = q.ask("b").env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nope").env("XDG_RUNTIME_DIR", "/nope").sh(&touch).end();
    assert!(r.code == 125 && r.err.contains("DID NOT RUN"), "{}", r.err);
    assert!(!q.path("ran").exists() && q.jobs().is_empty());
}

/// a lock held too long must never let a command out of its limits
#[test]
fn broken_queue_waits_then_runs_inside() {
    let q = Queue::new(json!({"lock_wait": 1, "pool": 300 * MB}));
    let all: Vec<_> = (0..6).map(|i| q.ask(&format!("w{i}")).sh("cat /proc/self/cgroup")).collect();
    let lock = File::create(q.path("lock")).expect("made");
    lock.lock().expect("locked");
    nap(5.0);
    drop(lock);
    let mut said = 0;
    for p in all {
        let r = p.end();
        assert!(r.code == 0 && r.out.contains("app-jobq.slice"), "{} {} {}", r.code, r.out, r.err);
        said += r.err.contains("slow or in trouble") as i32;
    }
    assert!(said > 0);
}

#[test]
fn waiting_clients_leave_the_lock_alone() {
    let q = Queue::new(json!({"pool": 100 * MB, "lock_wait": 1}));
    let block = q.fill();
    let p = q.ask("p").sh("exit 3");
    q.queued("p");
    nap(1.0);
    let lock = File::create(q.path("lock")).expect("made");
    lock.lock().expect("locked");
    nap(4.0);
    drop(lock);
    q.free(block);
    let r = p.end();
    assert!(r.code == 3 && !r.err.contains("trouble"), "{}", r.err);
}

#[test]
fn broken_config_falls_back_to_safe_defaults() {
    let q = Queue::new(json!({}));
    fs::write(q.path("config.json"), "{broken").expect("written");
    let r = q.ask("p").sh("cat /proc/self/cgroup").end();
    assert!(r.code == 0 && r.out.contains("app-jobq.slice") && r.err.contains("using the defaults"), "{}", r.err);
}

#[test]
fn systemd_refusing_once_goes_back_in_line() {
    let q = Queue::new(json!({}));
    let tried = q.path("tried").display().to_string();
    let path = slow_launch(&q, &format!("[ -e {tried} ] || {{ touch {tried}; echo busy >&2; exit 1; }}"));
    let r = q.ask("p").env("PATH", path).sh(format!("echo x >> {}; exit 4", q.path("count").display())).end();
    assert!(r.code == 4 && r.err.contains("back in line") && q.text("count") == "x\n", "{}", r.err);
}

#[test]
fn closed_output_runs_once_and_cleans_up() {
    let q = Queue::new(json!({}));
    let mut p = q.ask("p").sh(format!("echo x >> {}; sleep 1; yes | head -c 5000000; sleep 300", q.path("count").display()));
    drop((p.0.stdout.take(), p.0.stderr.take()));
    p.code();
    q.settled();
    assert!(["", "x\n"].contains(&q.text("count").as_str())); // the cancel may land before the first line
    let line = format!("{STEVEDORE} run -m 100M -- sh -c 'echo x >> {}; exit 4' >&- 2>&-", q.path("both").display());
    assert_eq!(Command::new("sh").args(["-c", &line]).envs(&q.env).status().expect("ran").code(), Some(4));
    assert_eq!(q.text("both"), "x\n");
}

#[test]
fn scope_killed_from_outside_is_reported() {
    let q = Queue::new(json!({}));
    let p = q.ask("p").sh("echo partial; sleep 300");
    let job = q.running("p");
    until("its first line", 20.0, || (!q.text(&format!("live/{}/stdout", id(&job))).is_empty()).then_some(()));
    assert!(
        Command::new("systemctl")
            .args(["--user", "kill", "-s", "KILL", &format!("jobq-{}.scope", id(&job))])
            .status()
            .expect("ran")
            .success()
    );
    let r = p.end();
    assert!((r.code, r.out.as_str()) == (125, "partial\n") && r.err.contains("vanished"), "{} {} {}", r.code, r.out, r.err);
}

#[test]
fn state_left_by_a_reboot_is_settled() {
    let q = Queue::new(json!({"pool": 100 * MB}));
    assert_eq!(q.ask("real").sh("echo kept; exit 5").code(), 5);
    let real = q.finished("real").expect("done");
    // after a reboot: a finished job nobody filed, one that was running and one that was waiting
    for (name, state) in [("aaaaaa", "running"), ("bbbbbb", "running"), ("cccccc", "queued")] {
        let d = q.path("live").join(name);
        fs::create_dir(&d).expect("made");
        let mut job = real.clone();
        job.as_object_mut().expect("a job").remove("result");
        for (k, v) in
            [("pid", json!(4194303)), ("pid_start", json!(1)), ("id", json!(name)), ("label", json!(name)), ("state", json!(state))]
        {
            job[k] = v;
        }
        fs::write(d.join("job.json"), job.to_string()).expect("written");
        if state == "running" {
            for (file, text) in [("started.json", "{}"), ("stdout", "old\n"), ("stderr", "")] {
                fs::write(d.join(file), text).expect("written");
            }
        }
    }
    fs::write(q.path("live/aaaaaa/result.json"), real["result"].to_string()).expect("written");
    let half = q.path("live/dddddd"); // settled, but the client died before moving it
    fs::create_dir(&half).expect("made");
    let mut job = real.clone();
    (job["id"], job["label"]) = (json!("dddddd"), json!("dddddd"));
    fs::write(half.join("job.json"), job.to_string()).expect("written");
    assert_eq!(q.ask("next").sh("true").code(), 0);
    assert!(q.finished("dddddd").is_some() && q.jobs().is_empty());
    let why = ["aaaaaa", "bbbbbb", "cccccc"].map(|n| q.finished(n).expect("filed")["result"]["why"].clone());
    assert_eq!(why, ["exited", "lost", "abandoned"]);
    let done = q.tell(&["wait", "aaaaaa"]);
    assert_eq!((done.code, done.out.as_str()), (5, "old\n"));
}

/// many clients of different sizes, some of them cancelled or killed on the way
#[test]
fn soak() {
    let pool = 400 * MB;
    let q = Queue::new(json!({"pool": pool, "cores": 6}));
    let began = Instant::now();
    let mut n = 7u64; // the same mix every time
    let mut pick = |of: u64| {
        n = n.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (n >> 33) % of
    };
    let mut all: Vec<_> = (0..25)
        .map(|i| {
            let (mem, code) = (["64M", "100M", "130M", "250M"][pick(4) as usize], pick(4) as i32);
            let text = format!("echo start-{i}; sleep 0.{}; echo end-{i}; exit {code}", pick(10));
            let p = q.ask_mem(&format!("s{i}"), mem).with(&["-p", ["low", "normal", "high"][pick(3) as usize]]).sh(text);
            let signal = [None, None, None, None, Some(libc::SIGTERM), Some(libc::SIGKILL)][pick(6) as usize];
            (p, code, signal, 0.5 + pick(85) as f64 / 10.0, false)
        })
        .collect();
    while all.iter_mut().any(|x| !x.0.over()) {
        for (p, _, signal, at, sent) in &mut all {
            if let Some(s) = signal.filter(|_| !*sent && began.elapsed().as_secs_f64() > *at) {
                *sent = true;
                p.signal(s);
            }
        }
        let claimed: u64 = q.jobs().values().filter(|j| j["state"] == "running").filter_map(|j| j["mem"].as_u64()).sum();
        assert!(claimed <= pool);
        nap(0.2);
    }
    for (i, (p, code, signal, ..)) in all.into_iter().enumerate() {
        let r = p.end();
        match signal {
            None => assert_eq!((r.code, r.out), (code, format!("start-{i}\nend-{i}\n")), "{}", r.err),
            Some(s) => assert!([code, 143, -s].contains(&r.code), "{i} {}", r.code),
        }
        // a job that was let run has its result, whoever died
        q.settled();
        if let Some(j) = q.finished(&format!("s{i}")).filter(|j| j["result"]["why"] == "exited") {
            assert_eq!(j["result"]["exit"], code);
        }
    }
}

#[test]
fn nothing_secret_is_stored() {
    let q = Queue::new(json!({}));
    assert_eq!(q.ask("a").env("TOK", "hunter2-env").argv(&["bash", "-c", "test \"$TOK\" = hunter2-env", "hunter2-arg"]).code(), 0);
    assert_eq!(
        Command::new(STEVEDORE).args(["run", "-m", "100M", "--", "true", "hunter2"]).envs(&q.env).status().expect("ran").code(),
        Some(0)
    );
    assert_eq!(Command::new("grep").args(["-r", "hunter2"]).arg(&q.home).stdout(Stdio::null()).status().expect("ran").code(), Some(1));
}

/// newer versions of systemd-run expand $$ and ${X} in arguments unless told not to
#[test]
fn command_reaches_the_shell_unchanged() {
    let q = Queue::new(json!({}));
    let r = q.ask("p").argv(&["printf", "%s|", "$$", "${HOME}", "$HOME", "%h", "a b", "", "*", "--now"]).end();
    assert_eq!(r.out, "$$|${HOME}|$HOME|%h|a b||*|--now|");
}

#[test]
fn nested_run_does_not_deadlock() {
    let q = Queue::new(json!({"pool": 100 * MB}));
    assert_eq!(q.ask("p").argv(&[STEVEDORE, "run", "--", "bash", "-c", "exit 5"]).code(), 5);
}

#[test]
fn a_person_can_step_in() {
    let mut q = Queue::new(json!({"pool": 100 * MB}));
    q.env.insert("STEVEDORE_OWNER".into(), "one".into());
    let order = q.path("order").display().to_string();
    let mut block = q.ask("block").sh("sleep 4");
    q.running("block");
    let mut a = q.ask("a").sh(format!("echo a >> {order}"));
    let mut b = q.ask("b").sh(format!("echo b >> {order}"));
    let (ja, jb) = (q.queued("a"), q.queued("b"));
    q.tell(&["hold", id(&ja)]);
    q.tell(&["prio", id(&jb), "low"]);
    assert_eq!((block.code(), b.code(), a.over()), (0, 0, false));
    q.tell(&["release", id(&ja)]);
    assert_eq!((a.code(), q.text("order").as_str()), (0, "b\na\n"));
    let c = q.ask("c").sh("sleep 300");
    let jc = q.running("c");
    q.env.insert("STEVEDORE_OWNER".into(), "another".into());
    let refused = q.tell(&["cancel", id(&jc)]);
    assert!(refused.code != 0 && refused.err.contains("one"), "{}", refused.err);
    assert_eq!(q.tell(&["cancel", "--force", id(&jc)]).code, 0);
    let end = c.end();
    assert!(end.code == 143 && end.err.contains("in thread another"), "{}", end.err);
    assert!(q.tell(&["status"]).out.contains("in thread another") && q.tell(&["wait", id(&jc)]).err.contains("in thread another"));
}

#[test]
fn quiet_time_ends_by_itself() {
    let mut q = Queue::new(json!({}));
    q.env.insert("STEVEDORE_OWNER".into(), "deployer".into());
    assert_eq!(q.tell(&["hold", "--for", "6s", "--label", "deploy"]).code, 0);
    let began = Instant::now();
    let mut own = q.ask("own").sh("true");
    q.env.insert("STEVEDORE_OWNER".into(), "someone".into());
    let mut other = q.ask("other").sh("true");
    assert!(q.tell(&["release"]).err.contains("deployer"));
    assert_eq!(own.code(), 0);
    assert!(began.elapsed().as_secs_f64() < 4.0);
    assert_eq!(other.code(), 0);
    assert!(began.elapsed().as_secs_f64() > 5.0);
}

#[test]
fn nothing_starts_under_memory_pressure() {
    let q = Queue::new(json!({"max_memory_wait": -1}));
    let mut p = q.ask("a").sh("true");
    nap(3.0);
    let job = q.queued("a");
    assert!(job["state"] == "queued" && job["why"].as_str().is_some_and(|w| w.contains("pressure")), "{job}");
    q.set(json!({"max_memory_wait": 101, "max_memory_stall": 101, "reserve": 512 * MB, "no_swap_reserve": 0}));
    assert_eq!(p.code(), 0);
}

#[test]
fn past_runs_let_more_in() {
    let q = Queue::new(json!({"pool": 700 * MB}));
    for _ in 0..2 {
        // the first pair can't overlap, 400M each. the second one is known to need little
        let mut pair = [q.ask_mem("same", "400M").sh("sleep 2"), q.ask_mem("same", "400M").sh("sleep 2")];
        pair.iter_mut().for_each(|p| assert_eq!(p.code(), 0));
    }
    let mut jobs: Vec<serde_json::Value> = fs::read_dir(q.path("done"))
        .expect("done")
        .flatten()
        .map(|d| serde_json::from_str(&fs::read_to_string(d.path().join("job.json")).expect("read")).expect("a job"))
        .collect();
    jobs.sort_by(|a, b| a["started"].as_f64().partial_cmp(&b["started"].as_f64()).expect("numbers"));
    let s: Vec<_> = jobs.iter().map(span).collect();
    assert!(s[1].0 > s[0].1 - 0.5 && s[3].0 < s[2].1, "{s:?}");
    assert!(jobs[3]["need"].as_u64() < Some(100 * MB) && jobs[3]["mem"] == 400 * MB);
}

/// a command nobody ran before is planned with what jobs in general use, and may still use all it asked for
#[test]
fn first_runs_learn_from_the_others() {
    let q = Queue::new(json!({"pool": 700 * MB}));
    fs::write(q.path("history.json"), json!({"shares": vec![(0.1, 0.2); 40]}).to_string()).expect("written");
    let mut pair = [q.ask_mem("a", "400M").sh("sleep 3; head -c 200M /dev/zero | tail > /dev/null"), q.ask_mem("b", "400M").sh("sleep 3")];
    pair.iter_mut().for_each(|p| assert_eq!(p.code(), 0));
    let [a, b] = ["a", "b"].map(|l| span(&q.finished(l).expect("done")));
    assert!(a.0 < b.1 && b.0 < a.1, "{a:?} {b:?}");
}

/// kills every queue client on this machine, whoever started it: cargo test --test queue -- --ignored off_stops
#[test]
#[ignore = "stops the whole queue on this machine"]
fn off_stops_everything_but_the_jobs() {
    let q = Queue::new(json!({"pool": 150 * MB}));
    let mut job = q.ask("job").sh("sleep 4; echo fine; exit 3");
    let running = q.running("job");
    let mut waiting: Vec<_> = (0..5).map(|_| q.ask("w").sh("true")).collect();
    nap(2.0);
    assert_eq!(q.tell(&["off"]).code, 0);
    assert_eq!(job.code(), -9);
    waiting.iter_mut().for_each(|p| assert_eq!(p.code(), -9));
    let late = q.ask("late").sh(format!("touch {}", q.path("ran").display())).end();
    assert!(late.code == 125 && late.err.contains("DID NOT RUN") && !q.path("ran").exists());
    nap(4.0);
    q.tell(&["on"]);
    let done = q.tell(&["wait", id(&running)]);
    assert_eq!((done.code, done.out.as_str()), (3, "fine\n"));
}

/// what the hook answers when an agent is about to run this
fn guarded(q: &Queue, line: &str) -> Option<String> {
    use std::io::Write;
    let mut c = q.command();
    let mut p = c.arg("guard").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("started");
    p.stdin.take().expect("open").write_all(json!({"tool_input": {"command": line}}).to_string().as_bytes()).expect("told");
    let out = Proc(p).end().out;
    let answer = &serde_json::from_str::<serde_json::Value>(&out).ok()?["hookSpecificOutput"];
    assert_eq!(answer["permissionDecision"], "deny");
    Some(answer["permissionDecisionReason"].as_str().expect("why").into())
}

#[test]
fn guard_stops_heavy_work_outside_the_queue() {
    let q = Queue::new(json!({}));
    for (line, instead) in [
        ("pnpm test", "stevedore run -- pnpm test"),
        ("cd app && CI=1 npx vitest run a | tail -5", "cd app && CI=1 stevedore run -- npx vitest run a | tail -5"),
        ("timeout 90 nice -n 5 cargo build --release", "stevedore run -- timeout 90 nice -n 5 cargo build --release"),
        ("for p in a b; do (go test -v ./$p); done", "for p in a b; do (stevedore run -- go test -v ./$p); done"),
        ("bash -c 'cd x; npm run build'", "stevedore run -- bash -c 'cd x; npm run build'"),
        ("node ./node_modules/typescript/bin/tsc -p .", "stevedore run -- node ./node_modules/typescript/bin/tsc -p ."),
        ("pnpm install --frozen-lockfile 2>&1 | tail -1", "stevedore run -- pnpm install --frozen-lockfile 2>&1 | tail -1"),
        ("timeout 80 npm i --silent playwright-core@1.62.0; ls", "stevedore run -- timeout 80 npm i --silent playwright-core@1.62.0; ls"),
        ("go build ./... && go vet ./a", "stevedore run -- go build ./... && go vet ./a"),
        ("go vet ./a && go test -p 2 -run 'A|B' ./a", "go vet ./a && stevedore run -- go test -p 2 -run 'A|B' ./a"),
        ("ffmpeg -loop 1 -i one.png -t 5 out.mp4", "stevedore run -- ffmpeg -loop 1 -i one.png -t 5 out.mp4"),
        ("ffmpeg -i shot-%03d.png out.webp", "stevedore run -- ffmpeg -i shot-%03d.png out.webp"),
        ("ffmpeg -i in.gif out.webp", "stevedore run -- ffmpeg -i in.gif out.webp"),
        ("ffmpeg -i $s -c:v libx264 $o", "stevedore run -- ffmpeg -i $s -c:v libx264 $o"),
        ("node --test 'tests/*.ts'", "stevedore run -- node --test 'tests/*.ts'"),
        ("2>err node --test a.ts b.ts > out", "2>err stevedore run -- node --test a.ts b.ts > out"),
        ("node --test tests", "stevedore run -- node --test tests"),
        ("node --test --watch a.test.ts", "stevedore run -- node --test --watch a.test.ts"),
        ("cat > a <<'E'\nvitest run\nE\npnpm --filter web lint", "cat > a <<'E'\nvitest run\nE\nstevedore run -- pnpm --filter web lint"),
    ] {
        let why = guarded(&q, line).unwrap_or_default();
        assert!(why.contains(&format!("\n{instead}\n")), "{line}: {why}");
    }
    for line in [
        "stevedore run -m 2G -- pnpm test",
        "ssh other 'pnpm test'",
        "grep -rn 'pnpm test' . | head",
        "git commit -m \"run pnpm test; cargo build\"",
        "cat <<E\npnpm test\nE",
        "echo hi # then pnpm test",
        "pnpm dev",
        "tsc --version",
        "ffmpeg -v error -y -i $s -vf scale=iw*$2:-2 -c:v libwebp -quality $3 $1.webp",
        "nice ffmpeg -y -threads 1 -i a.png -i b.png -filter_complex '[0][1]hstack' sheet.jpg",
        "ffmpeg -ss 3 -i film.mp4 -frames:v 1 shot.jpg",
        "node --test server/calendar-time.test.ts 2>&1 | grep -E 'pass|fail' | head -8",
        "ffmpeg -i a.png b.jpg >/dev/null 2>&1",
        "go vet . && stevedore run -c 2 -m 800M -- go test ./... 2>&1 | tail -15",
        "git status -s | head -3",
        "python3 - <<'E'\nprint(1)\nE",
        "ls node_modules/.bin/vitest",
        "an unfinished ' quote pnpm test",
    ] {
        assert_eq!(guarded(&q, line), None, "{line}");
    }
    let endless = "npx ".repeat(16_000) + "tsc";
    let began = Instant::now();
    assert_eq!(guarded(&q, &endless), None);
    assert!(began.elapsed().as_secs_f64() < 2.0);
    // a queue that is off can't be the reason that nothing runs
    q.touch("off");
    assert_eq!(guarded(&q, "pnpm test"), None);
}
