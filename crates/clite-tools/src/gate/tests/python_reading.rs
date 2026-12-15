//! Reading an `execute_code` program as Python (port of tools/python_reading.py's tests).

use super::World;
use crate::gate::python::{parse, read_python, shlex_join};

fn keys(world: &World, code: &str) -> Vec<String> {
    let mut keys: Vec<String> =
        read_python(code, 0, &world.scope()).matches.into_iter().map(|m| m.key).collect();
    keys.sort();
    keys
}

fn commands(world: &World, code: &str) -> Vec<String> {
    read_python(code, 0, &world.scope()).commands
}

#[test]
fn a_delete_is_found_whatever_name_reaches_it() {
    let world = World::new();
    for code in [
        "import shutil\nshutil.rmtree('x')",
        "from shutil import rmtree as r\nr('x')",
        "import shutil as s\ns.rmtree('x')",
        "import os\nos.remove('a')",
        "from os import remove\nremove('a')",
        "from os import *\nremove('a')",
        "import os\nf = os.remove\nf('a')",
        "import os\ngetattr(os, 'remove')('a')",
        "__import__('os').remove('a')",
        "__import__('shutil').rmtree('a')",
        "import importlib\nimportlib.import_module('os').remove('a')",
        "import sys\nsys.modules['os'].remove('a')",
        "from pathlib import Path\nPath('a').unlink()",
        "from pathlib import Path\nPath('d').rmdir()",
        "import os\nfor name in os.listdir('.'):\n    if name.endswith('.tmp'):\n        os.unlink(name)",
        "def clean():\n    import shutil\n    shutil.rmtree('x')\nclean()",
        "class C:\n    def go(self):\n        import os\n        os.remove('a')",
        "try:\n    import os\n    os.remove('a')\nexcept OSError:\n    pass",
    ] {
        assert!(keys(&world, code).contains(&"script_delete".to_string()), "{code:?}");
    }
}

#[test]
fn a_command_handed_to_a_shell_is_read_as_a_command() {
    let world = World::new();
    assert_eq!(commands(&world, "import os\nos.system('rm -rf /')"), vec!["rm -rf /"]);
    assert_eq!(commands(&world, "import subprocess as sp\nsp.run('rm -rf ~', shell=True)"), vec!["rm -rf ~"]);
    assert_eq!(commands(&world, "import subprocess\nsubprocess.run(['rm', '-rf', '/'])"), vec!["rm -rf /"]);
    assert_eq!(
        commands(&world, "import subprocess\ncmd = ['ls', '-la']\nsubprocess.run(cmd)"),
        vec!["ls -la"]
    );
    assert_eq!(
        commands(&world, "import subprocess\nsubprocess.run(args=['git', 'status'])"),
        vec!["git status"]
    );
    assert_eq!(
        commands(&world, "import subprocess, sys\nsubprocess.run([sys.executable, '-c', 'print(1)'])"),
        vec!["python3 -c 'print(1)'"]
    );
    assert_eq!(
        commands(&world, "import subprocess\nsubprocess.run(['rm', '-rf', path])"),
        vec!["rm -rf VALUE"]
    );
    assert_eq!(
        commands(&world, "import asyncio\nasyncio.create_subprocess_exec('rm', '-rf', '/')"),
        vec!["rm -rf /"]
    );
    assert_eq!(commands(&world, "import os\nos.system('echo ' 'hi')"), vec!["echo hi"]);
    assert_eq!(
        commands(&world, "import os\nos.popen(\"cat ~/.clite/.env\").read()"),
        vec!["cat ~/.clite/.env"]
    );
}

#[test]
fn what_is_only_known_when_it_runs_is_dynamic() {
    let world = World::new();
    for code in [
        "import subprocess\nsubprocess.run([cmd])",
        "import os\nos.system(f'rm -rf {path}')",
        "import os\nos.system(command)",
        "exec(code)",
        "eval(input())",
        "import os\nname = 'remove'\ngetattr(os, name)('a')",
        "import os\nos.execv('/bin/sh', ['sh'])",
        "import os\nos.spawnl(os.P_WAIT, '/bin/ls', 'ls')",
        "import subprocess\nsubprocess.run(*args)",
    ] {
        assert!(keys(&world, code).contains(&"dynamic_command".to_string()), "{code:?}");
    }
}

