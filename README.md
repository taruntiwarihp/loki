# LOKI

An open-source voice assistant for your laptop, written in Rust.

You say "Hey Loki", ask a question or give a command, and it answers out
loud. The goal is an assistant that can actually do things on the computer
(open apps, type, click, read the screen) without ever doing something risky
behind your back.

What makes it different:

- The wake word, speech recognition and voice all run locally. Nothing goes
  to the cloud just to hear you or talk back.
- It needs exactly one LLM API. OpenRouter in production, a CLI backend
  while developing. Swapping models is a config change.
- The model only suggests actions. Plain Rust code decides what is allowed.
  Risk levels are fixed in code, approvals are tied to the exact action, and
  every step is saved and traced.
- It has to feel fast. Right now it's about 1 second from the end of your
  question to the start of the answer on an RTX 3050 laptop, and about 1.5 s
  on CPU only.

It's early: phases 0–6 of 10 are done. It can open apps, type, click and
read the screen, remembers what you tell it, learns routines you teach it,
and asks before anything risky. The roadmap is below and the full
plan is in [docs/PLAN.md](docs/PLAN.md).

---

## Contents

- [Status](#status)
- [Quick start](#quick-start)
- [Voice](#voice)
- [Hands](#hands)
- [The orb](#the-orb)
- [Memory and skills](#memory-and-skills)
- [Safety model](#safety-model)
- [Architecture](#architecture)
- [Crates](#crates)
- [Benchmarks](#benchmarks)
- [Roadmap](#roadmap)
- [Configuration](#configuration)
- [Contributing](#contributing)
- [License](#license)

## Status

| Phase | What | State |
|---|---|---|
| 0 | Skeleton: workspace, event bus, config, flight recorder, streaming LLM layer, CLI | ✅ |
| 1 | Safety foundation: capability registry, safety kernel, durable workflow, simulated tools, replay | ✅ |
| 2 | Mouth + ears: "Hey Loki", streaming STT, Kokoro voice (CPU or CUDA), instant answers, spoken yes/no | ✅ |
| 3 | Eyes + hands: UI Automation, OCR, keyboard/mouse, all as verified capabilities | ✅ |
| 4 | Brain loop: command grammar, LLM planner, honest spoken reports, one repair try | ✅ |
| 5 | Loki Orb: transparent always-on-top overlay, approval panel, Stop | ✅ |
| 6 | Memory + skills: sourced memories with verified deletion, teach-once skills | ✅ |
| 7 | Power tools: browser, MCP, skill importer, scheduler | 🔨 next |

99 tests pass, including real process-kill tests: a crash mid-task never
repeats a side effect.

## Quick start

**Needs:** Windows 10/11 x64, Rust (stable, MSVC), and Visual Studio Build
Tools with the C++ workload.

```powershell
git clone https://github.com/taruntiwarihp/loki
cd loki

.\scripts\get-models.ps1        # ~470 MB of offline speech models → ~/.loki/models
cargo build --release           # CPU build (the speech engine library downloads on first build)
$loki = ".\target\release\loki.exe"

& $loki voice doctor            # checks models, microphone, speaker
& $loki run                     # say "Hey Loki, open Notepad and type hello"
```

`loki run` starts everything: the floating orb, the wake word, the voice,
the hands and spoken approvals. Add `--panel` for a small window with
Yes/No buttons, the task list and a box to type commands. `--no-mic` and
`--mute` do what they say.

### GPU voice (optional, NVIDIA)

This runs Kokoro on CUDA. It needs the NVIDIA driver and the CUDA 12 toolkit.

```powershell
.\scripts\setup-gpu.ps1         # ~2.5 GB: CUDA build of the engine, cuDNN 9, cudart 12.9 → ~/.loki/gpu
.\scripts\build-gpu.ps1         # → target\gpu\release\loki.exe
```

### Other commands

```powershell
& $loki ask "hi"                         # streamed LLM reply (default dev backend)
& $loki ask -p fake "hi"                 # offline fake provider

& $loki task demo                        # durable task; asks before the risky step
$env:LOKI_SIM_CRASH="after_send"; & $loki task demo --approve yes   # kill it mid-task
Remove-Item Env:LOKI_SIM_CRASH; & $loki task resume --approve yes  # recovers with no double send
& $loki trace view last                  # flight-recorder timeline
& $loki trace replay last                # replay deterministically from the trace

cargo test --workspace
```

## Voice

| Part | Model / tech | Runs on |
|---|---|---|
| Wake word | sherpa-onnx keyword spotter, "HEY LOKI" tokenized at runtime by Loki's own SentencePiece reader, so the phrase can change without retraining | CPU |
| Speech → text | NeMo streaming fast-conformer CTC (int8), endpoint detection | CPU |
| Text → speech | Kokoro v1.0 (fp32), default voice `bm_george`, *hard* and *soft* tones | CUDA or CPU |
| Fast lane | Time, date, stop, "who are you": answered locally in µs, no LLM | CPU |

- **Barge-in:** say "Hey Loki" while it is talking and it stops.
- **Spoken approvals:** risky actions are read back. A strict parser treats
  any "no" as no and silence as no.
- **Wake pre-roll:** audio said right after the wake word is replayed into
  speech-to-text, so "Hey Loki what time is it" works in one breath.

```powershell
& $loki voice say --tone soft "Hello."   # tones: hard | soft; --voice am_onyx etc.
& $loki voice listen                     # wake word + live transcript only
& $loki voice bench                      # end-to-end latency, no microphone needed
& $loki voice approve                    # demo task, approved by saying "yes"
```

## Hands

Everything Loki does on the desktop is a capability with a fixed risk
level and its own check that it really worked.

| Capability | Risk | How it's checked |
|---|---|---|
| `app.open` | R1 | The app's window shows up and comes to the front. Reuses an open window; Notepad gets a fresh tab. |
| `window.focus` | R1 | It's the foreground window |
| `keyboard.type` | R2 | The text is read back through UI Automation |
| `keyboard.press` | R2 | Can't be read back, so it's reported as unconfirmed |
| `ui.click` | R2 | Element found by name and invoked |
| `screen.read` | R0 | UI Automation outline and document text, OCR fallback |
| `screen.ocr` | R0 | Built-in Windows OCR, offline |
| `window.close` | R3 | **Always asks first.** Checked by the window being gone. |

Guards: it never types into terminals or password fields, never acts on its
own window, and only opens apps from a fixed list.

Commands like these work without any LLM:

```
open notepad and type buy milk and save it
switch to chrome · press ctrl+t · click the file menu
what's on my screen · read notepad · close notepad
```

Anything else goes to the LLM planner. Its plan is checked against the
registry (unknown capabilities or extra arguments reject the whole plan)
before anything runs.

## The orb

A small plexus orb drawn in Rust, sitting at the top centre of the screen
above every app. It's transparent and click-through, never takes focus,
and stays out of the taskbar and Alt+Tab. Its colour and motion follow
what Loki is doing (listening, thinking, acting, speaking, waiting for
your OK), and a short caption shows underneath.

The optional panel (`--panel`) is a local web page served on
`127.0.0.1:7878`, protected by a random per-run token. It shows the approval
card, the steps as they run, a command box and a Stop button (Esc).

## Memory and skills

**Memory** is a set of small facts in layers, not a chat log:

| Layer | Example | Notes |
|---|---|---|
| entity | "Ravi is my manager" | Saying something new about Ravi updates it instead of duplicating it |
| preference | "I prefer dark mode" | |
| semantic | "The office wifi is called Asgard" | |
| episodic | What Loki did for you | Expires after 30 days |

Each item records where it came from (you said it, Loki saw it, or Loki
guessed it), when it was last confirmed, and an optional expiry. Guesses
are never spoken as facts. Passwords, one-time codes, card numbers and keys
are refused outright.

Forgetting asks first, then removes the item from the table, the search
index, the recall cache and any raw trace files, and checks every one of
them again before saying it's gone.

```
remember that Ravi is my manager      → "Got it. Ravi is your manager."
who is Ravi / what do you know about Ravi
what did you do today
forget about Ravi                     → asks, then "Checked, it's gone everywhere."
```

**Skills** are routines you teach once:

```
learn a skill called standup note
open notepad and type Standup: yesterday, today, blockers
save the skill

standup note                          → replays it
standup note with Demo at 5 PM        → same steps, different text
what skills do you know · delete the standup note skill
```

A replay makes no LLM calls. It runs through the same workflow as
everything else, so each step is checked again and anything risky still
asks.

From the terminal: `loki memory list | add | find | edit | forget` and
`loki skill list | show | delete`.

## Safety model

| Rule | How |
|---|---|
| The model proposes, code decides | The LLM only produces plans. Policy is deterministic Rust. |
| Fixed risk levels | Every capability declares R0 (read) to R4 (money/credentials) in code. Content can't raise or lower it. |
| Bound approvals | R3+ needs a yes tied to task + step + capability + args hash, with a single-use nonce and a 60 s expiry. Changed arguments void the approval. |
| Durable steps | Each step is written to SQLite before its side effect. After a crash Loki *reconciles* (did it happen?) before any retry. |
| Honest results | Every step ends as `verified`, `handed_off`, `submitted_unverified`, `failed` or `unknown`. Never a fake success. |
| Flight recorder | JSONL trace of every stage. Content is stored as hashes by default and secrets are redacted. |

## Architecture

```
 mic ─► EARS (wake word · STT) ─┐                 ┌─► MOUTH (Kokoro · speaker)
                                ▼                 │
                     fast lane / BRAIN (LLM) ─► plan
                                                  │
     REGISTRY ─► KERNEL (policy · approval) ─► WORKFLOW (durable) ─► HANDS ─► VERIFY
                                                  │
                                        TRACE (flight recorder)
```

## Crates

| Crate | Role |
|---|---|
| `loki-core` | Config (`~/.loki`, `LOKI_HOME`), ids, clock, broadcast event bus |
| `loki-trace` | Flight recorder: redacted JSONL, hash-only content by default, timeline |
| `loki-llm` | `Provider` trait: `claude_cli`, `openrouter`, `fake`, all streaming |
| `loki-registry` | Capabilities: typed params, fixed risk R0–R4, canonical args + hash, result states |
| `loki-kernel` | Deterministic policy; bound approvals; strict yes/no parser |
| `loki-workflow` | SQLite tasks/steps; write-ahead execution, bounded retries, reconcile-before-retry, cancel, crash recovery, replay |
| `loki-sim` | Simulated tools on a file-backed fake world, with crash injection |
| `loki-ears` | Mic → wake word → streaming STT with endpointing and pre-roll |
| `loki-mouth` | Kokoro TTS streamed to the speaker; tones; numbers → words; barge-in; CPU or CUDA |
| `loki-hands` | Windows capabilities: apps, windows, keyboard, clicks, UI Automation, OCR |
| `loki-brain` | Command grammar, LLM planner with registry validation, spoken judge, one repair try |
| `loki-orb` | Local server for the panel: state, captions, task progress, approvals |
| `loki-overlay` | The floating orb: software-rendered plexus in a layered, click-through window |
| `loki-memory` | Layered memory with provenance and expiry; FTS search; verified deletion across every store |
| `loki-skills` | Teach-once skills, replayed with no LLM; one text slot |
| `apps/loki-cli` | The `loki` binary: `run · ask · voice · memory · skill · task · trace · sim · config` |

The panel page lives in [`ui/loki-orb.html`](ui/loki-orb.html).

## Benchmarks

"Hey Loki, what time is it?", from the end of speech to the first audio,
measured with `loki voice bench` on a Ryzen 7 4800H and an RTX 3050 Laptop
(4 GB).

| Build | Endpoint | Answer | Voice | **Total** |
|---|---|---|---|---|
| GPU (CUDA) | 0.64 s | 0 ms | 0.40 s | **1.05 s** ✅ |
| CPU only | 0.64 s | 0 ms | 0.89 s | **1.53 s** |

## Roadmap

| # | Phase | Done when |
|---|---|---|
| 3 ✅ | Eyes + Hands | "Open Notepad and type hello" works hands-free and is verified |
| 4 ✅ | Brain loop | Direct commands plan instantly; results are reported honestly |
| 5 ✅ | Loki Orb UI | The orb shows live states and Stop halts any task |
| 6 ✅ | Memory + Skills | Deleting a memory removes it everywhere; learned skills replay with 0 LLM calls |
| 7 | Power tools | Browser, MCP, research, scheduler, nano bots |
| 8 | Voice ID + OpenRouter | Ignores the TV, works offline, model report |
| 9 | Hardening + Ship | Prompt-injection tests, privacy audit, MSI installer |
| 10 | Mobile | Android: "book a cab" by voice, with approval |

Naming: Loki's helper agents are called **nano bots**.

## Configuration

`~/.loki/config.toml` (`loki config init`):

| Key | Default |
|---|---|
| `llm.provider` | `claude_cli` (`openrouter`, `fake`) |
| `llm.openrouter_model` | `anthropic/claude-sonnet-5.5` |
| `trace.enabled` / `trace.raw_content` | `true` / `false` |

API keys are only read from the environment (`OPENROUTER_API_KEY`), never
from config files or logs.

## Contributing

Issues and pull requests are welcome. Before opening a PR:

```powershell
cargo fmt --all
cargo test --workspace
```

New actions go in as registry capabilities with a fixed risk level and a
verifier. Anything that touches the outside world must say how it reconciles
after a crash. Please keep that bar.

## License

Dual-licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option. Speech models are downloaded separately and keep their own
licenses (sherpa-onnx and Kokoro: Apache-2.0; NeMo models: see their model
cards).
