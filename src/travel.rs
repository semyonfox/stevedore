//! what may go to another machine, only by reading the command and the files
use crate::blake2;
use crate::state::*;
use regex_lite::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub const TOOLS: [&str; 13] = ["node", "npm", "npx", "pnpm", "python3", "uv", "cargo", "go", "gcc", "make", "git", "docker", "java"];
const FOLDER: &str = r"[\w.@][\w./@-]*";

/// every pattern here is a constant, so one that doesn't compile fails the first test that uses it
pub fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("{pattern}: {e}"))
}

pub fn text(s: &std::ffi::OsStr) -> Res<String> {
    s.to_str().map(String::from).ok_or_else(|| Fail::Other(format!("{} isn't valid UTF-8", s.to_string_lossy())))
}

/// copied to another machine only if this doesn't match, whichever way it goes. a caller's word is not enough for secrets.
/// source code that is only called credentials.ts has to go, or the job would fail there
pub struct Private(Regex, Regex, Regex);
impl Private {
    pub fn new() -> Private {
        Private(
            re(r"(?xi)(^|/)(
            \.env[^/]* | [^/]*\.env | \.dev\.vars[^/]* | \.npmrc | \.yarnrc\.yml | \.pypirc | [._]netrc | \.pgpass | \.my\.cnf
          | \.git | \.git-credentials | \.dockercfg | \.htpasswd | \.vault-token | [^/]*_history
          | \.(ssh|aws|gnupg|kube|docker|envs|git)/.* | id_(rsa|dsa|ecdsa|ed25519).* | \.?secrets?(/.*|\.[^/]*)?
          | [^/]*(credential|secret|service[-_]?account|firebase-adminsdk|kubeconfig)([^/.]*|[^/]*\.(json|ya?ml|toml|ini|cfg|conf|properties|csv|txt))
          | ([^/]*[-_.])?(api[-_]?)?tokens?(\.txt)? | [^/]*[-_]key(\.(json|txt))?
          | [^/]*\.(pem|key|p8|p12|pfx|ppk|jks|keystore|kdbx|asc|gpg|ovpn|tfvars|tfvars\.json|dump|bak)(\.gz)?
          | [^/]*\.tfstate(\.[^/]*)? | [^/]*\.(sqlite3?|db|duckdb|rdb|mdb)([-.](wal|shm|journal|gz))? | [^/]*\.sql\.gz
        )$"),
            re(r"(?i)\.(example|sample|template|dist)(\.(json|ya?ml|toml|txt))?$|(^|[/.])(example|sample|template)\.env$"),
            re(r"(?i)\.([cm]?[jt]sx?|map|node|wasm|py|css|html|md)$"),
        )
    }
    pub fn is(&self, path: &str) -> bool {
        let path = path.strip_suffix('\n').unwrap_or(path); // a strange name must not get a key past this
        self.0.is_match(path) && !self.1.is_match(path)
    }
    /// the same for one name inside node_modules, where a package's own code can be called anything
    fn installed(&self, name: &str) -> bool {
        self.is(name) && !self.2.is_match(name)
    }
}

