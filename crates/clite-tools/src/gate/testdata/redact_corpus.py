"""Write redact_corpus.json: texts and what Python's redact makes of them (no registered values)."""
import json, os, sys, random, base64
sys.path.insert(0, "tests/core")
from clite.core import redact as R
from test_redact import _samples, _SHAPES
cases = []
for index in range(len(_SHAPES)):
    for text in _samples(index, 600):
        cases.append(text)
rnd = random.Random(7)
extra = [
    "-----BEGIN RSA PRIVATE KEY-----\nMIIEow\n-----END RSA PRIVATE KEY-----",
    "a -----BEGIN OPENSSH PRIVATE KEY-----\nx\ny\n-----END OPENSSH PRIVATE KEY----- b -----BEGIN EC PRIVATE KEY-----\nz\n-----END EC PRIVATE KEY-----",
    "AKIA" + "A" * 16, "AKIA" + "A" * 17, "token ghp_" + "a" * 36, "xoxb-12345-abcdef", "AIza" + "x" * 35,
    "plain text with nothing", "", "sk-short", "Bearer short", "bearer\t" + "a" * 16,
]
cases.extend(extra)
out = [{"text": t, "redacted": R.redact(t)} for t in cases]
json.dump(out, open(sys.argv[1], "w"), ensure_ascii=False, indent=0)
print(len(out), sum(o["text"] != o["redacted"] for o in out))
