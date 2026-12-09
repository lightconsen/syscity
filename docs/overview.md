# Syscity Overview

The long-form tour of Syscity: what it runs on, why it exists, how the
runtime is put together, and how to get it running in one command.

## Install in one command

```bash
# macOS / Linux
curl -sSL https://syscity.net/install.sh | bash
```

Then run `syscity setup`, then `syscity start`, and open
`http://127.0.0.1:18080`. To build from source instead, see
[build.md](build.md).

## Platforms

One agent runtime, every device you own. Syscity runs natively on **macOS**,
**Windows**, **Linux**, **iOS**, and **Android**.

| Platform | Agent experience |
|---|---|
| **macOS** | Full desktop automation — click/type, UI trees, screenshots, AppleScript, shell, browser, files |
| **Windows** | Desktop control, shell commands, file operations, browser automation, code execution |
| **Linux** | X11/Wayland desktop control, shell, files, browser, code execution |
| **iOS** | Chat, voice input, camera, location, notifications, Shortcuts/Siri |
| **Android** | Chat, voice input, camera, location, notifications, device tools |

Your agent runs **locally**: configuration, vector memory, knowledge bases, and
artifacts all stay on your device. Model inference goes to the LLM provider you
configure — or stays fully on-device with Ollama. Once you connect a chat
channel (Slack, WhatsApp, Telegram, Feishu, WeChat), that channel's messages
arrive from and go back through its platform, as they would in any client for
it.

### Mobile Apps

Take Syscity with you. The same agent runtime runs natively on **iOS** and
**Android** — chat, voice input, camera, location and notifications, all talking
to your local gateway. Android additionally exposes device tools (screenshots,
UI automation, input, app management, pairing); on iOS that surface is smaller —
device listing, screenshots and app management — because UI automation there
needs WebDriverAgent, which is not implemented yet.

| iOS | Android |
|---|---|
| <picture><source media="(prefers-color-scheme: light)" srcset="assets/mobile-ios-light.png" /><source media="(prefers-color-scheme: dark)" srcset="assets/mobile-ios-dark.png" /><img src="assets/mobile-ios-light.png" alt="Syscity on iOS" width="300" /></picture> | <picture><source media="(prefers-color-scheme: light)" srcset="assets/mobile-android-light.png" /><source media="(prefers-color-scheme: dark)" srcset="assets/mobile-android-dark.png" /><img src="assets/mobile-android-light.png" alt="Syscity on Android" width="300" /></picture> |

## Why Syscity?

Most "AI agents" today are either chatbots with function calling — they can
fetch data or send emails but can't *act* on your machine — or a cloud
computer-use service that drives a virtual desktop on someone else's server.
Syscity is neither.

**Syscity is a personal agent that runs on your own machine.** It controls your
desktop for real — clicking, typing, reading UI trees, taking screenshots — and
it runs inside a kernel fence, so it can act on your computer without being able
to wander off it.

- **Your machine, not a server** — The agent runtime is your computer's process.
  Your files, memory and knowledge bases never leave it. There is no service of
  ours in the middle; what leaves goes only where you point it — your model
  provider, the chat channel you connect, the MCP server you add. The engine
  sends no telemetry.
- **Bounded, and it says so** — Shell and code-execution packets run under an
  OS-level write fence (macOS Seatbelt, Linux Landlock, Windows AppContainer).
  Writes land only in the granted workspace; `.git` and `.syscity` are never
  writable even inside it. Every action carries a machine-readable effect —
  `Verified`, `Failed`, or `Unverifiable` — and a parse that fails is
  `Unverifiable`, never `Done`. Nothing is reported as done because the model
  said so.
- **Ask before acting** — Tool calls that touch something irreversible land in
  an approval queue. With no human reachable, the gate fails closed; it never
  runs ungated because nobody was there to ask.
- **Your desktop is the canvas** — Click buttons, type text, read UI trees, take
  screenshots. The agent acts on your computer, not just talks about it.
- **Your browser, automated** — Navigate, fill forms, capture network requests,
  debug console errors with sourcemaps. The agent debugs like a developer.
- **Your tools, connected** — MCP servers, shell commands, file operations,
  AppleScript. Bring your own ecosystem.
- **Multiple models, one agent** — Swap between OpenAI, Anthropic, DeepSeek,
  GLM, Ollama, or custom endpoints. Use the right model for each task.

**Native on macOS, Windows, Linux and Android.** Each platform exposes the same
action ladder — accessibility action, then a pixel click, then keyboard, then the
page protocol — over its own OS integration (UIAutomation on Windows, AX +
AppleScript on macOS, AT-SPI on Linux, an accessibility-tree device tool on
Android). iOS runs the same runtime for chat, voice, camera and device tools;
full touch automation there still needs WebDriverAgent and is not implemented
yet.

