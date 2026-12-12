# herdr-tui on herdr-core: product spec

Status: product decisions settled · 2026-12-11

Parity baseline: herdr 0.9.5 (`../herdr/docs/next`) · Runtime: herdr-core 0.1.23, protocol generation 1 (`../herdr-core/schema`)

## 1. Summary

Build `herdr-tui`: the herdr terminal workspace UI, running on herdr-core (`hc`) instead of herdr's own PTY server. A user who replaces today's `herdr` binary with this one should not be able to tell from the UI, the CLI, the socket API, their config file, their plugins or their agent integrations.

herdr-core owns terminals, processes, history, machines and the event stream. It draws nothing, has no workspaces, tabs or panes, and never infers agent status from the screen. Everything herdr adds on top of raw terminals becomes the responsibility of this project.

## 2. Why

The owner wants to use herdr-app and the mobile client, which run on herdr-core, and also keep the herdr terminal UI. Upstream does not appear to be porting the herdr TUI onto core, and herdr-core invites third-party clients, so this is an independent fork that does it.

Consequences:

- This is a personal fork of `herdrdev/herdr`, not an upstream release. It replaces herdr on the owner's machines.
- The TUI must coexist with herdr-app and mobile on the same core (section 6.6). That is the point of the project, not an edge case.
- Legacy (own-PTY) herdr is not maintained in this fork once the core backend works.

## 3. Goals

1. **UI parity.** Sidebar, tab bar, panes, modes, mouse, copy mode, Goto picker, settings, onboarding, themes, toasts and sounds behave as documented for herdr 0.9.5.
2. **Config parity.** `~/.config/herdr/config.toml` loads unchanged. Every key in the config reference keeps its meaning and default.
3. **Automation parity.** The `herdr` CLI and the newline-delimited JSON socket API (`herdr api schema`, protocol 22) keep their methods, params, results, error codes and events. The agent skill file works unchanged.
4. **Agent parity.** The same agents are detected with the same five states. Integrations, self-reporting agents (`pane report-agent`), metadata tokens and native session resume keep working.
5. **Plugin parity.** `herdr-plugin.toml` v1 plugins install, run and receive the same environment and events.
6. **Persistence at least as strong as today.** Detach, client crash and session-daemon restart keep processes alive. This is better than today, where a server restart ends pane processes.
7. **Coexistence.** herdr-app, the mobile client and `hc` can use the same core at the same time. Terminals started in the TUI are reachable from them, and terminals they start are reachable from the TUI.

## 4. Non-goals

- Changing herdr-core's design. Core stays UI-free and keeps "status comes from the program".
- New user-facing features beyond parity.
- herdr-core's hosted network features (`network.*`, invites, relays) in the first release.
- **Windows** (dropped 2026-12-11). Linux and macOS only, as client and as remote host. Windows-specific code inherited from herdr is not ported to the core backend and is not tested; it may be removed where it gets in the way.
- Migrating live processes out of a running legacy herdr server. Layout and agent session references migrate; processes do not.

Anti-goals: a client that looks like herdr but breaks `herdr agent wait`, plugins, or `config.toml`; a design that only works while a TUI is attached.

## 5. Approaches

The deciding fact: today's herdr server does work when no client is attached. It answers the CLI and socket API, runs screen detection, fires notifications and plugin event hooks, resumes agents after restart, and sizes headless panes. herdr-core does none of that.

| | A. Pure client | B. Session daemon on core (recommended) | C. Extend herdr-core |
| --- | --- | --- | --- |
| Shape | TUI is the only herdr process. Layout lives in a core document. CLI talks to core directly. | A headless `herdr` session daemon is a herdr-core client. It owns the herdr model and serves the existing socket API. TUIs attach to it for the model and to core for terminal bytes. | Add workspaces, detection and the herdr API to core. |
| Headless automation | Broken: no detection, waits, hooks or notifications without a TUI. | Works as today. | Works. |
| Parity | Partial: tabs and splits, but no detection, API or plugins. | Full, with the deviations in section 9. | Full. |
| Cost | Lowest. | Medium: replace herdr's PTY, persistence, handoff and remote layers; keep the rest. | Highest, and it contradicts core's stated design. |

**Decided: B** (2026-12-11). It is the only option that meets goals 3 to 5 without changing core.

**Build strategy inside B. Decided: port the herdr codebase** (2026-12-11), not greenfield. herdr is about 293k lines of Rust, already uses `ghostty-vt` and `ratatui`, and already parses OSC 7501. Keep `client/`, `ui/`, `app/`, `input/`, `config/`, `detect/`, `integration/`, `api/`, `cli/`, plugins, copy mode and Kitty graphics. Replace `pty/`, `persist/`, handoff and `remote/` with a herdr-core backend.

