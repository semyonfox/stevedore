//! the receiving side: what another machine runs here over ssh
use crate::away::{THERE, feed};
use crate::client::{self, Client, Run};
use crate::machine::*;
use crate::state::*;
use crate::sys;
use crate::travel::{TOOLS, install_id};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering::Relaxed;

/// what is to be copied, and for which job
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Order {
    pub repo: String,
    pub job: String,
    pub files: Vec<String>,
    /// of those files, the ones that go when the job ends
    pub asked: Vec<String>,
    pub modules: Vec<String>,
    pub install: Option<String>,
    pub sub: String,
    /// (tool, folder it is started in)
    pub starts: Vec<(String, String)>,
    pub manager: String,
    /// it runs cargo. only files whose content differs are sent then, and those get the time they arrive
    pub cargo: bool,
    pub bring: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct SlotGiven {
    pub path: String,
    pub kind: String,
}

#[derive(Serialize, Deserialize)]
pub struct Broken {
    pub broken: Option<String>,
}

/// the short answers
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Said {
    pub ok: bool,
    pub stopped: bool,
    pub known: bool,
    pub result: Option<JobResult>,
}

#[derive(Serialize, Deserialize)]
pub struct GuestJob {
    pub id: String,
    pub label: String,
    pub priority: Priority,
    pub cores: f64,
    pub mem: u64,
    pub expect: Option<f64>,
    pub need: Option<u64>,
    pub busy: Option<f64>,
    pub est: Option<f64>,
    pub repo: Option<String>,
    pub argv: Vec<String>,
    pub cwd: String,
    pub folder: String,
    pub root: String,
    pub tracked: String,
    pub env: BTreeMap<String, String>,
}

/// who has a work folder, and what is installed in it
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Owner {
    job: Option<String>,
    at: f64,
    uses: Vec<f64>,
    install: Option<String>,
    found: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<f64>,
    /// of what stays for the next job besides the install
    #[serde(skip_serializing_if = "Option::is_none")]
    left: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    built: Option<Built>,
}

/// cargo's target folders, which stay for the next job that runs cargo
#[derive(Clone, Default, Serialize, Deserialize)]
struct Built {
    /// says which files the copy had, and when they were last all in place
    names: String,
    at: f64,
}

impl Owner {
    fn bytes(&self) -> f64 {
        self.size.unwrap_or(0.0) + self.left.unwrap_or(0.0)
    }
    fn in_use(&self) -> bool {
        self.job.as_ref().is_some_and(|j| !j.is_empty() && !(now() - self.at > 3600.0 && !live(j).exists())) // its sender died
    }
}

fn work() -> PathBuf {
    HOME.join("work")
}

fn answer(data: &impl Serialize) -> Res<i32> {
    println!("{}", serde_json::to_string(data)?);
    Ok(0)
}

fn order() -> Res<Order> {
    let mut text = vec![];
    io::stdin().read_to_end(&mut text)?;
    Ok(serde_json::from_slice(&text)?)
}

fn ours(repo: &str) -> bool {
    repo.len() == 18 && repo.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// the folders of all repositories
fn bases() -> impl Iterator<Item = PathBuf> {
    fs::read_dir(work()).into_iter().flatten().flatten().filter(|d| d.file_name().to_str().is_some_and(ours)).map(|d| d.path())
}

/// every order names a folder, so it has to look like one of our own names
fn base_of(repo: &str) -> Res<PathBuf> {
    if ours(repo) { Ok(work().join(repo)) } else { Err(Fail::Other("that is no repository's name".into())) }
}

fn owners(base: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    fs::read_dir(base).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "owner"))
}

fn all_owners() -> impl Iterator<Item = PathBuf> {
    bases().flat_map(|d| owners(&d))
}

fn owner_of(repo: &str, job: &str) -> Res<(PathBuf, Owner)> {
    for path in owners(&base_of(repo)?) {
        if let Some(o) = read_json::<Owner>(&path)?.filter(|o| o.job.as_deref() == Some(job)) {
            return Ok((path, o));
        }
    }
    Err(Fail::Other(format!("{job} has no folder here")))
}

fn folder_of(o: &Order) -> Res<PathBuf> {
    Ok(owner_of(&o.repo, &o.job)?.0.with_extension(""))
}

