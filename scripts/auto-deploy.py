#!/usr/bin/env python3
"""Unattended GitHub/local-package deployment. Uses only the Python standard library."""
import argparse
import fcntl
import hashlib
import io
import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request

ROOT = Path(__file__).resolve().parent.parent
ALLOWED = {'bin', 'scripts', 'resource', 'profiles', 'models', 'README.md', '.env.example', 'opencode.example.json'}
MANIFEST = 'release.json'
FAILED_BACKOFF_SECONDS = (600, 1800, 3600)
HA_COMPONENTS_PATH = 'hardware/home-assistant/custom_components'
HA_SERVICE_DEFAULT = 'com.cyeam.home-assistant'
HA_CONFIG_DEFAULT = Path.home() / 'Services/home-assistant/config'
HA_HEALTH_TIMEOUT_SECONDS = 240


def failed_deploy_path(state):
    return state / 'failed-deploy.json'


def should_skip_failed_record(state, path, key, value, now=None):
    if not path.exists():
        return False
    try:
        record = json.loads(path.read_text())
    except (OSError, ValueError):
        return False
    if record.get(key) != value:
        return False
    now = time.time() if now is None else now
    next_retry = float(record.get('next_retry_at', 0))
    if now < next_retry:
        remaining = int(next_retry - now)
        print(f'{value} in failure cooldown ({remaining}s remaining); skipped.', flush=True)
        return True
    return False


def record_failed_record(state, path, key, value, error, now=None):
    attempts = 0
    if path.exists():
        try:
            previous = json.loads(path.read_text())
            if previous.get(key) == value:
                attempts = int(previous.get('attempts', 0))
        except (OSError, ValueError):
            pass
    attempts += 1
    delay = FAILED_BACKOFF_SECONDS[min(attempts - 1, len(FAILED_BACKOFF_SECONDS) - 1)]
    now = time.time() if now is None else now
    write_json(path, {
        key: value,
        'attempts': attempts,
        'next_retry_at': now + delay,
        'error': str(error)[:400],
    })
    return attempts


def clear_failed_record(state, path):
    if path.exists():
        path.unlink()


def should_skip_failed_revision(state, revision, now=None):
    return should_skip_failed_record(state, failed_deploy_path(state), 'revision', revision, now)


def record_failed_revision(state, revision, error, now=None):
    return record_failed_record(state, failed_deploy_path(state), 'revision', revision, error, now)


def clear_failed_revision(state):
    clear_failed_record(state, failed_deploy_path(state))


def failure_message(error):
    # Spoken text must be short and in Chinese; full details stay in the log and failed-deploy.json.
    if isinstance(error, subprocess.CalledProcessError):
        command = ' '.join(str(x) for x in (error.cmd if isinstance(error.cmd, (list, tuple)) else [error.cmd]))
        if 'build-release' in command:
            reason = '构建或测试没有通过'
        elif 'launchctl' in command:
            reason = '服务重启失败'
        elif command.endswith(' check'):
            reason = '新版本配置检查没有通过'
        else:
            reason = '命令执行失败'
    elif isinstance(error, subprocess.TimeoutExpired):
        reason = '操作超时'
    elif 'health check' in str(error):
        reason = '新服务启动后健康检查没有通过，已恢复旧版本'
    else:
        reason = '安装包校验或文件替换出错'
    return '升级失败：' + reason + '，详情见部署日志。'


def fail_revision(root, state, revision, error):
    attempts = record_failed_revision(state, revision, error)
    # Speak the failure once per revision; backoff retries stay silent.
    if attempts != 1:
        return
    try:
        speak(root, failure_message(error), timeout=60)
    except Exception as speak_error:
        print('Failure announcement failed: ' + str(speak_error), flush=True)


SKIP_MESSAGE = '程序内容与当前版本相同，本次已跳过升级。'
START_MESSAGE = '检测到新版本，开始升级。'


