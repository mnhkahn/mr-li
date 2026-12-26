#!/usr/bin/env python3
"""Isolated regression tests for service.sh, boot-start.sh, and mrli.sh."""
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import tempfile

REPO = Path(__file__).resolve().parent.parent


def clean_env(extra: dict | None = None) -> dict:
    env = {k: v for k, v in os.environ.items() if not k.startswith('MR_LI_')}
    if extra:
        env.update(extra)
    return env


def test_service_render():
    for mode in ('user', 'system'):
        for jf_enabled, expected_names in [
            ('false', ['opencode', 'bridge', 'watchdog']),
            ('true', ['opencode', 'bridge', 'watchdog', 'jellyfin']),
        ]:
            env = clean_env({'MR_LI_JELLYFIN_ENABLED': jf_enabled})
            res = subprocess.run(
                ['/bin/bash', str(REPO / 'scripts' / 'service.sh'), 'render', mode],
                env=env,
                text=True,
                capture_output=True,
                check=True,
            )
            rendered_dir = None
            for line in res.stdout.splitlines():
                if line.startswith('Rendered only (not installed): '):
                    rendered_dir = Path(line.split(': ', 1)[1].strip())
            assert rendered_dir is not None and rendered_dir.is_dir(), res.stdout
            try:
                plists = sorted(p.name for p in rendered_dir.glob('*.plist'))
                expected_files = sorted(f'com.cyeam.mr-li.{n}.plist' for n in expected_names)
                assert plists == expected_files, (mode, jf_enabled, plists, expected_files)

                for name in expected_names:
                    p = rendered_dir / f'com.cyeam.mr-li.{name}.plist'
                    subprocess.run(['/usr/bin/plutil', '-lint', str(p)], check=True, capture_output=True)
                    data = plistlib.loads(p.read_bytes())
                    assert data['Label'] == f'com.cyeam.mr-li.{name}'
                    path_var = data['EnvironmentVariables']['PATH']
                    assert '.opencode/bin' in path_var, path_var
                    assert '.cargo/bin' in path_var, path_var
                    if mode == 'system' and name != 'watchdog':
                        assert 'UserName' in data
                    if name == 'jellyfin':
                        assert data['ProcessType'] == 'Standard'
                        assert data['ProgramArguments'][-1] == 'run'
            finally:
                shutil.rmtree(rendered_dir, ignore_errors=True)


def make_isolated_repo(root: Path):
    (root / 'scripts' / 'lib').mkdir(parents=True)
    (root / 'scripts' / 'plugins').mkdir(parents=True)
    (root / 'bin').mkdir(parents=True)
    (root / 'logs').mkdir(parents=True)

    for rel in [
        'scripts/lib/common.sh',
        'scripts/lib/launchd.sh',
        'scripts/run.sh',
        'scripts/service.sh',
        'scripts/boot-start.sh',
        'scripts/mrli.sh',
        'scripts/jellyfin.sh',
        'scripts/plugins/jellyfin.sh',
        'scripts/plugins/pose.sh',
        'scripts/plugins/voice.sh',
        'scripts/plugins/camera.sh',
        'scripts/plugins/local-router.sh',
    ]:
        src = REPO / rel
        dst = root / rel
        shutil.copy2(src, dst)

    fake_bin = root / 'bin' / 'mr-li'
    fake_bin.write_text(
        '#!/bin/bash\n'
        'printf "mr-li %s\\n" "$*" >> "${MR_LI_BIN_TRACE:-/dev/null}"\n'
        'exit 0\n'
    )
    fake_bin.chmod(0o755)
    (root / '.env').write_text('MR_LI_JELLYFIN_ENABLED=false\n')
    (root / '.env').chmod(0o600)


