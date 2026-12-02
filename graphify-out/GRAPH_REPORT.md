# Graph Report - inkling-duet  (2026-12-02)

## Corpus Check
- Corpus is ~14,978 words - fits in a single context window. You may not need a graph.

## Summary
- 317 nodes · 587 edges · 13 communities (10 shown, 3 thin omitted)
- Extraction: 93% EXTRACTED · 7% INFERRED · 0% AMBIGUOUS · INFERRED: 41 edges (avg confidence: 0.85)
- Token cost: 132,951 input · 0 output

## Community Hubs (Navigation)
- Takeover Lease
- Viewer UI Script
- Viewer Server and RFB Gate
- Environment Config
- Brain Bridges
- Duet Agent Loop
- Desktop Provisioning
- Viewer Login Auth
- Linux and WSL Installer
- Docker Compose Desktop
- Windows WSL Installer
- LaMakina Deploy
- Container Entrypoint

## God Nodes (most connected - your core abstractions)
1. `Lease` - 12 edges
2. `session()` - 12 edges
3. `install()` - 12 edges
4. `_transition()` - 10 edges
5. `call_bridge()` - 9 edges
6. `public_view()` - 9 edges
7. `_path()` - 9 edges
8. `_write()` - 9 edges
9. `release()` - 9 edges
10. `tmux()` - 9 edges

## Surprising Connections (you probably didn't know these)
- `Brain Select #duet-model` --implements--> `Brains (freebuff / local / agy)`  [INFERRED]
  app/static/index.html → README.md
- `Sign-in Page (Agent Desktop VM)` --conceptually_related_to--> `duet.env Settings (DUET_BIND_HOST, DUET_PUBLIC_HOSTS, DUET_TAILSCALE_*)`  [AMBIGUOUS]
  app/static/login.html → README.md
- `Login Form #login (username, password)` --conceptually_related_to--> `auth()`  [INFERRED]
  app/static/login.html → app/server.py
- `Desktop Stage #screen (1280x800)` --conceptually_related_to--> `display()`  [INFERRED]
  app/static/index.html → app/server.py
- `Desktop Control Bar (Take over / Hand back / Force hand back)` --implements--> `Takeover Lease`  [INFERRED]
  app/static/index.html → README.md

## Import Cycles
- None detected.

## Hyperedges (group relationships)
- **Interchangeable Agent Brains sharing one tool set** — readme_freebuff_brain, readme_local_brain, readme_agy_brain, readme_agent_tools, app_static_index_brain_select [EXTRACTED 1.00]
- **Human takeover / hand-back control flow** — readme_takeover_lease, app_lease, app_rfb_filter, app_static_index_control_bar [INFERRED 0.85]
- **Teach-by-demonstration flow** — readme_teach_by_demonstration, app_static_index_teach_modal, app_static_index_teaching_bar, app_static_index_success_modal, app_teaching [INFERRED 0.85]

## Communities (13 total, 3 thin omitted)

### Community 0 - "Takeover Lease"
Cohesion: 0.07
Nodes (28): get_hermes_home(), hermes_home_key(), secure_parent_dir(), acquire(), _m(), assert_agent_may_act(), get(), HumanHasControl (+20 more)

### Community 1 - "Viewer UI Script"
Cohesion: 0.05
Nodes (45): addNoteBtn, cancelTeachBtn, closeModalX, closeSuccessBtn, closeSuccessX, closeTeachModalBtn, connect(), control() (+37 more)

### Community 2 - "Viewer Server and RFB Gate"
Cohesion: 0.07
Nodes (23): RfbClientFilter, auth(), display(), duet_action(), duet_state(), embed(), ensure_duet_agent(), index() (+15 more)

### Community 3 - "Environment Config"
Cohesion: 0.08
Nodes (12): cua_command(), ensure_dirs(), _env(), guest_command(), _list(), Lesson Saved Modal (skill slug), Teach a Task Modal, Teaching Bar (step counter, milestone notes, Save lesson) (+4 more)

