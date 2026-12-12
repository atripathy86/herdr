# Terminal Agent ("New Super Terminal") — Implementation Plan

## Overview

A "New Super Terminal" action creates a new tab containing a split pair of panes:

- a normal terminal pane the user works in, and
- an interactive agent pane (e.g. `opencode`) that receives a streamed feed of
  all terminal activity and can propose commands for the terminal.

The agent pane is a real pane hosting a real agent CLI, so it shows up in the
agents sidebar implicitly and works like any other agent (status, tokens,
detection, hooks). A server-owned **terminal-agent link** binds the two panes.

## Locked product decisions

| Decision | Choice |
|---|---|
| Trigger | Explicit action: "New Super Terminal" next to the tab-bar `+` button, context-menu entry, keybind, and a choice dialog on the spaces-pane "new" button (Regular terminal / Super terminal) |
| Layout | New tab containing a split pair: terminal pane + agent pane; agent also appears in the agents sidebar. The spaces-pane dialog's Super choice creates the pair in a new workspace (`terminal_agent.start` with `new_workspace: true`); Regular runs the upstream new-workspace flow unchanged |
| Agent CLI | Config default now (`[terminal_agent] agent = "opencode"`); per-terminal picker later |
| Stream | Rendered text lines (typed input + output), throttled/batched |
| Modes | Conversational vs proactive — differ only in the setup-prompt contract sent to the agent |
| Authority | Propose-with-approval: fenced blocks in agent output → approval dialog → `send_text` to terminal |
| Lifecycle | Symmetric: closing either pane closes both; closing the tab closes both |

## Architecture

The core new concept is a server-owned terminal-agent link between two
terminals: the user's shell terminal and the agent pane. Per the runtime/client
boundary guardrail, the link lives in server state, is created/exposed through
the JSON API, and the TUI only presents it.

### 1. Link state (server)

- `TerminalAgentLink { terminal_id, agent_terminal_id, stream buffer, last_flush, mode }`,
  stored in `AppState` keyed by terminal id, following the `hook_authority`
  precedent of external state bound to one terminal (`src/terminal/state.rs`).
- Link creation is a new JSON API method `terminal_agent.start` (additive
  method — the sanctioned extension path). Handler:
  1. Create a new tab with the shell pane.
  2. Split it and spawn the configured agent CLI in the second pane via the
     managed-agent machinery — detection, hooks, OSC status, tokens, and
     agents-sidebar listing work for free.
  3. Register the link, then queue the setup-prompt contract into the agent.
- Since the agent pane hosts a real agent CLI, it passes the existing
  agents-sidebar filter implicitly — no sidebar filter change needed. A manual
  label (e.g. "terminal agent") distinguishes it.

### 2. Activity capture (terminal pane → link buffer)

- **Output:** a hook inside the existing `on_read` closure gated on "a link
  exists for this pane" — zero cost for normal panes (multiplicative-path
  rule). On activity, mark the link dirty; a throttled task (250–500 ms flush,
  size cap with truncation) extracts new rendered lines using the existing
  recent-text snapshot machinery rather than re-parsing raw bytes.
- **Input:** tap `PaneRuntime::try_send_bytes` with the same link gate, using a
  pragmatic decoder: printable UTF-8 pass-through, common control keys rendered
  as `<Enter>`, `<Tab>`, `<Ctrl-C>`, etc. This uniformly covers TUI typing,
  attach mode, and API `send_text`.
- Buffer logic is pure and unit-testable without PTYs.

### 3. Injection into the agent

- Reuse the `agent.prompt` queue machinery (per-agent quirks already handled).
- At link creation, send the setup contract (defines: activity arrives as
  fenced context blocks; mode behavior; proposals must be fenced as ` ```run `
  blocks). Mode (conversational/proactive) only changes this text.
- Each flush submits one fenced context block combining typed input and new
  output lines.

### 4. Proposal detection + approval

- Watch the agent pane's recent lines for fenced `run` blocks.
- On match: server emits a `terminal_agent.proposal` event, holds the proposal
  in pending state.
- TUI shows an approval modal following existing dialog patterns
  (Approve / Dismiss). Approve → server calls `pane.send_text` on the linked
  terminal. The human gate is the approval dialog, so parsing false positives
  are non-destructive.

### 5. Lifecycle

- When either side of a link closes, close the other pane and drop the link.
  Tab close falls out naturally.

### 6. Config + settings

- `[terminal_agent]` section in `Config`:
  - `agent = "opencode"` (validated against the `Agent` enum /
    `interactive_agent_executable`),
  - `mode = "conversational" | "proactive"`.
- `ConfigEdit` variant + settings-overlay section so it is editable in the
  settings UI.
- Keybind `keys.new_super_terminal` (`KeybindAction::NewSuperTerminal`).

### 7. TUI (client-owned)

- Tab bar: "New Super Terminal" button next to the `+` (new hit rect and
  width accounting), click → `terminal_agent.start`.
- Context menu item next to "New tab".
- Approval modal consistent with existing overlay patterns.

## Performance notes

- Both taps are gated on link existence: single branch for unlinked panes in
  per-byte/per-read paths.
- Line extraction reuses snapshot machinery on the throttled flush cadence,
  never per read.
- Run `just bench-render-scale` with 1 and 15 populated panes before/after and
  report the delta.

## Testing

- Pure unit tests next to code: link buffer batching/truncation, input decoder,
  fenced-proposal parser, contract-prompt formatting, config parse, close
  symmetry via `AppState::test_new()` invariants.
- API schema/event round-trip tests; endpoint fixtures only change additively
  (new method + optional fields, never reshape existing ones).
- Live smoke test via a disposable named session: create a super terminal
  through the API, drive the shell, verify the agent receives fenced blocks and
  an approved proposal executes in the terminal.
- `just check` before commit; close/restore behavior gets characterization
  tests first because the link touches pane identity-adjacent surfaces.

## Scope boundaries / follow-ups

- v1 limitation: the link is runtime-only; session restore brings back both
  panes but does not re-link them (documented; re-linking on restore is a
  follow-up with persistence characterization tests).
- Follow-ups: per-terminal agent picker, sidebar pair badge, proposal "edit
  before run", stream filtering rules.