/// as a shell would need it written
fn quoted(command: &[String]) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    let one = |x: &String| if !x.is_empty() && x.chars().all(safe) { x.clone() } else { format!("'{}'", x.replace('\'', r#"'"'"'"#)) };
    command.iter().map(one).collect::<Vec<_>>().join(" ")
}

/// what a command runs, one after the other, or None if it can't be read well enough to be sure
pub fn steps_of(command: &[String]) -> Option<Vec<String>> {
    let mut steps = vec![quoted(command)];
    if let [shell, flags, script] = command
        && re(r"^(?:.*/)?(?:ba|z)?sh$").is_match(shell)
        && re("^-[a-z]*c$").is_match(flags)
    {
        if script.contains(|c| "$`|<>(){}\n".contains(c)) || re("(?:^|[^&])&(?:[^&]|$)").is_match(script) {
            return None;
        }
        steps = re(r"\s*(?:&&|;)\s*").split(script.trim()).filter(|x| !x.is_empty()).map(String::from).collect();
    }
    let variables = re(r"^(?:\w+=\S*\s+)+");
    Some(steps.iter().map(|x| variables.replace(x, "").into_owned()).collect())
}

/// where a command starts each tool. a folder can name its own version of one
pub fn starts_in(command: &[String], tools: &[String]) -> Vec<(String, String)> {
    let (mut found, mut at) = (BTreeSet::new(), PathBuf::from("."));
    let (cd, moves) = (re(&format!("^cd ({FOLDER})$")), re(r"^(?:cd|pushd|popd)\b"));
    let other = re(&format!(r"^pnpm(?: -\S+)*? (?:-C |--dir[ =])({FOLDER})(?: |$)"));
    for step in steps_of(command).unwrap_or_default() {
        if let Some(m) = cd.captures(&step).filter(|_| !step.contains("..")) {
            at = at.join(&m[1]);
            continue;
        }
        if moves.is_match(&step) {
            break; // to somewhere this can't follow
        }
        let folder = other.captures(&step).filter(|m| !m[1].contains("..")).map_or(at.clone(), |m| at.join(&m[1]));
        for t in tools {
            if re(&format!(r"(?:^|[\s/]){}(?:$|\s)", regex_lite::escape(t))).is_match(&step) {
                found.insert((t.clone(), normal(&folder)));
            }
        }
    }
    let rest: Vec<_> = tools.iter().filter(|t| !found.iter().any(|f| f.0 == **t)).map(|t| (t.clone(), ".".to_string())).collect();
    found.extend(rest);
    found.into_iter().collect()
}

/// a path without . and .., never empty
fn normal(p: &Path) -> String {
    let p = tidy_path(p);
    if p.as_os_str().is_empty() { ".".into() } else { p.to_string_lossy().into_owned() }
}

fn tidy_path(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in p.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if matches!(out.components().next_back(), Some(Component::Normal(_))) => {
                out.pop();
            }
            Component::ParentDir if out.has_root() => {}
            x => out.push(x),
        }
    }
    out
}

/// without links, also when the last part of it doesn't exist
pub fn real(p: &Path) -> PathBuf {
    let p = std::path::absolute(p).unwrap_or_else(|_| p.into());
    let mut rest = vec![];
    for top in p.ancestors() {
        if let Ok(found) = top.canonicalize() {
            return tidy_path(&rest.iter().rev().fold(found, |a, x| a.join(x)));
        }
        rest.push(top.components().next_back().map(|c| c.as_os_str().to_owned()).unwrap_or_default());
    }
    p
}

/// a pattern with * ? and [abc], as in a shell
fn glob(pattern: &str) -> Regex {
    let mut out = String::from("(?s)^");
    let mut rest = pattern;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '*' => out += ".*",
            '?' => out += ".",
            '[' => {
                let skip = usize::from(rest.starts_with('!')) + 1; // a ] right after the [ is an ordinary one
                match rest.get(skip..).and_then(|r| r.find(']')).map(|i| i + skip) {
                    None => out += r"\[",
                    Some(end) => {
                        let set = rest[..end].replace('\\', r"\\").replace('[', r"\[").replace('&', r"\&").replace('~', r"\~");
                        out += &match set.strip_prefix('!') {
                            Some(s) => format!("[^{s}]"),
                            None => format!("[{}]", set.replace('^', r"\^")),
                        };
                        rest = &rest[end + 1..];
                    }
                }
            }
            _ => out += &regex_lite::escape(c.encode_utf8(&mut [0; 4])),
        }
    }
    Regex::new(&(out + "$")).unwrap_or_else(|_| re("^$")) // a pattern nobody can read allows nothing
}

/// whether every step of a command is one that was proven to give the same result elsewhere
pub fn on_the_list(command: &[String], allowed: &[&String]) -> bool {
    let (no, yes): (Vec<&String>, Vec<&String>) = allowed.iter().partition(|x| x.starts_with('!'));
    let no: Vec<Regex> = no.iter().map(|x| glob(&x[1..])).collect();
    let yes: Vec<Regex> = yes.iter().map(|x| glob(x)).collect();
    let harmless = re(&format!(r"^(?:cd {FOLDER}|export \w+=\S*|echo .*|exit \d+)$"));
    let started_by = re(r"^(?:npx|(?:pnpm|npm)(?: --filter \S+| -C \S+)? exec(?: --)?) ");
    let (bin, manager, plain) = (re(r"^(?:\./|\S+/)*node_modules/\.bin/"), re("^p?npm "), re(" (?:run|-s|--silent) "));
    steps_of(command).is_some_and(|steps| {
        steps.iter().all(|step| {
            if harmless.is_match(step) && !(step.starts_with("cd ") && step.contains("..")) {
                return true;
            }
            let step = started_by.replace(step, "");
            let mut step = bin.replace(&step, "").into_owned();
            if manager.is_match(&step) {
                // `pnpm run -s lint` is `pnpm lint`
                while plain.is_match(&step) {
                    step = plain.replace(&step, " ").into_owned();
                }
            }
            !no.iter().any(|x| x.is_match(&step)) && yes.iter().any(|x| x.is_match(&step))
        })
    })
}

