# Inkling Duet

An AI agent with a desktop of its own. You give it a task in the chat; it works in Chrome and
Xfce inside an isolated Linux desktop while you watch live. Take over at any moment (to sign
in, pass a code, fix something), hand back, and it carries on. You can also teach it a task by
doing it once on screen.

```
 browser ── http://localhost:8815 ──► inkling-duet ── noVNC stream ──► desktop (Docker container or KVM VM)
                                          │                                  Xfce · Chrome · cua-driver
                                          └─► DuetAgent ── MCP ─────────────┘
                                                │  turn loop, takeover lease, checkpoints
                                                ├─ local     llama.cpp (Inkling-2-Mini, vision + tools)
                                                ├─ freebuff  DeepSeek V4.1 Flash through Freebuff  (duet-freebuff-bridge)
                                                ├─ agy       Gemini / Claude through Antigravity CLI (duet-agy-bridge)
                                                ├─ claude    Claude Code CLI on your Claude plan     (duet-claude-bridge)
                                                └─ jcode     J-Code lightweight harness              (duet-jcode-bridge)
```

![Inkling Duet: chat on the left, the agent's desktop on the right](docs/screenshots/chat-light.png)

<details>
<summary>Dark mode and usage</summary>

![Dark mode](docs/screenshots/chat-dark.png)
![Usage per brain in Setup](docs/screenshots/usage.png)

</details>

## What you can do

- **Chat with suggestions.** Tap-to-send chips under the chat follow what is happening: *Take over* when Duet needs you,
  *Done, hand back* while you hold control, *Stop* while it works, and two or three replies the brain suggests after it answers.
- **Background tasks.** Switch on **Background** (or use the Tasks tab) and Duet queues the job. Tasks run on the desktop
  one after another and move through *Queued → Working → Needs input / Ready for review / Failed*. Open one to see every step,
  answer it, try again, or check it off. The chat waits its turn while a task holds the desktop.
- **Remote coding sessions.** The **Code** tab starts Claude Code, Codex, Freebuff, opencode or Gemini CLI in a project folder on
  the host and shows its terminal live. Type to it, press keys (Enter, Esc, Ctrl-C, arrows, Shift-Tab), and answer its prompts with
  chips (numbered menus and y/n questions are detected). Sessions keep running when you close the page. Turn it on with
  `./install.sh --code`; only folders under `CODE_ROOTS` and the CLIs in `CODE_AGENTS` are allowed.
- **Focus mode.** For quizzes, forms and lists. Switch on **Focus** and the agent clears its memory after each
  item, keeping only your request and a one-line progress note per item, so long runs cost far fewer tokens.
- **Usage at a glance.** A line under the chat header shows the selected brain's usage: the Claude Plan's 5-hour
  and weekly limits as bars, turns sent today for the others, and a red *Limit hit* flag the moment a brain reports
  one. **Setup** lists every brain.
- **Light and dark.** The sun/moon button in the top bar cycles Auto, Light and Dark; Auto follows your system.
- Deep links: `/#tasks`, `/#code`.

## Install

### Windows 10 or 11 (Tiny11 works too)

1. Download this repository and unzip it.
2. Double-click `windows\install.cmd` and accept the admin prompt.

It turns on WSL2 (one restart the first time; setup resumes after you sign in), imports a private
Ubuntu 24.04 distro called `InklingDuet`, runs the Linux installer inside it, starts it at logon,
and puts an **Inkling Duet** link on your desktop that opens <http://localhost:8815>. Your other
WSL distros are not touched. Remove everything with `windows\install.ps1 -Uninstall`.

### Linux (Ubuntu or Debian)

```sh
git clone <this repo> inkling-duet && cd inkling-duet
./install.sh                       # Docker desktop + Freebuff brain
./install.sh --backend kvm         # the desktop as a KVM VM instead
./install.sh --brains freebuff,local,agy,claude,jcode
./install.sh --doctor              # check what is ready and what to fix
```

Then open <http://localhost:8815>. The first run asks you to sign in to Freebuff once
(`freebuff login`); after that it runs headless.

## Brains

Pick one in the chat's **Brain** menu. `DUET_BRAINS` in `~/.config/inkling-duet/duet.env` sets which appear.

| Brain | Needs | Notes |
|---|---|---|
| `freebuff` | a free Freebuff account | DeepSeek V4.1 Flash with vision, about 15 s a step. The bridge drives the Freebuff terminal app in a hidden tmux pane and selects the model from its `/model` picker (`FREEBUFF_MODEL`). Freebuff is ad-supported; its ads still render in that pane. |
| `local` | a GPU and llama.cpp | Inkling-2-Mini-Uncensored, fully offline. See [`inference/`](inference/README.md). |
| `agy` | the Antigravity CLI, signed in | Gemini 4 Hydrogen, Claude Sonnet 5.5, Claude Opus 5.5. |
| `claude` | the Claude Code CLI, signed in to a Claude plan | Runs `claude -p` turns through `duet-claude-bridge` on port 8819. |
| `jcode` | the `jcode` CLI on `PATH` | Runs `jcode run --json` turns through `duet-jcode-bridge` on port 8818. |

Every brain gets the same tools: screenshot, click, type, keys, scroll, open app/URL, wait,
run Python, checkpoint, and ask-the-human.

## Desktop backends

| | `docker` (default) | `kvm` |
|---|---|---|
| Isolation | container | full VM |
| Setup | ~2 GB image, built by `install.sh` | Ubuntu cloud image + cloud-init, 5–15 min |
| Works in WSL | yes, no Docker Desktop needed | only with nested virtualization |
| Files | `desktop/docker/` | `desktop/kvm/create-vm.sh` |

Both run the same `desktop/guest-setup.sh`: Xfce on display `:20`, served only on a private unix
socket (no network VNC port), Chrome, and cua-driver 0.21.0 checked against its release checksums.
The VM's SSH keys are generated per install; none are stored in this repository.

## Settings

`install.sh` writes `~/.config/inkling-duet/duet.env` from [`.env.example`](.env.example). Change it and run
`sudo systemctl restart inkling-duet`. Highlights:

- `DUET_BIND_HOST=127.0.0.1` needs no password. Any other address requires one: `./install.sh --set-password`.
- `DUET_PUBLIC_HOSTS` lists the `host:port` names the browser may use (add a LAN or Tailscale name).
- `DUET_TAILSCALE_HOST` / `DUET_TAILSCALE_OWNER` sign you in by Tailscale identity behind `tailscale serve`.

## Security model

- The viewer has a server-enforced lease: while you hold control the agent cannot act, and
  input from viewers who do not hold control is dropped at the RFB layer (`src/rfb_filter.rs`, `src/lease.rs`).
- Every POST needs a per-session CSRF token; origins and hosts are allow-listed.
- The desktop's display is reachable only through `docker exec` or the pinned-key SSH relay.
- Coding sessions run agent CLIs as your user. They are off unless `DUET_CODE_URL` is set, only start inside
  `CODE_ROOTS`, only run the commands in `CODE_AGENTS`, and only accept a fixed list of keys. Anyone who can sign in
  to the viewer can use them, so keep the viewer on localhost or behind a password or Tailscale.
- Inside the container Chrome runs with `--no-sandbox` because the container is the sandbox;
  use the `kvm` backend if you want Chrome's own sandbox too.

## Layout

```
src/                  Rust viewer server, agent loop, lease, teaching, and bridge binaries (`src/bin/`)
app/                  web UI (`static/`) and noVNC integrity manifest
desktop/              guest-setup.sh, docker/, kvm/create-vm.sh
inference/            llama.cpp preset for the local Inkling brain
windows/              install.cmd + install.ps1 (WSL2)
deploy/lamakina/      in-place update of an existing /opt/agent-hub install
install.sh            Linux / WSL installer, doctor, uninstall
graphify-out/         knowledge graph of this repository
```

## Troubleshooting

- `./install.sh --doctor` lists each part as ready or what to run.
- Logs: `sudo journalctl -u inkling-duet -f`, `sudo journalctl -u duet-freebuff-bridge -f`.
- Watch the Freebuff pane live: `tmux ls`, then `tmux attach -t fb-…` (detach with Ctrl-b d).
- Black screen: `docker logs inkling-duet-desktop` (or the VM's `/var/log/cloud-init-output.log`).
