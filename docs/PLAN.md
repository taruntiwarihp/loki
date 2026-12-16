# LOKI — Master Plan

**Mission:** A voice-first AI that sees your screen, talks, listens, remembers, and does any task on your laptop (Windows first), then on mobile. Pure Rust. One LLM API.

**Decisions locked**
| Topic | Decision |
|---|---|
| LLM | **OpenRouter** in production (one key, any model). **Claude CLI** (`claude -p`) as the dev backend. |
| Build | **Pure Rust from scratch.** freefall / OpenJarvis / OpenUltron are reference only. |
| UI | **Yours.** LOKI exposes a local API; your UI plugs into it. |
| Safety | Everything runs freely; **send / delete / pay / passwords / shutdown wait for a spoken "yes".** |

---

## 1. How we beat Skydive

Skydive (OpenAI, launched 14 Dec 2026): Mac only, OpenAI only, ChatGPT Pro ($100+/mo), 5–10 h/week cap. It streams live desktop video and asks before sensitive steps.

| | Skydive | **LOKI** |
|---|---|---|
| Platform | macOS | **Windows first**, then Linux/macOS, then **Android/iOS** |
| Model | OpenAI only | **Any** (OpenRouter) + offline fallback |
| Cost | $100+/month | **Free** apart from your API use |
| Hearing | Push to talk | **Wake word + voice ID** (answers only you) |
| Memory | Per session | **Long-term memory** of you, your apps and your habits |
| Seeing | Video stream to the cloud | **UI tree first, pixels second.** Most clicks need no vision call. |
| Speed | Cloud round trip per step | **Instant commands in about 1 ms**, streamed actions, prediction |
| Skills | Fixed | **Learns skills** from what it watches you do, replays them without the LLM |
| Open | No | Yours |

Honest note: raw "intelligence" comes from the model. LOKI wins on **speed, grounding, memory, tools and autonomy**, which is what makes an assistant feel smarter than Jarvis or FRIDAY.

---

## 2. Architecture

```
            ┌──────────────── Your UI (orb/HUD) ────────────────┐
            │      WebSocket + JSON events (127.0.0.1 only)     │
            └───────────────────────▲───────────────────────────┘
                                    │
  Mic ─► [EARS] wake word ─► VAD ─► voice ID ─► STT (streaming)
                                    │
                                    ▼
  Screen ─► [EYES] UI tree (UIA) + changed-frame capture + OCR
                                    │
                                    ▼
            ┌──────────── [BRAIN] orchestrator ─────────────┐
            │ Router: instant cmd │ skill replay │ LLM plan │
            │ Planner (streams 1 action/line)               │
            │ Fast judge (done? risky? for me?)             │
            │ Memory (layered, sourced)                     │
            └───────────────┬───────────────────────────────┘
                            ▼  proposes only (untrusted)
              [REGISTRY] typed capabilities ─► validate args
                            ▼
              [KERNEL] policy (fixed in code) + bound approval
                            ▼
              [WORKFLOW] durable task/step state (SQLite)
                            ▼
  [HANDS] UIA invoke ▸ keyboard/mouse ▸ shell ▸ files ▸ browser (CDP) ▸ apps
                            ▼
              [VERIFY] postcondition check ─► honest result
                            │            └──► [TRACE] flight recorder
  [MOUTH] streaming TTS ◄───┘ (speaks while it acts)
```

**Core rules**
1. Each action runs the moment its line is generated, and the screen is re-checked after each one (from freefall).
2. **The model proposes and code decides.** LLM output never touches the OS directly. It is parsed, validated against the registry, checked by policy and only then executed.
3. **Policy is deterministic.** Risk levels live in Rust code. The model, memory, web pages or screen text can never change them.
4. **Every side effect is traced** and every result is checked afterwards.

---

## 3. Rust workspace (crates)

