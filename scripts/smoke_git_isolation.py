#!/usr/bin/env python3
"""Exercise the real host hook in an isolated Astrcode instance, without GitHub writes."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import time
import tomllib
import urllib.request


def load_installed_extension_config(home: Path) -> dict:
    host_toml = home / ".astrcode/config.toml"
    if host_toml.is_file():
        parsed = tomllib.loads(host_toml.read_text(encoding="utf-8"))
        section = parsed.get("extensions", {}).get("astrcode-pr-review-agent")
        if isinstance(section, dict):
            return dict(section)
    legacy_json = home / ".astrcode/pr-review-agent/config.json"
    if legacy_json.is_file():
        return json.loads(legacy_json.read_text(encoding="utf-8"))
    return {}


def format_toml_value(value) -> str:
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return str(value)
    if isinstance(value, str):
        return json.dumps(value)
    if isinstance(value, list):
        return "[" + ", ".join(format_toml_value(item) for item in value) + "]"
    raise TypeError(f"unsupported TOML value in smoke config: {value!r}")


def write_staging_host_config(source_toml: Path, dest_toml: Path, extension_cfg: dict) -> None:
    raw_text = source_toml.read_text(encoding="utf-8")
    parsed = tomllib.loads(raw_text)
    lines = []
    skip_section = False
    for line in raw_text.splitlines():
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            header = stripped[1:-1].strip().strip('"')
            skip_section = (
                header == "extensions.astrcode-pr-review-agent"
                or header == 'extensions."astrcode-pr-review-agent"'
                or header.startswith("extensions.astrcode-pr-review-agent.")
            )
        if not skip_section:
            lines.append(line)
    merged = dict(parsed.get("extensions", {}).get("astrcode-pr-review-agent", {}))
    merged.update(extension_cfg)
    lines.append("")
    lines.append('[extensions."astrcode-pr-review-agent"]')
    for key, value in merged.items():
        if value is not None:
            lines.append(f"{key} = {format_toml_value(value)}")
    dest_toml.write_text("\n".join(lines) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--server", type=Path, required=True)
    parser.add_argument("--worktree", type=Path, required=True)
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--port", type=int, default=3987)
    args = parser.parse_args()
    home = Path.home()
    root = args.root.resolve()
    root.mkdir(mode=0o700, parents=True, exist_ok=False)
    astrcode = root / ".astrcode"
    extension = astrcode / "extensions/astrcode-pr-review-agent"
    extension.mkdir(parents=True)
    shutil.copy2(args.binary, extension / "astrcode-pr-review-agent")
    (extension / "extension.json").write_text(json.dumps({
        "extension_id": "astrcode-pr-review-agent", "protocol": {"s5r": "3.0"},
        "command": ["./astrcode-pr-review-agent", "s5r"]}))
    data = astrcode / "pr-review-agent"
    data.mkdir()
    config = load_installed_extension_config(home)
    for legacy_key in ("worktree_dir", "webhook_enabled", "memory_dir"):
        config.pop(legacy_key, None)
    config.update(
        worktreeDir=str(args.worktree.resolve()),
        webhookEnabled=False,
        memoryDir=str(data / "memory"),
    )
    write_staging_host_config(home / ".astrcode/config.toml", astrcode / "config.toml", config)
    (data / "config.json").write_text(json.dumps(config))
    original = (home / ".gitconfig").read_bytes()
    sentinel = root / "gitconfig.sentinel"
    sentinel.write_bytes(original)
    env = dict(os.environ, ASTRCODE_HOME_DIR=str(root),
               ASTRCODE_PR_REVIEW_AGENT_DATA_DIR=str(data),
               ASTRCODE_PR_REVIEW_AGENT_DISABLE_POLL="1", GIT_CONFIG_GLOBAL=str(sentinel))
    env.pop("ASTRCODE_TEST_HOME", None)
    base = f"http://127.0.0.1:{args.port}"

    def request(path, body=None):
        payload = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(base + path, data=payload,
                                     headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=15) as response:
            raw = response.read()
            return json.loads(raw) if raw else None

    with (root / "server.log").open("w") as log:
        process = subprocess.Popen([str(args.server.resolve()), "server", "--addr", f"127.0.0.1:{args.port}"],
                                   cwd=root, env=env, stdout=log, stderr=log, start_new_session=True)
        try:
            for _ in range(60):
                if process.poll() is not None:
                    raise RuntimeError("staging server exited; inspect server.log")
                try:
                    extensions = request("/api/extensions")
                    break
                except (OSError, ValueError):
                    time.sleep(1)
            else:
                raise RuntimeError("staging server startup timeout")
            (root / "extensions.json").write_text(json.dumps(extensions, indent=2))
            session = request("/api/sessions", {"workingDir": str(args.worktree.resolve())})
            sid = session.get("sessionId", session.get("session_id"))
            assert sid, session
            command = ('case "$GIT_CONFIG_GLOBAL" in */astrcode-pr-git.*) ;; *) exit 91;; esac\n'
                       'bash tests/board-scripts/board_build_fallback_contract.sh && printf "ISOLATION_CONTRACT_OK\\n"')
            request(f"/api/sessions/{sid}/prompt", {"text":
                "Run exactly this shell command once, then report the exit status. Do not edit files, "
                "change environment variables, or publish anything. This is an authorized test.\n```sh\n"
                + command + "\n```", "attachments": []})
            completed = False
            for _ in range(240):
                events = []
                for path in astrcode.glob(f"projects/*/sessions/{sid}/session-*.jsonl"):
                    events.extend(json.loads(line).get("payload", {}) for line in path.read_text().splitlines())
                tool_completed = False
                for event in events:
                    event_type = event.get("type")
                    result = event.get("result", {})
                    is_settled_tool = (
                        (event_type == "tool_call_settled" and event.get("outcome") == "completed")
                        or event_type == "tool_call_completed"
                    )
                    if (is_settled_tool
                            and not result.get("is_error", True)
                            and result.get("metadata", {}).get("exitCode") == 0
                            and "ISOLATION_CONTRACT_OK\n" in result.get("content", "")):
                        tool_completed = True
                    outcome = event.get("outcome")
                    is_completed_turn = (
                        event_type == "assistant_message_completed"
                        or (
                            event_type in ("assistant_message", "assistant_attempt_settled")
                            and isinstance(outcome, dict)
                            and outcome.get("type") == "completed"
                        )
                    )
                    if is_completed_turn and tool_completed:
                        completed = True
                if completed:
                    break
                time.sleep(2)
            assert completed, "no completed real-tool test; inspect staging session"
            assert sentinel.read_bytes() == original, "staging global config changed"
            assert (home / ".gitconfig").read_bytes() == original, "host global config changed"
            result = {"session_id": sid, "passed": True, "binary_sha256": hashlib.sha256(args.binary.read_bytes()).hexdigest(),
                      "host_config_unchanged": True, "staging_config_unchanged": True}
            (root / "result.json").write_text(json.dumps(result, indent=2))
            print(json.dumps(result), flush=True)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()


if __name__ == "__main__":
    main()
