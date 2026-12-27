#!/usr/bin/env python3
"""Regression tests for scripts/lib/common.sh in isolated temp directories."""
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile

REPO = Path(__file__).resolve().parent.parent
COMMON = REPO / 'scripts' / 'lib' / 'common.sh'


def run_bash(script: str, env: dict | None = None, check: bool = True) -> subprocess.CompletedProcess:
    merged_env = {k: v for k, v in os.environ.items() if not k.startswith('MR_LI_')}
    if env:
        merged_env.update(env)
    return subprocess.run(
        ['/bin/bash', '-euo', 'pipefail', '-c', f'source "{COMMON}"\n{script}'],
        env=merged_env,
        text=True,
        capture_output=True,
        check=check,
    )


def test_mrli_root():
    res = run_bash('mrli_root')
    assert Path(res.stdout.strip()).resolve() == REPO.resolve(), res.stdout
    for rel in ['scripts/run.sh', 'scripts/lib/common.sh', 'scripts/plugins/jellyfin.sh']:
        res = run_bash(f'mrli_root "{REPO / rel}"')
        assert Path(res.stdout.strip()).resolve() == REPO.resolve(), (rel, res.stdout)


def test_mrli_init_path():
    res = run_bash('mrli_init_path "/tmp/fakehome"')
    parts = res.stdout.strip().split(':')
    for expected in [
        '/tmp/fakehome/.local/bin',
        '/tmp/fakehome/.opencode/bin',
        '/tmp/fakehome/.cargo/bin',
        '/opt/homebrew/bin',
        '/usr/local/bin',
        '/usr/bin',
        '/bin',
        '/usr/sbin',
        '/sbin',
    ]:
        assert expected in parts, f'missing {expected} in {parts}'


def test_mrli_read_env():
    with tempfile.TemporaryDirectory(prefix='mr-li-common-') as tmp:
        tmp_path = Path(tmp)
        env_file = tmp_path / '.env'
        pwn1 = tmp_path / 'pwn1'
        pwn2 = tmp_path / 'pwn2'
        env_file.write_text(
            '\n'.join([
                '# Full line comment',
                '   # Indented comment',
                '',
                'PLAIN=hello_world',
                '  SPACED =  trimmed_val  ',
                'export EXPORTED=from_export',
                'SINGLE=\'keep $dollar and #hash and =eq\'',
                'DOUBLE="escaped \\"quote\\" and \\$dollar and \\\\slash"',
                'WITH_EQ=http://127.0.0.1:8096/a?x=1&y=2',
                'WITH_INLINE=value_only # trailing comment',
                'DUP=first',
                'DUP=second',
                f'INJECT=$(touch "{pwn1}")',
                f'BACKTICK=`touch "{pwn2}"`',
                'EMPTY=',
            ]) + '\n'
        )

        cases = [
            ('PLAIN', 'def', 'hello_world'),
            ('SPACED', 'def', 'trimmed_val'),
            ('EXPORTED', 'def', 'from_export'),
            ('SINGLE', 'def', 'keep $dollar and #hash and =eq'),
            ('DOUBLE', 'def', 'escaped "quote" and $dollar and \\slash'),
            ('WITH_EQ', 'def', 'http://127.0.0.1:8096/a?x=1&y=2'),
            ('WITH_INLINE', 'def', 'value_only'),
            ('DUP', 'def', 'second'),
            ('INJECT', 'def', f'$(touch "{pwn1}")'),
            ('BACKTICK', 'def', f'`touch "{pwn2}"`'),
            ('EMPTY', 'fallback', 'fallback'),
            ('MISSING_KEY', 'fallback', 'fallback'),
        ]
        for key, default, expected in cases:
            res = run_bash(f'mrli_read_env "{key}" "{default}" "{env_file}"')
            actual = res.stdout.rstrip('\n')
            assert actual == expected, f'{key}: expected {expected!r}, got {actual!r}'

        assert not pwn1.exists(), 'Command injection via $() executed!'
        assert not pwn2.exists(), 'Command injection via backticks executed!'

        # Process env var takes precedence over .env
        res = run_bash(
            f'mrli_read_env "PLAIN" "def" "{env_file}"',
            env={'PLAIN': 'from_process_env'},
        )
        assert res.stdout.rstrip('\n') == 'from_process_env'


