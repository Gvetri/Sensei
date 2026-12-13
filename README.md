# Sensei

A UI-test runner for **droidsim** (the `apksim` runtime inside Google's `android` CLI).

Sensei reads Maestro-style YAML and executes it by talking to droidsim's control socket
directly. It is **not** Maestro: there is no instrumentation, no emulator, and no per-action
process spawn.

```
Maestro YAML  ->  Sensei  ->  droidsim control socket  ->  app
```

## Why

On the same 10-flow Compose suite, same assertions, same APK:

| Engine | Device | Result | Time |
|---|---|---|---|
| Sensei | droidsim | 10/10 | **10.4 s** |
| Maestro | emulator (KVM) | 10/10 | **59 s** |

That is **82% less time** (5.7×). Most of the gap is not the runner: a `ctl` call costs ~350 ms
when it goes through the `android` CLI, and ~2 ms over the socket. Sensei connects once and
keeps the connection open.

Per-flow cost is roughly 0.9–1.4 s including a clean app start.

## See the difference

![Sensei finishes 10 flows in 10.4 s on the left while Maestro is still running on the right](docs/sensei-vs-maestro.webp)

Same 10 flows, same assertions, real time: Sensei finishes in **10.4 s** (left pane goes
**DONE**) while Maestro keeps running to 59 s. If the animation does not play in your viewer,
open the [full-quality MP4](docs/sensei-vs-maestro.mp4).

## Requirements

- `android` CLI with the `apksim` preview enabled (`ANDROID_CLI_APKSIM=1`)
- an **x86_64 or universal** APK (droidsim runs host code; arm64-only APKs are rejected)
- Linux x86_64 or macOS arm64 (whatever droidsim supports)

## Build

```bash
cargo build --release      # no external crates
```

## Use

```bash
export SENSEI_APK=/path/to/app-debug.apk

sensei run flows/01-smoke.yaml --fresh
sensei suite flows/ --fresh --json report.json
sensei suite flows/ --fresh --repeat 3          # reports FLAKY, never a silent retry
sensei run flows/01-smoke.yaml --instance my-case --record frames/
sensei dump <instance>                          # nodes currently on screen (debug)
```

Exit codes: `0` all passed, `1` a flow failed, `2` usage/startup error.

Flags: `--apk`, `--instance`, `--fresh`, `--timeout MS`, `--repeat N`, `--json OUT`,
`--shots DIR`, `--record DIR`.

`--repeat N` prints a flake verdict (`FLAKY 3/5 runs passed`) and exits non-zero. A retried
pass is never reported as a pass.

## How it works

droidsim exposes a line protocol on `~/.apksim/run/<instance>/control.sock`:

```
send  "dump-views\n"
recv  "OK 33748\n" + exactly 33748 bytes of JSON
```

Measured on one connection: `ping` 0.04 ms, `dump-views` (46 KB) ~2 ms, `input tap` ~1.4 ms.
That is why Sensei does not shell out per action.

Liveness is proven with `dump-views`, not `ping`: `ping` answers from a dying launcher that no
longer has an app process.

## YAML compatibility

Files stay Maestro-shaped (`appId`, `---`, step list). Supported today:

- lifecycle: `launchApp` (+clearState), `stopApp`, `killApp`
- assertions: `assertVisible`, `assertNotVisible` (text/id, `index`, `below`), `extendedWaitUntil`
- input: `tapOn` (text/id/point/index), `longPressOn`, `doubleTapOn`, `inputText`, `eraseText`,
  `pressKey`, `back`, `hideKeyboard` (no-op: droidsim has no soft keyboard)
- motion: `swipe` (percent/pixel points or a node anchor), `scroll`, `scrollUntilVisible`
- composition: `runFlow` (inline `when` + `commands`, or a file path), `repeat` (`times` + `while`)
- evidence: `takeScreenshot`, `waitForAnimationToEnd`
- `openLink` (intent VIEW)

Matching follows Maestro: patterns are **full-match** regular expressions. Sensei implements the
subset the journeys need: literals, `.`, `.*`, `+`, `?`, character classes (`[?]`, `[a-z]`, `[^x]`),
groups, alternation, anchors and backslash escapes (`\[ send \]`). Plain text without
metacharacters is compared as an exact, case-insensitive string.

Environment variables are expanded from `${NAME}` in any string, using `--env NAME=value` or the
process environment — so one flow file can run against different hosts:

```bash
sensei suite flows/ --env GATEWAY=https://127.0.0.1:18443 --env GATEWAY_HOST=127.0.0.1:18443
```

Sensei waits for UI idle after launch (two identical dumps) before running the first step, which is
what Maestro does implicitly; without it a one-shot `runFlow: when` can race an appearing dialog.

Not supported (keep those flows on Maestro): `runScript`, `evalScript`, `assertTrue`, `retry`,
clipboard, location, orientation, dark mode, airplane mode, permissions, screen recording, AI
assertions.

## Limits (droidsim)

- a swipe or screenshot on an `androidx.pdf`-style surface can terminate the engine;
- opening a system file picker (upload intent) terminates the engine;
- no Play Services, camera, bluetooth, telephony, system UI, or multi-app flows;
- one app per instance; no launcher, no notifications;
- instrumentation does not work, so Maestro itself cannot run here.

These are the cases for a Maestro fallback: same YAML, second backend.

## Status

Pilot quality. The engine is feature-complete for the supported subset and was validated on a
10-flow suite against a real app. See [GUIDE.md](GUIDE.md) for the agent migration guide and
the full command matrix.

## License

MIT. See [LICENSE](LICENSE).