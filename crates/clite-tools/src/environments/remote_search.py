"""The ``search_files`` walk as a standalone program, run where the workspace lives.

A backend whose files sit on another machine (SSH) would otherwise answer one search with a
round trip per directory and several per file. Instead it sends this file's source to the
remote ``python3`` on stdin and gets the whole result back in one reply. The program mirrors
``file_tools._walk``, ``_grep`` and ``_find_files``: the same skipped directories, size and
line caps, binary rule, ordering, file-count cap and deadline, and Python's own ``re``, so a
pattern means the same thing on every backend. Reading permission and credential redaction
stay on the client, which filters what comes back. Where ``rg`` is installed it picks the
files worth reading (see the ripgrep section); the local search uses the same helpers.

It runs on whatever Python the remote host has, so it uses only the standard library and
nothing newer than Python 3.6, and writes to stdout instead of printing. Generic annotations are
quoted for the same reason: ``list[str]`` would be evaluated, and fail, before Python 3.9.
"""

import base64
import fnmatch
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
from collections.abc import Callable, Generator, Iterator
from typing import Any

RESULT_MARKER = "clite-remote-search-result:"

# Regex nodes whose outcome depends on text around the match (``^ $ \A \Z \b \B`` and
# lookarounds), and nodes that repeat (``* + ? {m,n}``).
_CONTEXT_OPS = ("AT", "ASSERT", "ASSERT_NOT")
_REPEAT_OPS = ("MAX_REPEAT", "MIN_REPEAT", "POSSESSIVE_REPEAT")


def _regex_tree(pattern: str, flags: int) -> Any:
    try:
        from re import _parser as parser  # type: ignore[attr-defined]
    except ImportError:  # Python before 3.11
        import sre_parse as parser
    return parser.parse(pattern, flags)


def _has_op(node: Any, names: "tuple[str, ...]") -> bool:
    if isinstance(node, tuple) and len(node) == 2 and str(node[0]) in names:
        return True
    items = getattr(node, "data", node)
    if isinstance(items, (list, tuple)):
        return any(_has_op(item, names) for item in items)
    return False


def whole_text_prefilter(pattern: str, flags: int = 0) -> bool:
    """Whether a file that ``pattern`` does not match as a whole can be skipped unread.

    The search tests each line, so one test over the whole text can stand in for a file's
    lines only when (a) every match inside a line is also a match inside the text, which holds
    unless the pattern looks at what surrounds the match, and (b) the test over the text costs
    no more than the lines did: without repetition a match has a bounded width, so the test is
    linear, while ``[^x]*y`` over a long text runs on to its end from every start.
    """
    try:
        tree = _regex_tree(pattern, flags)
    except Exception:  # noqa: BLE001 - any pattern the parser rejects simply gets no shortcut
        return False
    return not _has_op(tree, _CONTEXT_OPS + _REPEAT_OPS)


# ── ripgrep as a preselector ─────────────────────────────────────────────────────────────
#
# ripgrep reads a tree in parallel, many times faster than this walk, but its regex dialect is
# not Python's: ``.`` and ``[^x]`` do not match the bytes that Python decodes as U+FFFD, ``\w``
# and ``\s`` differ on some Unicode characters, and anchors see other line breaks than
# ``str.splitlines``. So ripgrep only names the files that may hold a match; the search then
# reads those files exactly as the walk would, and decides every match itself.
#
# For that, ripgrep gets a pattern built from Python's own parse of the user's pattern that
# matches *at least* every line the user's pattern matches. Constructs both engines read alike
# (literals, positive classes, alternation, groups, repetition, ``\d``) are kept as they are;
# any other construct is loosened into one that matches more: a character becomes 1 to 4
# arbitrary bytes (the bytes Python decodes into one character, U+FFFD included), and an
# anchor or lookaround becomes nothing. A loosened pattern is used only while it still names
# enough literal characters to rule files out; otherwise the walk runs as before.