def test_boot_start_isolated_and_idempotent():
    with tempfile.TemporaryDirectory(prefix='mr-li-boot-test-') as tmp:
        tmp_path = Path(tmp)
        repo = tmp_path / 'repo'
        fake_home = tmp_path / 'home'
        custom_data = tmp_path / 'custom-data'
        mocks = tmp_path / 'mocks'
        mocks.mkdir(parents=True)
        (fake_home / 'Library' / 'LaunchAgents').mkdir(parents=True)
        make_isolated_repo(repo)

        # Seed a pre-existing login-only LaunchAgent to verify backup/move
        old_agent = fake_home / 'Library' / 'LaunchAgents' / 'com.cyeam.mr-li.bridge.plist'
        old_agent.write_text('dummy-agent')

        # Seed mock crontab with unrelated line
        cron_store = tmp_path / 'crontab.txt'
        cron_store.write_text('0 3 * * * /usr/bin/true # unrelated user job\n')

        mock_crontab = mocks / 'crontab'
        mock_crontab.write_text(
            '#!/bin/bash\n'
            'set -euo pipefail\n'
            'if [[ "${1:-}" == "-l" ]]; then\n'
            '  if [[ -f "$MOCK_CRON_STORE" ]]; then cat "$MOCK_CRON_STORE"; else echo "crontab: no crontab for test" >&2; exit 1; fi\n'
            'else\n'
            '  cat "$1" > "$MOCK_CRON_STORE"\n'
            'fi\n'
        )
        mock_crontab.chmod(0o755)

        launchctl_trace = tmp_path / 'launchctl.trace'
        loaded_jobs = tmp_path / 'loaded.jobs'
        mock_launchctl = mocks / 'launchctl'
        mock_launchctl.write_text(
            '#!/bin/bash\n'
            'set -euo pipefail\n'
            'printf "%s\\n" "$*" >> "$MOCK_LAUNCHCTL_TRACE"\n'
            'case "${1:-}" in\n'
            '  print)\n'
            '    grep -qxF "$2" "$MOCK_LOADED_JOBS" 2>/dev/null\n'
            '    ;;\n'
            '  bootstrap)\n'
            '    label="$(/usr/bin/plutil -extract Label raw "$3")"\n'
            '    printf "%s/%s\\n" "$2" "$label" >> "$MOCK_LOADED_JOBS"\n'
            '    ;;\n'
            '  bootout)\n'
            '    if [[ -f "$MOCK_LOADED_JOBS" ]]; then\n'
            '      grep -vxF "$2" "$MOCK_LOADED_JOBS" > "$MOCK_LOADED_JOBS.tmp" || true\n'
            '      mv "$MOCK_LOADED_JOBS.tmp" "$MOCK_LOADED_JOBS"\n'
            '    fi\n'
            '    ;;\n'
            'esac\n'
        )
        mock_launchctl.chmod(0o755)

        bin_trace = tmp_path / 'bin.trace'
        env = clean_env({
            'HOME': str(fake_home),
            'MR_LI_SKIP_DSCL_HOME': '1',
            'MR_LI_DATA_DIR': str(custom_data),
            'MR_LI_ENV': str(repo / '.env'),
            'MR_LI_CRONTAB_BIN': str(mock_crontab),
            'MR_LI_LAUNCHCTL_BIN': str(mock_launchctl),
            'MR_LI_BIN_TRACE': str(bin_trace),
            'MOCK_CRON_STORE': str(cron_store),
            'MOCK_LAUNCHCTL_TRACE': str(launchctl_trace),
            'MOCK_LOADED_JOBS': str(loaded_jobs),
        })

        # First install
        subprocess.run(['/bin/bash', str(repo / 'scripts' / 'boot-start.sh'), 'install'], env=env, check=True, capture_output=True, text=True)
        first_cron = cron_store.read_text()
        assert '0 3 * * * /usr/bin/true # unrelated user job' in first_cron
        assert first_cron.count('# BEGIN MR-LI BOOT') == 1
        assert first_cron.count('# END MR-LI BOOT') == 1
        assert not old_agent.exists(), 'old LaunchAgent should have been moved to backup'
        assert (custom_data / 'boot-launchd' / 'com.cyeam.mr-li.watchdog.plist').is_file()
        assert not (repo / '.data').exists(), 'should use MR_LI_DATA_DIR, not hardcoded .data'

        # Verify watchdog plist points to boot-start.sh watchdog and has Background session
        wd_plist = plistlib.loads((custom_data / 'boot-launchd' / 'com.cyeam.mr-li.watchdog.plist').read_bytes())
        assert wd_plist['LimitLoadToSessionType'] == 'Background'
        assert wd_plist['ProgramArguments'] == ['/bin/bash', str(repo / 'scripts' / 'boot-start.sh'), 'watchdog']

        # Second install (idempotency)
        subprocess.run(['/bin/bash', str(repo / 'scripts' / 'boot-start.sh'), 'install'], env=env, check=True, capture_output=True, text=True)
        second_cron = cron_store.read_text()
        assert second_cron == first_cron, f'crontab not idempotent:\n{first_cron!r}\nvs\n{second_cron!r}'

        # Watchdog delegates to run.sh watchdog user/<uid>
        subprocess.run(['/bin/bash', str(repo / 'scripts' / 'boot-start.sh'), 'watchdog'], env=env, check=True)
        uid = os.getuid()
        assert f'mr-li watchdog user/{uid}' in bin_trace.read_text().splitlines()

        # Uninstall removes block cleanly while preserving unrelated cron line
        subprocess.run(['/bin/bash', str(repo / 'scripts' / 'boot-start.sh'), 'uninstall'], env=env, check=True, capture_output=True)
        after_uninstall = cron_store.read_text()
        assert '0 3 * * * /usr/bin/true # unrelated user job' in after_uninstall
        assert '# BEGIN MR-LI BOOT' not in after_uninstall


