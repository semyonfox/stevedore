//! tiny real jobs. each test has a queue of its own, so they run side by side
#![allow(dead_code)]
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

pub const STEVEDORE: &str = env!("CARGO_BIN_EXE_stevedore");
pub const MB: u64 = 1 << 20;

pub fn nap(seconds: f64) {
    std::thread::sleep(Duration::from_secs_f64(seconds));
}

/// whatever `check` gives, as soon as it gives something
pub fn until<T>(what: &str, limit: f64, mut check: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs_f64(limit);
    loop {
        if let Some(got) = check() {
            return got;
        }
        assert!(Instant::now() < end, "never happened: {what}");
        nap(0.1);
    }
}

pub struct Queue {
    pub home: PathBuf,
    pub env: BTreeMap<String, String>,
}

pub struct Out {
    pub code: i32,
    pub out: String,
    pub err: String,
}

pub struct Proc(pub Child);

impl Proc {
    pub fn signal(&self, signal: i32) {
        unsafe { libc::kill(self.0.id() as i32, signal) };
    }
    pub fn code(&mut self) -> i32 {
        let end = self.0.wait().expect("ended");
        end.code().unwrap_or_else(|| -end.signal().unwrap_or(0))
    }
    pub fn over(&mut self) -> bool {
        self.0.try_wait().expect("known").is_some()
    }
    /// everything it writes from here on, and its exit code
    pub fn end(mut self) -> Out {
        let (mut a, mut b) = (self.0.stdout.take(), self.0.stderr.take());
        let reader = std::thread::spawn(move || {
            let mut text = vec![];
            a.as_mut().map(|a| a.read_to_end(&mut text));
            text
        });
        let mut err = vec![];
        b.as_mut().map(|b| b.read_to_end(&mut err));
        let out = reader.join().expect("read");
        let code = self.code();
        Out { code, out: String::from_utf8_lossy(&out).into(), err: String::from_utf8_lossy(&err).into() }
    }
    /// its next line, byte by byte so nothing after it is lost
    pub fn line(&mut self, from_err: bool) -> String {
        let mut line = vec![];
        let mut byte = [0];
        let mut read = |b: &mut [u8]| {
            if from_err { self.0.stderr.as_mut().expect("open").read(b) } else { self.0.stdout.as_mut().expect("open").read(b) }
        };
        while read(&mut byte).expect("read") == 1 {
            line.push(byte[0]);
            if byte[0] == b'\n' {
                break;
            }
        }
        String::from_utf8_lossy(&line).into()
    }
    /// its messages up to one that has this in it
    pub fn says(&mut self, text: &str) -> String {
        let mut all = String::new();
        while !all.contains(text) {
            let line = self.line(true);
            assert!(!line.is_empty(), "never said {text}: {all}");
            all += &line;
        }
        all
    }
}

pub struct Ask<'a> {
    q: &'a Queue,
    opts: Vec<String>,
    mem: &'a str,
    env: Vec<(String, String)>,
    cwd: Option<PathBuf>,
}

impl Ask<'_> {
    pub fn with(mut self, opts: &[&str]) -> Self {
        self.opts.extend(opts.iter().map(|x| x.to_string()));
        self
    }
    pub fn env(mut self, name: &str, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }
    pub fn at(mut self, folder: impl AsRef<Path>) -> Self {
        self.cwd = Some(folder.as_ref().into());
        self
    }
    pub fn argv(self, command: &[&str]) -> Proc {
        let mut c = self.q.command();
        c.args(["run", "-m", self.mem, "-c", "1"]).args(&self.opts).arg("--").args(command).envs(self.env);
        if let Some(d) = &self.cwd {
            c.current_dir(d);
        }
        Proc(c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("started"))
    }
    pub fn sh(self, script: impl AsRef<str>) -> Proc {
        self.argv(&["bash", "-c", script.as_ref()])
    }
}

pub fn temp() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!("stevedore-test-{}-{}-", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir_all(&dir).expect("a folder");
    dir
}

impl Queue {
    pub fn new(settings: Value) -> Queue {
        Queue::at(temp(), settings)
    }

    pub fn at(home: PathBuf, settings: Value) -> Queue {
        // loose limits and a small reserve keep the real machine's state out of the result
        let mut all = json!({"cores": 8, "busy_cores": 8, "max_memory_wait": 101, "max_memory_stall": 101, "no_swap_reserve": 0, "reserve": 512 * MB});
        for (k, v) in settings.as_object().expect("settings") {
            all[k] = v.clone();
        }
        fs::write(home.join("config.json"), all.to_string()).expect("written");
        let env = BTreeMap::from([("STEVEDORE_HOME".into(), home.display().to_string())]);
        let watched = home.clone();
        std::thread::spawn(move || explain_a_hang(&watched));
        Queue { home, env }
    }