_U_REPLACEMENT = 0xFFFD
# Python's IGNORECASE also pairs i and I with U+0130 and U+0131; ripgrep's -i does not.
_DOTTED_I = (0x130, 0x131)
# Any one byte but the line break, so a loosened character never reaches across lines.
_ANY_BYTE = "(?-u:[\\x00-\\x09\\x0B-\\xFF])"
_ANY_CHAR = _ANY_BYTE + "{1,4}"
_ANY_RUN = _ANY_BYTE + "*"
# A loosened pattern must still require this many literal characters to be worth a ripgrep
# pass; below it nearly every file is a candidate and the walk alone is cheaper.
_MIN_REQUIRED_LITERALS = 3


class _NotPortable(Exception):
    pass


class _Piece:
    """A ripgrep fragment, the fewest literal characters any match of it holds, and whether it
    was loosened."""

    def __init__(self, text: str, required: int, loosened: bool) -> None:
        self.text, self.required, self.loosened = text, required, loosened


_ANY_CHAR_PIECE = _Piece(_ANY_CHAR, 0, True)
_EMPTY_PIECE = _Piece("", 0, True)
_ANY_RUN_PIECE = _Piece(_ANY_RUN, 0, True)


def _rg_char(code: int) -> str:
    if code == _U_REPLACEMENT:
        raise _NotPortable
    return chr(code) if code < 128 and chr(code).isalnum() else "\\x{%X}" % code  # noqa: UP031 - braces in the format


def _rg_class_item(op: str, value: Any, ignore_case: bool) -> "list[str]":
    if op == "LITERAL":
        if ignore_case and value >= 128:
            raise _NotPortable
        extra = [_rg_char(code) for code in _DOTTED_I] if ignore_case and chr(value) in "iI" else []
        return [_rg_char(value), *extra]
    if op == "RANGE":
        low, high = value
        if (ignore_case and high >= 128) or low <= _U_REPLACEMENT <= high:
            raise _NotPortable
        covers_i = ignore_case and (low <= ord("i") <= high or low <= ord("I") <= high)
        return [_rg_char(low) + "-" + _rg_char(high)] + (
            [_rg_char(code) for code in _DOTTED_I] if covers_i else []
        )
    if op == "CATEGORY" and str(value) == "CATEGORY_DIGIT":
        return ["\\d"]
    raise _NotPortable


def _rg_char_class(op: str, value: Any, ignore_case: bool) -> _Piece:
    try:
        items = (
            _rg_class_item(op, value, ignore_case)
            if op == "LITERAL"
            else [item for o, v in value for item in _rg_class_item(str(o), v, ignore_case)]
        )
    except _NotPortable:
        return _ANY_CHAR_PIECE
    return _Piece(items[0] if len(items) == 1 and op == "LITERAL" else "[" + "".join(items) + "]", 1, False)


def _rg_group(body: Any, ignore_case: bool, outer_ignore_case: bool) -> _Piece:
    inner = _rg_sequence(body, ignore_case)
    switch = "" if ignore_case == outer_ignore_case else ("i" if ignore_case else "-i")
    return _Piece("(?" + switch + ":" + inner.text + ")", inner.required, inner.loosened)


def _rg_alternatives(branches: "list[Any]", ignore_case: bool, loosened: bool = False) -> _Piece:
    pieces = [_rg_sequence(branch, ignore_case) for branch in branches]
    return _Piece(
        "(?:" + "|".join(piece.text for piece in pieces) + ")",
        min(piece.required for piece in pieces),
        loosened or any(piece.loosened for piece in pieces),
    )


