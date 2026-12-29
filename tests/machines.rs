//! two machines, both played by this one: an ssh that ignores the host name and uses its own home folder
#![allow(unsafe_code)] // only to send signals
mod common;
use common::*;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Two {
    q: Queue,
    repo: PathBuf,
}

/// a repository, and a queue whose only room is taken, so whatever runs ran on the other machine
fn two(guests: Value, more: Value) -> Two {
    let tmp = temp();
    let far = tmp.join("far");
    let state = far.join(".local/state/stevedore");
    fs::create_dir_all(&state).expect("made");
    fs::create_dir_all(far.join(".local/bin")).expect("made");
    symlink(STEVEDORE, far.join(".local/bin/stevedore")).expect("linked");
    let mut rules = json!({"cores": 4, "mem": 4096 * MB, "max_mem": 4096 * MB, "min_disk": 0});
    guests.as_object().expect("rules").iter().for_each(|(k, v)| rules[k] = v.clone());
    let settings = json!({"cores": 8, "busy_cores": 8, "max_memory_wait": 101, "max_memory_stall": 101, "reserve": 512 * MB, "no_swap_reserve": 0, "guests": rules});
    fs::write(state.join("config.json"), settings.to_string()).expect("written");
    let (t, f) = (tmp.display(), far.display());
    script(
        &tmp.join("bin/ssh"),
        &format!(
            r#"#!/bin/bash
[ -e {t}/unplugged ] && exit 255
while [[ $1 == -* ]]; do [[ $1 == -o ]] && shift; shift; done
shift
echo $$ >> {t}/connections
cd {f}; exec env -i HOME={f} PATH="$PATH" bash -c "$*"
"#
        ),
    );
    let mut all = json!({"machines": {"far": {}}, "lost_after": 4, "pool": 150 * MB, "cores": 1});
    more.as_object().expect("settings").iter().for_each(|(k, v)| all[k] = v.clone());
    let mut q = Queue::at(tmp.clone(), all);
    q.env.insert("PATH".into(), format!("{t}/bin:{}", std::env::var("PATH").expect("PATH")));
    let repo = tmp.join("repo");
    for (name, text) in [
        ("app/package.json", "{}"),
        ("app/node_modules/left/index.js", "ok"),
        (".gitignore", "node_modules\ndist\n"),
        ("app/a file.txt", "one"),
        (".env", "secret"),
        (".env.example", "fine"),
        ("deploy.pem", "secret"),
        (".claude/worktrees/task/.env", "secret"),
        ("#odd", "here"),
        (";odd", "here"),
        ("app/dist/x", "old"),
    ] {
        let p = repo.join(name);
        fs::create_dir_all(p.parent().expect("parent")).expect("made");
        fs::write(p, text).expect("written");
    }
    git(&repo, &["init", "-q"]);
    git(&repo, &["init", "-q", ".claude/worktrees/task"]);
    Two { q, repo }
}

fn usual() -> Two {
    two(json!({}), json!({}))
}

fn git(repo: &PathBuf, args: &[&str]) {
    assert!(Command::new("git").arg("-C").arg(repo).args(args).status().expect("git").success());
}

impl Two {
    fn far(&self, name: &str) -> PathBuf {
        self.q.path("far/.local/state/stevedore").join(name)
    }
    fn on_far(&self, args: &[&str], input: &str) -> Out {
        let mut c = Command::new(STEVEDORE);
        c.env_clear().env("HOME", self.q.path("far")).env("PATH", std::env::var("PATH").expect("PATH")).args(args);
        let mut p = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("started");
        std::io::Write::write_all(&mut p.stdin.take().expect("open"), input.as_bytes()).expect("written");
        Proc(p).end()
    }
    fn pull_the_plug(&self) {
        self.q.touch("unplugged");
        let ours = processes_of(&self.q.home);
        for pid in self.q.text("connections").split_whitespace().filter_map(|p| p.parse().ok()).filter(|p| ours.contains(p)) {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
    fn plug_in(&self) {
        fs::remove_file(self.q.path("unplugged")).expect("removed");
    }
    fn owners(&self) -> Vec<PathBuf> {
        let folders = fs::read_dir(self.far("work")).into_iter().flatten().flatten();
        folders
            .flat_map(|d| fs::read_dir(d.path()).into_iter().flatten().flatten())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "owner"))
            .collect()
    }
    /// what the other machine has of this file, in all its work folders
    fn there(&self, name: &str) -> Vec<PathBuf> {
        self.owners().iter().map(|o| o.with_extension("").join(name)).filter(|p| p.exists()).collect()
    }
}

