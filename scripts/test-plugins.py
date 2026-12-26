#!/usr/bin/env python3
"""Regression tests for scripts/plugins/*.sh contracts and backward-compatible wrappers."""
import os
from pathlib import Path
import stat
import subprocess
import tempfile

REPO = Path(__file__).resolve().parent.parent
PLUGINS_DIR = REPO / 'scripts' / 'plugins'

WRAPPERS = {
    'jellyfin': REPO / 'scripts' / 'jellyfin.sh',
    'pose': REPO / 'scripts' / 'setup-pose.sh',
    'voice': REPO / 'scripts' / 'setup-voice.sh',
    'camera': REPO / 'scripts' / 'init-camera.sh',
    'local-router': REPO / 'scripts' / 'setup-local-router.sh',
}


def clean_env(extra: dict | None = None) -> dict:
    env = {k: v for k, v in os.environ.items() if not k.startswith('MR_LI_')}
    if extra:
        env.update(extra)
    return env


def test_plugin_contracts():
    plugins = sorted(PLUGINS_DIR.glob('*.sh'))
    assert len(plugins) >= 5, f'expected >=5 plugins, found {plugins}'

    with tempfile.TemporaryDirectory(prefix='mr-li-plugins-') as tmp:
        tmp_path = Path(tmp)
        env = clean_env({
            'MR_LI_DATA_DIR': str(tmp_path / 'data'),
            'MR_LI_ENV': str(tmp_path / '.env'),
            'MR_LI_JELLYFIN_URL': 'http://127.0.0.1:1',
            'MR_LI_LOCAL_ROUTER_PORT': '1',
        })
        for plugin in plugins:
            assert os.access(plugin, os.X_OK), f'plugin not executable: {plugin}'
            for flag in ('--help', '-h'):
                res = subprocess.run([str(plugin), flag], env=env, text=True, capture_output=True, check=True)
                for keyword in ('install', 'uninstall', 'status'):
                    assert keyword in res.stdout, f'{plugin.name} {flag} missing {keyword}'

            res = subprocess.run([str(plugin), 'status'], env=env, text=True, capture_output=True, check=True)
            assert res.stdout.strip(), f'{plugin.name} status produced empty output'


def test_wrappers_and_mrli_plugin_dispatch():
    with tempfile.TemporaryDirectory(prefix='mr-li-wrappers-') as tmp:
        tmp_path = Path(tmp)
        env = clean_env({
            'MR_LI_DATA_DIR': str(tmp_path / 'data'),
            'MR_LI_ENV': str(tmp_path / '.env'),
            'MR_LI_JELLYFIN_URL': 'http://127.0.0.1:1',
            'MR_LI_LOCAL_ROUTER_PORT': '1',
        })
        for name, wrapper in WRAPPERS.items():
            assert wrapper.is_file(), f'missing wrapper: {wrapper}'
            assert os.access(wrapper, os.X_OK), f'wrapper not executable: {wrapper}'
            res_help = subprocess.run([str(wrapper), '--help'], env=env, text=True, capture_output=True, check=True)
            assert 'install' in res_help.stdout and 'uninstall' in res_help.stdout
            res_status = subprocess.run([str(wrapper), 'status'], env=env, text=True, capture_output=True, check=True)
            assert res_status.stdout.strip()

            # mrli.sh plugin <name> <action> AND plugin <action> <name>
            r1 = subprocess.run(
                ['/bin/bash', str(REPO / 'scripts' / 'mrli.sh'), 'plugin', name, 'status'],
                env=env, text=True, capture_output=True, check=True,
            )
            r2 = subprocess.run(
                ['/bin/bash', str(REPO / 'scripts' / 'mrli.sh'), 'plugin', 'status', name],
                env=env, text=True, capture_output=True, check=True,
            )
            assert r1.stdout == r2.stdout, f'order mismatch for {name}: {r1.stdout!r} vs {r2.stdout!r}'

        # mrli.sh plugin list
        res_list = subprocess.run(
            ['/bin/bash', str(REPO / 'scripts' / 'mrli.sh'), 'plugin', 'list'],
            env=env, text=True, capture_output=True, check=True,
        )
        for name in WRAPPERS:
            assert name in res_list.stdout, f'plugin list missing {name}: {res_list.stdout}'