def _rg_node(op: str, value: Any, ignore_case: bool) -> _Piece:
    if op in ("LITERAL", "IN"):
        return _rg_char_class(op, value, ignore_case)
    if op == "CATEGORY":
        return _Piece("\\d", 1, False) if str(value) == "CATEGORY_DIGIT" else _ANY_CHAR_PIECE
    if op in ("ANY", "NOT_LITERAL"):
        return _ANY_CHAR_PIECE
    if op in ("AT", "ASSERT", "ASSERT_NOT", "FAILURE"):
        return _EMPTY_PIECE
    if op == "BRANCH":
        return _rg_alternatives(value[1], ignore_case)
    if op == "SUBPATTERN":
        add_flags, del_flags, body = value[-3], value[-2], value[-1]
        inner_ignore_case = (ignore_case or bool(add_flags & re.IGNORECASE)) and not del_flags & re.IGNORECASE
        return _rg_group(body, inner_ignore_case, ignore_case)
    if op == "ATOMIC_GROUP":
        return _rg_group(value, ignore_case, ignore_case)
    if op in ("MAX_REPEAT", "MIN_REPEAT", "POSSESSIVE_REPEAT"):
        low, high, body = value
        inner = _rg_sequence(body, ignore_case)
        upper = "" if str(high) == "MAXREPEAT" else str(high)
        return _Piece(
            "(?:" + inner.text + "){" + str(low) + "," + upper + "}", inner.required * low, inner.loosened
        )
    if op == "GROUPREF_EXISTS":  # (?(1)yes|no): either branch may run; a missing "no" matches nothing
        _, yes, no = value
        if no is None:
            return _Piece("(?:" + _rg_sequence(yes, ignore_case).text + ")?", 0, True)
        return _rg_alternatives([yes, no], ignore_case, loosened=True)
    return _ANY_RUN_PIECE  # a backreference, or anything newer: any run of bytes


def _rg_sequence(subpattern: Any, ignore_case: bool) -> _Piece:
    pieces = [_rg_node(str(op), value, ignore_case) for op, value in subpattern.data]
    return _Piece(
        "".join(piece.text for piece in pieces),
        sum(piece.required for piece in pieces),
        any(piece.loosened for piece in pieces),
    )


def ripgrep_pattern(pattern: str, flags: int = 0) -> "str | None":
    """A ripgrep pattern matching at least every line ``pattern`` matches, or ``None`` when no
    such pattern would rule out enough files to be worth running ripgrep."""
    try:
        tree = _regex_tree(pattern, flags)
    except Exception:  # noqa: BLE001 - a pattern the parser rejects gets no preselection
        return None
    state = getattr(tree, "state", None) or getattr(tree, "pattern", None)
    ignore_case = bool(getattr(state, "flags", flags) & re.IGNORECASE)
    piece = _rg_sequence(tree, ignore_case)
    if not piece.text or (piece.loosened and piece.required < _MIN_REQUIRED_LITERALS):
        return None
    return "(?i)" + piece.text if ignore_case else piece.text


def _ripgrep_scope(rg: str, request: "dict[str, Any]") -> "list[str]":
    """``rg`` over the same files the walk reads: hidden ones and ignored ones included,
    skipped directories left out, symlinks followed, as deep as the walk goes."""
    argv = [rg, "--no-config", "--null", "--no-messages", "--hidden", "--no-ignore", "--follow"]
    argv += ["--max-depth", str(request["max_depth"] + 1)]
    for name in request["skip_dirs"]:
        argv += ["--glob", "!" + name + "/"]
    return argv


def trusted_ripgrep(*untrusted_dirs: str) -> "str | None":
    """The ripgrep a search may run: the ``rg`` found on PATH, by its real location, only when
    that path is absolute and lies outside every directory in ``untrusted_dirs`` (the tree being
    searched, the working directory); ``None`` otherwise, and the walk runs instead.

    A search runs without the approval a command needs, so it must never run a program the
    workspace itself provides: an ``rg`` found through a relative PATH entry, or one inside the
    repository being searched.
    """
    rg = shutil.which("rg")
    if rg is None or not os.path.isabs(rg):
        return None
    real = os.path.realpath(rg)
    for directory in untrusted_dirs:
        if not directory:
            continue
        base = os.path.realpath(directory)
        if real == base or real.startswith(base.rstrip(os.sep) + os.sep):
            return None
    return real


