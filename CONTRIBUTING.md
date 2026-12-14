# Contributing

## Public scope

sensei is a Maestro-style YAML UI-test runner for droidsim (apksim). It drives the sim over its
control socket: it does not instrument the app, ship a driver, or host a device.

Contributions must keep this repository self-contained. Do not add private app or package names,
real device-farm endpoints, credentials, provider secrets, or internal deployment procedures.
Documentation describes public behaviour and public build steps only.

## Zero data retention

sensei sends nothing off the machine it runs on. This is a foundation of the project, not a feature
and not a setting.

In code, that means:

- No network client. The only socket sensei opens is the sim's local Unix socket.
- No telemetry, analytics, crash reporting, update check, or "anonymous usage" ping.
- No credentials, tokens or API keys in the repository or in the binary.
- Flow files, UI dumps, screenshots and logs stay on the machine that produced them. sensei writes
  only what you ask for: an output file, a screenshot PNG, and the debug frames behind the
  `SENSEI_DEBUG*` environment variables.
- A new dependency answers the retention question in its issue: does it open a socket, phone home,
  or carry a licence that assumes telemetry?

CI enforces the first item: the build fails when `src/`, `Cargo.toml` or `Cargo.lock` mentions a
network API or a network crate. The other items are review questions.

A pull request that adds a network client, a telemetry call, a remote logging sink, or a hosted
service link is refused. Moving data off the machine is a different tool.

If you work with an AI agent, do not paste flow files, UI dumps, logs or repository content into a
tool that retains or trains on them. Use a zero-retention lane, or keep the work local.

## Development setup

Rust stable, edition 2021. The crate has no dependencies, so a clone builds offline:

```text
cargo build --locked
cargo run -- run path/to/flow.yaml --apk path/to/app.apk
```

`README.md` says what sensei is and is not. `GUIDE.md` describes the flow language.

## Test-first changes

The repository has no automated test suite yet. That is not permission to skip tests.

- A change to flow parsing, step matching, control-socket framing, or the `android` command line
  lands with its first test in that area.
- For any other behaviour change, give the exact flow file and command that shows the difference,
  and paste the output.
- Reproduce the bug before you fix it. A fix without a reproduction is a guess.

Run the gate that CI runs, before you push:

```text
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked
cargo test --locked
```

CI also runs the zero data retention guard. There is no style document: `cargo fmt` fixes the
layout, `cargo clippy` finds the mistakes, and CI runs both. That is the whole coding convention.

## Security-sensitive paths

These paths run code on the machine of everyone who uses sensei. They get a slower review, and they
belong in their own pull request:

- YAML and flow parsing, and the hand-written JSON and regex readers in `src/main.rs`
- control-socket framing and the response reader
- anything that builds the `android` command line or spawns a process
- `Cargo.toml` and `Cargo.lock` — a new dependency is a new supply chain

The crate has no dependencies today, and that is a supply-chain position as much as a simplicity
one. A new dependency is discussed in an issue before the pull request: state what the standard
library cannot do, and answer the retention question above.

## Issues come first

Open an issue before you write code for:

- a change to the flow language, or to what an existing command means
- a new command or flag
- anything listed under Security-sensitive paths

Wait for the issue to be accepted. A pull request that changes a command's meaning without an
accepted issue is closed, not debated. Small fixes — a crash, a wrong log line, a typo — need no
issue: open the pull request directly.

## Branch and pull request workflow

`main` is protected. Every change arrives through a pull request.

- One branch per change: `<type>/<short-description>`, such as `fix/scroll-timeout`. Add the issue
  number when there is one: `feat/12-swipe-direction`.
- One concern per pull request. A branch that gathers several fixes turns the review into a large
  cumulative diff and ties unrelated changes together.
- Base on the current `main`. If your change depends on an open pull request, wait for its merge and
  rebase. Do not stack branches.
- Squash merge only. The squash subject is the pull-request title, in Conventional Commit form:
  `feat:`, `fix:`, `docs:`, `ci:`, `chore:`, `refactor:`, `test:`, `perf:`.
- Never push to `main`. Never force-push a branch under review: push another commit, so the reviewer
  sees the delta.

The pull-request template asks for the linked issue, the commands you ran, and a security note.
Fill it in. A pull request with an empty verification section is reviewed last.

## AI-assisted contributions

AI tools are allowed and agents are welcome. The conditions are about ownership, not authorship:

- You must understand the change well enough to defend it in review. Expect questions about why this
  line and not another.
- You must run it. Paste the commands and the real output. Output that was never executed is not
  evidence.
- Disclose substantial assistance in the pull-request body: what the tool wrote, what you changed.
- Respect zero data retention: no flow files, UI dumps, logs or repository content into a tool that
  keeps or trains on what it reads.
- Bulk pull requests — many changes opened at once, or a sweep across unrelated files — are closed.
  Open one, land it, then open the next.
- A pull request no human can explain is closed, whatever wrote it.

## Commit sign-off

Every commit carries a sign-off (`Signed-off-by`), the Developer Certificate of Origin: you affirm
you have the right to submit the change under the MIT license.

- Commits made through the GitHub web interface are signed off automatically.
- Commits from the command line need `git commit -s`.
- To fix the last commit before review: `git commit --amend -s --no-edit`, then force-push your own
  branch.

GitHub does not check this for you, so the owner checks it at review.

## Reporting

- A bug: use the bug report form. No tokens, no private app names.
- A vulnerability: do not open an issue. Use private reporting on the Security tab.