/// ssh gives a bare PATH. the first folder is ours, for tools that must match the sending machine
fn guest_path() -> String {
    let ours = [".local/share/stevedore/bin", ".local/bin", ".cargo/bin", "go/bin"].map(|p| USER.join(p).display().to_string());
    format!("{}:/usr/local/go/bin:/usr/local/bin:/usr/bin:/bin", ours.join(":"))
}

/// what this machine would take from another one, which has jobs of the wanted repositories waiting
pub fn room(wanted: &[OsString]) -> Res<i32> {
    tidy();
    let cfg = config();
    let mut has: BTreeMap<String, Vec<Option<String>>> = BTreeMap::new();
    for path in all_owners() {
        let Some(folder) = path.parent() else { continue };
        let repo = folder.file_name().unwrap_or_default();
        if wanted.iter().any(|w| w == repo) {
            File::create(folder.join("wanted"))?.set_modified(std::time::SystemTime::now())?;
        }
        has.entry(repo.to_string_lossy().into()).or_default().push(read_json::<Owner>(&path)?.and_then(|o| o.install));
    }
    let jobs: Vec<Job> = look()?.into_iter().filter(|x| x.1.is_none()).map(|x| x.0).collect();
    let m = measure(&jobs, &cfg)?;
    let here: Vec<&Job> = jobs.iter().filter(|j| m.ids.contains(&j.id)).collect();
    let r = guest_room(&here, &m, &cfg);
    let path = guest_path();
    let runs = |t: &&&str| {
        path.split(':').any(|d| {
            let f = Path::new(d).join(**t);
            fs::metadata(f).is_ok_and(|m| m.is_file() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0)
        })
    };
    let tools = TOOLS.iter().filter(runs).map(|t| t.to_string()).collect();
    answer(&Machine {
        left: r.left,
        spare: r.spare,
        busy: r.busy,
        rules: Some(r.rules),
        has,
        tools,
        ids: jobs.into_iter().map(|j| j.id).collect(),
        ..m
    })
}

/// a work folder nobody else is using, holding nothing but node_modules and files about to be sent again
pub fn slot() -> Res<i32> {
    let o = order()?;
    let base = base_of(&o.repo)?;
    fs::create_dir_all(&base)?;
    prune();
    let (n, source, mine);
    {
        let _lock = locked()?;
        let mut slots: BTreeMap<u32, Owner> = BTreeMap::new();
        for p in owners(&base) {
            if let Some(n) = p.file_stem().and_then(|s| s.to_str()?.parse().ok()) {
                slots.insert(n, read_json(&p)?.unwrap_or_default());
            }
        }
        let mut free: Vec<u32> = slots.iter().filter(|x| !x.1.in_use()).map(|x| *x.0).collect();
        free.sort_by_key(|n| slots[n].built.is_some() != o.cargo);
        // a target folder is only for jobs that run cargo, and nobody else needs to throw it away
        let spared = |n: &&u32| o.cargo || slots[n].built.is_none();
        let unfinished = free.iter().find(|n| spared(n) && slots[n].install.is_none()).copied(); // a copy into it failed
        let new =
            unfinished.or_else(|| (0..1000).find(|n| !slots.contains_key(n))).ok_or_else(|| Fail::Other("too many folders".into()))?;
        let ready: Vec<u32> = slots.iter().filter(|x| o.install.is_some() && x.1.install == o.install).map(|x| *x.0).collect();
        let last = slots.iter().max_by(|a, b| a.1.at.total_cmp(&b.1.at)).map(|x| *x.0);
        (n, source) = if let Some(n) = free.iter().find(|n| ready.contains(n)) {
            (*n, *n)
        } else if let Some(from) = ready.first().copied().or_else(|| last.filter(|_| o.install.is_some() && can_clone(&base))) {
            (new, from) // a clone shares its disk blocks, so the older install can stay for whoever still uses that
        } else {
            // changed in place, since another whole install may not fit. also for anything without one
            let n = free.iter().find(|n| o.install.is_some() || spared(n)).copied().unwrap_or(new);
            (n, n)
        };
        mine = slots.get(&source).cloned().unwrap_or_default();
        let mut taken = Owner { job: Some(o.job.clone()), at: now(), ..mine.clone() };
        taken.uses.push(now());
        taken.uses.drain(..taken.uses.len().saturating_sub(10));
        if n != source {
            (taken.install, taken.left) = (None, None);
        }
        if n != source || !o.cargo {
            taken.built = None;
        }
        write_json(&base.join(format!("{n}.owner")), &taken)?;
    }
    let ordinary = o.files.iter().filter(|f| !o.asked.contains(f)).cloned().collect();
    write_json(&base.join(format!("{n}.files")), &Order { files: ordinary, modules: o.modules.clone(), ..Default::default() })?;
    let path = base.join(n.to_string());
    if n != source {
        let _ = fs::remove_dir_all(&path);
        Command::new("cp").args(["-a", "--reflink=auto"]).arg(base.join(source.to_string())).arg(&path).status()?;
        if path.is_dir() {
            settle_in(&path)?;
        }
    }
    fs::create_dir_all(&path)?;
    // a program cargo already built is put in place again, so what comes home is always this job's. it wouldn't do that for a folder
    let brought: Vec<PathBuf> = o.bring.iter().map(|b| path.join(b)).collect();
    let targets = n == source && o.cargo && mine.built.is_some() && !brought.iter().any(|p| p.is_dir());
    let root = path.display().to_string();
    // unless an earlier job changed what is installed. it has to look as it did when it arrived
    let same = o.install.is_some() && mine.install == o.install && mine.found == install_id(&root, &o.modules).unwrap_or(None);
    clean(&path, "", &Stay { targets, turbopack: n == source && same, ..Stay::of(&o) })?;
    for p in brought.iter().filter(|p| p.is_file() && p.starts_with(&path) && p.ancestors().any(is_target)) {
        fs::remove_file(p)?;
    }
    let modules_there = o.modules.iter().any(|m| path.join(m).is_dir());
    let kind = if o.modules.is_empty() {
        "same"
    } else if same {
        mark(&o, |x| (x.install, x.found) = (o.install.clone(), mine.found.clone()))?;
        "same"
    } else if modules_there {
        "change"
    } else {
        "first"
    };
    answer(&SlotGiven { path: root, kind: kind.into() })
}