def ripgrep_command(rg: str, rg_pattern: str, root: str, request: "dict[str, Any]") -> "list[str]":
    """``rg`` listing the files under ``root`` that hold ``rg_pattern``; binary and oversized
    files are left to the reader's own rules, and bytes are read as they are."""
    argv = _ripgrep_scope(rg, request) + ["--files-with-matches", "--text", "--encoding", "none"]
    return [*argv, "--max-filesize", str(request["max_file_bytes"]), "--regexp", rg_pattern, "--", root]


def ripgrep_list_command(rg: str, root: str, request: "dict[str, Any]") -> "list[str]":
    """``rg`` listing every file under ``root`` the walk would yield, without reading any."""
    return [*_ripgrep_scope(rg, request), "--files", "--", root]


def ripgrep_files(output: bytes, exit_code: int, root: str) -> "list[str] | None":
    """The files ripgrep named, relative to ``root`` and in the walk's order; ``None`` when it
    failed without naming any (exit 2 also reports unreadable files next to a good result)."""
    if exit_code == 1:
        return []
    if exit_code not in (0, 2) or (exit_code == 2 and not output):
        return None
    prefix = root.rstrip("/") + "/"
    # One decode of the whole listing, as os.fsdecode would decode each path.
    text = output.decode(sys.getfilesystemencoding(), sys.getfilesystemencodeerrors())
    relative = [path[len(prefix) :] for path in text.split("\0") if path.startswith(prefix)]
    return sorted(relative, key=walk_order)


def walk_order(relative: str) -> "tuple[str, ...]":
    """Sort key putting paths in the walk's order: a directory's files by name, then its
    subdirectories by name. Each part is marked "\\x00" for the file and "\\x01" for a
    directory, so the mark alone orders a file before a directory and the names decide the
    rest, as they would in a tuple of (kind, name) pairs, but cheaper to build and compare."""
    parts = relative.split("/")
    return tuple(["\x01" + part for part in parts[:-1]] + ["\x00" + parts[-1]])


# How long the walk runs alone before it may hand over to ripgrep's list. A pattern found in
# the first files is answered by the walk while ripgrep still reads the tree.
_WALK_HEAD_START_SECS = 0.005
# After the head start the search waits this long, once, for ripgrep to finish: it usually
# does within a fraction of it, and the walk competing for the CPU would only slow it down.
# A ripgrep still running then (a huge tree, or one stuck on a file that blocks) is left to
# finish while the walk goes on.
_RIPGREP_PATIENCE_SECS = 1.0


def walk_then_ripgrep(
    walk: "Iterator[str]",
    root: str,
    argv: "list[str]",
    join: "Callable[[str, str], str]",
) -> "Generator[str, None, None]":
    """The files to search, in the walk's order. ripgrep runs alongside from the start; the
    walk goes on through its head start, then the search continues from ripgrep's files that
    come after the last file walked, as soon as ripgrep is done.

    The search never depends on ripgrep finishing: it waits for it once, at most
    ``_RIPGREP_PATIENCE_SECS``, and when ripgrep is slower than that, fails, or is stuck on a
    file that blocks, the walk carries on. ripgrep is stopped when the caller stops early.
    """
    try:
        process = subprocess.Popen(  # noqa: S603 - a fixed ripgrep argv; the pattern is built from the parse
            argv, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL
        )
    except OSError:
        yield from walk
        return
    stdout = process.stdout
    assert stdout is not None  # Popen was asked for a pipe
    output: list[bytes] = []
    # Drained on its own thread, so ripgrep never stalls on a full pipe while the walk runs.
    reader = threading.Thread(target=lambda: output.append(stdout.read()), daemon=True)
    reader.start()
    try:
        head_start = time.monotonic() + _WALK_HEAD_START_SECS
        last = None
        waited = False
        for path in walk:
            yield path
            last = path
            if time.monotonic() <= head_start:
                continue
            if not waited:
                waited = True
                reader.join(_RIPGREP_PATIENCE_SECS)
            if not reader.is_alive():
                break
        else:
            return
        process.wait()
        prefix = root.rstrip("/") + "/"
        relative = ripgrep_files(b"".join(output), process.returncode, root)
        if relative is None or last is None or not last.startswith(prefix):
            yield from walk
            return
        for path in relative[_first_after(relative, walk_order(last[len(prefix) :])) :]:
            yield join(root, path)
    finally:
        if process.poll() is None:
            process.kill()
        reader.join()
        process.wait()
        stdout.close()