pub struct Repo {
    /// the checkout's top folder
    pub root: String,
    /// the .git folder that all worktrees of the project share
    pub shared: String,
}

impl Repo {
    pub fn here() -> Option<Repo> {
        let p = Command::new("git").args(["rev-parse", "--show-toplevel", "--path-format=absolute", "--git-common-dir"]).output().ok()?;
        let text = String::from_utf8(p.stdout).ok()?;
        let (root, shared) = text.trim_end().split_once('\n')?;
        p.status.success().then(|| Repo { root: root.into(), shared: shared.into() })
    }

    /// what may_leave can call this repository, the surest name first: owner/name from its origin, then where its main
    /// checkout is. a folder's name alone is last, since any other checkout can have it too
    pub fn names(&self) -> Vec<String> {
        let origin = Command::new("git").args(["-C", &self.root, "config", "--get", "remote.origin.url"]).output().ok();
        let origin = origin.and_then(|p| String::from_utf8(p.stdout).ok()).unwrap_or_default();
        let origin = origin.trim().trim_end_matches('/').trim_end_matches(".git");
        let owner_name = re(r"^(?:\w+://[^/]+/|[^/:]+:/?)(?:.*/)?([^/]+/[^/]+)$").captures(origin).map(|m| m[1].to_lowercase());
        let main = Path::new(&self.shared).parent().unwrap_or(Path::new("/"));
        let path = real(main);
        let short = path.strip_prefix(real(&USER)).ok().map(|p| format!("~/{}", p.display()));
        let folder = main.file_name().unwrap_or_default().to_string_lossy().into_owned();
        [owner_name, short, Some(path.to_string_lossy().into_owned()), Some(folder)].into_iter().flatten().collect()
    }
}

impl Repo {
    /// whether every step of this command is on the list for all repositories or for this one
    pub fn lists(&self, lists: &BTreeMap<String, Vec<String>>, command: &[String]) -> bool {
        let named = |n: String| lists.iter().find(|(k, _)| **k == n || k.contains('/') && k.to_lowercase() == n);
        let own = self.names().into_iter().find_map(named).map(|x| x.1);
        let allowed: Vec<&String> = lists.get("*").into_iter().chain(own).flatten().collect();
        on_the_list(command, &allowed)
    }
}

/// a variable that was set for this command and not in the shell around it, such as one before it on the line.
/// it would stay behind, so the result could differ
pub fn set_for_this() -> Option<String> {
    let Ok(before) = std::fs::read(format!("/proc/{}/environ", std::os::unix::process::parent_id())) else {
        return Some("something".into());
    };
    let before: BTreeSet<&[u8]> = before.split(|b| *b == 0).collect();
    let own = |k: &str| ["PATH", "PWD", "OLDPWD", "SHLVL", "_"].contains(&k) || k.starts_with("STEVEDORE_");
    std::env::vars_os()
        .filter(|(k, v)| !before.contains(&[k.as_bytes(), b"=", v.as_bytes()].concat()[..]))
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .find(|k| !own(k))
}

pub struct Asked<'a> {
    pub command: &'a [OsString],
    pub env: &'a [String],
    pub bring: &'a [String],
    pub send: &'a [String],
}

