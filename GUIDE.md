# Sensei — agent migration guide (Maestro YAML → Sensei)

Sensei runs the **same Maestro-style YAML** on droidsim instead of an emulator. The files do not
change format; only the command subset and a few semantics differ. Read this before migrating.

## What Sensei is

- A Rust binary that speaks droidsim's control socket directly (no per-action CLI spawn).
- One instance per flow (`--instance`), optional clean data (`--fresh`).
- Agent-first output: per-step lines, a JSON file, honest exit codes.
- **Not** Maestro: no instrumentation, no Play Services, one app per instance.

## Exit codes and JSON

| Exit | Meaning |
|---|---|
| 0 | every flow passed |
| 1 | a flow failed (assertion or unsupported step) |
| 2 | usage error, missing APK, or the app could not start |

```bash
sensei run flow.yaml --apk app.apk --fresh --json out.json
sensei suite flows/     --apk app.apk --fresh --json suite.json --repeat 3
```

`--repeat N` reports `FLAKY` with the pass count (`"3/5 runs passed"`). Never treat a retried pass
as a pass.

## Command matrix

| Maestro step | Sensei | Notes |
|---|---|---|
| `launchApp` (+ `clearState`) | yes | lifecycle is Sensei's; `clearState` maps to `--fresh` |
| `stopApp` / `killApp` | yes | instance quit |
| `assertVisible` / `assertNotVisible` | yes | text or `{id: ...}` |
| `extendedWaitUntil: {visible}` | yes | same poll loop, `timeout` honoured |
| `tapOn` (text / id) | yes | taps node bounds center |
| `longPressOn` / `doubleTapOn` | yes | |
| `inputText` | yes | host IME; Unicode OK |
| `eraseText` | yes | repeated `DEL` |
| `pressKey` | yes | e.g. `Back`, `Enter`, `DPAD_*` |
| `back` | yes | |
| `swipe: {start, end, duration}` | yes | percent points (`50%, 75%`) or pixels |
| `scroll` / `scrollUntilVisible` | yes | finger swipe; `element.text` supported |
| `takeScreenshot` | yes | PNG written by the client; failure is a WARN, not a FAIL |
| `waitForAnimationToEnd` | yes | two identical dumps |
| `runFlow` | no | inline the steps |
| `runScript` / `evalScript` / `assertTrue` | no | replace with assertions |
| `repeat` / `retry` | no | use `--repeat` for flake measurement |
| `extendedWaitUntil: {notVisible}` | partial | `notVisible` accepted |
| `copyTextFrom` / `pasteText` / `setClipboard` | no | no clipboard service |
| `openLink` | no | not wired |
| `setLocation` / `travel` / `setAirplaneMode` / `setOrientation` / dark mode | no | not wired |
| `setPermissions` | no | start with `--deny-permissions` on the CLI |
| `addMedia` / `startRecording` / `stopRecording` | no | no media store / recorder |
| `assertScreenshot` / `assertWithAI` / `extractTextWithAI` | no | not built |

## Pattern matching — the one behaviour to know

Maestro compiles patterns as Java regexes. Sensei matches `.*` globs:

- `.*Big Buck Bunny.*` → substring `Big Buck Bunny`
- `Hello Android !` → substring match (case-insensitive)
- `^x$`, anchors → stripped
- Other regex syntax (`(`, `[`, `|`, `\d`) is **literal text** in Sensei.

If a flow relies on real regex, rewrite the assertion to a plain substring or keep that flow on
Maestro.

## Migration recipe (agent procedure)

1. Copy the Maestro flow unchanged; do not re-author it.
2. Replace `launchApp` with `launchApp: {clearState: true}` and pass `--fresh` (or drop both for warm runs).
3. Scan for unsupported commands above; if one is essential, **keep the flow on Maestro** and mark it in the suite manifest as `engine: maestro`.
4. Replace regex-only assertions with substring/glob assertions.
5. Run `sensei run <flow> --apk <x86_64-or-universal APK> --fresh`.
6. On failure, read the printed `screen=[...]` list — it is the visible text at timeout. Fix the selector, not the wait.
7. Run the whole suite 3× (`--repeat 3`) before trusting it; a `FLAKY` verdict blocks the migration.

## Hard limits observed on droidsim (keep Maestro for these)

| Case | Symptom | Action |
|---|---|---|
| PDF/SurfaceView screens (`androidx.pdf`) | engine exits on swipe or screenshot | keep those flows on Maestro |
| System file picker (upload intent) | engine exits when the picker opens | keep on Maestro |
| Play Services, camera, bluetooth, telephony | absent | Maestro/device only |
| Multi-app flows, launcher, notifications | no system UI | Maestro/device only |
| Play Store / billing / maps | absent | Maestro/device only |
| arm64-only APKs | unsupported ABI, exit 2 | build `abiFilters += "x86_64"` |
| Wrong package name / stale instance | "instance is in use" | kill orphan `apksim_engine` PIDs |

## Determinism rules (non-negotiable)

1. One instance per flow; `--fresh` when the flow depends on stored state.
2. Assert on conditions, never on elapsed sleeps.
3. Never assert a counter that survives renavigation unless the flow resets it.
4. A flaky flow is a failing flow: `--repeat 3` in CI, report `FLAKY` separately.
5. Screenshots are evidence; their failure must not change a verdict.

## Hybrid model

```
PR smoke / per-commit   →  Sensei  (droidsim, x86_64 APK, seconds)
Nightly / release gate  →  Maestro (emulator, instrumentation, full coverage)
Shared source of truth  →  the YAML files (both engines read the same file)
```

A suite manifest can tag each flow `engine: sensei|maestro`; the CI runner then dispatches. That is
the intended "Sensei as a wrapper for Maestro" shape: one command, two backends, one report.