def _first_after(ordered: "list[str]", after: "tuple[str, ...]") -> int:
    """Index of the first path in walk-ordered ``ordered`` that comes after ``after``."""
    low, high = 0, len(ordered)
    while low < high:
        middle = (low + high) // 2
        if walk_order(ordered[middle]) > after:
            high = middle
        else:
            low = middle + 1
    return low


def name_matcher(pattern: str) -> "Callable[[str], bool]":
    """``fnmatch.fnmatch`` against ``pattern``, compiled once. On POSIX ``fnmatch`` is
    ``fnmatchcase`` over the translated pattern; elsewhere it also folds case and slashes."""
    if os.name != "posix":
        return lambda name: fnmatch.fnmatch(name, pattern)
    match = re.compile(fnmatch.translate(pattern)).match
    return lambda name: match(name) is not None


def _search_paths(request: "dict[str, Any]", flags: "int | None") -> "Generator[str, None, None]":
    """The files to read for a content search (``flags`` set) or to name-match for a file
    search (``flags`` None), with ripgrep's help where it is installed."""
    root = request["root"]
    walk = _walk(root, set(request["skip_dirs"]), request["max_depth"])
    rg = trusted_ripgrep(root, os.getcwd())
    if rg is None or not os.path.isdir(root):
        return walk
    if flags is None:
        argv = ripgrep_list_command(rg, root, request)
    else:
        rg_pattern = ripgrep_pattern(request["pattern"], flags)
        if rg_pattern is None:
            return walk
        argv = ripgrep_command(rg, rg_pattern, root, request)

    def join(parent: str, relative: str) -> str:
        return _join(parent, relative)  # ripgrep's relative paths hold no "." or ".." parts

    return walk_then_ripgrep(walk, root, argv, join)


def _join(parent: str, name: str) -> str:
    return parent.rstrip("/") + "/" + name if parent != "/" else "/" + name


def _walk(root: str, skip_dirs: "set[str]", max_depth: int) -> "Generator[str, None, None]":
    """Files under ``root``: files of a directory first, sorted by name, then its subdirectories."""
    if os.path.isfile(root):
        yield root
        return
    stack: list[tuple[str, int]] = [(root, 0)]
    while stack:
        directory, depth = stack.pop()
        try:
            entries = sorted(os.scandir(directory), key=lambda item: item.name)
        except OSError:
            continue
        subdirs: list[str] = []
        for entry in entries:
            try:
                is_dir = entry.is_dir()
                is_file = not is_dir and entry.is_file()
            except OSError:
                continue
            if is_dir:
                if entry.name not in skip_dirs and depth < max_depth:
                    subdirs.append(_join(directory, entry.name))
            elif is_file:
                yield _join(directory, entry.name)
        stack.extend((child, depth + 1) for child in reversed(subdirs))


def _text(path: str, max_bytes: int) -> "str | None":
    try:
        if os.path.getsize(path) > max_bytes:
            return None
        # Non-blocking, as LocalEnvironment.read_file: /proc/kmsg must not hang the search.
        flags = os.O_RDONLY | getattr(os, "O_NONBLOCK", 0)
        with os.fdopen(os.open(path, flags), "rb") as handle:
            raw = handle.read(max_bytes + 1)
    except OSError:
        return None
    if raw is None or b"\x00" in raw[:4096]:  # None: a non-blocking read with nothing to give
        return None
    return raw.decode("utf-8", errors="replace")