#[test]
fn moves_to_a_free_machine() {
    let t = usual();
    let (q, app) = (&t.q, t.repo.join("app"));
    let block = q.fill();
    let r = q
        .ask("a")
        .with(&["--anywhere", "--bring", "out", "--env", "WANTED"])
        .at(&app)
        .env("WANTED", "yes")
        .env("UNSAID", "no")
        .sh("pwd; cat 'a file.txt' node_modules/left/index.js; ls -A .. . >&2; echo $WANTED$UNSAID; mkdir out; echo made > out/f; exit 7")
        .end();
    assert_eq!(r.code, 7, "{}", r.err);
    assert!(r.out.contains("/far/") && r.out.contains("oneok") && r.out.contains("yes\n") && !r.out.contains("yesno"), "{}", r.out);
    let listed: Vec<&str> = r.err.lines().collect();
    assert!(listed.contains(&".env.example") && ![".env", "deploy.pem", "dist"].iter().any(|x| listed.contains(x)), "{}", r.err);
    assert!(r.err.contains("were not copied there: .claude/worktrees/task/, .env, deploy.pem"), "{}", r.err);
    assert!(listed.contains(&"#odd") && listed.contains(&";odd") && t.there(".claude").is_empty(), "{}", r.err);
    assert_eq!(fs::read_to_string(app.join("out/f")).expect("brought"), "made\n");
    assert!(t.there("app/out").is_empty() && t.there("app/a file.txt").len() == 1); // nothing it made stays there
    let first = r.out.lines().next().expect("a folder").to_string();

    // pnpm's start scripts name the folder they were made in, or another worktree's. there they have to name the copy
    let tool = app.join("node_modules/.bin/tool");
    script(
        &tool,
        &format!(
            "#!/bin/sh\nhere=\"${{0%/*}}\"\ncat \"$here/../../../app/node_modules/left/index.js\" && echo\n\
        NODE_PATH=\"{0}/app/node_modules/left:/else/where/app/node_modules/left:/not/node_modules/there\"\n\
        cd \"${{NODE_PATH%%:*}}\" && pwd -P && echo \"$NODE_PATH\"\n",
            t.repo.display()
        ),
    );
    symlink("../left/index.js", tool.with_file_name("left")).expect("linked"); // stays inside, so it doesn't keep the job here
    let r = q.ask("b").with(&["--anywhere"]).at(&app).sh("node_modules/.bin/tool").end();
    let words: Vec<&str> = r.out.split_whitespace().collect();
    assert!(
        words[0] == "ok" && words[1].contains("/far/") && words[2] == format!("{0}:{0}:/not/node_modules/there", words[1]),
        "{} {}",
        r.out,
        r.err
    );

    // worktrees borrow each other's pnpm store through links, which have to arrive as real files
    let store = q.path("other/node_modules/.pnpm");
    fs::create_dir_all(store.join("right@1/node_modules/right")).expect("made");
    fs::write(store.join("right@1/node_modules/right/index.js"), "borrowed").expect("written");
    symlink(&store, app.join("node_modules/.pnpm")).expect("linked");
    symlink(".pnpm/right@1/node_modules/right", app.join("node_modules/right")).expect("linked");
    let r = q.ask("c").with(&["--anywhere"]).at(&app).sh("cat node_modules/right/index.js; readlink node_modules/right").end();
    assert!(r.out.starts_with("borrowed.pnpm/") && r.err.contains(" on far"), "{} {}", r.out, r.err);

    // the same folder is used again, without anything the first job left there or the sender has deleted since.
    // git there lists what is tracked here, also when .gitignore names it, and not what is only new
    fs::remove_file(app.join("a file.txt")).expect("removed");
    fs::write(t.repo.join("kept.log"), "x").expect("written");
    fs::write(t.repo.join(".gitignore"), "node_modules\ndist\n*.log\n").expect("written");
    git(&t.repo, &["add", "-f", "kept.log", "app/package.json"]);
    let r = q.ask("d").with(&["--anywhere"]).at(&app).sh("pwd; ls; git ls-files --full-name :/ | paste -sd, >&2; exit 1").end();
    assert!(r.err.contains("\napp/package.json,kept.log\n") && r.err.contains("on far, without git history"), "{}", r.err);
    assert_eq!((r.code, r.out), (1, format!("{first}\nnode_modules\nout\npackage.json\n"))); // out came back, so it is sent
    q.free(block);
}