fn can_clone(folder: &Path) -> bool {
    let [a, b] = ["", ".2"].map(|x| folder.join(format!("probe{}{x}", std::process::id())));
    let try_it = || -> io::Result<bool> {
        fs::write(&a, [b'x'; 8192])?;
        Ok(sys::clone_file(&File::open(&a)?, &File::create(&b)?))
    };
    let shares = try_it().unwrap_or(false);
    let _ = (fs::remove_file(a), fs::remove_file(b));
    shares
}

fn mark(o: &Order, change: impl FnOnce(&mut Owner)) -> Res<()> {
    let _lock = locked()?;
    let (path, mut owner) = owner_of(&o.repo, &o.job)?;
    change(&mut owner);
    write_json(&path, &owner)
}

pub fn release(repo: &str, job: &str) -> Res<i32> {
    base_of(repo)?;
    let o = Order { repo: repo.into(), job: job.into(), ..Default::default() };
    if let Ok((path, _)) = owner_of(repo, job) {
        let folder = path.with_extension("");
        // what the job made or was given on purpose can be private. the rest saves time for the next one
        let sent: Order = read_json(&path.with_extension("files"))?.unwrap_or_default();
        if folder.is_dir() {
            clean(&folder, "", &Stay { targets: true, turbopack: true, ..Stay::of(&sent) })?;
        }
        let left = Some(size_left(&folder)).filter(|x| *x > 0.0);
        mark(&o, |x| x.left = left)?;
    }
    let _ = mark(&o, |x| (x.job, x.at) = (None, now())); // it may not have got a folder yet
    answer(&Said { ok: true, ..Default::default() })
}

/// what an earlier job may leave to the next one
struct Stay<'a> {
    files: HashSet<&'a str>,
    modules: HashSet<&'a str>,
    targets: bool,
    turbopack: bool,
}

impl Stay<'_> {
    fn of(o: &Order) -> Stay<'_> {
        Stay {
            files: o.files.iter().map(|x| x.as_str()).collect(),
            modules: o.modules.iter().map(|x| x.as_str()).collect(),
            targets: false,
            turbopack: false,
        }
    }
}

/// one that cargo made, beside a Cargo.toml
fn is_target(dir: &Path) -> bool {
    dir.ends_with("target") && dir.join("CACHEDIR.TAG").is_file() && dir.with_file_name("Cargo.toml").is_file()
}