class _Stop(Exception):
    def __init__(self, note: str) -> None:
        super().__init__(note)
        self.note = note


class _Bounds:
    """The deadline and file-count cap, with the notes ``file_tools`` writes for them."""

    def __init__(self, request: "dict[str, Any]") -> None:
        self.deadline_secs: float = request["deadline_secs"]
        self.deadline = time.monotonic() + self.deadline_secs
        self.max_files: int = request["max_files"]
        self.scanned = 0

    def before_file(self) -> None:
        if self.scanned >= self.max_files:
            raise _Stop(f"search stopped after examining {self.scanned} files (file-count cap)")
        self.check_deadline()

    def check_deadline(self) -> None:
        if time.monotonic() > self.deadline:
            raise _Stop(f"search stopped after {self.deadline_secs}s deadline ({self.scanned} files scanned)")


def _relative(path: str, base: str) -> str:
    prefix = base.rstrip("/") + "/"
    return path[len(prefix) :] if path.startswith(prefix) else path  # noqa: FURB188 - removeprefix needs Python 3.9; this runs on the remote host's python3


def find_files(request: "dict[str, Any]") -> "dict[str, Any]":
    bounds = _Bounds(request)
    files: list[str] = []
    note = ""
    paths = _search_paths(request, None)
    matches = name_matcher(request["pattern"])
    try:
        for path in paths:
            bounds.before_file()
            bounds.scanned += 1
            name = path.rsplit("/", 1)[-1]
            if matches(name) or matches(_relative(path, request["base"])):
                files.append(path)
                if len(files) >= request["limit"]:
                    break
    except _Stop as stop:
        note = stop.note
    finally:
        paths.close()
    return {"files": files, "note": note}


def _grep_file(
    path: str,
    text: str,
    regex: "re.Pattern[str]",
    request: "dict[str, Any]",
    bounds: _Bounds,
    matches: "list[Any]",
) -> bool:
    """Append ``[path, line, text]`` for each matching line; True once ``limit`` is reached."""
    for number, line in enumerate(text.splitlines(), start=1):
        if number % request["line_check_interval"] == 0:
            bounds.check_deadline()
        if regex.search(line[: request["max_line_chars"]]):
            matches.append([path, number, line.strip()[:300]])
            if len(matches) >= request["limit"]:
                return True
    return False


def grep(request: "dict[str, Any]") -> "dict[str, Any]":
    flags = re.IGNORECASE if request["ignore_case"] else 0
    regex = re.compile(request["pattern"], flags)
    prefilter = whole_text_prefilter(request["pattern"], flags)
    bounds = _Bounds(request)
    file_glob = request["file_glob"]
    matches: list[Any] = []
    note = ""
    paths = _search_paths(request, flags)
    try:
        for path in paths:
            bounds.before_file()
            bounds.scanned += 1
            if file_glob and not fnmatch.fnmatch(path.rsplit("/", 1)[-1], file_glob):
                continue
            text = _text(path, request["max_file_bytes"])
            if text is None or (prefilter and not regex.search(text)):
                continue
            if _grep_file(path, text, regex, request, bounds, matches):
                break
    except _Stop as stop:
        note = stop.note
    finally:
        paths.close()
    return {"matches": matches, "note": note}


def main(argv: "list[str]") -> int:
    request = json.loads(base64.b64decode(argv[1]).decode("utf-8"))
    try:
        reply = find_files(request) if request["target"] == "files" else grep(request)
    except re.error as exc:
        reply = {"error": f"invalid regular expression: {exc}"}
    sys.stdout.write(RESULT_MARKER + json.dumps(reply) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