def run(args, **kwargs):
    return subprocess.run([str(x) for x in args], check=True, **kwargs)


def output(args, **kwargs):
    return subprocess.check_output([str(x) for x in args], text=True, **kwargs).strip()


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix('.tmp')
    tmp.write_text(json.dumps(value, ensure_ascii=False, sort_keys=True, indent=2) + '\n')
    os.replace(tmp, path)


def package_files(package):
    files = {}
    for path in sorted(package.rglob('*')):
        relative = path.relative_to(package)
        if relative.as_posix() == MANIFEST:
            continue
        if path.is_symlink() or relative.parts[0] not in ALLOWED:
            raise RuntimeError('Unexpected package entry: ' + str(relative))
        if path.is_file():
            files[relative.as_posix()] = digest(path)
    return files


def manifest(package, source):
    files = package_files(package)
    revision = output(['git', '-C', source, 'rev-parse', 'HEAD'])
    dirty = bool(output(['git', '-C', source, 'status', '--porcelain', '--untracked-files=normal']))
    changes = output(['git', '-C', source, 'log', '-20', '--format=%H%x09%s']).splitlines()
    value = {'schema': 1, 'revision': revision, 'dirty': dirty, 'files': files,
             'version': hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest(),
             'changes': [dict(zip(('revision', 'subject'), line.split('\t', 1))) for line in changes],
             'release_notes': os.environ.get('MR_LI_RELEASE_NOTES', '').strip()[:300]}
    write_json(package / MANIFEST, value)
    return value


def validate(package):
    value = json.loads((package / MANIFEST).read_text())
    files = package_files(package)
    if value.get('schema') != 1 or value.get('files') != files:
        raise RuntimeError('Package manifest/hash mismatch')
    version = hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest()
    if (value.get('version') != version or 'bin/mr-li' not in files
            or not re.fullmatch(r'[0-9a-f]{40,64}', value.get('revision', ''))
            or not os.access(package / 'bin/mr-li', os.X_OK)):
        raise RuntimeError('Invalid package version or missing binary')
    return value


def restart(domain):
    # OpenCode 是外部常驻进程且有独立 watchdog 守护；升级 mr-li 仅重启 bridge，
    # 避免强杀 OpenCode 导致冷启动慢、与 watchdog 撞车或中断进行中的会话。
    run(['/bin/launchctl', 'kickstart', '-k', domain + '/com.cyeam.mr-li.bridge'])


def healthy(root, since, data_dir=None, timeout_seconds=90, poll_interval=2):
    # Require two fresh heartbeat updates from the SAME live process (gap <= 10s),
    # so a crash-looping bridge that writes one heartbeat and exits immediately cannot pass.
    # Probe bridge itself rather than OpenCode health so a slow/unavailable OpenCode
    # backend never falsely rolls back a healthy bridge deployment.
    heartbeat = (data_dir or root / '.data') / 'heartbeat'
    deadline = time.monotonic() + timeout_seconds
    first_hb = None
    while time.monotonic() < deadline:
        if heartbeat.exists():
            mtime = heartbeat.stat().st_mtime
            if mtime > since:
                if first_hb is None:
                    first_hb = mtime
                elif mtime > first_hb:
                    if mtime - first_hb <= 10:
                        try:
                            result = subprocess.run(
                                [str(root / 'scripts/run.sh'), 'probe'],
                                cwd=root,
                                timeout=10,
                                stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL,
                            )
                            if result.returncode == 0:
                                return
                        except subprocess.TimeoutExpired:
                            pass
                    else:
                        # Large gap suggests launchd restarted a crashed process; re-anchor.
                        first_hb = mtime
        time.sleep(poll_interval)
    raise RuntimeError('New service failed health check within 90 seconds')


def replace_file(source, target):
    target.parent.mkdir(parents=True, exist_ok=True)
    # Never copy through a runtime symlink outside the deployment directory.
    if target.is_symlink() or any(p.is_symlink() for p in target.parents):
        raise RuntimeError('Refusing symlink deployment target: ' + str(target))
    temp = target.with_name(target.name + '.deploy-tmp')
    shutil.copy2(source, temp)
    os.replace(temp, target)


