---
name: visual-collaboration
description: "Use when the user should see an agent-owned display through Intendant's shared view: demoing a finished result, letting the user watch live GUI/browser work, focusing attention on a region, capturing a display frame, or asking the user to take input authority."
compatibility: Requires a reachable Intendant daemon (supervised sessions have $INTENDANT and INTENDANT_MCP_URL injected).
---

> Resolve the CLI:
>
> ```bash
> INTENDANT="${INTENDANT:-$(command -v intendant || cat "${INTENDANT_HOME:-$HOME/.intendant}/cli-path" 2>/dev/null || echo intendant)}"
> ```
>
> If `intendant` is not installed, this skill does not apply. If it resolves but the daemon does not answer, the daemon is likely not running.

# Visual Collaboration

Use this skill when work benefits from the user having live visibility into an **agent-owned display** — a sandbox, VM, dedicated agent machine, or virtual display: UI debugging, demos, app setup, visual inspection, or explaining what is happening on a display. The shared view streams the agent's workspace to the dashboard; it is not a mechanism for unattended control or observation of the user's personal machine.

## Core Tools

- `create_virtual_display`: creates an agent-owned virtual display (Xvfb; Linux hosts today — other platforms return a clear error) already activated for capture and streaming; the result names the new `display_id`. Use it when you want an isolated agent-owned display rather than the user's desktop. CLI: `intendant ctl display create [--width N] [--height N]`.
- `show_shared_view`: opens the shared display surface and marks the relevant display as the shared view, requesting display-stream activation so the dashboard shows it live.
- `focus_shared_view`: highlights a normalized region `{x, y, width, height}` on the shared display. Coordinates are fractions from 0.0 to 1.0.
- `clear_shared_view_focus`: removes the focus highlight and its note while keeping the shared view open. Idempotent — safe when nothing is highlighted.
- `capture_shared_view_frame`: captures the current display as an MCP image and foregrounds the same dashboard view.
- `request_shared_view_input`: asks the user to take input authority. Input authority is always granted by the user clicking the dashboard control — the tool only asks; it never grants.
- `hide_shared_view`: dismisses the banner and focus overlay when collaboration is done.

## When to Show

Proactively open the shared view when the human should visually stay in the loop:

1. **Demo a result** — after finishing GUI-visible work, show the display with a short `reason` so the user can see what was done.
2. **Watch live work** — before longer computer-use sessions (browsing, form filling, writing an email), open the view so the user can follow along.
3. **Auth and judgment handoffs** — when the user must type a password, approve a login, or choose from an account picker, show the display and `request_shared_view_input`; wait for the user to take control from the dashboard.

Use `focus_shared_view` whenever you reference a specific UI area, keep notes short and concrete, and `hide_shared_view` when the shared visual moment is over.

A focus annotation is content-bound guidance: the moment the thing it points at is gone (tab closed, page navigated, dialog dismissed), replace it with a new focus or remove it with `clear_shared_view_focus` — stale guidance on a live view is worse than none. Annotations also auto-clear when the shared view hides, when the display's user grant is revoked, and when the session that drew them ends; the explicit clear is for every earlier moment the content changes under the highlight.

## Federated Peers

Every tool here works on a federated peer too (`"$INTENDANT" ctl --peer <id> …`): a `shared show` on a peer raises that peer's banner on the primary owner's Activity pane with a click-through to the live pane. The whole open-a-screen-on-a-peer loop — create a virtual display there, arrange work on it, announce it — is the **peer-displays** skill.

## Display Targets

Prefer `display_id` when known. Use `display_target` otherwise:

- `display_99`, `99`, or legacy `:99` for an agent-owned virtual display — the primary case.
- `user_session` when the user has asked you to look at or work on their own desktop.
- Omit both only when auto-detection of the agent's display is acceptable.

The shared view is a dashboard coordination layer. For desktop interaction, prefer `read_screen`, `take_screenshot`, and `execute_cu_actions` by default so actions run under the owner's approval settings (unless the user asks for another tool or script); for archived stream frames, use `list_frames` and `read_frame`.
