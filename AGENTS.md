# CLAUDE.md

> **Living document — reviewed 2026-07-18 in a source-first documentation audit, based on `main` @ `3221b4d5`.**
> This is a *tight orientation* for working in the repo. The deep reference lives in
> the mdBook under `docs/src/` (mapped below). **Both this file and those docs lag the
> code** — Intendant moves fast (~500 commits/month) and the docs are *not* updated on
> every change. When this file, the docs, and the source disagree, **trust the source**,
> then fix the doc. See what changed since this was written with
> `git log --oneline 3221b4d5..HEAD`. (`AGENTS.md` is a tracked, byte-for-byte copy of this
> file — when you edit CLAUDE.md, run `cp CLAUDE.md AGENTS.md` in the same commit; CI enforces they match.)

## What Intendant Is

Intendant is an autonomous AI agent operating environment written in Rust. It gives an AI agent a full desktop — shell, file editing, a graphical display it can see and control, voice, and phone calls — under layered human oversight. A daemon-wide Agenda preserves parked intent, reminders, durable questions, and digest-approved scheduled sessions; the Memory service preserves explicitly retrieved, provenance-labeled claims in a local append-only JSONL store. Beyond running its own agent loop, Intendant **supervises external coding agents** (Codex, Claude Code, Kimi Code, Pi, Antigravity CLI) as managed backends and **federates with peer machines**. It is provider-agnostic (OpenAI, Anthropic, Gemini) and cross-platform (macOS, Linux, Windows — all first-class). Its shipped trust anchors are local presence and an independently reached direct-mTLS dashboard; CLI and MCP provide automation, and the dashboard provides visual, voice, and phone control. The packaged macOS app contains a local mTLS bridge, but no Developer ID-signed/notarized release has been published for this alpha. An `-unsigned-dev` app artifact is not a distribution trust anchor; what is one is the publisher-PGP + transparency-log release lane — the compiled qualifying set's first entry, `macos-pgp-logged-v1`, evidence-verified per instance at enrollment — though nothing published yet can complete its verified install ceremony, so the signed-app lanes stay dormant behind honest refusals.

Past the single box, daemons federate into a **network of agentic networks** — fleets owned by people and organizations, where owners grant other people and other daemons scoped access to their machines, infrastructure, and resources. Three pillars carry it: the **trust architecture** (authority is minted only by the local authority of the governed resource — plane-root capabilities govern plane data, daemon-local IAM governs daemon effects, and Connect mints neither; a hosted claim is discovery/route metadata and creates no principal or grant; the default binary fixes hosted provenance at the zero-permission `role:none` and treats rendezvous-controlled fleet WebPKI names as discovery-only, so daemon control requires a trusted local surface, an independently reached daemon-served direct/mTLS surface, or — only where the owner has enabled the per-daemon hosted-control opt-in — an owner-approved hosted lease inside its compiled projection; org root keys sign grant documents and revocation lists), **credential custody** (sealed vault stores, time-boxed leases, and client egress exist, but the default build has no bridge from a Connect-origin account vault to a trusted daemon session; `.env` remains supported, and active full-credential OAuth leases temporarily materialize private auth files), and the **zero-install discovery client** (a browser tab can link a daemon with a single-use twelve-word claim code and find the fleet, but cannot control it). The trust stance is two layers — never compress them into one: the `role:none` hosted floor is the immutable all-off default, and the hosted convenience lane — daemon-minted, trusted-surface-approved expiring leases under a compiled floor and action wall (`docs/src/hosted-control.md`) — is **shipped** as the per-daemon `[connect] hosted_control_enabled` opt-in (restart-only, no fleet-wide switch; ratified 2026-07-16 as the default remote-control product). The wall keeps trust-critical verbs — approvals above all — off hosted surfaces at every preset. Connect remains self-hostable and is not an authority mint, but it is trusted for availability, account/route metadata, and the browser code it serves; the install scripts ship as release-pinned, transparency-logged GitHub release assets that Connect at most redirects to. The name is the thesis: agents perform, orchestrators conduct, the Intendant runs the house — and answers to the owner.

## The Three Binaries (security boundary)

