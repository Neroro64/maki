+++
title = "Quick Start"
weight = 1
[extra]
group = "Getting Started"
+++

# Quick Start

Install Maki, connect a provider, run a first session. A few minutes, start to finish.

## Install

### Linux / macOS

```sh
# Download and read the script first (don't blindly trust shell scripts).
curl -fsSL https://maki.sh/install.sh -o install.sh
cat install.sh

# Then run.
chmod +x install.sh && sh install.sh
```

One-liner:

```sh
curl -fsSL https://maki.sh/install.sh | sh
```

Installs to `~/.local/bin`. Override with `MAKI_INSTALL_DIR`.

### Windows (PowerShell)

```powershell
# Download and read the script first (don't blindly trust remote scripts).
irm https://maki.sh/install.ps1 -OutFile install.ps1
Get-Content install.ps1

# Then run.
.\install.ps1
```

One-liner:

```powershell
irm https://maki.sh/install.ps1 | iex
```

### Windows (Git Bash)

```sh
curl -fsSL https://maki.sh/install.sh | sh
```

Both install to `%LOCALAPPDATA%\maki` and add it to your user PATH. Override with `MAKI_INSTALL_DIR` / `$env:MAKI_INSTALL_DIR`.

### Living on the edge (main branch)

```sh
cargo install --locked --git https://github.com/tontinton/maki.git maki
```

Building from source needs a C/C++ toolchain and cmake.

### With Nix

```sh
nix run github:tontinton/maki
```

Or download a pre-built binary from [GitHub Releases](https://github.com/tontinton/maki/releases/latest).

## Connect a provider

```bash
maki auth login              # interactive picker (OAuth or API key)
export ANTHROPIC_API_KEY=... # or just export a key
```

Anthropic, OpenAI, Google, Ollama, and friends all work; multiple keys in one var rotate on rate limits. Every env var and model catalog is in [Providers](/docs/providers/).

## First session

From a repo:

```bash
maki
```

Typing or pasting into the first prompt stops the start-screen animation. It stays still if you clear the prompt.

Type what you want done, press Enter, watch it work. Worth knowing on day one:

- **Permissions.** File edits inside the repo run freely. `bash` and web tools ask first: `y` allows once, `s` for the session, `a` for the project. Deny rules always win, and `/yolo` skips the prompts. Details in [Permissions](/docs/permissions/).
- **Plan mode.** `Tab` toggles it. The agent may only write the plan file. When a turn ends with a changed plan, you review it, and approving goes back to build mode. `Ctrl+T` reopens the review. On a path token `Tab` completes the file path instead. Details in [Context](/docs/context/#completing-a-path-with-tab).
- **Transcript.** `Alt+V` cycles the current chat through compact, minimal and full views. Compact keeps all agent messages visible and shows the two most recent steps per turn, counting tool calls and thinking together. Minimal folds all steps into a count. Full shows every step. Click a count to expand just that turn. The view does not change the context sent to the model.
- **Models.** `/model` switches mid-session.
- **Sessions.** `Ctrl+N` in `/sessions` starts a second session while the first keeps working, and `/sessions` jumps between them. `/new` replaces the current one. Tomorrow, `maki --continue` resumes where you left off.
- **Slow commands.** `Ctrl+B` moves a running build or subagent to the background and the agent carries on. See [Background Tasks](/docs/background-tasks/).
- **Your shell.** Prefix input with `!` to run a command yourself (`!cargo test`). `!!` hides command and output from the agent.
- **Escape hatch.** `Esc Esc` cancels a streaming response. When idle, it rewinds instead.
- **Help.** `Ctrl+H` lists every keybinding, or see [Keybindings](/docs/keybindings/).

## Voice shortcuts

`Ctrl+L` reads the latest completed answer in the current chat. Press it again to stop. The English voice is built in.

`Ctrl+I` starts English dictation. On first use, Maki downloads [Whisper tiny.en Q5](https://huggingface.co/ggerganov/whisper.cpp) (32 MB) to its cache. Press `Ctrl+I` again when the model is ready. Wait for **Recording**, speak, then press `Ctrl+I` to stop. Recording stops after 30 seconds. Review the text in the prompt and press `Enter` to send it. `Esc` discards the recording. Changing the draft, switching chats or losing terminal focus also cancels dictation.

If your terminal sends `Ctrl+I` as `Tab`, Maki switches modes instead of starting dictation. Use a terminal that distinguishes the two keys.

Both shortcuts run on the machine running Maki. Audio stays on that machine. Windows and macOS use the default audio devices. Linux needs `aplay` and `arecord` from `alsa-utils`.

## Default model (optional)

```lua
-- ~/.config/maki/init.lua
maki.setup({
    provider = {
        default_model = "anthropic/claude-sonnet-4-6",
    },
})
```

Without it, Maki remembers the last model you used.

## Teach it your project

Maki loads `AGENTS.md` (or `CLAUDE.md`, `.cursorrules`, and friends) from your repo automatically. Per-project settings live under `.maki/`:

```
.maki/
├── init.lua           # overrides global config
├── permissions.toml   # permission rules
├── mcp.toml           # MCP server config
├── commands/          # custom slash commands (.md files)
└── skills/            # project skills (each dir has a SKILL.md)
AGENTS.md              # always in context
AGENTS.local.md        # personal per-project instructions (gitignored)
```

A project `.maki` directory can run code, so Maki asks once per folder before
loading it. `AGENTS.md`, commands and skills load either way. See
[Folder Trust](/docs/folder-trust/).

Which instruction file wins, when subdirectory rules load, and how skills and memory fit together: [Context](/docs/context/). All settings: [Configuration](/docs/configuration/).
