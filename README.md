# Inkling Dots

An AI agent with a desktop of its own. You give it a task in the chat; it works in Chrome and
Xfce inside an isolated Linux desktop while you watch live. Take over at any moment (to sign
in, pass a code, fix something), hand back, and it carries on. You can also teach it a task by
doing it once on screen.

```
 browser ── http://localhost:8815 ──► inkling-dots ── noVNC stream ──► desktop (Docker container or KVM VM)
                                          │                                  Xfce · Chrome · cua-driver
                                          └─► DuetAgent ── MCP ─────────────┘
                                                │  turn loop, takeover lease, checkpoints
                                                ├─ local     Strata (Inkling-2-Mini, vision + tools)
                                                ├─ freebuff  DeepSeek V4.1 Flash through Freebuff  (duet-freebuff-bridge)
                                                ├─ agy       Gemini / Claude through Antigravity CLI (duet-agy-bridge)
                                                ├─ claude    Claude Code CLI on your Claude plan     (duet-claude-bridge)
                                                ├─ jcode     J-Code lightweight harness              (duet-jcode-bridge)
                                                └─ free      OpenRouter, Gemini, Groq, GitHub Models, Mistral, NVIDIA,
                                                             FreeLLMAPI, OmniRoute, Ollama, or any OpenAI-style URL
```