- **intendant-runtime** (`crates/intendant-runtime/src/main.rs`, `agent.rs`) — standalone command executor package (~85 deps, zero display/Connect stack). Reads one JSON `AgentInput` from stdin, runs commands sequentially, writes JSONL results. Its write sandbox uses Landlock on Linux, Seatbelt on macOS, and restricted-token re-exec on Windows (`crates/intendant-runtime/src/win_sandbox.rs`); it defaults on for macOS/Linux and is opt-in on Windows. **Never holds API keys.**
- **intendant** (`src/bin/caller/main.rs`) — controller. Drives the LLM loop, calls model APIs, dispatches tool calls to the runtime subprocess, supervises external agents, and runs every frontend.
- **intendant-connect** (`crates/intendant-connect/src/main.rs`) — standalone hosted rendezvous + account/metadata service package (deployed to intendant.dev; self-hostable, see `docs/src/self-hosted-rendezvous.md`). Stores what daemons and browsers publish. Fleet records are self-signed: the current browser detects same-key alteration, but there is not yet an owner/device trust set, so a malicious store can substitute a newly self-signed record on another device. That metadata never grants daemon authority. Connect also serves browser code, so malicious served code can alter or exfiltrate what the Connect page sees; the install scripts are release-pinned GitHub release assets — hash-committed to the transparency log, self-verifying against their release's commit — that Connect at most redirects to (`intendant hosted-verify` pins the redirect target). It holds no daemon API keys, cannot mint daemon-local IAM, and the default daemon refuses hosted-provenance control at immutable `role:none`.

The runtime/controller split is the load-bearing security decision: a compromised model conversation can't reach API keys; the runtime can't exfiltrate through model APIs. Preserve it.

## Architecture at a Glance

The controller runs a budget-aware in-process loop in one of several **execution shapes**: Direct (`--direct`, and every native non-daemon CLI path), Orchestrate (the same loop with the orchestration prompt; delegates via the `spawn_sub_agent` / `wait_sub_agents` tools), Sub-Agent (a supervised child session that reports back with `submit_result`, optionally in an isolated git worktree), and External-Agent (`--agent`, supervising a third-party coding CLI). Orchestration is a capability of every supervised native session, not a separate mode — the February-era subprocess pipeline (`run_user_mode`, `INTENDANT_ROLE` child processes, result-file polling) is gone. A separate **presence** AI mediates between the user and the worker. A single-writer **control plane** owns shared state — frontends are display-only, emitting intents (`ControlMsg`) rather than mutating state. A persistent **daemon** owns long-lived sessions; the web dashboard is the default frontend (`--web` is on by default).

Read the relevant chapter before changing a subsystem:

| Area | Chapter |
|---|---|
| Whole-system overview, the agent loop, streaming, caching | `docs/src/architecture.md` |
| Native multi-agent orchestration (modes, sub-agents, worktrees) | `docs/src/multi-agent.md` |
| Supervising Codex / Claude Code / Kimi Code / Pi / Antigravity CLI | `docs/src/external-agent-orchestration.md` |
| Control plane, persistent daemon, session lifecycle | `docs/src/control-plane-and-daemon.md` |
| Daemon-wide Agenda, reminders/schedules, owner-plane Memory | `docs/src/agenda-and-memory.md` |
| Runtime stdin/stdout JSON protocol | `docs/src/runtime-protocol.md` |
| WebRTC display (shared encoder pool, tile streaming) | `docs/src/display-pipeline.md` |
| Peer federation, cross-machine display, LAN/mTLS | `docs/src/peer-federation.md` |
| Trust model: anchor daemons, client identity keys, role ceilings, IAM | `docs/src/trust-architecture.md` |
| Trust tiers: which client for which daemon, fleet zones, custody per tier | `docs/src/trust-tiers.md` |
| Credential custody: leases, vault, egress relay, OAuth modes | `docs/src/credential-custody.md` |
| Hosted rendezvous (intendant-connect), claims, self-hosting | `docs/src/self-hosted-rendezvous.md` |
| Optional hosted-control leases, action wall, certificate witnesses | `docs/src/hosted-control.md` |
| Computer use, live audio, phone/voice-call skills | `docs/src/computer-use-and-audio.md` |
| Presence layer (server text + browser voice) | `docs/src/presence.md` |
| The autonomy/approval model | `docs/src/autonomy.md` |
| Web dashboard (tabs, sessions, live voice) | `docs/src/web-dashboard.md` |
| Station (rendered control canvas): architecture + frozen design-track record | `docs/src/station.md` |
| XR: the immersive spatial dashboard (crates/xr-web, Quest 3 floor, test recipes) | `docs/src/xr.md` |
| MCP server + client (trust model) | `docs/src/mcp-server.md` |
| MCP client, external CLIs, audio stack, system tools, control socket, CI | `docs/src/integrations.md` |
| GitHub App PR integration (custody entry, setup ceremony, status) | `docs/src/github-pr-integration.md` |
| Full `intendant.toml` + env reference | `docs/src/configuration.md` |
| Session logging, replay, rehydration | `docs/src/session-logging.md` |
| Windows backends and gotchas | `docs/src/windows-support.md` |