def test_mrli_abs_path_and_data_dir():
    res = run_bash('mrli_abs_path "/abs/path" "/base"')
    assert res.stdout.strip() == '/abs/path'
    res = run_bash('mrli_abs_path "rel/path" "/base"')
    assert res.stdout.strip() == '/base/rel/path'
    res = run_bash('mrli_abs_path "./rel/path" "/base/"')
    assert res.stdout.strip() == '/base/rel/path'
    res = run_bash('mrli_abs_path "." "/base/"')
    assert res.stdout.strip() == '/base'

    with tempfile.TemporaryDirectory(prefix='mr-li-datadir-') as tmp:
        root = Path(tmp)
        # Default .data
        res = run_bash(f'mrli_data_dir "{root}"')
        assert res.stdout.strip() == str(root / '.data')

        # Relative MR_LI_DATA_DIR in .env
        (root / '.env').write_text('MR_LI_DATA_DIR=custom/data\n')
        res = run_bash(f'mrli_data_dir "{root}"')
        assert res.stdout.strip() == str(root / 'custom/data')

        # Process env var overrides .env
        res = run_bash(f'mrli_data_dir "{root}"', env={'MR_LI_DATA_DIR': '/var/tmp/override-data'})
        assert res.stdout.strip() == '/var/tmp/override-data'


def test_sha256_and_clean_python_env_and_resolve_bin():
    with tempfile.TemporaryDirectory(prefix='mr-li-misc-') as tmp:
        root = Path(tmp)
        sample = root / 'sample.bin'
        payload = b'mr-li phase 1 test payload'
        sample.write_bytes(payload)
        digest = hashlib.sha256(payload).hexdigest()

        run_bash(f'mrli_sha256_verify "{sample}" "{digest}"')
        bad = run_bash(f'mrli_sha256_verify "{sample}" "0000"', check=False)
        assert bad.returncode != 0

        res = run_bash(
            'mrli_clean_python_env; printf "%s|%s|%s" "${__PYVENV_LAUNCHER__:-}" "${PYTHONHOME:-}" "${PYTHONPATH:-}"',
            env={'__PYVENV_LAUNCHER__': 'x', 'PYTHONHOME': 'y', 'PYTHONPATH': 'z'},
        )
        assert res.stdout == '||'

        # mrli_resolve_bin fallback order
        miss = run_bash(f'mrli_resolve_bin "{root}"', check=False)
        assert miss.returncode != 0
        rel_bin = root / 'target' / 'release' / 'mr-li'
        rel_bin.parent.mkdir(parents=True)
        rel_bin.write_text('#!/bin/sh\nexit 0\n')
        rel_bin.chmod(0o755)
        res = run_bash(f'mrli_resolve_bin "{root}"')
        assert res.stdout.strip() == str(rel_bin)

        pkg_bin = root / 'bin' / 'mr-li'
        pkg_bin.parent.mkdir(parents=True)
        pkg_bin.write_text('#!/bin/sh\nexit 0\n')
        pkg_bin.chmod(0o755)
        res = run_bash(f'mrli_resolve_bin "{root}"')
        assert res.stdout.strip() == str(pkg_bin)


def main():
    test_mrli_root()
    test_mrli_init_path()
    test_mrli_read_env()
    test_mrli_abs_path_and_data_dir()
    test_sha256_and_clean_python_env_and_resolve_bin()
    print('PASS: scripts/lib/common.sh regression tests passed')


if __name__ == '__main__':
    main()