### Community 4 - "Brain Bridges"
Cohesion: 0.18
Nodes (18): _clean_env(), handle_health(), handle_turn(), main(), alive(), handle_health(), handle_reset(), handle_turn() (+10 more)

### Community 5 - "Duet Agent Loop"
Cohesion: 0.13
Nodes (18): call_bridge(), call_llm(), DuetState, execute_mcp_tool(), _extract_b64(), _format_msgs_for_agy(), _format_tools_for_agy(), handle_clear() (+10 more)

### Community 6 - "Desktop Provisioning"
Cohesion: 0.09
Nodes (18): DEBIAN_FRONTEND, install_all(), services(), guest-setup.sh script, xauth_cookie(), create-vm.sh script, Inkling-2-Mini-Uncensored (IQ3_S GGUF + mmproj), Local Brain Setup (OpenAI-compatible llama-server) (+10 more)

### Community 7 - "Viewer Login Auth"
Cohesion: 0.14
Nodes (4): AuthenticationError, _hash(), HubDesktopAuth, write_auth_file()

### Community 8 - "Linux and WSL Installer"
Cohesion: 0.26
Nodes (15): die(), doctor(), env_get(), env_set(), install(), is_wsl(), need_systemd(), say() (+7 more)

### Community 9 - "Docker Compose Desktop"
Cohesion: 0.13
Nodes (14): context, dockerfile, build, container_name, hostname, image, network_mode, restart (+6 more)

## Ambiguous Edges - Review These
- `duet.env Settings (DUET_BIND_HOST, DUET_PUBLIC_HOSTS, DUET_TAILSCALE_*)` → `Sign-in Page (Agent Desktop VM)`  [AMBIGUOUS]
  app/static/login.html · relation: conceptually_related_to

## Knowledge Gaps
- **5 isolated node(s):** `DEBIAN_FRONTEND`, `Windows WSL2 Installer (InklingDuet distro)`, `install.sh --doctor`, `aiohttp>=3.9,<4`, `Lesson Saved Modal (skill slug)`
  These have ≤1 connection - possible missing edges or undocumented components. (Counts symbols only; 122 node(s) total have ≤1 connection when file, concept and rationale nodes are included.)
- **3 thin communities (<3 nodes) omitted from report** — run `graphify query` to explore isolated nodes.

## Suggested Questions
_Questions this graph is uniquely positioned to answer:_

- **Why does `Inkling Duet Viewer Page (index.html)` connect `Environment Config` to `Takeover Lease`, `Viewer UI Script`, `Viewer Server and RFB Gate`?**
  _High betweenness centrality (0.257) - this node is a cross-community bridge._
- **What connects `DEBIAN_FRONTEND`, `Windows WSL2 Installer (InklingDuet distro)`, `install.sh --doctor` to the rest of the system?**
  _5 weakly-connected nodes found - possible documentation gaps or missing edges._
- **Should `Takeover Lease` be split into smaller, more focused modules?**
  _Cohesion score 0.06688311688311688 - nodes in this community are weakly interconnected._
- **Why does `Takeover Lease` connect `Desktop Provisioning` to `Takeover Lease`?**
  _High betweenness centrality (0.158) - this node is a cross-community bridge._
- **Should `Viewer UI Script` be split into smaller, more focused modules?**
  _Cohesion score 0.05365402405180388 - nodes in this community are weakly interconnected._
- **Should `Viewer Server and RFB Gate` be split into smaller, more focused modules?**
  _Cohesion score 0.0728744939271255 - nodes in this community are weakly interconnected._

### Low-confidence Hints
_AMBIGUOUS edges — the extractor was unsure. Verify before acting on these._

- **What is the exact relationship between `duet.env Settings (DUET_BIND_HOST, DUET_PUBLIC_HOSTS, DUET_TAILSCALE_*)` and `Sign-in Page (Agent Desktop VM)`?**
  _Edge tagged AMBIGUOUS (relation: conceptually_related_to) - confidence is low._