## Build, Run, Test

```bash
cargo build --release     # → target/release/{intendant-runtime, intendant, intendant-connect}
cargo build               # debug
cargo check               # type-check only
cargo test -p intendant-runtime -p intendant-connect -p intendant --bins
cargo test -p intendant-core -p intendant-custody -p intendant-display -p intendant-platform
cargo nextest run -p intendant --bins  # faster bin tests; needs cargo-nextest
                                      # (config in .config/nextest.toml)
cargo build -p intendant-runtime && cargo test -p intendant --test e2e
cargo clippy --workspace -- -D warnings
```

Never clear `RUSTC_WRAPPER` or set `RUSTC` for builds in this repo: the
box-wide compile governor (scripts/ci/README.md, "Governor") rides those
settings, and overriding them opts your build out of the machine's
RAM-protecting compile ceiling (the 2026-07-10 OOM-spiral class).
Permitted only when deliberately diagnosing the wrapper chain itself.

**Avoid needless final links** — they are the expensive step (a debug
`intendant` link peaks ~2GiB linker RSS; concurrent final links are what
swap-storm the box, and the governor serializes them machine-wide, so
extra links also queue everyone else's): `cargo check` while iterating;
when you need binaries, name them — `cargo build --bin intendant --bin
intendant-runtime` covers running the controller (`intendant-connect`
matters only for Connect work) — and save the all-binaries `cargo build`
for validation that genuinely needs all three.

**WASM** (`crates/presence-web` → `static/wasm-web/`, `crates/station-web` → `static/wasm-station/`): `build.rs` auto-detects stale WASM in either crate and rebuilds it via `wasm-pack`, then re-embeds, on a normal `cargo build`. wasm-pack is **version-pinned** by `.wasm-pack-version` (releases emit byte-different artifacts, and the artifacts are committed — cross-version rebuilds churn them and conflict concurrent landings): build.rs skips the rebuild under any other version, and the setup scripts install the pin. Manual fallback only if the auto-rebuild fails: `bash scripts/build-wasm.sh`
(the canonical builder — it carries the registry-path remap that makes
artifact bytes account-independent; the CI drift gate rebuilds through the
same script, and build.rs mirrors its flags). **Regenerate wasm artifacts on
macOS only** — output is not byte-deterministic across host triples.

Common invocations (full flag reference in `docs/src/getting-started.md`):

```bash
./target/release/intendant "task"                  # web dashboard ON by default (port 8765)
./target/release/intendant --no-web "task"         # headless
./target/release/intendant --direct "task"         # single agent (skip orchestrator)
./target/release/intendant --agent codex "task"    # supervise an external coding CLI
./target/release/intendant --agent pi "task"       # supervise Pi's RPC harness
./target/release/intendant --agent agy "task"      # supervise Antigravity CLI over ACP
./target/release/intendant --mcp "task"            # MCP server on stdio
./target/release/intendant --continue "..."        # resume most recent session
./target/release/intendant org init <handle>       # create an org root key on this daemon (trust model)
```

Native model sessions need provider authority from the process environment,
an `.env` file (searched: cwd + parents → project root →
`~/.config/intendant/.env`), or an active lease. Administrative subcommands are
keyless; external-agent backends use their own auth, and MCP/web can start
without a native provider until a native task needs one. `.env` and
`intendant.toml` are git-ignored.

**Operating vs. developing:** to drive a *running* daemon — sessions, approvals,
displays, screenshots, computer use, federated peers — use `intendant ctl`
(self-describing: `ctl --help`; agent guide in `skills/intendant-cli/SKILL.md`).
Read the source to change Intendant, not to operate it.

**Tests:** unit tests are inline `#[cfg(test)]` modules. The binary tests do not cover library-only workspace members, so run both invocations above. `tests/e2e/` is the headless end-to-end suite (in CI on all three platforms): it spawns the real binaries against the scripted mock provider (`PROVIDER=mock` + `INTENDANT_MOCK_SCRIPT`, `src/bin/caller/provider_mock.rs`) — keyless, no network, no display; run it with `cargo test -p intendant --test e2e`. "No display" is enforced by `INTENDANT_MOCK_DISPLAY=synthetic` (honored only alongside `PROVIDER=mock`; fail-closed otherwise), which serves display enumeration/capture from a deterministic 1280×720 synthetic backend (`crates/intendant-display/src/synthetic.rs`) so no native capture API (SCK, GDI/DXGI, X11, Wayland) is ever touched. Real-LLM scenarios live as SKILL.md files under `tests/skills/` and are **not** in CI (real API calls / need a display). `scripts/validate-dashboard.cjs` is the dashboard/Station QA harness (drives a real browser over CDP; also not in CI). Run the keyless battery above before committing.

## Repository Layout

```
src/
└── bin/caller/                 # the intendant controller:
    ├── main.rs                 # entry: CLI flags/help, panic hook, startup prologue + mode dispatch
    ├── agent_loop.rs, run_modes.rs, external_mode.rs, external_supervision.rs, display_glue.rs   # carved from main.rs: the native loop + orchestration handlers; native/external mode runners; external supervision helpers; frame/CU/user-display glue
    ├── startup/                # web bind/TLS + peer boot; the three mode branches (daemon, mcp_mode, headless)
    ├── control_plane.rs, event.rs, frontend.rs   # single-writer state; EventBus + ControlMsg; state snapshots
    ├── session_supervisor/, task_dispatch.rs, file_watcher.rs   # daemon: sessions (dispatch/launch/sub_agents/routing/agent_config/registry slices), dispatch, rewind snapshots
    ├── agenda/, memory/       # durable parked intent/reminders/schedules; local append-only JSONL memory store
    ├── provider/, tools.rs, prompts.rs, approval.rs   # provider/: ChatProvider + selection (mod.rs), per-provider openai/anthropic/gemini
    ├── sub_agent.rs, worktree.rs, worktree_inventory.rs, agent_runner.rs   # native multi-agent
    ├── managed_context_ops/, context_rewind.rs, fission_ledger.rs, fission_lifecycle.rs, lineage_ledger.rs   # managed context: pressure/rewinds/fission/lineage
    ├── session_fork/, message_search/   # backend-aware fork surgery; cross-backend transcript index
    ├── external_agent/         # supervise Codex / Claude Code / Kimi Code / Pi / Antigravity CLI (+ external_wrapper_index.rs)
    ├── pi_history.rs           # bounded Pi v3 catalog/replay/search source of truth
    ├── access/                 # trust architecture: client keys, IAM, org roots/issuers/ORL, enrollment, peer identity policy + cert pinning, platform keystores
    ├── credential_leases.rs, credential_egress.rs, daemon_identity.rs, connect_rendezvous.rs   # credential custody; Connect client
    ├── peer/, web_tls.rs       # peer federation (transport, pairing; identity policy lives in access/); native HTTPS/WSS
    ├── display_glue.rs, display_requests.rs, shared_view_lifecycle.rs   # controller ↔ intendant-display glue and grants
    ├── computer_use.rs, ax.rs, recording.rs
    ├── presence.rs, live_audio.rs, audio_routing.rs, transcription.rs, quarantine.rs, schema_validator.rs
    ├── web_gateway/                # HTTP/WS gateway: listener (accept/TLS), ws_session (WS tasks), http_dispatch (route dispatch), http, routes_{sessions,files,peers,access}, session_catalog/, settings, access_gates, input_authority, dashboard_presence, connect_bootstrap, peer_requests, agent_card, mcp_gate, static_assets
    ├── dashboard_control/, terminal.rs, browser_workspace.rs   # dashboard tunnel (method table + wire/dispatch/api slices); PTY registry; agent browser
    ├── mcp/, mcp_client.rs, control.rs
    ├── transfer_store.rs, upload_store.rs, peer_file_transfer.rs   # transfer jobs; upload/attachment stores
    ├── session_log/, session_names.rs, session_vitals.rs, background_tasks.rs, project.rs, app_state_pricing.rs
    ├── auth_ceremony.rs, {codex,claude,kimi}_auth_ceremony.rs, global_store.rs
    ├── sandbox.rs, daemon_log_tee.rs, diagnostics.rs, …
crates/intendant-runtime    # intendant-runtime binary (write-sandboxed command executor; zero display/Connect deps)
crates/intendant-connect    # intendant-connect binary (hosted rendezvous, DNS, fleet sync, push, transparency log)
crates/intendant-build-info # isolated git SHA / build-timestamp leaf crate (commits never invalidate the monolith)
crates/intendant-assets     # isolated static asset embedder (app.html assembly, WASM freshness, build-time pre-gzip)
crates/{presence-core, presence-web, station-web, xr-web}   # WASM: shared presence types/tools/dispatch, browser presence, Station, XR
crates/intendant-platform   # OS integration leaf: platform probes/spawn (platform.rs), DisplayTarget, virtual-display mgmt (vision.rs)
crates/intendant-core       # shared-vocabulary leaf: error, autonomy, env scrubbing, frames, net, peer_id, usage, vitals, conversation, state paths, skills
crates/intendant-display    # the WebRTC display pipeline (encoder pool, tiles, capture backends, per-OS input)
crates/intendant-custody     # custody backends: fail-closed trait, sealed blobs, keychain wrapping key (Track K)
crates/rustc-governor       # machine-wide rustc/link concurrency governor used by dev and CI wrappers
crates/app-html-assembler   # assembles static/app.html from static/app/ (crates/intendant-assets/build.rs + CI regen gate)
static/         # dashboard SPA: app/ fragments (source) → generated app.html; compiled wasm-web/ + wasm-station/
macos-app/      # native macOS WKWebView wrapper (built by scripts/bundle-macos.sh)
vendor/         # vortex-guest-tools (macOS Vortex Audio HAL plugin)
scripts/        # setup-{linux,macos,windows}, setup-lan*, bundle-macos, validate-dashboard.cjs (dashboard/Station QA), …
skills/         # agenda, memory, operating/log search, visual collaboration, calls, E2E guides
plugins/        # bundled first-party plugin packages (payload skills materialize only while enabled — plugin_registry.rs); plugins, skills (incl. per-skill disable + user-added), and automation definitions are owner-managed from the dashboard's Plugins & Skills tab
automations/    # house automation definitions (sealed SKILL.md files the Automate sheet stamps — agenda/definitions.rs; personal/dashboard-added copies live under <state root>/automations/)
skills-internal/ # dev-fleet-only skills (symlinked by scripts/install-dev-skills.sh; NEVER embedded or installed by product code)
docs/src/       # this project's mdBook — the deep reference (see the table above)
SysPrompt*.md   # per-role system prompts (base, tools, user, orchestrator, research, implementation, presence, live audio)
```

## Code Conventions

- Rust 2021 edition, default rustfmt/clippy (no config files)
- snake_case functions/modules, PascalCase types, SCREAMING_SNAKE_CASE constants
- `thiserror`-based error enums (`AgentError`, `CallerError`)
- tokio (full features), `Arc<RwLock/Mutex<T>>` for shared state, `mpsc` for channels
- TLS/cert code is **pure-Rust `ring`/`rcgen`/`rustls`** (`web_tls.rs`, `access/certs.rs`) — no OpenSSL; prefer that path when touching crypto/cert code
- Tests live in inline `#[cfg(test)]` modules only
- **Tests are hermetic.** A test must never read or mutate machine state
  outside the repo checkout and its own temp dirs — CI runs on the fleet's
  real accounts, so a fixture that resolves `dirs::home_dir()` scans a
  live box (worktree roots, `~/.intendant` session stores) and its outcome
  and duration become machine state. Functions under test take their roots
  as parameters (`home: &Path`, store dirs); the transport edge resolves
  the real environment, tests inject `tempfile` dirs. Avoid mutating
  process-global environment; when a binary test cannot, hold the crate-wide
  `crate::test_support::TEST_ENV_LOCK` for the full mutation/restore window
  (`.lock().await` in async tests, `.blocking_lock()` in sync tests), and give
  other workspace crates one equivalent shared lock rather than local locks. A nextest lane or
  widened timeout around an environment-dependent test is a smell, not a
  fix.
- **File size budget:** keep a source file under ~3k lines of non-test code
  (4k absolute ceiling; inline `#[cfg(test)]` modules don't count against it;
  the remaining god-files are legacy being carved down, not precedents). When a
  file outgrows its seams, split along domain boundaries as **pure-move
  commits**: relocate code *and its tests* verbatim into a new module, add
  `mod new_module; pub(crate) use new_module::*;` at the old location so every
  existing reference keeps compiling, and widen moved items to `pub(crate)` as
  needed — that widening is the only permitted non-move edit. No renames,
  reformatting, or logic changes ride in a move commit; review with
  `git diff --color-moved=dimmed-zebra`, where any non-dimmed red/green is a
  violation.
- **Derive, don't mirror.** Daemon truth a frontend needs — permission
  catalogs, feature lists, availability booleans, option vocabularies — is
  declared once and derived everywhere else (exemplar: the tunnel method
  table — `gateway_routes::ROUTES` tunnel columns ∪ the `CONTROL_ONLY_METHODS`
  residue in `dashboard_control/mod.rs` — drives the authorizer, the
  `features` list, and the per-method availability booleans). When a static
  frontend fallback copy is unavoidable (app.html's IAM catalog, the
  peer-profile picker), a daemon-side parity test pins its ID sets to the
  source, so a catalog change that forgets the mirror fails the suite
  instead of shipping as drift.
- WASM boundary: `serde_wasm_bindgen` with `serialize_maps_as_objects(true)`
- **Gateway API routes are declared once** in `src/bin/caller/gateway_routes.rs`
  (`ROUTES`): dispatch, the pre-dispatch IAM classification, the OPTIONS
  preflight, and the docs endpoint table in `docs/src/web-dashboard.md` all
  derive from the declaration (the HTTP instance of "derive, don't mirror").
  Never add an HTTP route by editing `web_gateway/http_dispatch.rs`'s dispatch chain —
  add a table row plus a `RouteHandlerId` match arm; the row also declares the
  request-body policy (dispatch reads and caps the body before the handler
  runs). A route's dashboard-control (datachannel) twin is declared on the
  same row: tunnel-twinned methods get the row's `tunnel:` column
  (`TunnelSpec`) — never a `CONTROL_ONLY_METHODS` entry; that table is the residue
  for tunnel-only methods, and the tunnel derives each twinned method's IAM
  operation from its row. Unit tests enforce the table invariants, pin the
  docs chapter, pin every route-specific body cap, and freeze the tunnel
  method partition (`tunnel_method_partition_is_pinned`).
- `static/app.html` is **generated** from the `static/app/` fragments (order =
  `static/app/manifest.txt`; assembled by `build.rs` via
  `crates/app-html-assembler`; CI enforces the match). Edit the fragments,
  never the artifact. Merge conflicts: resolve them in the fragments, run
  `cargo run -p app-html-assembler`, then `git add static/app.html` — never
  hand-reconcile the generated file. The dashboard ships the **ui-v2 chrome**
  (design overhaul: `ui2-*` fragments + the `16-styles-v2-tokens` palette).
  The v1 chrome, its Catppuccin palette, and the `?ui=v1` escape hatch were
  deleted post-soak; `html.ui-v2` remains as the permanent scoping namespace,
  and the tokens file's alias layer defines the Catppuccin-era var names the
  base stylesheets still consume. The current **Activity v3** experience lives
  inside that permanent namespace (Timeline, Context, Managed, Changes, and
  Control); “v3” names the Activity interaction revision, not a new global CSS
  namespace.
- Pure-safe Rust by default. The Unix (macOS / Linux) code paths keep `unsafe`
  confined to documented islands: small platform probes/signals and display or
  identity queries in `platform.rs` (now `crates/intendant-platform`); macOS Accessibility bindings in `ax.rs`
  (raw `accessibility-sys` FFI wrapped once there — no safe wrapper crate exists
  without dragging in a duplicate `core-graphics`/legacy `objc` stack); and the
  Vortex direct POSIX shared-memory bridge in `live_audio.rs` (`shm_open`,
  `mmap`, and raw ring-buffer access to the Vortex HAL plugin's shared state).
  Every unsafe block must be type-checked, `// SAFETY:`-commented, and kept as
  small as the FFI call or raw-pointer access it wraps; AX object lifetimes are
  RAII-managed via `core-foundation` `TCFType` wrappers. Do not add AX `unsafe`
  outside `ax.rs`, Vortex-shm `unsafe` outside `live_audio.rs`, or small OS
  probes/signals outside `platform.rs`. The Windows backends are the other
  deliberate exception: capture,
  input injection, and H.264 encoding necessarily go through Win32/COM/Media
  Foundation FFI (`crates/intendant-display/src/windows.rs`,
  `crates/intendant-display/src/encode/h264_windows.rs`,
  `platform.rs`), which has no safe alternative. Confine that `unsafe` to those
  `#[cfg(windows)]` blocks, keep each block as small as the FFI call it wraps,
  prefer the `windows` crate's RAII interface types (which Release COM refs on
  drop) and small safe wrappers / RAII guards over hand-rolled lifetime
  management, and annotate every `unsafe` block with a `// SAFETY:` comment
  stating the invariant that makes it sound (handle/pointer validity, COM
  refcount/ownership, buffer bounds, thread/apartment affinity). Do not
  introduce `unsafe` on the cross-platform or Unix paths beyond these
  documented exceptions.
- **Narrow macOS managed-browser lifecycle exception (2026-09-26):**
  `crates/intendant-platform/src/macos_browser.rs` and `macos_browser.m` may
  invoke the typed, main-thread NSWorkspace lifecycle shim for one explicit
  managed Chrome-for-Testing bundle. It starts a fresh nonactivating instance
  with a private profile, carries no provider/admission credentials, and retains
  exact-app cleanup through cancellation and late launch completion. This is
  lifecycle only: no input posting, activation, focus restoration, user-profile
  adoption or authority inference. The caller-aware controller and monitor broker
  retain all IAM, owner-surface, exact-generation and bound-window checks. FFI
  remains small and SAFETY-commented; no native app object crosses Rust threads.
- **Narrow macOS bound-pointer exception (2026-09-20):**
  `crates/intendant-platform/src/bound_pointer.rs` and its ARC/exception shim
  `bound_pointer.m` are the dedicated native-input island for the retained-window
  paired-left-click path. This permits only main-thread readiness, construction,
  one-shot posting, and release of that exact owned native pair. The Rust owner
  is not Send/Sync; every FFI call is typed and SAFETY-commented. Both events are
  preallocated, native failures are preserved independently of attempted-call
  counts, and cleanup sends no corrective input. The controller still owns all
  current request authorization, exact process/window/monitor validation,
  single-use preparations and before/after evidence. The `platform.rs` re-export
  is compatibility only, not permission to add mutating input FFI there. This
  exception authorizes no global posting, keyboard injection, activation,
  cursor warping, clipboard operation or focus restoration, and does not relax
  any other unsafe-island, runtime/key-custody or local-IAM boundary.
  The bounded-scroll extension (2026-09-20) permits only one preallocated,
  window-addressed vertical pixel-wheel event through this same island and
  lifecycle. A private-source pixel wheel supplies documented wheel fields to an
  addressed NSEvent seed converted to kCGEventScrollWheel; template coordinates
  never supply the actual global/window-local position. Runtime window-location
  SPI and exact window/source/target/delta/phase readbacks remain mandatory.
  The signed request is nonzero and bounded to -600..=600 logical pixel scroll
  request units (positive down, negated for Quartz). Modifiers, horizontal axes,
  scroll phase and momentum phase are explicitly zero. Native acceptance must
  independently verify delivery/effects; posting is one-use and reports attempts
  separately from native failure and observed effects. This extension permits no
  momentum sequence, horizontal input, keyboard, drag, activation, global posting,
  corrective input or automatic retry. Existing click authority/behavior, retained
  source capacity, exact focus (including validated fallback) and all other unsafe
  and local-IAM boundaries remain unchanged.
- **Narrow retained-receiver ArrowRight exception (2026-09-22):**
  `crates/intendant-platform/src/bound_arrow.rs` and its ARC/exception shim
  `bound_arrow.m` permit only main-thread readiness, construction, one-shot
  posting and release of one fixed unmodified ArrowRight down/up pair. The
  Rust owner is not Send/Sync; FFI is typed and SAFETY-commented. The controller
  retains/revalidates the exact enabled nonprotected AXTextField/AXTextArea
  receiver, its original ancestry, window/process/monitor identity, geometry
  and human-focus witness before construction and again before posting.
  Preparations are one-use and expire after ten seconds. Native sources share
  the pointer retention bound. This exception permits no other key, text,
  shortcut, focus change, hidden click, activation, global post or corrective
  input. Observations are not atomic OS routing locks; results never claim
  verified receiver delivery or application effects from posting alone.
  The horizontal-arrow extension permits fixed unmodified ArrowLeft through
  the SAME retained-receiver engine and native island. The internal direction
  selector is closed to Left/Right, pinned in the preparation and checked on
  dispatch and helper receipts. Cross-direction dispatch consumes/refuses; it
  never changes the frozen key. SDK keycode and Unicode readbacks must agree.
  All existing protections, bounds, one-shot lifetime and effect caveats remain.
  No other key, text, shortcut, activation, implicit click or global input is added.
- When adding a new system / `-sys` crate dependency, update **both**
  `scripts/setup-linux.sh` (`APT_PACKAGES`) and `scripts/setup-macos.sh`
  (`check_core` or an appropriate check function) in the same commit. Silent
  missing deps break fresh-machine setups with cryptic `pkg-config` errors long
  after the crate was added.

## Reconciling Contradictions

This codebase is heavily AI-coding-agent built, at high velocity — contradictions
between older and newer code, and between code and its comments/docs, are expected
accumulated debt, not anomalies. Resolve them like amendments to a statute:
**the latest deliberate change expresses the current intent and overrides what it
contradicts** (*lex posterior*). Qualifiers, in order:

1. **Invariants outrank recency.** The runtime/controller key boundary,
   authority-minted-only-by-local-IAM, fail-closed defaults, and explicit user
   decisions are not repealed by a newer commit that happens to conflict with them
   — that's a bug in the newer commit.
2. **Deliberate exceptions survive newer generalities** (*lex specialis*): a
   documented platform carve-out or workaround is not steamrolled by a newer
   general pattern. Deliberately parked seeds (unwired modules kept for a future
   pass) are decisions, not stale losers — reconcile per-idea with the user,
   never gut them wholesale.
3. **Date the idea, not the line.** Use `git log -S`/`-L` on the semantic change;
   mechanical sweeps (fmt, clippy, merge fixups, renames) re-touch lines without
   carrying intent about them.
4. **Age predicts craft.** Coding-agent capability rises quickly, so the older an
   implementation, the weaker the model that likely wrote it. When two live
   implementations of the same idea conflict, prefer the newer approach and port
   what the older one still does better — but an old *decision* nothing has
   revisited is not thereby wrong.
5. **Codify the resolution.** Fix the losing side (comment, doc, or code) in the
   same change, so the contradiction dies instead of being re-litigated by the
   next agent.

## Platform Support

macOS, Linux (Debian, X11 and Wayland), and Windows (`x86_64-pc-windows-msvc`) are all
first-class targets. **OS-specific `std` APIs must be `#[cfg]`-guarded** — don't use
`std::os::unix::*` / `std::os::windows::*` items unconditionally; wrap the platform call
in a `#[cfg(unix)]`/`#[cfg(windows)]`-paired helper in `platform.rs` (the existing
convention) with a portable fallback, and route callers through it. Prefer
platform-agnostic code; when unavoidable, use `cfg!(target_os = ...)` for small branches
or `#[cfg(target_os = "...")]` for whole implementations, collected in dedicated modules
(`crates/intendant-platform/src/platform.rs`, per-platform blocks in
`crates/intendant-display/src/`, `vision.rs`, `audio_routing.rs`,
`computer_use.rs`). Every feature must work or degrade gracefully with a clear error on
all supported platforms — never panic or silently do nothing. See `docs/src/windows-support.md`.

## Multi-Agent Development

Multiple AI agents run concurrently on this machine, each in an isolated git worktree.
**The main worktree (the repo root) is the shared merge target — never build or run
intendant from it.** Always build and launch from your own worktree's
`target/release/intendant`. Each running instance binds its own web port (printed at
startup) and the dashboard auto-discovers running instances; note your port so the user
can reach your instance. Don't kill intendant processes you didn't spawn — they belong to
other agents.

Never rewrite git history unless the user explicitly asks for it. This includes
`git rebase`, `git commit --amend`, force-pushes, and rewriting already reported
commits on a feature branch.

**Landing directly to `main`.** `main` blocks force-pushes and branch deletion,
with no merge queue or PR gate. Parallel agents work in isolated git worktrees
and land directly to `origin/main` once verified:

```bash
git fetch origin
git merge origin/main             # resolve any conflicts in your worktree
cargo check -p intendant --bins   # verify merged tree compiles (catches semantic conflicts)
git push origin HEAD:main
```

If another agent pushed first, GitHub rejects the push as non-fast-forward —
re-fetch, merge `origin/main`, re-verify, and push again. After landing,
fast-forward the shared local checkout if clean (`git -C <repo-root> pull --ff-only`).

## CI/CD

Heavy cross-platform builds (`windows.yml` and `wasm-drift.yml`) are **manual
`workflow_dispatch` only** — run `gh workflow run windows.yml` whenever you want
a cross-OS check across Linux, macOS, and Windows (no automatic runs on push,
PR, or schedule). Fast GitHub-hosted repo checks still run automatically on
relevant pushes.

- **`windows.yml`** — on-demand (`workflow_dispatch`) cross-platform `cargo check` + lean `cargo test` (`-p intendant --bins` and the 6 native lib crates) across Linux, macOS, and Windows, plus Linux `cargo fmt --all --check` and the 3-test headless `tests/e2e` smoke suite.
- **`wasm-drift.yml`** — on-demand (`workflow_dispatch`) WASM rebuild check on the Mac runner with the pinned `wasm-pack`.
- **`app-html.yml`** — verifies `static/app/` fragments match generated `static/app.html` (paths-filtered, GitHub-hosted).
- **`agents-md-sync.yml`** — verifies `AGENTS.md` stays byte-identical to `CLAUDE.md` (paths-filtered, GitHub-hosted).
- **`audit.yml`** — `cargo audit` on Cargo manifest/lock changes and weekly cron.
- **`codeql.yml`** — weekly Rust + Actions security scan (plus `workflow_dispatch`).
- **`docs.yml`** — deploys mdBook (`docs/`) to GitHub Pages on doc changes.
- **`release.yml`** — release packaging/signing/transparency-log lane on `v*` tags or manual dispatch.

Real-LLM / display E2E briefs under `tests/skills/` stay out of CI and run on operator hardware when needed.