![Inkling Dots: chat on the left, the agent's desktop on the right](docs/screenshots/chat-light.png)

<details>
<summary>Dark mode and usage</summary>

![Dark mode](docs/screenshots/chat-dark.png)
![Usage per brain in Setup](docs/screenshots/usage.png)

</details>

## Get it running for free (5 minutes)

You need one free API key. OpenRouter is the easiest; add more later so Dots has backups.

1. **Install.** Windows: double-click `windows\install.cmd`. Linux: `./install.sh`. (Details in [Install](#install).)
2. **Get a free key.** Sign up at [openrouter.ai](https://openrouter.ai/settings/keys) and create a key. No card needed.
3. **Paste it in.** Open the settings file:
   - Windows: open PowerShell, type `wsl -d InklingDots`, press Enter, then run `nano ~/.config/inkling-dots/duet.env`
   - Linux: `nano ~/.config/inkling-dots/duet.env`

   Add these two lines, then save (Ctrl-O, Enter, Ctrl-X):
   ```sh
   OPENROUTER_API_KEY=sk-or-paste-yours-here
   DUET_DEFAULT_BRAIN=free:auto
   ```
4. **Restart:** `sudo systemctl restart inkling-dots`
5. **Open** <http://localhost:8815>, pick **Free · auto-switch** in the Brain menu, and give Dots a task.

**Want more free options?** Add any of these keys the same way. Each one shows up in the Brain menu by
itself, and **Free · auto-switch** uses all of them: when one hits its daily limit, the next one answers.

| Key to add | Where to get it (free) | Default model |
|---|---|---|
| `OPENROUTER_API_KEY` | [openrouter.ai/settings/keys](https://openrouter.ai/settings/keys) | `openrouter/free` (picks a free model for you) |
| `GEMINI_API_KEY` | [aistudio.google.com/apikey](https://aistudio.google.com/apikey) | Gemini Flash, Gemini Flash Lite |
| `GROQ_API_KEY` | [console.groq.com/keys](https://console.groq.com/keys) | Llama 4 Scout |
| `GITHUB_MODELS_TOKEN` | [GitHub token](https://github.com/settings/personal-access-tokens) with *Models: read* | GPT-4.1 mini, GPT-4.1 |
| `MISTRAL_API_KEY` | [console.mistral.ai](https://console.mistral.ai/api-keys) (free *Experiment* plan) | Mistral Small |
| `NVIDIA_API_KEY` | [build.nvidia.com](https://build.nvidia.com/settings/api-keys) | Llama 4 Maverick |

The **Setup** tab lists every provider, shows which are on, and links to each sign-up page.
`./install.sh --doctor` lists them too.

### Free-model routers (one key, many providers)

These open-source projects run on your machine, pool the free tiers of many providers, and switch
between them for you. Set one up, then paste its key into `duet.env`:

- **[FreeLLMAPI](https://github.com/tashfeenahmed/freellmapi)**: `curl -fsSL https://freellmapi.co/install.sh | bash`, open
  <http://localhost:3001>, add your provider keys, copy the unified key from **Keys**, and set `FREELLMAPI_API_KEY=` to it.
- **[OmniRoute](https://github.com/diegosouzapw/OmniRoute)**: `npm install -g omniroute`, run `omniroute`, connect providers in its
  dashboard, create a key under **API Keys**, and set `OMNIROUTE_API_KEY=` to it.

Both use the model `auto`. They rely on free tiers you sign up for yourself, so read each provider's terms.

### Offline or anything else

- **Ollama** (free, runs on your PC): install [Ollama](https://ollama.com/download), run `ollama pull qwen3-vl:8b`, and add
  `ollama` to `DUET_BRAINS`, for example `DUET_BRAINS=freebuff,ollama`.
- **Any other OpenAI-style server** (LiteLLM, LM Studio, vLLM, another router): set `DUET_CUSTOM_URL` to its
  `.../v1/chat/completions` address, `DUET_CUSTOM_MODELS` to its model names, and `DUET_CUSTOM_API_KEY` if it needs one.
- **Change a provider's models:** `DUET_<NAME>_MODELS=model-a,model-b`, for example
  `DUET_OPENROUTER_MODELS=openrouter/free,qwen/qwen2.5-vl-72b-instruct:free`. Dots needs a model that can see
  images and call tools.

## What you can do

- **Chat with suggestions.** Tap-to-send chips under the chat follow what is happening: *Take over* when Duet needs you,
  *Done, hand back* while you hold control, *Stop* while it works, and two or three replies the brain suggests after it answers.
- **Background tasks.** Switch on **Background** (or use the Tasks tab) and Duet queues the job. Tasks run on the desktop
  one after another and move through *Queued → Working → Needs input / Ready for review / Failed*. Open one to see every step,
  answer it, try again, or check it off. The chat waits its turn while a task holds the desktop.
  Before a task is marked ready, a **work checker** looks at the request, the steps taken, the final answer and a fresh
  screenshot. If the job is not finished, it sends the task back once with the reason; if it is still not finished, the
  task waits for you under *Needs input*. It runs on the cheapest model of each free provider you have a key for (Gemini
  Flash Lite, GPT-4.1 mini, Llama 4 Scout, OpenRouter's free router, FreeLLMAPI...), so it never spends the task brain's
  usage; with no free provider set up the check is skipped. `DUET_CHECKER=same` checks with the task's own brain, `off`
  turns it off, and a model id picks one brain.
  A **loop guard** watches for the same action repeated with the same arguments *and* the
  same result: on the third time in eight actions it tells the brain to try something else,
  and on the fifth it stops the run and leaves it for you. Repetition that is working (the
  result changes between repeats, like scrolling through a list) is never punished.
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

The project was renamed from Inkling Duet. Running `./install.sh` on an existing install moves
`~/.config/inkling-duet` and `~/.local/share/inkling-duet` to the new `inkling-dots` names and replaces the old
`inkling-duet` service. On Windows the installer creates a new `InklingDots` distro; remove the old `InklingDuet` one
with `wsl --unregister InklingDuet` once you no longer need it. The `duet-*` bridge services and `DUET_*` settings keep their names.

### Windows 10 or 11 (Tiny11 works too)

1. Download this repository and unzip it.
2. Double-click `windows\install.cmd` and accept the admin prompt.

It turns on WSL2 (one restart the first time; setup resumes after you sign in), imports a private
Ubuntu 24.04 distro called `InklingDots`, runs the Linux installer inside it, starts it at logon,
and puts an **Inkling Dots** link on your desktop that opens <http://localhost:8815>. Your other
WSL distros are not touched. Remove everything with `windows\install.ps1 -Uninstall`.

### Linux (Ubuntu or Debian)

```sh
git clone <this repo> inkling-dots && cd inkling-dots
./install.sh                       # Docker desktop + Freebuff brain
./install.sh --backend kvm         # the desktop as a KVM VM instead
./install.sh --brains freebuff,local,agy,claude,jcode
./install.sh --doctor              # check what is ready and what to fix
```

Then open <http://localhost:8815>. The first run asks you to sign in to Freebuff once
(`freebuff login`); after that it runs headless.

## Brains

Pick one in the chat's **Brain** menu. `DUET_BRAINS` in `~/.config/inkling-dots/duet.env` sets which of the bridge brains appear;
the free cloud brains appear when their key is set.

| Brain | Needs | Notes |
|---|---|---|
| `freebuff` | a free Freebuff account | DeepSeek V4.1 Flash with vision, about 15 s a step. The bridge drives the Freebuff terminal app in a hidden tmux pane and selects the model from its `/model` picker (`FREEBUFF_MODEL`). Freebuff is ad-supported; its ads still render in that pane. |
| `local` | a GPU and Strata (installed and tuned for you) | Inkling-2-Mini-Uncensored, fully offline. See [`inference/`](inference/README.md). |
| `agy` | the Antigravity CLI, signed in | Gemini 4 Hydrogen, Claude Sonnet 5.5, Claude Opus 5.5. |
| `claude` | the Claude Code CLI, signed in to a Claude plan | Runs `claude -p` turns through `duet-claude-bridge` on port 8819. |
| `jcode` | the `jcode` CLI on `PATH` | Runs `jcode run --json` turns through `duet-jcode-bridge` on port 8818. |
| `free:auto` | at least one free key below | Tries your free providers in turn and moves to the next when one hits a limit or fails. |
| `openrouter`, `gemini`, `groq`, `github`, `mistral`, `nvidia` | that service's free API key in `duet.env` | Turn on by themselves once the key is set. See [Get it running for free](#get-it-running-for-free-5-minutes). |
| `freellmapi`, `omniroute` | the router running locally, and its key | One key in front of many free tiers; model `auto`. |
| `ollama`, `custom` | Ollama, or any OpenAI-style URL | `ollama` must be listed in `DUET_BRAINS`; `custom` turns on when `DUET_CUSTOM_URL` is set. |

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

## Multiple instances

Run several Dots side by side, each with its own desktop, chat history and port:

```sh
./install.sh --instance work              # picks a free port from 8900 up
./install.sh --instance research --port 8920
./install.sh --instances                  # list them with status
./install.sh --remove-instance work       # stop and remove (data is kept)
```

Each instance is a `inkling-dots-NAME` service with a `inkling-dots-desktop-NAME` container and data in
`~/.local/share/inkling-dots/instances/NAME`. It reads the shared `duet.env` (API keys, brains), then
`~/.config/inkling-dots/instances/NAME.env` on top, so you can give one instance its own settings there.
Brain bridges are shared. Running by hand works too: `DUET_INSTANCE=work target/release/inkling-dots`.

## Settings

`install.sh` writes `~/.config/inkling-dots/duet.env` from [`.env.example`](.env.example). Change it and run
`sudo systemctl restart inkling-dots`. Highlights:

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
src/providers.rs      free OpenAI-compatible brains (OpenRouter, Gemini, Groq, routers, Ollama, custom)
app/                  web UI (`static/`) and noVNC integrity manifest
desktop/              guest-setup.sh, docker/, kvm/create-vm.sh
inference/            Strata engine for the local brain, tuned to the machine
windows/              install.cmd + install.ps1 (WSL2)
deploy/lamakina/      in-place update of an existing /opt/agent-hub install
install.sh            Linux / WSL installer, doctor, uninstall
graphify-out/         knowledge graph of this repository
```

## Troubleshooting

- `./install.sh --doctor` lists each part as ready or what to run.
- A free brain says *rate limit* or *quota*: pick **Free · auto-switch** and add a second key so it has somewhere to go.
- A free brain errors about images or tools: that model can't see screenshots or call tools. Choose another with `DUET_<NAME>_MODELS`.
- Logs: `sudo journalctl -u inkling-dots -f`, `sudo journalctl -u duet-freebuff-bridge -f`.
- Watch the Freebuff pane live: `tmux ls`, then `tmux attach -t fb-…` (detach with Ctrl-b d).
- Black screen: `docker logs inkling-dots-desktop` (or the VM's `/var/log/cloud-init-output.log`).