/// what `next build` keeps for the next one. it goes by content, and took a build from 102 s to 14.
/// not the rest of .next/cache, which holds pages it once fetched
fn is_turbopack(dir: &Path) -> bool {
    dir.ends_with(".next/cache/turbopack")
}

fn size_left(folder: &Path) -> f64 {
    let (mut size, mut todo) = (0, vec![(folder.to_path_buf(), false)]);
    while let Some((dir, inside)) = todo.pop() {
        for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|k| k.is_dir()) {
                if inside || e.file_name() != "node_modules" {
                    let inside = inside || is_target(&e.path()) || is_turbopack(&e.path());
                    todo.push((e.path(), inside));
                }
            } else if inside {
                size += e.metadata().map_or(0, |m| m.len());
            }
        }
    }
    size as f64
}

/// cargo goes by a file's time, and knows nothing of files that were added or that a macro reads.
/// at home a worktree keeps its own target folder. here several take turns in one, so unless only .rs files changed
/// everything in the copy counts as new. what stays is what cargo built from its registry, and that never changes
fn settle_sources(o: &Order) -> Res<()> {
    let (path, owner) = owner_of(&o.repo, &o.job)?;
    let folder = path.with_extension("");
    let names = keyed(&[o.files.join("\0").as_bytes()])?;
    if let Some(b) = &owner.built {
        let plain = |f: &&String| fs::symlink_metadata(folder.join(f)).is_ok_and(|m| m.is_file());
        let arrived = |f: &String| {
            fs::symlink_metadata(folder.join(f))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .is_none_or(|t| t.as_secs_f64() >= b.at)
        };
        if b.names != names || o.files.iter().any(|f| !f.ends_with(".rs") && arrived(f)) {
            for f in o.files.iter().filter(plain) {
                File::open(folder.join(f))?.set_modified(std::time::SystemTime::now())?;
            }
        }
    }
    mark(o, |x| x.built = Some(Built { names, at: now() }))
}

/// leftovers of an earlier job must not change what this one does. never follows links
fn clean(folder: &Path, rel: &str, stay: &Stay) -> Res<()> {
    let Stay { files, modules, targets, turbopack } = stay;
    for e in fs::read_dir(folder)? {
        let e = e?;
        let name = format!("{rel}{}", e.file_name().to_string_lossy());
        let dir = e.file_type()?.is_dir();
        if !dir {
            if !files.contains(name.as_str()) {
                fs::remove_file(e.path())?;
            }
        } else if modules.contains(name.as_str()) || *targets && is_target(&e.path()) || *turbopack && is_turbopack(&e.path()) {
            continue;
        } else if e.file_name() == "node_modules" || files.contains(name.as_str()) {
            fs::remove_dir_all(e.path())?;
        } else {
            clean(&e.path(), &format!("{name}/"), stay)?;
            let _ = fs::remove_dir(e.path());
        }
    }
    Ok(())
}

/// something this queue runs for itself in a copy
fn capped(command: &[&str], cwd: &Path, seconds: u64) -> Command {
    let mut c = Command::new("systemd-run");
    c.args([
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        &format!("--slice={JOBS}"),
        "-p",
        &format!("MemoryMax={}", 3 * GB / 2),
        "-p",
        "MemorySwapMax=0",
        "-p",
        "CPUWeight=20",
        "nice",
        "timeout",
        "-k",
        "5",
        &seconds.to_string(),
    ])
    .args(command)
    .current_dir(cwd)
    .env("XDG_RUNTIME_DIR", runtime_dir())
    .env("PATH", guest_path())
    .env("CI", "1")
    .stdin(Stdio::null());
    c
}

/// fill a new folder from this machine's package store and the registry. no package gets to run anything
pub fn fetch() -> Res<i32> {
    let o = order()?;
    let path = folder_of(&o)?;
    let command: &[&str] = match o.manager.as_str() {
        // never hard links, or a job could change the store
        "pnpm" => &["pnpm", "install", "--frozen-lockfile", "--ignore-scripts", "--package-import-method=clone-or-copy"],
        _ => &["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"],
    };
    let ok = capped(command, &path, 300).stdout(Stdio::null()).stderr(Stdio::null()).status()?.success();
    clean(&path, "", &Stay { targets: true, ..Stay::of(&o) })?; // it may install for a package that has nothing at home
    answer(&Said { ok, ..Default::default() })
}

