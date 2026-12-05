#!/usr/bin/env python3

# Usage: ./{agent_name}.py <agent-func> <agent-data>

import os
import re
import inspect
import json
import sys
import importlib.util
from pathlib import Path

# cwd-venv-begin
def _ensure_cwd_venv():
    cwd = Path.cwd()
    venv_dir = cwd / ".venv"
    if not venv_dir.is_dir():
        return

    py = venv_dir / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    if not py.exists():
        return

    if Path(sys.prefix).resolve() == venv_dir.resolve():
        return

    os.execv(str(py), [str(py)] + sys.argv)

_ensure_cwd_venv()
# cwd-venv-end


def resolve_dir(env_name, default_path):
    """Resolve a directory at run time.

    Prefer the override env var when set, otherwise fall back to the default
    path derived from this script's own location, so the shim keeps working
    when the config dir moves or is shared across environments with different
    home directories.
    """
    value = os.environ.get(env_name)
    if value:
        return value
    return os.path.normpath(default_path)


def main():
    (agent_func, raw_data) = parse_argv()
    agent_data = parse_raw_data(raw_data)

    self_dir = os.path.dirname(os.path.abspath(__file__))
    agent_dir = os.path.normpath(os.path.join(self_dir, ".."))
    root_dir = resolve_dir("{root_dir_env}", os.path.join(self_dir, "{root_dir_rel}"))
    setup_env(root_dir, agent_dir, agent_func, raw_data)

    agent_tools_path = os.path.join(agent_dir, "tools.py")
    run(agent_tools_path, agent_func, agent_data)


def parse_raw_data(data):
    if not data:
        raise ValueError("No JSON data")

    try:
        return json.loads(data)
    except Exception:
        raise ValueError("Invalid JSON data")


def parse_argv():
    agent_func = sys.argv[1]

    tool_data_file = os.environ.get("LLM_TOOL_DATA_FILE")
    if tool_data_file and os.path.isfile(tool_data_file):
        with open(tool_data_file, "r", encoding="utf-8") as f:
            agent_data = f.read()
    else:
        agent_data = sys.argv[2]

    if (not agent_data) or (not agent_func):
        print("Usage: ./{agent_name}.py <agent-func> <agent-data>", file=sys.stderr)
        sys.exit(1)   

    return agent_func, agent_data


def setup_env(root_dir, agent_dir, agent_func, raw_data):
    load_env(os.path.join(root_dir, ".env"))
    os.environ["LLM_ROOT_DIR"] = root_dir
    os.environ["LLM_AGENT_NAME"] = "{agent_name}"
    os.environ["LLM_AGENT_FUNC"] = agent_func
    os.environ["LLM_AGENT_ROOT_DIR"] = agent_dir
    os.environ["LLM_AGENT_CACHE_DIR"] = os.path.join(root_dir, "cache", "{agent_name}")
    os.environ["LLM_AGENT_RAW_JSON"] = raw_data


def load_env(file_path):
    try:
        with open(file_path, "r") as f:
            lines = f.readlines()
    except:
        return

    env_vars = {}

    for line in lines:
        line = line.strip()
        if line.startswith("#") or not line:
            continue

        key, *value_parts = line.split("=")
        env_name = key.strip()

        if env_name not in os.environ:
            env_value = "=".join(value_parts).strip()
            if (env_value.startswith('"') and env_value.endswith('"')) or (env_value.startswith("'") and env_value.endswith("'")):
                env_value = env_value[1:-1]
            env_vars[env_name] = env_value

    os.environ.update(env_vars)


def run(agent_path, agent_func, agent_data):
    spec = importlib.util.spec_from_file_location(
        os.path.basename(agent_path), agent_path
    )
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)

    fn = getattr(mod, agent_func, None)
    if not callable(fn):
        raise Exception(f"Not module function '{agent_func}' at '{agent_path}'")

    try:
        signature = inspect.signature(fn)
    except ValueError:
        # Some callables carry no signature; the call itself reports bad arguments.
        signature = None
    if signature is not None:
        try:
            signature.bind(**agent_data)
        except TypeError as exc:
            return_to_llm({"tool_call_error": f"invalid arguments for {agent_func}: {exc}"})
            dump_result('{agent_name}' + f':{agent_func}')
            return

    value = fn(**agent_data)
    return_to_llm(value)
    dump_result('{agent_name}' + f':{agent_func}')


def return_to_llm(value):
    if value is None:
        return

    if "LLM_OUTPUT" in os.environ:
        writer = open(os.environ["LLM_OUTPUT"], "w")
    else:
        writer = sys.stdout

    value_type = type(value).__name__
    if value_type in ("str", "int", "float", "bool"):
        writer.write(str(value))
    elif value_type == "dict" or value_type == "list":
        value_str = json.dumps(value, indent=2)
        assert value == json.loads(value_str)
        writer.write(value_str)


def dump_result(name):
    if (not os.getenv("LLM_DUMP_RESULTS")) or (not os.getenv("LLM_OUTPUT")) or (not os.isatty(1)):
        return

    show_result = False
    try:
        if re.search(rf'\b({os.environ["LLM_DUMP_RESULTS"]})\b', name):
            show_result = True
    except:
        pass

    if not show_result:
        return

    try:
        with open(os.environ["LLM_OUTPUT"], "r", encoding="utf-8") as f:
            data = f.read()
    except:
        return

    print(f"\x1b[2m----------------------\n{data}\n----------------------\x1b[0m")


if __name__ == "__main__":
    main()