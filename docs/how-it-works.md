# How it works

There is no daemon and nothing listens. The shared state is in `~/.local/state/stevedore`. Every `stevedore run` is a client that waits in line. One of them is the lookout and checks the state every 3 seconds for all of them. The others sleep until it wakes them, and one takes over if the lookout goes away. Each job runs in a systemd scope of its own, outside the agent's cgroup, so it survives the agent.

## When a job starts

A job starts when its memory fits in what is really available, minus the reserve and minus what running jobs may still grow to. While swap is full, another 1.5G stays free. Nothing starts here while work on the machine keeps waiting for memory, not counting a job that is up against its own limit, but jobs that may leave are still sent. Jobs may claim all but 2 cores, less what work outside the queue is using, and never less than a third of them. Being short of cores never stops the queue: one job may always run.

What a job is expected to need comes from its last 8 runs. How long it takes comes only from the runs that ended with exit 0. Most commands are new, though, and most use far less than they ask for. So after the first 30 jobs, a new one is planned with what 95 in 100 recent jobs stayed below, as a share of their `-m` and `-c`. Before that, it is planned with what you asked for, or with half of the default. The hard limits stay as they are. A running job that doesn't use what it claimed gives most of it back between its 2nd and 10th minute.

Smaller jobs fill the gaps around a big one. Once the front job has waited 10 minutes, room is kept for it on one machine, and only jobs known to end in time may still slip in there.

For each machine the finish time is the time to copy, plus the usual run time, adjusted for that machine's speed and load. The job goes to the best one with room. The time to copy comes from what that machine has already, what such copies needed before, the speed of the link as earlier copies showed it, and how many other copies are using it. So a machine behind a slow link gets the jobs with little to copy.

If a copy meets a much slower network than planned and this machine has room by then, the job comes back and runs here.

## What gets sent

Only what the other machine can't get by itself. It keeps the work folders of earlier jobs, with everything installed, so usually only changed files go over.

- **Another lockfile:** it clones the folder it has and gets the packages that differ. The older install stays for worktrees that still use it, if the disk can share blocks between copies (btrfs, xfs).
- **Nothing there yet:** it installs from its own package store and the registry with the repository's lockfile, without running any package's scripts. Private registries don't work that way, because tokens are never sent. Then everything is copied.
- **After either one,** rsync compares every file of the install with the sender's and corrects the differences. A bad cache costs time, but never changes what a job sees.

Copied installs name their own folder, because pnpm writes the full path of an install into its start scripts. The sender's `node_modules` is only ever read, and the package store is copied from, not linked to.

An install that is a link to another checkout is copied too. If a link in there leads to a package of that checkout, the job stays here, since the folder behind it could hold anything. Private files inside `node_modules` stay behind like all others.

A whole repository is always sent, not just the packages a command seems to need. Tests and linters read files that no package lists, so leaving some out could change a result.

One thing goes unnoticed: a file edited by hand inside `node_modules` after the install was sent. That includes a changed `patch-package` patch, because the lockfile stays the same. Run such a job here.

## What stays between jobs

Two things a build leaves behind stay for the next job of the same repository, because the tools can tell what is out of date:

- **Cargo's `target`**, for jobs that run `cargo`. Files that differ get a new time, so an older file from another worktree is never taken for unchanged. Unless only `.rs` files changed, everything of your own is built again and only the packages from the registry are reused.
- **Next.js's `.next/cache/turbopack`**, as long as the install is the same.

Your source files stay too, so next time only the changes go over. Everything else goes as soon as the job is over: what it made, such as `dist` and `.eslintcache`, and files you named with `--send`. If your machine dies before it can say so, the whole folder goes later, after an hour at the earliest. Go keeps its build cache in the home folder and checks it by content, so it is always warm.

Work folders nobody used for 3 days go, or for 14 days if the repository ran at least 5 jobs in the last week. They may fill `work_cap`, and the least recently used go first.

## Limits of the queue itself

Its clients, the lookout and all copying run in `app-stevedore.slice` with 512M and 256 tasks, so a fault in it can only take down the queue. It refuses new jobs at 200 tasks. There is never more than one call to another machine at a time, and a slow answer counts as no room. When the machine is short of cores, memory or disk it looks less often and sends fewer jobs at a time. When everything stood still for a fifth of the last 10 seconds, waiting for memory, it sends nothing either.

Each machine applies its own limits, so two senders can't overload it.

## Settings

In `~/.local/state/stevedore/config.json`, on each machine. Leave out what you don't want to change. Sizes are in bytes and times in seconds.

| Setting | Default | Meaning |
| --- | --- | --- |
| `cores` | all but 2 | what jobs may claim together |
| `busy_cores` | a third | what is left for jobs however busy the rest is |
| `reserve` | 4G, or a quarter of the memory if that is less | memory that stays free |
| `no_swap_reserve` | 1.5G | kept free on top while swap is full |
| `max_memory_wait` | 10 | nothing starts while something waited for memory for more than this share of the last minute, in percent |
| `max_memory_stall` | 5 | the same for everything standing still, over 10 seconds |
| `pool` | none | a ceiling on what jobs claim in memory together |
| `age_step` | 1800 | waiting this long is worth one priority level |
| `head_patience` | 600 | after this long, room is kept for the front job |
| `machines` | none | where `--anywhere` jobs may go, by SSH name, with a rough `speed` next to this one |
| `may_leave` | everything | the only commands that may go, see below |
| `leave_unasked` | none | commands that may go without `--anywhere`, see below |
| `copies` | 2 | jobs being sent at once |
| `copies_busy` | 1 | the same while this machine is busy |
| `lock_wait` | 30 | how long to try for the lock on the shared state before saying so |
| `ask_every` | 10 | how often another machine is asked for room while a job waits for one |
| `lost_after` | 180 | how long a machine may stay away before its job counts as lost |
| `work_cap` | a tenth of the disk, 40G at most | disk for work folders of guests |
| `guests` | none | what this machine takes from others. Without it, nothing |

In `guests`:

| Setting | Default | Meaning |
| --- | --- | --- |
| `cores`, `mem` | 2, 2G | for all guests together |
| `max_cores`, `max_mem` | 2, 2G | for one job |
| `min_disk` | 10G | takes nothing with less free disk |
| `min_battery` | 0 | takes nothing new on battery below this percentage |
| `repeatable_only` | false | for machines that may vanish, such as a laptop |
| `priorities` | all | for example `["low"]` |
| `quiet` | none | times of day without guests, such as `["01:00-05:00"]` |
| `not_while` | none | programs that must have the machine to themselves, such as `["restic"]` |

`may_leave` lists commands by repository, with `*` for all of them and `!` to forbid. A repository is named by its origin (`you/shop`) or by its folder. Plain steps joined by `&&` or `;` are read one by one. A command with pipes, variables or redirects can't be checked that way and stays here.

```json
{"may_leave": {"*": ["eslint *", "!* --fix*"], "you/shop": ["pnpm lint"]}}
```

`leave_unasked` is written the same way, for commands that only read, such as type checks, linters and most tests. They are treated as `--repeatable`. Leave builds out, because what they write is lost without `--bring`. A command that has a variable set in front of it stays here, since the variable would stay behind.

```json
{"leave_unasked": {"*": ["eslint *", "tsc --noEmit*"], "you/shop": ["pnpm test"]}}
```

`STEVEDORE_HOME` puts the state and settings somewhere else.