    pub fn command(&self) -> Command {
        let mut c = Command::new(STEVEDORE);
        c.env_remove("STEVEDORE_ID").env_remove("JOBQ_ID").envs(&self.env);
        c
    }
    pub fn ask(&self, label: &str) -> Ask<'_> {
        Ask { q: self, opts: vec!["--label".into(), label.into()], mem: "100M", env: vec![], cwd: None }
    }
    pub fn ask_mem<'a>(&'a self, label: &str, mem: &'a str) -> Ask<'a> {
        Ask { mem, ..self.ask(label) }
    }
    pub fn tell(&self, args: &[&str]) -> Out {
        Proc(self.command().args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("started")).end()
    }
    pub fn path(&self, name: &str) -> PathBuf {
        self.home.join(name)
    }
    pub fn text(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }
    pub fn touch(&self, name: &str) {
        fs::write(self.path(name), "").expect("written");
    }
    pub fn set(&self, settings: Value) {
        fs::write(self.path("config.json"), settings.to_string()).expect("written");
    }
    pub fn settings(&self) -> Value {
        serde_json::from_str(&self.text("config.json")).expect("settings")
    }

    /// live jobs by label
    pub fn jobs(&self) -> BTreeMap<String, Value> {
        let all: Value = serde_json::from_str(&self.tell(&["status", "--json"]).out).expect("status");
        all["jobs"].as_array().expect("jobs").iter().map(|j| (j["label"].as_str().expect("label").to_string(), j.clone())).collect()
    }
    pub fn until(&self, what: &str, mut check: impl FnMut(&BTreeMap<String, Value>) -> bool) {
        until(what, 40.0, || check(&self.jobs()).then_some(()));
    }
    pub fn running(&self, label: &str) -> Value {
        until(&format!("{label} runs"), 40.0, || self.jobs().remove(label).filter(|j| j["state"] == "running"))
    }
    pub fn queued(&self, label: &str) -> Value {
        until(&format!("{label} is in line"), 40.0, || self.jobs().remove(label))
    }
    pub fn settled(&self) {
        self.until("nothing is left", |jobs| jobs.is_empty());
    }
    pub fn finished(&self, label: &str) -> Option<Value> {
        fs::read_dir(self.path("done"))
            .ok()?
            .flatten()
            .filter_map(|d| serde_json::from_str::<Value>(&fs::read_to_string(d.path().join("job.json")).ok()?).ok())
            .find(|j| j["label"] == label)
    }

    /// holds the only room until `go`
    pub fn fill(&self) -> Proc {
        let block = self.ask("block").sh(format!("until [ -e {} ]; do sleep 0.2; done", self.path("go").display()));
        self.running("block");
        block
    }
    pub fn free(&self, mut block: Proc) {
        self.touch("go");
        assert_eq!(block.code(), 0);
    }
}

pub fn id(job: &Value) -> &str {
    job["id"].as_str().expect("id")
}

/// when a job ran
pub fn span(job: &Value) -> (f64, f64) {
    let r = &job["result"];
    let (end, ran) = (r["ended"].as_f64().expect("ended"), r["ran"].as_f64().expect("ran"));
    (end - ran, end)
}

/// every process that was started for this folder
pub fn processes_of(folder: &Path) -> Vec<i32> {
    let name = folder.display().to_string();
    let has = |pid: &i32| fs::read(format!("/proc/{pid}/environ")).is_ok_and(|e| e.windows(name.len()).any(|w| w == name.as_bytes()));
    fs::read_dir("/proc")
        .expect("proc")
        .flatten()
        .filter_map(|p| p.file_name().to_str()?.parse().ok())
        .filter(|p| *p != std::process::id() as i32)
        .filter(has)
        .collect()
}

/// a test that never ends says nothing by itself, so this shows what its queue looked like
fn explain_a_hang(home: &Path) {
    std::thread::sleep(Duration::from_secs(300));
    if !home.exists() {
        return;
    }
    let mut all = format!("still not over after 5 minutes: {}\n", home.display());
    for pid in processes_of(home) {
        let of = |name: &str| fs::read_to_string(format!("/proc/{pid}/{name}")).unwrap_or_default().replace('\0', " ");
        all += &format!("{pid} {} in {} {}\n", of("wchan"), of("cgroup").trim(), of("cmdline"));
    }
    let files = Command::new("find").arg(home).args(["-path", "*/live/*", "-type", "f", "-size", "-20k"]).output().expect("find").stdout;
    for f in String::from_utf8_lossy(&files).lines() {
        all += &format!("== {f}\n{}\n", fs::read_to_string(f).unwrap_or_default());
    }
    // past the test harness, which keeps the output of a test until it ends
    let _ = fs::write("/dev/stderr", all);
    std::process::exit(1);
}

impl Drop for Queue {
    /// clients left behind by a failed test would spoil the next one
    fn drop(&mut self) {
        for pid in processes_of(&self.home) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let _ = fs::remove_dir_all(&self.home);
    }
}

pub fn script(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("a folder");
    fs::write(path, text).expect("written");
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).expect("executable");
}

/// a PATH where systemd-run does something first
pub fn slow_launch(q: &Queue, first: &str) -> String {
    let real = Command::new("which").arg("systemd-run").output().expect("which").stdout;
    script(&q.path("bin/systemd-run"), &format!("#!/bin/sh\n{first}\nexec {} \"$@\"\n", String::from_utf8_lossy(&real).trim()));
    format!("{}:{}", q.path("bin").display(), std::env::var("PATH").expect("PATH"))
}
