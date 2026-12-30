---
name: tautog
description: "Use the Tautog project MCP to inspect or operate the shared remote Bash terminal. Trigger whenever the user asks to connect, check a session, run a command, or troubleshoot a Tautog terminal reached through Bluetooth, an S2 wireless bridge or the public relay."
compatibility: "Requires the enabled Codex MCP server named tautog."
---

# Tautog shared terminal

Use this skill for the remote Bash session exposed by the Tautog desktop app. The MCP adapter runs locally, while commands run in the user's shared desktop Bash. That shell shares its directory, environment, output, and foreground process with the user.

## Session workflow

1. Call `terminal_status()` first. If already connected, keep using that session. Otherwise call `terminal_connect()` and wait for the desktop approval when prompted.
2. Omit `pin` for an existing session, S2 wireless or public mode. In public mode, the desktop client must have a private key and a selected authorized host. Its approval prompt shows the host name. The client uses its local network without a board. Pass a six-digit string only when the user is setting up a new Bluetooth connection that needs its fixed code. Never invent or infer a pairing code.
3. Call `terminal_run(command, timeout)` for one non-interactive Bash command. Keep the command to one line and under 4000 bytes. Use a timeout from 1 to 45 seconds; 20 seconds is a suitable default for ordinary inspection.
4. Leave the shared session connected when the task is done. Call `terminal_disconnect()` only when the user asks to release the MCP share. This revokes the Agent's access and leaves the desktop Bash and SOCKS5 running.

## Keep the shared shell usable

- Preserve the Bash prompt. Do not send `exit`, replace the shell, or start interactive programs such as editors, pagers, or prompts.
- If the user asks to close Bash, explain that `terminal_disconnect()` releases only the MCP share and leaves the desktop Bash running. Do not describe a share disconnect as closing the shell.
- If the user is typing into the foreground terminal, wait until they return to the Bash prompt and choose the desktop's clear-and-handoff action before sending MCP input.
- Keep output below 64 KiB. Narrow large listings with filters or limits before returning them.
- A timeout includes local and desktop queueing. Before retrying a command that can change files or state, inspect what already happened. For an operation that may have partially completed, determine the remaining work first instead of replaying the full command.
- Keep commands focused on the requested task. Inspect paths before changing or removing files, and preserve unrelated work in the shared directory.

## When the tools are unavailable

Do not claim to have used the remote terminal when the `terminal_*` tools are absent from the current Codex session. In the project checkout, `codex mcp get tautog` checks the registration. If the user asks to install or repair it, run `./agent/install.ps1`; a fresh Codex session may be needed before the tools appear. The project install also synchronizes this skill into the user's `.agents/skills/tautog` directory.

## Report

State which remote command ran, its relevant output and exit code, and whether the MCP share remains connected. Separate a successful MCP handshake from a live device/Bash test.
