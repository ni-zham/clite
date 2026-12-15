"""Collect command / program strings from C-lite's gate tests and record the Python gate's
verdicts on them, as a differential corpus for the Rust port."""
import importlib.util, inspect, json, os, sys, tempfile

FAKE_HOME = sys.argv[2]
os.environ["HOME"] = FAKE_HOME
os.environ.pop("CLITE_HOME", None)
REPO = sys.argv[1]
sys.path.insert(0, os.path.join(REPO, "src"))
sys.path.insert(0, REPO)

from clite.tools.command_patterns import detect_dangerous_command, detect_hardline
from clite.tools.self_access import detect_self_access, runs_core_changing_cli
from clite.tools.python_reading import read_python
from clite.tools.shell_reading import guard_parse_limits, CommandTooComplexError

FILES = [
    "tests/tools/test_approval.py", "tests/tools/test_gate_bypass_review.py", "tests/tools/test_gate_bypass.py",
    "tests/tools/test_core_bypass.py", "tests/tools/test_core_guard.py", "tests/test_pentest_regressions.py",
    "tests/tools/test_code.py", "tests/tools/test_terminal.py",
]

def strings_in(value, out, depth=0):
    if depth > 4:
        return
    if isinstance(value, str):
        if 2 <= len(value) <= 2000:
            out.add(value)
    elif isinstance(value, dict):
        for k, v in value.items():
            strings_in(k, out, depth + 1); strings_in(v, out, depth + 1)
    elif isinstance(value, (list, tuple, set, frozenset)):
        for v in value:
            strings_in(v, out, depth + 1)
    elif hasattr(value, "values") and hasattr(value, "id"):  # pytest.param
        strings_in(value.values, out, depth + 1)

found = set()
for rel in FILES:
    path = os.path.join(REPO, rel)
    if not os.path.exists(path):
        continue
    spec = importlib.util.spec_from_file_location("m_" + rel.replace("/", "_").replace(".", "_"), path)
    mod = importlib.util.module_from_spec(spec)
    try:
        spec.loader.exec_module(mod)
    except Exception as exc:
        print("skip", rel, exc, file=sys.stderr)
        continue
    for name, value in vars(mod).items():
        if name.startswith("__"):
            continue
        if isinstance(value, (list, tuple, set, frozenset, dict)):
            strings_in(value, found)
        objs = [value]
        if inspect.isclass(value):
            objs += [getattr(value, n) for n in dir(value) if n.startswith("test")]
        for obj in objs:
            for mark in getattr(obj, "pytestmark", []) or []:
                if mark.name == "parametrize" and len(mark.args) > 1:
                    strings_in(mark.args[1], found)

if len(sys.argv) > 3:
    found = set(json.load(open(sys.argv[3])))
CWD = "/tmp/gate-work"
cases = []
for text in sorted(found):
    entry = {"text": text}
    try:
        guard_parse_limits(text)
        entry["too_complex"] = False
    except CommandTooComplexError:
        entry["too_complex"] = True
    try:
        entry["dangerous"] = sorted({m.key for m in detect_dangerous_command(text)})
        entry["hardline"] = bool(detect_hardline(text, CWD))
        entry["core_cli"] = bool(runs_core_changing_cli(text))
        entry["self_access"] = detect_self_access(text, CWD) is not None
    except Exception as exc:
        entry["error"] = repr(exc)
    try:
        r = read_python(text)
        entry["py"] = {"keys": sorted({m.key for m in r.matches}), "commands": list(r.commands), "writes_core": bool(r.writes_core)}
    except Exception as exc:
        entry["py_error"] = repr(exc)
    cases.append(entry)
json.dump({"cwd": CWD, "home": FAKE_HOME, "repo": REPO, "cases": cases}, sys.stdout, indent=0, ensure_ascii=False)
print(len(cases), "cases", file=sys.stderr)
