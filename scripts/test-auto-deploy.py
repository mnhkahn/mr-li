#!/usr/bin/env python3
import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('auto_deploy', Path(__file__).with_name('auto-deploy.py'))
auto = importlib.util.module_from_spec(spec)
spec.loader.exec_module(auto)


class DeploymentTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name).resolve()
        self.root = self.base / 'runtime'
        self.root.mkdir()
        self.state = self.root / '.data/auto-deploy'
        self.state.mkdir(parents=True)
        self.package = self.base / 'package'
        (self.package / 'bin').mkdir(parents=True)
        (self.package / 'bin/mr-li').write_text('#!/bin/sh\nexit 0\n')
        (self.package / 'bin/mr-li').chmod(0o755)
        self.source = self.base / 'source'
        self.source.mkdir()
        self.git('init', '-q')
        self.git('config', 'user.email', 'test@example.invalid')
        self.git('config', 'user.name', 'Test')
        (self.source / 'file').write_text('one')
        self.git('add', '.')
        self.git('commit', '-qm', 'initial')
        self.value = auto.manifest(self.package, self.source)
        self.old_binary = self.root / 'bin/mr-li'
        self.old_binary.parent.mkdir()
        self.old_binary.write_text('old executable')
        (self.root / '.env').write_text('secret remains')
        (self.root / 'scripts').mkdir()
        speaker = self.root / 'scripts/run.sh'
        speaker.write_text('#!/bin/sh\nprintf "%s\\n" "$2" >> .data/utterances\n')
        speaker.chmod(0o755)
        self.old_state = {'version': 'old', 'revision': self.value['revision']}
        auto.write_json(self.state / 'installed.json', self.old_state)

    def git(self, *args):
        return auto.output(['git', '-C', self.source, *args])

    def test_success_and_repeat_skips_restart(self):
        with patch.object(auto, 'restart') as restart, patch.object(auto, 'healthy'):
            auto.deploy(self.root, self.package, 'test/501')
            self.assertEqual(restart.call_count, 1)
            self.assertEqual(json.loads((self.state / 'installed.json').read_text()), self.value)
            auto.deploy(self.root, self.package, 'test/501')
            self.assertEqual(restart.call_count, 1)
        self.assertEqual((self.root / '.env').read_text(), 'secret remains')
        utterances = (self.root / '.data/utterances').read_text().splitlines()
        self.assertEqual(len(utterances), 2)
        self.assertEqual(utterances[-1], auto.SKIP_MESSAGE)

    def test_same_content_new_revision_updates_record_without_restart(self):
        with patch.object(auto, 'restart') as restart, patch.object(auto, 'healthy'):
            auto.deploy(self.root, self.package, 'test/501')
            self.git('commit', '--allow-empty', '-qm', 'empty release')
            updated = auto.manifest(self.package, self.source)
            self.assertEqual(updated['version'], self.value['version'])
            auto.deploy(self.root, self.package, 'test/501')
            self.assertEqual(restart.call_count, 1)
        self.assertEqual(json.loads((self.state / 'installed.json').read_text())['revision'], updated['revision'])
        announcement = json.loads((self.state / 'last-announcement.json').read_text())
        self.assertEqual(announcement['outcome'], 'skipped')
        self.assertEqual(announcement['revision'], updated['revision'])
        self.assertEqual(announcement['text'], auto.SKIP_MESSAGE)
        self.assertNotIn('升级成功', announcement['text'])

    def test_failed_health_rolls_back_files_and_state(self):
        (self.package / 'resource').mkdir()
        (self.package / 'resource/new.txt').write_text('new')
        auto.manifest(self.package, self.source)
        with patch.object(auto, 'restart') as restart, patch.object(auto, 'healthy', side_effect=RuntimeError('unhealthy')):
            with self.assertRaisesRegex(RuntimeError, 'unhealthy'):
                auto.deploy(self.root, self.package, 'test/501')
            self.assertEqual(restart.call_count, 2)
        self.assertEqual(self.old_binary.read_text(), 'old executable')
        self.assertFalse((self.root / 'resource/new.txt').exists())
        self.assertEqual(json.loads((self.state / 'installed.json').read_text()), self.old_state)
        self.assertFalse((self.root / '.data/utterances').exists())

    def test_tamper_rejected_before_restart(self):
        (self.package / 'bin/mr-li').write_text('tampered')
        with patch.object(auto, 'restart') as restart:
            with self.assertRaisesRegex(RuntimeError, 'hash mismatch'):
                auto.deploy(self.root, self.package, 'test/501')
            restart.assert_not_called()

    def test_package_cannot_replace_secrets_or_symlinks(self):
        (self.package / '.env').write_text('overwrite')
        with self.assertRaisesRegex(RuntimeError, 'Unexpected package'):
            auto.validate(self.package)
        (self.package / '.env').unlink()
        (self.package / 'bin/link').symlink_to(self.old_binary)
        with self.assertRaisesRegex(RuntimeError, 'Unexpected package'):
            auto.validate(self.package)

    def test_failed_config_check_leaves_running_files(self):
        (self.package / 'bin/mr-li').write_text('#!/bin/sh\nexit 1\n')
        auto.manifest(self.package, self.source)
        with patch.object(auto, 'restart') as restart:
            with self.assertRaises(subprocess.CalledProcessError):
                auto.deploy(self.root, self.package, 'test/501')
            restart.assert_not_called()
        self.assertEqual(self.old_binary.read_text(), 'old executable')

    def test_local_incoming_takes_priority(self):
        auto.write_json(self.state / 'config.json', {'domain': 'test/501'})
        self.package.rename(self.state / 'incoming')
        with patch.object(auto, 'restart'), patch.object(auto, 'healthy'), patch.object(auto, 'remote_package') as remote:
            auto.once(self.root)
            remote.assert_not_called()
        self.assertFalse((self.state / 'incoming').exists())

    def test_runner_checks_github_with_local_package_pending(self):
        auto.write_json(self.state / 'config.json', {'domain': 'test/501'})
        incoming = self.state / 'incoming'
        self.package.rename(incoming)
        with patch.object(auto, 'remote_package', return_value=(None, None)) as remote:
            auto.once(self.root, github_only=True)
            remote.assert_called_once()
        self.assertTrue(incoming.is_dir())

    def test_local_only_tick_does_not_check_github(self):
        auto.write_json(self.state / 'config.json', {'domain': 'test/501'})
        with patch.object(auto, 'remote_package') as remote:
            auto.once(self.root, local_only=True)
            remote.assert_not_called()

    def test_parallel_tick_skipped(self):
        with (self.state / 'lock').open('a') as lock:
            auto.fcntl.flock(lock, auto.fcntl.LOCK_EX | auto.fcntl.LOCK_NB)
            with patch.object(auto, 'remote_package') as remote:
                auto.once(self.root)
                remote.assert_not_called()

    def prepare_remote(self, revision):
        # Real local Git transport exercises fetching/ancestry without the network.
        remote = self.state / 'source'
        auto.run(['git', 'clone', '-q', self.source, remote])
        branch = self.git('branch', '--show-current')
        auto.write_json(self.state / 'installed.json', {'revision': revision})
        return remote, {'repo': str(self.source), 'branch': branch}

    def test_same_github_commit_does_not_build(self):
        _, config = self.prepare_remote(self.value['revision'])
        self.assertEqual(auto.remote_package(self.root, config), (None, self.value['revision']))

    def test_unchanged_github_polls_are_silent(self):
        _, config = self.prepare_remote(self.value['revision'])
        auto.write_json(self.state / 'config.json', dict(config, domain='test/501'))
        with patch.object(auto, 'restart') as restart:
            auto.once(self.root)
            auto.once(self.root)
            restart.assert_not_called()
        self.assertFalse((self.root / '.data/utterances').exists())
        self.assertFalse((self.state / 'last-announcement.json').exists())

    def test_new_github_commit_builds_in_isolated_checkout(self):
        remote, config = self.prepare_remote(self.value['revision'])
        (self.source / 'file').write_text('new GitHub code')
        self.git('commit', '-qam', 'new release')
        revision = self.git('rev-parse', 'HEAD')
        original_run = auto.run
        platform = auto.output(['uname', '-s']) + '-' + auto.output(['uname', '-m'])
        built = remote / 'dist' / ('mr-li-' + platform)

        def fake_build(args, **kwargs):
            if str(args[0]) == '/bin/bash':
                self.assertEqual(
                    (self.root / '.data/utterances').read_text().splitlines(), [auto.START_MESSAGE])
                self.assertEqual(kwargs['cwd'], remote)
                self.assertEqual(auto.output(['git', '-C', remote, 'rev-parse', 'HEAD']), revision)
                auto.shutil.copytree(self.package, built)
                auto.manifest(built, remote)
                return None
            return original_run(args, **kwargs)

        with patch.object(auto, 'run', side_effect=fake_build):
            self.assertEqual(auto.remote_package(self.root, config), (built, revision))
        self.assertEqual(auto.validate(built)['revision'], revision)
        self.assertEqual(self.old_binary.read_text(), 'old executable')

    def test_build_failure_announces_start_once_then_failure_once(self):
        _, config = self.prepare_remote(self.value['revision'])
        (self.source / 'scripts').mkdir()
        (self.source / 'scripts/build-release.sh').write_text('exit 1\n')
        self.git('add', '.')
        self.git('commit', '-qm', 'failing build')
        with patch.object(auto, 'speak') as speak:
            with self.assertRaisesRegex(subprocess.CalledProcessError, 'build-release.sh'):
                auto.remote_package(self.root, config)
            texts = [call.args[1] for call in speak.call_args_list]
            self.assertEqual(texts[0], auto.START_MESSAGE)
            self.assertTrue(texts[1].startswith('升级失败：'))
            self.assertNotIn('开始', texts[1])
            # Within the cooldown the same revision is skipped silently.
            self.assertEqual(auto.remote_package(self.root, config), (None, None))
            self.assertEqual(speak.call_count, 2)

    def test_failure_announcement_error_does_not_hide_build_failure(self):
        _, config = self.prepare_remote(self.value['revision'])
        (self.source / 'scripts').mkdir()
        (self.source / 'scripts/build-release.sh').write_text('exit 1\n')
        self.git('add', '.')
        self.git('commit', '-qm', 'failing build')
        with patch.object(auto, 'speak', side_effect=OSError('speaker unavailable')):
            with self.assertRaisesRegex(subprocess.CalledProcessError, 'build-release.sh'):
                auto.remote_package(self.root, config)

    def test_github_behind_local_does_not_downgrade(self):
        (self.source / 'file').write_text('two')
        self.git('commit', '-qam', 'second')
        second = self.git('rev-parse', 'HEAD')
        remote, config = self.prepare_remote(second)
        self.git('reset', '--hard', self.value['revision'])
        self.assertEqual(auto.remote_package(self.root, config), (None, None))
        self.assertEqual(auto.output(['git', '-C', remote, 'rev-parse', 'HEAD']), second)

    def test_local_file_change_requires_redeploy_even_same_manifest(self):
        with patch.object(auto, 'restart') as restart, patch.object(auto, 'healthy'):
            auto.deploy(self.root, self.package, 'test/501')
            self.old_binary.write_text('changed externally')
            auto.deploy(self.root, self.package, 'test/501')
            self.assertEqual(restart.call_count, 2)
        self.assertEqual(self.old_binary.read_bytes(), (self.package / 'bin/mr-li').read_bytes())

    def test_voice_failure_does_not_roll_back_or_restart(self):
        (self.root / 'scripts/run.sh').write_text('#!/bin/sh\nexit 1\n')
        with patch.object(auto, 'restart') as restart, patch.object(auto, 'healthy'):
            auto.deploy(self.root, self.package, 'test/501')
            auto.deploy(self.root, self.package, 'test/501')
            self.assertEqual(restart.call_count, 1)
        self.assertEqual(json.loads((self.state / 'installed.json').read_text()), self.value)
        self.assertEqual(json.loads((self.state / 'last-announcement.json').read_text())['status'], 'failed')

    def test_message_uses_only_new_commits_and_strips_conventional_prefix(self):
        remote, _ = self.prepare_remote(self.value['revision'])
        self.git('commit', '--allow-empty', '-qm', 'feat(deploy): 升级成功后播报更新内容')
        self.git('commit', '--allow-empty', '-qm', 'fix(voice): 修复语音超时')
        auto.run(['git', '-C', remote, 'fetch', '-q'])
        updated = auto.manifest(self.package, self.source)
        text = auto.upgrade_message(self.root, updated, self.value)
        self.assertIn('修复语音超时；升级成功后播报更新内容', text)
        self.assertNotIn('initial', text)
        self.assertNotIn('feat(', text)

    def test_local_package_has_change_summary_without_git_checkout(self):
        self.git('commit', '--allow-empty', '-qm', 'feat(deploy): 升级成功后播报更新内容')
        updated = auto.manifest(self.package, self.source)
        text = auto.upgrade_message(self.root, updated, self.value)
        self.assertIn('升级成功后播报更新内容', text)
        self.assertNotIn('initial', text)

    def test_same_revision_local_changes_do_not_claim_old_commit(self):
        self.assertEqual(auto.upgrade_message(self.root, self.value, self.value),
                         '升级成功。本次更新：更新了本机部署文件。')

    def test_release_notes_are_literal_and_bounded(self):
        updated = dict(self.value, release_notes='增加升级播报 $(touch /tmp/not-executed)\n' + '功能' * 300)
        text = auto.upgrade_message(self.root, updated, self.value)
        self.assertIn('$(touch /tmp/not-executed)', text)
        self.assertNotIn('\n', text)
        self.assertLess(len(text), 500)

    def make_ha_component(self, base, name='xgimi_apps', version='one'):
        component = base / name
        component.mkdir(parents=True)
        (component / 'manifest.json').write_text(json.dumps({'domain': name}))
        (component / 'api.py').write_text('# ' + version + '\n')
        return component

    def fake_launchctl(self):
        # Real commands pass through; only launchctl is stubbed so tests never touch the host.
        real_run = auto.run

        def fake_run(args, **kwargs):
            if str(args[0]) == '/bin/launchctl':
                return None
            return real_run(args, **kwargs)

        return patch.object(auto, 'run', side_effect=fake_run)

    def ha_setup(self):
        self.make_ha_component(self.source / 'hardware/home-assistant/custom_components', version='one')
        ha_config = self.base / 'ha-config'
        self.make_ha_component(ha_config / 'custom_components', version='old')
        (self.root / '.env').write_text('XIAOLI_HA_URL=http://127.0.0.1:8123\nXIAOLI_HA_TOKEN=token\n')
        self.git('add', '-A')
        self.git('commit', '-qm', 'add ha component')
        config = {'domain': 'test/501', 'branch': 'main',
                  'ha_config_dir': str(ha_config), 'data_dir': str(self.root / '.data')}
        return ha_config, config

    def test_ha_component_sync_updates_and_restarts_once(self):
        ha_config, config = self.ha_setup()
        revision = self.git('rev-parse', 'HEAD')
        target = ha_config / 'custom_components/xgimi_apps'
        with self.fake_launchctl(), patch.object(auto, 'restart_home_assistant') as kick, \
             patch.object(auto, 'ha_healthy', return_value=True):
            self.assertEqual(auto.sync_home_assistant(self.root, self.source, config, revision), ['xgimi_apps'])
            self.assertEqual((target / 'api.py').read_text(), '# one\n')
            self.assertEqual(kick.call_count, 1)
            self.assertIsNone(auto.sync_home_assistant(self.root, self.source, config, revision))
        self.assertEqual(kick.call_count, 1)
        self.assertFalse((self.state / 'failed-ha-sync.json').exists())

    def test_ha_sync_ignores_components_absent_from_ha(self):
        _, config = self.ha_setup()
        (self.source / 'hardware/home-assistant/custom_components/xgimi_apps/api.py').write_text('# old\n')
        self.make_ha_component(self.source / 'hardware/home-assistant/custom_components', name='brand_new')
        self.git('add', '-A')
        self.git('commit', '-qm', 'brand new component')
        with self.fake_launchctl(), patch.object(auto, 'restart_home_assistant') as kick, \
             patch.object(auto, 'ha_healthy', return_value=True):
            self.assertIsNone(auto.sync_home_assistant(self.root, self.source, config, self.git('rev-parse', 'HEAD')))
        self.assertFalse((self.base / 'ha-config/custom_components/brand_new').exists())
        kick.assert_not_called()

    def test_ha_sync_failure_rolls_back_and_backs_off(self):
        ha_config, config = self.ha_setup()
        revision = self.git('rev-parse', 'HEAD')
        target = ha_config / 'custom_components/xgimi_apps'
        with self.fake_launchctl(), patch.object(auto, 'restart_home_assistant') as kick, \
             patch.object(auto, 'ha_healthy', return_value=False):
            with self.assertRaisesRegex(RuntimeError, 'healthy'):
                auto.sync_home_assistant(self.root, self.source, config, revision)
        self.assertEqual((target / 'api.py').read_text(), '# old\n')
        self.assertEqual(kick.call_count, 2)
        self.assertTrue((self.state / 'failed-ha-sync.json').exists())
        with self.fake_launchctl(), patch.object(auto, 'restart_home_assistant') as kick, \
             patch.object(auto, 'ha_healthy', return_value=True):
            self.assertIsNone(auto.sync_home_assistant(self.root, self.source, config, revision))
        self.assertEqual((target / 'api.py').read_text(), '# old\n')
        kick.assert_not_called()

    def test_ha_sync_skipped_while_lock_busy(self):
        _, config = self.ha_setup()
        lock_path = self.root / '.data' / 'ha-restart.lock'
        with lock_path.open('a') as lock:
            auto.fcntl.flock(lock, auto.fcntl.LOCK_EX | auto.fcntl.LOCK_NB)
            with self.fake_launchctl(), patch.object(auto, 'restart_home_assistant') as kick, \
                 patch.object(auto, 'ha_healthy', return_value=True):
                self.assertIsNone(auto.sync_home_assistant(self.root, self.source, config, self.git('rev-parse', 'HEAD')))
        kick.assert_not_called()

    def test_unchanged_tick_still_syncs_ha_components(self):
        ha_config, _ = self.ha_setup()
        revision = self.git('rev-parse', 'HEAD')
        remote, base = self.prepare_remote(revision)
        auto.write_json(self.state / 'config.json',
                        dict(base, domain='test/501', ha_config_dir=str(ha_config),
                             data_dir=str(self.root / '.data')))
        with patch.object(auto, 'restart') as restart, patch.object(auto, 'healthy'), \
             self.fake_launchctl(), patch.object(auto, 'restart_home_assistant') as kick, \
             patch.object(auto, 'ha_healthy', return_value=True):
            auto.once(self.root)
            restart.assert_not_called()
        self.assertEqual((ha_config / 'custom_components/xgimi_apps/api.py').read_text(), '# one\n')
        self.assertEqual(kick.call_count, 1)

    def test_ha_sync_disabled_without_ha_config(self):
        self.make_ha_component(self.source / 'hardware/home-assistant/custom_components')
        self.git('add', '-A')
        self.git('commit', '-qm', 'ha component only')
        with patch.object(auto, 'run') as run_mock:
            self.assertIsNone(auto.sync_home_assistant(self.root, self.source,
                                                       {'domain': 'test/501', 'data_dir': str(self.root / '.data')},
                                                       self.git('rev-parse', 'HEAD')))
        run_mock.assert_not_called()

    def test_profiles_directory_is_allowed_in_package(self):
        (self.package / 'profiles/example').mkdir(parents=True)
        (self.package / 'profiles/example/profile.json').write_text('{"assistant_name":"Test"}\n')
        value = auto.manifest(self.package, self.source)
        self.assertIn('profiles/example/profile.json', value['files'])
        auto.validate(self.package)

    def test_healthy_requires_consecutive_heartbeats_from_live_process(self):
        import os
        import threading
        import time

        data_dir = self.root / '.data'
        hb = data_dir / 'heartbeat'
        since = time.time() - 1.0

        # Single heartbeat from a crash-exiting process must NOT pass health check.
        hb.write_text('1')
        with self.assertRaises(RuntimeError):
            auto.healthy(self.root, since, data_dir=data_dir, timeout_seconds=0.3, poll_interval=0.05)

        # Two consecutive heartbeats within 10s from a live process MUST pass via `probe`.
        (self.root / 'scripts/run.sh').write_text(
            '#!/bin/sh\nprintf "%s\\n" "$1" >> .data/probe-calls\nexit 0\n'
        )
        hb.write_text('1')
        os.utime(hb, (since + 0.5, since + 0.5))

        def second_tick():
            time.sleep(0.1)
            hb.write_text('2')
            os.utime(hb, (since + 2.5, since + 2.5))

        t = threading.Thread(target=second_tick)
        t.start()
        try:
            auto.healthy(self.root, since, data_dir=data_dir, timeout_seconds=1.5, poll_interval=0.05)
        finally:
            t.join()
        self.assertEqual((self.root / '.data/probe-calls').read_text().splitlines(), ['probe'])

    def test_restart_only_kicks_bridge_not_opencode(self):
        with patch.object(auto, 'run') as run_mock:
            auto.restart('user/501')
        run_mock.assert_called_once_with(['/bin/launchctl', 'kickstart', '-k', 'user/501/com.cyeam.mr-li.bridge'])

    def test_remote_package_skips_tests_by_default_unless_configured(self):
        remote, config = self.prepare_remote(self.value['revision'])
        (self.source / 'file').write_text('v2')
        self.git('commit', '-qam', 'second')
        original_run = auto.run
        platform = auto.output(['uname', '-s']) + '-' + auto.output(['uname', '-m'])
        built = remote / 'dist' / ('mr-li-' + platform)
        seen_envs = []

        def fake_build(args, **kwargs):
            if str(args[0]) == '/bin/bash':
                seen_envs.append(kwargs['env'].get('MR_LI_SKIP_TESTS'))
                if built.exists():
                    auto.shutil.rmtree(built)
                auto.shutil.copytree(self.package, built)
                auto.manifest(built, remote)
                return None
            return original_run(args, **kwargs)

        with patch.dict(auto.os.environ, {}, clear=False):
            auto.os.environ.pop('MR_LI_SKIP_TESTS', None)
            with patch.object(auto, 'run', side_effect=fake_build):
                auto.remote_package(self.root, config)
                auto.remote_package(self.root, dict(config, run_tests=True))
        self.assertEqual(seen_envs, ['1', None])


if __name__ == '__main__':
    unittest.main()