def test_mrli_cli():
    # --help
    res = subprocess.run(['/bin/bash', str(REPO / 'scripts' / 'mrli.sh'), '--help'], text=True, capture_output=True, check=True)
    assert 'doctor' in res.stdout and 'plugin' in res.stdout

    # service render user & boot
    for mode in ('user', 'boot'):
        res = subprocess.run(
            ['/bin/bash', str(REPO / 'scripts' / 'mrli.sh'), 'service', 'render', mode],
            env=clean_env({'MR_LI_JELLYFIN_ENABLED': 'false'}),
            text=True,
            capture_output=True,
            check=True,
        )
        rendered_dir = None
        for line in res.stdout.splitlines():
            if line.startswith('Rendered only (not installed): '):
                rendered_dir = Path(line.split(': ', 1)[1].strip())
        assert rendered_dir is not None and rendered_dir.is_dir(), res.stdout
        shutil.rmtree(rendered_dir, ignore_errors=True)

    # doctor must be strictly read-only
    with tempfile.TemporaryDirectory(prefix='mr-li-doctor-') as tmp:
        repo = Path(tmp) / 'repo'
        make_isolated_repo(repo)
        before = sorted(str(p.relative_to(repo)) for p in repo.rglob('*'))
        env = clean_env({'MR_LI_ENV': str(repo / '.env'), 'MR_LI_DATA_DIR': str(Path(tmp) / 'data')})
        res = subprocess.run(['/bin/bash', str(repo / 'scripts' / 'mrli.sh'), 'doctor'], env=env, text=True, capture_output=True, check=True)
        assert 'mr-li doctor (read-only)' in res.stdout
        assert 'binary: ok' in res.stdout
        after = sorted(str(p.relative_to(repo)) for p in repo.rglob('*'))
        assert before == after, f'doctor modified files: {before} vs {after}'


def main():
    test_service_render()
    test_boot_start_isolated_and_idempotent()
    test_mrli_cli()
    print('PASS: service.sh, boot-start.sh, and mrli.sh regression tests passed')


if __name__ == '__main__':
    main()