/// why this command has to stay on this machine, or None
pub fn cannot_travel(a: &Asked, repo: Option<&Repo>, may_leave: Option<&BTreeMap<String, Vec<String>>>) -> Option<String> {
    let Some(repo) = repo else { return Some("this folder is not in a git repository, so there is no safe list of files to copy".into()) };
    let root = &repo.root;
    if real(&USER).starts_with(real(Path::new(root))) {
        return Some(format!("its repository is {root}, so everything in your home folder would go along"));
    }
    let Ok(command) = a.command.iter().map(|x| text(x)).collect::<Res<Vec<String>>>() else {
        return Some("the command isn't valid UTF-8".into());
    };
    let line = command.join(" ");
    // a copy has no history. git fails there, and a script that swallows that would pass without checking anything
    if let Some(past) = names_history(&line) {
        return Some(format!("{past} compares with an earlier commit, and only this machine has the history"));
    }
    let path = re(r#"(?:~|\$HOME|\$\{HOME\}|/(?:home|tmp|mnt|media|srv|root))(?:/[^\s'";:|&)]*)?"#);
    let mut at = 0;
    while let Some(m) = path.find_at(&line, at) {
        // a folder called /home inside another path is not the one that matters
        if m.as_str().starts_with('/') && line[..m.start()].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '.') {
            at = m.start() + 1;
            continue;
        }
        at = m.end();
        if m.as_str() != root && !m.as_str().starts_with(&format!("{root}/")) {
            return Some(format!("the command names {}, which is outside this repository", m.as_str()));
        }
    }
    if may_leave.is_some_and(|lists| !repo.lists(lists, &command)) {
        return Some(format!(
            "it is not on the list of checks that give the same result elsewhere, see may_leave in {}",
            HOME.join("config.json").display()
        ));
    }
    let secret = re("(?i)TOKEN|SECRET|PASS|KEY|CREDENTIAL|DATABASE_URL|DSN|COOKIE");
    if let Some(name) = a.env.iter().find(|n| secret.is_match(n)) {
        return Some(format!("{name} looks like a secret, and those stay on this machine"));
    }
    let top = real(Path::new(root));
    if let Some(p) = a.bring.iter().chain(a.send).find(|p| !real(Path::new(p)).starts_with(&top)) {
        return Some(format!("{p} is outside this repository"));
    }
    let private = Private::new();
    a.send.iter().find(|p| private.is(&inside(p, root))).map(|p| format!("{p} looks private"))
}

/// --changed, origin/, HEAD, or what looks like a commit
fn names_history(line: &str) -> Option<String> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let options = re(r"--(?:changed|since|onlyChanged)\b|\borigin/|\bHEAD\b").find(line).map(|m| (m.start(), m.as_str().to_string()));
    let commit = re("[0-9a-f]+")
        .find_iter(line)
        .find(|m| {
            (7..=40).contains(&m.len())
                && m.as_str().contains(|c: char| c.is_ascii_lowercase())
                && !line[..m.start()].ends_with(|c| word(c) || "/.-".contains(c))
                && !line[m.end()..].starts_with(word)
        })
        .map(|m| (m.start(), m.as_str().to_string()));
    options.into_iter().chain(commit).min().map(|x| x.1)
}

/// a path the caller named, as seen from the top of the repository
pub fn inside(path: &str, root: &str) -> String {
    let full = tidy_path(&std::path::absolute(path).unwrap_or_else(|_| path.into()));
    full.strip_prefix(root).map_or_else(|_| full.to_string_lossy().into_owned(), normal)
}

pub struct ToSend {
    pub files: Vec<String>,
    pub held_back: Vec<String>,
    /// those of the files that git ignores, and that only go because the caller named them
    pub asked: Vec<String>,
}

/// tracked and new files, never ignored ones. returns (files, files held back)
pub fn files_to_send(root: &str, extra: &[String]) -> Res<ToSend> {
    let p = Command::new("git").args(["-C", root, "ls-files", "-coz", "--exclude-standard"]).output()?;
    if !p.status.success() {
        return Err(Fail::Other("git can't list the files".into()));
    }
    let names = String::from_utf8(p.stdout).map_err(|_| Fail::Other("a file name isn't valid UTF-8".into()))?;
    let top = Path::new(root);
    let mut files: BTreeSet<String> =
        names.split('\0').filter(|f| !f.is_empty() && top.join(f).symlink_metadata().is_ok()).map(String::from).collect();
    let listed = files.clone();
    for path in extra {
        let full = tidy_path(&top.join(path));
        if full.is_dir() {
            all_below(&full, top, &mut files)?;
        } else if full.is_file() {
            files.insert(path.clone());
        }
    }
    let private = Private::new();
    // git names another repository in here as one folder, with a / at the end, and says nothing about what is in it
    let (held_back, files): (Vec<String>, _) = files.into_iter().partition(|f| f.ends_with('/') || private.is(f));
    let asked = files.iter().filter(|f| !listed.contains(*f)).cloned().collect();
    Ok(ToSend { files, held_back, asked })
}