/// what pnpm picks its version from, in a folder of its own. for some pins it writes a lockfile whatever it is asked,
/// and the job has to see the one that was sent
fn pins_of(folder: &Path, copy: &Path, scratch: &Path) -> Res<PathBuf> {
    for p in folder.ancestors().filter(|p| p.starts_with(copy)) {
        let to = scratch.join(p.strip_prefix(copy).unwrap_or(p));
        fs::create_dir_all(&to)?;
        for name in ["package.json", "package.json5", "package.yaml", "pnpm-workspace.yaml", "pnpm-lock.yaml", ".npmrc"] {
            if p.join(name).is_file() {
                fs::copy(p.join(name), to.join(name))?;
            }
        }
    }
    Ok(scratch.join(folder.strip_prefix(copy).unwrap_or(folder)))
}

/// whether the tools a job needs start in its copy. being on the PATH says little: pnpm replaces itself with the version
/// a repository names, and that one once needed a library the machine didn't have
pub fn usable() -> Res<i32> {
    let (o, end) = (order()?, now() + 150.0);
    if o.cargo {
        settle_sources(&o)?;
    }
    let copy = folder_of(&o)?.canonicalize()?;
    let scratch = copy.with_file_name(format!("check{}", std::process::id()));
    let check = || -> Res<Option<String>> {
        for (tool, at) in &o.starts {
            let home = copy.join(&o.sub);
            let mut folder = home.join(at).canonicalize().ok().filter(|f| f.is_dir() && f.starts_with(&copy)).unwrap_or(home);
            // pnpm --version answers for itself when it can't get the version a folder names, and the job then fails. either command
            // runs the repository's .pnpmfile.cjs unless told not to. a machine that can't reach the registry should say so at once
            let command: &[&str] = match tool.as_str() {
                "go" => &["go", "version"],
                "pnpm" => {
                    folder = pins_of(&folder, &copy, &scratch)?;
                    &["env", "pnpm_config_ignore_pnpmfile=true", "pnpm_config_fetch_retries=0", "pnpm", "bin"]
                }
                t => &[t, "--version"],
            };
            let p = capped(command, &folder, (end - now()).max(1.0) as u64).output()?;
            if !p.status.success() {
                let said = String::from_utf8_lossy(&[p.stdout, p.stderr].concat()).split_whitespace().collect::<Vec<_>>().join(" ");
                let last: String = said.chars().skip(said.chars().count().saturating_sub(300)).collect();
                let detail = if last.is_empty() { format!("exit {}", p.status.code().unwrap_or(-1)) } else { last };
                return Ok(Some(format!("{tool} doesn't work: {detail}")));
            }
        }
        Ok(None)
    };
    let broken = check();
    let _ = fs::remove_dir_all(&scratch);
    answer(&Broken { broken: broken? })
}

pub fn installed() -> Res<i32> {
    let o = order()?;
    let path = folder_of(&o)?;
    let size = settle_in(&path)?;
    let found = install_id(&path.display().to_string(), &o.modules)?;
    mark(&o, |x| (x.install, x.found, x.size) = (o.install.clone(), found, Some(size)))?;
    answer(&Said { ok: true, ..Default::default() })
}

/// a new file in its place, so another name of the old one never changes
fn replace_text(path: &Path, text: &[u8]) -> Res<()> {
    let new = path.with_file_name(format!(".{}.new", path.file_name().unwrap_or_default().to_string_lossy()));
    fs::write(&new, text)?;
    fs::set_permissions(&new, fs::metadata(path)?.permissions())?;
    Ok(fs::rename(new, path)?)
}

/// an install has its own place written in a few files. make them name this folder, and return its size.
/// without it pnpm installs again, and tools started through .bin miss packages they find through NODE_PATH.
/// eslint reported imports that don't exist because of that
fn settle_in(folder: &Path) -> Res<f64> {
    let (mut known, mut size, mut todo) = (HashMap::new(), 0, vec![folder.to_path_buf()]);
    while let Some(base) = todo.pop() {
        for e in fs::read_dir(&base)? {
            let (e, scripts) = (e?, base.ends_with(".bin"));
            let kind = e.file_type()?;
            if kind.is_dir() {
                todo.push(e.path());
                continue;
            }
            let about = e.metadata()?;
            size += about.len();
            if scripts && kind.is_file() && about.len() < 100_000 {
                let old = fs::read(e.path())?;
                if old.starts_with(b"#!") {
                    let new = renamed(&old, folder, &mut known);
                    if new != old {
                        replace_text(&e.path(), &new)?;
                    }
                }
            }
        }
    }
    let note = folder.join("node_modules/.pnpm-workspace-state-v1.json");
    if note.exists() {
        let text = fs::read_to_string(&note)?;
        let state: serde_json::Value = serde_json::from_str(&text)?;
        let home = state["projects"].as_object().and_then(|p| p.keys().min_by_key(|k| k.chars().count()));
        if let Some(home) = home {
            let here = folder.display();
            let text = text.replace(&format!("\"{home}\""), &format!("\"{here}\"")).replace(&format!("\"{home}/"), &format!("\"{here}/"));
            replace_text(&note, text.as_bytes())?;
        }
    }
    Ok(size as f64)
}