def env_value(env_path, key):
    try:
        for line in env_path.read_text().splitlines():
            line = line.strip()
            if line.startswith(key + '='):
                return line.split('=', 1)[1].strip().strip('"').strip("'")
    except OSError:
        pass
    return None


def tree_digest(base):
    files = {}
    for path in sorted(base.rglob('*')):
        if '__pycache__' in path.parts:
            continue
        if path.is_symlink():
            raise RuntimeError('Unexpected symlink in HA component: ' + str(path))
        if path.is_file():
            files[path.relative_to(base).as_posix()] = digest(path)
    return files


def extract_ha_components(source, revision, workspace):
    """Export committed HA components from the fetched revision without touching the checkout."""
    archive = subprocess.run(['git', '-C', str(source), 'archive', revision, '--', HA_COMPONENTS_PATH],
                             check=True, stdout=subprocess.PIPE)
    if not archive.stdout:
        return None
    target = workspace / 'components'
    target.mkdir(parents=True)
    with tarfile.open(fileobj=io.BytesIO(archive.stdout)) as bundle:
        # git archive emits plain relative file entries only.
        if hasattr(tarfile, 'data_filter'):
            bundle.extractall(str(target), filter='data')
        else:
            bundle.extractall(str(target))
    extracted = target / HA_COMPONENTS_PATH
    return extracted if extracted.is_dir() else None


def replace_component(source_dir, target_dir, backup_dir):
    backup_dir.mkdir(parents=True, exist_ok=True)
    staging = target_dir.with_name(target_dir.name + '.deploy-tmp')
    if staging.exists():
        shutil.rmtree(staging)
    shutil.copytree(source_dir, staging, ignore=shutil.ignore_patterns('__pycache__'))
    backup = backup_dir / target_dir.name
    if backup.exists():
        shutil.rmtree(backup)
    if target_dir.exists():
        os.replace(target_dir, backup)
    os.replace(staging, target_dir)
    return backup


def ha_healthy(base_url, token, timeout_seconds=HA_HEALTH_TIMEOUT_SECONDS):
    deadline = time.monotonic() + timeout_seconds
    while time.monotonic() < deadline:
        try:
            request = urllib.request.Request(base_url.rstrip('/') + '/api/',
                                             headers={'Authorization': 'Bearer ' + token})
            with urllib.request.urlopen(request, timeout=5) as response:
                if response.status == 200:
                    return True
        except Exception:
            pass
        time.sleep(3)
    return False


def failed_ha_sync_path(state):
    return state / 'failed-ha-sync.json'


def restart_home_assistant(domain, service):
    run(['/bin/launchctl', 'kickstart', '-k', domain + '/' + service])


def sync_home_assistant(root, source, config, revision):
    """Mirror committed HA custom components into the local HA config; restart HA when changed.

    Returns the updated component names, or None when nothing was managed here.
    Serialized with the bridge ha_reload path through <data_dir>/ha-restart.lock.
    """
    state = root / '.data/auto-deploy'
    config_dir = Path(config.get('ha_config_dir') or HA_CONFIG_DEFAULT)
    if not config_dir.is_dir():
        return None
    base_url = env_value(root / '.env', 'XIAOLI_HA_URL')
    token = env_value(root / '.env', 'XIAOLI_HA_TOKEN')
    if not base_url or not token:
        return None
    domain = config.get('domain')
    service = config.get('ha_service') or HA_SERVICE_DEFAULT
    try:
        run(['/bin/launchctl', 'print', domain + '/' + service], stdout=subprocess.DEVNULL)
    except (subprocess.SubprocessError, OSError, TypeError):
        return None
    data_dir = Path(config.get('data_dir') or root / '.data')
    data_dir.mkdir(parents=True, exist_ok=True)
    lock_path = data_dir / 'ha-restart.lock'
    with lock_path.open('a') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            print('HA maintenance lock busy (ha_reload in progress); skipped this tick.', flush=True)
            return None
        return sync_home_assistant_locked(root, state, source, config_dir, domain, service, revision,
                                          base_url, token)