Why port:

- The replaced layers are small and contained: `pty/` is about 3,200 lines behind a `backend` split with about 15 direct users; with `persist/` (5,200) and `remote/` (7,500) plus handoff, roughly 6% of the tree.
- The kept layers are most of the product (`client/` 67k, `app/` 39k, `server/` 30k, `integration/` 12k) and encode behaviour the docs do not specify.
- About 4,000 unit tests and the integration suites (detach/reattach, multi-client, session restore, headless server, API) carry over and define "exactly".

Costs accepted: `server/` assumes it owns PTYs and needs the most rework; handoff, the SSH bridge and parts of the client-server render protocol must be removed deliberately; herdr's architecture is inherited.

These figures come from line counts and greps, not from reading the code. First step: a spike that puts one pane on a core terminal behind the existing `pty` backend interface and runs the existing test suites against it. The earlier research prototype in `../herdr-tui.bak` is not a starting point and is ignored.

## 6. Architecture

Revised 2026-12-11 after the milestone 0 spike. herdr's client does not parse terminal output today: the server parses pane bytes and sends rendered pane surfaces to clients. The port keeps that. The herdr server is the session daemon and the only herdr process that talks to core.

```
outer terminal
    │
herdr TUI client ──(existing client endpoint protocol: model + pane surfaces)── herdr server (session daemon) ──(herdr socket API)── herdr CLI, plugins, integrations
                                                                                    │
                                                                                    │ terminal.run / attach (framed), events.subscribe, doc.*, machine.*
                                                                                    │
                                                                              herdr-core (hc)  ── holders ── programs
```

### 6.1 Session daemon (the existing herdr server)

One per herdr session, started on demand by `herdr` as today. Unchanged from today: it holds the model, parses every pane's output with `ghostty-vt`, runs detection, serves the socket API and CLI, renders pane surfaces for clients, and runs notifications, plugins and hooks.

Changed:

- Each pane's program runs in a core terminal (`terminal.run`). The server attaches to it as a normal viewer, not an observer: it sends input as DATA, sizes with RESIZE, answers terminal queries with AUTOMATIC_INPUT, and acknowledges output with CREDIT. The spike does this in `src/core_backend.rs` behind `PaneRuntimeIo::Core`.
- The server still decides pane size (headless size, or the last interacting client), and applies it by sending RESIZE. Core's size leader only matters when another core client (herdr-app, `hc attach`) views the same terminal.
- One multiplexed core connection per server with `events.subscribe`, replacing the spike's one `hc connect` child per pane.
- Server restart no longer ends programs. On start it loads its document, lists terminals carrying `herdr.*` labels, and reattaches. This replaces live handoff.
- Dropping a pane runtime detaches only. Killing is explicit: pane close and `herdr server stop` call `terminal.kill` and `terminal.rm`.

### 6.2 TUI client

Unchanged from today. It receives the model and rendered pane surfaces from the server over the existing client endpoint protocol and never talks to core. Input, mouse and key encoding stay where they are.

Requires `automatic_input` in core's `hello.features`. `size_control` is optional: core 0.1.23, the installed release, does not advertise it.

### 6.3 Mapping herdr concepts to core