fn all_below(folder: &Path, top: &Path, files: &mut BTreeSet<String>) -> Res<()> {
    for e in fs::read_dir(folder)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            all_below(&e.path(), top, files)?;
        } else {
            files.insert(text(e.path().strip_prefix(top).unwrap_or(&e.path()).as_os_str())?);
        }
    }
    Ok(())
}

pub fn modules_in(root: &str, files: &[String]) -> Vec<String> {
    let of = |f: &String| f.strip_suffix("package.json").filter(|p| p.is_empty() || p.ends_with('/')).map(|p| format!("{p}node_modules"));
    let found: BTreeSet<String> = files.iter().filter_map(of).filter(|m| Path::new(root).join(m).is_dir()).collect();
    found.into_iter().collect()
}

fn listed(folder: &Path) -> Res<Vec<fs::DirEntry>> {
    let mut all = fs::read_dir(folder)?.collect::<Result<Vec<_>, _>>()?;
    all.sort_by_key(|e| e.file_name());
    Ok(all)
}

/// names what is installed without reading it all, which takes a minute on a busy disk. None if it can't tell
pub fn install_id(root: &str, modules: &[String]) -> Res<Option<String>> {
    if modules.is_empty() {
        return Ok(None);
    }
    let link = |e: &fs::DirEntry| e.file_type().is_ok_and(|t| t.is_symlink());
    let mut seen = b"2".to_vec(); // raise this when settle_in changes, or old copies stay as they are
    for m in modules {
        let top = Path::new(root).join(m);
        seen.extend(m.as_bytes());
        // what pnpm and npm say they installed, and the one common package that writes code in here afterwards
        let store = top.join(".pnpm");
        let lock = [store.join("lock.yaml"), top.join(".package-lock.json")].into_iter().find(|f| f.exists());
        if let Some(lock) = lock {
            seen.extend(fs::read(lock)?);
            let mut made: Vec<PathBuf> = below(&top.join(".prisma/client"));
            if store.is_dir() {
                let entries = listed(&store)?;
                if !store.is_symlink() && entries.iter().any(link) {
                    // mostly borrowed. the rest is this worktree's own version
                    for e in entries.iter().filter(|e| !link(e)) {
                        seen.extend(e.file_name().as_bytes());
                        let t = fs::metadata(e.path())?;
                        seen.extend(format!(" {} ", t.mtime() * 1_000_000_000 + t.mtime_nsec()).bytes());
                    }
                }
                let prisma = entries.iter().filter(|e| e.file_name().as_bytes().starts_with(b"@prisma+client"));
                made.extend(prisma.flat_map(|e| below(&e.path().join("node_modules/.prisma/client"))));
            }
            made.sort();
            for f in made {
                let t = fs::metadata(&f)?;
                seen.extend(f.file_name().unwrap_or_default().as_bytes());
                seen.extend(format!(" {} {}", t.len(), t.mtime()).bytes());
            }
        } else {
            // a workspace package holds only links into the main install
            for e in listed(&top)? {
                let some = if e.file_name().as_bytes()[0] == b'@' { listed(&e.path())? } else { vec![e] };
                for x in some {
                    if link(&x) {
                        seen.extend(x.file_name().as_bytes());
                        seen.push(b' ');
                        seen.extend(fs::read_link(x.path())?.as_os_str().as_bytes());
                    } else if x.file_name().as_bytes()[0] != b'.' {
                        return Ok(None);
                    }
                }
            }
        }
    }
    Ok(Some(blake2::hex9(b"", &seen)))
}

fn below(folder: &Path) -> Vec<PathBuf> {
    fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path()).collect()
}