def sync_home_assistant_locked(root, state, source, config_dir, domain, service, revision, base_url, token):
    with tempfile.TemporaryDirectory(prefix='ha-sync-', dir=config_dir.parent) as workspace:
        upstream = extract_ha_components(source, revision, Path(workspace))
        if upstream is None:
            return None
        target_root = config_dir / 'custom_components'
        changed = []
        for component in sorted(p for p in upstream.iterdir() if p.is_dir()):
            target = target_root / component.name
            # Only refresh components this HA config already installed; never add new ones silently.
            if not (target / 'manifest.json').is_file():
                continue
            if tree_digest(component) == tree_digest(target):
                continue
            changed.append((component, target))
        if not changed:
            return None
        upstream_digest = hashlib.sha256(json.dumps(
            {c.name: tree_digest(c) for c, _ in changed}, sort_keys=True).encode()).hexdigest()
        if should_skip_failed_record(state, failed_ha_sync_path(state), 'digest', upstream_digest):
            return None
        names = ', '.join(c.name for c, _ in changed)
        print('HA component update detected: ' + names, flush=True)
        with tempfile.TemporaryDirectory(prefix='ha-backup-', dir=config_dir.parent) as backup_dir:
            backups = []
            try:
                for component, target in changed:
                    backups.append((target, replace_component(component, target, Path(backup_dir))))
                restart_home_assistant(domain, service)
                if not ha_healthy(base_url, token):
                    raise RuntimeError('HA did not become healthy within ' + str(HA_HEALTH_TIMEOUT_SECONDS) + ' seconds')
            except BaseException as error:
                for target, backup in reversed(backups):
                    if backup.exists():
                        if target.exists():
                            shutil.rmtree(target)
                        os.replace(backup, target)
                try:
                    restart_home_assistant(domain, service)
                except (subprocess.SubprocessError, OSError):
                    print('Rollback HA restart failed; HA service state needs manual attention.', flush=True)
                record_failed_record(state, failed_ha_sync_path(state), 'digest', upstream_digest, error)
                raise
        clear_failed_record(state, failed_ha_sync_path(state))
        print('HA components updated and HA restarted: ' + names, flush=True)
        return [c.name for c, _ in changed]


def upgrade_message(root, value, previous):
    notes = value.get('release_notes', '')
    subjects = []
    if not notes and value['revision'] != previous.get('revision'):
        source = root / '.data/auto-deploy/source'
        before = previous.get('revision', '')
        if (source / '.git').exists() and re.fullmatch(r'[0-9a-f]{40,64}', before):
            try:
                subjects = output(['git', '-C', source, 'log', '--no-merges', '--format=%s',
                                   before + '..' + value['revision']], timeout=10,
                                  stderr=subprocess.DEVNULL).splitlines()
            except (subprocess.SubprocessError, OSError):
                pass
        if not subjects:
            for change in value.get('changes', []):
                if change.get('revision') == before:
                    break
                subjects.append(change.get('subject', ''))
    if not notes:
        # Commit subjects describe changes without relying on a model or network.
        subjects = [re.sub(r'^[a-z]+(?:\([^)]*\))?!?:\s*', '', s.strip()) for s in subjects]
        subjects = list(dict.fromkeys(s for s in subjects if s))
        notes = '；'.join(s[:70] for s in subjects[:3]) or '更新了本机部署文件'
        if len(subjects) > 3:
            notes += '等更新'
    notes = re.sub(r'[\x00-\x1f\x7f]', ' ', notes)
    return '升级成功。本次更新：' + notes[:240].rstrip('；。 ') + '。'


