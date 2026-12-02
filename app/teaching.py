"""Desktop Agent Task Teaching System (Grok bot style).

Enables human operators to demonstrate tasks directly on the desktop VM viewer,
automatically compiles demonstrated workflows into structured Hermes skills,
and creates/dispatches Paperclip tasks to automate them autonomously.
"""

from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import time
import urllib.error
import urllib.request

import config

# Optional Paperclip hand-off for taught tasks; unset means lessons are only saved as skills.
DEFAULT_COMPANY = os.environ.get("DUET_PAPERCLIP_COMPANY", "")
DESKTOP_AGENT_ID = os.environ.get("DUET_PAPERCLIP_AGENT", "")
DEFAULT_PAPERCLIP_URL = os.environ.get("DUET_PAPERCLIP_URL", "")


def slugify(text: str) -> str:
    """Sanitize title into a clean skill slug."""
    text = text.lower().strip()
    text = re.sub(r"[^\w\s-]", "", text)
    text = re.sub(r"[\s_]+", "-", text)
    return text.strip("-")[:48] or "desktop-task"


class TeachingSession:
    def __init__(self, viewer_id: str, title: str, description: str):
        self.viewer_id = viewer_id
        self.title = title.strip() or "Untitled Desktop Task"
        self.description = description.strip() or "Demonstrated desktop workflow"
        self.slug = slugify(self.title)
        self.started_at = time.time()
        self.steps = []

    def record_step(self, step_data: dict) -> dict:
        step_type = step_data.get("type", "action")
        timestamp = time.time() - self.started_at
        step_index = len(self.steps) + 1

        step = {
            "step": step_index,
            "type": step_type,
            "timestamp_offset": round(timestamp, 2),
            "description": step_data.get("description", "").strip(),
        }

        if step_type in ("click", "double_click", "right_click"):
            step["x"] = int(step_data.get("x", 0))
            step["y"] = int(step_data.get("y", 0))
            step["button"] = step_data.get("button", "left")
            if not step["description"]:
                step["description"] = f"{step_type.replace('_', ' ').capitalize()} at coordinates ({step['x']}, {step['y']})"

        elif step_type == "key":
            step["key"] = str(step_data.get("key", ""))
            if not step["description"]:
                step["description"] = f"Key stroke: {step['key']}"

        elif step_type == "input":
            step["text"] = str(step_data.get("text", ""))
            if not step["description"]:
                step["description"] = f"Type text: \"{step['text']}\""

        elif step_type == "checkpoint":
            step["note"] = str(step_data.get("note", ""))
            if not step["description"]:
                step["description"] = f"Checkpoint: {step['note']}"

        self.steps.append(step)
        return step

    def to_markdown(self) -> str:
        """Generate standard Hermes SKILL.md specification from the demonstration."""
        created_iso = datetime.now(timezone.utc).isoformat()
        escaped_title = self.title.replace('"', '\\"')
        escaped_desc = self.description.replace('"', '\\"').replace("\n", " ")

        steps_content = []
        if not self.steps:
            steps_content.append("*(No discrete clicks/keys captured; follow general objective)*")
        else:
            for s in self.steps:
                stype = s.get("type", "action").upper()
                desc = s.get("description", "")
                details = []
                if "x" in s and "y" in s:
                    details.append(f"Coord: `({s['x']}, {s['y']})` [button: {s.get('button', 'left')}]")
                if "key" in s:
                    details.append(f"Key: `{s['key']}`")
                if "text" in s:
                    details.append(f"Input text: `{s['text']}`")
                if "note" in s:
                    details.append(f"Note: *{s['note']}*")
                detail_str = f" ({'; '.join(details)})" if details else ""
                steps_content.append(f"{s['step']}. **[{stype}]** {desc}{detail_str}")

        steps_rendered = "\n".join(steps_content)

        return f"""---
name: {self.slug}
description: "{escaped_title}: {escaped_desc}"
version: 1.0.0
author: Human Demonstration (Desktop Viewer)
license: Internal-Use
platforms: [linux]
metadata:
  hermes:
    tags: [desktop, taught-task, automation, demonstration]
    category: desktop-automation
    demonstrated_at: "{created_iso}"
---

# {self.title}

## Objective & Task Summary
{self.description}

This task was taught via live demonstration on the Ubuntu KVM desktop (`display :20`, 1280x800).

## Environment Prerequisites
- Target Display: `:20` (X11 desktop).
- Desktop Operator driver: `agent-hub-guest-cua` / `computer_use`.
- Available actions: `capture`, `click`, `type`, `key`.
- Note: Do NOT use `action='launch'`; click icons on the top panel or Applications menu instead.

## Demonstrated Step-by-Step Procedure
Follow these demonstrated steps to accomplish the task:

{steps_rendered}

## Autonomous Execution & Verification Directives
1. **Initial Screen Capture**: Call `computer_use(action='capture', app='screen', mode='vision')` to assess current state.
2. **Execute Steps**: Perform the actions demonstrated above using `click`, `type`, or `key`.
3. **Verify Each Transition**: After performing actions (e.g. clicking a link or button), capture the screen to ensure the application responded before executing subsequent steps.
4. **Human Lease Awareness**: If a human operator acquires the screen lease during your run, cease input immediately and wait for the lease to be handed back.
5. **Success Criteria**: Confirm that the final application state satisfies the objective: "{self.description}".
"""

    def save_skill(self, base_dirs=None) -> list:
        if base_dirs is None:
            base_dirs = [config.SKILLS_DIR]
        saved_paths = []
        content = self.to_markdown()

        for base in base_dirs:
            try:
                skill_dir = Path(base) / self.slug
                skill_dir.mkdir(parents=True, exist_ok=True)
                try:
                    skill_dir.chmod(0o755)
                except Exception:
                    pass
                skill_path = skill_dir / "SKILL.md"
                skill_path.write_text(content, encoding="utf-8")
                try:
                    skill_path.chmod(0o644)
                except Exception:
                    pass
                saved_paths.append(str(skill_path))
            except Exception as e:
                # Log or tolerate if one target cannot be written
                pass
        return saved_paths

    def create_paperclip_task(self, base_url=DEFAULT_PAPERCLIP_URL, cookie=None) -> dict:
        """Create a new Paperclip task assigned to the Ubuntu Desktop Operator."""
        if not cookie:
            # Try to load cookie from config locations
            for candidate in [
                Path.home() / ".config/agent-hub/paperclip-session.json",
                config.STATE_DIR / "paperclip-session.json",
            ]:
                if candidate.is_file():
                    try:
                        cookie = json.loads(candidate.read_text(encoding="utf-8")).get("cookie")
                        if cookie:
                            break
                    except Exception:
                        pass

        if not (base_url and DEFAULT_COMPANY and DESKTOP_AGENT_ID):
            raise RuntimeError("Paperclip is not configured (DUET_PAPERCLIP_URL/COMPANY/AGENT)")
        if not cookie:
            raise RuntimeError("No Paperclip session cookie found for task creation")

        summary_steps = []
        for s in self.steps[:12]:
            summary_steps.append(f"- Step {s['step']}: {s.get('description', '')}")
        steps_summary_text = "\n".join(summary_steps) if summary_steps else "- Follow taught workflow"

        issue_description = f"""Owner-demonstrated desktop task taught via the Desktop Viewer ("Teach a Task").

GOAL: {self.description}

TEACHING SPECIFICATION:
Learned skill identifier: learned/{self.slug}
Skill location: {config.SKILLS_DIR}/{self.slug}/SKILL.md

DEMONSTRATED WORKFLOW:
{steps_summary_text}

EXECUTION RULES:
1. TARGET DISPLAY: Execute on the Ubuntu Desktop VM guest at display `:20`.
2. TOOL USAGE: Use `computer_use` (action='capture', mode='vision', click, type, key). Never use action='launch'.
3. VERIFICATION: Verify each action using visual capture before moving to the next step.
4. LEASE RESPECT: If a human acquires the takeover lease, stop and wait for handback.
5. VERIFY GOAL: Confirm the goal is fully accomplished before marking the task complete.
"""

        payload = {
            "title": f"[Desktop Task] {self.title}",
            "description": issue_description,
            "assigneeAgentId": DESKTOP_AGENT_ID,
            "status": "todo",
            "priority": "medium",
        }

        url = f"{base_url.rstrip('/')}/api/companies/{DEFAULT_COMPANY}/issues"
        data_bytes = json.dumps(payload).encode("utf-8")
        req = urllib.request.Request(
            url,
            data=data_bytes,
            method="POST",
            headers={
                "Cookie": cookie,
                "Origin": base_url,
                "Content-Type": "application/json",
            },
        )

        with urllib.request.urlopen(req, timeout=30) as resp:
            return json.load(resp)
