attribution: on

# Stevedore

A shared queue for heavy commands from coding agents. One Rust program, no daemon. README.md says how to use it and docs/how-it-works.md what it does and why.

- A command never runs outside its limits. If the queue is in trouble it waits, then stops and says the command did not run.
- It only ever stops processes it started, and never somebody else's job by itself.
- The queue itself stays inside `app-stevedore.slice`. Nothing may start a process on a timer without a cap.
- Nothing secret on disk: no environment values, no arguments.
- A job gives the same result wherever it runs. What stays on a machine between jobs may only save time.
- Machines update one at a time, so a new version has to understand the state and the messages of the one before.
- `unsafe` only in `src/sys.rs`. A new dependency needs a good reason.
- Tests are in `tests/` and start real jobs: `cargo test --release`. The ones marked `ignored` measure or stop the whole queue on the machine, so run those alone.