def speak(root, text, *, timeout=200):
    env = dict(os.environ, MR_LI_ENV=str(root / '.env'))
    result = run([root / 'scripts/run.sh', 'speak', text], cwd=root, env=env, timeout=timeout,
                 stdout=subprocess.PIPE, text=True)
    return result.stdout.strip().startswith('queued ')


def announce_upgrade(root, value, previous, *, skipped=False):
    # Run after recording either a healthy upgrade or an unchanged package.
    # A speaker failure must neither roll back nor cause another deployment.
    record = root / '.data/auto-deploy/last-announcement.json'
    status = {'version': value['version'], 'revision': value['revision'],
              'outcome': 'skipped' if skipped else 'upgraded', 'text': '', 'status': 'started'}
    try:
        status['text'] = SKIP_MESSAGE if skipped else upgrade_message(root, value, previous)
        write_json(record, status)
        queued = speak(root, status['text'])
        status['status'] = 'queued' if queued else 'completed'
        write_json(record, status)
        label = 'Skipped deployment' if skipped else 'Upgrade'
        print(label + ' announcement ' + ('queued' if queued else 'completed'), flush=True)
    except Exception as error:
        status['status'] = 'failed'
        status['error'] = str(error)
        try:
            write_json(record, status)
        except OSError:
            pass
        outcome = 'Deployment skipped' if skipped else 'Upgrade succeeded'
        print(outcome + ', but voice announcement failed: ' + str(error), flush=True)


def deploy(root, package, domain, data_dir=None):
    value = validate(package)
    installed = root / '.data/auto-deploy/installed.json'
    previous = json.loads(installed.read_text()) if installed.exists() else {}
    # Check actual installed files too: a direct/manual copy may have changed them.
    if previous.get('version') == value['version'] and all(
            (root / f).is_file() and digest(root / f) == h for f, h in value['files'].items()):
        # Empty commits can have identical artifacts. Remember the revision too,
        # so the next GitHub tick doesn't build that commit again.
        write_json(installed, value)
        print('Same version; skipped: ' + value['version'][:12], flush=True)
        announce_upgrade(root, value, previous, skipped=True)
        return
    env = dict(os.environ, MR_LI_ENV=str(root / '.env'))
    run([package / 'bin/mr-li', 'check'], cwd=root, env=env, timeout=30)
    with tempfile.TemporaryDirectory(prefix='rollback-', dir=installed.parent) as backup_dir:
        backup = Path(backup_dir)
        touched = []
        try:
            for name in value['files']:
                target = root / name
                existed = target.exists()
                if existed:
                    replace_file(target, backup / name)
                touched.append((name, existed))
                replace_file(package / name, target)
            started = time.time()
            restart(domain)
            healthy(root, started, data_dir)
            write_json(installed, value)
        except BaseException:
            for name, existed in reversed(touched):
                if existed:
                    replace_file(backup / name, root / name)
                else:
                    (root / name).unlink(missing_ok=True)
            restart(domain)
            print('Deployment failed; restored previous files and restarted services.', flush=True)
            raise
    print('Deployed: ' + value['version'][:12] + ' commit ' + value['revision'], flush=True)
    announce_upgrade(root, value, previous)


def announce_start(root, state, revision):
    # Say it once per revision: backoff retries and rebuilds of the same commit stay silent.
    record = state / 'start-announced.json'
    try:
        if record.exists() and json.loads(record.read_text()).get('revision') == revision:
            return
    except (OSError, ValueError):
        pass
    try:
        write_json(record, {'revision': revision})
    except OSError:
        return
    try:
        speak(root, START_MESSAGE, timeout=60)
    except Exception as error:
        print('Start announcement failed: ' + str(error), flush=True)


