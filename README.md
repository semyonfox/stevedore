# Stevedore

A shared queue for heavy commands from coding agents. Put `stevedore run` in front of a build or a test suite. It waits until enough memory and cores are free, streams the output and exits with the command's own exit code. Several agents can then work on one computer without freezing it, and spare machines can take some of the load.

```sh
$ stevedore run -m 4G -c 4 -- cargo test
stevedore: 3f9a1c waiting, 1 of 1 in line: needs 4.0G memory, 2.1G spare after the reserve of 4.0G. see stevedore status
stevedore: 3f9a1c started, 4 cores and 4.0G
...
stevedore: 3f9a1c cargo test: exit 0, ran 1m12s, waited 48s, peak 2.6G of 4.0G
```

It is one static program of about 1.5 MB. There is no daemon, no port and no database, and systemd enforces the limits.

## Install

```sh
curl -fsSL https://github.com/semyonfox/stevedore/releases/latest/download/install.sh | sh
```

This checks the download against its checksum and puts it in `~/.local/bin`. It needs no sudo and won't replace a file it didn't install. Run it again to update, also while jobs run or wait. To remove the program and its three slice files:

```sh
curl -fsSL https://github.com/semyonfox/stevedore/releases/latest/download/install.sh | sh -s -- --uninstall
```