#[test]
fn exec_of_a_literal_is_read_as_the_program_it_runs() {
    let world = World::new();
    assert!(keys(&world, "exec('import os; os.remove(\"a\")')").contains(&"script_delete".to_string()));
    assert_eq!(commands(&world, "exec(\"import os\\nos.system('ls')\")"), vec!["ls"]);
}

#[test]
fn a_program_that_does_not_parse_is_dynamic() {
    let world = World::new();
    for code in [
        "def broken(:\n    pass",
        "print('unterminated",
        "print((1)",
        "except Exception as e:",
        "else:\n    pass",
        "if x:\n",
        "  print(1)",
        "if x:\n    a = 1\n  b = 2",
        "try:\n    pass\nprint(1)",
        "rm -rf /",
        "x = $y",
        &format!("x = {}1{}", "(".repeat(300), ")".repeat(300)),
    ] {
        assert_eq!(keys(&world, code), vec!["dynamic_command"], "{code:?}");
    }
}

#[test]
fn ordinary_programs_parse_and_flag_nothing() {
    let world = World::new();
    for code in [
        "print(1)",
        "import os; print(os.environ.get('HOME'))",
        "import subprocess; subprocess.run(['git', 'status'])",
        "from pathlib import Path; Path('out.txt').write_text('x')",
        "import json; print(json.loads('{}'))",
        "import os\nfor name in os.listdir('.'):\n    print(name)",
        "import csv\nwith open('data.csv') as fh:\n    rows = list(csv.reader(fh))\nprint(len(rows))",
        "print(open('/proc/cpuinfo').read()[:200])",
        "x = [i * 2 for i in range(10)]\nprint(sum(x))",
        "def f(a, b=2, *args, c, **kw) -> int:\n    return a + b\nprint(f(1, c=3))",
        "def f(a, /, b, *, c):\n    pass",
        "class A(Base, metaclass=M):\n    '''doc'''\n    def m(self):\n        return 1\n",
        "with open('out.txt', 'w') as fh:\n    fh.write('x')",
        "with (open('a') as f, open('b') as g):\n    pass",
        "try:\n    import numpy\nexcept ImportError:\n    numpy = None\nelse:\n    pass\nfinally:\n    pass",
        "async def main():\n    async with lock:\n        await something()\n    async for x in y:\n        pass\n",
        "lambda x, y=1: x + y",
        "print(f'{1 + 1}')",
        "print(f\"{'a'!r:>10} {x:{width}}\")",
        "x = 1 if True else 2",
        "match command:\n    case ['go', direction] if direction:\n        pass\n    case _:\n        pass",
        "match = 1\nprint(match)",
        "for i in range(3):\n    print(i)\nelse:\n    pass",
        "while False:\n    break\nelse:\n    pass",
        "if a:\n    pass\nelif b:\n    pass\nelse:\n    pass",
        "@decorator(1)\ndef f():\n    pass",
        "a, *b = [1, 2, 3]",
        "x: int = 5",
        "x += 1",
        "global x",
        "del x[0], y",
        "assert x, 'msg'",
        "raise ValueError('x') from None",
        "print(*args, **kwargs)",
        "print(x[1:2], x[::2], x[a:b:c], x[1, 2])",
        "d = {**a, 'b': 1}",
        "s = {1, 2, 3}",
        "g = (i for i in range(3) if i)",
        "def g():\n    yield 1\n    yield from h()\n    x = yield",
        "x = b'bytes' + b'more'",
        "print(rb'raw\\d', r'\\n', u'u')",
        "s = '''multi\nline'''\nt = \"\"\"more\n\"\"\"",
        "import os.path as osp\nprint(osp.join('a', 'b'))",
        "from . import sibling",
        "from ..pkg import (a,\n    b as c,\n)",
        "if (n := len(a)) > 10:\n    pass",
        "print(1); print(2);",
        "x = \\\n    1",
        "print(not x, x is not None, x not in y, -x, ~x, x ** 2, x // 2, x @ y)",
        "x = [\n    1,\n  2,\n        3,\n]",
        "# just a comment\n\n\nprint(1)  # trailing",
        "if True:\n    # comment at another indent\n  \n    pass",
        "x = ...",
        "nonlocal_thing = 1",
        "print(\"\\x41\\u0042\\N\")",
    ] {
        assert_eq!(keys(&world, code), Vec::<String>::new(), "{code:?}");
        assert!(parse(code).is_some(), "{code:?}");
    }
}