def remote_package(root, config):
    """Fetch origin and build a package when a new revision is found.

    Returns (package, revision). revision is set whenever origin content is
    current relative to the installed deployment — including the unchanged
    path — so HA component sync can run against the fetched state. It stays
    None for cooldown/backoff and behind/diverged ticks.
    """
    state = root / '.data/auto-deploy'
    source = state / 'source'
    env = dict(os.environ, GIT_TERMINAL_PROMPT='0')
    branch = config['branch']
    if not source.exists():
        run(['git', 'clone', '--single-branch', '--branch', branch, config['repo'], source], env=env, timeout=300)
    run(['git', '-C', source, 'remote', 'set-url', 'origin', config['repo']])
    run(['git', '-C', source, 'fetch', '--no-tags', 'origin', branch], env=env, timeout=180)
    revision = output(['git', '-C', source, 'rev-parse', 'FETCH_HEAD'])
    installed = state / 'installed.json'
    if installed.exists() and json.loads(installed.read_text()).get('revision') == revision:
        print('GitHub commit unchanged; skipped: ' + revision, flush=True)
        return None, revision
    if should_skip_failed_revision(state, revision):
        return None, None
    if installed.exists():
        previous = json.loads(installed.read_text())['revision']
        ancestry = subprocess.run(['git', '-C', str(source), 'merge-base', '--is-ancestor', previous, revision],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if ancestry.returncode:
            print('GitHub is behind/diverged from the local deployment; skipped.', flush=True)
            return None, None
    # Dedicated checkout; never reset the user's working tree or deployment data.
    run(['git', '-C', source, 'reset', '--hard', revision])
    run(['git', '-C', source, 'clean', '-fd'])
    announce_start(root, state, revision)
    build_env = dict(os.environ)
    build_env['PATH'] = str(Path.home() / '.cargo/bin') + os.pathsep + os.environ.get('PATH', '')
    # 部署机（如 4 GB Mac mini）默认跳过重复单测，仅编译 release；
    # 若需在部署机跑测试，可在 config.json 中设 run_tests=true 或外部传入 MR_LI_SKIP_TESTS=0。
    if 'MR_LI_SKIP_TESTS' not in build_env and not config.get('run_tests'):
        build_env['MR_LI_SKIP_TESTS'] = '1'
    if config.get('pose'):
        build_env['MR_LI_BUILD_POSE'] = '1'
    try:
        run(['/bin/bash', source / 'scripts/build-release.sh'], cwd=source, env=build_env)
        platform = output(['uname', '-s']) + '-' + output(['uname', '-m'])
        package = source / 'dist' / ('mr-li-' + platform)
        validate(package)
    except Exception as error:
        fail_revision(root, state, revision, error)
        raise
    return package, revision


def once(root, package=None, *, github_only=False, local_only=False):
    state = root / '.data/auto-deploy'
    state.mkdir(parents=True, exist_ok=True)
    with (state / 'lock').open('a') as lock:
        try:
            mode = fcntl.LOCK_EX if github_only else fcntl.LOCK_EX | fcntl.LOCK_NB
            fcntl.flock(lock, mode)
        except BlockingIOError:
            print('Deployment already running; skipped.', flush=True)
            return
        config = json.loads((state / 'config.json').read_text())
        data_dir = Path(config.get('data_dir', str(root / '.data')))
        incoming = state / 'incoming'
        if package is not None:
            deploy(root, package.resolve(), config['domain'], data_dir)
            return
        # Locally supplied packages take priority; rename incoming only after copying finishes.
        if not github_only and incoming.exists():
            deploy(root, incoming, config['domain'], data_dir)
            shutil.rmtree(incoming)
            return
        if not local_only:
            package, revision = remote_package(root, config)
            if package:
                try:
                    deploy(root, package, config['domain'], data_dir)
                except Exception as error:
                    fail_revision(root, state, revision, error)
                    raise
                clear_failed_revision(state)
            # Order: bridge deploy (with its own rollback) completes first; HA
            # component sync runs last so a broken build never touches HA.
            if revision:
                try:
                    sync_home_assistant(root, state / 'source', config, revision)
                except Exception as error:
                    print('HA component sync failed: ' + str(error), flush=True)


def install(root, args):
    if sys.platform != 'darwin' or os.geteuid() == 0:
        raise RuntimeError('Install as the deployment user on macOS, without sudo')
    domain = args.domain or 'user/' + str(os.getuid())
    for name in ('opencode', 'bridge'):
        run(['/bin/launchctl', 'print', domain + '/com.cyeam.mr-li.' + name], stdout=subprocess.DEVNULL)
    state = root / '.data/auto-deploy'
    state.mkdir(parents=True, exist_ok=True)
    (root / 'logs').mkdir(exist_ok=True)
    config = {'repo': args.repo, 'branch': args.branch,
              'domain': domain, 'pose': args.pose,
              'data_dir': str((args.data_dir or root / '.data').resolve())}
    if args.ha_config_dir:
        config['ha_config_dir'] = str(args.ha_config_dir.resolve())
    write_json(state / 'config.json', config)
    current = subprocess.run(['/usr/bin/crontab', '-l'], capture_output=True, text=True)
    if current.returncode and 'no crontab for' not in current.stderr:
        raise RuntimeError('Cannot read crontab: ' + current.stderr)
    (state / ('crontab-backup-' + str(time.time_ns()))).write_text(current.stdout)
    lines = [line for line in current.stdout.splitlines() if '# MR-LI AUTO-DEPLOY' not in line]
    import shlex
    # Cron treats percent specially even inside shell quotes.
    args_for_check = [sys.executable, root / 'scripts/auto-deploy.py', 'once', '--root', root]
    if args.runner:
        args_for_check.append('--local-only')
    command = ' '.join(shlex.quote(str(x)) for x in args_for_check)
    log = shlex.quote(str(root / 'logs/auto-deploy.log'))
    lines.append(('* * * * * ' + command + ' >> ' + log + ' 2>&1 # MR-LI AUTO-DEPLOY').replace('%', r'\%'))
    run(['/usr/bin/crontab', '-'], input='\n'.join(lines) + '\n', text=True)
    check = 'local package' if args.runner else 'GitHub/local package'
    print('Installed: ' + check + ' check every minute; ' + str(state / 'config.json'))


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=['manifest', 'install', 'once', 'status'])
    parser.add_argument('--root', type=Path, default=ROOT)
    parser.add_argument('--package', type=Path)
    parser.add_argument('--source', type=Path, default=ROOT)
    parser.add_argument('--repo', default='https://github.com/mnhkahn/mr-li.git')
    parser.add_argument('--branch', default='main')
    parser.add_argument('--domain', help='launchd domain, e.g. user/501, gui/501, system')
    parser.add_argument('--pose', action='store_true', help='also build optional pose binary')
    parser.add_argument('--data-dir', type=Path, help='actual MR_LI_DATA_DIR, if customized')
    parser.add_argument('--ha-config-dir', type=Path,
                        help='Home Assistant config dir for component sync (default ~/Services/home-assistant/config)')
    parser.add_argument('--runner', action='store_true', help='install cron for local packages only')
    source_mode = parser.add_mutually_exclusive_group()
    source_mode.add_argument('--github-only', action='store_true', help='wait for the lock and check GitHub only')
    source_mode.add_argument('--local-only', action='store_true', help='check for a local package only')
    args = parser.parse_args()
    root = args.root.resolve()
    if args.action == 'manifest':
        if args.package is None:
            parser.error('manifest requires --package')
        print(manifest(args.package, args.source)['version'])
    elif args.action == 'install':
        install(root, args)
    elif args.action == 'once':
        once(root, args.package, github_only=args.github_only, local_only=args.local_only)
    else:
        state = root / '.data/auto-deploy'
        for name in ('config.json', 'installed.json'):
            print(name + ': ' + ((state / name).read_text() if (state / name).exists() else 'not installed'))


if __name__ == '__main__':
    main()