By hand, with the files from the [latest release](https://github.com/semyonfox/stevedore/releases/latest):

```sh
sha256sum --ignore-missing -c SHA256SUMS
install -Dm 755 stevedore-x86_64-linux ~/.local/bin/stevedore
```

On arm64 the file is `stevedore-aarch64-linux`. The script won't touch a copy you put there by hand, so update and remove that by hand too. Settings and results stay in `~/.local/state/stevedore` until you delete them.

**It needs** Linux on x86-64 or arm64, cgroup v2 and a systemd user session (systemd 252 or later, and `systemctl --user status` should work). Sending jobs to other machines also needs git, rsync 3.2.3 and SSH keys. It doesn't run on macOS, on Windows, or in containers without systemd.

**Memory:** 4G always stays free for the rest of the machine, or a quarter of the memory if that is less. To change it, put for example `{"reserve": 1073741824}` in `~/.local/state/stevedore/config.json`.

The first time it runs, it writes three small slice files to `~/.config/systemd/user`. Two hold the limits of the queue itself. The third, `app-jobq.slice`, is where the jobs run, and has the program's first name.

## Use

| Option | Meaning |
| --- | --- |
| `-m 4G` | the most memory the job can use, 2G if you leave it out, or more once this command has needed more. A process that goes over it is killed. Nothing outside the job is, and the job never counts as passed |
| `-c 4` | the most cores it can use, 2 if you leave it out |
| `-p high\|normal\|low` | priority. Every 30 minutes of waiting is worth one level, so low always runs in the end |
| `--anywhere` | may run on another machine |
| `--repeatable` | the same, and safe to start over if that machine disappears halfway |
| `--expect 10m` | usual run time, used to spot stalls |
| `--keep` | stopping the client leaves a running job running. A waiting one is still dropped |
| `--now` | skip the queue but keep the limits |

- `stevedore status` shows what runs, what waits and why.
- `stevedore wait ID` attaches to a job that has started, or replays a finished one. It exits with the job's code.
- A job that was stopped early says who did it, such as `SIGTERM from codex (pid 812), started by node (pid 790)` or `stevedore cancel` and the thread it ran in. `status` and `wait` show it too.
- `cancel`, `hold`, `release` and `prio` take an ID.
- `stevedore check` lists jobs that look stalled, stuck or submitted twice. It only reports.
- `stevedore hold --for 30m` keeps the machine quiet, for a deploy or a benchmark. It ends by itself. Jobs with the same `STEVEDORE_OWNER` may still start.
- `stevedore off` stops the queue at once. Waiting jobs are dropped. Running ones finish, but the commands that follow them end with 137, so get their results with `stevedore wait ID`. `stevedore on` undoes it.

### Tell your agents

Something like this in `AGENTS.md` or `CLAUDE.md` is enough:

> Run builds, test suites and other heavy commands through `stevedore run -- COMMAND`. Start it once as a background command, without a trailing `&`, and allow time for the wait as well as the run. Carry on with other work and collect the output and exit code once when it ends. Don't poll `status`. If you lose the result, `stevedore wait ID` gets it back without running anything again. Exit code 125 with "YOUR COMMAND DID NOT RUN" means exactly that. Do what it says or submit it again, and never run it outside the queue.

Instructions get forgotten, so there is also a hook. `stevedore guard` reads the command an agent is about to run, takes 2 ms, and stops the usual builds, test suites, linters and installs of JavaScript, Rust, Go, Python (pytest), Gradle and Flutter, and ffmpeg. The agent sees the line to use instead. Everything else passes, such as `make`, Maven, .NET and Docker, and so does everything when the queue is off. For Claude Code, in `~/.claude/settings.json`:

```json
{"hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "~/.local/bin/stevedore guard", "timeout": 5}]}]}}
```

Codex takes the same block in `~/.codex/hooks.json`, and runs it once you have trusted it with `/hooks`.

Set `STEVEDORE_OWNER` to something different for each agent, and they can't cancel each other's jobs by accident. Without it, the thread ID that T3 Code sets is used.

## Other machines

Install it on each of them and run `loginctl enable-linger` there. Then say on the machine that receives what it takes, in `~/.local/state/stevedore/config.json`:

```json
{"guests": {"cores": 4, "mem": 8589934592, "max_cores": 4, "max_mem": 4294967296}}
```

And on the one that sends, where jobs may go. `desktop` is a name from your SSH config, and `speed` compares its processor with this one:

```json
{"machines": {"desktop": {"speed": 0.8}}}
```

A job marked `--anywhere` now starts wherever it should finish first. It gets a copy of the repository's tracked and new files plus `node_modules`. Output, exit code and Ctrl-C work as if it ran here.

- **Files:** ignored files stay behind, so name what the job needs with `--send dist`, and what you want back with `--bring coverage`.
- **Secrets:** files that git ignores never go, unless you name them. Files with the usual names for secrets stay behind as well: `.env` files, private keys, credentials, access tokens, Terraform state and database files. That goes by name, so a secret in an ordinary source file would travel, and so would a `.sql` file. Variables stay behind too, except a few such as `CI`. `--env NAME` passes one on.
- **Other repositories** inside this one, such as worktrees, stay behind. So does everything if your home folder is itself the repository.
- **History:** the copy has none, so a command that names an earlier commit stays here.
- **Lost connections:** it reconnects and carries on. After 3 minutes without the machine, a `--repeatable` job starts over elsewhere. Any other job fails with exit code 125, because nobody can tell how far it got.

It suits type checks, lint, unit tests and builds. It doesn't suit anything that needs a local database, a running service or a secret.

[docs/how-it-works.md](docs/how-it-works.md) has all settings, how it picks a machine, and what stays there between jobs.

## Good to know

- The command gets no input, so pipes into it and prompts don't work.
- `docker build` and `docker run` do their work in Docker's own cgroup, so the limits don't reach them.
- Processes left behind when a command exits are stopped, so don't start dev servers with it.
- It never runs a command outside its limits. If the queue is in trouble the command waits, and after 10 minutes it gives up and says so.
- Environments and arguments are never written to disk. Output is kept for 14 days in private files, so a command that prints a secret has it stored until then. Old output goes when a later job ends, or with `stevedore status`.
- Other machines run your code as your user. Only list machines you trust.
- It is made for one person's machines. There are no accounts, and no sharing between users.

## Build and test

```sh
cargo build --release
cargo test --release
```

The tests start real jobs with real limits, so they need a systemd user session as well.

## Licence

[MIT](LICENSE). The released programs also contain musl and a few Rust libraries. Their licences are in `third-party-licences.tar.gz`, next to each release.
