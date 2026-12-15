import importlib.util, inspect, json, os, sys
os.environ["HOME"] = "/tmp/gate-fakehome"
sys.path.insert(0, "src"); sys.path.insert(0, ".")
out = {}
for rel in sys.argv[1:]:
    spec = importlib.util.spec_from_file_location("m", rel); mod = importlib.util.module_from_spec(spec); spec.loader.exec_module(mod)
    for name, obj in vars(mod).items():
        if not name.startswith("test"): continue
        for mark in getattr(obj, "pytestmark", []) or []:
            if mark.name == "parametrize":
                vals = mark.args[1]
                try: vals = [getattr(v, "values", v) for v in vals]
                except Exception: pass
                out.setdefault(f"{rel}::{name}", []).append({"names": mark.args[0], "values": json.loads(json.dumps(list(vals), default=str))})
json.dump(out, sys.stdout, indent=1, ensure_ascii=False)