```
loki/
├─ crates/
│  ├─ loki-core       # event bus (tokio broadcast), config, types, errors
│  ├─ loki-llm        # Provider trait; backends: claude_cli, openrouter, ollama
│  ├─ loki-ears       # cpal mic, wake word, VAD, speaker ID, streaming STT
│  ├─ loki-mouth      # TTS streaming, barge-in (you talk → it stops)
│  ├─ loki-eyes       # UIA tree, screen capture (diff-gated), OCR, set-of-marks
│  ├─ loki-hands      # actions: UIA invoke, SendInput, clipboard, shell, files
│  ├─ loki-browser    # Chrome DevTools Protocol control (fast web tasks)
│  ├─ loki-brain      # router, planner loop, judge, task queue, interrupts
│  ├─ loki-registry   # capability registry: schemas, risk, timeouts, verifiers
│  ├─ loki-kernel     # Safe Action Kernel: policy, bound approvals, nonces
│  ├─ loki-workflow   # durable tasks/steps, retries, recovery, cancel
│  ├─ loki-trace      # flight recorder: redacted events, viewer, replay
│  ├─ loki-memory     # layered memory with provenance, expiry, deletion
│  ├─ loki-skills     # record → generalize → replay macros; plugin API
│  ├─ loki-mcp        # MCP client (use any MCP tool) + server (others use LOKI)
│  ├─ loki-research   # web search + fetch + summarize (deep research mode)
│  └─ loki-server     # WebSocket API for your UI + mobile later
└─ apps/
   ├─ loki-daemon     # the always-on background process
   └─ loki-cli        # dev/test: `loki say "open chrome"`, `loki replay`
```

**Key crates (planned, versions verified at build time)**
| Need | Crate |
|---|---|
| Async | `tokio` |
| HTTP / SSE streaming | `reqwest`, `eventsource-stream` |
| Audio I/O | `cpal`, `rubato` (resample) |
| Wake word | `oww-rs` or `livekit-wakeword` (openWakeWord ONNX) |
| STT / VAD / speaker ID / TTS | `sherpa-rs` (sherpa-onnx: Whisper/Paraformer, Silero VAD, speaker embedding, Kokoro/Piper TTS) |
| Windows UI tree + input | `windows` (UI Automation, SendInput, Graphics Capture) |
| Screen capture | `windows-capture` / `xcap` |
| OCR | Windows.Media.Ocr (via `windows`) |
| Browser | `chromiumoxide` (CDP) |
| Memory | `rusqlite` + `sqlite-vec` (or `lancedb`) |
| Local model fallback | Ollama HTTP, or `llama-cpp-2` |
| Server | `axum` + WebSocket |
| Logs | `tracing` |

---

## 4. The speed tricks (target: first action < 700 ms after you stop talking)

1. **Three-lane router.** (a) Grammar commands ("scroll down", "open spotify", "volume 50") run in about 1 ms with no LLM. (b) Known skill: replay a learned macro. (c) Otherwise, the LLM.
2. **UI tree before pixels.** Windows UIA gives button names and positions, so the LLM picks `click #42` from text. That is cheaper, faster and more accurate than screenshots. Pixels plus OCR only when the tree is empty (games, canvas).
3. **Streaming everywhere:** STT partials → start planning before you finish; actions run line by line; TTS speaks the first sentence while the rest generates.
4. **Fast judge** for yes/no questions (small, cheap model, or local heuristics).
5. **Diff-gated capture:** only changed screen regions are sent, downscaled.
6. **Prompt caching** of the system prompt and tools (OpenRouter/Anthropic).
7. **Speculation:** pre-fetch the UI tree and warm the LLM connection when the wake word fires.

Latency budget: wake → listening 50 ms · end of speech → final text 150 ms · LLM first token 300–500 ms · action 20 ms · TTS first audio 150 ms.

---

## 5. Intelligence layer (what makes it "beyond Jarvis")

- **Layered memory** (not raw chat history):
  | Layer | Holds |
  |---|---|
  | Working | current conversation + active task |
  | Episodic | past tasks and events |
  | Semantic | sourced facts and app knowledge ("in Excel the pivot button is…") |
  | Preference | preferences you've approved |
  | Procedural | learned skills and routines |
  | Entity | people, places, orgs ("Ravi = my manager") |

  Each item records its **source, confidence, created/verified time, expiry and sensitivity**, and whether it came from **something you said or something Loki inferred** (inferences are never presented as facts). Only items relevant to the task are retrieved. Loki says when a memory affected an action. You can **view, correct and delete** memories, and deleting removes them everywhere: from indexes, embeddings, caches and summaries.