/// a guess by the other machine about what is installed never decides what a job sees
#[test]
fn copies_only_what_is_missing() {
    let t = usual();
    let (q, app) = (&t.q, t.repo.join("app"));
    let block = q.fill();
    let lock = app.join("node_modules/.package-lock.json");
    assert!(
        Command::new("sh")
            .args(["-c", "head -c 3M /dev/urandom > big"])
            .current_dir(app.join("node_modules/left"))
            .status()
            .expect("made")
            .success()
    );
    let run = |label: &str, more: &str| {
        let r = q
            .ask(label)
            .with(&["--anywhere"])
            .at(&app)
            .sh(format!("cd node_modules; cat .package-lock.json left/index.js; ls -A left; sha256sum < left/big; {more}"))
            .end();
        assert_eq!(r.code, 0, "{}", r.err);
        let copy = q.finished(label).expect("done")["result"]["copy"].clone();
        (r.out, copy["bytes"].as_f64().expect("bytes") > MB as f64, copy["kind"].as_str().expect("kind").to_string())
    };
    fs::write(&lock, "one").expect("written");
    let (first, much, kind) = run("first", "echo broken > left/index.js; echo junk > left/junk");
    assert!(much && kind == "first" && first.starts_with("oneok"), "{first}");
    // that job broke an installed file without a trace in the lockfile. lockfiles are all that is compared
    fs::write(&lock, "two").expect("written");
    let (changed, much, kind) = run("change", "true");
    assert!(!much && kind == "change" && changed == first.replacen("one", "two", 1), "{changed}");
    let (same, much, kind) = run("same", "true");
    assert!(!much && kind == "same" && same == changed, "{same}");
    assert!(t.owners().len() <= 2);
    q.free(block);
}