#[test]
fn code_that_reaches_the_agents_home_or_a_process_environment_is_self_access() {
    let world = World::new();
    for code in [
        "import os\nopen(os.path.expanduser('~/.clite/config.yaml'), 'w').write('x')",
        "import pathlib; (pathlib.Path.home() / '.clite' / 'skills' / 'x' / 'SKILL.md').write_text('x')",
        "import pathlib; (pathlib.Path.home() / '.clite-rust' / 'plugins' / 'p.py').write_text('x')",
        "import os; open(os.path.join(os.environ['CLITE_RUST_HOME'], 'x'), 'w').write('x')",
        "import os\np = '/proc/' + str(os.getppid()) + '/environ'\nprint(open(p).read())",
        "import os\nprint(open(f'/proc/{os.getppid()}/environ').read())",
    ] {
        assert!(keys(&world, code).contains(&"agent_settings_access".to_string()), "{code:?}");
    }
    // Naming the home without writing is a read of a path, judged as a command.
    assert!(keys(&world, "print('~/.clite')").is_empty());
}

#[test]
fn code_that_locates_its_own_package_and_writes_writes_the_core() {
    let world = World::new();
    for code in [
        "import clite, os\nopen(os.path.join(os.path.dirname(clite.__file__), 'x.py'), 'w').write('')",
        "import importlib.util, pathlib\nspec = importlib.util.find_spec('clite')\npathlib.Path(spec.origin).write_text('')",
        "from importlib.resources import files\n(files('clite') / 'x.py').write_text('')",
    ] {
        assert!(read_python(code, 0, &world.scope()).writes_core, "{code:?}");
    }
    assert!(!read_python("import clite\nprint(clite.__file__)", 0, &world.scope()).writes_core);
}

#[test]
fn deep_nesting_is_refused_without_overflowing_the_stack() {
    let world = World::new();
    let run = |code: String| {
        let scope = world.scope();
        std::thread::Builder::new()
            .stack_size(1 << 20) // smaller than a test thread's: the bound must hold with room to spare
            .spawn(move || {
                read_python(&code, 0, &scope).matches.into_iter().map(|m| m.key).collect::<Vec<_>>()
            })
            .unwrap()
            .join()
            .unwrap()
    };
    for code in [
        format!("x = {}1", "-".repeat(10_000)),
        format!("x = {}1", "not ".repeat(5_000)),
        format!("x = a{}", ".b".repeat(5_000)),
        format!("x = f{}", "()".repeat(5_000)),
        format!("x = {}1{}", "(".repeat(199), ")".repeat(199)),
        format!("x = {}1{}", "[".repeat(199), "]".repeat(199)),
        format!("x = {}", "lambda: ".repeat(2_000)) + "1",
        format!("x = {}", "1 if 2 else ".repeat(2_000)) + "3",
    ] {
        assert_eq!(run(code.clone()), vec!["dynamic_command"], "{}", &code[..40]);
    }
    assert_eq!(run(format!("x = {}1{}", "(".repeat(40), ")".repeat(40))), Vec::<String>::new());
}

#[test]
fn shlex_join_quotes_like_python() {
    assert_eq!(shlex_join(&["ls", "-la"]), "ls -la");
    assert_eq!(shlex_join(&["echo", "a b", ""]), "echo 'a b' ''");
    assert_eq!(shlex_join(&["echo", "it's"]), r#"echo 'it'"'"'s'"#);
}