/// links may lead around this repository or into a pnpm store, which worktrees often borrow from each other.
/// any other link could lead to anything, so it is not followed. returns the first of those
pub fn strange_link(root: &str, modules: &[String]) -> Res<Option<String>> {
    let homes: Vec<PathBuf> = [real(Path::new(root))].into_iter().chain(modules.iter().map(|m| real(&Path::new(root).join(m)))).collect();
    let strange = |e: &fs::DirEntry| {
        let to = real(&e.path());
        e.file_type().is_ok_and(|t| t.is_symlink())
            && !to.to_string_lossy().contains("/node_modules/.pnpm")
            && !homes.iter().any(|h| to.starts_with(h))
    };
    for m in modules {
        for e in listed(&Path::new(root).join(m))? {
            let name = format!("{m}/{}", e.file_name().to_string_lossy());
            if strange(&e) {
                return Ok(Some(name));
            }
            let own = e.file_name();
            if own == ".pnpm" {
                // packages of the workspace itself, for whoever imports one without saying so
                let hoisted = e.path().join("node_modules");
                for x in fs::read_dir(&hoisted).into_iter().flatten().flatten() {
                    let scope = x.file_name().as_bytes()[0] == b'@' && !strange(&x);
                    let some = if scope { fs::read_dir(x.path())?.collect::<Result<Vec<_>, _>>()? } else { vec![x] };
                    if let Some(x) = some.iter().find(|x| strange(x)) {
                        return Ok(Some(format!(
                            "{name}/node_modules/{}",
                            inside(&x.path().to_string_lossy(), &hoisted.to_string_lossy())
                        )));
                    }
                }
            }
            if (own == ".pnpm" || (own == ".bin" || own.as_bytes()[0] == b'@') && e.path().is_dir())
                && let Some(x) = listed(&e.path())?.iter().find(|x| strange(x))
            {
                return Ok(Some(format!("{name}/{}", x.file_name().to_string_lossy())));
            }
        }
    }
    Ok(None)
}

/// what a copy of an install has to leave out, as patterns for rsync, or the link that keeps the whole job here.
/// rsync follows every link that leads out of what it copies, so each of those has to end in another node_modules
pub fn leave_out(root: &str, module: &str, caches: &[&str]) -> Res<Result<Vec<String>, String>> {
    let folder = Path::new(root).join(module);
    // a borrowed install is copied by itself, any other as a part of the repository
    let at = if folder.is_symlink() { PathBuf::new() } else { module.into() };
    let mut found = Walk { private: Private::new(), out: vec![], strange: None };
    found.out.extend(caches.iter().map(|c| format!("/{}", at.join(c).display())));
    found.walk(&folder, &at, caches, 0)?;
    Ok(found.strange.map_or(Ok(found.out), |s| Err(format!("{module}/{s}"))))
}

struct Walk {
    private: Private,
    out: Vec<String>,
    strange: Option<String>,
}

impl Walk {
    /// a folder like .aws. a package may be called secrets
    fn closed(&self, name: &str) -> bool {
        name.starts_with('.') && self.private.is(&format!("{name}/x"))
    }

    fn walk(&mut self, folder: &Path, at: &Path, skip: &[&str], depth: usize) -> Res<()> {
        for e in fs::read_dir(folder)? {
            let e = e?;
            let (own, kind) = (e.file_name(), e.file_type()?);
            let name = own.to_string_lossy();
            if self.strange.is_some() || skip.iter().any(|s| *s == name) {
                continue;
            }
            let here = at.join(&own);
            let (mut to, mut hidden) = (e.path(), false);
            if kind.is_symlink() {
                let target = fs::read_link(&to)?;
                if !leads_out(at, &target) {
                    continue; // it goes over as a link
                }
                let Ok(end) = to.canonicalize() else { continue };
                let after: Vec<_> =
                    end.components().skip_while(|c| c.as_os_str() != "node_modules").map(|c| c.as_os_str().to_string_lossy()).collect();
                if depth > 60 || after.is_empty() {
                    self.strange = Some(here.to_string_lossy().into_owned());
                    continue;
                }
                // a link can have any name, so where it ends counts as well
                hidden =
                    after.iter().any(|part| self.closed(part)) || end.is_file() && after.last().is_some_and(|x| self.private.installed(x));
                to = end;
            }
            let is_folder = kind.is_dir() || kind.is_symlink() && to.is_dir();
            if hidden || if is_folder { self.closed(&name) } else { self.private.installed(&name) } {
                // only a pattern with one of these in it has a use for backslashes
                let path = format!("/{}", here.display());
                let special = path.contains(['*', '?', '[']);
                self.out.push(if special { re(r"[\\*?\[]").replace_all(&path, r"\$0").into_owned() } else { path });
            } else if is_folder {
                self.walk(&to, &here, &[], depth + 1)?;
            }
        }
        Ok(())
    }
}

/// whether rsync takes this link for one that ends outside of what it copies. it only reads the text
fn leads_out(at: &Path, target: &Path) -> bool {
    let mut depth = at.components().count();
    let mut down = false;
    for part in target.components() {
        match part {
            Component::RootDir | Component::Prefix(_) => return true,
            Component::ParentDir if depth == 0 || down => return true,
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => (depth, down) = (depth + 1, true),
            Component::CurDir => {}
        }
    }
    false
}