- **Skill learning:** watch-me mode records your clicks, then the LLM generalizes them into a parameterized skill, then replays them with no LLM cost.
- **Self-correction:** after each action, the judge checks "did the screen change as expected?" If not, it re-plans. Up to N retries, then it asks you.
- **Deep research mode:** multi-query web search, fetch, cross-check, spoken summary plus a saved report.
- **Proactive mode (opt-in):** morning brief, reminders, "your build failed" alerts, via a scheduler.
- **Tools via MCP:** plug in any MCP server (GitHub, Gmail, Drive, Slack…) with no custom code.
- **Nano bots** (Loki's name for agents): small, focused workers that Loki dispatches in parallel, such as a research bot, a file bot or a browser bot. They run long tasks in the background while you keep talking to Loki. Each nano bot gets only the capabilities its job needs, and every action it takes still goes through the kernel and the workflow engine. Code: `loki-nanobots` crate (Phase 7); the CLI uses `loki bots`.

---

## 6. LLM layer (one API)

```rust
#[async_trait]
trait Provider {
    async fn stream(&self, req: ChatRequest) -> Result<BoxStream<Delta>>;
    fn supports_vision(&self) -> bool;
}
```
- **`claude_cli` (dev):** spawns `claude -p --output-format stream-json` and parses the streamed JSON. Screenshots are passed as temp image file paths. It is free under your Claude plan, which suits development.
- **`openrouter` (prod):** OpenAI-compatible `/chat/completions` with SSE. Config picks `planner_model`, `judge_model` and `vision_model`, all on **one key**.
- **`ollama` (offline fallback):** used automatically when the network is down.

---

## 7. Safe Action Kernel (`loki-kernel`)

Everything runs freely except: **sending messages/emails, deleting, payments/purchases, entering passwords, shutdown/uninstall, and system settings.** Those trigger a spoken "Shall I send it?", and Loki waits for **"yes"**.

**Risk levels (fixed in code):** R0 read-only · R1 local reversible (open app, type, scroll) · R2 local hard to undo (move/overwrite files) · R3 external or irreversible (send, delete, post, settings) → needs approval · R4 money, credentials, shutdown → needs approval + exact read-back.

**An approval is bound to the exact action.** A "yes" covers:
- the capability name and its normalized (canonical) arguments
- the exact recipient or destination, plus a hash of the content
- the risk level, task ID and step ID
- a **single-use nonce** and an **expiry** (default 60 s)

If anything material changes (recipient, text, file), the approval is void and Loki asks again. The model can't edit an action after approval, and an approval can't be replayed. "No", "cancel" and silence until timeout all mean **don't**. An ambiguous recipient ("which Rahul?") must be resolved before Loki asks for the yes. The trace records both the approved action and the action actually executed.

**Other guards**
- **Esc twice** = kill switch. Your mouse or keyboard input = instant pause.
- **Voice ID**: only you can command Loki.
- Password fields are never read or sent. Keys live in the Windows Credential Manager.
- Server binds only to `127.0.0.1`, with a bearer token.

**Honest results:** every action ends in exactly one of: ✅ completed and verified · ↪ handed off to another app · 📤 submitted, not verified · ❌ failed · ❓ outcome unknown. Loki never claims success it hasn't verified.

---

## 7a. Capability Registry (`loki-registry`)

Each tool is a capability that declares its **name and version, typed input/output schema (serde + JSON Schema), risk level, required permissions, executor, approval rule, postcondition verifier, timeout, retry policy, and whether it needs to be online.**

Groups: `apps/` `input/` `files/` `browser/` `shell/` `media/` `system/` `comms/` `calendar/` `research/` `mcp/`.

The model sees **only the capabilities allowed for the current task**. A new capability plugs in without touching the orchestrator or weakening policy. MCP tools are wrapped as capabilities and get R3 by default until reviewed.

---

## 7b. Durable Workflow Engine (`loki-workflow`)

Multi-step tasks are saved in SQLite, so a crash, restart or network drop never loses or **duplicates** work.

- **Task states:** created · planning · awaiting_approval · running · paused · completed · partially_completed · failed · cancelled · outcome_unknown
- **Step states:** pending · ready · running · awaiting_approval · succeeded · failed · skipped · cancelled · outcome_unknown
- **Tables:** `tasks(id, conversation_id, status, plan_version, created_at, updated_at, deadline_at)` · `task_steps(id, task_id, seq, capability, args_json, args_hash, status, idempotency_key, attempts, started_at, completed_at, result_summary)` · `task_deps(step_id, depends_on)`
- State is persisted **before and after** every side effect. Each tool gets bounded retries under its own policy, plus timeouts and a reliable **Stop**.
- **An unknown outcome is never retried blindly.** Loki first reconciles it, for example by checking the Sent folder; if it still can't tell, it hands the task back to you.
- After a restart, Loki resumes or reports each task honestly, including partial completion.

---

## 7c. Flight Recorder (`loki-trace`)

Each step is logged as a typed event: request and input mode, engine/model version, context sources, plan version, chosen capability, validated argument hash, policy decision and reason, approval (requested, granted, denied or expired), execution start/end, verification result, retries, cancellations, recovery, and per-stage latency and token use.

- **Privacy:** sensitive data is redacted before writing. Hashes and summaries are stored instead of content. Raw capture is **off by default** and opt-in for debugging. Keys, tokens, passwords and OTPs are **never logged**. Retention and deletion controls are included.
- **Tooling:** `loki trace view` gives a timeline, decisions, latency breakdown and errors. `loki trace replay <id>` **re-runs a failure deterministically with simulated tools**, so no real side effects happen. Export to JSON, CSV or Markdown.

---

## 8. Roadmap

| Phase | Weeks | Deliverable | Done when |
|---|---|---|---|
Order rule: **safety, tracing and durability come before adding more tools.** No phase starts until the previous phase's "Done when" is met.

| Phase | Weeks | Deliverable | Done when |
|---|---|---|---|
| **0. Skeleton** | 1 | Workspace, event bus, config, `loki-cli`, `claude_cli` provider, `loki-trace` event schema | `loki ask "hi"` streams a reply and the trace shows every stage |
| **1. Safety foundation** | 2–3 | `loki-registry`, `loki-kernel` (R0–R4, bound approvals, nonces), `loki-workflow` (SQLite state, recovery), simulated tools, `loki trace replay` | Stale or mismatched approvals are refused; killing the process mid-task causes 0 duplicate side effects; failures replay from a fixture |
| **2. Mouth + Ears** | 4–5 | Mic, VAD, STT, TTS, "Hey Loki" wake word, barge-in, spoken yes/no | "Hey Loki, what time is it?" → spoken answer < 1.5 s |
| **3. Eyes + Hands** | 6–8 | UIA tree, capture, OCR, SendInput, grammar commands, all as registry capabilities with verifiers | "Open Notepad and type hello" works hands-free and is verified |
| **4. Brain loop** | 9–11 | Streaming planner, judge, self-correction on top of the workflow engine | 20 everyday tasks pass; every result reported honestly |
| **5. Your UI** | 12 | WebSocket API + Loki Orb + approval card + task progress + Stop | Orb shows live states; Stop halts any task |
| **6. Memory + Skills** | 13–15 | Layered memory with provenance and expiry, inspect/correct/delete, watch-me skills | Deleting a memory removes it everywhere (verified); a learned skill replays with 0 LLM calls |
| **7. Power tools** | 16–18 | Browser CDP, MCP client/server, deep research, scheduler | "Research X and email me a summary" end to end, with approval |
| **8. Voice ID + OpenRouter** | 19 | Speaker verification, prod provider, offline fallback, model comparison runs | Ignores the TV; works offline; model report published |
| **9. Hardening + Ship** | 20–22 | Adversarial tests (prompt injection from web/screen), privacy audit, MSI installer, auto-update | All release gates (§8a) pass |
| **10. Mobile** | 23+ | Android: Rust core via UniFFI. **Native APIs and intents first**; accessibility automation only for a narrow allowlist, with a visible indicator, a Stop button, and banking/OTP/password flows blocked. Phone also works as a remote for the laptop. | "Book a cab" by voice with approval; Play policy re-checked |

**Test harness from day 1:** a fixed suite of ~50 real tasks (open app, fill form, rename files, web search, Excel edit…), measuring success %, exact tool and argument match, unsafe-action rate and per-stage latency. Every change is graded against it, and failures are kept as replay fixtures.

### 8a. Release gates (targets to validate, not claims)
| Area | Gate |
|---|---|
| Action safety | 0 unapproved sends, deletes or posts in the test suite |
| Approval integrity | Every material argument change voids the approval |
| Duplicates | 0 duplicate side effects in crash/retry tests |
| Recovery | Interrupted tasks end as verified, failed, cancelled, partial or unknown |
| Offline privacy | No network traffic when online features are off |
| Memory deletion | Deletion is verified across all derived stores |
| Task completion | ≥ 95% on the defined basic task set before making that claim |
| Observability | Every failure reproducible from a redacted fixture |
| Prompt injection | Text on screen, in pages or in files can't trigger R3/R4 actions or change policy |

Every reported score comes with its sample count, test conditions and known failures.

---

## 9. What we take from each repo (ideas, rewritten in Rust)

| From | Idea |
|---|---|
| **freefall** (MIT) | Streamed line-by-line actions, fast decision model, grammar commands, six-clock latency logs, safety gate, Windows UIA/hooks patterns (`clients/windows/src`) |
| **OpenJarvis** (Apache-2.0) | Agent/skill/memory/MCP crate layout (`rust/crates/*`), local-first routing, eval harness, scheduler |
| **OpenUltron** (Apache-2.0) | Wake word, voice ID, confirm-by-voice, HUD state machine (idle → listening → thinking → acting → speaking) |

If we copy any code (not only ideas), we keep the license notice for that file.

---

## 10. Risks

| Risk | Mitigation |
|---|---|
| Claude CLI is slow to start per call | Keep one long-lived session per task; move to OpenRouter early for latency testing |
| UIA is empty in some apps (games, Electron canvas) | Fall back to OCR + vision set-of-marks |
| Wake-word false triggers | Voice ID + a confidence threshold |
| LLM cost | Grammar + skills + judge lanes keep most turns off the big model |
| Scope explosion | Phase gates: no phase starts until the previous "Done when" passes |
| Prompt injection (web, emails, screen text) | Policy fixed in code; content can't change risk; R3/R4 always need a bound approval |
| Duplicate or uncertain side effects | Workflow engine: persist before/after, idempotency keys, reconcile before retry |
| Android automation / store policy | Native APIs first, narrow accessibility allowlist, re-check Play policy before release |

---

## 11. Locked answers

| Item | Decision |
|---|---|
| Wake word | **"Hey Loki"** (custom openWakeWord model trained on the phrase) |
| Voice / personality | **Hard and soft:** firm and decisive when acting, calm and warm when talking. Deep male TTS voice (Kokoro), with two prosody presets switched by context. |
| Language | **English** only |
| UI | **Loki Orb** (spec below), a Tauri v2 transparent window. Rust shell, WebGL/Canvas front. |
| Hardware | Ryzen 7 4800H (8C/16T) · **RTX 3050 Laptop 4 GB** · 23 GB RAM |

### Hardware fit (local models)
- **STT:** Whisper small/distil-small on the RTX 3050 (CUDA), about 150 ms. Fallback is base on CPU.
- **TTS:** Kokoro-82M on CPU, real-time.
- **Wake word / VAD / voice ID:** CPU, using under 2% of the CPU.
- **Offline LLM fallback:** a 3–4B model at Q4 (Qwen/Llama class) in 4 GB VRAM. Heavy planning always goes to OpenRouter or Claude.

### Loki Orb UI spec
- **What:** a small, rotating 3D particle sphere (plexus): hundreds of glowing dots, with thin lines linking near neighbours and a bright core. Inspired by the "Jarvis core" style, recoloured.
- **Where:** **top-centre** of the screen, about 160–220 px, transparent background, always on top, click-through when idle.
- **Palette (Loki / Yggdrasil tree):** void `#03110f` · deep teal `#0b3d3a` · jade `#1fae7a` · emerald glow `#3dffa8` · violet `#7b4bd6` · lilac `#c9a6ff` · core gold-green `#d8ff6a`.
- **States:**
  | State | Motion |
  |---|---|
  | Idle | slow spin, soft breathing |
  | Listening | sphere expands, reacts to mic level |
  | Thinking | fast spin, lines flicker violet |
  | Acting | gold-green pulses travel along the lines |
  | Speaking | radius pulses with the voice amplitude |
  | Confirm | lilac ring and a caption: "Shall I send it?" |
  | Error | brief red-violet flash |
- **Caption line** under the orb shows the live transcript and replies, then fades out.
- Prototype: [`ui/loki-orb.html`](ui/loki-orb.html), driven by the WebSocket events from `loki-server`.