def test_isolated_uninstall_behavior():
    with tempfile.TemporaryDirectory(prefix='mr-li-uninstall-') as tmp:
        tmp_path = Path(tmp)
        data_dir = tmp_path / 'data'
        env_file = tmp_path / '.env'
        mock_launchctl = tmp_path / 'mock-launchctl'
        mock_launchctl.write_text('#!/bin/bash\nexit 0\n')
        mock_launchctl.chmod(0o755)

        env = clean_env({
            'MR_LI_DATA_DIR': str(data_dir),
            'MR_LI_ENV': str(env_file),
            'MR_LI_LAUNCHCTL_BIN': str(mock_launchctl),
            'MR_LI_JELLYFIN_URL': 'http://127.0.0.1:1',
            'MR_LI_LOCAL_ROUTER_PORT': '1',
        })

        # 1. Jellyfin: default uninstall removes app & ffmpeg, preserves config/data
        for sub in ('app', 'ffmpeg', 'config', 'data'):
            d = data_dir / 'jellyfin' / sub
            d.mkdir(parents=True)
            (d / 'marker').write_text('ok')
        subprocess.run([str(PLUGINS_DIR / 'jellyfin.sh'), 'uninstall'], env=env, check=True, capture_output=True)
        assert not (data_dir / 'jellyfin' / 'app').exists()
        assert not (data_dir / 'jellyfin' / 'ffmpeg').exists()
        assert (data_dir / 'jellyfin' / 'config' / 'marker').exists()
        assert (data_dir / 'jellyfin' / 'data' / 'marker').exists()
        subprocess.run([str(PLUGINS_DIR / 'jellyfin.sh'), 'uninstall', '--purge'], env=env, check=True, capture_output=True)
        assert not (data_dir / 'jellyfin').exists()

        # 2. Voice: uninstall removes venv, bin, models; --purge removes voice dir
        for sub in ('venv', 'bin', 'models', 'extra'):
            d = data_dir / 'voice' / sub
            d.mkdir(parents=True)
            (d / 'marker').write_text('ok')
        subprocess.run([str(PLUGINS_DIR / 'voice.sh'), 'uninstall'], env=env, check=True, capture_output=True)
        assert not (data_dir / 'voice' / 'venv').exists()
        assert not (data_dir / 'voice' / 'bin').exists()
        assert not (data_dir / 'voice' / 'models').exists()
        assert (data_dir / 'voice' / 'extra' / 'marker').exists()
        subprocess.run([str(PLUGINS_DIR / 'voice.sh'), 'uninstall', '--purge'], env=env, check=True, capture_output=True)
        assert not (data_dir / 'voice').exists()

        # 3. Pose: uninstall removes pose-models & pose-runtime in MR_LI_DATA_DIR
        for sub in ('pose-models', 'pose-runtime'):
            d = data_dir / sub
            d.mkdir(parents=True)
            (d / 'marker').write_text('ok')
        subprocess.run([str(PLUGINS_DIR / 'pose.sh'), 'uninstall'], env=env, check=True, capture_output=True)
        assert not (data_dir / 'pose-models').exists()
        assert not (data_dir / 'pose-runtime').exists()

        # 4. Local-router: default uninstall removes server bin, keeps model; --purge removes model too
        (data_dir / 'bin').mkdir(parents=True)
        (data_dir / 'models').mkdir(parents=True)
        srv = data_dir / 'bin' / 'llama-server'
        mdl = data_dir / 'models' / 'Qwen2.5-0.5B-Instruct-Q4_K_M.gguf'
        srv.write_text('#!/bin/sh\n')
        srv.chmod(0o755)
        mdl.write_text('model-bytes')
        subprocess.run([str(PLUGINS_DIR / 'local-router.sh'), 'uninstall'], env=env, check=True, capture_output=True)
        assert not srv.exists()
        assert mdl.exists()
        subprocess.run([str(PLUGINS_DIR / 'local-router.sh'), 'uninstall', '--purge'], env=env, check=True, capture_output=True)
        assert not mdl.exists()

        # 5. Camera: uninstall removes only the 3 camera keys, preserves other secrets and 0600 mode
        env_file.write_text(
            'KEEP_SECRET="super-secret"\n'
            'MR_LI_HOMEBRIDGE_CONFIG="/tmp/hb.json"\n'
            'MR_LI_CAMERA_DID="123456"\n'
            'MR_LI_FFMPEG_BIN="/usr/bin/ffmpeg"\n'
            'OTHER_KEY=1\n'
        )
        env_file.chmod(0o600)
        subprocess.run([str(PLUGINS_DIR / 'camera.sh'), 'uninstall'], env=env, check=True, capture_output=True)
        remaining = env_file.read_text()
        assert 'KEEP_SECRET="super-secret"' in remaining
        assert 'OTHER_KEY=1' in remaining
        assert 'MR_LI_CAMERA_DID' not in remaining
        assert 'MR_LI_HOMEBRIDGE_CONFIG' not in remaining
        assert 'MR_LI_FFMPEG_BIN' not in remaining
        mode = stat.S_IMODE(env_file.stat().st_mode)
        assert mode == 0o600, oct(mode)


def main():
    test_plugin_contracts()
    test_wrappers_and_mrli_plugin_dispatch()
    test_isolated_uninstall_behavior()
    print('PASS: all plugin contracts, wrappers, and isolated uninstall tests passed')


if __name__ == '__main__':
    main()
