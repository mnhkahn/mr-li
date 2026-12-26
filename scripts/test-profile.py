#!/usr/bin/env python3
"""Regression tests for profiles/example, mrli.sh profile, common.sh mrli_profile_dir, and mount-downloads.sh."""
import json
import os
from pathlib import Path
import subprocess
import tempfile

REPO = Path(__file__).resolve().parent.parent
MRLI = REPO / 'scripts' / 'mrli.sh'
COMMON = REPO / 'scripts' / 'lib' / 'common.sh'
MOUNT_SCRIPT = REPO / 'scripts' / 'mount-downloads.sh'
EXAMPLE_DIR = REPO / 'profiles' / 'example'

FORBIDDEN_PERSONAL_STRINGS = [
    'cyeam',
    'cli_aa9b39cf2f789eef',
    'ChaodeMac-mini',
    'Bryce',
    'jia_ting_guan_li_yuan',
    '李老师',
]


def clean_env(extra: dict | None = None) -> dict:
    env = {k: v for k, v in os.environ.items() if not k.startswith('MR_LI_')}
    if extra:
        env.update(extra)
    return env


def test_example_profile_has_no_personal_data():
    expected_files = [
        EXAMPLE_DIR / 'profile.json',
        EXAMPLE_DIR / 'devices.json',
        EXAMPLE_DIR / 'schedules.json',
        EXAMPLE_DIR / 'prompts' / 'system.md',
        EXAMPLE_DIR / 'prompts' / 'welcome.md',
    ]
    for path in expected_files:
        assert path.is_file(), f'missing template file: {path}'

    for path in sorted(EXAMPLE_DIR.rglob('*')):
        if not path.is_file():
            continue
        content = path.read_text(encoding='utf-8')
        lower = content.lower()
        for token in FORBIDDEN_PERSONAL_STRINGS:
            assert token.lower() not in lower, (
                f'forbidden personal token {token!r} found in {path}'
            )