#[test]
fn keeps_what_is_wanted() {
    let t = usual();
    let mut far: Value = serde_json::from_str(&fs::read_to_string(t.far("config.json")).expect("read")).expect("settings");
    far["work_cap"] = json!(250);
    fs::write(t.far("config.json"), far.to_string()).expect("written");
    let (day, now) = (86400.0, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("time").as_secs_f64());
    let slot = |letter: &str, days: f64, size: u32, uses: usize| {
        let folder = t.far("work").join(letter.repeat(18));
        fs::create_dir_all(folder.join("0")).expect("made");
        let owner = json!({"job": null, "at": now - days * day, "size": size, "install": letter, "uses": vec![now - 5.0 * day; uses]});
        fs::write(folder.join("0.owner"), owner.to_string()).expect("written");
    };
    slot("a", 1.0, 100, 0);
    slot("b", 2.0, 100, 0);
    slot("c", 2.5, 100, 0); // the cap allows two, and this is the oldest that may go
    slot("d", 4.0, 0, 0); // too old
    slot("e", 5.0, 0, 5); // older, but used often
    slot("f", 9.0, 0, 0); // older still, but a job for it is waiting
    slot("9", 0.1, 0, 0);
    let left = json!({"job": "abcdef", "at": now - 0.1 * day}); // its sender died, so nobody took away what may be private
    fs::write(t.far("work").join("9".repeat(18)).join("0.owner"), left.to_string()).expect("written");
    let room: Value = serde_json::from_str(&t.on_far(&["_room", &"f".repeat(18)], "").out).expect("an answer");
    assert_eq!(room["has"]["a".repeat(18)], json!(["a"]));
    let repo = "1".repeat(18);
    for _ in 0..3 {
        // one after the other they share a folder, also without anything installed
        let order = json!({"repo": repo, "job": "x", "files": [], "modules": [], "install": null}).to_string();
        let given: Value = serde_json::from_str(&t.on_far(&["_slot"], &order).out).expect("a folder");
        assert!(given["path"].as_str().is_some_and(|p| p.ends_with("/0")), "{given}");
        t.on_far(&["_release", &repo, "x"], "");
    }
    let mut kept: Vec<String> = t
        .owners()
        .iter()
        .filter(|o| o.with_extension("").exists())
        .map(|o| o.parent().expect("parent").file_name().expect("name").to_string_lossy()[..1].into())
        .collect();
    kept.sort();
    assert_eq!(kept, ["1", "a", "b", "e", "f"]);
}

/// cargo trusts a file's time, and several worktrees take turns in one target folder
#[test]
fn a_kept_target_folder_is_never_wrong() {
    if !Command::new("cargo").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return;
    }
    let t = usual();
    let q = &t.q;
    for (name, of) in [(".cargo", "CARGO_HOME"), (".rustup", "RUSTUP_HOME")] {
        let real =
            std::env::var_os(of).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(name));
        let _ = symlink(real, q.path("far").join(name));
    }
    let block = q.fill();
    let (a, b) = (q.path("a"), q.path("b"));
    for (name, text) in [
        ("Cargo.toml", "[package]\nname=\"x\"\nversion=\"0.1.0\"\nedition=\"2024\"\n"),
        ("Cargo.lock", "version = 4\n[[package]]\nname = \"x\"\nversion = \"0.1.0\"\n"),
        (".gitignore", "target\n"),
        ("list/1", ""),
        ("src/main.rs", "fn main(){println!(\"a {}\", env!(\"N\"))}"),
        (
            "build.rs",
            "fn main(){println!(\"cargo::rerun-if-changed=build.rs\"); println!(\"cargo::rustc-env=N={}\", std::fs::read_dir(\"list\").unwrap().count())}",
        ),
    ] {
        fs::create_dir_all(a.join(name).parent().expect("parent")).expect("made");
        fs::write(a.join(name), text).expect("written");
    }
    git(&a, &["init", "-q"]);
    git(&a, &["add", "-A"]);
    git(&a, &["-c", "user.name=x", "-c", "user.email=x@x", "commit", "-qm", "x"]);
    git(&a, &["worktree", "add", "-q", "../b"]);
    fs::write(b.join("src/main.rs"), "fn main(){println!(\"b {}\", env!(\"N\"))}").expect("written");
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    fs::File::open(b.join("src/main.rs")).expect("open").set_modified(old).expect("set"); // older than what a built, so cargo by itself would skip it
    let run = |repo: &PathBuf, want: &str| {
        let r = q.ask_mem("cargo", "1G").with(&["--anywhere"]).at(repo).sh("cargo run -q --offline").end();
        assert!(r.code == 0 && r.out.trim() == want && r.err.contains(" on far"), "{want}: {} {}", r.out, r.err);
        assert_eq!(t.there("target/debug/x").len(), 1);
    };
    // the pool here is tiny, so say what the job may use there
    q.set({
        let mut s = q.settings();
        s["pool"] = json!(4096 * MB);
        s
    });
    run(&a, "a 1");
    run(&b, "b 1");
    run(&a, "a 1");
    fs::write(b.join("list/2"), "").expect("written"); // cargo isn't told about this one
    run(&b, "b 2");
    run(&a, "a 1");
    q.free(block);
}