/// a start script with every whole path to a node_modules changed to the one in this folder.
/// pnpm 12 writes "$basedir_abs"/'../.pnpm/...', which is already right in any copy
fn renamed(text: &[u8], folder: &Path, known: &mut HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let ends = |c: u8| c.is_ascii_whitespace() || c == 0x0b || b"\"':".contains(&c);
    let (mut out, mut i) = (Vec::with_capacity(text.len()), 0);
    while i < text.len() {
        let starts = text[i] == b'/' && (i == 0 || ends(text[i - 1]) || b"=!".contains(&text[i - 1]));
        let end = if starts { i + text[i..].iter().position(|c| ends(*c)).unwrap_or(text.len() - i) } else { i };
        let name = b"/node_modules";
        let last = text[i..end].windows(name.len()).rposition(|w| w == name).filter(|n| *n > 0);
        let Some(last) = last.map(|n| i + n + name.len()) else {
            out.push(text[i]);
            i += 1;
            continue;
        };
        let end = if text.get(last) == Some(&b'/') && last < end { end } else { last };
        let path = &text[i..end];
        // borrowed installs name other worktrees too, so go by the longest ending that exists in this folder
        out.extend(
            known
                .entry(path.to_vec())
                .or_insert_with(|| {
                    let path = String::from_utf8_lossy(path);
                    let tails = path.match_indices('/').map(|(n, _)| format!("{}{}", folder.display(), &path[n..]));
                    tails.into_iter().find(|t| Path::new(t).exists()).unwrap_or_else(|| path.clone().into_owned()).into_bytes()
                })
                .iter(),
        );
        i = end;
    }
    out
}

/// take a job from another machine. it queues here like any other, under this machine's rules for guests
pub fn guest() -> Res<i32> {
    QUIET.store(true, Relaxed);
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let o: GuestJob = serde_json::from_str(&line)?;
    std::env::set_current_dir(&o.cwd)?;
    let pid = std::process::id();
    // before anything touches the folder, which may be another job's by now if this order was given up
    let job = client::enqueue(Job {
        id: o.id,
        label: o.label,
        priority: o.priority,
        cores: o.cores,
        mem: o.mem,
        expect: o.expect,
        need: o.need,
        busy: o.busy,
        est: o.est,
        repo: o.repo,
        guest: true,
        cwd: o.cwd,
        owner: Some("another machine".into()),
        pid,
        pid_start: start_ticks(pid).unwrap_or(0),
        submitted: now(),
        ..Default::default()
    })?;
    // git must never go looking for a repository in the folders above the copy
    let mut env = o.env;
    env.insert("PATH".into(), guest_path());
    env.insert("GIT_CEILING_DIRECTORIES".into(), work().display().to_string());
    // scripts often list files with git, so the copy gets an index of its own, with what the sender tracks and nothing else.
    // `git add` would leave out tracked files that .gitignore names. there is no history in it
    let there = |f: &&str| !f.is_empty() && fs::symlink_metadata(Path::new(&o.folder).join(f)).is_ok_and(|m| !m.is_dir());
    let tracked = o.tracked.split('\0').filter(there).collect::<Vec<_>>().join("\0");
    let steps: [(&[&str], &str); 2] = [(&["init", "-q"], ""), (&["update-index", "--add", "-z", "--stdin"], &tracked)];
    for (step, files) in steps {
        feed(
            Command::new("git").args(["-C", &o.folder, "-c", "core.safecrlf=false"]).args(step).envs(&env).stderr(Stdio::null()),
            files.into(),
        )?;
    }
    let a = Run { command: o.argv.into_iter().map(OsString::from).collect(), keep: true, env, ..Default::default() };
    Ok(Client::new(job, &a).attempt().0)
}