You don't need a new IDE, a cloud subscription, or a complex deployment. Just
`curl | bash` and start.

## What is an Agent System?

An agent system bridges language models with real computing environments:

| Capability | Description |
|---|---|
| Desktop Control | Click, type, scroll, keyboard shortcuts |
| System Automation | AppleScript / shell commands / services |
| Code Execution | Run Python, JavaScript, shell scripts safely |
| Browser Automation | Navigate, click, fill forms, scrape data |
| File Management | Create, edit, move, delete, patch files |
| Web Search | Search the internet for real-time information |

Syscity provides the **action layer**, **memory layer**, and **control plane**
that turn a language model into a capable software agent.

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│                      Interaction Layer                      │
│  Web UI · Desktop App · CLI · Telegram · Discord · Slack    │
└─────────────────────────────────────────────────────────────┘
                              │
┌─────────────────────────────────────────────────────────────┐
│                      Control Plane (Gateway)                │
│  Auth · Rate Limiting · WebSocket · ACP Protocol · Webhooks │
└─────────────────────────────────────────────────────────────┘
                              │
┌─────────────────────────────────────────────────────────────┐
│                      Agent Runtime                          │
│  LLM Routing · Tool Loop · Memory · Sub-Agents (ACP) · MCP  │
└─────────────────────────────────────────────────────────────┘
                              │
┌─────────────────────────────────────────────────────────────┐
│                      Physical Layer                         │
│  Screenshot · Desktop Control · Accessibility · AppleScript │
│  Shell · File System · Browser · Code Execution · Web Search│
└─────────────────────────────────────────────────────────────┘
```

## Action

- 🖥️ **Desktop Control** — Click, type, scroll, and send keyboard shortcuts (macOS)
- 🍎 **AppleScript** — Control macOS applications (Mail, Finder, Calendar, etc.)
- ⌨️ **Shell Commands** — Execute bash/zsh commands in a sandboxed environment
- 🐍 **Code Execution** — Run Python, JavaScript, or shell scripts safely
- 🌐 **Browser Automation** — Navigate, click, fill forms, and scrape data
- 📁 **File Operations** — Create, edit, move, delete, and patch files

## Cognition

- 🤖 **Multi-Provider LLM** — OpenAI, Anthropic, DeepSeek, Azure, Ollama, and custom endpoints
- 🔄 **Sub-Agents (ACP)** — Spawn and delegate to sub-agents via the Agent Control Protocol
- 🧠 **Vector Memory** — Long-term semantic memory with conversation history
- 🔌 **MCP Support** — Model Context Protocol servers for external tool integration
- ⚡ **WASM Plugins** — Extend capabilities with sandboxed WebAssembly plugins

## Quick Start

### Install

```bash
# macOS / Linux
curl -sSL https://syscity.net/install.sh | bash
```

See [build.md](build.md) to build from source.

### Configure

```bash
# Interactive setup wizard
syscity setup
```

Config is saved to `~/.syscity/syscity.toml`.

### Start

```bash
# Start the daemon (web UI + API + WebSocket)
syscity start

# Or run in the foreground
syscity start --foreground
```

Open `http://127.0.0.1:18080` for the Web UI.

### Agent in Action

Open the Web UI, or attach the terminal client:

```bash
# Interactive terminal UI (connects to the running daemon)
syscity tui
```

Then ask the agent something like *"Take a screenshot and tell me what's on
my screen"*. The agent can:

- Capture your screen
- Read the UI tree of frontmost windows
- Click buttons or type text
- Execute AppleScript to control apps
- Run shell commands and return results

See the [Getting Started guide](getting-started.md) for a full walkthrough.

## macOS Desktop Control (Best Experience)

On macOS, Syscity unlocks the full desktop automation stack:

| Tool | What it does |
|---|---|
| `macos_screenshot` | Capture full screen, window, or region |
| `macos_accessibility` | Read UI tree of any application |
| `macos_desktop_control` | Click, type, scroll, keyboard shortcuts |
| `applescript` | Control Mail, Calendar, Finder, Music, etc. |

Grant **Screen Recording** and **Accessibility** permissions in System Settings
for full capability.

Desktop control also works on **Windows** and **Linux** (X11/Wayland); macOS
offers the deepest integration.

## Configuration

```bash
# Set LLM provider and key
syscity config set providers.openai.api_key=sk-xxxxx
syscity config set model=gpt-4o

# Or use environment variables
export SYSCITY_API_KEY="your-api-key"
export SYSCITY_MODEL="gpt-4o"
```