/// pnpm is there and works, until it stands in a folder that names another version. asked for its version it only warns
#[test]
fn leaves_a_machine_whose_tools_do_not_start() {
    let t = usual();
    let q = &t.q;
    fs::write(t.repo.join("app/package.json"), r#"{"packageManager": "pnpm@11.22.0"}"#).expect("written");
    script(&q.path("bin/pnpm"), "#!/bin/sh\necho ran here\n");
    script(
        &q.path("far/.local/bin/pnpm"),
        "#!/bin/sh\n[ $1 = --version ] && exit 0\ngrep -qs 11.22 package.json || exit 0\ntouch written\necho libatomic.so.1: no such file >&2\nexit 127\n",
    );
    let block = q.fill();
    let mut p = q.ask("picky").with(&["--anywhere"]).at(&t.repo).sh("cd app && pnpm test");
    let said = p.says("back in line");
    assert!(said.contains("pnpm doesn't work: libatomic.so.1"), "{said}");
    assert!(t.there("app/node_modules/left").is_empty(), "the install went over for nothing");
    assert!(t.there("app/written").is_empty(), "the check wrote where the job runs");
    q.touch("go");
    let r = p.end();
    assert_eq!((r.code, r.out.as_str()), (0, "ran here\n"));
    q.free(block);
}

#[test]
fn stays_home_when_it_must() {
    let t = two(json!({"max_mem": MB}), json!({}));
    let q = &t.q;
    let outside = format!("ls {}", q.home.display());
    for (opts, cmd, why) in [
        (vec![], outside.as_str(), "outside this repository"),
        (vec![], "true --changed 0a1b2c3d4", "only this machine has the history"),
        (vec!["--env", "API_TOKEN"], "true", "looks like a secret"),
        (vec!["--send", ".env"], "true", "looks private"),
        (vec![], "pwd", ""),
    ] {
        let r = q.ask("a").with(&["--anywhere"]).with(&opts).at(&t.repo).sh(cmd).end();
        assert!(r.code == 0 && r.err.contains(why) && !r.out.contains("/far/"), "{cmd}: {} {}", r.out, r.err);
    }
    let plain = q.settings();
    let mut listed = plain.clone();
    listed["may_leave"] = json!({"*": ["eslint *", "!* --fix*"], "repo": ["pnpm lint"], "other": ["pnpm test"]});
    q.set(listed);
    for (cmd, may) in [
        ("npx eslint . --quiet", true),
        ("cd app && CI=1 pnpm run -s lint", true),
        ("eslint . --fix", false),
        ("pnpm test", false),
        ("pnpm lint && curl example.org", false),
        ("eslint $(cat x)", false),
        ("eslint . | tee log", false),
        ("cd ../x && pnpm lint", false),
    ] {
        let mut p = q.ask("b").with(&["--anywhere"]).at(&t.repo).sh(cmd);
        let first = p.line(true);
        assert_ne!(first.contains("not on the list"), may, "{cmd}: {first}");
        p.signal(libc::SIGTERM);
        p.end();
    }
    q.set(plain);
    fs::write(
        t.far("config.json"),
        json!({"guests": {"min_disk": 0}, "reserve": 512 * MB, "max_memory_wait": 101, "max_memory_stall": 101}).to_string(),
    )
    .expect("written");
    let _ = fs::remove_dir_all(q.path("rooms"));
    let block = q.fill();
    for (link, to) in [("app/node_modules/.bin/tool", "/usr/bin/env"), ("app/node_modules/store", "/usr/share")] {
        let at = t.repo.join(link);
        fs::create_dir_all(at.parent().expect("parent")).expect("made");
        symlink(to, &at).expect("linked");
        let mut p = q.ask("linked").with(&["--anywhere"]).at(&t.repo).sh("pwd");
        let said = p.says("back in line");
        assert!(said.contains(&format!("{link} is a link to a folder outside")), "{said}");
        p.signal(libc::SIGTERM);
        p.end();
        fs::remove_file(at).expect("removed");
    }
    // a worktree that borrows the main checkout's install, which leads back to that checkout's own packages
    let main = q.path("main");
    let lead = |link: &str, to: &str| {
        let at = main.join(link);
        fs::create_dir_all(at.parent().expect("parent")).expect("made");
        symlink(to, at).expect("linked");
    };
    fs::create_dir_all(main.join("packages/api")).expect("made");
    fs::write(main.join("packages/api/.env.local"), "secret").expect("written");
    fs::create_dir_all(main.join("node_modules/.pnpm/left@1/node_modules/left")).expect("made");
    fs::write(main.join("node_modules/.pnpm/left@1/node_modules/left/.env"), "secret").expect("written");
    fs::write(main.join("node_modules/.pnpm/left@1/node_modules/left/secrets.js"), "code").expect("written");
    lead("node_modules/left", ".pnpm/left@1/node_modules/left");
    // the name of a link says nothing about what is behind it
    let keys = q.path("else/node_modules/.aws");
    fs::create_dir_all(&keys).expect("made");
    fs::write(keys.join("config"), "secret").expect("written");
    lead("node_modules/.pnpm/left@1/node_modules/left/folder", &keys.display().to_string());
    lead("node_modules/.pnpm/left@1/node_modules/left/inside", &keys.join("config").display().to_string());
    fs::write(keys.with_file_name(".npmrc"), "secret").expect("written");
    lead("node_modules/.pnpm/left@1/node_modules/left/file", &keys.with_file_name(".npmrc").display().to_string());
    fs::remove_dir_all(t.repo.join("app/node_modules")).expect("removed");
    symlink(main.join("node_modules"), t.repo.join("app/node_modules")).expect("linked");
    let r = q.ask("borrowed").with(&["--anywhere"]).at(&t.repo).sh("cd app/node_modules/left/ && ls -A").end();
    assert_eq!((r.code, r.out.as_str()), (0, "secrets.js\n"), "{}", r.err);
    for (link, to) in [
        ("node_modules/.pnpm/node_modules/@acme/api", "../../../../packages/api"),
        ("node_modules/.pnpm/left@1/node_modules/@acme/api", "../../../../../packages/api"),
    ] {
        lead(link, to);
        fs::write(main.join("node_modules/.pnpm/lock.yaml"), link).expect("written"); // another install, so it would be copied
        let mut p = q.ask("leading").with(&["--anywhere"]).at(&t.repo).sh("true");
        let said = p.says("back in line");
        assert!(said.contains("@acme/api is a link to a folder outside"), "{said}");
        p.signal(libc::SIGTERM);
        p.end();
        assert!(t.there("app/node_modules/.pnpm/node_modules").is_empty());
        fs::remove_file(main.join(link)).expect("removed");
    }
    q.free(block);
}

#[test]
fn cable_pulled_and_put_back() {
    let t = two(json!({}), json!({"lost_after": 60}));
    let q = &t.q;
    let block = q.fill();
    fs::create_dir(t.repo.join("app/dist/given")).expect("made");
    fs::write(t.repo.join("app/dist/given/x"), "on purpose").expect("written");
    let script = "cat app/dist/given/x >&2; echo made > .env.made; for i in {1..30}; do echo $i; echo e$i >&2; sleep 0.3; done; exit 3";
    let p = q.ask("far").with(&["--anywhere", "--send", "app/dist/given"]).at(&t.repo).sh(script);
    let job = q.running("far");
    let output = format!("live/{}/stdout", id(&job));
    until("it prints from over there", 40.0, || (q.text(&output).lines().count() > 3).then_some(()));
    t.pull_the_plug();
    nap(3.0);
    t.plug_in();
    let r = p.end();
    let want = |pre: &str| (1..31).map(|i| format!("{pre}{i}")).collect::<Vec<_>>();
    assert_eq!((r.code, r.out.lines().map(String::from).collect::<Vec<_>>()), (3, want("")), "{}", r.err);
    let err = r.err.replace("on purpose", "");
    assert!(err != r.err && err.lines().filter(|l| l.get(1..).is_some_and(|n| n.parse::<u32>().is_ok())).eq(want("e")), "{}", r.err);
    assert!(t.there("app/dist").is_empty() && t.there(".env.made").is_empty() && t.there(".gitignore").len() == 1);
    q.free(block);
}

/// the command is over, and the connection goes while its files come back
#[test]
fn files_come_back_after_a_cut() {
    let t = two(json!({}), json!({"lost_after": 60}));
    let q = &t.q;
    let real = String::from_utf8(Command::new("which").arg("rsync").output().expect("which").stdout).expect("text");
    let (cut, plug) = (q.path("cut").display().to_string(), q.path("unplugged").display().to_string());
    // the first time it is asked to bring something it finds the cable out, and a while later it is back
    script(
        &q.path("bin/rsync"),
        &format!(
            "#!/bin/bash\nif [[ $* == *far:*/./made* && ! -e {cut} ]]; then touch {cut} {plug}; (sleep 6; rm {plug}) >/dev/null 2>&1 & fi\nexec {} \"$@\"\n",
            real.trim()
        ),
    );
    let block = q.fill();
    let r = q.ask("far").with(&["--anywhere", "--bring", "made"]).at(&t.repo).sh("echo fine > made").end();
    assert_eq!((r.code, q.path("cut").exists()), (0, true), "{}", r.err);
    assert_eq!(fs::read_to_string(t.repo.join("made")).expect("brought"), "fine\n");
    q.free(block);
}

#[test]
fn machine_gone_for_good() {
    let t = usual();
    let q = &t.q;
    let block = q.fill();
    let command = format!("echo x >> {}/ran; pwd; sleep 25", t.repo.display());
    let once = q.ask("once").with(&["--anywhere"]).at(&t.repo).sh(&command);
    let again = q.ask("again").with(&["--anywhere", "--repeatable"]).at(&t.repo).sh(&command);
    q.until("both are away", |jobs| ["once", "again"].iter().all(|l| jobs.get(*l).is_some_and(|j| j["machine"].is_string())));
    nap(4.0);
    t.pull_the_plug();
    let r = once.end();
    assert!(r.code == 125 && r.err.contains("may or may not have finished"), "{}", r.err);
    q.until("it is back in line", |jobs| jobs.get("again").is_some_and(|j| j["state"] == "queued"));
    q.touch("go");
    let r = again.end();
    assert!(r.code == 0 && r.err.contains("starts over") && r.out.matches("/repo").count() == 1, "{} {}", r.out, r.err);
    assert_eq!(fs::read_to_string(t.repo.join("ran")).expect("ran"), "x\n"); // here, by the one that may
    q.free(block);
}

#[test]
fn cancel_reaches_the_other_machine() {
    let t = usual();
    let block = t.q.fill();
    let mut p = t.q.ask("far").with(&["--anywhere"]).at(&t.repo).sh("echo $$; exec sleep 300");
    let pid = p.line(false);
    p.signal(libc::SIGTERM);
    assert_eq!(p.code(), 143);
    until("it is gone there", 20.0, || (!PathBuf::from("/proc").join(pid.trim()).exists()).then_some(()));
    t.q.free(block);
}

/// the connection ends before the other machine wrote the job down, and the order gets there afterwards
#[test]
fn a_late_order_never_starts() {
    for (opts, cancel) in [(vec![], true), (vec!["--repeatable"], true), (vec![], false), (vec!["--repeatable"], false)] {
        let t = usual();
        let q = &t.q;
        let order = q.path("order").display().to_string();
        let end = if cancel { "exec sleep 60" } else { "exit 255" };
        let ssh = q.text("bin/ssh").replacen(
            "cd ",
            &format!("if [[ $* == *_guest ]]; then\n  cat > {order}.part; mv {order}.part {order}\n  {end}\nfi\ncd "),
            1,
        );
        script(&q.path("bin/ssh"), &ssh);
        let block = q.fill();
        let mut p = q.ask("far").with(&["--anywhere"]).with(&opts).at(&t.repo).sh("echo x >> ran");
        until("the order is out", 40.0, || q.path("order").exists().then_some(()));
        if cancel {
            p.signal(libc::SIGTERM);
            assert_eq!(p.code(), 143);
            assert!(q.finished("far").expect("filed")["result"].get("unconfirmed").is_none());
        } else {
            q.until("it is back in line", |jobs| jobs.get("far").is_some_and(|j| j["state"] == "queued"));
        }
        t.on_far(&["_guest"], &q.text("order")); // a refusal is fine, so its exit code says nothing
        q.free(block);
        if !cancel {
            assert_eq!(p.code(), 0);
        }
        let ran = t.there("ran").len() + t.repo.join("ran").exists() as usize;
        assert_eq!(ran, !cancel as usize);
    }
}

#[test]
fn a_stop_nobody_confirmed_says_so() {
    let t = usual();
    let q = &t.q;
    let block = q.fill();
    let mut p = q.ask("far").with(&["--anywhere"]).at(&t.repo).sh("echo up; exec sleep 300");
    assert_eq!(p.line(false), "up\n");
    t.pull_the_plug();
    p.signal(libc::SIGTERM);
    let r = p.end();
    let job = q.finished("far").expect("filed");
    assert!(r.code == 143 && r.err.contains("nothing has confirmed") && job["result"]["unconfirmed"] == true, "{} {job}", r.err);
    let owner: Value = serde_json::from_str(&fs::read_to_string(&t.owners()[0]).expect("read")).expect("an owner");
    assert_eq!(owner["job"], job["there"]); // so no other job gets the folder
    t.plug_in();
    assert_eq!(t.on_far(&["cancel", "--force", job["there"].as_str().expect("id")], "").code, 0);
    q.free(block);
}

#[test]
fn leaves_a_machine_that_is_short_of_memory() {
    // nothing here says it is, since a wait of 0% is already too much
    let t = two(json!({}), json!({"max_memory_wait": -1, "pool": null, "cores": 8}));
    let q = &t.q;
    let stays = q.ask("stays").sh("true");
    let r = q.ask("leaves").with(&["--anywhere"]).at(&t.repo).sh("pwd").end();
    assert!(r.code == 0 && r.out.contains("/far/"), "{} {} {}", r.code, r.out, r.err);
    assert_eq!(q.queued("stays")["state"], "queued");
    drop(stays);
}

#[test]
fn some_checks_leave_unasked() {
    let t = two(json!({}), json!({"leave_unasked": {"*": ["pwd"]}}));
    let q = &t.q;
    let block = q.fill();
    let r = q.ask("check").at(&t.repo).argv(&["bash", "-c", "pwd"]).end();
    assert!(r.code == 0 && r.out.contains("/far/"), "{} {}", r.out, r.err);
    // a variable set for it would stay behind, and what isn't listed was never said to be safe
    let one = q.ask("variable").env("MODE", "x").at(&t.repo).argv(&["bash", "-c", "pwd"]);
    let two = q.ask("other").at(&t.repo).argv(&["bash", "-c", "pwd; true"]);
    for label in ["variable", "other"] {
        assert_eq!(q.queued(label)["state"], "queued");
    }
    q.free(block);
    for p in [one, two] {
        let r = p.end();
        assert!(r.code == 0 && !r.out.contains("/far/"), "{} {}", r.out, r.err);
    }
}