def test_mrli_profile_workflow():
    with tempfile.TemporaryDirectory(prefix='mr-li-profile-') as tmp:
        target = Path(tmp) / 'my-profile'
        env = clean_env({'MR_LI_ENV': str(Path(tmp) / '.env')})

        # 1. init
        r_init = subprocess.run(
            ['/bin/bash', str(MRLI), 'profile', 'init', str(target)],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert 'copied=5' in r_init.stdout, r_init.stdout
        assert (target / 'profile.json').is_file()
        assert (target / 'devices.json').is_file()
        assert (target / 'schedules.json').is_file()
        assert (target / 'prompts' / 'system.md').is_file()
        assert (target / 'prompts' / 'welcome.md').is_file()

        # 2. validate
        r_val = subprocess.run(
            ['/bin/bash', str(MRLI), 'profile', 'validate', str(target)],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert 'ok' in r_val.stdout.lower(), r_val.stdout

        # 3. show & path with MR_LI_PROFILE_DIR
        env_with_profile = clean_env({
            'MR_LI_ENV': str(Path(tmp) / '.env'),
            'MR_LI_PROFILE_DIR': str(target),
        })
        r_path = subprocess.run(
            ['/bin/bash', str(MRLI), 'profile', 'path'],
            env=env_with_profile,
            text=True,
            capture_output=True,
            check=True,
        )
        assert Path(r_path.stdout.strip()).resolve() == target.resolve(), r_path.stdout

        r_show = subprocess.run(
            ['/bin/bash', str(MRLI), 'profile', 'show'],
            env=env_with_profile,
            text=True,
            capture_output=True,
            check=True,
        )
        assert 'assistant_name: Home Assistant' in r_show.stdout, r_show.stdout
        assert 'schedules: 3' in r_show.stdout, r_show.stdout
        assert 'system.md' in r_show.stdout, r_show.stdout

        # 4. repeated init must not overwrite existing files
        sentinel = target / 'prompts' / 'system.md'
        sentinel.write_text('CUSTOM SENTINEL PROMPT\n', encoding='utf-8')
        r_reinit = subprocess.run(
            ['/bin/bash', str(MRLI), 'profile', 'init', str(target)],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert 'copied=0' in r_reinit.stdout and 'skipped=5' in r_reinit.stdout, r_reinit.stdout
        assert sentinel.read_text(encoding='utf-8') == 'CUSTOM SENTINEL PROMPT\n'

        # 5. --force overwrites existing files
        r_force = subprocess.run(
            ['/bin/bash', str(MRLI), 'profile', 'init', str(target), '--force'],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert 'copied=5' in r_force.stdout, r_force.stdout
        assert sentinel.read_text(encoding='utf-8') != 'CUSTOM SENTINEL PROMPT\n'

        # 6. validate catches invalid schedules action_type
        bad_schedules = [
            {
                'id': 'bad',
                'name': 'Bad',
                'cron': '0 9 * * *',
                'enabled': True,
                'action_type': 'invalid_type',
                'target': 'noop',
            }
        ]
        (target / 'schedules.json').write_text(json.dumps(bad_schedules), encoding='utf-8')
        r_bad = subprocess.run(
            ['/bin/bash', str(MRLI), 'profile', 'validate', str(target)],
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )
        assert r_bad.returncode != 0, 'expected validate to reject invalid action_type'
        assert 'action_type' in r_bad.stderr, r_bad.stderr


def test_common_mrli_profile_dir_precedence():
    with tempfile.TemporaryDirectory(prefix='mr-li-profdir-') as tmp:
        fake_root = Path(tmp) / 'repo'
        (fake_root / 'profiles' / 'local').mkdir(parents=True)
        env = clean_env({'MR_LI_ENV': str(fake_root / '.env')})

        def run_prof_dir(extra_env: dict | None = None) -> subprocess.CompletedProcess:
            merged = dict(env)
            if extra_env:
                merged.update(extra_env)
            return subprocess.run(
                [
                    '/bin/bash',
                    '-euo',
                    'pipefail',
                    '-c',
                    f'source "{COMMON}"\nmrli_profile_dir "{fake_root}"',
                ],
                env=merged,
                text=True,
                capture_output=True,
                check=False,
            )

        # Only profiles/local exists -> resolves to profiles/local
        r1 = run_prof_dir()
        assert r1.returncode == 0, r1.stderr
        assert Path(r1.stdout.strip()).resolve() == (fake_root / 'profiles' / 'local').resolve()

        # Creating profiles/personal takes precedence over profiles/local
        (fake_root / 'profiles' / 'personal').mkdir(parents=True)
        r2 = run_prof_dir()
        assert r2.returncode == 0, r2.stderr
        assert Path(r2.stdout.strip()).resolve() == (fake_root / 'profiles' / 'personal').resolve()

        # MR_LI_PROFILE_DIR takes highest precedence
        custom = Path(tmp) / 'custom-prof'
        custom.mkdir()
        r3 = run_prof_dir({'MR_LI_PROFILE_DIR': str(custom)})
        assert r3.returncode == 0, r3.stderr
        assert Path(r3.stdout.strip()).resolve() == custom.resolve()


def test_mount_downloads_clean_and_valid():
    src = MOUNT_SCRIPT.read_text(encoding='utf-8')
    assert 'ChaodeMac-mini.local' not in src, 'hardcoded ChaodeMac-mini.local still present'
    assert 'ChaodeMac-mini' not in src, 'hardcoded ChaodeMac-mini still present'
    assert 'Bryce' not in src, 'hardcoded Bryce still present'

    subprocess.run(['/bin/bash', '-n', str(MOUNT_SCRIPT)], check=True)

    with tempfile.TemporaryDirectory(prefix='mr-li-mount-') as tmp:
        env = clean_env({
            'MR_LI_ENV': str(Path(tmp) / '.env'),
            'MR_LI_PROFILE_DIR': str(Path(tmp) / 'nonexistent'),
        })
        res = subprocess.run(
            ['/bin/bash', str(MOUNT_SCRIPT), 'mount'],
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )
        assert res.returncode != 0, 'mount without host must fail'
        assert 'MR_LI_SMB_HOST' in res.stderr, res.stderr


def main():
    test_example_profile_has_no_personal_data()
    test_mrli_profile_workflow()
    test_common_mrli_profile_dir_precedence()
    test_mount_downloads_clean_and_valid()
    print('ALL PROFILE TESTS PASSED')


if __name__ == '__main__':
    main()