pub fn attach(id: &str, seen: [u64; 2]) -> Res<i32> {
    while job_file(id, "stdout").is_none() {
        if result_of(id)?.is_some() || !live(id).exists() {
            return Ok(0);
        }
        sys::nap(0.5);
    }
    client::follow(id, seen).map(|_| 0)
}

/// an order that isn't here yet may still be on its way. it can't start once its id is taken
fn refuse(id: &str) -> Res<()> {
    if !is_id(id) {
        return Err(Fail::Other("that is no job's name".into()));
    }
    if client::claim(id)? {
        save(&Job {
            id: id.into(),
            label: "came too late".into(),
            owner: Some("another machine".into()),
            state: State::Done,
            result: Some(ended(OWN_FAILURE, "not run")),
            ..Default::default()
        })?;
    }
    tidy();
    Ok(())
}

/// only asked once the connection that brought the order is gone
pub fn result_for(id: &str) -> Res<i32> {
    refuse(id)?;
    answer(&Said { known: job_json::<Job>(id, "job.json")?.is_some(), result: result_of(id)?, ..Default::default() })
}

/// cancelled before it started, but its client may still be busy in the folder
fn preparing(id: &str) -> bool {
    job_json::<Job>(id, "job.json").ok().flatten().is_some_and(|j| j.started.is_none() && client_alive(&j))
}

/// answers whether it is really over
pub fn stop(id: &str) -> Res<i32> {
    refuse(id)?;
    let mut stopped = false;
    for _ in 0..16 {
        let _ = crate::show::cancel(id, true, "the machine that sent it");
        tidy();
        stopped = !live(id).exists() && !preparing(id);
        if stopped {
            break;
        }
        sys::nap(0.5);
    }
    answer(&Said { stopped, ..Default::default() })
}

/// old copies, and what somebody left halfway
pub fn prune() {
    for d in bases().flat_map(fs::read_dir).flatten().flatten() {
        let (path, name) = (d.path(), d.file_name());
        let old = || d.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|t| t.as_secs() > 3600);
        // a check only takes minutes
        if path.extension().is_some_and(|x| x == "gone") || name.to_string_lossy().starts_with("check") && old() {
            let _ = fs::remove_dir_all(path);
        }
    }
    for path in outdated().unwrap_or_default() {
        let _ = fs::remove_dir_all(path);
    }
}

/// work folders to delete, already moved out of the way. the least recently used go first
fn outdated() -> Res<Vec<PathBuf>> {
    let _lock = locked()?;
    let mut all: Vec<(PathBuf, Owner)> = all_owners().filter_map(|p| Some((p.clone(), read_json(&p).ok()?.unwrap_or_default()))).collect();
    all.sort_by(|a, b| a.1.at.total_cmp(&b.1.at));
    let day = 86400.0;
    let mut often: HashMap<PathBuf, usize> = HashMap::new();
    for (p, o) in &all {
        *often.entry(p.with_file_name("")).or_default() += o.uses.iter().filter(|t| now() - **t < 7.0 * day).count();
    }
    let (mut total, cap) = (all.iter().map(|x| x.1.bytes()).sum::<f64>(), config().work_cap);
    let mut gone = vec![];
    for (p, o) in all {
        let wanted = fs::metadata(p.with_file_name("wanted")).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        let abandoned = !o.in_use() && o.job.as_ref().is_some_and(|j| !j.is_empty()); // nobody cleaned it
        if o.in_use() || !abandoned && wanted.is_some_and(|t| t.as_secs() < 3600) {
            // jobs of this repository are waiting
            continue;
        }
        let keep = if often[&p.with_file_name("")] >= 5 { 14.0 } else { 3.0 } * day;
        let size = o.bytes();
        if abandoned || total > cap && size > 0.0 || now() - o.at > keep {
            total -= size;
            let to = p.with_extension(format!("{}.gone", std::process::id()));
            if fs::rename(p.with_extension(""), &to).is_ok() {
                gone.push(to);
            }
            let _ = fs::remove_file(p.with_extension("files"));
            fs::remove_file(p)?;
        }
    }
    Ok(gone)
}

/// how to stop a job by hand, on the machine that has it
pub fn how_to_stop(machine: &str, there: &str) -> String {
    format!("ssh {machine} '{THERE} cancel --force {there}'")
}