| herdr | herdr-core |
| --- | --- |
| Session (`default`, named) | `HC_SESSION` of the same name. One core, one daemon, one socket per session. |
| Workspace, tab, pane tree, focus, zoom | Daemon model, persisted as a core document. Core never sees them. |
| Pane | One terminal, started with `terminal.run` (`keep: true`, `no_parent: true`, `no_notify: true`, explicit `size`, `cwd`, `env`). |
| Public IDs `w1`, `w1:t1`, `w1:p1` | Server-assigned, as today, and not stored in core: they are renumbered on restore and change when a pane moves. Each core terminal instead carries `herdr.session` (the herdr session's data directory) and `herdr.terminal` (a key minted at start and saved per pane in `session.json`). Re-adoption matches on those. |
| `terminal_id` (`term_…`) | Stable daemon id mapped to the core address (`t7`, `box/t7`). |
| Pane env (`HERDR_ENV`, `HERDR_PANE_ID`, `HERDR_SOCKET_PATH`, `HERDR_BIN_PATH`, `TERM_PROGRAM=herdr`, …) | Passed through `terminal.run` `env`. `HC_TERMINAL_ID` is also present and harmless. |
| `pane send-text`, `send-keys`, `run`, `agent prompt` | Server writes DATA to its attach stream, as it writes to the PTY today. Not `terminal.send` or `terminal.keys`: their draft-wait, quiet-wait and blocked-refusal semantics differ from herdr's. |
| `pane read` sources | Daemon's own screen model. `terminal.read` only as a fallback for finished terminals. |
| Pane close | `terminal.kill`, then `terminal.rm`. |
| Headless size (`server.headless_cols/rows`, 120×40) | `size` on `terminal.run`. Core's own default is 200×120, so the daemon always passes a size. |
| Multi-client sizing (last interacting client sizes the tab) | Unchanged inside herdr: the server picks the size and sends RESIZE. Core's size leader arbitrates only against other core clients. |
| Agent state | Daemon detection (process + screen manifests), overridden by integration reports, as today. A program that reports OSC 7501 to core is treated as a full lifecycle authority, like a self-reporting agent. |
| Foreground process and cwd | For a local core, herdr's existing pid-based OS probes work unchanged from the pid `terminal.run` returns (verified in the spike). The pid must be refreshed on core `restarted` events and probes disabled for `machine/` addresses. |
| Pane title (OSC 0/2) | Core `title` events. |
| Events (`pane.created`, `pane.agent_status_changed`, …) | Synthesized by the daemon from core events plus its own model changes. |
| Saved SSH machines | Core machines (`machine.add/list/connect/rename/rm`), addresses `box/t7`. |
| Clipboard image paste to a remote pane | `terminal.put`, then paste the returned path. |
| Session restore after reboot | Core `keep` recovery gives each pane a new shell in its last folder. The daemon then runs the stored resume command for agent panes. |
| Pane history replay (`experimental.pane_history`) | Core `restore_screen = true`. This is a core config key, not a per-terminal option, so it applies to every client of that core. |

### 6.4 Persistence

- Layout is stored in the shared `herdr-app` core document when `core.share_layout` is on (section 6.6); otherwise in `session.json` as today. `session.json` always keeps the private per-device and per-pane data. The earlier plan for a separate `herdr.session` document is dropped.
- `session-snapshots/` (up to 48, at most one per 15 minutes) and `session-backups/` keep their on-disk behavior beside the herdr config directory, written from the document.
- Plugins registry (`plugins.json`), saved-machine profiles' herdr-side fields (label, enabled, collapsed state) and client UI preferences stay in herdr's config and state directories.
- Agent session references and resume commands live in the model, as today.

### 6.5 Remote

Revised 2026-12-11. Core has no duplex stream to a machine: `machine.exec` is batch-only with a 600-second limit, so herdr's client endpoint protocol cannot ride it.

Decided 2026-12-11 (this reverses the earlier acceptance of deviation 3 in section 9):

- **Keep herdr's SSH bridge** (`remote-client-bridge`, `remote-api-bridge`) as the transport for the remote server's model and pane surfaces. The remote runs the same core-backed herdr server. Remote detection, plugins, integrations and CLI all work, because they run in that server.
- **Unify the control plane with core where cheap**: take the machine list, target, `via` and session from core's `machine.list`, and map core's `needs_login` onto herdr's `! auth` badge.
- Cost: two SSH sessions per machine (core's line and herdr's bridge), each with its own reconnect timing.
- `herdr --remote <host>` and `herdr --machine <label> <command>` keep working through the same bridges.

Alternatives considered and rejected in `.local/prd/m0/w3-remote-transport.md`: tunnelling through `machine.exec`; no remote server at all (breaks detection, integrations and plugins on remotes); syncing the model through core documents (slow, and still needs a command path).

### 6.6 Shared layout with herdr-app and mobile

Revised 2026-12-11: the owner chose two-way sharing. The full design, with herdr-app source references, is in `.local/prd/m2/ws-shared-layout.md`.

- **One layout.** herdr-app stores its layout in the core document `herdr-app`: spaces, tabs, and a tree of rows and columns ending in blocks; a terminal block holds the core address. With `[core] share_layout = true` that document is the source of truth for the TUI's workspaces, tabs and pane trees. herdr workspaces map to spaces, tabs to tabs, binary splits to rows and columns with weights, pane labels to node titles.
- **Private state stays private.** Focus, zoom, active tab, agent session references and resume commands stay in `session.json`, keyed by document ids and terminal addresses. herdr-app keeps its own equivalent.
- **Reading.** Subscribe, then read; re-read on the document's events, on `missed` and after a reconnect. A change made in herdr-app appears in the TUI live. A pane removed by the other client is detached, never killed.
- **Writing.** The TUI patches the document in place: read, apply one intent (split, close, rename, move, resize), validate, write with the version, retry on conflict. It never regenerates the document from its own model, and carries through everything it does not understand. A validator mirroring herdr-app's parsing rules runs before every write, because a document herdr-app cannot parse makes its layout for that machine unavailable.
- **Write discipline.** Only structural changes are written, never focus or mid-drag resizes: herdr-app drops its own unsent edit when it loses a write conflict.
- **Format drift.** The document has no version field. On a node type or content form it does not know, the TUI shows a placeholder and goes read-only for that document, with a banner.
- **Other block types** (herdr-app mods, agent and context blocks, stacks, floats) show as read-only placeholder panes and are preserved.
- **Labels.** Terminals the TUI starts for shared panes also carry herdr-app's `herdr.space` and `herdr.tab` labels, so herdr-app adopts them if the TUI dies between starting the terminal and writing the document. A path that detaches without killing clears those labels.
- **Closing** (decided 2026-12-11, replacing the earlier "adopted panes detach" rule). Closing a pane, tab or workspace kills every terminal in it, whoever started it, as herdr-app does.
- **Stopping** (decided 2026-12-11). `herdr server stop` and SIGTERM keep today's meaning with sharing on or off: they end the server and kill every pane's program. With sharing on, herdr-app then prunes those panes from the shared layout, which is the expected result of stopping. A new command, `herdr server detach`, ends only the herdr server: programs stay in core and in the shared layout, and the next `herdr` takes them back. A stop records the layout in session.json first; the next start gives every pane a fresh shell in its folder under the same document ids, recreates what herdr-app pruned meanwhile, resumes agents once, and clears the record after one write. Without that record (detach, crash), a pane herdr had whose program ended is closed in the document, as herdr-app does.
- **Existing TUI workspaces** (decided 2026-12-11). Never merged silently. If the document is empty the TUI seeds it; if both exist, `herdr layout import` appends the TUI's workspaces as new spaces.
- **Terminals in no space.** herdr-app does not show them. The TUI lists them in an "Unassigned" group; opening one places it in the current tab, which writes the document.
- **Status can differ.** herdr-app and mobile show only what a program reports through OSC 7501; the TUI also detects state from the screen.
- **Remote machines.** Each machine has its own `herdr-app` document on its own core, synced by the herdr server running there.
- **Mobile.** Whether it reads or writes this document is unknown; its source was not available.

Stages:

1. **Read-only mirror**: done 2026-12-11. herdr-app spaces appear as workspaces marked `⇄`, terminals attach by address, other block types are placeholders.
2. **Writes on shared workspaces**: done 2026-12-11. Split, close, rename, swap, move and resize for panes; new, rename, move and close for tabs; rename, move and close for spaces. Panes the TUI starts there carry herdr's pane environment and herdr-app's labels. Checked by tests playing herdr-app against an isolated core (including a concurrent foreign write), by decoding 24 TUI-written documents with herdr-app's own document types, and by hand through the TUI. Not yet run against the real herdr-app.
3. **TUI workspaces live in the document**: done 2026-12-11. With sharing on, every workspace is a space: `workspace create` and `worktree create/open` write a space (worktree grouping kept in the space's `herdr_tui` field); an empty document is seeded from the saved TUI layout; if both exist nothing is merged and `herdr layout import` appends the saved workspaces once. `herdr server detach` ends the server and leaves programs running. After `herdr server stop` the next start brings every saved pane back with a fresh shell in its folder, recreating anything herdr-app pruned in between, and resumes agents once; after a detach or crash nothing is revived and a pane whose terminal is gone is removed. Unplaced live terminals appear in an "unassigned" sidebar group (`herdr terminal unplaced`) and can be placed into a tab (`herdr terminal place`). Checked by tests playing herdr-app against isolated cores and by hand from the CLI on a scratch core. The owner ran the TUI against the real herdr-app session on 2026-12-11 and reported that everything looked good; which actions were exercised was not recorded.
4. **Remote machines.** Designed (`.local/prd/m4/wx-remote-design.md`); stages 4.1 (remote server readiness), 4.2 (machine list bridge), 4.3 (two-core layout tests) and 4.4 (polish) built and merged 2026-12-11. Design: each remote runs this fork's core-backed herdr server with sharing on, writing that machine's own `herdr-app` document, which herdr-app reads through the local core; herdr's machine list becomes an overlay on core's.
   - Spike on a Linux x86_64 host (hc 0.1.23, 31 ms round trip), in a throwaway `spike` session there and a scratch core here. The fork built from source there with Rust 1.96.1 and Zig 0.16.0.
     - A workspace and split made by the fork on the remote were readable from here through the local core, addresses included.
     - A space written from here through the local core appeared in the remote fork's server with its pane attached and its title.
     - `server detach` and restart on the remote kept the same shell pid and left the document version unchanged.
     - An agent report from inside a remote pane registered in the remote server.
     - Keystroke echo, 200 samples: herdr-core relay p50 29.8 ms, p95 34.2 ms; plain SSH p50 45.4 ms, p95 51.5 ms.
   - Second run on the same host after stage 4.1, with the fork at `~/.local/share/herdr-tui/bin/herdr` and upstream herdr 0.9.5 first on PATH with its server running: `herdr --remote <host> --session spike` attached to the fork's server, which reported the core backend, sharing on and core session `spike`; the upstream server kept running and stayed the shell's `herdr`. The layout stopped earlier came back with fresh shells. A split made from the local TUI added a column and a new terminal to the remote document. Keystroke echo through the TUI and bridge, 200 samples: p50 31.7 ms, p95 36.7 ms (plain SSH in the same minute: p50 43.5 ms, p95 56.4 ms).
   - Still not exercised on a real remote: herdr-app looking at the result, concurrent edits from both clients, network drops, the update-and-detach path, `herdr machine add` end to end, and a cross-built binary (the fork was built on the host itself).
   - Stage 4.1: the fork reports a build identity and remotes are accepted only if they report it; upstream herdr on a remote is never stopped, started or replaced; the bridge starts the remote server with core, sharing and the core session forced, and fails clearly when herdr-core is missing; a stale remote build is updated with `server detach`. The fork and upstream share socket paths, so one host cannot run both for the same session name.
   - Stage 4.2: with the core backend, `herdr machine` commands act on herdr-core's machine list and herdr's catalog is an overlay (enabled state, setup state, stable profile id); the local server polls core every 5 seconds. A machine added in herdr-app appears as "not set up". Labels are cleaned to core's naming rules. On first start, saved herdr machines missing from core are added to it.
   - Stage 4.3: `tests/core_remote_layout.rs` joins two isolated cores on one machine, one playing the remote, and covers layout sync in both directions, a concurrent write, the full bridge with an upstream-looking herdr on the fake remote left alone, detach and restart, and stop and return. It found one start-up race, since fixed: a starting server now reports layout sharing as undecided and the readiness probe waits.
   - Stage 4.4: each machine in the multi-machine sidebar has its own unassigned group, and activating an entry switches to that machine and places the terminal there; `--machine` routes `terminal unplaced` and `terminal place`; machines the SSH bridge cannot reach (core `--via` and network machines) are listed as `core only` and refuse actions with a notice; core's machine states show in the expanded, collapsed and mobile sidebars. Neither the per-machine group nor the `core only` rows have been looked at in a real TUI. Known gaps: keyboard navigation does not scroll to an off-screen unassigned row, and a placement waiting on a machine switch is dropped if the switch fails.

Known limits of stages 1 to 3:

- Panes herdr-app starts have no `HERDR_PANE_ID`, `HERDR_SOCKET_PATH` or `HERDR_ENV`. Screen and process detection work there, but agent hook integrations, `herdr pane current` and the herdr skill do not. Only panes the TUI starts are fully integrated.
- A drag resize is written once, 300 ms after it settles.
- `layout.apply` (including into a new workspace), plugin panes other than popups, worktree removal and block moves are refused while the layout is shared.
- A herdr-app stack shows as one placeholder; its terminals are not attached.
- The validator does not check herdr-app's look fields (colors, borders, padding); the TUI never writes those.
- A space closed in herdr-app after a `server stop` and before the next TUI start is brought back, because that cannot be told apart from herdr-app pruning dead panes.
- The unassigned group is omitted in the collapsed, mobile and multi-machine sidebars, and leaves out terminals on other machines.
- A terminal carrying herdr-app's `herdr.space` label, or this session's own label, appears in the group only after staying unplaced for 3 seconds.

## 7. Requirements

Each area must match the herdr 0.9.5 documentation page named. "Unchanged" means the existing herdr code is expected to carry over.

| Area | Source page | Requirement |
| --- | --- | --- |
| Launch and attach | quick-start, how-to-work | `herdr` starts core and daemon if needed and attaches. `prefix+q` or closing the window detaches; everything keeps running. |
| Modes and keys | keyboard, configuration | Terminal, prefix, navigate, resize and copy modes. Full default keymap, arrays, indexed bindings, custom `[[keys.command]]` of all four types. |
| Mouse | quick-start | Click, drag-resize, right-click menus, drag-select copy, double-click word select, Ctrl-click links with plugin priority, `right_click_passthrough_modifier`. |
| Sidebar | configuration | Agents and Spaces panels, row layouts, tokens, style rules, `rows_by_agent`, collapsed and mobile layouts, machine sections. |
| Tab bar | configuration | Position, `tab_bar_right` entries, zoom pill, window title template. |
| Worktrees | configuration, cli-reference | Create, open, remove, grouping, `--trust-repository`. Git runs where the workspace lives (`machine.exec` for remote). |
| Agents | agents, agent-automation | Detection for the full supported list, strict blocked detection, done/idle seen tracking per client, `agent start/prompt/wait/read/send-keys/explain`, names, direct attach. |
| Integrations | integrations, add-herdr-support | `integration install/uninstall/status` unchanged. `pane report-agent`, `report-agent-session`, `release-agent`, `report-metadata` with the same limits and sequencing. |
| Socket API and CLI | socket-api, cli-reference | Every method and event in schema protocol 22, including `layout.export/apply`, `agent.view.set`, `events.subscribe` with `events_lost`, `session.snapshot`. |
| Terminal session streams | persistence-remote | `terminal attach`, `terminal session observe/control` with the same NDJSON records. Backed by core attach streams. |
| Plugins | plugins, marketplace | Manifest v1, install/update/link, actions, events, startup hooks, panes in all five placements, link handlers, logs. Popups are client-side terminals backed by a core terminal with `rm: true`. |
| Notifications and sound | configuration | Toast delivery modes, delay, positions, per-agent sound overrides. |
| Kitty graphics | configuration | Rendering, clipping under overlays, `terminal.kitty_graphics`. Automatic replies are sent as AUTOMATIC_INPUT frames. |
| Update | install | `herdr update` updates herdr; it also ensures a compatible `hc` (see 8). |

## 8. Packaging and versioning

- This fork replaces herdr on the owner's machines (decided 2026-12-11). It builds the `herdr` binary, providing TUI, daemon and CLI as today, and keeps herdr's config directory and socket paths. `herdr-tui` is the repository name only.
- **Updates must not pull upstream.** `herdr update`, `herdr channel` and the background version check point at herdr.dev and would install legacy upstream herdr over this build. They are disabled in the fork (`update.version_check` forced off; `herdr update` prints how to rebuild). Installation is `cargo build --release` or `just`, unless a private release channel is added later.
- Remote agent-detection manifest updates from herdr.dev stay enabled: they patch detection rules only and keep the fork current with agent UI changes.
- Upstream changes are merged from the `upstream` remote. Pushing to it is disabled in this checkout.
- herdr-core is a required dependency. Recommended: bundle a pinned `hc` in the herdr package and install it if missing or older, the way `hc machine add --install` does for remotes. `herdr update` checks both.
- Compatibility is negotiated from `hello` (`generation`, `features`, `methods`), not from version equality. Missing optional methods disable only their actions, matching herdr's current endpoint-generation behavior.
- First run with an existing legacy `session.json` (one-time, since legacy herdr is not maintained here): import layout, labels and agent session references into `herdr.session`, start fresh shells in saved directories, resume agents. Legacy server must be stopped first; the importer says so and does not stop it itself.

## 9. Known deviations from "exactly"

These cannot match today's behavior without changing core. All rows were accepted as proposed on 2026-12-11. The Windows row no longer applies, because Windows is out of scope (section 4).

| Today | On core | Proposed handling |
| --- | --- | --- |
| Server restart ends pane processes. | Daemon and core restarts keep them. | Accept; strictly better. `herdr server stop` must still end panes, so it kills the session's terminals explicitly. |
| Live handoff (`--handoff`), 64-pane batches. | Not needed. | Removed 2026-12-11 (about 7,300 lines). `--handoff` prints one notice and is otherwise ignored; `server.live_handoff` answers `live_handoff_unsupported`. |
| herdr's own SSH bridge: temporary SSH config, `ControlPersist 600`, idle bridge cleanup after 1 minute, `remote.manage_ssh_config`. | Core owns SSH and reconnect timing (2, 5, then 10-minute retries on auth failure). | Superseded 2026-12-11: herdr's SSH bridge is kept for remote sessions (section 6.5), so its timings and `remote.manage_ssh_config` stay as today. Core's timings apply only to core's own machine connection. New deviation: two SSH sessions per machine. |
| Scrollback limit `advanced.scrollback_limit_bytes` per pane. | History is owned by core holders. | Apply the limit to the client and daemon screen models; note that core's own retention is separate. |
| Detach key for direct attach is `ctrl+b q`. | `hc attach` uses `ctrl+\`. | `herdr terminal attach` keeps `ctrl+b q` by implementing its own viewer; `hc attach` is unchanged. |
| Elevated-server client rules on Windows (`allow_unelevated_clients`). | Core pipes allow the current account and SYSTEM, with integrity labels. | Not applicable: Windows is out of scope. |
| Processes see only herdr's environment cleanup. | Core starts terminals from the login environment, not the launching shell's. | Daemon passes herdr's computed environment explicitly through `env`. Verify nothing is lost. |
| Other core clients do not exist. | herdr-app, mobile and `hc` share the core and can start, resize or kill terminals behind herdr. | Daemon reconciles from events: a pane whose terminal is removed closes; unlabelled terminals appear under "Unassigned" (section 6.6). |
| Programs see `TERM_PROGRAM=herdr`. | Core 0.1.23 sets `TERM_PROGRAM=ghostty` and ignores the value passed in `env` (observed in the spike). | Accepted 2026-12-11. |
| A program's first output always reaches the pane. | herdr attaches about 100 ms after core starts the program. Text printed before that is recovered from core's screen and history, but side effects (bell, clipboard writes, title changes) emitted by a program that exits at once can be lost. | Known gap; needs an atomic run-and-attach in core to close. |
| Saved pane history is replayed into a restored pane (`experimental.pane_history`). | Core's first paint resets the screen, wiping seeded history. | Replaced by re-adoption (history comes from core) and, after a reboot, core's `restore_screen`. |
| A pane whose program is killed by a signal closes (or respawns a shell, per herdr's own rule). | With `keep`, core treats death by signal as loss: the pane stays and gets a fresh login shell from core (`$SHELL -l`, not herdr's `terminal.default_shell`). | Undecided. Alternative: no `keep` for panes started with an explicit command. |
| Draft protection does not exist. | `terminal.send` waits on a human draft. | herdr does not use `terminal.send`, so no change. `hc send` from an agent into a herdr pane keeps core's behavior. |

## 10. Risks and open design work

Revised after milestone 0. Detail and code references are in `.local/prd/m0/` (three research reports; not every line number in them was re-checked).

Retired by the spike or by the revised architecture: double screen parsing, observer fidelity, client-side input encoding, and grid ownership between herdr's server and its own clients.

Still open, hardest first:

1. **Lifecycle mapping.** Core's `finished`, `lost`, `restarted` and `removed` events must drive herdr's pane-died, respawn and agent-exit logic. herdr's "respawn a shell when the program exits" overlaps core's `keep`, which only covers loss, not a normal exit. The pid must be refreshed on `restarted`.
2. **Server restart re-adoption.** Replace about 1,500 lines of fd-passing handoff with "load document, list labelled terminals, reattach", including agent state that used to travel in the handoff payload.
3. **Shutdown semantics.** Today dropping a pane runtime kills its process tree. It must become detach-only, with explicit kills for pane close and `herdr server stop`, and detach-only for adopted panes.
4. **Remote transport** (section 6.5). Decided: keep herdr's bridge. Still needs a two-day spike: latency against 0.9.5, failure behaviour, and whether the bridge can reuse core's SSH connection.
5. **Remote pids.** Every pid-based probe is wrong for a `machine/` address. Fine if each remote runs its own herdr server, which 6.5 proposes.
7. **Sharing with other core clients.** Size arbitration when herdr-app views a herdr pane, and who answers terminal queries when two viewers are attached.
8. **Alternate-screen history reads.** herdr scrolls the app and scrapes; core's `terminal.read` stitches with different gating. Pick one and keep `pane read` output identical.
9. **Test harness.** Integration suites need an isolated `hc` session per test. `tests/live_handoff.rs` and the PTY fd-count tests are deleted.
10. **Core version floor.** The installed core 0.1.23 lacks `size_control`, which the core repository's docs describe. Decide the minimum core version before milestone 1.

## 11. Milestones

0. **Spike. Done 2026-12-11: go.** Panes run on core terminals behind `PaneRuntimeIo::Core` when `HERDR_CORE_BACKEND=1` (`src/core_backend.rs`, about 120 changed lines in `src/pane.rs`).
   - Checked by hand through the TUI and CLI: typing, split, live resize, vim, detach and reattach, pane close, shell exit, `pane run` / `read` / `wait-output` / `send-keys`, Claude Code detected as idle by the bundled manifest, and `hc read` / `hc keys` from outside.
   - Test suite (nextest, 3,952 tests): PTY backend 3,950 pass, 2 fail. Core backend 3,904 pass, 48 fail: the same 2, 13 live-handoff tests (deleted by design), and 33 others. The 33 were not triaged one by one; the error messages sampled were all the harness failing to start or reach a core inside the test's isolated HOME and PATH.
   - Spike shortcuts to replace in milestone 1: one `hc connect` child per pane, `rm: true` with no `keep`, kill-by-pid on drop, a sleeping thread for prompt submission, pixel sizes dropped on resize.
1. **Backend swap, local, single client.** Panes on core terminals, attach, input, resize, layout document, detach and reattach. Exit: daily-usable locally with no agents.
   - In progress (2026-12-11). Done and merged on `core-backend`:
     - One shared core connection per herdr server (`src/core_client.rs`, `src/core_backend.rs`); core events drive pane exit and pid refresh.
     - Re-adoption: a server killed uncleanly and restarted takes its panes' programs back (same pid, history, input). Clean stops (`server stop`, SIGTERM, SIGINT, pane, tab and workspace close) still end programs.
     - Self-update disabled (section 8).
     - Test runner `scripts/test-core-backend.sh` with an isolated core per test server and cleanup afterwards.
     - Programs that exit immediately still produce a pane with their output and an exit.
     - Kept terminals: panes start with `keep`. When a program is lost (holder killed, program killed by a signal, core stopped and started) the pane stays, input is refused until core provides a new shell, then herdr reattaches, refreshes the pid and types the agent's resume command once. After a restart of both herdr and core, a re-adopted pane is resumed only if its pid differs from the one saved.
     - `[core] enabled` in config.toml (default false). `HERDR_CORE_BACKEND=1` or `0` overrides it. A herdr session uses the hc session of the same name; debug builds append `-dev`. If hc is missing or lacks `framed`, `attach`, `events` or `automatic_input`, the server starts on the PTY backend with a startup warning. `herdr status server` shows the active backend, hc version and session.
   - Suites on the merged branch: default backend 4,010 of 4,010. Core backend 3,996 of 4,010: 12 live-handoff tests (to delete), `restore_seeds_saved_pane_history_into_runtime` and one of two timing-sensitive tests per run (`spawned_pty_reader_aggregates_terminal_bells`, section 9, fails when run alone; `shell_command_invocation_executes_endpoint_owned_definition` passes alone and failed once under a full parallel run).
   - Checked by hand through the TUI (debug build, hc session `m1tui-dev`): after SIGKILL of the server the pane came back with the same pid and its earlier output; after SIGKILL of the shell the pane stayed and got a new shell; `server stop` left no terminals. Not yet checked by hand: agent resume after a loss, a release build against the real `default` hc session, and `herdr --session work`.
   - Next: delete the PTY and handoff layers once the core backend has been used daily; the "Unassigned" group; the remote transport spike.
2. **Daemon parity.** Detection, agents, socket API and CLI, events, notifications, session restore with agent resume. Exit: herdr's API and detection test suites pass against the core backend.
3. **Plugins, worktrees, popups, Kitty graphics, multi-client.**
4. **Remote.** Saved machines, `--remote`, `--machine`.
5. **Packaging, legacy import, updater removal.**

The first release that counts as done covers every area in section 7 (confirmed 2026-12-11). Earlier milestones are usable builds from the `core-backend` branch, not releases. Coexistence (section 6.6) is part of milestone 1 for viewing and milestone 3 for adoption.

## 12. Acceptance

- herdr's existing automated tests pass with the core backend, apart from tests of removed layers (PTY, handoff, SSH bridge).
- A scripted parity run drives 0.9.5 and the new build with the same CLI and socket requests and diffs responses and event streams; differences are limited to section 9.
- The documented default keymap and every config key in `config-reference.json` are exercised.
- Killing the TUI, the daemon, and then core in turn leaves programs running and the layout restored.

## 13. Decisions

Decided (2026-12-11):

- **Approach B**: a herdr session daemon on herdr-core (section 5).
- **Product identity**: this replaces herdr and ships as `herdr` (section 8).
- **Build strategy**: port the herdr codebase onto a herdr-core backend (section 5).

- **Why**: keep the herdr TUI while using herdr-app and mobile on herdr-core (section 2).
- **Where the work lives**: this directory, seeded from `herdrdev/herdr` at `fc0f99a5` with full history, branch `core-backend`.
- **Release bar**: every area in section 7, including plugins and the socket API. Windows is out of scope.
- **Deviations**: all rows in section 9 accepted as proposed.
- **Coexistence**: the rules in section 6.6 stand, including the "Unassigned" group, adopt-on-open, and detaching (not killing) adopted panes on close.
- **Cutover**: only core-backed herdr is maintained. The legacy PTY server, persistence, handoff and SSH bridge are removed, not kept behind a flag.

- **Remote transport**: keep herdr's SSH bridge; core runs terminals on each machine (section 6.5).
- **`TERM_PROGRAM=ghostty`** on core-backed panes is accepted.

- **Shared layout**: two-way, through herdr-app's document, with the closing, stopping and import rules in section 6.6.

Still open: the minimum herdr-core version (section 10), and whether `keep` applies to panes started with an explicit command (section 9). Until decided, 0.1.23 is the floor.

## 14. Sources and limits

Read: all 22 herdr doc pages, the herdr config reference, changelog 0.9.1 to 0.9.5, herdr-core `docs/`, `README.md`, `schema/README.md` and and the OpenRPC method and record list.

Not read: herdr's source beyond directory layout, dependencies, per-module line counts and a grep for PTY users, herdr-core's source, the herdr API schema field definitions, and the herdr changelog before 0.9.0. Claims about which herdr modules carry over (section 5) are based on module names and need confirmation from someone who knows that code.
